//! Read-only transactions.
//!
//! A transaction is read-only when it began `READ ONLY` (or under `default_transaction_read_only`),
//! or when `SET TRANSACTION READ ONLY` made it so. Which transactions are read-only is recorded here,
//! per engine and transaction, by whoever holds the transaction (a wire connection or an embedded
//! session); everything that runs a statement in that transaction consults it, so the rule holds
//! on every path: a statement sent by the client, a statement in a function, procedure, trigger or
//! `DO` body, a sequence draw in an expression, a data-modifying `WITH`, a row lock.
//!
//! What a read-only transaction refuses (`25006`):
//!
//! - `INSERT`, `UPDATE`, `DELETE` and `MERGE`, and `COPY FROM`, unless the table written is
//!   temporary;
//! - `SELECT ... FOR UPDATE` / `FOR SHARE` of a table that is not temporary;
//! - `nextval()` and `setval()`;
//! - every statement that defines or changes an object, a privilege or a role (`CREATE`, `ALTER`,
//!   `DROP`, `COMMENT`, `GRANT`, `REVOKE`, `TRUNCATE`, `REFRESH MATERIALIZED VIEW`), a temporary
//!   table's included.
//!
//! It allows reads, `EXPLAIN` (an `EXPLAIN ANALYZE` of a write runs the write, which is refused),
//! `LOCK TABLE`, `ANALYZE`, `VACUUM`, `REINDEX`, `CHECKPOINT`, `SET`, `SHOW`, cursors, `PREPARE`
//! and `EXECUTE` of a statement it would allow, `CALL` and `DO` (the statements in the body are
//! held to the same rule), `LISTEN`, `NOTIFY` and `UNLISTEN`.
//!
//! A savepoint keeps the mode it was taken in: `ROLLBACK TO` and `RELEASE` of it restore that mode.
//! The record of a transaction goes when it commits, rolls back or is prepared.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use nusadb_core::engine::RowLockMode;
use nusadb_core::{StorageEngine, TableSchema, TxnId};

use crate::error::Error;
use crate::planner::{PhysicalOperator, PhysicalPlan};

/// The registry key: the engine's address and the transaction.
type Key = (usize, TxnId);

/// What is recorded for one transaction.
#[derive(Debug, Default)]
struct State {
    /// Whether the transaction is read-only now.
    read_only: bool,
    /// The savepoints taken since the record began, each with the mode it was taken in.
    marks: Vec<(String, bool)>,
}

static REGISTRY: LazyLock<Mutex<HashMap<Key, State>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// How many transactions have a record, so a session that never uses a read-only transaction or a
/// savepoint never takes the registry lock.
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// The registry size from which adding a record first sweeps out the records of transactions that
/// ended without being forgotten (defence in depth; every end goes through [`transaction_ended`]).
const SWEEP_AT: usize = 64;

fn registry() -> MutexGuard<'static, HashMap<Key, State>> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

fn key(engine: &dyn StorageEngine, txn: TxnId) -> Key {
    (std::ptr::from_ref(engine).cast::<()>().addr(), txn)
}

/// Run `f` on `txn`'s record, creating it.
fn with_state<T>(engine: &dyn StorageEngine, txn: TxnId, f: impl FnOnce(&mut State) -> T) -> T {
    let k = key(engine, txn);
    let sweep = {
        let reg = registry();
        !reg.contains_key(&k) && reg.len() >= SWEEP_AT
    };
    if sweep {
        sweep_finished(engine, txn);
    }
    let mut reg = registry();
    if !reg.contains_key(&k) {
        LIVE.fetch_add(1, Ordering::AcqRel);
    }
    f(reg.entry(k).or_default())
}

/// Drop the records of transactions of `engine` that ended without [`transaction_ended`]: only an
/// engine that reports its transactions (`txn_isolation`) can say which ended. The engine is asked
/// outside the registry lock.
fn sweep_finished(engine: &dyn StorageEngine, live: TxnId) {
    if engine.txn_isolation(live).is_none() {
        return;
    }
    let (addr, _) = key(engine, live);
    #[allow(
        clippy::needless_collect,
        reason = "collected so the registry lock is released before the engine is asked"
    )]
    let candidates: Vec<TxnId> = registry()
        .keys()
        .filter(|(a, t)| *a == addr && *t != live)
        .map(|(_, t)| *t)
        .collect();
    let finished: Vec<TxnId> = candidates
        .into_iter()
        .filter(|t| engine.txn_isolation(*t).is_none())
        .collect();
    let mut reg = registry();
    let mut removed = 0;
    for t in finished {
        if reg.remove(&(addr, t)).is_some() {
            removed += 1;
        }
    }
    drop(reg);
    LIVE.fetch_sub(removed, Ordering::AcqRel);
}

/// Make `txn` read-only, or read-write again.
pub fn set_read_only(engine: &dyn StorageEngine, txn: TxnId, read_only: bool) {
    if !read_only && LIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let k = key(engine, txn);
    if !read_only {
        let mut reg = registry();
        let drop_record = match reg.get_mut(&k) {
            Some(state) => {
                state.read_only = false;
                state.marks.is_empty()
            },
            None => false,
        };
        if drop_record && reg.remove(&k).is_some() {
            drop(reg);
            LIVE.fetch_sub(1, Ordering::AcqRel);
        }
        return;
    }
    with_state(engine, txn, |state| state.read_only = true);
}

/// Whether `txn` is read-only.
#[must_use]
pub fn is_read_only(engine: &dyn StorageEngine, txn: TxnId) -> bool {
    if LIVE.load(Ordering::Acquire) == 0 {
        return false;
    }
    registry()
        .get(&key(engine, txn))
        .is_some_and(|state| state.read_only)
}

/// Whether `txn` is read-only and inside a savepoint taken while it was. `SET TRANSACTION READ
/// WRITE` is refused there: the savepoint would hand the mode back on `RELEASE`.
#[must_use]
pub fn in_read_only_savepoint(engine: &dyn StorageEngine, txn: TxnId) -> bool {
    if LIVE.load(Ordering::Acquire) == 0 {
        return false;
    }
    registry()
        .get(&key(engine, txn))
        .is_some_and(|state| state.read_only && !state.marks.is_empty())
}

/// `SAVEPOINT name` in `txn`: remember the mode it is taken in.
pub(super) fn savepoint(engine: &dyn StorageEngine, txn: TxnId, name: &str) {
    if !is_read_only(engine, txn) && !has_record(engine, txn) {
        return;
    }
    with_state(engine, txn, |state| {
        let mode = state.read_only;
        state.marks.push((name.to_owned(), mode));
    });
}

fn has_record(engine: &dyn StorageEngine, txn: TxnId) -> bool {
    LIVE.load(Ordering::Acquire) > 0 && registry().contains_key(&key(engine, txn))
}

/// `ROLLBACK TO SAVEPOINT name` (`release == false`) or `RELEASE SAVEPOINT name` in `txn`: the mode
/// returns to the one the savepoint was taken in. A savepoint taken before the record began was
/// taken read-write.
pub(super) fn savepoint_ended(engine: &dyn StorageEngine, txn: TxnId, name: &str, release: bool) {
    if LIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let k = key(engine, txn);
    let mut reg = registry();
    let Some(state) = reg.get_mut(&k) else {
        return;
    };
    let drop_record = match state.marks.iter().rposition(|(n, _)| n == name) {
        Some(at) => {
            state.read_only = state.marks.get(at).is_some_and(|(_, mode)| *mode);
            state.marks.truncate(if release { at } else { at + 1 });
            !state.read_only && state.marks.is_empty()
        },
        None => true,
    };
    if drop_record && reg.remove(&k).is_some() {
        drop(reg);
        LIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Transaction `txn` on `engine` ended (committed, rolled back or prepared): forget its record.
pub(super) fn transaction_ended(engine: &dyn StorageEngine, txn: TxnId) {
    if LIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    if registry().remove(&key(engine, txn)).is_some() {
        LIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The error for `command` in a read-only transaction.
#[must_use]
pub fn refusal(command: &str) -> Error {
    Error::ReadOnlyTransaction(format!(
        "cannot execute {command} in a read-only transaction"
    ))
}

/// Refuse `plan` when `txn` is read-only and the plan writes (see the module documentation).
///
/// # Errors
/// `25006` naming the statement.
pub fn check_plan(
    plan: &PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if !is_read_only(engine, txn) {
        return Ok(());
    }
    refused_command(plan, engine).map_or(Ok(()), |command| Err(refusal(command)))
}

/// Refuse `command` (a sequence change, `COPY FROM`) when `txn` is read-only.
///
/// # Errors
/// `25006` naming `command`.
pub fn check_command(command: &str, engine: &dyn StorageEngine, txn: TxnId) -> Result<(), Error> {
    if is_read_only(engine, txn) {
        Err(refusal(command))
    } else {
        Ok(())
    }
}

/// Refuse a write of `table` when `txn` is read-only, unless the table is temporary.
///
/// # Errors
/// `25006` naming `command`.
pub fn check_table_write(
    command: &str,
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if is_read_only(engine, txn) && !super::temp_schemas::is_temporary(engine, &table.schema) {
        Err(refusal(command))
    } else {
        Ok(())
    }
}

/// Refuse a row lock on `table` when `txn` is read-only, unless the table is temporary.
///
/// # Errors
/// `25006` naming the locking clause.
pub(super) fn check_row_lock(
    table: &TableSchema,
    mode: RowLockMode,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    check_table_write(lock_command(mode), table, engine, txn)
}

const fn lock_command(mode: RowLockMode) -> &'static str {
    match mode {
        RowLockMode::Exclusive => "SELECT FOR UPDATE",
        RowLockMode::Shared => "SELECT FOR SHARE",
    }
}

fn temporary(engine: &dyn StorageEngine, table: &TableSchema) -> bool {
    super::temp_schemas::is_temporary(engine, &table.schema)
}

/// The statement a read-only transaction refuses `plan` as, or `None` when it allows it.
#[must_use]
pub fn plan_refusal(plan: &PhysicalPlan, engine: &dyn StorageEngine) -> Option<&'static str> {
    refused_command(plan, engine)
}

/// The statement a read-only transaction refuses `plan` as, or `None` when it allows it.
fn refused_command(plan: &PhysicalPlan, engine: &dyn StorageEngine) -> Option<&'static str> {
    use PhysicalPlan as P;
    let data_write =
        |command: &'static str, table: &TableSchema| (!temporary(engine, table)).then_some(command);
    match plan {
        P::Batch(children) => children.iter().find_map(|c| refused_command(c, engine)),
        P::Insert(p) => data_write("INSERT", &p.table),
        P::Update(p) => data_write("UPDATE", &p.table),
        P::Delete(p) => data_write("DELETE", &p.table),
        P::Merge(p) => data_write("MERGE", &p.table),
        P::InsteadOfDml(p) => Some(match p.event {
            crate::ast::TriggerEvent::Insert => "INSERT",
            crate::ast::TriggerEvent::Update => "UPDATE",
            crate::ast::TriggerEvent::Delete => "DELETE",
        }),
        P::Select(op, _) => operator_refusal(op, engine),
        P::SetOperation(set) => set_operation_refusal(set, engine),
        P::DeclareCursor { query, .. } => refused_command(query, engine),
        P::Explain(inner, options) => {
            if options.analyze {
                refused_command(inner, engine)
            } else {
                None
            }
        },
        _ => definition_command(plan),
    }
}

/// The statement a policy write was written as: `ALTER POLICY` for one that replaces a policy's
/// roles or expressions, else `CREATE POLICY`.
const fn create_policy_command(p: &crate::planner::CreatePolicyPlan) -> &'static str {
    if p.replace {
        "ALTER POLICY"
    } else {
        "CREATE POLICY"
    }
}

/// The statement that renames a relation written as `written`.
const fn rename_command(written: crate::ast::RenamedAs) -> &'static str {
    match written {
        crate::ast::RenamedAs::Table => "ALTER TABLE",
        crate::ast::RenamedAs::View => "ALTER VIEW",
        crate::ast::RenamedAs::MaterializedView => "ALTER MATERIALIZED VIEW",
        crate::ast::RenamedAs::Sequence => "ALTER SEQUENCE",
        crate::ast::RenamedAs::Index => "ALTER INDEX",
    }
}

/// The statement a read-only transaction refuses a plan that defines or changes an object, a
/// privilege or a role as, or `None` for any other plan.
fn definition_command(plan: &PhysicalPlan) -> Option<&'static str> {
    use PhysicalPlan as P;
    match plan {
        P::TruncateCascade(_) => Some("TRUNCATE TABLE"),
        P::CreateTable(_) => Some("CREATE TABLE"),
        P::CreateTableAs(_) => Some("CREATE TABLE AS"),
        P::DropTable(_) => Some("DROP TABLE"),
        P::CreateMaterializedView(_) => Some("CREATE MATERIALIZED VIEW"),
        P::RefreshMaterializedView(_) => Some("REFRESH MATERIALIZED VIEW"),
        P::CreateView(_) => Some("CREATE VIEW"),
        P::DropView(p) => Some(if p.materialized == Some(true) {
            "DROP MATERIALIZED VIEW"
        } else {
            "DROP VIEW"
        }),
        P::CreateEnum(_) | P::CreateComposite(_) => Some("CREATE TYPE"),
        P::DropType(_) => Some("DROP TYPE"),
        P::CreateDomain(_) => Some("CREATE DOMAIN"),
        P::DropDomain(_) => Some("DROP DOMAIN"),
        P::AlterOwner(p) => Some(alter_owner_command(p.kind)),
        P::CreateTrigger(_) => Some("CREATE TRIGGER"),
        P::DropTrigger(_) => Some("DROP TRIGGER"),
        P::AlterTrigger(_) => Some("ALTER TRIGGER"),
        P::CreateProcedure(_) => Some("CREATE PROCEDURE"),
        P::DropProcedure(_) => Some("DROP PROCEDURE"),
        P::CreateFunction(_) => Some("CREATE FUNCTION"),
        P::DropFunction(_) => Some("DROP FUNCTION"),
        P::CreatePolicy(p) => Some(create_policy_command(p)),
        P::DropPolicy(_) => Some("DROP POLICY"),
        P::RenamePolicy(_) => Some("ALTER POLICY"),
        P::Grant(_) => Some("GRANT"),
        P::Revoke(_) => Some("REVOKE"),
        P::GrantRole(_) => Some("GRANT ROLE"),
        P::RevokeRole(_) => Some("REVOKE ROLE"),
        P::CreateRole(_) => Some("CREATE ROLE"),
        P::DropRole(_) => Some("DROP ROLE"),
        P::AlterRole(_) | P::RenameRole(_) => Some("ALTER ROLE"),
        P::AlterTable(crate::planner::AlterTablePlan::RenameRelation(rename)) => {
            Some(rename_command(rename.written))
        },
        P::AlterTable(_) => Some("ALTER TABLE"),
        P::Comment(_) => Some("COMMENT"),
        P::AlterViewSecurity(_) => Some("ALTER VIEW"),
        P::CreateSchema(_) => Some("CREATE SCHEMA"),
        P::DropSchema(_) => Some("DROP SCHEMA"),
        P::CreateDatabase(_) => Some("CREATE DATABASE"),
        P::AlterDatabase(_) => Some("ALTER DATABASE"),
        P::DropDatabase(_) => Some("DROP DATABASE"),
        P::CreateExtension { .. } => Some("CREATE EXTENSION"),
        P::CreateSequence(_) => Some("CREATE SEQUENCE"),
        P::AlterSequence(_) => Some("ALTER SEQUENCE"),
        P::DropSequence(_) => Some("DROP SEQUENCE"),
        P::CreateIndex(_) => Some("CREATE INDEX"),
        P::DropIndex(_) => Some("DROP INDEX"),
        // Classified by `refused_command`.
        P::Batch(_)
        | P::Insert(_)
        | P::Update(_)
        | P::Delete(_)
        | P::Merge(_)
        | P::InsteadOfDml(_)
        | P::Select(..)
        | P::SetOperation(_)
        | P::DeclareCursor { .. }
        | P::Explain(..)
        // Allowed: they change no data or definition, or (CALL, DO, EXECUTE) the statements they
        // run are held to the rule as they run.
        | P::Call(_)
        | P::Do(_)
        | P::SetRole(_)
        | P::BeginTransaction(_)
        | P::Commit { .. }
        | P::Rollback { .. }
        | P::PrepareTransaction(_)
        | P::CommitPrepared(_)
        | P::RollbackPrepared(_)
        | P::SetTransaction(_)
        | P::SetSessionCharacteristics(_)
        | P::Savepoint(_)
        | P::RollbackToSavepoint(_)
        | P::ReleaseSavepoint(_)
        | P::SetConstraints(_)
        | P::SetVariable { .. }
        | P::ShowVariable(_)
        | P::ShowTables
        | P::ShowColumns(_)
        | P::Vacuum(_)
        | P::Reindex(_)
        | P::Cluster
        | P::Checkpoint
        | P::Analyze(_)
        | P::AnalyzeAll
        | P::LockTable { .. }
        | P::Prepare { .. }
        | P::Execute { .. }
        | P::Deallocate(_)
        | P::FetchCursor { .. }
        | P::CloseCursor(_) => None,
    }
}

const fn alter_owner_command(kind: crate::ast::OwnedKind) -> &'static str {
    use crate::ast::OwnedKind as K;
    match kind {
        K::Table => "ALTER TABLE",
        K::View => "ALTER VIEW",
        K::MaterializedView => "ALTER MATERIALIZED VIEW",
        K::Sequence => "ALTER SEQUENCE",
        K::Function => "ALTER FUNCTION",
        K::Procedure => "ALTER PROCEDURE",
        K::Type => "ALTER TYPE",
        K::Domain => "ALTER DOMAIN",
        K::Schema => "ALTER SCHEMA",
    }
}

fn set_operation_refusal(
    set: &crate::planner::PhysicalSetOp,
    engine: &dyn StorageEngine,
) -> Option<&'static str> {
    if set
        .run_once
        .iter()
        .any(|cte| refused_command(&cte.plan, engine).is_some())
    {
        return Some("SELECT");
    }
    set_tree_leaves(&set.tree)
        .into_iter()
        .find_map(|leaf| operator_refusal(leaf, engine))
}

/// What a query's operator tree is refused as: a row lock of a table that is not temporary, or a
/// data-modifying `WITH` that writes one.
fn operator_refusal(op: &PhysicalOperator, engine: &dyn StorageEngine) -> Option<&'static str> {
    crate::stack::grow_if_short(|| operator_refusal_step(op, engine))
}

fn operator_refusal_step(
    op: &PhysicalOperator,
    engine: &dyn StorageEngine,
) -> Option<&'static str> {
    use PhysicalOperator as O;
    match op {
        O::LockRows {
            input, table, mode, ..
        } => {
            if temporary(engine, table) {
                operator_refusal(input, engine)
            } else {
                Some(lock_command(*mode))
            }
        },
        O::WithModifying { ctes, body } => {
            if ctes
                .iter()
                .any(|cte| refused_command(&cte.plan, engine).is_some())
            {
                Some("SELECT")
            } else {
                operator_refusal(body, engine)
            }
        },
        O::SetOperation(set) => set_operation_refusal(set, engine),
        _ => operator_inputs(op)
            .into_iter()
            .find_map(|child| operator_refusal(child, engine)),
    }
}

/// The operators `op` reads its rows from.
fn operator_inputs(op: &PhysicalOperator) -> Vec<&PhysicalOperator> {
    use PhysicalOperator as O;
    match op {
        O::Sample { input, .. }
        | O::LockRows { input, .. }
        | O::Filter { input, .. }
        | O::Sort { input, .. }
        | O::Project { input, .. }
        | O::ProjectSet { input, .. }
        | O::Limit { input, .. }
        | O::Distinct { input, .. }
        | O::DistinctOn { input, .. }
        | O::ScalarAggregate { input, .. }
        | O::GroupAggregate { input, .. }
        | O::GroupingSetsAggregate { input, .. }
        | O::Window { input, .. } => vec![input],
        O::NestedLoopJoin { left, right, .. }
        | O::HashJoin { left, right, .. }
        | O::LateralJoin { left, right, .. } => vec![left, right],
        O::WithRecursive { body, .. } | O::WithModifying { body, .. } => vec![body],
        O::SetOperation(set) => set_tree_leaves(&set.tree),
        O::SeqScan { .. }
        | O::IndexScan { .. }
        | O::IndexPoints { .. }
        | O::OneRow
        | O::Values { .. }
        | O::InfoSchemaScan { .. }
        | O::VectorKnn { .. } => Vec::new(),
    }
}

fn set_tree_leaves(tree: &crate::planner::SetOpTree<PhysicalOperator>) -> Vec<&PhysicalOperator> {
    use crate::planner::SetOpTree;
    match tree {
        SetOpTree::Leaf(leaf) => vec![leaf],
        SetOpTree::Node { left, right, .. } => {
            let mut out = set_tree_leaves(left);
            out.extend(set_tree_leaves(right));
            out
        },
    }
}
