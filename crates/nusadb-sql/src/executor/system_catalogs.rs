//! The typed views over the `nusadb_*` system catalogs.
//!
//! Each catalog is stored as an ordinary table in the default schema, made by the first statement
//! that writes one of its rows and grown by later releases one column at a time, every column text.
//! A query does not read that table: it reads a view of the same name ([`SystemCatalog`]) that
//!
//! - exists from the start, holding no rows until the table is written;
//! - gives each column its type: a flag is a `BOOLEAN`, a count an `INTEGER` or `BIGINT`;
//! - reads every row shape an earlier release stored, a column that release did not keep showing
//!   its default (`public` for a schema, `NULL` for a value not recorded).
//!
//! The stored tables keep their shape, so a release that reads them directly still reads them. A
//! superuser's `INSERT`, `UPDATE` or `DELETE` on a catalog still writes the stored table.

use super::*;
use crate::planner::SystemCatalog;

/// The rows of `catalog`'s view, in the view's column order.
///
/// # Errors
/// Storage errors, and a stored row that does not decode.
pub(super) fn rows(
    catalog: SystemCatalog,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    match catalog {
        SystemCatalog::Roles => roles(engine, txn),
        SystemCatalog::Functions => functions(engine, txn),
        SystemCatalog::Procedures => procedures(engine, txn),
        SystemCatalog::Indexes => index_defs::rows(engine, txn),
        SystemCatalog::TableStats => table_stats(engine, txn),
        SystemCatalog::RelationSizes => relation_sizes(engine, txn),
        SystemCatalog::TablePartitions => partition::catalog_rows(engine, txn),
        SystemCatalog::Dependencies => dependencies(engine, txn),
        SystemCatalog::Matviews => matviews(engine, txn),
        _ => stored_rows(catalog, engine, txn),
    }
}

/// A stored table's column names and its rows.
type StoredTable = (Vec<String>, Vec<Row>);

/// The rows of the stored table `name`, each with the stored table's column names, or `None` when
/// the table does not exist. A row an earlier release wrote with fewer columns decodes with the
/// columns it holds.
fn stored_table(
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<StoredTable>, Error> {
    let Some(table) = engine.lookup_table_as_of(txn, name)? else {
        return Ok(None);
    };
    let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    let types: Vec<ColumnType> = table.columns.iter().map(|c| c.ty).collect();
    let mut rows = Vec::new();
    let mut scan = engine.scan(txn, table.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        rows.push(decode_leading(&bytes, &types)?);
    }
    Ok(Some((names, rows)))
}

/// Decode as many leading columns of `types` as the stored row holds: all of them for a row of the
/// table's current shape, fewer for a row written before the later columns existed.
fn decode_leading(bytes: &[u8], types: &[ColumnType]) -> Result<Row, Error> {
    let mut last = None;
    for len in (1..=types.len()).rev() {
        let Some(prefix) = types.get(..len) else {
            continue;
        };
        match row::decode(bytes, prefix) {
            Ok(row) => return Ok(row),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or(Error::MalformedTuple { offset: 0 }))
}

/// A stored value as a column of type `ty`: text flags (`t`, `true`, `f`, `false`) read as
/// booleans and text numbers as integers; anything that does not read is `NULL`.
fn typed(value: Option<&ast::Value>, ty: ColumnType) -> ast::Value {
    let Some(value) = value else {
        return ast::Value::Null;
    };
    match (ty, value) {
        (ColumnType::Bool, ast::Value::Text(text)) => {
            match text.trim().to_ascii_lowercase().as_str() {
                "t" | "true" | "on" | "yes" | "1" => ast::Value::Bool(true),
                "f" | "false" | "off" | "no" | "0" => ast::Value::Bool(false),
                _ => ast::Value::Null,
            }
        },
        (ColumnType::Int | ColumnType::BigInt, ast::Value::Text(text)) => text
            .trim()
            .parse::<i64>()
            .map_or(ast::Value::Null, ast::Value::Int),
        (ColumnType::Text, ast::Value::Text(_))
        | (ColumnType::Bool, ast::Value::Bool(_))
        | (ColumnType::Int | ColumnType::BigInt, ast::Value::Int(_)) => value.clone(),
        _ => ast::Value::Null,
    }
}

/// The value a view column shows for a row whose stored table has no such column: the default
/// schema for a schema, `NULL` otherwise. A row-level security row an earlier release wrote names
/// no schema and covers the tables of its name in every schema, so it keeps `NULL`.
fn missing(catalog: SystemCatalog, column: &str) -> ast::Value {
    if column == "schema" && catalog != SystemCatalog::Rls {
        ast::Value::Text(nusadb_core::PUBLIC_SCHEMA.to_owned())
    } else {
        ast::Value::Null
    }
}

/// The view rows of a catalog whose columns are the stored table's, retyped.
fn stored_rows(
    catalog: SystemCatalog,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    let Some((names, stored)) = stored_table(catalog.name(), engine, txn)? else {
        return Ok(Vec::new());
    };
    Ok(typed_rows(catalog, &names, &stored))
}

/// The rows of `catalog` from the rows `stored` of its stored table, whose columns are `names`:
/// each column of the view typed from the stored column of its name, or its missing value.
fn typed_rows(catalog: SystemCatalog, names: &[String], stored: &[Row]) -> Vec<Row> {
    let columns = catalog.columns();
    let at: Vec<Option<usize>> = columns
        .iter()
        .map(|(name, _)| names.iter().position(|n| n == name))
        .collect();
    stored
        .iter()
        .map(|row| {
            columns
                .iter()
                .zip(&at)
                .map(|((name, ty), at)| match at {
                    Some(at) if *at < row.len() => typed(row.get(*at), *ty),
                    _ => missing(catalog, name),
                })
                .collect()
        })
        .collect()
}

/// `nusadb_dependencies`: the stored rows, a view, materialized view or domain named by its schema
/// and its bare name also in a row an earlier release wrote.
fn dependencies(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let catalog = SystemCatalog::Dependencies;
    let Some((names, stored)) = stored_table(catalog.name(), engine, txn)? else {
        return Ok(Vec::new());
    };
    let stored = routine_deps::listed_rows(engine, txn, &names, stored)?;
    Ok(typed_rows(catalog, &names, &stored))
}

/// `nusadb_matviews`: the stored rows, each materialized view named by its schema and its name in
/// it (the stored key is `schema.name` outside the default schema).
fn matviews(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let mut rows = stored_rows(SystemCatalog::Matviews, engine, txn)?;
    let attributed = super::object_schema::load(engine, txn)?;
    for row in &mut rows {
        if let [ast::Value::Text(name), _, schema, ..] = row.as_mut_slice() {
            let (home, bare) = super::object_schema::default_schema_split(
                &attributed,
                super::object_schema::MATVIEW,
                name,
            );
            *name = bare;
            *schema = ast::Value::Text(home);
        }
    }
    Ok(rows)
}

/// `nusadb_roles`: the built-in superuser, then every role created, each flagged `builtin` or not.
fn roles(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let builtin = crate::BOOTSTRAP_SUPERUSER;
    let mut out = vec![vec![
        ast::Value::Text(builtin.to_owned()),
        ast::Value::Bool(true),
        ast::Value::Bool(true),
        ast::Value::Bool(true),
        ast::Value::Bool(true),
        ast::Value::Bool(true),
        ast::Value::Bool(true),
    ]];
    for mut row in stored_rows(SystemCatalog::Roles, engine, txn)? {
        if matches!(row.first(), Some(ast::Value::Text(name)) if name == builtin) {
            continue;
        }
        if let Some(flag) = row.last_mut() {
            *flag = ast::Value::Bool(false);
        }
        out.push(row);
    }
    Ok(out)
}

/// A list of parameter types as a `TEXT[]` of their type names, an untyped parameter `NULL`.
fn type_names(types: &[Option<ColumnType>]) -> ast::Value {
    ast::Value::Array(
        types
            .iter()
            .map(|ty| ty.map_or(ast::Value::Null, |ty| ast::Value::Text(ddl::type_name(ty))))
            .collect(),
    )
}

/// `nusadb_functions`: the stored columns, with `param_count` an integer and `param_types` the type
/// name of each parameter (`NULL` for a function an earlier release stored without types).
fn functions(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let catalog = SystemCatalog::Functions;
    let Some((names, stored)) = stored_table(catalog.name(), engine, txn)? else {
        return Ok(Vec::new());
    };
    let mut out = typed_rows(catalog, &names, &stored);
    // Each row decoded whole as well, in the same scan order: a table an earlier release made has
    // no `param_types` column while the rows this release writes into it still carry their types,
    // and the attributes are stored as one text column the view splits.
    let decoded = function::all_functions(engine, txn)?;
    let run_by_triggers = function::functions_run_by_triggers(engine, txn)?;
    let types_at = names.iter().position(|name| name == "param_types");
    for ((row, raw), function) in out.iter_mut().zip(&stored).zip(decoded) {
        let types = match types_at.and_then(|at| raw.get(at)) {
            Some(ast::Value::Text(text)) => function::decode_param_types(text),
            _ if types_at.is_none() => function.param_types.clone(),
            _ => Vec::new(),
        };
        let has_params = matches!(row.get(1), Some(ast::Value::Int(count)) if *count > 0);
        if let Some(slot) = row.get_mut(7) {
            *slot = listed_types(has_params, &types);
        }
        if function.is_trigger_function(&run_by_triggers)
            && let Some(slot) = row.get_mut(5)
        {
            *slot = ast::Value::Text("TRIGGER".to_owned());
        }
        if let Some(slot) = row.get_mut(8) {
            *slot = ast::Value::Text(function.attributes.volatility.word().to_owned());
        }
        if let Some(slot) = row.get_mut(9) {
            *slot = ast::Value::Bool(function.attributes.strict);
        }
    }
    Ok(out)
}

/// The `param_types` value of a function: `NULL` for one with parameters stored without types, the
/// type names otherwise.
fn listed_types(has_params: bool, types: &[Option<ColumnType>]) -> ast::Value {
    if has_params && types.iter().all(Option::is_none) {
        ast::Value::Null
    } else {
        type_names(types)
    }
}

/// `nusadb_procedures`: the stored columns, with `param_count` an integer, and the mode (`IN`,
/// `OUT`, `INOUT`) and the type name of each parameter in order.
fn procedures(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let mut out = stored_rows(SystemCatalog::Procedures, engine, txn)?;
    let decoded = procedure::all_procedures(engine, txn)?;
    for (row, procedure) in out.iter_mut().zip(decoded) {
        let modes = procedure
            .params
            .iter()
            .map(|p| {
                ast::Value::Text(
                    match p.mode {
                        ast::ParamMode::In => "IN",
                        ast::ParamMode::Out => "OUT",
                        ast::ParamMode::InOut => "INOUT",
                    }
                    .to_owned(),
                )
            })
            .collect();
        let types: Vec<Option<ColumnType>> = procedure.params.iter().map(|p| p.ty).collect();
        if let Some(slot) = row.get_mut(7) {
            *slot = ast::Value::Array(modes);
        }
        if let Some(slot) = row.get_mut(8) {
            *slot = type_names(&types);
        }
    }
    Ok(out)
}

/// `nusadb_relation_sizes`: one row per table and materialized view (`kind` `table`) and one per
/// index of each that keeps pages (`kind` `index`), with the pages it takes now and their bytes.
/// A table's row counts its tree, overflow pages included, and none of its indexes. The counts are
/// taken by walking each table's pages, so reading the catalog costs about what reading every
/// table once does; `NULL` when the engine keeps no pages.
fn relation_sizes(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let page = nusadb_core::PAGE_SIZE as u64;
    let pages_and_bytes = |pages: Option<u64>| {
        let count = |n: u64| ast::Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
        pages.map_or([ast::Value::Null, ast::Value::Null], |p| {
            [count(p), count(p.saturating_mul(page))]
        })
    };
    let mut out = Vec::new();
    for (schema, name) in engine.list_tables_qualified_as_of(txn)? {
        if name.starts_with(crate::SYSTEM_TABLE_PREFIX) {
            continue;
        }
        let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name)? else {
            continue;
        };
        let [pages, bytes] = pages_and_bytes(engine.table_page_count(table.id)?);
        out.push(vec![
            ast::Value::Text(schema.clone()),
            ast::Value::Text(name.clone()),
            ast::Value::Text(name.clone()),
            ast::Value::Text("table".to_owned()),
            pages,
            bytes,
        ]);
        let mut indexes = engine.list_indexes_as_of(txn, table.id)?;
        indexes.sort_by(|a, b| a.name.cmp(&b.name));
        for def in indexes {
            let Some(id) = engine.lookup_table_index(table.id, &def.name)? else {
                continue;
            };
            let Some(count) = engine.index_page_count(id)? else {
                continue;
            };
            let [pages, bytes] = pages_and_bytes(Some(count));
            out.push(vec![
                ast::Value::Text(schema.clone()),
                ast::Value::Text(name.clone()),
                ast::Value::Text(def.name),
                ast::Value::Text("index".to_owned()),
                pages,
                bytes,
            ]);
        }
    }
    Ok(out)
}

/// `nusadb_table_stats`: one row per table and materialized view.
///
/// - `estimated_rows`: the engine's running count of live rows, kept current by every committed
///   write (the first read after the server starts counts the table's rows once);
/// - `analyzed_rows`: the live rows the last `ANALYZE` counted, `NULL` before the first one;
/// - `size_bytes`: the bytes the rows `ANALYZE` read take as stored, rounded up to whole pages, as of
///   that `ANALYZE` (`NULL` before the first one, and for statistics an earlier release took, which
///   did not count them);
/// - `changes_since_analyze`: rows inserted, updated or deleted since then.
fn table_stats(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let page = i64::try_from(nusadb_core::PAGE_SIZE).unwrap_or(i64::MAX);
    let count = |n: u64| ast::Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
    let mut out = Vec::new();
    for (schema, name) in engine.list_tables_qualified_as_of(txn)? {
        if name.starts_with(crate::SYSTEM_TABLE_PREFIX) {
            continue;
        }
        let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name)? else {
            continue;
        };
        let stats = engine.table_stats(table.id)?;
        let size = stats.as_ref().map_or(ast::Value::Null, |s| {
            if s.page_count == 0 && s.row_count > 0 {
                ast::Value::Null
            } else {
                ast::Value::Int(
                    i64::try_from(s.page_count)
                        .unwrap_or(i64::MAX)
                        .saturating_mul(page),
                )
            }
        });
        out.push(vec![
            ast::Value::Text(schema),
            ast::Value::Text(name),
            count(engine.approx_row_count(table.id)?),
            stats
                .as_ref()
                .map_or(ast::Value::Null, |s| count(s.row_count)),
            size,
            count(engine.churn_since_analyze(table.id)?),
        ]);
    }
    Ok(out)
}
