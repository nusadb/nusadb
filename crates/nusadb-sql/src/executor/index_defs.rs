//! The definition of every index, and the parts of it the index catalog does not keep.
//!
//! # Key order and method
//!
//! An index is always built ascending, and `USING gin`, `gist` and `spgist` back onto the B-tree,
//! so the engine's index catalog keeps neither a key's `DESC` / `NULLS FIRST` / `NULLS LAST` nor
//! those method names. `CREATE INDEX` records them in the SQL-layer catalog
//! `nusadb_index_options`, one row per index that has any (`(name, def)`). The row names the index
//! by its name and by the engine's id of it, and is read only for the index of that name and that
//! id: an index made again under the name, by this release or by an earlier one that keeps no such
//! rows, is another index, and the row says nothing about it. Indexes of one name in two schemas
//! each keep their own row under that name, told apart by the id. An index keeps its name and its row
//! through every operation that rebuilds it (`TRUNCATE`, `REINDEX`, a column rename or type
//! change), which carries the row over to the rebuilt index's id. Every statement that drops an
//! index removes the row with it (`DROP INDEX`, also of the partitions' indexes it takes along,
//! `DROP TABLE`, `DROP SCHEMA ... CASCADE`, `ALTER TABLE ... DROP COLUMN`, dropping a materialized
//! view or an exclusion constraint), all in the dropping transaction. A partition's index copies
//! its parent index's row, and an index made by `CREATE INDEX` replaces any row under its name. A
//! constraint's index is always built ascending with the default method, so no row is read for one.
//!
//! # `nusadb_indexes`
//!
//! The system catalog `nusadb_indexes` lists every index with the `CREATE INDEX` statement that
//! makes it again: its uniqueness, method, keys with their order, operator class (for a vector
//! index), `INCLUDE` columns, `NULLS NOT DISTINCT` and `WHERE` clause.

use std::collections::HashMap;

use super::*;
use nusadb_core::{IndexDef, IndexId};

/// The SQL-layer catalog of the key order and method `CREATE INDEX` was given.
const OPTIONS_CATALOG: &str = "nusadb_index_options";

/// `(name, def)`, both text.
const OPTIONS_SCHEMA: [ColumnType; 2] = [ColumnType::Text, ColumnType::Text];

/// Separates the fields of a stored row's `def`.
const FIELD_SEP: char = '\t';

/// Separates the items of a list inside a field.
const ITEM_SEP: char = '\u{1f}';

/// What `CREATE INDEX` was given that the index catalog does not keep.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexOptions {
    /// The engine's id of the index these options were given to.
    index: IndexId,
    /// The declared method, when the catalog's kind does not name it (`gin`, `gist`, `spgist`).
    method: Option<String>,
    /// Each key's order (`DESC`, `NULLS FIRST`, `DESC NULLS LAST`, ...), empty for the default.
    orders: Vec<String>,
}

impl IndexOptions {
    fn encode(&self) -> String {
        let join = |items: &[String]| items.join(&ITEM_SEP.to_string());
        format!(
            "3{FIELD_SEP}{}{FIELD_SEP}{}{FIELD_SEP}{}",
            self.index.0,
            self.method.as_deref().unwrap_or(""),
            join(&self.orders)
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut fields = text.split(FIELD_SEP);
        if fields.next()? != "3" {
            return None;
        }
        let index = IndexId(fields.next()?.parse().ok()?);
        let split = |field: &str| -> Vec<String> {
            if field.is_empty() {
                Vec::new()
            } else {
                field.split(ITEM_SEP).map(str::to_owned).collect()
            }
        };
        let method = Some(fields.next()?.to_owned()).filter(|m| !m.is_empty());
        let orders = split(fields.next()?);
        Some(Self {
            index,
            method,
            orders,
        })
    }

    /// Whether these options are those of the index `def`, whose id is `id`: they were given to
    /// that index, they hold no orders or one per key, and a declared method only over a B-tree.
    fn fit(&self, def: &IndexDef, id: IndexId) -> bool {
        let keys = if def.columns.is_empty() {
            def.key_exprs.len()
        } else {
            def.columns.len()
        };
        self.index == id
            && (self.orders.is_empty() || self.orders.len() == keys)
            && (self.method.is_none() || def.kind == nusadb_core::IndexKind::BTree)
    }
}

/// Record what `CREATE INDEX` gave the index `def` beyond its catalog entry: the declared method
/// when it is not the catalog's kind, and each key's order. An index with neither keeps no row.
///
/// # Errors
/// Storage errors.
pub(super) fn record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    def: &IndexDef,
    method: Option<&str>,
    orders: &[String],
) -> Result<(), Error> {
    let method = method
        .filter(|m| matches!(*m, "gin" | "gist" | "spgist"))
        .map(str::to_owned);
    let Some(index) = engine.lookup_table_index(def.table, &def.name)? else {
        return Ok(());
    };
    forget_rows(engine, txn, |name, held| {
        name == def.name && held.is_none_or(|held| held == index)
    })?;
    if method.is_none() && orders.iter().all(String::is_empty) {
        return Ok(());
    }
    let options = IndexOptions {
        index,
        method,
        orders: orders.to_vec(),
    };
    insert_row(engine, txn, &def.name, &options)
}

/// Add the row `(name, options)` to the catalog, which may hold rows of other indexes of the name.
fn insert_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    options: &IndexOptions,
) -> Result<(), Error> {
    let cat = ensure_view_catalog(engine, txn, OPTIONS_CATALOG)?;
    let row = [
        ast::Value::Text(name.to_owned()),
        ast::Value::Text(options.encode()),
    ];
    engine.insert(txn, cat, &row::encode(&row, &OPTIONS_SCHEMA)?)?;
    Ok(())
}

/// The row recorded for the index `name` whose id is `id`, if there is one.
fn load_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    id: IndexId,
) -> Result<Option<IndexOptions>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, OPTIONS_CATALOG)? else {
        return Ok(None);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(n), ast::Value::Text(def)] =
            row::decode(&bytes, &OPTIONS_SCHEMA)?.as_slice()
            && n == name
            && let Some(options) = IndexOptions::decode(def)
            && options.index == id
        {
            return Ok(Some(options));
        }
    }
    Ok(None)
}

/// Delete every row for which `gone(name, id)` holds; `id` is `None` for a row that does not read.
fn forget_rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    gone: impl Fn(&str, Option<IndexId>) -> bool,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, OPTIONS_CATALOG)? else {
        return Ok(());
    };
    let mut doomed = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(name), ast::Value::Text(def)] =
            row::decode(&bytes, &OPTIONS_SCHEMA)?.as_slice()
            && gone(name, IndexOptions::decode(def).map(|o| o.index))
        {
            doomed.push(tid);
        }
    }
    drop(scan);
    for tid in doomed {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(())
}

/// Carry what was recorded for the index `name` over to the id `to` a rebuild gave it in place of
/// `from`. A row recorded for another index under the name is left as it is.
///
/// # Errors
/// Storage errors.
pub(super) fn carry(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    from: IndexId,
    to: IndexId,
) -> Result<(), Error> {
    let Some(mut options) = load_row(engine, txn, name, from)? else {
        return Ok(());
    };
    forget_all(engine, txn, &[from])?;
    options.index = to;
    insert_row(engine, txn, name, &options)
}

/// Forget what was recorded for the index `id` (it was dropped).
///
/// # Errors
/// Storage errors.
pub(super) fn forget(engine: &dyn StorageEngine, txn: TxnId, id: IndexId) -> Result<(), Error> {
    forget_all(engine, txn, &[id])
}

/// Forget what was recorded for each of the indexes `ids` (they were dropped), in one pass over
/// the catalog.
///
/// # Errors
/// Storage errors.
pub(super) fn forget_all(
    engine: &dyn StorageEngine,
    txn: TxnId,
    ids: &[IndexId],
) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    forget_rows(engine, txn, |_, held| {
        held.is_some_and(|held| ids.contains(&held))
    })
}

/// Forget what was recorded for every index of `table` (it is being dropped).
///
/// # Errors
/// Storage errors.
pub(super) fn forget_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
) -> Result<(), Error> {
    let mut ids = Vec::new();
    for def in engine.list_indexes_as_of(txn, table)? {
        if let Some(id) = engine.lookup_table_index(table, &def.name)? {
            ids.push(id);
        }
    }
    forget_all(engine, txn, &ids)
}

/// Give the partition index `child`, just built from the index `parent` of its partitioned table,
/// what was recorded for `parent` (or nothing, when nothing was).
///
/// # Errors
/// Storage errors.
pub(super) fn copy_to_partition(
    engine: &dyn StorageEngine,
    txn: TxnId,
    parent: &IndexDef,
    child: &IndexDef,
) -> Result<(), Error> {
    let Some(parent_id) = engine.lookup_table_index(parent.table, &parent.name)? else {
        return record(engine, txn, child, None, &[]);
    };
    let options =
        load_row(engine, txn, &parent.name, parent_id)?.filter(|o| o.fit(parent, parent_id));
    record(
        engine,
        txn,
        child,
        options.as_ref().and_then(|o| o.method.as_deref()),
        options.as_ref().map_or(&[], |o| o.orders.as_slice()),
    )
}

/// Every recorded row, by the id of its index.
fn all_options(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<HashMap<IndexId, IndexOptions>, Error> {
    let mut out = HashMap::new();
    let Some(cat) = engine.lookup_table_as_of(txn, OPTIONS_CATALOG)? else {
        return Ok(out);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(_), ast::Value::Text(def)] =
            row::decode(&bytes, &OPTIONS_SCHEMA)?.as_slice()
            && let Some(options) = IndexOptions::decode(def)
        {
            out.insert(options.index, options);
        }
    }
    Ok(out)
}

/// The keywords a definition quotes when they are a name: every keyword that cannot stand for a
/// name unquoted in every place one can appear. Sorted.
const KEYWORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "case",
    "cast",
    "char",
    "character",
    "check",
    "coalesce",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "dec",
    "decimal",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "exists",
    "extract",
    "false",
    "fetch",
    "float",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "greatest",
    "group",
    "grouping",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "inout",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "least",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "national",
    "natural",
    "nchar",
    "none",
    "normalize",
    "not",
    "notnull",
    "null",
    "nullif",
    "numeric",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "outer",
    "overlaps",
    "overlay",
    "placing",
    "position",
    "precision",
    "primary",
    "real",
    "references",
    "returning",
    "right",
    "row",
    "select",
    "session_user",
    "setof",
    "similar",
    "smallint",
    "some",
    "substring",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "time",
    "timestamp",
    "to",
    "trailing",
    "treat",
    "trim",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "values",
    "varchar",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

/// `name` as the definition writes it: bare when it reads back as itself (lowercase letters, digits
/// and underscores, not starting with a digit, and none of [`KEYWORDS`]), else quoted.
pub(super) fn ident(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain && KEYWORDS.binary_search(&name).is_err() {
        name.to_owned()
    } else {
        crate::analyzer::quote_identifier(name)
    }
}

/// `sql` in parentheses, unless one pair already encloses all of it.
fn parenthesized(sql: &str) -> String {
    let enclosed = sql.starts_with('(') && {
        let mut depth = 0usize;
        let mut closes_at_end = false;
        for (at, c) in sql.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        closes_at_end = at + 1 == sql.len();
                        break;
                    }
                },
                _ => {},
            }
        }
        closes_at_end
    };
    if enclosed {
        sql.to_owned()
    } else {
        format!("({sql})")
    }
}

/// A key expression as the definition writes it: a function call as is, any other expression in
/// parentheses.
fn expression_key(sql: &str) -> String {
    if crate::parser::is_function_call(sql) {
        sql.to_owned()
    } else {
        parenthesized(sql)
    }
}

/// The `CREATE INDEX` statement that makes `def` again, on the table `schema.table`.
fn definition(schema: &str, table: &str, def: &IndexDef, options: Option<&IndexOptions>) -> String {
    let quote = ident;
    let method = options
        .and_then(|o| o.method.clone())
        .unwrap_or_else(|| method_name(def.kind).to_owned());
    let keys: Vec<String> = if def.columns.is_empty() {
        def.key_exprs.iter().map(|e| expression_key(e)).collect()
    } else {
        def.columns.iter().map(|c| quote(c)).collect()
    };
    let keys: Vec<String> = keys
        .into_iter()
        .enumerate()
        .map(|(at, key)| {
            match options
                .and_then(|o| o.orders.get(at))
                .filter(|o| !o.is_empty())
            {
                Some(order) => format!("{key} {order}"),
                None => key,
            }
        })
        .collect();
    let (predicate, nulls_not_distinct) =
        crate::parser::untag_index_predicate(def.predicate.as_deref());
    let mut out = format!(
        "CREATE {}INDEX {} ON {}.{} USING {method} ({})",
        if def.unique { "UNIQUE " } else { "" },
        quote(&def.name),
        quote(schema),
        quote(table),
        keys.join(", ")
    );
    if !def.include.is_empty() {
        let include: Vec<String> = def.include.iter().map(|c| quote(c)).collect();
        out.push_str(" INCLUDE (");
        out.push_str(&include.join(", "));
        out.push(')');
    }
    if nulls_not_distinct {
        out.push_str(" NULLS NOT DISTINCT");
    }
    if let Some(predicate) = predicate {
        out.push_str(" WHERE ");
        out.push_str(&parenthesized(predicate));
    }
    out
}

/// The method an index of `kind` is made with.
const fn method_name(kind: nusadb_core::IndexKind) -> &'static str {
    match kind {
        nusadb_core::IndexKind::BTree => "btree",
        nusadb_core::IndexKind::Hash => "hash",
        nusadb_core::IndexKind::Brin => "brin",
    }
}

/// `nusadb_indexes`: one row per index, `(schema, table, name, unique, method, definition,
/// constraint)`, the constraint being the primary key, unique, exclusion or foreign key
/// constraint the index belongs to (`NULL` for an index made by `CREATE INDEX`).
///
/// # Errors
/// Storage errors.
pub(super) fn rows(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let options = all_options(engine, txn)?;
    let mut out = Vec::new();
    for (schema_name, name) in engine.list_tables_qualified_as_of(txn)? {
        if name.starts_with(crate::SYSTEM_TABLE_PREFIX) {
            continue;
        }
        let Some(table) = engine.lookup_table_as_of_in(txn, &schema_name, &name)? else {
            continue;
        };
        let indexes = engine.list_indexes_as_of(txn, table.id)?;
        if indexes.is_empty() {
            continue;
        }
        let keys = engine.list_constraints_as_of(txn, table.id)?;
        let backing: std::collections::HashSet<nusadb_core::IndexId> =
            keys.iter().filter_map(|c| c.index).collect();
        let foreign_keys: Vec<String> = engine
            .list_foreign_keys_as_of(txn, table.id)?
            .into_iter()
            .filter(|fk| fk.child_table == table.id)
            .map(|fk| fk.name)
            .collect();
        let constraints: Vec<String> = keys
            .into_iter()
            .map(|c| c.name)
            .chain(foreign_keys.iter().cloned())
            .collect();
        for def in indexes {
            let id = engine.lookup_table_index(def.table, &def.name)?;
            // A constraint's index is built ascending with the default method.
            let backs_constraint =
                foreign_keys.contains(&def.name) || id.is_some_and(|id| backing.contains(&id));
            let own = id
                .and_then(|id| options.get(&id))
                .filter(|o| !backs_constraint && id.is_some_and(|id| o.fit(&def, id)));
            let method = own
                .and_then(|o| o.method.clone())
                .unwrap_or_else(|| method_name(def.kind).to_owned());
            out.push(vec![
                ast::Value::Text(schema_name.clone()),
                ast::Value::Text(name.clone()),
                ast::Value::Text(def.name.clone()),
                ast::Value::Bool(def.unique),
                ast::Value::Text(method),
                ast::Value::Text(definition(&schema_name, &name, &def, own)),
                constraints
                    .iter()
                    .find(|c| **c == def.name)
                    .map_or(ast::Value::Null, |c| ast::Value::Text(c.clone())),
            ]);
        }
    }
    let quote = ident;
    for vector in list_vector_indexes(engine, txn)? {
        let Some(table) = engine.lookup_table_as_of_in(txn, &vector.schema, &vector.table)? else {
            continue;
        };
        let Some(column) = table.columns.get(vector.column_ordinal) else {
            continue;
        };
        let definition = format!(
            "CREATE INDEX {} ON {}.{} USING hnsw ({} {})",
            quote(&vector.name),
            quote(&vector.schema),
            quote(&vector.table),
            quote(&column.name),
            vector.metric.operator_class()
        );
        out.push(vec![
            ast::Value::Text(vector.schema),
            ast::Value::Text(vector.table),
            ast::Value::Text(vector.name),
            ast::Value::Bool(false),
            ast::Value::Text("hnsw".to_owned()),
            ast::Value::Text(definition),
            ast::Value::Null,
        ]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::key_order;

    #[test]
    fn a_key_order_names_what_differs_from_the_default() {
        assert_eq!(key_order(None, None), "");
        assert_eq!(key_order(Some(false), Some(false)), "");
        assert_eq!(key_order(Some(true), None), "DESC");
        assert_eq!(key_order(Some(true), Some(true)), "DESC");
        assert_eq!(key_order(Some(true), Some(false)), "DESC NULLS LAST");
        assert_eq!(key_order(None, Some(true)), "NULLS FIRST");
    }

    #[test]
    fn stored_options_read_back_and_fit_their_index_only() {
        let id = IndexId(12);
        let options = IndexOptions {
            index: id,
            method: Some("gin".to_owned()),
            orders: vec![String::new(), "DESC".to_owned()],
        };
        assert_eq!(
            IndexOptions::decode(&options.encode()),
            Some(options.clone())
        );
        let mut def = IndexDef {
            name: "ix".to_owned(),
            table: nusadb_core::TableId(7),
            columns: Vec::new(),
            key_exprs: vec!["a".to_owned(), "lower(b)".to_owned()],
            predicate: None,
            include: Vec::new(),
            kind: nusadb_core::IndexKind::BTree,
            unique: false,
        };
        assert!(options.fit(&def, id));
        // Options given to another index under the name are not this one's.
        assert!(!options.fit(&def, IndexId(13)));
        def.kind = nusadb_core::IndexKind::Hash;
        assert!(!options.fit(&def, id));
        def.kind = nusadb_core::IndexKind::BTree;
        def.key_exprs.pop();
        assert!(!options.fit(&def, id));
        let no_orders = IndexOptions {
            index: id,
            method: Some("gin".to_owned()),
            orders: Vec::new(),
        };
        assert!(no_orders.fit(&def, id));
        def.key_exprs.clear();
        def.columns = vec!["a".to_owned(), "b".to_owned()];
        assert!(options.fit(&def, id));
        // A row of another shape, or one that names no index, is not read.
        assert_eq!(IndexOptions::decode("1\t7\ta\t\t"), None);
        assert_eq!(IndexOptions::decode("2\t\t"), None);
        assert_eq!(IndexOptions::decode("3\t\t\t"), None);
        assert_eq!(
            IndexOptions::decode("3\t5\t\t"),
            Some(IndexOptions {
                index: IndexId(5),
                method: None,
                orders: Vec::new()
            })
        );
    }

    #[test]
    fn parentheses_are_added_only_where_none_enclose_the_text() {
        assert_eq!(parenthesized("a > 0"), "(a > 0)");
        assert_eq!(parenthesized("(a > 0)"), "(a > 0)");
        assert_eq!(parenthesized("(a) + (b)"), "((a) + (b))");
        assert_eq!(expression_key("lower(b)"), "lower(b)");
        assert_eq!(expression_key("a + 1"), "(a + 1)");
        assert_eq!(ident("orders"), "orders");
        assert_eq!(ident("order"), "\"order\"");
        assert_eq!(ident("Mixed"), "\"Mixed\"");
        assert_eq!(ident("1a"), "\"1a\"");
    }
}
