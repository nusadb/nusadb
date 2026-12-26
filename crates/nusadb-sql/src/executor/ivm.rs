//! Incremental view maintenance for materialized views.
//!
//! For a materialized view whose body is a single-table projection + filter (the IVM-eligible shape
//! the analyzer marks via `ivm_base`), each base row contributes exactly one view row, so the view is
//! a *bag* of projected rows in bijection with the filtered base rows. That makes maintenance exact:
//! a base insert appends the projected row (when it passes the filter), and a base delete removes one
//! matching projected row — leaving the view byte-for-byte what a full `REFRESH` would produce, but
//! without rescanning the base table.
//!
//! Eligible views are recorded in an engine-scoped `nusadb_ivm_bases` catalog by the identity of
//! the view's backing table and of its base table, so a table of the same name in another schema,
//! or a session's temporary one, never feeds the view. The DML executor calls [`maintain_on_change`]
//! with the table it wrote after writing base rows; views over other shapes (joins, aggregates, …)
//! are simply not registered and stay full-refresh-only. Maintenance writes the view's backing
//! table directly (not through the DML path), so it never re-fires triggers or cascades into other
//! views. It resolves the view's stored definition, and projects each row, on behalf of the view's
//! owner, with an unqualified name looked up only in the base table's schema, and the body of a
//! function the definition calls resolving its names through the search path the view was created
//! under. A view that can no longer be maintained row by row is let go instead, and the write goes
//! ahead: when row-level security on the base applies to the owner, or when the definition no longer
//! reads the base table alone (a permanent table inherits from it or is a partition of it). It is
//! then refreshed like any other materialized view.
//!
//! An earlier release recorded the base by bare name in `nusadb_ivm_views`. Rows are still written
//! there for a base in the default schema, so that release keeps maintaining the view after a
//! downgrade; [`settle_incremental_views`] turns the rows it left into identities as a database
//! opens, when the table they name can be told apart.
#![allow(clippy::wildcard_imports)]

use super::*;
use crate::planner::{IvmBase, LogicalPlan, SelectPlan};

/// Engine-scoped catalog of an earlier release: `(view name, base table name)` text columns.
const IVM_CATALOG: &str = "nusadb_ivm_views";

/// The two-text-column schema of [`IVM_CATALOG`].
const IVM_CATALOG_SCHEMA: [ColumnType; 2] = [ColumnType::Text, ColumnType::Text];

/// Engine-scoped catalog of incrementally maintained views: `(view name, backing table id, base
/// table id, base schema, base name)`.
const IVM_BASES: &str = "nusadb_ivm_bases";

/// The schema of [`IVM_BASES`].
const IVM_BASES_SCHEMA: [ColumnType; 5] = [
    ColumnType::Text,
    ColumnType::Int,
    ColumnType::Int,
    ColumnType::Text,
    ColumnType::Text,
];

/// One incrementally maintained view, as [`IVM_BASES`] records it.
#[derive(Debug, Clone)]
pub(super) struct Registration {
    /// The view's name (the name of its backing table, in the default schema).
    pub name: String,
    /// The id of the view's backing table.
    view_id: nusadb_core::TableId,
    /// The table the view follows.
    pub base: IvmBase,
}

/// Look up the legacy catalog, creating it (lazily) if it does not exist yet.
fn ensure_ivm_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, IVM_CATALOG)? {
        return Ok(schema.id);
    }
    let columns = ["name", "base_table"]
        .into_iter()
        .map(|name| ColumnDef {
            name: name.to_owned(),
            ty: ColumnType::Text,
            nullable: false,
        })
        .collect();
    let def = TableDef {
        schema: "public".to_owned(),
        name: IVM_CATALOG.to_owned(),
        columns,
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// Look up [`IVM_BASES`], creating it (lazily) if it does not exist yet.
fn ensure_bases_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, IVM_BASES)? {
        return Ok(schema.id);
    }
    let columns = ["name", "view_id", "base_id", "base_schema", "base_name"]
        .into_iter()
        .zip(IVM_BASES_SCHEMA)
        .map(|(name, ty)| ColumnDef {
            name: name.to_owned(),
            ty,
            nullable: false,
        })
        .collect();
    let def = TableDef {
        schema: "public".to_owned(),
        name: IVM_BASES.to_owned(),
        columns,
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// A table id as the catalog stores it.
fn id_value(id: nusadb_core::TableId) -> Result<ast::Value, Error> {
    i64::try_from(id.0)
        .map(ast::Value::Int)
        .map_err(|_| Error::Internal(format!("table id {} out of range", id.0)))
}

/// Record that materialized view `name`, whose backing table is `view_id`, is incrementally
/// maintained from `base`.
pub(super) fn register_ivm_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    view_id: nusadb_core::TableId,
    base: &IvmBase,
) -> Result<(), Error> {
    unregister_ivm_view(engine, txn, name)?;
    let cat = ensure_bases_catalog(engine, txn)?;
    let row = [
        ast::Value::Text(name.to_owned()),
        id_value(view_id)?,
        id_value(base.id)?,
        ast::Value::Text(base.schema.clone()),
        ast::Value::Text(base.name.clone()),
    ];
    engine.insert(txn, cat, &row::encode(&row, &IVM_BASES_SCHEMA)?)?;
    // The earlier release knows a base and a view by their bare names, which is right only in the
    // default schema; a view over another schema's table, or of another schema, is left to that
    // release's REFRESH.
    if base.schema == nusadb_core::PUBLIC_SCHEMA && !name.contains('.') {
        let legacy = ensure_ivm_catalog(engine, txn)?;
        let row = [
            ast::Value::Text(name.to_owned()),
            ast::Value::Text(base.name.clone()),
        ];
        engine.insert(txn, legacy, &row::encode(&row, &IVM_CATALOG_SCHEMA)?)?;
    }
    Ok(())
}

/// Delete the rows of `catalog` (decoded with `schema`) whose first column is `name`, returning
/// whether one was deleted.
fn delete_named(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    schema: &[ColumnType],
    name: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, schema)?;
        if matches!(row.first(), Some(ast::Value::Text(n)) if n == name) {
            victims.push(tid);
        }
    }
    drop(scan);
    let removed = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(removed)
}

/// Stop maintaining view `name` (on `DROP`, or before it is registered again), returning whether
/// it was registered.
pub(super) fn unregister_ivm_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<bool, Error> {
    let current = delete_named(engine, txn, IVM_BASES, &IVM_BASES_SCHEMA, name)?;
    let legacy = delete_named(engine, txn, IVM_CATALOG, &IVM_CATALOG_SCHEMA, name)?;
    Ok(current || legacy)
}

/// Stop maintaining every view that follows the table `base`, as the table is dropped: the views
/// keep their rows, and a later table of the same name does not feed them.
pub(super) fn forget_base(
    engine: &dyn StorageEngine,
    txn: TxnId,
    base: nusadb_core::TableId,
) -> Result<(), Error> {
    for view in registrations(engine, txn)? {
        if view.base.id == base {
            unregister_ivm_view(engine, txn, &view.name)?;
        }
    }
    Ok(())
}

/// Every view [`IVM_BASES`] records.
fn registrations(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Registration>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, IVM_BASES)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &IVM_BASES_SCHEMA)?;
        if let [
            ast::Value::Text(name),
            ast::Value::Int(view_id),
            ast::Value::Int(base_id),
            ast::Value::Text(schema),
            ast::Value::Text(base),
        ] = row.as_slice()
            && let (Ok(view_id), Ok(base_id)) = (u64::try_from(*view_id), u64::try_from(*base_id))
        {
            out.push(Registration {
                name: name.clone(),
                view_id: nusadb_core::TableId(view_id),
                base: IvmBase {
                    id: nusadb_core::TableId(base_id),
                    schema: schema.clone(),
                    name: base.clone(),
                },
            });
        }
    }
    Ok(out)
}

/// The registration of view `name`, if it is incrementally maintained.
pub(super) fn registration_of(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<Registration>, Error> {
    Ok(registrations(engine, txn)?
        .into_iter()
        .find(|view| view.name == name))
}

/// Maintain the derived structures over `base` for one statement's row delta: every registered
/// materialized view, then every `USING hnsw` vector index (whose persisted graph is refreshed so a
/// restart still loads it). The fast path (no view and no vector index over this table) costs a
/// catalog lookup each.
pub(super) fn maintain_on_change(
    base: &TableSchema,
    inserted: &[Row],
    deleted: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if inserted.is_empty() && deleted.is_empty() {
        return Ok(());
    }
    for view in views_for_base(engine, txn, base)? {
        maintain_one(&view, inserted, deleted, engine, txn)?;
    }
    // Keep each vector index's graph (and its persisted blob) current with the same row change.
    super::ops::maintain_vector_indexes_on_change(base, engine, txn)?;
    Ok(())
}

/// Whether any view is registered over `base`: the signal that an `UPDATE` must capture the old
/// row image so the delete side of the delta can be computed.
pub(super) fn has_views_for_base(
    engine: &dyn StorageEngine,
    txn: TxnId,
    base: &TableSchema,
) -> Result<bool, Error> {
    Ok(!views_for_base(engine, txn, base)?.is_empty())
}

/// The views registered over `base`: the table itself, as it is now named.
fn views_for_base(
    engine: &dyn StorageEngine,
    txn: TxnId,
    base: &TableSchema,
) -> Result<Vec<Registration>, Error> {
    Ok(registrations(engine, txn)?
        .into_iter()
        .filter(|view| {
            view.base.id == base.id
                && view.base.schema == base.schema
                && view.base.name == base.name
        })
        .collect())
}

/// How an incrementally maintained view is kept up to date as its base table is written.
pub(super) enum Upkeep {
    /// Apply each written row through `select`, the view's definition as its `owner` resolves it,
    /// acting as the owner.
    Maintain {
        /// The analyzed definition.
        select: Box<SelectPlan>,
        /// The view's owner.
        owner: String,
    },
    /// The view can no longer be maintained row by row, for the reason given: it is refreshed
    /// instead.
    Stop(String),
}

impl IvmBase {
    /// The base as a table the view's body reads.
    pub(super) fn bound(&self) -> crate::planner::BoundTable {
        crate::planner::BoundTable {
            id: self.id,
            schema: self.schema.clone(),
            name: self.name.clone(),
        }
    }
}

/// Resolve the stored definition `def_sql` of the incrementally maintained view `view` on behalf
/// of the view's owner, with an unqualified name looked up in the base table's schema alone, and
/// decide whether the view can still be maintained. The body of a function the definition calls
/// resolves its names through the search path recorded for the view when it was created, never
/// through the search path or the temporary tables of the session writing the base table, so a
/// writer neither changes what the view computes nor ends its maintenance.
///
/// It cannot when row-level security on the base applies to the owner: a policy decides per
/// session and may read other tables, so no row-by-row upkeep reproduces what the owner's refresh
/// would read. Nor when the definition no longer reads the base table alone, as when a permanent
/// table inherits from it or is a partition of it: a query on the base reads that table's rows too,
/// and writing it does not reach the view. A session's temporary child is read by that session
/// alone, and is passed over.
///
/// # Errors
/// What analyzing the definition as the owner raises (`42501` when the owner has lost access to the
/// table, `42883` when a name in a called function's body no longer resolves through the recorded
/// path); storage errors.
pub(super) fn upkeep(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: &Registration,
    def_sql: &str,
) -> Result<Upkeep, Error> {
    let owner = crate::rbac::object_owner(
        engine,
        txn,
        ast::ObjectKind::Table,
        &super::matview_owner_key(engine, txn, &view.name)?,
    )?;
    let base = crate::analyzer::qualified_display(&view.base.schema, &view.base.name);
    if super::rls_table_enabled(engine, txn, &view.base.schema, &view.base.name)?
        && !crate::rbac::ResolvedSession::resolve(engine, txn, &owner)?.is_superuser()
    {
        return Ok(Upkeep::Stop(format!(
            "row-level security on \"{base}\" applies to its owner \"{owner}\""
        )));
    }
    // The functions the body calls are the ones recorded when it was made.
    let functions = super::routine_deps::recorded_names(
        engine,
        txn,
        super::routine_deps::Kind::MaterializedView,
        "",
        "",
        &view.name,
    )?
    .with_types_of(&super::matview_types(engine, txn, &view.name)?);
    // The body of a function the definition calls resolves its names through the search path the
    // view was created under, as its owner's `REFRESH` under that path does, never through the
    // path of the session writing the base table.
    let bodies = super::matview_search_path(engine, txn, &view.name)?;
    let catalog = ExecCatalog::for_stored_definition(
        engine,
        txn,
        owner.clone(),
        vec![view.base.schema.clone()],
    )
    .passing_over_temporary_descendants()
    .binding(functions)
    .resolving_bodies_through(bodies);
    let analyzed = session_ctx::acting_as(&owner, || {
        crate::analyzer::reading_stored_text(true, || {
            crate::analyze(crate::parse(def_sql)?, &catalog)
        })
    })?;
    match analyzed {
        LogicalPlan::Select(select)
            if crate::analyzer::ivm_base_table(&select).is_some_and(|b| b.id == view.base.id) =>
        {
            Ok(Upkeep::Maintain { select, owner })
        },
        _ => Ok(Upkeep::Stop(format!(
            "its definition no longer reads \"{base}\" alone (a table inherits from it, or is a \
             partition of it)"
        ))),
    }
}

/// Stop maintaining `view` row by row, for `reason`, and say so to the statement's session. The
/// view keeps its rows; `REFRESH` brings it up to date, and creating it again `WITH (incremental =
/// true)` maintains it again where that is possible.
fn stop(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: &Registration,
    reason: &str,
) -> Result<(), Error> {
    unregister_ivm_view(engine, txn, &view.name)?;
    crate::notice::raise(
        crate::notice::Severity::Warning,
        "01000",
        format!(
            "materialized view \"{0}\" is no longer maintained incrementally: {reason}; REFRESH \
             MATERIALIZED VIEW {0} brings it up to date",
            view.name
        ),
    );
    Ok(())
}

/// After a `REFRESH` of the incrementally maintained `view`, stop maintaining it when it no longer
/// can be (see [`upkeep`]).
///
/// # Errors
/// As [`upkeep`].
pub(super) fn keep_or_stop(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: &Registration,
    def_sql: &str,
) -> Result<(), Error> {
    match upkeep(engine, txn, view, def_sql)? {
        Upkeep::Maintain { .. } => Ok(()),
        Upkeep::Stop(reason) => stop(engine, txn, view, &reason),
    }
}

/// Stop maintaining every view over `schema.table` whose owner its row-level security applies to,
/// as it is enabled.
///
/// # Errors
/// Storage errors.
pub(super) fn stop_where_policies_apply(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<(), Error> {
    let Some(base) = engine.lookup_table_as_of_in(txn, schema, table)? else {
        return Ok(());
    };
    for view in registrations(engine, txn)? {
        if view.base.id != base.id {
            continue;
        }
        let owner = crate::rbac::object_owner(
            engine,
            txn,
            ast::ObjectKind::Table,
            &super::matview_owner_key(engine, txn, &view.name)?,
        )?;
        if !crate::rbac::ResolvedSession::resolve(engine, txn, &owner)?.is_superuser() {
            let reason = format!(
                "row-level security on \"{}\" applies to its owner \"{owner}\"",
                crate::analyzer::qualified_display(schema, table)
            );
            stop(engine, txn, &view, &reason)?;
        }
    }
    Ok(())
}

/// As a table comes to inherit from `ancestors` (catalog keys), stop maintaining every view over
/// one of them whose definition now reads more than its base (see [`upkeep`]); one that reads its
/// base with `ONLY` stays maintained.
///
/// # Errors
/// As [`upkeep`].
pub(super) fn stop_over_ancestors(
    engine: &dyn StorageEngine,
    txn: TxnId,
    ancestors: &[String],
) -> Result<(), Error> {
    for view in registrations(engine, txn)? {
        let base = crate::analyzer::qualified_display(&view.base.schema, &view.base.name);
        if !ancestors.contains(&base) {
            continue;
        }
        if let Some(def_sql) =
            super::load_view_def(engine, txn, super::MATVIEW_CATALOG, &view.name)?
        {
            keep_or_stop(engine, txn, &view, &def_sql)?;
        }
    }
    Ok(())
}

/// Apply the base-row delta to one view: re-derive its filter + projection from the stored definition,
/// then append projected inserts and remove one matching projected row per delete. A view that can
/// no longer be maintained (see [`upkeep`]) is let go instead, and the write goes ahead.
fn maintain_one(
    view: &Registration,
    inserted: &[Row],
    deleted: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(def_sql) = super::load_view_def(engine, txn, super::MATVIEW_CATALOG, &view.name)?
    else {
        return Ok(()); // The view was dropped; nothing to maintain.
    };
    let (select, owner) = match upkeep(engine, txn, view, &def_sql)? {
        Upkeep::Maintain { select, owner } => (select, owner),
        Upkeep::Stop(reason) => return stop(engine, txn, view, &reason),
    };
    let Some(backing) = super::matview_table(engine, txn, &view.name)? else {
        return Ok(());
    };
    if backing.id != view.view_id {
        return Ok(());
    }
    let schema = column_types(&backing);

    // The rows are projected on behalf of the owner, as its refresh would project them.
    session_ctx::acting_as(&owner, || -> Result<(), Error> {
        // Deletes first, so a delete + re-insert of an identical projected row in the same
        // statement does not remove the freshly-inserted copy.
        for base_row in deleted {
            if let Some(view_row) = project_if_match(&select, base_row)? {
                delete_one_matching(engine, txn, backing.id, &schema, &view_row)?;
            }
        }
        // Maintain the backing table's indexes for appended rows: a matview can carry explicit
        // indexes, and an index scan must not miss incrementally-added rows.
        let index_targets = super::dml::secondary_index_targets(&backing, engine, txn)?;
        for base_row in inserted {
            if let Some(view_row) = project_if_match(&select, base_row)? {
                let tid = engine.insert(txn, backing.id, &row::encode(&view_row, &schema)?)?;
                super::dml::insert_into_indexes(&index_targets, &view_row, tid, engine, txn)?;
            }
        }
        Ok(())
    })
}

/// Project a base row to its view row if it passes the view's filter; `None` if the filter rejects it.
fn project_if_match(select: &SelectPlan, base_row: &Row) -> Result<Option<Row>, Error> {
    let matches = match &select.filter {
        None => true,
        Some(filter) => eval::eval(filter, base_row)? == ast::Value::Bool(true),
    };
    if !matches {
        return Ok(None);
    }
    let view_row = select
        .projection
        .iter()
        .map(|p| eval::eval(&p.expr, base_row))
        .collect::<Result<Row, _>>()?;
    Ok(Some(view_row))
}

/// Delete one backing row equal to `view_row` (bag semantics: remove a single occurrence).
///
/// A row identical to `view_row` is taken first. Failing that, a row equal to it column by column
/// under [`eval::compare`], the equality `=`, DISTINCT and GROUP BY use: a stored row decodes at its
/// backing column's type, which need not be the projected value's (a `jsonb` expression has a
/// `json` backing column and reads back as `json`), and a row an earlier release wrote holds a
/// `json` value in another text than the one the expression gives now, though the same value.
fn delete_one_matching(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table_id: nusadb_core::TableId,
    schema: &[ColumnType],
    view_row: &[ast::Value],
) -> Result<(), Error> {
    let mut equal = None;
    let mut scan = engine.scan(txn, table_id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let stored = row::decode(&bytes, schema)?;
        if stored == view_row {
            equal = Some(tid);
            break;
        }
        if equal.is_none()
            && stored.len() == view_row.len()
            && stored
                .iter()
                .zip(view_row)
                .all(|(a, b)| eval::compare(a, b) == std::cmp::Ordering::Equal)
        {
            equal = Some(tid);
        }
    }
    drop(scan);
    if let Some(tid) = equal {
        engine.delete(txn, table_id, tid)?;
    }
    Ok(())
}

/// What [`settle_incremental_views`] did as a database opened.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SettledViews {
    /// Views an earlier release recorded by the bare name of their base table, now recorded by the
    /// table's identity, as `(view, schema.table)`.
    pub recorded: Vec<(String, String)>,
    /// Views no longer maintained incrementally, with the reason. Each keeps its rows; `REFRESH`
    /// brings it up to date, and creating it again `WITH (incremental = true)` maintains it again.
    pub stopped: Vec<(String, String)>,
}

/// Check every incrementally maintained view as a database opens, before any session reaches it.
///
/// A view recorded by identity stays maintained while its backing table and its base table are
/// still the ones recorded. One that an earlier release recorded by the bare name of its base table
/// is recorded by identity when the table can be told apart: its stored definition names the table
/// with its schema, or one table only carries the name. Otherwise, and when a recorded table is
/// gone, the view is no longer maintained, rather than being fed by a table it was not created
/// over. Nothing else changes: a view keeps its rows.
///
/// # Errors
/// Propagates storage errors; the transaction is rolled back, so nothing changed and no view the
/// earlier release recorded is maintained until a later open settles it.
pub fn settle_incremental_views(engine: &dyn StorageEngine) -> Result<SettledViews, Error> {
    let has_catalog = |name: &str| -> Result<bool, Error> {
        Ok(engine
            .lookup_table_in(nusadb_core::PUBLIC_SCHEMA, name)?
            .is_some())
    };
    if !has_catalog(IVM_BASES)? && !has_catalog(IVM_CATALOG)? {
        return Ok(SettledViews::default());
    }
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    let result = settle_in(engine, txn);
    match result {
        Ok(settled) => {
            super::deferred::commit(engine, txn)?;
            Ok(settled)
        },
        Err(e) => {
            let _ = super::deferred::rollback(engine, txn);
            Err(e)
        },
    }
}

/// [`settle_incremental_views`] inside `txn`.
fn settle_in(engine: &dyn StorageEngine, txn: TxnId) -> Result<SettledViews, Error> {
    let mut settled = SettledViews::default();
    let mut kept = std::collections::HashSet::new();
    // Why a registration was let go, by view; the earlier release's row for the view may still
    // record it again below.
    let mut let_go: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for view in registrations(engine, txn)? {
        match registration_problem(engine, txn, &view)? {
            None => {
                kept.insert(view.name);
            },
            Some(reason) => {
                delete_named(engine, txn, IVM_BASES, &IVM_BASES_SCHEMA, &view.name)?;
                let_go.insert(view.name, reason);
            },
        }
    }
    for row in super::ddl::scan_text_catalog(engine, txn, IVM_CATALOG, &[2])? {
        let [name, base] = row.as_slice() else {
            continue;
        };
        if kept.contains(name) {
            continue;
        }
        match legacy_base(engine, txn, name, base)? {
            Ok((view_id, found)) => {
                let cat = ensure_bases_catalog(engine, txn)?;
                let row = [
                    ast::Value::Text(name.clone()),
                    id_value(view_id)?,
                    id_value(found.id)?,
                    ast::Value::Text(found.schema.clone()),
                    ast::Value::Text(found.name.clone()),
                ];
                engine.insert(txn, cat, &row::encode(&row, &IVM_BASES_SCHEMA)?)?;
                kept.insert(name.clone());
                let_go.remove(name);
                settled
                    .recorded
                    .push((name.clone(), format!("{}.{}", found.schema, found.name)));
            },
            Err(reason) => {
                delete_named(engine, txn, IVM_CATALOG, &IVM_CATALOG_SCHEMA, name)?;
                if super::load_view_def(engine, txn, super::MATVIEW_CATALOG, name)?.is_some() {
                    let reason = let_go.remove(name).unwrap_or(reason);
                    settled.stopped.push((name.clone(), reason));
                }
            },
        }
    }
    for (name, reason) in let_go {
        if super::load_view_def(engine, txn, super::MATVIEW_CATALOG, &name)?.is_some() {
            settled.stopped.push((name, reason));
        }
    }
    Ok(settled)
}

/// Why the registration `view` no longer holds, or `None` when its view and base table are still
/// the ones it records.
fn registration_problem(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: &Registration,
) -> Result<Option<String>, Error> {
    let backing = super::matview_table(engine, txn, &view.name)?;
    if backing.as_ref().map(|t| t.id) != Some(view.view_id)
        || super::load_view_def(engine, txn, super::MATVIEW_CATALOG, &view.name)?.is_none()
    {
        return Ok(Some("the view was dropped or replaced".to_owned()));
    }
    let base = engine.lookup_table_by_id_as_of(txn, view.base.id)?;
    if !base.is_some_and(|t| t.schema == view.base.schema && t.name == view.base.name) {
        return Ok(Some(format!(
            "its base table {}.{} is gone",
            view.base.schema, view.base.name
        )));
    }
    Ok(None)
}

/// The backing table id and the base table of view `name`, which an earlier release recorded over
/// the base table named `base`, or why the table cannot be told apart.
fn legacy_base(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    base: &str,
) -> Result<Result<(nusadb_core::TableId, IvmBase), String>, Error> {
    let Some(def_sql) = super::load_view_def(engine, txn, super::MATVIEW_CATALOG, name)? else {
        return Ok(Err("the view was dropped".to_owned()));
    };
    let Some(backing) = super::matview_table(engine, txn, name)? else {
        return Ok(Err("the view was dropped".to_owned()));
    };
    // A called function's body resolves as it does in the view's maintenance.
    let bodies = super::matview_search_path(engine, txn, name)?;
    let read_by = |path: Vec<String>| -> Option<IvmBase> {
        let catalog = ExecCatalog::for_stored_definition(
            engine,
            txn,
            crate::BOOTSTRAP_SUPERUSER.to_owned(),
            path,
        )
        .resolving_bodies_through(bodies.clone());
        let parsed = crate::parse(&def_sql).ok()?;
        match crate::analyze(parsed, &catalog).ok()? {
            LogicalPlan::Select(select) => select.table.map(|t| IvmBase {
                id: t.id,
                schema: t.schema,
                name: t.name,
            }),
            _ => None,
        }
    };
    // With no schema to look an unqualified name up in, only a definition that names the table
    // with its schema resolves.
    if let Some(found) = read_by(Vec::new())
        && found.name == base
    {
        return Ok(Ok((backing.id, found)));
    }
    let namesakes: Vec<String> = engine
        .list_tables_qualified_as_of(txn)?
        .into_iter()
        .filter(|(_, table)| table == base)
        .map(|(schema, _)| schema)
        .collect();
    let [schema] = namesakes.as_slice() else {
        return Ok(Err(if namesakes.is_empty() {
            format!("its base table {base} is gone")
        } else {
            format!(
                "its base table was recorded by the bare name {base}, which more than one schema \
                 has, so it cannot be told which one it follows"
            )
        }));
    };
    match read_by(vec![schema.clone()]) {
        Some(found) if found.name == base && &found.schema == schema => Ok(Ok((backing.id, found))),
        _ => Ok(Err(format!(
            "its definition no longer reads its base table {schema}.{base}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::panic,
        reason = "a test asserts by panicking"
    )]

    use nusadb_btree::BtreeEngine;

    use super::*;
    use crate::{Catalog, analyze, parse, plan};

    struct Cat<'a>(&'a dyn StorageEngine);
    impl Catalog for Cat<'_> {
        nusadb_test_utils::catalog_answers_as_superuser!(crate);
        fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table(name).map_err(Into::into)
        }
        fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
            self.0.lookup_table_in(schema, name).map_err(Into::into)
        }
    }

    fn ok(engine: &dyn StorageEngine, sql: &str) -> ExecutionResult {
        let logical = analyze(parse(sql).unwrap(), &Cat(engine)).unwrap();
        crate::execute(plan(logical), engine).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    /// The single integer column of `view`, sorted.
    fn values(engine: &dyn StorageEngine, view: &str) -> Vec<i64> {
        let ExecutionResult::Rows { rows, .. } = ok(engine, &format!("SELECT x FROM {view}"))
        else {
            panic!("no rows");
        };
        let mut out: Vec<i64> = rows
            .into_iter()
            .map(|row| match row.first() {
                Some(ast::Value::Int(x)) => *x,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        out.sort_unstable();
        out
    }

    /// Leave the catalogs as an earlier release does: view `view` recorded over the bare name
    /// `base` only.
    fn as_earlier_release(engine: &dyn StorageEngine, view: &str, base: &str) {
        let txn = engine
            .begin(nusadb_core::IsolationLevel::default())
            .unwrap();
        unregister_ivm_view(engine, txn, view).unwrap();
        let legacy = ensure_ivm_catalog(engine, txn).unwrap();
        let row = [
            ast::Value::Text(view.to_owned()),
            ast::Value::Text(base.to_owned()),
        ];
        engine
            .insert(
                txn,
                legacy,
                &row::encode(&row, &IVM_CATALOG_SCHEMA).unwrap(),
            )
            .unwrap();
        super::super::deferred::commit(engine, txn).unwrap();
    }

    #[test]
    fn a_base_named_by_one_table_only_is_recorded_by_identity() {
        let engine = BtreeEngine::new();
        ok(&engine, "CREATE TABLE t (x INT)");
        ok(
            &engine,
            "CREATE MATERIALIZED VIEW mv WITH (incremental = true) AS SELECT x FROM t",
        );
        as_earlier_release(&engine, "mv", "t");
        ok(&engine, "INSERT INTO t VALUES (1)");
        assert!(
            values(&engine, "mv").is_empty(),
            "not maintained before it is settled"
        );
        let settled = settle_incremental_views(&engine).unwrap();
        assert_eq!(settled.recorded, [("mv".to_owned(), "public.t".to_owned())]);
        assert!(settled.stopped.is_empty());
        ok(&engine, "INSERT INTO t VALUES (2)");
        assert_eq!(values(&engine, "mv"), [2]);
        // Settled once: a second open has nothing to do.
        assert_eq!(
            settle_incremental_views(&engine).unwrap(),
            SettledViews::default()
        );
    }

    #[test]
    fn a_base_name_two_schemas_carry_is_not_guessed() {
        let engine = BtreeEngine::new();
        ok(&engine, "CREATE SCHEMA app");
        ok(&engine, "CREATE TABLE t (x INT)");
        ok(&engine, "CREATE TABLE app.t (x INT)");
        ok(
            &engine,
            "CREATE MATERIALIZED VIEW mv WITH (incremental = true) AS SELECT x FROM t",
        );
        ok(
            &engine,
            "CREATE MATERIALIZED VIEW mq WITH (incremental = true) AS SELECT x FROM app.t",
        );
        as_earlier_release(&engine, "mv", "t");
        as_earlier_release(&engine, "mq", "t");
        let settled = settle_incremental_views(&engine).unwrap();
        // A definition that names its schema is told apart; a bare name is not.
        assert_eq!(settled.recorded, [("mq".to_owned(), "app.t".to_owned())]);
        assert_eq!(settled.stopped.len(), 1);
        assert_eq!(settled.stopped[0].0, "mv");
        ok(&engine, "INSERT INTO t VALUES (1)");
        ok(&engine, "INSERT INTO app.t VALUES (2)");
        assert!(values(&engine, "mv").is_empty());
        assert_eq!(values(&engine, "mq"), [2]);
        assert_eq!(
            settle_incremental_views(&engine).unwrap(),
            SettledViews::default()
        );
    }

    #[test]
    fn a_definition_that_no_longer_reads_the_recorded_table_is_not_maintained() {
        let engine = BtreeEngine::new();
        ok(&engine, "CREATE SCHEMA app");
        ok(&engine, "CREATE TABLE t (x INT)");
        ok(&engine, "CREATE TABLE app.t (x INT)");
        ok(
            &engine,
            "CREATE MATERIALIZED VIEW mv WITH (incremental = true) AS SELECT x FROM public.t",
        );
        // Record the view as following `app.t`, which its definition does not read.
        let app_t = engine.lookup_table_in("app", "t").unwrap().unwrap();
        let txn = engine
            .begin(nusadb_core::IsolationLevel::default())
            .unwrap();
        let mut view = registration_of(&engine, txn, "mv").unwrap().unwrap();
        view.base = IvmBase {
            id: app_t.id,
            schema: "app".to_owned(),
            name: "t".to_owned(),
        };
        delete_named(&engine, txn, IVM_BASES, &IVM_BASES_SCHEMA, "mv").unwrap();
        let cat = ensure_bases_catalog(&engine, txn).unwrap();
        let row = [
            ast::Value::Text(view.name.clone()),
            id_value(view.view_id).unwrap(),
            id_value(view.base.id).unwrap(),
            ast::Value::Text(view.base.schema),
            ast::Value::Text(view.base.name),
        ];
        engine
            .insert(txn, cat, &row::encode(&row, &IVM_BASES_SCHEMA).unwrap())
            .unwrap();
        super::super::deferred::commit(&engine, txn).unwrap();
        let logical = analyze(
            parse("INSERT INTO app.t VALUES (1)").unwrap(),
            &Cat(&engine),
        )
        .unwrap();
        // The write goes ahead, and the view is no longer maintained.
        crate::execute(plan(logical), &engine).unwrap();
        assert!(values(&engine, "mv").is_empty());
        let txn = engine
            .begin(nusadb_core::IsolationLevel::default())
            .unwrap();
        assert!(registration_of(&engine, txn, "mv").unwrap().is_none());
        super::super::deferred::commit(&engine, txn).unwrap();
    }

    #[test]
    fn a_registration_whose_tables_changed_is_let_go() {
        let engine = BtreeEngine::new();
        ok(&engine, "CREATE TABLE t (x INT)");
        ok(&engine, "CREATE TABLE u (x INT)");
        ok(
            &engine,
            "CREATE MATERIALIZED VIEW mv WITH (incremental = true) AS SELECT x FROM t",
        );
        ok(
            &engine,
            "CREATE MATERIALIZED VIEW mu WITH (incremental = true) AS SELECT x FROM u",
        );
        // Point `mv` at a table id no table has (an id an earlier table had), and record `mu` over
        // a backing table it no longer has, as the earlier release would leave a view it replaced.
        let txn = engine
            .begin(nusadb_core::IsolationLevel::default())
            .unwrap();
        let mut views = registrations(&engine, txn).unwrap();
        for view in &mut views {
            delete_named(&engine, txn, IVM_BASES, &IVM_BASES_SCHEMA, &view.name).unwrap();
            if view.name == "mv" {
                view.base.id = nusadb_core::TableId(view.base.id.0 + 1000);
            } else {
                view.view_id = nusadb_core::TableId(view.view_id.0 + 1000);
            }
            let cat = ensure_bases_catalog(&engine, txn).unwrap();
            let row = [
                ast::Value::Text(view.name.clone()),
                id_value(view.view_id).unwrap(),
                id_value(view.base.id).unwrap(),
                ast::Value::Text(view.base.schema.clone()),
                ast::Value::Text(view.base.name.clone()),
            ];
            engine
                .insert(txn, cat, &row::encode(&row, &IVM_BASES_SCHEMA).unwrap())
                .unwrap();
        }
        // The earlier release's rows: `mv` loses its own, `mu` keeps it.
        delete_named(&engine, txn, IVM_CATALOG, &IVM_CATALOG_SCHEMA, "mv").unwrap();
        super::super::deferred::commit(&engine, txn).unwrap();
        let settled = settle_incremental_views(&engine).unwrap();
        assert_eq!(settled.recorded, [("mu".to_owned(), "public.u".to_owned())]);
        assert_eq!(settled.stopped.len(), 1);
        assert_eq!(settled.stopped[0].0, "mv");
        ok(&engine, "INSERT INTO t VALUES (1)");
        ok(&engine, "INSERT INTO u VALUES (2)");
        assert!(values(&engine, "mv").is_empty());
        assert_eq!(values(&engine, "mu"), [2]);
    }
}
