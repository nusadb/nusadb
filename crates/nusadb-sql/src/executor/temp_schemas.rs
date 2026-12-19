//! Keeping a session's temporary schema to that session.
//!
//! A session's first temporary table makes its temporary schema (`nusadb_temp_<n>`), and the end
//! of the session drops it. Its rows belong to no one else: another session that reaches a
//! relation there, whether by a qualified name, through its `search_path`, or through the body of
//! a view or routine it runs, is refused. A non-superuser has no access to the schema (`42501`), as
//! if it held no `USAGE` on it, and its `search_path` passes over it. A superuser is told that the
//! temporary tables of other sessions cannot be reached (`0A000`) by a statement that reads or
//! writes their rows or changes how they are stored, but may do what touches only their catalog
//! entries, as it may with any object: drop or rename them, grant or revoke on them, comment on
//! them, lock them, or define a view over them (which is then refused when it is read). What a
//! statement does is its [`Access`], set for each statement as it is analyzed and run.
//!
//! The engine does not say which schemas are temporary, so the schemas live sessions made are
//! recorded here, per engine, as they are made and dropped. A schema with the temporary prefix that
//! is not recorded is not anyone's temporary schema: an earlier release let users create such
//! names, and their tables stay readable and writable. A statement that runs with no session (work
//! the server does on its own) is never refused.
//!
//! Every resolution of a name into a schema ends in [`check`], so no statement reaches another
//! session's temporary schema by a path of its own. The test costs one prefix comparison for any
//! other schema.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError, RwLock};

use nusadb_core::{StorageEngine, TxnId};

use crate::ast;
use crate::error::Error;
use crate::planner::{AlterColumnOp, AlterTablePlan, PhysicalPlan};

/// The temporary schemas live sessions made, as `(engine, schema name)`. The engine is told apart
/// by its address, which is stable while sessions on it run.
///
/// A name stays recorded while its session lives, even when a superuser drops the schema: only that
/// session can make a schema of the name again (`CREATE SCHEMA` refuses the prefix), and its next
/// temporary table does. The record goes when the session ends, or when the transaction that made
/// the schema ends without it (see [`transaction_ended`]).
static LIVE: RwLock<BTreeSet<(usize, String)>> = RwLock::new(BTreeSet::new());

/// The temporary schemas made by transactions that have not ended yet, per `(engine, transaction)`.
static MADE_BY: Mutex<BTreeMap<(usize, TxnId), Vec<String>>> = Mutex::new(BTreeMap::new());

/// How many transactions [`MADE_BY`] holds, so the end of every other transaction costs one load.
static MAKING: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Set while this thread does the server's own work on a temporary schema (dropping it when its
    /// session ends), which may run on a thread a different session's statement last ran on.
    static SERVER_WORK: Cell<bool> = const { Cell::new(false) };

    /// What the statement running on this thread does with the relations it names.
    static STATEMENT_ACCESS: Cell<Access> = const { Cell::new(Access::Data) };
}

/// What a statement does with a relation or a schema it reaches in another session's temporary
/// schema, which decides whether a superuser is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// It reads or writes rows, or changes how they are stored: refused to every role. Any
    /// statement not listed under [`Definition`](Self::Definition) is this.
    Data,
    /// It touches only catalog entries: a drop, a rename, a grant or revoke, a comment, a lock, a
    /// plain view's definition, the owner of the schema, or `ANALYZE`, `VACUUM` and `REINDEX
    /// SCHEMA`, which pass over another session's tables. A superuser may, as with any object.
    Definition,
}

/// What `stmt` does with what it names. A list of statements is not classified: each statement of
/// it is analyzed and run as itself.
#[must_use]
pub fn statement_access(stmt: &ast::Statement) -> Access {
    use ast::Statement as S;
    match stmt {
        S::DropTable(_)
        | S::DropIndex(_)
        | S::DropView(_)
        | S::DropSequence(_)
        | S::DropSchema(_)
        | S::Grant(_)
        | S::Revoke(_)
        | S::CommentOn(_)
        | S::LockTable { .. }
        | S::Analyze(_)
        | S::Vacuum { .. } => Access::Definition,
        S::Reindex(target) => reindex_access(target),
        S::AlterTable(at) => match at.action {
            ast::AlterTableAction::RenameColumn { .. }
            | ast::AlterTableAction::RenameTable { .. } => Access::Definition,
            _ => Access::Data,
        },
        S::AlterOwner(ao) if ao.kind == ast::OwnedKind::Schema => Access::Definition,
        S::CreateView(cv) if !cv.materialized => Access::Definition,
        _ => Access::Data,
    }
}

/// What `plan` does with what it names: [`statement_access`] of the statement it was planned from.
#[must_use]
pub fn plan_access(plan: &PhysicalPlan) -> Access {
    use PhysicalPlan as P;
    match plan {
        P::DropTable(_)
        | P::DropIndex(_)
        | P::DropView(_)
        | P::DropSequence(_)
        | P::DropSchema(_)
        | P::Grant(_)
        | P::Revoke(_)
        | P::Comment(_)
        | P::LockTable { .. }
        | P::Analyze(_)
        | P::AnalyzeAll
        | P::Vacuum(_)
        | P::CreateView(_)
        | P::AlterTable(
            AlterTablePlan::RenameTable { .. }
            | AlterTablePlan::RenameRelation(_)
            | AlterTablePlan::Apply {
                op: AlterColumnOp::RenameColumn { .. },
                ..
            },
        ) => Access::Definition,
        P::Reindex(target) => reindex_access(target),
        P::AlterOwner(plan) if plan.kind == ast::OwnedKind::Schema => Access::Definition,
        _ => Access::Data,
    }
}

/// What `REINDEX` of `target` does.
///
/// A schema-wide rebuild passes over another session's temporary tables, so naming that session's
/// schema touches none of its rows; naming one of its tables or indexes would rebuild it.
#[must_use]
pub const fn reindex_access(target: &ast::ReindexTarget) -> Access {
    match target {
        ast::ReindexTarget::Schema(_) => Access::Definition,
        _ => Access::Data,
    }
}

/// Run `work` as a statement that does `access`; the statement around it (if any) gets its own
/// back afterwards.
pub fn with_access<R>(access: Access, work: impl FnOnce() -> R) -> R {
    struct Reset(Access);
    impl Drop for Reset {
        fn drop(&mut self) {
            STATEMENT_ACCESS.set(self.0);
        }
    }
    let _reset = Reset(STATEMENT_ACCESS.replace(access));
    work()
}

/// Run `work` as the server's own work: no temporary schema is kept out of it.
pub(super) fn as_server_work<R>(work: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            SERVER_WORK.set(self.0);
        }
    }
    let _reset = Reset(SERVER_WORK.replace(true));
    work()
}

/// The key an engine's schemas are recorded under.
fn engine_key(engine: &dyn StorageEngine) -> usize {
    std::ptr::from_ref(engine).cast::<()>().addr()
}

/// Record that a session's transaction `txn` made its temporary schema `name` on `engine`.
///
/// The schema is recorded at once, before the transaction commits, so no other session reaches it
/// once it does; when the transaction ends without the schema, the record goes with it
/// ([`transaction_ended`]).
pub(super) fn note_made(engine: &dyn StorageEngine, txn: TxnId, name: &str) {
    LIVE.write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((engine_key(engine), name.to_owned()));
    MADE_BY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry((engine_key(engine), txn))
        .or_insert_with(|| {
            MAKING.fetch_add(1, Ordering::AcqRel);
            Vec::new()
        })
        .push(name.to_owned());
}

/// Transaction `txn` on `engine` committed or rolled back: a temporary schema it made that does
/// not exist now (the transaction rolled back, or rolled the creating statement back) is no
/// session's.
pub(super) fn transaction_ended(engine: &dyn StorageEngine, txn: TxnId) {
    if MAKING.load(Ordering::Acquire) == 0 {
        return;
    }
    let Some(names) = MADE_BY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(engine_key(engine), txn))
    else {
        return;
    };
    MAKING.fetch_sub(1, Ordering::AcqRel);
    for name in names {
        // A schema the engine cannot look up is kept recorded: refusing access to it is safe.
        if matches!(engine.lookup_schema(&name), Ok(None)) {
            note_gone(engine, &name);
        }
    }
}

/// Transaction `txn` on `engine` was prepared: it ends later, outside the session, so a schema it
/// made stays recorded until its session ends.
pub(super) fn transaction_prepared(engine: &dyn StorageEngine, txn: TxnId) {
    if MAKING.load(Ordering::Acquire) == 0 {
        return;
    }
    if MADE_BY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(engine_key(engine), txn))
        .is_some()
    {
        MAKING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Record that the temporary schema `name` on `engine` is gone (its session ended).
pub(super) fn note_gone(engine: &dyn StorageEngine, name: &str) {
    if !name.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return;
    }
    LIVE.write()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(engine_key(engine), name.to_owned()));
}

/// Forget every temporary schema recorded on `engine`, as a database opens: no session on it
/// lives yet, and an engine opened where a dropped one was found by its address must not inherit
/// the schemas of that one's sessions.
pub(super) fn forget_engine(engine: &dyn StorageEngine) {
    let key = engine_key(engine);
    LIVE.write()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|(engine, _)| *engine != key);
}

/// Whether `schema` is the temporary schema of a session other than the one whose own temporary
/// schema is `own`. `own` is `None` for a statement with no session, which is never kept out.
#[must_use]
pub fn is_other_sessions(engine: &dyn StorageEngine, schema: &str, own: Option<&str>) -> bool {
    if !schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return false;
    }
    let Some(own) = own else {
        return false;
    };
    own != schema
        && !SERVER_WORK.get()
        && LIVE
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&(engine_key(engine), schema.to_owned()))
}

/// Refuse a relation in `schema` when that is another session's temporary schema.
///
/// # Errors
/// `0A000` for a superuser, `42501` for any other role, when `schema` is the temporary schema of
/// another session (see the module docs).
pub fn check(
    engine: &dyn StorageEngine,
    schema: &str,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Result<(), Error> {
    if !is_other_sessions(engine, schema, own) {
        return Ok(());
    }
    refusal(schema, superuser(), STATEMENT_ACCESS.get()).map_or(Ok(()), Err)
}

/// [`check`] for a catalog key: `schema.name`, or a bare name of the default schema.
///
/// # Errors
/// As [`check`].
pub fn check_key(
    engine: &dyn StorageEngine,
    key: &str,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Result<(), Error> {
    if !key.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Ok(());
    }
    match key.split_once('.') {
        Some((schema, _)) => check(engine, schema, own, superuser),
        None => Ok(()),
    }
}

/// What a superuser is told when it reaches another session's temporary schema.
const SUPERUSER_REFUSAL: &str = "cannot access temporary tables of other sessions";

/// The refusal of a statement that creates a relation in another session's temporary schema: a
/// superuser is told it cannot create there (`42P16`), any other role keeps its `42501`.
#[must_use]
pub fn as_create_refusal(error: Error) -> Error {
    match error {
        Error::Coded {
            message,
            sqlstate: "0A000",
        } if message == SUPERUSER_REFUSAL => Error::Coded {
            message: "cannot create relations in temporary schemas of other sessions".to_owned(),
            sqlstate: "42P16",
        },
        other => other,
    }
}

/// The error a statement that does `access` is refused with when it reaches another session's
/// temporary schema `schema`, or `None` when it may go on.
///
/// A role that is not a superuser has no access to the schema at all. A superuser may touch the
/// catalog entries there, but not the rows.
fn refusal(schema: &str, superuser: bool, access: Access) -> Option<Error> {
    match (superuser, access) {
        (false, _) => Some(Error::Coded {
            message: format!("permission denied for schema {schema}"),
            sqlstate: "42501",
        }),
        (true, Access::Data) => Some(Error::Coded {
            message: SUPERUSER_REFUSAL.to_owned(),
            sqlstate: "0A000",
        }),
        (true, Access::Definition) => None,
    }
}

/// The schemas of `path` an unqualified name may resolve through.
///
/// A non-superuser's path passes over another session's temporary schema, as over a schema it has
/// no access to; a superuser's keeps it, and a name found there is refused by [`check`].
#[must_use]
pub fn visible_search_path(
    engine: &dyn StorageEngine,
    mut path: Vec<String>,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Vec<String> {
    if path
        .iter()
        .any(|schema| is_other_sessions(engine, schema, own))
        && !superuser()
    {
        path.retain(|schema| !is_other_sessions(engine, schema, own));
    }
    path
}

/// [`check`] for the statement running on this thread: its session's own temporary schema and its
/// role are the pinned ones.
///
/// # Errors
/// As [`check`]; propagates a failed read of the role.
pub(super) fn check_pinned(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    schema: &str,
) -> Result<(), Error> {
    if !schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Ok(());
    }
    let own = super::session_ctx::current_temp_schema();
    if !is_other_sessions(engine, schema, own.as_deref()) {
        return Ok(());
    }
    refusal(
        schema,
        pinned_superuser(engine, txn)?,
        STATEMENT_ACCESS.get(),
    )
    .map_or(Ok(()), Err)
}

/// Whether the role the statement on this thread runs as is a superuser.
fn pinned_superuser(engine: &dyn StorageEngine, txn: TxnId) -> Result<bool, Error> {
    let user = super::session_ctx::current_user();
    Ok(crate::rbac::principal(engine, txn, &user)?.superuser)
}

/// Whether a bare name the statement on this thread looked up in a catalog every schema shares
/// (an index's) reaches a relation of `schema`.
///
/// A name of another session's temporary schema is found as through the `search_path`: a superuser
/// reaches it when its path names the schema, and is told it does not exist otherwise; any other
/// role is refused by [`check_pinned`] either way.
///
/// # Errors
/// As [`check_pinned`].
pub(super) fn reached_by_bare_name(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
) -> Result<bool, Error> {
    if !is_other_sessions_pinned(engine, schema) {
        return Ok(true);
    }
    if !pinned_superuser(engine, txn)? {
        check_pinned(engine, txn, schema)?;
    }
    Ok(super::function::pinned_search_path(engine)
        .iter()
        .any(|on_path| on_path == schema))
}

/// What `CURRENT_SCHEMA()` reports for the statement on this thread: the first schema of its path
/// it may use. A role that is not a superuser passes over another session's temporary schema, as
/// its `search_path` does; when no schema the path names is left, there is none (`NULL`). The
/// default schema a bare name falls back to is not one the path names.
pub(super) fn current_schema_pinned() -> Option<String> {
    let schema = super::session_ctx::current_schema();
    if !schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Some(schema);
    }
    super::eval::with_exec_context(|engine, txn| {
        if !is_other_sessions_pinned(engine, &schema)
            || pinned_superuser(engine, txn).unwrap_or(false)
        {
            return Some(schema.clone());
        }
        let setting = super::session_ctx::setting("search_path");
        let named: Vec<String> = setting
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(|part| part.trim().trim_matches(['"', '\'']).trim().to_owned())
            .filter(|part| !part.is_empty() && part != "$user")
            .collect();
        let own = super::session_ctx::current_temp_schema();
        visible_search_path(engine, named, own.as_deref(), || false)
            .into_iter()
            .next()
    })
    .unwrap_or(Some(schema))
}

/// [`check_pinned`] for a catalog key: `schema.name`, or a bare name of the default schema.
///
/// # Errors
/// As [`check_pinned`].
pub(super) fn check_key_pinned(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    key: &str,
) -> Result<(), Error> {
    if !key.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Ok(());
    }
    match key.split_once('.') {
        Some((schema, _)) => check_pinned(engine, txn, schema),
        None => Ok(()),
    }
}

/// Whether `schema` is the temporary schema of another session than the one running on this thread.
#[must_use]
pub(super) fn is_other_sessions_pinned(engine: &dyn StorageEngine, schema: &str) -> bool {
    schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
        && is_other_sessions(
            engine,
            schema,
            super::session_ctx::current_temp_schema().as_deref(),
        )
}

/// Whether `schema` is a live session's temporary schema, this session's own or another's.
#[must_use]
pub(super) fn is_temporary(engine: &dyn StorageEngine, schema: &str) -> bool {
    schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
        && LIVE
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&(engine_key(engine), schema.to_owned()))
}

/// A partition must be temporary exactly when its partitioned table is: a temporary partition of
/// a permanent table would hold rows other sessions write through the parent, and a permanent one
/// of a temporary table would outlive it.
///
/// # Errors
/// `42809` when one of the two is temporary and the other is not.
pub(super) fn require_partition_like_parent(
    engine: &dyn StorageEngine,
    partition_schema: &str,
    parent_schema: &str,
    parent: &str,
) -> Result<(), Error> {
    match (
        is_temporary(engine, partition_schema),
        is_temporary(engine, parent_schema),
    ) {
        (true, false) => Err(Error::Coded {
            message: format!(
                "cannot create a temporary relation as partition of permanent relation \"{parent}\""
            ),
            sqlstate: "42809",
        }),
        (false, true) => Err(Error::Coded {
            message: format!(
                "cannot create a permanent relation as partition of temporary relation \"{parent}\""
            ),
            sqlstate: "42809",
        }),
        _ => Ok(()),
    }
}

/// A foreign key joins two temporary tables or two permanent ones: one from a temporary table into
/// a permanent table would let the temporary table's rows refuse other sessions' changes to theirs,
/// and one the other way would outlive the temporary table.
///
/// # Errors
/// `42P16` when one of the two tables is temporary and the other is not.
pub(super) fn require_reference_like_table(
    engine: &dyn StorageEngine,
    table_schema: &str,
    referenced_schema: &str,
) -> Result<(), Error> {
    match (
        is_temporary(engine, table_schema),
        is_temporary(engine, referenced_schema),
    ) {
        (true, false) => Err(Error::Coded {
            message: "constraints on temporary tables may reference only temporary tables"
                .to_owned(),
            sqlstate: "42P16",
        }),
        (false, true) => Err(Error::Coded {
            message: "constraints on permanent tables may reference only permanent tables"
                .to_owned(),
            sqlstate: "42P16",
        }),
        _ => Ok(()),
    }
}

/// A foreign key from a table of `table_schema` may not reference a table of another session's
/// temporary schema `referenced_schema`: a superuser is told why, as for a key that joins a
/// temporary table to a permanent one; any other role has no access to that schema.
///
/// # Errors
/// `42P16` for a superuser, `42501` for any other role, when `referenced_schema` is another
/// session's temporary schema; propagates a failed read of the role.
pub(super) fn check_reference_target(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table_schema: &str,
    referenced_schema: &str,
) -> Result<(), Error> {
    if !is_other_sessions_pinned(engine, referenced_schema) || !pinned_superuser(engine, txn)? {
        return check_pinned(engine, txn, referenced_schema);
    }
    let message = if is_temporary(engine, table_schema) {
        "constraints on temporary tables may reference only temporary tables of the same session"
    } else {
        "constraints on permanent tables may reference only permanent tables"
    };
    Err(Error::Coded {
        message: message.to_owned(),
        sqlstate: "42P16",
    })
}

/// The inheritance descendants (catalog keys) that a statement of a session reaches.
///
/// `own` is the session's own temporary schema. Another session's temporary tables are passed over,
/// as if they were not there.
#[must_use]
pub fn visible_descendants(
    engine: &dyn StorageEngine,
    mut keys: Vec<String>,
    own: Option<&str>,
) -> Vec<String> {
    keys.retain(|key| {
        !key.starts_with(crate::TEMP_SCHEMA_PREFIX)
            || !key
                .split_once('.')
                .is_some_and(|(schema, _)| is_other_sessions(engine, schema, own))
    });
    keys
}

/// Look up table `name` (a catalog key, see [`check_key`]) for a statement's catalog, refusing
/// another session's temporary table.
///
/// # Errors
/// As [`check`]; propagates storage errors.
pub fn catalog_lookup_table(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    name: &str,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Result<Option<nusadb_core::TableSchema>, Error> {
    check_key(engine, name, own, superuser)?;
    engine.lookup_table_as_of(txn, name).map_err(Into::into)
}

/// Look up table `name` of `schema` for a statement's catalog, refusing another session's
/// temporary table.
///
/// # Errors
/// As [`check`]; propagates storage errors.
pub fn catalog_lookup_table_in(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    schema: &str,
    name: &str,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Result<Option<nusadb_core::TableSchema>, Error> {
    check(engine, schema, own, superuser)?;
    engine
        .lookup_table_as_of_in(txn, schema, name)
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use nusadb_btree::BtreeEngine;
    use nusadb_core::engine::{ColumnDef, ColumnType};
    use nusadb_core::{IsolationLevel, TableId, TableSchema};

    use super::*;
    use crate::planner::{CommentObject, CommentPlan, DropIndexPlan, DropSchemaPlan};

    /// Record `name` as a live session's temporary schema, as a committed create leaves it.
    fn made(engine: &dyn StorageEngine, name: &str) {
        let txn = TxnId(u64::MAX);
        note_made(engine, txn, name);
        transaction_prepared(engine, txn);
    }

    fn code(r: Result<(), Error>) -> Option<String> {
        r.err().map(|e| e.sqlstate().to_owned())
    }

    #[test]
    fn only_a_live_schema_of_another_session_is_kept_out() {
        let engine = BtreeEngine::new();
        let elsewhere = BtreeEngine::new();
        made(&engine, "nusadb_temp_9001");
        let other = Some("nusadb_temp_9002");
        assert!(is_other_sessions(&engine, "nusadb_temp_9001", other));
        // The session's own schema, a statement with no session, a schema no session made (one an
        // earlier release let a user create), and the same name on another engine.
        assert!(!is_other_sessions(
            &engine,
            "nusadb_temp_9001",
            Some("nusadb_temp_9001")
        ));
        assert!(!is_other_sessions(&engine, "nusadb_temp_9001", None));
        assert!(!is_other_sessions(&engine, "nusadb_temp_9003", other));
        assert!(!is_other_sessions(&elsewhere, "nusadb_temp_9001", other));
        assert!(!is_other_sessions(&engine, "public", other));
        assert!(is_temporary(&engine, "nusadb_temp_9001"));
        assert!(!is_temporary(&engine, "nusadb_temp_9003"));
        // The server's own work on the schema, and only while it runs.
        assert!(as_server_work(|| !is_other_sessions(
            &engine,
            "nusadb_temp_9001",
            other
        )));
        assert!(is_other_sessions(&engine, "nusadb_temp_9001", other));
        note_gone(&engine, "nusadb_temp_9001");
        assert!(!is_other_sessions(&engine, "nusadb_temp_9001", other));
        assert!(!is_temporary(&engine, "nusadb_temp_9001"));
    }

    #[test]
    fn a_superuser_and_any_other_role_are_refused_with_their_own_codes() {
        let engine = BtreeEngine::new();
        made(&engine, "nusadb_temp_9101");
        let other = Some("nusadb_temp_9102");
        assert_eq!(
            code(check(&engine, "nusadb_temp_9101", other, || true)).as_deref(),
            Some("0A000")
        );
        assert_eq!(
            code(check(&engine, "nusadb_temp_9101", other, || false)).as_deref(),
            Some("42501")
        );
        assert_eq!(
            code(check_key(&engine, "nusadb_temp_9101.t", other, || false)).as_deref(),
            Some("42501")
        );
        // A bare name is the default schema's, whatever it starts with.
        assert!(check_key(&engine, "nusadb_temp_9101", other, || false).is_ok());
        assert!(
            check(
                &engine,
                "nusadb_temp_9101",
                Some("nusadb_temp_9101"),
                || false
            )
            .is_ok()
        );
        assert!(check(&engine, "nusadb_temp_9101", None, || false).is_ok());
    }

    #[test]
    fn a_search_path_and_a_parents_descendants_pass_over_another_sessions_schema() {
        let engine = BtreeEngine::new();
        made(&engine, "nusadb_temp_9201");
        let other = Some("nusadb_temp_9202");
        let path = vec!["nusadb_temp_9201".to_owned(), "public".to_owned()];
        assert_eq!(
            visible_search_path(&engine, path.clone(), other, || false),
            vec!["public".to_owned()]
        );
        assert_eq!(
            visible_search_path(&engine, path.clone(), other, || true),
            path
        );
        assert_eq!(
            visible_search_path(&engine, path.clone(), Some("nusadb_temp_9201"), || false),
            path
        );
        let below = vec![
            "nusadb_temp_9201.c".to_owned(),
            "c2".to_owned(),
            "nusadb_temp_9203.c".to_owned(),
        ];
        assert_eq!(
            visible_descendants(&engine, below.clone(), other),
            vec!["c2".to_owned(), "nusadb_temp_9203.c".to_owned()]
        );
        assert_eq!(visible_descendants(&engine, below.clone(), None), below);
    }

    #[test]
    fn partitions_and_keys_join_tables_of_one_persistence() {
        let engine = BtreeEngine::new();
        made(&engine, "nusadb_temp_9301");
        let temp = "nusadb_temp_9301";
        assert_eq!(
            code(require_partition_like_parent(&engine, temp, "public", "p")).as_deref(),
            Some("42809")
        );
        assert_eq!(
            code(require_partition_like_parent(&engine, "public", temp, "p")).as_deref(),
            Some("42809")
        );
        assert!(require_partition_like_parent(&engine, temp, temp, "p").is_ok());
        assert!(require_partition_like_parent(&engine, "public", "app", "p").is_ok());
        assert_eq!(
            code(require_reference_like_table(&engine, temp, "public")).as_deref(),
            Some("42P16")
        );
        assert_eq!(
            code(require_reference_like_table(&engine, "public", temp)).as_deref(),
            Some("42P16")
        );
        assert!(require_reference_like_table(&engine, temp, temp).is_ok());
        // A schema no session made is permanent, whatever its name.
        assert!(require_reference_like_table(&engine, "nusadb_temp_9399", "public").is_ok());
    }

    #[test]
    fn a_superuser_may_touch_the_catalog_entries_there_but_never_the_rows() {
        let engine = BtreeEngine::new();
        made(&engine, "nusadb_temp_9401");
        let other = Some("nusadb_temp_9402");
        let schema = "nusadb_temp_9401";
        // A statement that is not classified reads or writes rows.
        assert_eq!(
            code(check(&engine, schema, other, || true)).as_deref(),
            Some("0A000")
        );
        with_access(Access::Definition, || {
            assert!(check(&engine, schema, other, || true).is_ok());
            assert!(check_key(&engine, "nusadb_temp_9401.t", other, || true).is_ok());
            // Any other role has no access to the schema at all.
            assert_eq!(
                code(check(&engine, schema, other, || false)).as_deref(),
                Some("42501")
            );
            // A statement nested in it does what it does itself.
            with_access(Access::Data, || {
                assert_eq!(
                    code(check(&engine, schema, other, || true)).as_deref(),
                    Some("0A000")
                );
            });
            assert!(check(&engine, schema, other, || true).is_ok());
        });
        assert_eq!(
            code(check(&engine, schema, other, || true)).as_deref(),
            Some("0A000")
        );
        // A failure inside does not leave the access behind.
        let caught = std::panic::catch_unwind(|| with_access(Access::Definition, || panic!("x")));
        assert!(caught.is_err());
        assert_eq!(STATEMENT_ACCESS.get(), Access::Data);
    }

    #[test]
    fn statements_are_classified_by_what_they_do_with_what_they_name() {
        let of = |sql: &str| statement_access(&crate::parse(sql).unwrap());
        for sql in [
            "DROP TABLE s.t",
            "DROP INDEX i",
            "DROP VIEW s.v",
            "DROP SEQUENCE s.q",
            "DROP SCHEMA s CASCADE",
            "ALTER TABLE s.t RENAME TO u",
            "ALTER TABLE s.t RENAME COLUMN a TO b",
            "ALTER SCHEMA s OWNER TO r",
            "GRANT SELECT ON s.t TO r",
            "REVOKE ALL ON ALL TABLES IN SCHEMA s FROM r",
            "COMMENT ON TABLE s.t IS 'x'",
            "LOCK TABLE s.t",
            "ANALYZE s.t",
            "VACUUM s.t",
            "VACUUM (FULL, ANALYZE) s.t (a)",
            "REINDEX SCHEMA s",
            "CREATE VIEW v AS SELECT a FROM s.t",
        ] {
            assert_eq!(of(sql), Access::Definition, "{sql}");
        }
        // A list is analyzed and run statement by statement, each as what it is.
        let ast::Statement::Batch(list) = crate::parse("DROP TABLE IF EXISTS s.t, u").unwrap()
        else {
            panic!("a list of tables to drop is a list of statements");
        };
        assert!(
            list.iter()
                .all(|stmt| statement_access(stmt) == Access::Definition)
        );
        for sql in [
            "SELECT a FROM s.t",
            "INSERT INTO s.t VALUES (1)",
            "TRUNCATE s.t",
            "ALTER TABLE s.t ADD COLUMN b INT",
            "ALTER TABLE s.t OWNER TO r",
            "ALTER SEQUENCE s.q RESTART WITH 5",
            "REINDEX TABLE s.t",
            "REINDEX INDEX s.i",
            "CREATE TABLE u AS SELECT a FROM s.t",
            "CREATE MATERIALIZED VIEW m AS SELECT a FROM s.t",
            "CREATE TABLE u (a INT REFERENCES s.t (a))",
            "CREATE INDEX i ON s.t (a)",
            "COPY s.t TO STDOUT",
            "EXPLAIN SELECT a FROM s.t",
        ] {
            assert_eq!(of(sql), Access::Data, "{sql}");
        }
    }

    #[test]
    fn plans_are_classified_as_the_statements_they_came_from() {
        let table = TableSchema {
            id: TableId(1),
            schema: "s".to_owned(),
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "a".to_owned(),
                ty: ColumnType::Int,
                nullable: true,
            }],
        };
        let definition = [
            PhysicalPlan::DropIndex(DropIndexPlan {
                schema: None,
                name: "i".to_owned(),
                if_exists: false,
            }),
            PhysicalPlan::DropSchema(DropSchemaPlan {
                name: "s".to_owned(),
                if_exists: false,
                cascade: true,
            }),
            PhysicalPlan::Comment(CommentPlan {
                target: CommentObject::Schema {
                    name: "s".to_owned(),
                },
                comment: None,
            }),
            PhysicalPlan::LockTable {
                tables: vec![table.clone()],
                mode: ast::LockMode::AccessExclusive,
            },
            PhysicalPlan::Reindex(ast::ReindexTarget::Schema("s".to_owned())),
            PhysicalPlan::AlterTable(AlterTablePlan::Apply {
                table: table.clone(),
                op: AlterColumnOp::RenameColumn {
                    index: 0,
                    to: "b".to_owned(),
                },
            }),
            PhysicalPlan::AnalyzeAll,
            PhysicalPlan::Vacuum(ast::VacuumOptions {
                full: false,
                analyze: true,
            }),
        ];
        for plan in &definition {
            assert_eq!(plan_access(plan), Access::Definition, "{plan:?}");
        }
        let data = [
            PhysicalPlan::Reindex(ast::ReindexTarget::Table {
                schema: Some("s".to_owned()),
                name: "t".to_owned(),
            }),
            PhysicalPlan::AlterTable(AlterTablePlan::Apply {
                table,
                op: AlterColumnOp::SetNotNull { index: 0 },
            }),
            PhysicalPlan::Commit { chain: false },
            PhysicalPlan::ShowTables,
        ];
        for plan in &data {
            assert_eq!(plan_access(plan), Access::Data, "{plan:?}");
        }
    }

    #[test]
    fn a_schema_is_recorded_only_while_the_transaction_that_made_it_may_still_keep_it() {
        let engine = BtreeEngine::new();
        // Rolled back: the schema never existed for anyone, and its name is no session's.
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        engine.create_temp_schema(txn, "nusadb_temp_9501").unwrap();
        note_made(&engine, txn, "nusadb_temp_9501");
        assert!(is_temporary(&engine, "nusadb_temp_9501"));
        super::super::deferred::rollback(&engine, txn).unwrap();
        assert!(!is_temporary(&engine, "nusadb_temp_9501"));
        // Committed: recorded until its session ends.
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        engine.create_temp_schema(txn, "nusadb_temp_9502").unwrap();
        note_made(&engine, txn, "nusadb_temp_9502");
        super::super::deferred::commit(&engine, txn).unwrap();
        assert!(is_temporary(&engine, "nusadb_temp_9502"));
        // A transaction that made nothing touches nothing.
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        super::super::deferred::rollback(&engine, txn).unwrap();
        assert!(is_temporary(&engine, "nusadb_temp_9502"));
        note_gone(&engine, "nusadb_temp_9502");
        assert!(!is_temporary(&engine, "nusadb_temp_9502"));
        assert!(
            MADE_BY
                .lock()
                .unwrap()
                .keys()
                .all(|(key, _)| *key != engine_key(&engine))
        );
    }
}
