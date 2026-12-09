//! The name `CREATE INDEX` gives an index it is not given a name for.
//!
//! The name is `<table>_<part>[_<part>...]_idx`: one part for each key column and each `INCLUDE`
//! column, in order. A key column's part is its name. A key expression's part is the name a query
//! would give a column computed by it when that is a name of its own: a function call's function
//! name (`lower(email)` gives `lower`), a column's name, also inside a cast (`(code::text)` gives
//! `code`), the type of a cast of a value, `case`, `array`, `exists`, `row`; any other expression
//! gives `expr`. A part repeated in one key is numbered (`expr`, `expr1`, ...). The table name and
//! the parts are shortened to keep the name within 63 bytes, and when an index, table, view or
//! sequence holds the name already, the suffix is numbered: `_idx1`, `_idx2`, ...

use sqlparser::ast as sql;

/// The longest name the generator makes, in bytes.
const MAX_NAME_BYTES: usize = 63;

/// The part a key expression gives the generated name; `None` when it has no name of its own.
pub(super) fn expression_part(expr: &sql::Expr) -> Option<String> {
    figure(expr).map(|(name, _)| name)
}

/// The name `expr` would give a result column, and how strongly it names it: 2 for a column, a
/// function or a keyword form, 1 for the type of a cast of an unnamed value.
fn figure(expr: &sql::Expr) -> Option<(String, u8)> {
    use sql::Expr as E;
    let strong = |name: &str| Some((name.to_owned(), 2));
    match expr {
        E::Identifier(ident) => Some((super::fold_ident(ident), 2)),
        E::CompoundIdentifier(parts) => parts.last().map(|ident| (super::fold_ident(ident), 2)),
        E::Function(function) => function_name(&function.name).map(|name| (name, 2)),
        E::Nested(inner) => figure(inner),
        E::Collate { expr, .. } => figure(expr),
        E::Cast {
            expr, data_type, ..
        } => match figure(expr) {
            Some(named) if named.1 > 1 => Some(named),
            _ => Some((type_part(data_type), 1)),
        },
        E::TypedString(typed) => Some((type_part(&typed.data_type), 1)),
        E::Interval(_) => Some(("interval".to_owned(), 1)),
        E::Case { .. } => strong("case"),
        E::Array(_) => strong("array"),
        E::Exists { .. } => strong("exists"),
        E::Tuple(_) => strong("row"),
        E::Ceil { .. } => strong("ceil"),
        E::Floor { .. } => strong("floor"),
        E::Position { .. } => strong("position"),
        E::Substring { .. } => strong("substring"),
        E::Overlay { .. } => strong("overlay"),
        E::Extract { .. } => strong("extract"),
        E::AtTimeZone { .. } => strong("timezone"),
        E::Trim { trim_where, .. } => strong(match trim_where {
            Some(sql::TrimWhereField::Leading) => "ltrim",
            Some(sql::TrimWhereField::Trailing) => "rtrim",
            _ => "btrim",
        }),
        _ => None,
    }
}

/// The last part of a function's name, folded like any identifier.
fn function_name(name: &sql::ObjectName) -> Option<String> {
    name.0
        .last()
        .and_then(sql::ObjectNamePart::as_ident)
        .map(super::fold_ident)
}

/// The name of a cast's type, as the reference catalog spells the built-in ones (`int4` for
/// `INT`, `varchar` for `VARCHAR(n)`).
fn type_part(data_type: &sql::DataType) -> String {
    let text = data_type.to_string().to_ascii_lowercase();
    let base = text.split('(').next().unwrap_or("").trim();
    let spelled = match base {
        "int" | "integer" | "int4" => "int4",
        "bigint" | "int8" => "int8",
        "smallint" | "int2" => "int2",
        "real" | "float4" => "float4",
        "double precision" | "float" | "float8" | "double" => "float8",
        "boolean" | "bool" => "bool",
        "character varying" | "varchar" => "varchar",
        "character" | "char" | "bpchar" => "bpchar",
        "decimal" | "numeric" | "dec" => "numeric",
        "timestamp with time zone" | "timestamptz" => "timestamptz",
        "timestamp" | "timestamp without time zone" => "timestamp",
        "time with time zone" | "timetz" => "timetz",
        "time" | "time without time zone" => "time",
        other => other.rsplit('.').next().unwrap_or(other),
    };
    spelled.trim_matches('"').to_owned()
}

/// The parts of a generated name, one per key and `INCLUDE` column in order, a repeated part
/// numbered so the parts differ.
pub(super) fn distinct_parts<I: IntoIterator<Item = String>>(parts: I) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in parts {
        let mut name = part.clone();
        let mut n = 0u32;
        while out.contains(&name) {
            n += 1;
            let digits = n.to_string();
            let keep = clip(&part, MAX_NAME_BYTES.saturating_sub(digits.len()));
            name = format!("{keep}{digits}");
        }
        out.push(name);
    }
    out
}

/// The longest prefix of `text` of at most `bytes` bytes that ends on a character boundary.
fn clip(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or("")
}

/// The parts joined with `_`, stopping once the joined text reaches the longest name.
fn joined_parts(parts: &[String]) -> String {
    let mut out = String::new();
    for part in parts {
        if !out.is_empty() {
            out.push('_');
        }
        out.push_str(part);
        if out.len() > MAX_NAME_BYTES {
            break;
        }
    }
    out
}

/// `table`, `parts` and `label` joined with `_`, the table name and the parts shortened (the
/// longer one first) to keep the result within the longest name.
fn object_name(table: &str, parts: &str, label: &str) -> String {
    let overhead = 1 + label.len() + 1;
    let available = MAX_NAME_BYTES.saturating_sub(overhead);
    let (mut table_bytes, mut part_bytes) = (table.len(), parts.len());
    while table_bytes + part_bytes > available {
        if table_bytes > part_bytes {
            table_bytes -= 1;
        } else {
            part_bytes -= 1;
        }
    }
    format!(
        "{}_{}_{label}",
        clip(table, table_bytes),
        clip(parts, part_bytes)
    )
}

/// The name an index of `table` over `parts` (see [`distinct_parts`]) is given: the first of
/// `<table>_<parts>_idx`, `..._idx1`, `..._idx2`, ... that `taken` says is free.
///
/// # Errors
/// What `taken` returns.
pub(super) fn choose<E>(
    table: &str,
    parts: &[String],
    mut taken: impl FnMut(&str) -> Result<bool, E>,
) -> Result<String, E> {
    let parts = joined_parts(parts);
    let mut name = object_name(table, &parts, "idx");
    let mut pass = 0u32;
    while taken(&name)? {
        pass += 1;
        name = object_name(table, &parts, &format!("idx{pass}"));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(sql: &str) -> Option<String> {
        let dialect = super::super::NusaParserDialect;
        let mut parser = sqlparser::parser::Parser::new(&dialect)
            .try_with_sql(sql)
            .unwrap();
        expression_part(&parser.parse_expr().unwrap())
    }

    #[test]
    fn an_expression_names_its_part_as_a_result_column() {
        assert_eq!(part("lower(email)").as_deref(), Some("lower"));
        assert_eq!(part("public.f(a)").as_deref(), Some("f"));
        assert_eq!(part("(code::text)").as_deref(), Some("code"));
        assert_eq!(part("'1'::int").as_deref(), Some("int4"));
        assert_eq!(part("CAST(1 AS varchar(3))").as_deref(), Some("varchar"));
        assert_eq!(part("CASE WHEN a THEN 1 END").as_deref(), Some("case"));
        assert_eq!(part("COALESCE(a, b)").as_deref(), Some("coalesce"));
        assert_eq!(part("TRIM(a)").as_deref(), Some("btrim"));
        assert_eq!(part("a + 1").as_deref(), None);
        assert_eq!(part("-a").as_deref(), None);
        assert_eq!(part("a IS NULL").as_deref(), None);
    }

    #[test]
    fn repeated_parts_are_numbered() {
        let parts = distinct_parts(["expr", "a", "expr", "expr"].map(str::to_owned));
        assert_eq!(parts, ["expr", "a", "expr1", "expr2"]);
    }

    #[test]
    fn a_taken_name_is_numbered_and_a_long_one_is_shortened() {
        let taken = ["t_id_idx", "t_id_idx1"];
        let name = choose::<()>("t", &["id".to_owned()], |n| Ok(taken.contains(&n))).unwrap();
        assert_eq!(name, "t_id_idx2");
        let long_table = "a".repeat(70);
        let name = choose::<()>(&long_table, &["b".repeat(10)], |_| Ok(false)).unwrap();
        assert_eq!(name, format!("{}_{}_idx", "a".repeat(48), "b".repeat(10)));
        assert_eq!(name.len(), 63);
    }
}
