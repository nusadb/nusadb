//! The relations a materialized view's body named, as its creation resolved them.
//!
//! A materialized view is refreshed from its stored definition, and a name in the definition could
//! resolve to another relation later: one created since in a schema earlier on the creator's
//! `search_path`, or one made again under the name after the original was dropped. So the
//! relations the body named are recorded when the view is created, in the engine-scoped catalog
//! `nusadb_matview_tables` (`view id, schema, name, table id`), keyed by the id of the view's backing
//! table, which a rename keeps:
//!
//! - a table by its identity (its id);
//! - a plain view by its schema and name ([`VIEW`] in place of an id), as a view has no other
//!   identity: `CREATE OR REPLACE VIEW` keeps it;
//! - the view itself, under its own backing table's id, so a view whose body names nothing is still
//!   told apart from one an earlier release made.
//!
//! `REFRESH` resolves a recorded name to the recorded relation alone and refuses while one of them is
//! gone. `CREATE OR REPLACE MATERIALIZED VIEW` gives a view a new backing table; the views recorded
//! over the old one are moved to it.
//!
//! A view an earlier release made has no rows. As a database opens, each one is recorded from its
//! body, resolved as that release's `REFRESH` resolved it: through the default schema alone. A
//! name is bound to the relation that resolution finds, provided it is a table older than the view
//! (or a view) and no other relation that existed when the view was made carries the name in
//! another schema. Otherwise the view is recorded as unresolved ([`UNRESOLVED`]), and its `REFRESH`
//! is refused until it is created again. So no relation created after the view, and none in a
//! schema that release's `REFRESH` never looked in, is ever read in place of the one the view was
//! made over.
//!
//! The catalog sits in the reserved `nusadb_*` namespace. A table of its name without its shape is
//! never read or written: nothing is recorded, and every `REFRESH` of a view is refused.
#![allow(clippy::wildcard_imports)]

use std::ops::Bound;

use super::*;
use crate::planner::{BoundTable, BoundView};

/// The table id a row carries for a plain view, bound by its schema and name.
const VIEW: i64 = -1;

/// The table id of the row that records an earlier release's view as unresolved: its name column
/// holds why the relations its body reads could not be told.
const UNRESOLVED: i64 = -2;

/// Engine-scoped catalog of the tables materialized views were created over.
const CATALOG: &str = "nusadb_matview_tables";

/// The catalog's columns, in order.
const CATALOG_COLUMNS: [(&str, ColumnType); 4] = [
    ("view_id", ColumnType::Int),
    ("schema", ColumnType::Text),
    ("name", ColumnType::Text),
    ("table_id", ColumnType::Int),
];

/// `(view id, schema, name, table id)`.
const CATALOG_SCHEMA: [ColumnType; 4] = [
    ColumnType::Int,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Int,
];

/// The index over the catalog's `view_id`: the rows recorded for one view.
const VIEW_INDEX: &str = "nusadb_matview_tables_view";

/// The index over the catalog's `(table_id, name)`: the rows that record one relation.
const READ_INDEX: &str = "nusadb_matview_tables_read";

/// The columns of [`VIEW_INDEX`].
const VIEW_INDEX_COLUMNS: [&str; 1] = ["view_id"];

/// The columns of [`READ_INDEX`].
const READ_INDEX_COLUMNS: [&str; 2] = ["table_id", "name"];

/// The catalog as a transaction sees it: its table and, when present, its indexes. A catalog an
/// earlier build of this release made has none until the database opens, and is read by a scan.
#[derive(Debug, Clone, Copy)]
struct Catalog {
    table: nusadb_core::TableId,
    by_view: Option<nusadb_core::IndexId>,
    by_read: Option<nusadb_core::IndexId>,
}

/// What the catalog's name resolves to.
enum Found {
    Missing,
    Catalog(Catalog),
    Foreign,
}

fn find(engine: &dyn StorageEngine, txn: TxnId) -> Result<Found, Error> {
    Ok(match engine.lookup_table_as_of(txn, CATALOG)? {
        None => Found::Missing,
        Some(t)
            if t.columns.len() == CATALOG_COLUMNS.len()
                && t.columns
                    .iter()
                    .zip(CATALOG_COLUMNS)
                    .all(|(c, (name, ty))| c.name == name && c.ty == ty && !c.nullable) =>
        {
            Found::Catalog(Catalog {
                table: t.id,
                by_view: index_over(engine, txn, t.id, &VIEW_INDEX_COLUMNS)?,
                by_read: index_over(engine, txn, t.id, &READ_INDEX_COLUMNS)?,
            })
        },
        Some(_) => Found::Foreign,
    })
}

/// The plain index of the catalog `table` over `columns`, whatever it is called.
fn index_over(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
    columns: &[&str],
) -> Result<Option<nusadb_core::IndexId>, Error> {
    match engine
        .list_indexes_as_of(txn, table)?
        .into_iter()
        .find(|i| {
            i.columns == columns
                && i.key_exprs.is_empty()
                && i.predicate.is_none()
                && i.kind == nusadb_core::engine::IndexKind::BTree
        }) {
        Some(def) => Ok(engine.lookup_table_index(def.table, &def.name)?),
        None => Ok(None),
    }
}

/// Create the index of the catalog `table` over `columns`, named `name` or, when an index holds that
/// name already, the first free one with a number appended. `None` for an engine without secondary
/// indexes (the in-memory test double), whose catalog is read by a scan.
fn create_index(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
    name: &str,
    columns: &[&str],
) -> Result<Option<nusadb_core::IndexId>, Error> {
    let mut free = name.to_owned();
    let mut suffix = 0u32;
    while engine.lookup_index(&free)?.is_some() {
        suffix += 1;
        free = format!("{name}{suffix}");
    }
    let def = nusadb_core::engine::IndexDef {
        name: free,
        table,
        columns: columns.iter().map(|c| (*c).to_owned()).collect(),
        key_exprs: Vec::new(),
        predicate: None,
        include: Vec::new(),
        kind: nusadb_core::engine::IndexKind::BTree,
        unique: false,
    };
    match engine.create_index(txn, &def) {
        Ok(id) => Ok(Some(id)),
        Err(nusadb_core::Error::Io(e)) if e.kind() == std::io::ErrorKind::Unsupported => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A table id as the catalog stores it.
fn id_value(id: nusadb_core::TableId) -> Result<ast::Value, Error> {
    i64::try_from(id.0)
        .map(ast::Value::Int)
        .map_err(|_| Error::Internal(format!("table id {} out of range", id.0)))
}

/// What one row records.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Recorded {
    Table(BoundTable),
    View(BoundView),
    Unresolved(String),
}

impl Recorded {
    /// The row's `table_id` and `name` columns.
    fn read_key(&self) -> Result<(ast::Value, &str), Error> {
        Ok(match self {
            Self::Table(table) => (id_value(table.id)?, table.name.as_str()),
            Self::View(bound) => (ast::Value::Int(VIEW), bound.name.as_str()),
            Self::Unresolved(name) => (ast::Value::Int(UNRESOLVED), name.as_str()),
        })
    }
}

/// Which rows of the catalog to read.
#[derive(Debug, Clone, Copy)]
enum Rows<'a> {
    /// Every row.
    All,
    /// The rows recorded for the view whose backing table is this.
    Of(nusadb_core::TableId),
    /// The rows recording the table of this id, of any name.
    ReadingTable(nusadb_core::TableId),
    /// The rows recording a plain view of this bare name, in any schema.
    ReadingView(&'a str),
}

/// The key range that holds exactly the keys beginning with `prefix`.
fn prefix_range(prefix: Vec<u8>) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    let mut end = prefix.clone();
    while let Some(last) = end.pop() {
        if last < u8::MAX {
            end.push(last + 1);
            return (Bound::Included(prefix), Bound::Excluded(end));
        }
    }
    (Bound::Included(prefix), Bound::Unbounded)
}

/// The rows `which` names: `(address, view id, what it records)`, through an index when the catalog
/// has the one that finds them.
fn rows_of(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &Catalog,
    which: Rows<'_>,
) -> Result<Vec<(nusadb_core::Tid, nusadb_core::TableId, Recorded)>, Error> {
    let probe = match which {
        Rows::All => None,
        Rows::Of(view) => catalog
            .by_view
            .map(|index| Ok::<_, Error>((index, super::catalog_index_key(&[id_value(view)?])?)))
            .transpose()?,
        Rows::ReadingTable(table) => catalog
            .by_read
            .map(|index| Ok::<_, Error>((index, super::catalog_index_key(&[id_value(table)?])?)))
            .transpose()?,
        Rows::ReadingView(name) => catalog
            .by_read
            .map(|index| {
                Ok::<_, Error>((
                    index,
                    super::catalog_index_key(&[
                        ast::Value::Int(VIEW),
                        ast::Value::Text(name.to_owned()),
                    ])?,
                ))
            })
            .transpose()?,
    };
    let mut scan = match probe {
        Some((index, prefix)) => {
            let (from, to) = prefix_range(prefix);
            engine.index_scan(txn, index, from, to)?
        },
        None => engine.scan(txn, catalog.table)?,
    };
    let mut out = Vec::new();
    while let Some((tid, bytes)) = scan.try_next()? {
        let Some((view, recorded)) = decode(&bytes)? else {
            continue;
        };
        let wanted = match (which, &recorded) {
            (Rows::All, _) => true,
            (Rows::Of(id), _) => view == id,
            (Rows::ReadingTable(id), Recorded::Table(table)) => table.id == id,
            (Rows::ReadingView(name), Recorded::View(bound)) => bound.name == name,
            _ => false,
        };
        if wanted {
            out.push((tid, view, recorded));
        }
    }
    Ok(out)
}

/// One row as `(view id, what it records)`; `None` for a row not in the catalog's shape.
fn decode(bytes: &[u8]) -> Result<Option<(nusadb_core::TableId, Recorded)>, Error> {
    let decoded = row::decode(bytes, &CATALOG_SCHEMA)?;
    let [
        ast::Value::Int(view),
        ast::Value::Text(schema),
        ast::Value::Text(name),
        ast::Value::Int(table),
    ] = decoded.as_slice()
    else {
        return Ok(None);
    };
    let Ok(view) = u64::try_from(*view) else {
        return Ok(None);
    };
    let recorded = match *table {
        VIEW => Recorded::View(BoundView {
            schema: schema.clone(),
            name: name.clone(),
        }),
        UNRESOLVED => Recorded::Unresolved(name.clone()),
        table => match u64::try_from(table) {
            Ok(id) => Recorded::Table(BoundTable {
                id: nusadb_core::TableId(id),
                schema: schema.clone(),
                name: name.clone(),
            }),
            Err(_) => return Ok(None),
        },
    };
    Ok(Some((nusadb_core::TableId(view), recorded)))
}

/// The rows `which` names, or none when there is no catalog.
fn rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    which: Rows<'_>,
) -> Result<Vec<(nusadb_core::Tid, nusadb_core::TableId, Recorded)>, Error> {
    match find(engine, txn)? {
        Found::Catalog(catalog) => rows_of(engine, txn, &catalog, which),
        Found::Missing | Found::Foreign => Ok(Vec::new()),
    }
}

/// The catalog, created with its indexes when it is missing; `None` when a table that is not the
/// catalog holds its name.
fn ensure(engine: &dyn StorageEngine, txn: TxnId) -> Result<Option<Catalog>, Error> {
    Ok(match find(engine, txn)? {
        Found::Catalog(catalog) => Some(catalog),
        Found::Foreign => None,
        Found::Missing => {
            let table = crate::executor::create_catalog_table(
                engine,
                txn,
                &TableDef {
                    schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
                    name: CATALOG.to_owned(),
                    columns: CATALOG_COLUMNS
                        .into_iter()
                        .map(|(name, ty)| ColumnDef {
                            name: name.to_owned(),
                            ty,
                            nullable: false,
                        })
                        .collect(),
                },
            )?;
            Some(Catalog {
                table,
                by_view: create_index(engine, txn, table, VIEW_INDEX, &VIEW_INDEX_COLUMNS)?,
                by_read: create_index(engine, txn, table, READ_INDEX, &READ_INDEX_COLUMNS)?,
            })
        },
    })
}

/// Give a catalog an earlier build of this release made the indexes it lacks, filled from its rows.
fn index_catalog(engine: &dyn StorageEngine, txn: TxnId) -> Result<(), Error> {
    let Found::Catalog(catalog) = find(engine, txn)? else {
        return Ok(());
    };
    if catalog.by_view.is_some() && catalog.by_read.is_some() {
        return Ok(());
    }
    let existing = rows_of(engine, txn, &catalog, Rows::All)?;
    // Only the indexes made here are filled.
    let made = Catalog {
        table: catalog.table,
        by_view: match catalog.by_view {
            Some(_) => None,
            None => create_index(engine, txn, catalog.table, VIEW_INDEX, &VIEW_INDEX_COLUMNS)?,
        },
        by_read: match catalog.by_read {
            Some(_) => None,
            None => create_index(engine, txn, catalog.table, READ_INDEX, &READ_INDEX_COLUMNS)?,
        },
    };
    for (tid, view, recorded) in existing {
        index_row(engine, txn, &made, tid, view, &recorded)?;
    }
    Ok(())
}

/// Add the index entries of the row `tid`, recorded for `view`, to the indexes `catalog` has.
fn index_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &Catalog,
    tid: nusadb_core::Tid,
    view: nusadb_core::TableId,
    recorded: &Recorded,
) -> Result<(), Error> {
    if let Some(index) = catalog.by_view {
        engine.index_insert(
            txn,
            index,
            &super::catalog_index_key(&[id_value(view)?])?,
            tid,
        )?;
    }
    if let Some(index) = catalog.by_read {
        let (table, name) = recorded.read_key()?;
        let key = super::catalog_index_key(&[table, ast::Value::Text(name.to_owned())])?;
        engine.index_insert(txn, index, &key, tid)?;
    }
    Ok(())
}

/// Insert the rows `recorded` for the view whose backing table is `view`.
fn insert(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &Catalog,
    view: nusadb_core::TableId,
    recorded: &[Recorded],
) -> Result<(), Error> {
    let mut rows = Vec::with_capacity(recorded.len());
    for entry in recorded {
        let schema = match entry {
            Recorded::Table(table) => table.schema.as_str(),
            Recorded::View(bound) => bound.schema.as_str(),
            Recorded::Unresolved(_) => "",
        };
        let (table, name) = entry.read_key()?;
        let row = [
            id_value(view)?,
            ast::Value::Text(schema.to_owned()),
            ast::Value::Text(name.to_owned()),
            table,
        ];
        rows.push(row::encode(&row, &CATALOG_SCHEMA)?);
    }
    // The rows of one view in one write, each index's entries in another: the rows, their places
    // and the entries are those row-by-row inserts make.
    let tids = engine.insert_batch(txn, catalog.table, &rows)?;
    if let Some(index) = catalog.by_view {
        let key = super::catalog_index_key(&[id_value(view)?])?;
        let entries = tids.iter().map(|tid| (key.clone(), *tid)).collect();
        engine.index_insert_batch(txn, index, entries)?;
    }
    if let Some(index) = catalog.by_read {
        let mut entries = Vec::with_capacity(tids.len());
        for (entry, tid) in recorded.iter().zip(&tids) {
            let (table, name) = entry.read_key()?;
            let key = super::catalog_index_key(&[table, ast::Value::Text(name.to_owned())])?;
            entries.push((key, *tid));
        }
        engine.index_insert_batch(txn, index, entries)?;
    }
    Ok(())
}

/// The row that marks the materialized view `name`, whose backing table is `view`, as recorded.
fn itself(view: nusadb_core::TableId, name: &str) -> Recorded {
    Recorded::Table(BoundTable {
        id: view,
        schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
        name: name.to_owned(),
    })
}

/// Record that the materialized view `name`, whose backing table is `view`, was created over
/// `tables` and `views`, replacing what was recorded for it.
///
/// # Errors
/// Storage errors; `40001` when another transaction creates the catalog at the same moment.
pub(super) fn record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: nusadb_core::TableId,
    name: &str,
    tables: &[BoundTable],
    views: &[BoundView],
) -> Result<(), Error> {
    forget(engine, txn, view)?;
    let Some(catalog) = ensure(engine, txn)? else {
        return Ok(());
    };
    let recorded: Vec<Recorded> = std::iter::once(itself(view, name))
        .chain(tables.iter().cloned().map(Recorded::Table))
        .chain(views.iter().cloned().map(Recorded::View))
        .collect();
    insert(engine, txn, &catalog, view, &recorded)
}

/// Hold what the body of a materialized view being created reads until `txn` ends, and require it to
/// be, as last committed, what the body was analyzed over: each table (with every table below it)
/// shared, as every write of it is held, and each plain view shared under its key. A drop or a
/// replacement of one of them, which holds it exclusively, then either refuses this creation
/// (`40001`, the engine does not wait), is refused while it runs, or once it committed is seen
/// here; it then reads what this view was created over, and is held up by it.
///
/// A plain view has no identity but its key: the one the body was analyzed over is the one that
/// still has the definition `view_bodies` gives for its key, as the analysis read it. Another
/// view made under the key since, even before this statement's snapshot was taken, is not.
///
/// # Errors
/// `40001` while another transaction holds one of them exclusively, or when one was dropped and a
/// relation of its name made since; `42P01` when one was dropped; storage errors.
pub(super) fn hold_read(
    engine: &dyn StorageEngine,
    txn: TxnId,
    tables: &[BoundTable],
    views: &[BoundView],
    view_bodies: &[(String, String)],
) -> Result<(), Error> {
    let below = super::inheritance::has_any(engine, txn)?;
    for table in tables {
        engine.lock_table(
            txn,
            table.id,
            nusadb_core::engine::TableLockMode::AccessShare,
        )?;
        if below {
            let key = crate::analyzer::qualified_display(&table.schema, &table.name);
            for child in super::inheritance::descendants(engine, txn, &key)? {
                let (schema, name) = crate::analyzer::split_qualified(&child);
                if let Some(found) = engine.lookup_table_as_of_in(
                    txn,
                    schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
                    name,
                )? {
                    engine.lock_table(
                        txn,
                        found.id,
                        nusadb_core::engine::TableLockMode::AccessShare,
                    )?;
                }
            }
        }
    }
    for view in views {
        super::lock_view(
            engine,
            txn,
            &view.key(),
            nusadb_core::engine::RowLockMode::Shared,
        )?;
    }
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    for table in tables {
        match engine.lookup_table_by_id_as_of(txn, table.id)? {
            None => {
                let made_again = engine
                    .lookup_table_as_of_in(txn, &table.schema, &table.name)?
                    .is_some();
                return Err(changed(&table.schema, &table.name, made_again));
            },
            // Renamed since the body was analyzed: the record would name a table that is no
            // longer there under that name. The rename held the table exclusively, so this
            // creation lost the race and can be retried.
            Some(found) if found.schema != table.schema || found.name != table.name => {
                return Err(Error::Coded {
                    message: format!(
                        "relation \"{}\" was renamed while the materialized view was created; \
                         try again",
                        crate::analyzer::qualified_display(&table.schema, &table.name)
                    ),
                    sqlstate: "40001",
                });
            },
            Some(_) => {},
        }
    }
    for view in views {
        let key = view.key();
        let latest = super::lookup_view_definition(engine, txn, &key)?;
        let analyzed = view_bodies
            .iter()
            .filter(|(body_key, _)| *body_key == key)
            .map(|(_, definition)| definition);
        let same = latest.as_ref().is_some_and(|latest| {
            let mut analyzed = analyzed.peekable();
            analyzed.peek().is_some() && analyzed.all(|definition| definition == latest)
        });
        if !same {
            return Err(changed(&view.schema, &view.name, latest.is_some()));
        }
    }
    Ok(())
}

/// What [`hold_read`] refuses a creation with when the relation `schema.name` its body was analyzed
/// over is gone: a retryable conflict when a relation of the name was made since, else `42P01`.
fn changed(schema: &str, name: &str, made_again: bool) -> Error {
    let name = crate::analyzer::qualified_display(schema, name);
    if made_again {
        Error::Coded {
            message: format!(
                "relation \"{name}\" was dropped and made again while the materialized view was \
                 created; try again"
            ),
            sqlstate: "40001",
        }
    } else {
        Error::TableNotFound { name }
    }
}

/// Move what views were recorded over the backing table `old` to `new`, as `CREATE OR REPLACE
/// MATERIALIZED VIEW` gives a view a new backing table: the view of the name stays the one they
/// read.
///
/// # Errors
/// Storage errors.
pub(super) fn rebind(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: nusadb_core::TableId,
    new: nusadb_core::TableId,
) -> Result<(), Error> {
    let Found::Catalog(catalog) = find(engine, txn)? else {
        return Ok(());
    };
    for (tid, view, recorded) in rows_of(engine, txn, &catalog, Rows::ReadingTable(old))? {
        if let Recorded::Table(mut table) = recorded
            && table.id == old
        {
            table.id = new;
            engine.delete(txn, catalog.table, tid)?;
            insert(engine, txn, &catalog, view, &[Recorded::Table(table)])?;
        }
    }
    Ok(())
}

/// Which of `reads`, the tables a body reads, leads back to the materialized view whose backing
/// table is `view`: the view itself, or a materialized view recorded as reading it, directly or
/// through other materialized views. Each view is met once, so views recorded as reading one
/// another end the walk.
///
/// # Errors
/// Storage errors.
fn leading_back<'a>(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: nusadb_core::TableId,
    reads: &'a [BoundTable],
) -> Result<Option<&'a BoundTable>, Error> {
    let mut met = std::collections::HashSet::new();
    for first in reads {
        let mut pending = vec![first.id];
        while let Some(id) = pending.pop() {
            if id == view {
                return Ok(Some(first));
            }
            if !met.insert(id) {
                continue;
            }
            if let Some(bindings) = load(engine, txn, id)? {
                pending.extend(
                    bindings
                        .tables
                        .iter()
                        .map(|table| table.id)
                        .filter(|table| *table != id),
                );
            }
        }
    }
    Ok(None)
}

/// Refuse the body `reads` for the materialized view `name`, whose backing table is `view`, when it
/// reads the view itself, directly or through a materialized view that reads it: each of them
/// would then be refreshed from the other's rows. `CREATE OR REPLACE MATERIALIZED VIEW` checks
/// this before it replaces anything.
///
/// # Errors
/// `42P17` naming the relation of the body that leads back to the view; storage errors.
pub(super) fn refuse_reading_itself(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    view: nusadb_core::TableId,
    reads: &[BoundTable],
) -> Result<(), Error> {
    let Some(first) = leading_back(engine, txn, view, reads)? else {
        return Ok(());
    };
    let through = if first.id == view {
        String::new()
    } else {
        format!(
            "\"{}\", which reads ",
            crate::analyzer::qualified_display(&first.schema, &first.name)
        )
    };
    Err(Error::Coded {
        message: format!(
            "materialized view \"{name}\" cannot read itself: its body reads {through}\"{name}\""
        ),
        sqlstate: "42P17",
    })
}

/// Name the materialized view whose backing table is `view` by its new name `name` in what is
/// recorded for it, as it is renamed.
///
/// # Errors
/// Storage errors.
pub(super) fn rename(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: nusadb_core::TableId,
    name: &str,
) -> Result<(), Error> {
    let Found::Catalog(catalog) = find(engine, txn)? else {
        return Ok(());
    };
    for (tid, recorded, entry) in rows_of(engine, txn, &catalog, Rows::Of(view))? {
        if recorded == view
            && let Recorded::Table(table) = entry
            && table.id == view
        {
            engine.delete(txn, catalog.table, tid)?;
            insert(engine, txn, &catalog, view, &[itself(view, name)])?;
        }
    }
    Ok(())
}

/// Forget what was recorded for the materialized view whose backing table is `view`, as it is
/// dropped.
///
/// # Errors
/// Storage errors.
pub(super) fn forget(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: nusadb_core::TableId,
) -> Result<(), Error> {
    let Found::Catalog(catalog) = find(engine, txn)? else {
        return Ok(());
    };
    for (tid, recorded, _) in rows_of(engine, txn, &catalog, Rows::Of(view))? {
        if recorded == view {
            engine.delete(txn, catalog.table, tid)?;
        }
    }
    Ok(())
}

/// Whether the table `table` is a materialized view's backing table, as the record tells it from the
/// view's own row: through the index over the view, so the answer costs the same however many
/// materialized views there are. Every view this release creates has that row, and every view an
/// earlier release made is given it as the database opens. `None` when there is no record to ask
/// (none was made yet, or a table that is not the record holds its name).
///
/// # Errors
/// Storage errors.
pub(super) fn records_as_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
) -> Result<Option<bool>, Error> {
    let Found::Catalog(catalog) = find(engine, txn)? else {
        return Ok(None);
    };
    Ok(Some(
        rows_of(engine, txn, &catalog, Rows::Of(table))?
            .iter()
            .any(|(_, view, recorded)| {
                *view == table && matches!(recorded, Recorded::Table(own) if own.id == table)
            }),
    ))
}

/// A relation a materialized view may be recorded over.
#[derive(Debug, Clone, Copy)]
pub(super) enum Read<'a> {
    /// A table, or the backing table of a materialized view, by its id.
    Table(nusadb_core::TableId),
    /// A plain view, by its catalog key.
    View(&'a str),
}

/// A materialized view recorded as reading a relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Dependent {
    /// The view's name.
    pub name: String,
    /// Its backing table.
    pub table: nusadb_core::TableId,
}

/// The materialized views recorded as reading `relation`, each once. A row left for a view that is
/// gone, or whose backing table is another materialized view's now, names none.
///
/// # Errors
/// Storage errors.
pub(super) fn dependents(
    engine: &dyn StorageEngine,
    txn: TxnId,
    relation: Read<'_>,
) -> Result<Vec<Dependent>, Error> {
    dependents_among(engine, txn, relation, &mut |name| {
        Ok(super::load_view_def(engine, txn, MATVIEW_CATALOG, name)?.is_some())
    })
}

/// [`dependents`], with `defined` telling whether a materialized view of a name is defined.
fn dependents_among(
    engine: &dyn StorageEngine,
    txn: TxnId,
    relation: Read<'_>,
    defined: &mut dyn FnMut(&str) -> Result<bool, Error>,
) -> Result<Vec<Dependent>, Error> {
    let found = match relation {
        Read::Table(id) => rows(engine, txn, Rows::ReadingTable(id))?,
        // The bare name of a view of the key: the key itself in the default schema, else what
        // follows one of its dots.
        Read::View(key) => {
            let mut found = rows(engine, txn, Rows::ReadingView(key))?;
            for (at, _) in key.match_indices('.') {
                found.extend(rows(engine, txn, Rows::ReadingView(&key[at + 1..]))?);
            }
            found
        },
    };
    let mut views = Vec::new();
    for (_, view, recorded) in found {
        let reads = match (relation, &recorded) {
            (Read::Table(id), Recorded::Table(table)) => table.id == id && view != id,
            (Read::View(key), Recorded::View(bound)) => bound.key() == key,
            _ => false,
        };
        if reads && !views.contains(&view) {
            views.push(view);
        }
    }
    let mut found: Vec<Dependent> = Vec::new();
    for view in views {
        if let Some(table) = engine.lookup_table_by_id_as_of(txn, view)?
            && !found.iter().any(|dependent| dependent.name == table.name)
            && defined(&table.name)?
        {
            found.push(Dependent {
                name: table.name,
                table: view,
            });
        }
    }
    Ok(found)
}

/// The materialized views that read `relation`, directly or through one another, each once, in
/// the order they are met: the views reading `relation`, then the views reading those, and so on.
/// The views are walked one level at a time, with each view met only once, so a chain of any
/// length is walked without nesting, and views recorded as reading one another end the walk
/// instead of repeating it. A table of `relation` is never one of them.
///
/// `hold` is called with each view (its name and backing table) before the view's own readers are
/// read, so the caller can lock it first and read them as they are then: a creation over the view
/// that holds it shared is refused, or, committed already, is found.
///
/// # Errors
/// What `hold` fails with; storage errors.
pub(super) fn dependents_closure(
    engine: &dyn StorageEngine,
    txn: TxnId,
    relation: Read<'_>,
    hold: &mut dyn FnMut(&Dependent) -> Result<(), Error>,
) -> Result<Vec<Dependent>, Error> {
    let mut met = std::collections::HashSet::new();
    if let Read::Table(id) = relation {
        met.insert(id);
    }
    // The names of the materialized views, read once per level of the walk: `hold` may move what
    // the reads see forward (a view held is read as of that moment), and a view defined since the
    // names were last read is then among them.
    let mut names: Option<std::collections::HashSet<String>> = None;
    let mut out = Vec::new();
    let mut queue: std::collections::VecDeque<Dependent> = dependents_among(
        engine,
        txn,
        relation,
        &mut defined_among(engine, txn, &mut names),
    )?
    .into();
    while let Some(dependent) = queue.pop_front() {
        if !met.insert(dependent.table) {
            continue;
        }
        hold(&dependent)?;
        names = None;
        queue.extend(dependents_among(
            engine,
            txn,
            Read::Table(dependent.table),
            &mut defined_among(engine, txn, &mut names),
        )?);
        out.push(dependent);
    }
    Ok(out)
}

/// Whether a materialized view of a name is defined, as the names in `names` say; they are read
/// when first asked and kept until the caller forgets them.
fn defined_among<'a>(
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    names: &'a mut Option<std::collections::HashSet<String>>,
) -> impl FnMut(&str) -> Result<bool, Error> + 'a {
    move |name: &str| {
        if names.is_none() {
            *names = Some(
                super::ddl::scan_text_catalog(engine, txn, MATVIEW_CATALOG, &[2])?
                    .into_iter()
                    .filter_map(|row| row.into_iter().next())
                    .collect(),
            );
        }
        Ok(names.as_ref().is_some_and(|names| names.contains(name)))
    }
}

/// The relations a materialized view was created over.
#[derive(Debug, Clone, Default)]
pub(super) struct Bindings {
    /// The tables, the view's own backing table among them.
    pub tables: Vec<BoundTable>,
    /// The plain views.
    pub views: Vec<BoundView>,
    /// For a view an earlier release made, why the relations its body reads could not be told
    /// when it was recorded.
    pub unresolved: Option<String>,
}

impl Bindings {
    /// Whether a recorded table or view carries the name `name`.
    pub(super) fn carries(&self, name: &str) -> bool {
        self.tables.iter().any(|table| table.name == name)
            || self.views.iter().any(|view| view.name == name)
    }

    /// Whether the view filed under the catalog key `key` may be read: a recorded view may, and a
    /// view whose key spells a recorded name in some schema may not (it is not the relation the
    /// body was created over). Any other view may, as any other name resolves as usual.
    pub(super) fn allows_view(&self, key: &str) -> bool {
        if self.views.iter().any(|view| view.key() == key) {
            return true;
        }
        let mut names = self
            .tables
            .iter()
            .map(|table| table.name.as_str())
            .chain(self.views.iter().map(|view| view.name.as_str()));
        !names.any(|name| {
            key == name
                || key
                    .strip_suffix(name)
                    .is_some_and(|rest| rest.ends_with('.'))
        })
    }
}

/// What was recorded for the materialized view whose backing table is `view`, or `None` when
/// nothing is (an earlier release created it, and no open has recorded it yet).
///
/// # Errors
/// Storage errors.
pub(super) fn load(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: nusadb_core::TableId,
) -> Result<Option<Bindings>, Error> {
    let mut bindings = Bindings::default();
    let mut any = false;
    for (_, recorded, entry) in rows(engine, txn, Rows::Of(view))? {
        if recorded != view {
            continue;
        }
        any = true;
        match entry {
            Recorded::Table(table) => bindings.tables.push(table),
            Recorded::View(bound) => bindings.views.push(bound),
            Recorded::Unresolved(name) => bindings.unresolved = Some(name),
        }
    }
    Ok(any.then_some(bindings))
}

/// Refuse to refresh the materialized view `view_name`, whose backing table is `view`, while one of
/// the relations it was created over is gone: dropped, or for a table dropped and made again under
/// its name, which is another table. A view an earlier release made whose body names a relation
/// that could not be told apart is refused too.
///
/// # Errors
/// `42P01` naming the first such relation, `55000` for an unresolved view; storage errors.
pub(super) fn require_present(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view_name: &str,
    view: nusadb_core::TableId,
    bindings: &Bindings,
) -> Result<(), Error> {
    if let Some(name) = &bindings.unresolved {
        return Err(Error::Coded {
            message: format!(
                "materialized view \"{view_name}\" was created by an earlier release, which did not \
                 record the relations its body reads, and which ones they are cannot be told: \
                 {name}; drop the view and create it again"
            ),
            sqlstate: "55000",
        });
    }
    // The view's own table may have been renamed with it.
    for table in bindings.tables.iter().filter(|table| table.id != view) {
        let present = engine
            .lookup_table_as_of_in(txn, &table.schema, &table.name)?
            .is_some_and(|found| found.id == table.id);
        if !present {
            return Err(gone(view_name, "table", &table.schema, &table.name));
        }
    }
    for bound in &bindings.views {
        let key = bound.key();
        let present = super::lookup_view_definition(engine, txn, &key)?.is_some()
            && (!key.contains('.')
                || super::object_schema::filed_in(engine, txn, super::object_schema::VIEW, &key)?
                    .is_none_or(|filed| filed == bound.schema));
        if !present {
            return Err(gone(view_name, "view", &bound.schema, &bound.name));
        }
    }
    Ok(())
}

/// `42P01` for a materialized view whose `kind` relation `schema.name` is gone.
fn gone(view_name: &str, kind: &str, schema: &str, name: &str) -> Error {
    let made_again = if kind == "table" {
        " (a table of that name created since is another table)"
    } else {
        ""
    };
    Error::Coded {
        message: format!(
            "materialized view \"{view_name}\" was created over {kind} \"{}\", which has been \
             dropped{made_again}; drop the view and create it again",
            crate::analyzer::qualified_display(schema, name)
        ),
        sqlstate: "42P01",
    }
}

/// What [`settle_materialized_views`] did as a database opened.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SettledMatviews {
    /// Views an earlier release made, now recorded with the relations their bodies read.
    pub recorded: Vec<String>,
    /// Views an earlier release made whose bodies name a relation that could not be told apart,
    /// with why: each keeps its rows, and its `REFRESH` is refused until it is created again.
    pub unresolved: Vec<(String, String)>,
}

/// Record, as a database opens and before any session reaches it, the relations the body of every
/// materialized view an earlier release made reads (see the module documentation).
///
/// The earlier release recorded neither those relations nor the `search_path` the body was
/// written under: the creation read the relations the creator's `search_path` reached, and every
/// `REFRESH` resolved the body again through the default schema. The body is resolved here the way
/// that `REFRESH` resolved it, and a relation it finds is bound only when the view could have been
/// made over it: a table created before the view (its id is lower than the view's own table, as
/// ids only grow while a table lives), carried under an unqualified name by no other relation that
/// existed then. A view whose body names a relation that is missing from the default schema, that
/// is newer than the view, or whose name another schema's relation carries, is recorded as
/// unresolved.
///
/// # Errors
/// Propagates storage errors; the transaction is rolled back, so nothing changed and such a
/// view's `REFRESH` stays refused until a later open records it.
pub fn settle_materialized_views(engine: &dyn StorageEngine) -> Result<SettledMatviews, Error> {
    if !has_matviews(engine)? {
        return Ok(SettledMatviews::default());
    }
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    match settle_in(engine, txn) {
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

/// Whether the database has materialized views to settle (their catalog exists).
fn has_matviews(engine: &dyn StorageEngine) -> Result<bool, Error> {
    Ok(engine
        .lookup_table_in(nusadb_core::PUBLIC_SCHEMA, MATVIEW_CATALOG)?
        .is_some())
}

/// [`settle_materialized_views`] inside `txn`.
fn settle_in(engine: &dyn StorageEngine, txn: TxnId) -> Result<SettledMatviews, Error> {
    let mut settled = SettledMatviews::default();
    index_catalog(engine, txn)?;
    let views = super::ddl::scan_text_catalog(engine, txn, MATVIEW_CATALOG, &[2])?;
    let named: std::collections::HashSet<&str> = views
        .iter()
        .filter_map(|row| row.first().map(String::as_str))
        .collect();
    let mut recorded = std::collections::HashSet::new();
    let mut stale = std::collections::HashSet::new();
    for (_, view, entry) in rows(engine, txn, Rows::All)? {
        recorded.insert(view);
        // What was recorded for a view an earlier release dropped stays behind, and the view's
        // table id can be given to another table: such rows name a view that is not the one of
        // that id any more. The view is found by its table's id, which a rename keeps.
        if let Recorded::Table(table) = entry
            && table.id == view
            && !stale.contains(&view)
        {
            let live = engine
                .lookup_table_by_id_as_of(txn, view)?
                .is_some_and(|found| {
                    named.contains(
                        crate::analyzer::qualified_display(&found.schema, &found.name).as_str(),
                    )
                });
            if !live {
                stale.insert(view);
            }
        }
    }
    for view in &stale {
        forget(engine, txn, *view)?;
        recorded.remove(view);
    }
    let mut pending = Vec::new();
    for row in views {
        let [name, definition] = row.as_slice() else {
            continue;
        };
        if let Some(table) = super::matview_table(engine, txn, name)?
            && !recorded.contains(&table.id)
        {
            pending.push((name.clone(), definition.clone(), table.id));
        }
    }
    if pending.is_empty() {
        return Ok(settled);
    }
    let Some(catalog) = ensure(engine, txn)? else {
        return Ok(settled);
    };
    let relations = Relations::read(engine, txn)?;
    // The default schema alone, as the earlier release's `REFRESH` resolved the body. A `REFRESH`
    // from now on resolves it the same way, through the relations recorded.
    let path = vec![nusadb_core::PUBLIC_SCHEMA.to_owned()];
    // The bodies read views, and nothing here changes the view catalog: it is read once for all.
    super::with_view_definitions(engine, txn, || {
        for (name, definition, view) in pending {
            let mut entries = vec![itself(view, &name)];
            super::store_matview_search_path(engine, txn, &name, &path)?;
            let resolved =
                match resolve_earlier(engine, txn, &name, &definition, view, &path, &relations)? {
                    Ok((tables, _)) if leading_back(engine, txn, view, &tables)?.is_some() => {
                        Err("its body reads the view itself".to_owned())
                    },
                    other => other,
                };
            match resolved {
                Ok((tables, views)) => {
                    entries.extend(tables.into_iter().map(Recorded::Table));
                    entries.extend(views.into_iter().map(Recorded::View));
                    settled.recorded.push(name);
                },
                Err(reason) => {
                    entries.push(Recorded::Unresolved(reason.clone()));
                    settled.unresolved.push((name, reason));
                },
            }
            insert(engine, txn, &catalog, view, &entries)?;
        }
        Ok(())
    })?;
    Ok(settled)
}

/// The relation names of the database: the schemas of the tables of each name, every schema
/// included, and how many plain view keys spell each name.
struct Relations {
    tables: std::collections::HashMap<String, Vec<String>>,
    views: std::collections::HashMap<String, usize>,
}

impl Relations {
    fn read(engine: &dyn StorageEngine, txn: TxnId) -> Result<Self, Error> {
        let mut tables: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for (schema, name) in engine.list_tables_qualified_as_of(txn)? {
            tables.entry(name).or_default().push(schema);
        }
        // A key spells its whole text, and what follows each dot in it: a default-schema view
        // whose own name holds a dot spells that name too.
        let mut views: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for key in super::ddl::scan_text_catalog(engine, txn, VIEW_CATALOG, &[2])?
            .into_iter()
            .filter_map(|row| row.into_iter().next())
        {
            for (dot, _) in key.match_indices('.') {
                *views.entry(key[dot + 1..].to_owned()).or_default() += 1;
            }
            *views.entry(key).or_default() += 1;
        }
        Ok(Self { tables, views })
    }

    /// How many relations that existed when the view whose table is `view` was made carry the name
    /// `name`: tables older than that table, and views (which carry no age). A view key is counted
    /// when it spells the name in any schema, so a default-schema view whose own name holds a dot
    /// counts too.
    fn carrying(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        name: &str,
        view: nusadb_core::TableId,
    ) -> Result<usize, Error> {
        let mut tables = 0;
        for schema in self.tables.get(name).into_iter().flatten() {
            if engine
                .lookup_table_as_of_in(txn, schema, name)?
                .is_some_and(|found| found.id < view)
            {
                tables += 1;
            }
        }
        Ok(tables + self.views.get(name).copied().unwrap_or(0))
    }
}

/// The tables and views a body reads.
type BodyRelations = (Vec<BoundTable>, Vec<BoundView>);

/// The relations the body `definition` of the materialized view `name`, made by an earlier
/// release, reads, or why they cannot be told (see [`settle_materialized_views`]).
fn resolve_earlier(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    definition: &str,
    view: nusadb_core::TableId,
    path: &[String],
    relations: &Relations,
) -> Result<Result<BodyRelations, String>, Error> {
    let path = path.to_vec();
    let superuser = crate::BOOTSTRAP_SUPERUSER.to_owned();
    let (analyzed, resolved) = session_ctx::acting_as(&superuser, || {
        let catalog = ExecCatalog::for_stored_definition(engine, txn, superuser.clone(), path);
        crate::analyzer::resolving_tables(|| crate::analyze(crate::parse(definition)?, &catalog))
    });
    match analyzed {
        Ok(_) => {},
        Err(Error::TableNotFound { name: missing }) => {
            return Ok(Err(format!(
                "no relation \"{missing}\" exists in the default schema"
            )));
        },
        Err(e @ Error::Core(_)) => return Err(e),
        Err(e) if e.sqlstate() == "XX000" => return Err(e),
        Err(e) => return Ok(Err(format!("its body no longer analyzes: {e}"))),
    }
    // A table created after the view is not one the view was made over: a table id only grows
    // while the view's own table lives. A descendant reached through a parent may be newer.
    if let Some(newer) = resolved
        .tables
        .iter()
        .find(|table| !table.through_parent && table.table.id >= view)
    {
        return Ok(Err(format!(
            "\"{}\" was created after the view",
            crate::analyzer::qualified_display(&newer.table.schema, &newer.table.name)
        )));
    }
    let unqualified = resolved
        .tables
        .iter()
        .filter(|table| !table.through_parent && !table.qualified)
        .map(|table| table.table.name.as_str())
        .chain(
            resolved
                .views
                .iter()
                .filter(|(_, qualified)| !qualified)
                .map(|(view, _)| view.name.as_str()),
        )
        .filter(|carried| *carried != name);
    for carried in unqualified {
        let carriers = relations.carrying(engine, txn, carried, view)?;
        if carriers != 1 {
            return Ok(Err(format!(
                "\"{carried}\" is carried by {carriers} relations"
            )));
        }
    }
    Ok(Ok((
        crate::analyzer::named_tables(resolved.tables),
        crate::analyzer::named_views(resolved.views),
    )))
}
