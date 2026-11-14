//! The tables a materialized view's body named, as its creation resolved them.
//!
//! A materialized view is refreshed from its stored definition, and a name in the definition could
//! resolve to another table later: one created since in a schema earlier on the creator's
//! `search_path`, or one made again under the name after the original was dropped. So the tables the
//! body named are recorded by identity when the view is created, in the engine-scoped catalog
//! `nusadb_matview_tables` (`view id, schema, name, table id`), keyed by the id of the view's backing
//! table, which a rename keeps. `REFRESH` reads those tables and no other table of their names, and
//! refuses while one of them is gone. A view an earlier release created has no rows here and still
//! resolves its definition by name.
//!
//! The catalog sits in the reserved `nusadb_*` namespace. A table of its name without its shape is
//! never read or written: nothing is recorded, and every view resolves its definition by name.
#![allow(clippy::wildcard_imports)]

use super::*;
use crate::planner::BoundTable;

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

/// What the catalog's name resolves to.
enum Found {
    Missing,
    Catalog(nusadb_core::TableId),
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
            Found::Catalog(t.id)
        },
        Some(_) => Found::Foreign,
    })
}

/// A table id as the catalog stores it.
fn id_value(id: nusadb_core::TableId) -> Result<ast::Value, Error> {
    i64::try_from(id.0)
        .map(ast::Value::Int)
        .map_err(|_| Error::Internal(format!("table id {} out of range", id.0)))
}

/// Every row: `(address, view id, table)`.
fn rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(nusadb_core::Tid, nusadb_core::TableId, BoundTable)>, Error> {
    let Found::Catalog(catalog) = find(engine, txn)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, catalog)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [
            ast::Value::Int(view),
            ast::Value::Text(schema),
            ast::Value::Text(name),
            ast::Value::Int(table),
        ] = row::decode(&bytes, &CATALOG_SCHEMA)?.as_slice()
            && let (Ok(view), Ok(table)) = (u64::try_from(*view), u64::try_from(*table))
        {
            out.push((
                tid,
                nusadb_core::TableId(view),
                BoundTable {
                    id: nusadb_core::TableId(table),
                    schema: schema.clone(),
                    name: name.clone(),
                },
            ));
        }
    }
    Ok(out)
}

/// Record that the materialized view whose backing table is `view` was created over `tables`,
/// replacing what was recorded for it.
///
/// # Errors
/// Storage errors; `40001` when another transaction creates the catalog at the same moment.
pub(super) fn record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: nusadb_core::TableId,
    tables: &[BoundTable],
) -> Result<(), Error> {
    forget(engine, txn, view)?;
    let catalog = match find(engine, txn)? {
        Found::Catalog(id) => id,
        Found::Foreign => return Ok(()),
        Found::Missing => crate::executor::create_catalog_table(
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
        )?,
    };
    for table in tables {
        let row = [
            id_value(view)?,
            ast::Value::Text(table.schema.clone()),
            ast::Value::Text(table.name.clone()),
            id_value(table.id)?,
        ];
        engine.insert(txn, catalog, &row::encode(&row, &CATALOG_SCHEMA)?)?;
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
    for (tid, recorded, _) in rows(engine, txn)? {
        if recorded == view {
            engine.delete(txn, catalog, tid)?;
        }
    }
    Ok(())
}

/// The tables the materialized view whose backing table is `view` was created over, or `None`
/// when nothing is recorded for it (an earlier release created it).
///
/// # Errors
/// Storage errors.
pub(super) fn load(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view: nusadb_core::TableId,
) -> Result<Option<Vec<BoundTable>>, Error> {
    let tables: Vec<BoundTable> = rows(engine, txn)?
        .into_iter()
        .filter(|(_, recorded, _)| *recorded == view)
        .map(|(_, _, table)| table)
        .collect();
    Ok((!tables.is_empty()).then_some(tables))
}

/// Refuse to refresh the materialized view `view_name` while one of the tables it was created over
/// is gone: dropped, or dropped and made again under its name, which is another table.
///
/// # Errors
/// `42P01` naming the first such table; storage errors.
pub(super) fn require_present(
    engine: &dyn StorageEngine,
    txn: TxnId,
    view_name: &str,
    tables: &[BoundTable],
) -> Result<(), Error> {
    for table in tables {
        let present = engine
            .lookup_table_as_of_in(txn, &table.schema, &table.name)?
            .is_some_and(|found| found.id == table.id);
        if !present {
            return Err(Error::Coded {
                message: format!(
                    "materialized view \"{view_name}\" was created over table \"{}\", which has \
                     been dropped (a table of that name created since is another table); drop the \
                     view and create it again",
                    crate::analyzer::qualified_display(&table.schema, &table.name)
                ),
                sqlstate: "42P01",
            });
        }
    }
    Ok(())
}
