//! The definition of every index, and the parts of it the index catalog does not keep.
//!
//! # Key order and method
//!
//! An index is always built ascending, and `USING gin`, `gist` and `spgist` back onto the B-tree,
//! so the engine's index catalog keeps neither a key's `DESC` / `NULLS FIRST` / `NULLS LAST` nor
//! those method names. `CREATE INDEX` records them in the SQL-layer catalog
//! `nusadb_index_options`, one row per index that has any (`(name, def)`), naming the table and the
//! key the index was made over. A row counts only while the index of its name is on that table
//! over that key; `DROP INDEX` removes it, and a partition's index copies its parent index's.
//!
//! # `nusadb_indexes`
//!
//! The system catalog `nusadb_indexes` lists every index with the `CREATE INDEX` statement that
//! makes it again: its uniqueness, method, keys with their order, operator class (for a vector
//! index), `INCLUDE` columns, `NULLS NOT DISTINCT` and `WHERE` clause.

use std::collections::HashMap;

use super::*;
use nusadb_core::IndexDef;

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
    /// The table the index was made on.
    table: u64,
    /// Its key: column names or key expressions, in order.
    keys: Vec<String>,
    /// The declared method, when the catalog's kind does not name it (`gin`, `gist`, `spgist`).
    method: Option<String>,
    /// Each key's order (`DESC`, `NULLS FIRST`, `DESC NULLS LAST`, ...), empty for the default.
    orders: Vec<String>,
}

impl IndexOptions {
    fn encode(&self) -> String {
        let join = |items: &[String]| items.join(&ITEM_SEP.to_string());
        format!(
            "1{FIELD_SEP}{}{FIELD_SEP}{}{FIELD_SEP}{}{FIELD_SEP}{}",
            self.table,
            join(&self.keys),
            self.method.as_deref().unwrap_or(""),
            join(&self.orders)
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut fields = text.split(FIELD_SEP);
        if fields.next()? != "1" {
            return None;
        }
        let table = fields.next()?.parse().ok()?;
        let split = |field: &str| -> Vec<String> {
            if field.is_empty() {
                Vec::new()
            } else {
                field.split(ITEM_SEP).map(str::to_owned).collect()
            }
        };
        let keys = split(fields.next()?);
        let method = Some(fields.next()?.to_owned()).filter(|m| !m.is_empty());
        let orders = split(fields.next()?);
        Some(Self {
            table,
            keys,
            method,
            orders,
        })
    }

    /// Whether these options are `def`'s: made on its table over its key.
    fn belong_to(&self, def: &IndexDef) -> bool {
        self.table == def.table.0 && self.keys == key_of(def)
    }
}

/// The key of `def`: its columns, or its key expressions.
fn key_of(def: &IndexDef) -> Vec<String> {
    if def.columns.is_empty() {
        def.key_exprs.clone()
    } else {
        def.columns.clone()
    }
}

/// Record what `CREATE INDEX` gave the index `def` beyond its catalog entry: the declared method
/// when it is not the catalog's kind, and each key's order. An index with neither keeps no row, and
/// a row left under its name by an earlier index goes.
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
    if method.is_none() && orders.iter().all(String::is_empty) {
        return forget(engine, txn, &def.name);
    }
    let options = IndexOptions {
        table: def.table.0,
        keys: key_of(def),
        method,
        orders: orders.to_vec(),
    };
    store_view_def(engine, txn, OPTIONS_CATALOG, &def.name, &options.encode())
}

/// Forget what was recorded for the index `name` (it was dropped).
///
/// # Errors
/// Storage errors.
pub(super) fn forget(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<(), Error> {
    if engine.lookup_table_as_of(txn, OPTIONS_CATALOG)?.is_some() {
        delete_view_def(engine, txn, OPTIONS_CATALOG, name)?;
    }
    Ok(())
}

/// Give the partition index `child`, just built from the index `parent` of its partitioned table,
/// what was recorded for `parent`.
///
/// # Errors
/// Storage errors.
pub(super) fn copy_to_partition(
    engine: &dyn StorageEngine,
    txn: TxnId,
    parent: &IndexDef,
    child: &IndexDef,
) -> Result<(), Error> {
    let Some(options) = load_view_def(engine, txn, OPTIONS_CATALOG, &parent.name)?
        .as_deref()
        .and_then(IndexOptions::decode)
        .filter(|o| o.belong_to(parent))
    else {
        return Ok(());
    };
    record(
        engine,
        txn,
        child,
        options.method.as_deref(),
        &options.orders,
    )
}

/// Every recorded row, by index name.
fn all_options(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<HashMap<String, IndexOptions>, Error> {
    let mut out = HashMap::new();
    let Some(cat) = engine.lookup_table_as_of(txn, OPTIONS_CATALOG)? else {
        return Ok(out);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(name), ast::Value::Text(def)] =
            row::decode(&bytes, &OPTIONS_SCHEMA)?.as_slice()
            && let Some(options) = IndexOptions::decode(def)
        {
            out.insert(name.clone(), options);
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
        let constraints: Vec<String> = engine
            .list_constraints_as_of(txn, table.id)?
            .into_iter()
            .map(|c| c.name)
            .chain(
                engine
                    .list_foreign_keys_as_of(txn, table.id)?
                    .into_iter()
                    .filter(|fk| fk.child_table == table.id)
                    .map(|fk| fk.name),
            )
            .collect();
        for def in indexes {
            let own = options.get(&def.name).filter(|o| o.belong_to(&def));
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
    fn stored_options_read_back_and_belong_to_their_index_only() {
        let options = IndexOptions {
            table: 7,
            keys: vec!["a".to_owned(), "lower(b)".to_owned()],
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
        assert!(options.belong_to(&def));
        def.table = nusadb_core::TableId(8);
        assert!(!options.belong_to(&def));
        def.table = nusadb_core::TableId(7);
        def.key_exprs.pop();
        assert!(!options.belong_to(&def));
        assert_eq!(IndexOptions::decode("2\t7\ta\t\t"), None);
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
