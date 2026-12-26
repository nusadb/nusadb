//! DDL statement converters: ANALYZE, CREATE TABLE/INDEX/SEQUENCE/SCHEMA/VIEW, ALTER TABLE, DROP.
//!
//! Split verbatim out of `parser/mod.rs` (ADR 007); see that module for the
//! anti-corruption-layer contract. Cross-submodule converters resolve via `use super::*`.
#![allow(clippy::wildcard_imports)]

use super::*;

// === ANALYZE ==============================================================

/// Lower `ANALYZE [TABLE] name [(columns)]`. Dialect extras the engine has no
/// notion of — `PARTITION (...)`, `CACHE METADATA`, `NOSCAN` — are rejected so
/// the surface stays honest; `COMPUTE STATISTICS` is accepted and ignored
/// (it is the default behavior).
pub(super) fn convert_analyze(
    name: &sql::ObjectName,
    partitions: Option<&[sql::Expr]>,
    columns: Vec<sql::Ident>,
    cache_metadata: bool,
    noscan: bool,
) -> Result<ast::Statement, Error> {
    if partitions.is_some_and(|p| !p.is_empty()) {
        return unsupported("ANALYZE ... PARTITION");
    }
    if cache_metadata {
        return unsupported("ANALYZE ... CACHE METADATA");
    }
    if noscan {
        return unsupported("ANALYZE ... NOSCAN");
    }
    let (schema, table) = table_ref_name(name)?;
    Ok(ast::Statement::Analyze(ast::Analyze {
        schema,
        table: Some(table),
        columns: columns.into_iter().map(|c| fold_ident(&c)).collect(),
    }))
}

// === CREATE TABLE =========================================================

pub(super) fn convert_create_table(ct: sql::CreateTable) -> Result<ast::Statement, Error> {
    // `CREATE TEMP/TEMPORARY TABLE` is created in the session's non-durable temp schema (see
    // `analyze_create_table`); `GLOBAL`/`LOCAL` are treated alike, so `ct.global` is ignored. The
    // `ON COMMIT {PRESERVE ROWS | DELETE ROWS | DROP}` disposition is carried into the AST; a
    // non-default action on a non-temporary table is rejected by the analyzer (where the temp flag and
    // catalog are known), and the wire layer — which owns transaction boundaries — fires the action.
    let on_commit = match ct.on_commit {
        None | Some(sql::OnCommit::PreserveRows) => ast::OnCommit::PreserveRows,
        Some(sql::OnCommit::DeleteRows) => ast::OnCommit::DeleteRows,
        Some(sql::OnCommit::Drop) => ast::OnCommit::Drop,
    };
    // `PARTITION BY RANGE (col)` marks a range-partitioned parent; `PARTITION OF parent FOR VALUES
    // FROM (lo) TO (hi)` a range partition. Both are modelled; other strategies (LIST/HASH), unbounded
    // (MINVALUE/MAXVALUE), and DEFAULT partitions are rejected loudly rather than silently mis-stored.
    let partition_by = ct
        .partition_by
        .as_deref()
        .map(convert_partition_by)
        .transpose()?;
    let partition_of = convert_partition_of(ct.partition_of.as_ref(), ct.for_values.as_ref())?;
    if ct.clustered_by.is_some() {
        return unsupported("CREATE TABLE ... CLUSTERED BY is not supported");
    }
    // `CREATE TABLE ... AS <select>`: the schema is derived entirely from the query. An
    // explicit column list (which `sqlparser` only accepts in typed form here) and inline constraints
    // are out of scope for v1 — use column aliases in the `SELECT` to name the output columns.
    if let Some(query) = ct.query {
        if ct.temporary {
            // A CREATE TABLE AS SELECT does not carry the `temporary` flag through the CTAS AST path,
            // so a `CREATE TEMP TABLE ... AS SELECT` would silently land as a *persistent* table.
            // Reject loudly rather than mis-create it (silent-wrong class).
            return unsupported("CREATE TEMPORARY TABLE ... AS SELECT");
        }
        if partition_by.is_some() || partition_of.is_some() {
            return unsupported("CREATE TABLE ... AS SELECT combined with partitioning");
        }
        if !ct.columns.is_empty() {
            return unsupported(
                "CREATE TABLE ... AS SELECT with a column list (alias the SELECT columns instead)",
            );
        }
        if !ct.constraints.is_empty() {
            return unsupported("CREATE TABLE ... AS SELECT with table constraints");
        }
        let (schema, name) = table_ref_name(&ct.name)?;
        return Ok(ast::Statement::CreateTableAs(ast::CreateTableAs {
            schema,
            name,
            query: Box::new(convert_select(*query)?),
            if_not_exists: ct.if_not_exists,
        }));
    }
    // `CREATE TABLE t (LIKE src)` copies `src`'s columns. The `INCLUDING`/`EXCLUDING` options of
    // the parenthesized form are stripped and re-attached by the parse() pre-pass (sqlparser has
    // no grammar for them); the plain form's own DEFAULTS marker maps onto the same option.
    let mut like_defaults = false;
    let like_source = match &ct.like {
        Some(sql::CreateTableLikeKind::Parenthesized(l) | sql::CreateTableLikeKind::Plain(l)) => {
            like_defaults = l.defaults == Some(sql::CreateTableLikeDefaults::Including);
            Some(object_name(&l.name)?)
        },
        None => None,
    };
    // A `LIKE` source or an `INHERITS` parent supplies the columns, so an otherwise-empty column list
    // is fine then (a child may add none of its own).
    let inherits_present = ct
        .inherits
        .as_ref()
        .is_some_and(|parents| !parents.is_empty());
    if ct.columns.is_empty() && like_source.is_none() && !inherits_present && partition_of.is_none()
    {
        return unsupported("CREATE TABLE with no columns");
    }
    let (schema, name) = table_ref_name(&ct.name)?;
    let mut columns = Vec::with_capacity(ct.columns.len());
    let mut constraints = Vec::with_capacity(ct.constraints.len());
    for col in ct.columns {
        let (column, lifted) = convert_column_def(&col, true)?;
        columns.push(column);
        // Column-level CHECK / REFERENCES and named keys are lifted to table constraints.
        constraints.extend(lifted);
    }
    for constraint in ct.constraints {
        constraints.push(convert_table_constraint(constraint)?);
    }
    // A table-level `PRIMARY KEY (a, b)` makes its columns NOT NULL, as the column-level form does.
    for constraint in &constraints {
        if let ast::TableConstraint::PrimaryKey { columns: keys, .. } = constraint {
            for column in columns.iter_mut().filter(|c| keys.contains(&c.name)) {
                column.nullable = false;
            }
        }
    }
    let inherits = ct
        .inherits
        .into_iter()
        .flatten()
        .map(|parent| object_name(&parent))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ast::Statement::CreateTable(ast::CreateTable {
        schema,
        name,
        columns,
        constraints,
        if_not_exists: ct.if_not_exists,
        temporary: ct.temporary,
        like_source,
        like_options: ast::LikeOptions {
            defaults: like_defaults,
            ..ast::LikeOptions::default()
        },
        on_commit,
        inherits,
        partition_by,
        partition_of,
    }))
}

/// Convert `PARTITION BY {RANGE|LIST|HASH} (col)` on a partitioned parent. sqlparser models the
/// clause as a function-style expression `RANGE(col, ...)`; one or more simple key columns are
/// supported (an expression key is rejected loudly; `LIST` is narrowed to one column by the analyzer).
fn convert_partition_by(expr: &sql::Expr) -> Result<ast::PartitionBy, Error> {
    let sql::Expr::Function(func) = expr else {
        return unsupported("CREATE TABLE ... PARTITION BY with an unrecognized clause");
    };
    let strategy = match func.name.0.last() {
        Some(part) => part_ident(part)?.value.to_ascii_uppercase(),
        None => String::new(),
    };
    let strategy = match strategy.as_str() {
        "RANGE" => ast::PartitionStrategy::Range,
        "LIST" => ast::PartitionStrategy::List,
        "HASH" => ast::PartitionStrategy::Hash,
        _ => return unsupported("PARTITION BY must be RANGE, LIST, or HASH"),
    };
    let sql::FunctionArguments::List(list) = &func.args else {
        return unsupported("PARTITION BY needs at least one key column");
    };
    if list.args.is_empty() {
        return unsupported("PARTITION BY needs at least one key column");
    }
    let mut keys = Vec::with_capacity(list.args.len());
    for arg in &list.args {
        let sql::FunctionArg::Unnamed(sql::FunctionArgExpr::Expr(expr)) = arg else {
            return unsupported("PARTITION BY with a named or wildcard argument");
        };
        keys.push(match expr {
            sql::Expr::Identifier(col) => ast::PartitionKey::Column(fold_ident(col)),
            // An expression key: the reference grammar takes a bare column, a function call, or
            // a parenthesized expression (`PARTITION BY RANGE ((k % 10))`) — a bare `k % 10`
            // stays refused. The SQL text is kept for the partition catalog; re-analyzed
            // wherever key values are computed.
            other @ (sql::Expr::Nested(_) | sql::Expr::Function(_)) => {
                ast::PartitionKey::Expression {
                    expr: Box::new(convert_expr(other.clone())?),
                    sql: other.to_string(),
                }
            },
            _ => {
                return unsupported(
                    "PARTITION BY key must be a column, a function call, or a parenthesized                      expression",
                );
            },
        });
    }
    Ok(ast::PartitionBy { strategy, keys })
}

/// Convert `PARTITION OF parent FOR VALUES ...` into a bound (`FROM..TO` → range, `IN` → list,
/// `WITH (MODULUS/REMAINDER)` → hash, `DEFAULT` → the catch-all). A range bound element may be
/// `MINVALUE`/`MAXVALUE`; every element after a marker must repeat that marker (the reference
/// engine's `42804`).
fn convert_partition_of(
    parent: Option<&sql::ObjectName>,
    for_values: Option<&sql::ForValues>,
) -> Result<Option<ast::PartitionOf>, Error> {
    let (parent, for_values) = match (parent, for_values) {
        (None, None) => return Ok(None),
        (Some(_), None) => return unsupported("PARTITION OF without a FOR VALUES bound"),
        (None, Some(_)) => return unsupported("FOR VALUES without PARTITION OF"),
        (Some(p), Some(fv)) => (p, fv),
    };
    let bound = match for_values {
        sql::ForValues::From { from, to } => {
            // Each side is one value per key column: a plain literal expression, or an unbounded
            // MINVALUE/MAXVALUE marker. Once a marker appears, every following element must repeat
            // the same marker — otherwise the trailing values would silently never matter.
            let tuple =
                |bounds: &[sql::PartitionBoundValue]| -> Result<Vec<ast::RangeBoundValue>, Error> {
                    let mut out = Vec::with_capacity(bounds.len());
                    let mut marker: Option<&sql::PartitionBoundValue> = None;
                    for b in bounds {
                        if let Some(m) = marker
                            && b != m
                        {
                            let name = if matches!(m, sql::PartitionBoundValue::MinValue) {
                                "MINVALUE"
                            } else {
                                "MAXVALUE"
                            };
                            return Err(Error::Coded {
                                message: format!(
                                    "every bound following {name} must also be {name}"
                                ),
                                sqlstate: "42804", // datatype_mismatch — the reference engine's class
                            });
                        }
                        out.push(match b {
                            sql::PartitionBoundValue::Expr(expr) => {
                                ast::RangeBoundValue::Expr(convert_expr(expr.clone())?)
                            },
                            sql::PartitionBoundValue::MinValue => {
                                marker = Some(b);
                                ast::RangeBoundValue::MinValue
                            },
                            sql::PartitionBoundValue::MaxValue => {
                                marker = Some(b);
                                ast::RangeBoundValue::MaxValue
                            },
                        });
                    }
                    Ok(out)
                };
            ast::PartitionBound::Range {
                from: tuple(from)?,
                to: tuple(to)?,
            }
        },
        sql::ForValues::In(values) => {
            if values.is_empty() {
                return unsupported("PARTITION OF ... FOR VALUES IN () needs at least one value");
            }
            let converted = values
                .iter()
                .map(|v| convert_expr(v.clone()))
                .collect::<Result<Vec<_>, _>>()?;
            ast::PartitionBound::List(converted)
        },
        sql::ForValues::With { modulus, remainder } => ast::PartitionBound::Hash {
            modulus: *modulus,
            remainder: *remainder,
        },
        sql::ForValues::Default => ast::PartitionBound::Default,
    };
    // The parent may live in another schema (`PARTITION OF app.m`); carry the qualifier so the
    // analyzer resolves it like any other table reference.
    let (schema, parent) = table_ref_name(parent)?;
    Ok(Some(ast::PartitionOf {
        schema,
        parent,
        bound,
    }))
}

/// Convert a column definition, returning the [`ast::ColumnDef`] plus the column-level constraints
/// lifted to table constraints: `CHECK`, `REFERENCES`, and a `PRIMARY KEY` / `UNIQUE` given a name
/// with `CONSTRAINT name`. Column-local options (`NOT NULL`, an unnamed `PRIMARY KEY` / `UNIQUE`,
/// `DEFAULT`, `GENERATED`) are folded into the `ColumnDef` itself.
///
/// `synth_type_checks` controls whether the synthetic type-bound CHECKs (a `VARCHAR(n)` length limit
/// or a narrow-integer range) are lifted.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-column-option dispatch; length tracks the option set"
)]
pub(super) fn convert_column_def(
    col: &sql::ColumnDef,
    synth_type_checks: bool,
) -> Result<(ast::ColumnDef, Vec<ast::TableConstraint>), Error> {
    // SERIAL/BIGSERIAL/SMALLSERIAL: an auto-increment INT. sqlparser does not model it as a
    // keyword, so it arrives as a custom type name; map it to INT here and flag the column serial. It
    // implies NOT NULL. The SQL-standard `GENERATED ... AS IDENTITY` form (a column option) also sets
    // `serial` below.
    let mut serial = serial_kind(&col.data_type);
    // An unresolved bare custom type name (e.g. a user-defined `ENUM`) is deferred: the executor
    // resolves it against the type catalog at CREATE TABLE time, with `TEXT` as the storage
    // placeholder. Built-in / aliased / serial types resolve here as usual.
    let (ty, udt_name) = if serial {
        (ColumnType::Int, None)
    } else {
        match convert_data_type(&col.data_type) {
            Ok(ty) => (ty, None),
            Err(e) => match deferred_udt_name(&col.data_type)? {
                Some(name) => (ColumnType::Text, Some(name)),
                None => return Err(e),
            },
        }
    };
    let name = fold_ident(&col.name);
    let mut nullable = !serial;
    let mut identity_always = false;
    let mut identity_by_default = false;
    let mut primary_key = false;
    let mut unique = false;
    let mut default = None;
    let mut default_sql = None;
    let mut generated = None;
    let mut lifted = Vec::new();
    for opt in &col.options {
        // `CONSTRAINT name` before a column constraint names the CHECK, REFERENCES or key it
        // becomes.
        let mut constraint_name = opt.name.as_ref().map(fold_ident);
        match &opt.option {
            sql::ColumnOption::NotNull => nullable = false,
            sql::ColumnOption::Null => {},
            // `PRIMARY KEY` implies `NOT NULL`; a bare `UNIQUE` does not. (sqlparser 0.62 models
            // these as dedicated constraint structs; index hints on a column-level key are ignored.)
            // A named or deferrable key becomes a table constraint carrying the name and timing;
            // an unnamed immediate one stays a column flag. Either way an unnamed key is named by
            // the table's default rule, which is the same for both forms.
            sql::ColumnOption::PrimaryKey(pk) => {
                nullable = false;
                let deferral = convert_characteristics(pk.characteristics.as_ref())?;
                match constraint_name.take() {
                    None if !deferral.deferrable => primary_key = true,
                    key_name => lifted.push(ast::TableConstraint::PrimaryKey {
                        name: key_name,
                        columns: vec![name.clone()],
                        deferral,
                    }),
                }
            },
            sql::ColumnOption::Unique(u) => {
                let deferral = convert_characteristics(u.characteristics.as_ref())?;
                match constraint_name.take() {
                    None if !deferral.deferrable => unique = true,
                    key_name => lifted.push(ast::TableConstraint::Unique {
                        name: key_name,
                        columns: vec![name.clone()],
                        nulls_not_distinct: false,
                        deferral,
                    }),
                }
            },
            // `DEFAULT <expr>`. Capture the canonical SQL text too (like CHECK's
            // `predicate_sql`) so the executor can persist + re-parse it per write.
            sql::ColumnOption::Default(expr) => {
                default_sql = Some(expr.to_string());
                default = Some(Box::new(convert_expr(expr.clone())?));
            },
            // Column-level `CHECK (<expr>)` → a table-level CHECK constraint. The 0.62
            // `[NOT] ENFORCED` suffix is not modelled — rejected rather than silently enforced.
            sql::ColumnOption::Check(check) => {
                if check.enforced.is_some() {
                    return unsupported("CHECK constraint with ENFORCED / NOT ENFORCED");
                }
                super::exclusion::refuse_marker_check(&check.expr)?;
                lifted.push(ast::TableConstraint::Check {
                    name: constraint_name,
                    predicate_sql: check.expr.to_string(),
                    expr: convert_expr((*check.expr).clone())?,
                });
            },
            // Column-level `REFERENCES t (cols)` → a single-column table FK.
            sql::ColumnOption::ForeignKey(fk) => {
                let deferral = convert_characteristics(fk.characteristics.as_ref())?;
                if fk.match_kind.is_some() {
                    return unsupported("REFERENCES ... MATCH FULL/PARTIAL/SIMPLE");
                }
                let (referred_columns, on_delete_set_columns) =
                    super::fk_set_columns::split_referred_columns(&fk.referred_columns);
                lifted.push(ast::TableConstraint::ForeignKey {
                    name: constraint_name,
                    columns: vec![name.clone()],
                    foreign_table: referenced_table_name(&fk.foreign_table)?,
                    referred_columns,
                    on_delete: fk.on_delete.map(convert_referential_action),
                    on_delete_set_columns,
                    on_update: fk.on_update.map(convert_referential_action),
                    deferral,
                });
            },
            // `GENERATED ALWAYS AS (<expr>) [STORED|VIRTUAL]` — a computed column.
            sql::ColumnOption::Generated {
                generation_expr: Some(expr),
                generation_expr_mode,
                ..
            } => {
                let stored = matches!(
                    generation_expr_mode,
                    Some(sql::GeneratedExpressionMode::Stored)
                );
                generated = Some(ast::GeneratedColumn {
                    expr: Box::new(convert_expr(expr.clone())?),
                    sql: expr.to_string(),
                    stored,
                });
            },
            // `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY` — the SQL-standard auto-increment column
            // (no expression). Treated as a `SERIAL`: an INT backed by a per-column sequence,
            // implying NOT NULL. `ALWAYS` is stricter — it rejects an explicit value (#9a) — while
            // `BY DEFAULT` accepts one like `SERIAL`. `OVERRIDING` and identity sequence options are
            // ignored, so an `ALWAYS` column is always system-generated here.
            sql::ColumnOption::Generated {
                generation_expr: None,
                generated_as,
                ..
            } => {
                serial = true;
                nullable = false;
                identity_always = matches!(generated_as, sql::GeneratedAs::Always);
                identity_by_default = !identity_always;
            },
            // Column-level `COLLATE`: accept the byte-order `C`/`POSIX` (a no-op, since NusaDB
            // already sorts text by byte value) and reject a locale collation loudly.
            sql::ColumnOption::Collation(name) => require_byte_order_collation(name)?,
            other => return unsupported(&format!("column constraint `{other}`")),
        }
    }
    if synth_type_checks {
        if let Some(check) = char_length_check(&name, &col.data_type)? {
            lifted.push(check);
        }
        if let Some(check) = int_range_check(&name, &col.data_type)? {
            lifted.push(check);
        }
        if let Some(check) = array_element_check(&name, &col.data_type)? {
            lifted.push(check);
        }
        if let Some(check) = time_precision_check(&name, &col.data_type)? {
            lifted.push(check);
        }
    }
    let column = ast::ColumnDef {
        name,
        ty,
        udt_name,
        nullable,
        primary_key,
        unique,
        default,
        default_sql,
        generated,
        serial,
        identity_always,
        identity_by_default,
    };
    Ok((column, lifted))
}

/// The bare user-defined type name to defer to the executor when `convert_data_type` rejects a
/// column type: a `Custom` type with no modifiers named by a single identifier (e.g. an `ENUM`
/// name) or by a schema-qualified one (`schema.name`), resolved by the analyzer. `None` for anything
/// else, so the original "unsupported type" error stands.
pub(super) fn deferred_udt_name(ty: &sql::DataType) -> Result<Option<String>, Error> {
    let sql::DataType::Custom(name, modifiers) = ty else {
        return Ok(None);
    };
    if !modifiers.is_empty() {
        return Ok(None);
    }
    match name.0.as_slice() {
        [part] if part.as_ident().is_some() => super::type_ref_name(name, "a type").map(Some),
        [schema, part] if schema.as_ident().is_some() && part.as_ident().is_some() => {
            super::type_ref_name(name, "a type").map(Some)
        },
        _ => Ok(None),
    }
}

/// Desugar a `VARCHAR(n)` / `CHAR(n)` length limit into a synthetic `CHECK (length("col") <= n)`.
/// The `ColumnType::VarChar`/`Char` variants carry `n` only so the declared type round-trips in DDL;
/// they are stored as `TEXT` and do *not* enforce length themselves, so the limit is enforced here by
/// reusing the existing CHECK machinery + the `length` scalar (char-count).
/// NULL passes (CHECK is not FALSE), so the limit applies only to present values.
/// Returns `None` for an unbounded character type. `CHAR(n)` is blank-padded (bpchar): the limit
/// applies to the value with trailing blanks stripped, so a value overflowing only by trailing
/// blanks is accepted; `VARCHAR(n)` counts every character.
fn char_length_check(
    name: &str,
    data_type: &sql::DataType,
) -> Result<Option<ast::TableConstraint>, Error> {
    let bpchar = bpchar_as_character(data_type);
    let data_type = bpchar.as_ref().unwrap_or(data_type);
    let Some(limit) = char_length_limit(data_type) else {
        return Ok(None);
    };
    let col = name.replace('"', "\"\"");
    // CHAR(n)/CHARACTER(n) is blank-padded (bpchar): trailing blanks are insignificant, so the limit
    // applies to the value with trailing spaces stripped — a value that overflows only by trailing
    // blanks is accepted (e.g. `'abcde '::char(5)`). VARCHAR(n) counts every character.
    let blank_padded = matches!(
        data_type,
        sql::DataType::Char(_) | sql::DataType::Character(_)
    );
    let predicate_sql = if blank_padded {
        format!("length(rtrim(\"{col}\", ' ')) <= {limit}")
    } else {
        format!("length(\"{col}\") <= {limit}")
    };
    let expr = super::parse_expression(&predicate_sql)?;
    Ok(Some(ast::TableConstraint::Check {
        // A reserved synthetic name so introspection can hide this type-bound check (it is still
        // enforced); the column name keeps it unique within the table.
        name: Some(format!("{}{name}", crate::SYNTHETIC_TYPE_CHECK_PREFIX)),
        predicate_sql,
        expr,
    }))
}

/// Desugar a narrow integer type (`SMALLINT`/`INT`/`TINYINT`/`MEDIUMINT` and spelling variants) into
/// a synthetic range `CHECK ("col" BETWEEN lo AND hi)` so a value outside the declared width is
/// rejected at write time rather than silently stored. Every integer is stored as a 64-bit
/// [`ColumnType::Int`]; the declared width's bounds are enforced here by reusing the existing CHECK
/// machinery — exactly like the `VARCHAR(n)` length limit. `BIGINT`/`INT8` (the full `i64`) and any
/// non-integer type need no check. NULL passes (CHECK is not FALSE), so the bound applies only to
/// present values.
fn int_range_check(
    name: &str,
    data_type: &sql::DataType,
) -> Result<Option<ast::TableConstraint>, Error> {
    use sql::DataType as D;
    // MEDIUMINT is a 24-bit integer type: [-2^23, 2^23 - 1].
    const MEDIUMINT_MIN: i64 = -(1 << 23);
    const MEDIUMINT_MAX: i64 = (1 << 23) - 1;
    let (lo, hi): (i64, i64) = match data_type {
        D::TinyInt(_) => (i64::from(i8::MIN), i64::from(i8::MAX)),
        D::SmallInt(_) | D::Int2(_) => (i64::from(i16::MIN), i64::from(i16::MAX)),
        D::MediumInt(_) => (MEDIUMINT_MIN, MEDIUMINT_MAX),
        D::Int(_) | D::Int4(_) | D::Integer(_) => (i64::from(i32::MIN), i64::from(i32::MAX)),
        // BIGINT/INT8 span the full storage width, and non-integer types are out of scope.
        _ => return Ok(None),
    };
    let predicate_sql = format!("\"{}\" BETWEEN {lo} AND {hi}", name.replace('"', "\"\""));
    let expr = super::parse_expression(&predicate_sql)?;
    Ok(Some(ast::TableConstraint::Check {
        // A reserved synthetic name so introspection can hide this type-bound check (it is still
        // enforced); the column name keeps it unique within the table.
        name: Some(format!("{}{name}", crate::SYNTHETIC_TYPE_CHECK_PREFIX)),
        predicate_sql,
        expr,
    }))
}

/// Desugar an array column whose declared element is narrower than the element an array keeps
/// (`SMALLINT[]` and `INTEGER[]` keep 64-bit integers, `NUMERIC(p, s)[]` an unconstrained `NUMERIC`)
/// into a synthetic `CHECK (nusadb_array_fits("col", 'type'))`. A write brings each element to the
/// declared type first (rounding a `NUMERIC` to its scale) and refuses one out of its range with
/// `22003`; the check names the declared type for it and guards every row.
pub(super) fn array_element_check(
    name: &str,
    data_type: &sql::DataType,
) -> Result<Option<ast::TableConstraint>, Error> {
    let Some(declared) = narrowed_array_element(data_type)? else {
        return Ok(None);
    };
    let predicate_sql = format!(
        "nusadb_array_fits(\"{}\", '{declared}')",
        name.replace('"', "\"\"")
    );
    let expr = super::parse_expression(&predicate_sql)?;
    Ok(Some(ast::TableConstraint::Check {
        // A reserved synthetic name so introspection can hide this type-bound check (it is still
        // enforced); the column name keeps it unique within the table.
        name: Some(format!("{}{name}", crate::SYNTHETIC_TYPE_CHECK_PREFIX)),
        predicate_sql,
        expr,
    }))
}

/// The fractional-second digits a `TIMESTAMP(p)`, `TIMESTAMPTZ(p)`, `TIME(p)` or `TIMETZ(p)` keeps,
/// when fewer than the six a value holds: `Some(p)` for `p` below six, `None` for any other type or
/// precision. A precision above six keeps six digits, as no precision does.
pub(super) fn temporal_precision(data_type: &sql::DataType) -> Option<u8> {
    use sql::DataType as D;
    let precision = match data_type {
        D::Timestamp(Some(p), _) | D::Time(Some(p), _) | D::Datetime(Some(p)) => *p,
        _ => return None,
    };
    u8::try_from(precision).ok().filter(|p| *p < 6)
}

/// Desugar a temporal column declared with fewer than six fractional digits (`TIMESTAMP(0)`,
/// `TIME(3)`) into a synthetic `CHECK (nusadb_time_fits("col", p))`. A write rounds the value to
/// the declared digits first; the check names the precision for it and guards every row.
pub(super) fn time_precision_check(
    name: &str,
    data_type: &sql::DataType,
) -> Result<Option<ast::TableConstraint>, Error> {
    let Some(precision) = temporal_precision(data_type) else {
        return Ok(None);
    };
    let predicate_sql = format!(
        "nusadb_time_fits(\"{}\", {precision})",
        name.replace('"', "\"\"")
    );
    let expr = super::parse_expression(&predicate_sql)?;
    Ok(Some(ast::TableConstraint::Check {
        name: Some(format!("{}{name}", crate::SYNTHETIC_TYPE_CHECK_PREFIX)),
        predicate_sql,
        expr,
    }))
}

/// The element type, as the text `nusadb_array_fits` takes, of an array type whose declared
/// element is narrower than the element an array keeps (`smallint`, `integer`,
/// `numeric(p, s)`), or `None` for any other type.
pub(super) fn narrowed_array_element(data_type: &sql::DataType) -> Result<Option<String>, Error> {
    use sql::DataType as D;
    let D::Array(elem) = data_type else {
        return Ok(None);
    };
    let mut elem = elem;
    // `INT[][]` declares the same element as `INT[]`.
    let leaf = loop {
        let ty = match elem {
            sql::ArrayElemTypeDef::AngleBracket(ty)
            | sql::ArrayElemTypeDef::SquareBracket(ty, _)
            | sql::ArrayElemTypeDef::Parenthesis(ty) => ty,
            sql::ArrayElemTypeDef::None => return Ok(None),
        };
        match ty.as_ref() {
            D::Array(inner) => elem = inner,
            other => break other,
        }
    };
    let declared = match leaf {
        D::SmallInt(_) | D::Int2(_) => "smallint".to_owned(),
        D::Int(_) | D::Int4(_) | D::Integer(_) => "integer".to_owned(),
        D::Numeric(_) | D::Decimal(_) | D::Dec(_) => match convert_data_type(leaf)? {
            ColumnType::Numeric { precision, scale } if precision > 0 => {
                format!("numeric({precision}, {scale})")
            },
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    Ok(Some(declared))
}

/// Whether a column's declared type is `SERIAL`/`BIGSERIAL`/`SMALLSERIAL` (and the `serialN` spelling
/// variants). sqlparser has no keyword for these, so they parse as a single-word custom type name.
fn serial_kind(ty: &sql::DataType) -> bool {
    let sql::DataType::Custom(name, modifiers) = ty else {
        return false;
    };
    let [part] = name.0.as_slice() else {
        return false;
    };
    let Some(ident) = part.as_ident() else {
        return false;
    };
    modifiers.is_empty()
        && matches!(
            ident.value.to_ascii_lowercase().as_str(),
            "serial" | "serial2" | "serial4" | "serial8" | "smallserial" | "bigserial"
        )
}

/// The declared maximum character length of a `CHAR(n)` / `VARCHAR(n)` (and spelling variants), or
/// `None` for an unbounded character type (`TEXT`, `VARCHAR` without a length, or `VARCHAR(MAX)`).
/// Used to desugar the length modifier into a `CHECK` constraint.
fn char_length_limit(ty: &sql::DataType) -> Option<u64> {
    use sql::DataType as D;
    let length = match ty {
        D::Char(len)
        | D::Character(len)
        | D::Varchar(len)
        | D::CharVarying(len)
        | D::CharacterVarying(len)
        | D::Nvarchar(len) => len.as_ref()?,
        _ => return None,
    };
    match length {
        sql::CharacterLength::IntegerLength { length, .. } => Some(*length),
        sql::CharacterLength::Max => None,
    }
}

/// Narrow a declared character length to the `u32` the [`ColumnType::VarChar`]/[`ColumnType::Char`]
/// variants carry. Lengths beyond `u32::MAX` are absurd for a single column, so we saturate (the
/// authoritative enforcement is the desugared `CHECK`, which keeps the full `u64`).
const fn clamp_len(n: u64) -> u32 {
    if n > u32::MAX as u64 {
        u32::MAX
    } else {
        n as u32
    }
}

/// `bpchar` (the blank-padded character type's own name), with or without a length, as the
/// `CHARACTER` type it names; `None` for any other type.
pub(super) fn bpchar_as_character(ty: &sql::DataType) -> Option<sql::DataType> {
    let sql::DataType::Custom(name, modifiers) = ty else {
        return None;
    };
    let [part] = name.0.as_slice() else {
        return None;
    };
    if fold_ident(part.as_ident()?) != "bpchar" {
        return None;
    }
    let length = match modifiers.as_slice() {
        [] => None,
        [length] => Some(sql::CharacterLength::IntegerLength {
            length: length.parse().ok()?,
            unit: None,
        }),
        _ => return None,
    };
    Some(sql::DataType::Character(length))
}

/// A type as a routine's argument list names it: [`convert_data_type`]'s type, except that a
/// character type written without a length (`VARCHAR`, `CHARACTER VARYING`, `CHAR`, `bpchar`) is
/// `VARCHAR(0)` / `CHAR(0)`, so that the list tells it from `TEXT`, and a `vector` without its
/// dimension is `VECTOR(0)`. A signature compares types without their lengths, precisions, scales
/// and dimensions.
///
/// # Errors
/// As [`convert_data_type`].
pub(super) fn signature_type(ty: &sql::DataType) -> Result<ColumnType, Error> {
    use sql::DataType as D;
    // `vector` names a vector parameter of any dimension.
    if is_bare_vector(ty) {
        return Ok(ColumnType::Vector(0));
    }
    let bpchar = bpchar_as_character(ty);
    let ty = bpchar.as_ref().unwrap_or(ty);
    Ok(match (convert_data_type(ty)?, ty) {
        (
            ColumnType::Text,
            D::Varchar(_) | D::CharVarying(_) | D::CharacterVarying(_) | D::Nvarchar(_),
        ) => ColumnType::VarChar(0),
        (ColumnType::Text, D::Char(_) | D::Character(_)) => ColumnType::Char(0),
        (other, _) => other,
    })
}

pub(super) fn convert_data_type(ty: &sql::DataType) -> Result<ColumnType, Error> {
    use sql::DataType as D;
    let bpchar = bpchar_as_character(ty);
    let ty = bpchar.as_ref().unwrap_or(ty);
    let mapped = match ty {
        D::Bool | D::Boolean => ColumnType::Bool,
        // SMALLINT/BIGINT keep their declared type so it round-trips in DDL / information_schema;
        // the value range is still enforced by the synthetic CHECK from
        // `int_range_check`. TINYINT/MEDIUMINT have no standard catalog name, so they stay `Int`.
        D::SmallInt(_) | D::Int2(_) => ColumnType::SmallInt,
        D::BigInt(_) | D::Int8(_) => ColumnType::BigInt,
        D::TinyInt(_) | D::MediumInt(_) | D::Int(_) | D::Int4(_) | D::Integer(_) => ColumnType::Int,
        // REAL / FLOAT4 keep their declared type so it round-trips in DDL / information_schema,
        // stored identically to the 64-bit FLOAT; FLOAT8 / DOUBLE PRECISION and a bare FLOAT(p) are the
        // double type.
        D::Real | D::Float4 => ColumnType::Real,
        // `DOUBLE(p[, s])` (a non-standard precision form sqlparser 0.62 newly models) is out of surface — only the
        // bare form maps; a precision'd DOUBLE falls through to the loud reject below.
        D::Float(_) | D::Float8 | D::Double(sql::ExactNumberInfo::None) | D::DoublePrecision => {
            ColumnType::Float
        },
        // `TEXT`/`STRING` are unbounded; `VARCHAR(n)`/`CHAR(n)` keep their declared length so the
        // type round-trips in DDL (`SHOW COLUMNS`). A bare `VARCHAR`/`CHAR` (no length) and
        // `VARCHAR(MAX)` are unbounded, so they map to plain `TEXT`. The length is *enforced*
        // separately via the desugared `CHECK` constraint (see `char_length_limit`); these variants
        // are stored identically to `TEXT` (see `ColumnType::physical`).
        // The remaining geometric types are stored as their canonical text form (no native operators
        // yet); sqlparser 0.62 models them as first-class data types.
        D::Text | D::String(_) | D::GeometricType(_) => ColumnType::Text,
        // Full-text types — native (`sqlparser` models them as first-class data types).
        D::TsVector => ColumnType::Tsvector,
        D::TsQuery => ColumnType::Tsquery,
        // `BIT(n)` — a fixed-length bit string; a bare `BIT` is `BIT(1)` (the reference-engine default).
        D::Bit(n) => ColumnType::Bit(n.map_or(1, clamp_len)),
        // `BIT VARYING(n)` / `VARBIT(n)` — a variable-length bit string, unbounded when `n` is omitted.
        D::BitVarying(n) | D::VarBit(n) => ColumnType::VarBit(n.map(clamp_len)),
        D::Varchar(_) | D::CharVarying(_) | D::CharacterVarying(_) | D::Nvarchar(_) => {
            char_length_limit(ty).map_or(ColumnType::Text, |n| ColumnType::VarChar(clamp_len(n)))
        },
        D::Char(_) | D::Character(_) => {
            char_length_limit(ty).map_or(ColumnType::Text, |n| ColumnType::Char(clamp_len(n)))
        },
        D::Bytea | D::Blob(_) | D::Binary(_) | D::Varbinary(_) | D::Bytes(_) => ColumnType::Bytes,
        // Temporal + UUID. `TIMESTAMP WITH TIME ZONE` (and the `Tz` alias) is distinct from a
        // bare `TIMESTAMP`/`DATETIME`.
        D::Timestamp(_, tz) => match tz {
            sql::TimezoneInfo::Tz | sql::TimezoneInfo::WithTimeZone => ColumnType::TimestampTz,
            sql::TimezoneInfo::None | sql::TimezoneInfo::WithoutTimeZone => ColumnType::Timestamp,
        },
        D::Datetime(_) => ColumnType::Timestamp,
        D::Date => ColumnType::Date,
        D::Time(_, tz) => match tz {
            sql::TimezoneInfo::Tz | sql::TimezoneInfo::WithTimeZone => ColumnType::TimeTz,
            sql::TimezoneInfo::None | sql::TimezoneInfo::WithoutTimeZone => ColumnType::Time,
        },
        D::Uuid => ColumnType::Uuid,
        // Exact decimal: `NUMERIC`/`DECIMAL`/`DEC` with optional `(p[, s])`.
        D::Numeric(info) | D::Decimal(info) | D::Dec(info) => exact_numeric_type(info)?,
        // JSON and JSONB are both stored as canonical text, but keep their declared type so it
        // round-trips in DDL / information_schema.
        D::JSON => ColumnType::Json,
        D::JSONB => ColumnType::Jsonb,
        // Calendar duration. A field-qualified `INTERVAL YEAR TO MONTH` or a precision'd
        // `INTERVAL(6)` (newly parsed by sqlparser 0.62) is out of surface and falls through to
        // the loud reject below.
        D::Interval {
            fields: None,
            precision: None,
        } => ColumnType::Interval,
        // One-dimensional array of a scalar, e.g. `INT[]` / `TEXT[]`.
        D::Array(elem) => return array_type(elem),
        // `VECTOR(n)` parses as an unknown custom type with one numeric modifier.
        D::Custom(name, modifiers) if is_vector_name(name) => return vector_type(modifiers),
        // `MACADDR8` — a native 8-byte MAC / EUI-64 (checked before `MACADDR` so the longer name
        // wins; not the text-backed alias below).
        D::Custom(name, _) if is_named(name, "macaddr8") => ColumnType::Macaddr8,
        // `MACADDR` — a native 6-byte MAC address (not the text-backed alias below).
        D::Custom(name, _) if is_macaddr_name(name) => ColumnType::Macaddr,
        // `INET` / `CIDR` — native IPv4/IPv6 address types (not the text-backed alias below).
        D::Custom(name, _) if is_named(name, "inet") => ColumnType::Inet,
        D::Custom(name, _) if is_named(name, "cidr") => ColumnType::Cidr,
        // Range types (`int4range`/`numrange`/`daterange`/`tsrange`/`tstzrange`) → native ranges.
        D::Custom(name, _) if let Some(kind) = range_kind_of_name(name) => ColumnType::Range(kind),
        // Geometric types (`point`/`box`/`circle`/`lseg`/`line`/`path`/`polygon`) → native geometry
        // (not the text-backed alias below).
        D::Custom(name, _) if is_named(name, "point") => {
            ColumnType::Geometry(nusadb_core::engine::GeomKind::Point)
        },
        D::Custom(name, _) if is_named(name, "box") => {
            ColumnType::Geometry(nusadb_core::engine::GeomKind::Box)
        },
        D::Custom(name, _) if is_named(name, "circle") => {
            ColumnType::Geometry(nusadb_core::engine::GeomKind::Circle)
        },
        D::Custom(name, _) if is_named(name, "lseg") => {
            ColumnType::Geometry(nusadb_core::engine::GeomKind::Lseg)
        },
        D::Custom(name, _) if is_named(name, "line") => {
            ColumnType::Geometry(nusadb_core::engine::GeomKind::Line)
        },
        D::Custom(name, _) if is_named(name, "path") => {
            ColumnType::Geometry(nusadb_core::engine::GeomKind::Path)
        },
        D::Custom(name, _) if is_named(name, "polygon") => {
            ColumnType::Geometry(nusadb_core::engine::GeomKind::Polygon)
        },
        // A custom (named) type: a standard SQL type NusaDB does not model natively (currency,
        // object-id, network, bit-string, geometric, range, full-text, XML) maps onto a base storage
        // type so schemas using it still load; a genuinely unknown name is still rejected.
        D::Custom(name, _) => {
            return aliased_type(name)
                .ok_or_else(|| Error::ObjectNotFound(format!("type `{name}` does not exist")));
        },
        other => return unsupported(&format!("column type `{other}`")),
    };
    Ok(mapped)
}

/// Map a standard SQL type NusaDB does not model natively onto the closest base storage type, so a
/// schema using it still loads (migration / compatibility). The value is stored in its base
/// form — native semantics (geometric / range / network / full-text operators, currency formatting)
/// are a follow-up. `None` for an unrecognized name (a genuine unknown type stays an error rather
/// than silently becoming text).
fn aliased_type(name: &sql::ObjectName) -> Option<ColumnType> {
    let [part] = name.0.as_slice() else {
        return None;
    };
    let ident = part.as_ident()?;
    Some(match ident.value.to_ascii_lowercase().as_str() {
        // Currency: an exact fixed-point decimal (the value, not the locale formatting).
        "money" => ColumnType::Numeric {
            precision: 19,
            scale: 2,
        },
        // Object identifier — an unsigned 32-bit integer.
        "oid" | "regclass" | "regtype" | "xid" | "cid" | "tid" => ColumnType::Int,
        // XML — stored as its original text (validated well-formed on input).
        "xml" => ColumnType::Xml,
        _ => return None,
    })
}

/// Map a sqlparser array type (`INT[]`, `TEXT[]`, `INT[][]`, …) to [`ColumnType::Array`]. The
/// leaf element must be a supported scalar (no NUMERIC / JSON elements yet); extra `[]`
/// dimensions name the same array type.
pub(super) fn array_type(elem: &sql::ArrayElemTypeDef) -> Result<ColumnType, Error> {
    use sql::ArrayElemTypeDef as A;
    let inner = match elem {
        A::AngleBracket(ty) | A::SquareBracket(ty, _) | A::Parenthesis(ty) => {
            convert_data_type(ty)?
        },
        A::None => return unsupported("array without an element type"),
    };
    // Extra `[]` dimensions collapse (`INT[][]` is the same type as `INT[]`): declared
    // dimensionality is documentation, and any array column stores arrays of any depth.
    if let ColumnType::Array(e) = inner {
        return Ok(ColumnType::Array(e));
    }
    nusadb_core::engine::ArrayElem::from_column_type(inner).map_or_else(
        || unsupported(&format!("array of `{inner:?}` (only scalar element types)")),
        |e| Ok(ColumnType::Array(e)),
    )
}

/// Whether a cast target is the bare `VECTOR` type with no dimension (`x::vector`) — a dimensionless
/// vector whose dimension is inferred from the value at cast time. A `VECTOR(n)` (with a modifier)
/// or any non-vector type is not a match.
pub(super) fn is_bare_vector(ty: &sql::DataType) -> bool {
    matches!(ty, sql::DataType::Custom(name, modifiers) if is_vector_name(name) && modifiers.is_empty())
}

/// Whether a custom-type name is `VECTOR` (case-insensitive, unqualified).
fn is_vector_name(name: &sql::ObjectName) -> bool {
    matches!(
        name.0.as_slice(),
        [part] if part.as_ident().is_some_and(|i| i.value.eq_ignore_ascii_case("vector"))
    )
}

fn is_macaddr_name(name: &sql::ObjectName) -> bool {
    is_named(name, "macaddr")
}

/// Resolve a range type name (`int4range`/`int8range`/`numrange`/`daterange`/`tsrange`/`tstzrange`)
/// to its element kind, or `None` for a non-range name. `int4range`/`int8range` share the `Int` kind.
fn range_kind_of_name(name: &sql::ObjectName) -> Option<nusadb_core::engine::RangeKind> {
    use nusadb_core::engine::RangeKind;
    let [part] = name.0.as_slice() else {
        return None;
    };
    Some(match part.as_ident()?.value.to_ascii_lowercase().as_str() {
        "int4range" | "int8range" => RangeKind::Int,
        "numrange" => RangeKind::Num,
        "daterange" => RangeKind::Date,
        "tsrange" => RangeKind::Ts,
        "tstzrange" => RangeKind::TsTz,
        _ => return None,
    })
}

/// Whether `name` is the single unqualified identifier `ident` (case-insensitive) — used to route a
/// custom type name that `sqlparser` does not model to a native `ColumnType`.
fn is_named(name: &sql::ObjectName, ident: &str) -> bool {
    matches!(
        name.0.as_slice(),
        [part] if part.as_ident().is_some_and(|i| i.value.eq_ignore_ascii_case(ident))
    )
}

/// Map `VECTOR(n)` to [`ColumnType::Vector`]. Exactly one positive integer modifier — the
/// dimension — is required; `VECTOR` with no/zero/multiple modifiers is rejected.
fn vector_type(modifiers: &[String]) -> Result<ColumnType, Error> {
    let [dim] = modifiers else {
        return unsupported("VECTOR requires exactly one dimension, e.g. VECTOR(3)");
    };
    match dim.trim().parse::<u32>() {
        Ok(n) if n > 0 => Ok(ColumnType::Vector(n)),
        _ => unsupported(&format!(
            "VECTOR dimension must be a positive integer, got `{dim}`"
        )),
    }
}

/// Map sqlparser's `ExactNumberInfo` to a `ColumnType::Numeric`. No arguments => unconstrained
/// (`precision = 0`); a precision with no scale => scale 0. A precision/scale beyond the `u8` the
/// catalog stores is rejected with `Error::Unsupported` rather than clamped.
pub(super) fn exact_numeric_type(info: &sql::ExactNumberInfo) -> Result<ColumnType, Error> {
    // Reject a precision/scale beyond what the catalog stores (a `u8`) rather than silently clamping
    // it to 255 — a clamped declaration would round values to the wrong scale.
    let checked = |v: u64, what: &str| -> Result<u8, Error> {
        u8::try_from(v).map_err(|_| {
            Error::InvalidParameterValue(format!(
                "NUMERIC {what} {v} exceeds the maximum supported ({})",
                u8::MAX
            ))
        })
    };
    let (precision, scale) = match info {
        sql::ExactNumberInfo::None => (0, 0),
        sql::ExactNumberInfo::Precision(p) => (checked(*p, "precision")?, 0),
        sql::ExactNumberInfo::PrecisionAndScale(p, s) => {
            // sqlparser 0.62 models the scale as signed (a negative scale is a newer-standard extension);
            // the catalog stores an unsigned scale, so anything outside 0..=255 is rejected.
            let scale = u64::try_from(*s).map_err(|_| {
                Error::InvalidParameterValue(format!(
                    "NUMERIC scale {s} out of the supported range (0..=255)"
                ))
            })?;
            (checked(*p, "precision")?, checked(scale, "scale")?)
        },
    };
    // A NUMERIC value is stored as an `i128` mantissa, which holds at most 38 significant decimal
    // digits, so a larger declared precision could not be represented without overflow. Reject it
    // loudly here rather than accept a declaration whose wider values would fail (or corrupt) on
    // write. Precision `0` means "unconstrained" and is unaffected.
    if precision > NUMERIC_MAX_PRECISION {
        return Err(Error::InvalidParameterValue(format!(
            "NUMERIC precision {precision} exceeds the maximum supported ({NUMERIC_MAX_PRECISION})"
        )));
    }
    Ok(ColumnType::Numeric { precision, scale })
}

/// The largest `NUMERIC` precision the engine can represent: an `i128` mantissa holds up to 38
/// significant decimal digits (`i128::MAX` has 39 digits, but not every 39-digit value fits).
const NUMERIC_MAX_PRECISION: u8 = 38;

// === CREATE INDEX =========================================================

pub(super) fn convert_create_index(ci: sql::CreateIndex) -> Result<ast::CreateIndex, Error> {
    if ci.concurrently {
        return unsupported("CREATE INDEX CONCURRENTLY");
    }
    // `USING <method>` names the access method. The scalar index structure is always the engine's
    // B-tree: `USING btree` names it explicitly; `hash` and `brin` are carried as the index's
    // declared kind (metadata — the backing tree answers at least what those methods promise);
    // `gin`, `gist`, and `spgist` have no distinct structure here and back onto the same tree
    // (declared kind B-tree). `hnsw` selects the vector index. Anything else is refused loudly.
    let using = match &ci.using {
        None | Some(sql::IndexType::BTree) => None,
        Some(sql::IndexType::Hash) => Some("hash".to_owned()),
        Some(sql::IndexType::GIN) => Some("gin".to_owned()),
        Some(sql::IndexType::GiST) => Some("gist".to_owned()),
        Some(sql::IndexType::SPGiST) => Some("spgist".to_owned()),
        Some(sql::IndexType::BRIN) => Some("brin".to_owned()),
        Some(sql::IndexType::Custom(method)) => {
            let m = method.value.to_ascii_lowercase();
            match m.as_str() {
                "hnsw" | "brin" | "hash" | "gin" | "gist" | "spgist" => Some(m),
                _ => {
                    // The reference engine's error class for an unknown access method.
                    return Err(Error::Coded {
                        message: format!("access method \"{m}\" does not exist"),
                        sqlstate: "42704", // undefined_object
                    });
                },
            }
        },
        Some(other) => {
            return Err(Error::Coded {
                message: format!("access method \"{other}\" does not exist"),
                sqlstate: "42704", // undefined_object
            });
        },
    };
    // `NULLS [NOT] DISTINCT` decides whether NULL keys conflict, which only means something for a
    // unique index.
    let nulls_not_distinct = match ci.nulls_distinct {
        None => false,
        Some(_) if !ci.unique => {
            return Err(Error::InvalidStatement(
                "NULLS [NOT] DISTINCT is only allowed on a UNIQUE index".to_owned(),
            ));
        },
        // sqlparser records `NULLS DISTINCT` as `true` and `NULLS NOT DISTINCT` as `false`.
        Some(distinct) => !distinct,
    };
    if !ci.with.is_empty() {
        return unsupported("CREATE INDEX ... WITH (...)");
    }
    if ci.columns.is_empty() {
        return unsupported("CREATE INDEX with no key columns");
    }
    // A vector index takes its distance metric from the key's operator class, so capture it here and
    // let the key converters accept it. Every other access method still rejects one.
    let is_vector = using.as_deref() == Some("hnsw");
    let operator_class = if is_vector {
        match ci.columns.as_slice() {
            [key] => key.operator_class.as_ref().map(ToString::to_string),
            // More than one key is rejected later, with a message about the key count rather than
            // about an operator class it never got to look at.
            _ => None,
        }
    } else {
        None
    };
    let key_orders = key_orders(&ci);
    // Without a name the index is named after its table and key when it is created (see
    // `parser::index_name`).
    let (name, name_parts) = match ci.name {
        Some(n) => (object_name(&n)?, None),
        None => (String::new(), Some(generated_name_parts(&ci))),
    };
    let (table_schema, table) = table_ref_name(&ci.table_name)?;
    // Each key is either a plain column or an expression (functional index). If EVERY key is a
    // plain column, this stays a plain-column index (`columns`); if any key is an expression, the
    // whole key list is carried as expression SQL (`key_exprs`) — a plain column in that list
    // becomes its own identifier expression — so mixed `(a, lower(b))` indexes are modelled too.
    let mut columns = Vec::with_capacity(ci.columns.len());
    let mut any_expr = false;
    for key in &ci.columns {
        match convert_index_key(key, is_vector) {
            Ok(col) => columns.push(col),
            Err(Error::Unsupported(_)) if is_expression_key(key) => {
                any_expr = true;
                break;
            },
            Err(e) => return Err(e),
        }
    }
    let (columns, key_exprs) = if any_expr {
        let mut exprs = Vec::with_capacity(ci.columns.len());
        for key in &ci.columns {
            exprs.push(convert_index_key_expr(key)?);
        }
        (Vec::new(), exprs)
    } else {
        (columns, Vec::new())
    };
    // Partial-index predicate: stored as SQL text, re-parsed + evaluated per row on the write path
    // (the same round-trip a CHECK constraint uses).
    let predicate = ci.predicate.as_ref().map(ToString::to_string);
    let include = ci.include.iter().map(fold_ident).collect();
    Ok(ast::CreateIndex {
        name,
        name_parts,
        key_orders,
        table_schema,
        table,
        columns,
        key_exprs,
        predicate,
        include,
        using,
        operator_class,
        unique: ci.unique,
        nulls_not_distinct,
        if_not_exists: ci.if_not_exists,
    })
}

/// Each key's declared order, as an index definition writes it (see `parser::key_order`).
fn key_orders(ci: &sql::CreateIndex) -> Vec<String> {
    ci.columns
        .iter()
        .map(|key| {
            super::key_order(
                key.column.options.asc.map(|asc| !asc),
                key.column.options.nulls_first,
            )
        })
        .collect()
}

/// The parts of the name an index the statement names none for is given: one per key and
/// `INCLUDE` column (see `parser::index_name`).
fn generated_name_parts(ci: &sql::CreateIndex) -> Vec<String> {
    let keys = ci.columns.iter().map(|key| match &key.column.expr {
        sql::Expr::Identifier(ident) => fold_ident(ident),
        expr => super::index_name::expression_part(expr).unwrap_or_else(|| "expr".to_owned()),
    });
    super::index_name::distinct_parts(keys.chain(ci.include.iter().map(fold_ident)))
}

/// Whether an index-key entry is a (non-column) expression — a functional/expression index key,
/// as opposed to a plain (possibly `ASC`/`DESC`-annotated) column identifier.
const fn is_expression_key(key: &sql::IndexColumn) -> bool {
    !matches!(
        key.column.expr,
        sql::Expr::Identifier(_) | sql::Expr::CompoundIdentifier(_)
    )
}

/// Render an index-key entry as expression SQL for a functional/expression index (`key_exprs`). A
/// plain column identifier renders as itself, so a mixed `(a, lower(b))` key list is uniform. An
/// operator class, `WITH FILL`, or a per-column `ASC`/`DESC`/`NULLS` annotation is rejected —
/// see [`reject_index_key_modifiers`].
fn convert_index_key_expr(key: &sql::IndexColumn) -> Result<String, Error> {
    reject_index_key_modifiers(key, false)?;
    Ok(key.column.expr.to_string())
}

/// Reject index-key modifiers the engine cannot honor: an operator class and `WITH FILL`. Per-column
/// `ASC`/`DESC` and `NULLS FIRST`/`NULLS LAST` are *accepted* (see below). Direction matters only for
/// an *ordered* index scan, which the engine now does — the planner walks a matching ascending index
/// backward to satisfy a descending `ORDER BY` (see `try_ordered_index_scan`). So a `DESC` key builds
/// the same ascending B-tree, and a descending-ordered query over it is still accelerated by the
/// backward scan; the results are identical either way. `NULLS DISTINCT` is handled by the caller.
fn reject_index_key_modifiers(
    key: &sql::IndexColumn,
    allow_operator_class: bool,
) -> Result<(), Error> {
    // An operator class is meaningless for a B-tree here — the engine has one comparison order per
    // type — but for a vector index it is how the distance metric is chosen, so that caller allows it
    // and reads it separately.
    if key.operator_class.is_some() && !allow_operator_class {
        return unsupported("CREATE INDEX with an operator class on a key column");
    }
    // `ASC`/`DESC` and `NULLS FIRST`/`NULLS LAST` are accepted and carry no effect on results: the
    // B-tree is always built ascending, and the planner serves a descending `ORDER BY` by scanning it
    // backward. The per-key null placement is likewise ignored, and safely so — the only path that
    // uses an index to satisfy an `ORDER BY` (`try_ordered_index_scan`) fires solely over `NOT NULL`
    // columns, where no NULL exists for a placement to reorder; a nullable ordering column always
    // falls back to an explicit sort, which honours the query's own `NULLS FIRST/LAST` regardless of
    // how the index was declared.
    if key.column.with_fill.is_some() {
        return unsupported("CREATE INDEX with WITH FILL on a key column");
    }
    Ok(())
}

/// Extract a plain column name from an index-key entry. Per-column `ASC`/`DESC`/`NULLS` are accepted
/// but carry no effect; an operator class / `WITH FILL` is rejected by [`reject_index_key_modifiers`].
pub(super) fn convert_index_key(
    key: &sql::IndexColumn,
    allow_operator_class: bool,
) -> Result<String, Error> {
    reject_index_key_modifiers(key, allow_operator_class)?;
    match &key.column.expr {
        sql::Expr::Identifier(ident) => Ok(fold_ident(ident)),
        sql::Expr::CompoundIdentifier(_) => {
            unsupported("CREATE INDEX with a qualified column reference")
        },
        _ => unsupported("CREATE INDEX with an expression key (functional index)"),
    }
}

// === CREATE SEQUENCE ======================================================

/// Lower `CREATE SEQUENCE [IF NOT EXISTS] name [options...]`, keeping the
/// recognised options in declaration order. `TEMPORARY`, `AS <type>`, and
/// `OWNED BY` are rejected.
pub(super) fn convert_create_sequence(
    temporary: bool,
    if_not_exists: bool,
    name: &sql::ObjectName,
    data_type: Option<&sql::DataType>,
    options: Vec<sql::SequenceOptions>,
    owned_by: Option<&sql::ObjectName>,
) -> Result<ast::CreateSequence, Error> {
    if temporary {
        return unsupported("CREATE TEMPORARY SEQUENCE");
    }
    if data_type.is_some() {
        return unsupported("CREATE SEQUENCE ... AS <type>");
    }
    if owned_by.is_some() {
        return unsupported("CREATE SEQUENCE ... OWNED BY");
    }
    let mut converted = Vec::with_capacity(options.len());
    for opt in options {
        converted.push(convert_sequence_option(opt)?);
    }
    let (schema, name) = table_ref_name(name)?;
    Ok(ast::CreateSequence {
        schema,
        name,
        if_not_exists,
        options: converted,
    })
}

/// Convert a single sequence option. The trailing `BY`/`WITH` keyword flags
/// sqlparser records are cosmetic and dropped.
pub(super) fn convert_sequence_option(
    opt: sql::SequenceOptions,
) -> Result<ast::SequenceOption, Error> {
    use sql::SequenceOptions as O;
    Ok(match opt {
        O::IncrementBy(expr, _by) => ast::SequenceOption::Increment(convert_expr(expr)?),
        O::MinValue(value) => ast::SequenceOption::MinValue(value.map(convert_expr).transpose()?),
        O::MaxValue(value) => ast::SequenceOption::MaxValue(value.map(convert_expr).transpose()?),
        O::StartWith(expr, _with) => ast::SequenceOption::Start(convert_expr(expr)?),
        O::Cache(expr) => ast::SequenceOption::Cache(convert_expr(expr)?),
        // sqlparser 0.51 records the CYCLE flag inverted — its bool is `true`
        // for `NO CYCLE` and `false` for `CYCLE`. Negate it so our AST's
        // `Cycle(true)` faithfully means the cycling form.
        O::Cycle(no_cycle) => ast::SequenceOption::Cycle(!no_cycle),
    })
}

// === TRUNCATE =============================================================

/// Lower `TRUNCATE [TABLE] [ONLY] name [RESTART IDENTITY | CONTINUE IDENTITY] [CASCADE |
/// RESTRICT]`. Only a single-table, non-partitioned form is modelled.
pub(super) fn convert_truncate(
    table_names: &[sql::TruncateTableTarget],
    has_partitions: bool,
    identity: Option<&sql::TruncateIdentityOption>,
    cascade: Option<&sql::CascadeOption>,
) -> Result<ast::TruncateTable, Error> {
    if has_partitions {
        return unsupported("TRUNCATE TABLE with PARTITION");
    }
    // RESTRICT is the default semantic (refuse when FK-referenced — enforced at execution);
    // CASCADE also empties every table that references this one, discovered and applied at
    // execution time (the FK-closure walk needs the live constraint catalog).
    let cascade = cascade == Some(&sql::CascadeOption::Cascade);
    let restart_identity = identity == Some(&sql::TruncateIdentityOption::Restart);
    match table_names {
        [one] => {
            // `TRUNCATE schema.t` resolves like any other table reference.
            let (schema, name) = table_ref_name(&one.name)?;
            Ok(ast::TruncateTable {
                schema,
                name,
                only: one.only,
                restart_identity,
                cascade,
            })
        },
        _ => unsupported("TRUNCATE of multiple tables in one statement"),
    }
}

// === CREATE SCHEMA ========================================================

/// Lower `CREATE SCHEMA [IF NOT EXISTS] name`. Only the plain named form is
/// modelled; the `AUTHORIZATION <role>` variants are rejected.
pub(super) fn convert_create_schema(
    schema_name: sql::SchemaName,
    if_not_exists: bool,
) -> Result<ast::CreateSchema, Error> {
    let name = match schema_name {
        // Refused on its own terms rather than through the shared qualifier check, which reports
        // every multi-part name as something the engine does not resolve *yet*. Here there is
        // nothing to wait for: a schema is the outermost namespace, so nothing can qualify it.
        sql::SchemaName::Simple(name) if name.0.len() > 1 => {
            return unsupported(
                "a qualified schema name (a schema is not created inside another schema)",
            );
        },
        sql::SchemaName::Simple(name) => object_name(&name)?,
        sql::SchemaName::UnnamedAuthorization(_) | sql::SchemaName::NamedAuthorization(..) => {
            return unsupported("CREATE SCHEMA ... AUTHORIZATION");
        },
    };
    Ok(ast::CreateSchema {
        name,
        if_not_exists,
    })
}

/// Lower `CREATE DATABASE [IF NOT EXISTS] name` to the single-database compatibility no-op (NusaDB
/// is one database per data dir; this accepts the statement so ecosystem scripts run unchanged).
pub(super) fn convert_create_database(
    name: &sql::ObjectName,
    if_not_exists: bool,
) -> Result<ast::CreateDatabase, Error> {
    Ok(ast::CreateDatabase {
        name: object_name(name)?,
        if_not_exists,
    })
}

// === CREATE VIEW ==========================================================

/// Lower the plain `CREATE [OR REPLACE] VIEW name [(columns)] AS <select>`
/// form. The dialect-specific modifiers NusaDB does not model are each
/// rejected up front with a message naming exactly what was refused; the view
/// body is then converted through the shared `SELECT` lowering.
///
/// The wide parameter list (and its bools) is a faithful 1:1 mirror of
/// sqlparser's `CreateView` variant — bundling the fields would only obscure
/// which option a given rejection refers to.
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "1:1 mirror of sqlparser's wide CreateView option set; per-field checks keep the rejection messages specific"
)]
pub(super) fn convert_create_view(
    name: &sql::ObjectName,
    or_replace: bool,
    materialized: bool,
    columns: &[sql::ViewColumnDef],
    query: sql::Query,
    if_not_exists: bool,
    temporary: bool,
    with_no_schema_binding: bool,
    cluster_by: &[sql::Ident],
    comment: Option<&String>,
    to: Option<&sql::ObjectName>,
    options: &sql::CreateTableOptions,
) -> Result<ast::CreateView, Error> {
    if if_not_exists && or_replace {
        // The two conflict: REPLACE overwrites, IF NOT EXISTS skips.
        return unsupported("CREATE OR REPLACE VIEW combined with IF NOT EXISTS");
    }
    if temporary {
        return unsupported("CREATE TEMPORARY VIEW");
    }
    if with_no_schema_binding {
        return unsupported("CREATE VIEW ... WITH NO SCHEMA BINDING");
    }
    if !cluster_by.is_empty() {
        return unsupported("CREATE VIEW ... CLUSTER BY");
    }
    if comment.is_some() {
        return unsupported("CREATE VIEW ... COMMENT");
    }
    if to.is_some() {
        return unsupported("CREATE VIEW ... TO <table>");
    }
    let (incremental, security_invoker) = convert_view_options(options, materialized)?;
    // Render the body back to canonical SQL before consuming it, so REFRESH can re-execute it.
    let definition_sql = query.to_string();
    let (schema, name) = table_ref_name(name)?;
    Ok(ast::CreateView {
        schema,
        name,
        or_replace,
        if_not_exists,
        materialized,
        incremental,
        columns: convert_view_columns(columns)?,
        query: Box::new(convert_select(query)?),
        definition_sql,
        // Set by `parse` when a trailing `WITH CHECK OPTION` was stripped before sqlparser ran
        // (sqlparser has no grammar for it); the default here is "no check option".
        check_option: false,
        security_invoker,
    })
}

/// Read the `WITH (...)` clause of a `CREATE [MATERIALIZED] VIEW`, returning whether
/// `incremental = true` was requested (a materialized view's only option) and whether
/// `security_invoker` was (a plain view's only option).
///
/// `incremental` is the only option NusaDB models, and only on a *materialized* view: it asks for the
/// view to be kept up to date as its base table changes rather than frozen until `REFRESH`. Every
/// other option — and any option at all on a plain view — is refused by name rather than ignored,
/// so a misspelled knob cannot look like it took effect. An option written twice is refused with
/// `22023`, whatever the values.
fn convert_view_options(
    options: &sql::CreateTableOptions,
    materialized: bool,
) -> Result<(bool, bool), Error> {
    let opts = match options {
        sql::CreateTableOptions::None => return Ok((false, false)),
        sql::CreateTableOptions::With(opts) => opts,
        _ => return unsupported("CREATE VIEW ... OPTIONS(...)"),
    };
    if !materialized {
        let mut security_invoker = None;
        for opt in opts {
            let (key, value) = match opt {
                sql::SqlOption::KeyValue { key, value } => (key, Some(value)),
                sql::SqlOption::Ident(key) => (key, None),
                _ => return unsupported("CREATE VIEW ... WITH (...) of this form"),
            };
            if !fold_ident(key).eq_ignore_ascii_case("security_invoker") {
                return unsupported(&format!(
                    "CREATE VIEW ... WITH ({key} ...); the only option of a view is \
                     `security_invoker`"
                ));
            }
            let on = boolean_option("security_invoker", value)?;
            if security_invoker.replace(on).is_some() {
                return Err(repeated_option("security_invoker"));
            }
        }
        return Ok((false, security_invoker.unwrap_or(false)));
    }
    let mut incremental = None;
    for opt in opts {
        let sql::SqlOption::KeyValue { key, value } = opt else {
            return unsupported("CREATE MATERIALIZED VIEW ... WITH (...) option without a value");
        };
        if !fold_ident(key).eq_ignore_ascii_case("incremental") {
            return unsupported(&format!(
                "CREATE MATERIALIZED VIEW ... WITH ({key} = ...); the only option is `incremental`"
            ));
        }
        let on = match value {
            sql::Expr::Value(v) => match &v.value {
                sql::Value::Boolean(b) => *b,
                other => {
                    return unsupported(&format!(
                        "CREATE MATERIALIZED VIEW ... WITH (incremental = {other}); \
                         expected TRUE or FALSE"
                    ));
                },
            },
            other => {
                return unsupported(&format!(
                    "CREATE MATERIALIZED VIEW ... WITH (incremental = {other}); \
                     expected TRUE or FALSE"
                ));
            },
        };
        if incremental.replace(on).is_some() {
            return Err(repeated_option("incremental"));
        }
    }
    Ok((incremental.unwrap_or(false), false))
}

/// The error for the option `name` written twice in one `WITH (...)` or `SET (...)` list.
pub(super) fn repeated_option(name: &str) -> Error {
    Error::Coded {
        message: format!("parameter \"{name}\" specified more than once"),
        sqlstate: "22023",
    }
}

/// The value of the boolean option `name` written as `value`: `true` when no value is written, and
/// otherwise `TRUE`/`FALSE`, `ON`/`OFF`, `YES`/`NO` or `1`/`0`, bare or quoted.
///
/// # Errors
/// `22023` for any other value.
pub(super) fn boolean_option(name: &str, value: Option<&sql::Expr>) -> Result<bool, Error> {
    let Some(value) = value else {
        return Ok(true);
    };
    let text = match value {
        sql::Expr::Value(v) => match &v.value {
            sql::Value::Boolean(b) => return Ok(*b),
            sql::Value::Number(n, _) => n.clone(),
            sql::Value::SingleQuotedString(s) => s.clone(),
            other => other.to_string(),
        },
        sql::Expr::Identifier(ident) => ident.value.clone(),
        other => other.to_string(),
    };
    match text.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" => Ok(false),
        _ => Err(Error::Coded {
            message: format!("invalid value for boolean option \"{name}\": {text}"),
            sqlstate: "22023",
        }),
    }
}

/// Extract the optional explicit output column names. A typed or optioned view
/// column (`name TYPE`, `name OPTIONS (...)`) is rejected — only bare aliases
/// are modelled.
pub(super) fn convert_view_columns(columns: &[sql::ViewColumnDef]) -> Result<Vec<String>, Error> {
    let mut names = Vec::with_capacity(columns.len());
    for col in columns {
        if col.data_type.is_some() {
            return unsupported("CREATE VIEW with a typed output column");
        }
        if col.options.is_some() {
            return unsupported("CREATE VIEW with output-column options");
        }
        names.push(fold_ident(&col.name));
    }
    Ok(names)
}

// === ALTER TABLE ==========================================================

/// Lower an `ALTER TABLE` statement. Exactly one column action per statement
/// is modelled; `ONLY`, Hive `SET LOCATION`, and comma-separated multi-action
/// forms are rejected with [`Error::Unsupported`].
pub(super) fn convert_alter_table(
    name: &sql::ObjectName,
    if_exists: bool,
    only: bool,
    operations: Vec<sql::AlterTableOperation>,
    has_location: bool,
) -> Result<ast::AlterTable, Error> {
    if only {
        return unsupported("ALTER TABLE ONLY");
    }
    if has_location {
        return unsupported("ALTER TABLE ... SET LOCATION");
    }
    let mut ops = operations.into_iter();
    let action = match (ops.next(), ops.next()) {
        (Some(op), None) => convert_alter_op(op)?,
        (None, _) => return unsupported("ALTER TABLE with no action"),
        (Some(_), Some(_)) => {
            return unsupported("ALTER TABLE with multiple actions in one statement");
        },
    };
    // `ALTER TABLE schema.t` resolves like any other table reference: an explicit qualifier is
    // honored, a bare name walks the session search path.
    let (schema, name) = table_ref_name(name)?;
    Ok(ast::AlterTable {
        schema,
        name,
        if_exists,
        action,
    })
}

/// Convert a single `ALTER TABLE` operation. Only ADD/DROP/RENAME COLUMN are
/// in scope; column-type/default modifiers are tracked as
pub(super) fn convert_alter_op(
    op: sql::AlterTableOperation,
) -> Result<ast::AlterTableAction, Error> {
    use sql::AlterTableOperation as Op;
    match op {
        Op::AddColumn {
            if_not_exists,
            column_def,
            column_position,
            ..
        } => {
            if column_position.is_some() {
                return unsupported("ALTER TABLE ADD COLUMN ... FIRST|AFTER");
            }
            // The column's CHECK / REFERENCES / named UNIQUE and its type-range check (a narrow
            // integer's bounds, a VARCHAR(n) length) travel with it and are added in the same
            // statement.
            let (column, constraints) = convert_column_def(&column_def, true)?;
            Ok(ast::AlterTableAction::AddColumn {
                column,
                if_not_exists,
                constraints,
            })
        },
        Op::DropColumn {
            has_column_keyword: _,
            column_names,
            if_exists,
            drop_behavior,
        } => {
            // RESTRICT is the default: a column another object still needs is refused. CASCADE
            // drops those objects with it.
            let cascade = matches!(drop_behavior, Some(sql::DropBehavior::Cascade));
            // sqlparser 0.62 models a multi-column drop form; only the single-column
            // form is in surface.
            let [column_name] = column_names.as_slice() else {
                return unsupported("ALTER TABLE DROP COLUMN with multiple columns");
            };
            Ok(ast::AlterTableAction::DropColumn {
                name: fold_ident(column_name),
                if_exists,
                cascade,
            })
        },
        Op::RenameColumn {
            old_column_name,
            new_column_name,
        } => Ok(ast::AlterTableAction::RenameColumn {
            from: fold_ident(&old_column_name),
            to: fold_ident(&new_column_name),
        }),
        // `RENAME TO` and the synonymous `RENAME AS` both carry the new table name.
        Op::RenameTable { table_name } => {
            let (sql::RenameTableNameKind::As(new_name) | sql::RenameTableNameKind::To(new_name)) =
                table_name;
            Ok(ast::AlterTableAction::RenameTable {
                name: object_name(&new_name)?,
                written: ast::RenamedAs::Table,
            })
        },
        Op::AddConstraint {
            constraint,
            not_valid,
        } => {
            if not_valid {
                return unsupported("ALTER TABLE ADD CONSTRAINT ... NOT VALID");
            }
            Ok(ast::AlterTableAction::AddConstraint(
                convert_table_constraint(constraint)?,
            ))
        },
        Op::DropConstraint {
            if_exists,
            name,
            drop_behavior,
        } => {
            if drop_behavior.is_some() {
                return unsupported("ALTER TABLE DROP CONSTRAINT ... CASCADE / RESTRICT");
            }
            Ok(ast::AlterTableAction::DropConstraint {
                name: fold_ident(&name),
                if_exists,
            })
        },
        Op::AlterColumn { column_name, op } => {
            let column = fold_ident(&column_name);
            let change = convert_column_change(&column, op)?;
            Ok(ast::AlterTableAction::AlterColumn { column, change })
        },
        // Row-level security toggles, and whether the table's owner is subject to its policies.
        Op::EnableRowLevelSecurity => Ok(ast::AlterTableAction::EnableRowLevelSecurity),
        Op::DisableRowLevelSecurity => Ok(ast::AlterTableAction::DisableRowLevelSecurity),
        Op::ForceRowLevelSecurity => Ok(ast::AlterTableAction::ForceRowLevelSecurity),
        Op::NoForceRowLevelSecurity => Ok(ast::AlterTableAction::NoForceRowLevelSecurity),
        // Trigger toggles: `{ENABLE|DISABLE} TRIGGER {name|ALL}` — sqlparser parses `ALL` as a
        // plain identifier, so it is folded into the `None` (= every trigger) form here. `USER`
        // (all non-system triggers) is rejected: NusaDB has no system triggers to exclude, so
        // accepting it would silently mean something different from the reference behavior.
        Op::EnableTrigger { name } => Ok(ast::AlterTableAction::EnableTrigger {
            name: trigger_toggle_target(&name)?,
        }),
        Op::DisableTrigger { name } => Ok(ast::AlterTableAction::DisableTrigger {
            name: trigger_toggle_target(&name)?,
        }),
        Op::EnableAlwaysTrigger { .. } | Op::EnableReplicaTrigger { .. } => unsupported(
            "ALTER TABLE ENABLE ALWAYS/REPLICA TRIGGER (session_replication_role modes are not \
             supported; use ENABLE TRIGGER)",
        ),
        other => unsupported(&format!("ALTER TABLE operation `{other}`")),
    }
}

/// The target of an `{ENABLE|DISABLE} TRIGGER` toggle: `None` for `ALL`, the folded trigger name
/// otherwise. `USER` is rejected — NusaDB has no system triggers, so "all user triggers" would
/// silently mean the same as `ALL` while reading as if it excluded something.
fn trigger_toggle_target(name: &sql::Ident) -> Result<Option<String>, Error> {
    let folded = fold_ident(name);
    match folded.as_str() {
        "all" => Ok(None),
        "user" => unsupported("ALTER TABLE {ENABLE|DISABLE} TRIGGER USER"),
        _ => Ok(Some(folded)),
    }
}

/// Lower an `ALTER [COLUMN]` modification. `SET DATA TYPE ... USING <expr>`
/// (a conversion expression) and `ADD GENERATED ... AS IDENTITY` are rejected.
pub(super) fn convert_column_change(
    column: &str,
    op: sql::AlterColumnOperation,
) -> Result<ast::ColumnChange, Error> {
    use sql::AlterColumnOperation as Op;
    match op {
        Op::SetNotNull => Ok(ast::ColumnChange::SetNotNull),
        Op::DropNotNull => Ok(ast::ColumnChange::DropNotNull),
        Op::SetDefault { value } => Ok(ast::ColumnChange::SetDefault {
            sql: value.to_string(),
            expr: convert_expr(value)?,
        }),
        Op::DropDefault => Ok(ast::ColumnChange::DropDefault),
        Op::SetDataType {
            data_type,
            using,
            // Whether the statement spelled `SET DATA TYPE` or the bare `TYPE` — cosmetic.
            had_set: _,
        } => {
            if using.is_some() {
                return unsupported("ALTER COLUMN SET DATA TYPE ... USING <expr>");
            }
            // The new type's width or length bound, enforced the way a column declared with that
            // type enforces it.
            // Each carries the code a row the bound rejects is reported with.
            let checks = [
                char_length_check(column, &data_type)?.map(|c| (c, "22001")),
                int_range_check(column, &data_type)?.map(|c| (c, "22003")),
                array_element_check(column, &data_type)?.map(|c| (c, "22003")),
                time_precision_check(column, &data_type)?.map(|c| (c, "22008")),
            ]
            .into_iter()
            .flatten()
            .collect();
            Ok(ast::ColumnChange::SetType {
                ty: convert_data_type(&data_type)?,
                checks,
            })
        },
        Op::AddGenerated { .. } => unsupported("ALTER COLUMN ADD GENERATED ... AS IDENTITY"),
    }
}

/// Lower a table-level constraint. Only PRIMARY KEY / UNIQUE / FOREIGN KEY /
/// CHECK are modelled; index hints (`USING`, `KEY`/`INDEX` display, index
/// options) and deferrable-constraint characteristics are rejected.
/// The table a `REFERENCES` clause points at, keeping any schema qualifier.
///
/// Unlike a name being *defined*, a referenced table may live in another schema, so the qualifier is
/// carried through as `schema.table` and resolved when the key is registered. A bare name is left
/// bare, to be resolved against the referencing table's own schema.
fn referenced_table_name(name: &sql::ObjectName) -> Result<String, Error> {
    match name.0.as_slice() {
        [part] => fold_part(part),
        [schema, table] => Ok(format!("{}.{}", fold_part(schema)?, fold_part(table)?)),
        _ => unsupported("REFERENCES with a name of more than two parts"),
    }
}

pub(super) fn convert_table_constraint(
    c: sql::TableConstraint,
) -> Result<ast::TableConstraint, Error> {
    use sql::TableConstraint as T;
    match c {
        T::PrimaryKey(pk) => {
            reject_index_hints(
                pk.index_name.as_ref(),
                pk.index_type.as_ref(),
                &pk.index_options,
            )?;
            let deferral = convert_characteristics(pk.characteristics.as_ref())?;
            Ok(ast::TableConstraint::PrimaryKey {
                name: pk.name.as_ref().map(fold_ident),
                columns: constraint_column_names(&pk.columns)?,
                deferral,
            })
        },
        T::Unique(u) => {
            if u.index_type_display != sql::KeyOrIndexDisplay::None {
                return unsupported("UNIQUE constraint with KEY|INDEX display");
            }
            // `NULLS DISTINCT` (default): NULL keys never conflict. `NULLS NOT DISTINCT`: NULL keys
            // are treated as equal (at most one NULL row) — carried through to enforcement.
            let nulls_not_distinct = u.nulls_distinct == sql::NullsDistinctOption::NotDistinct;
            reject_index_hints(
                u.index_name.as_ref(),
                u.index_type.as_ref(),
                &u.index_options,
            )?;
            let deferral = convert_characteristics(u.characteristics.as_ref())?;
            Ok(ast::TableConstraint::Unique {
                name: u.name.as_ref().map(fold_ident),
                columns: constraint_column_names(&u.columns)?,
                nulls_not_distinct,
                deferral,
            })
        },
        T::ForeignKey(fk) => {
            if fk.index_name.is_some() {
                return unsupported("FOREIGN KEY constraint with a named backing index");
            }
            if fk.match_kind.is_some() {
                return unsupported("FOREIGN KEY ... MATCH FULL/PARTIAL/SIMPLE");
            }
            let deferral = convert_characteristics(fk.characteristics.as_ref())?;
            let (referred_columns, on_delete_set_columns) =
                super::fk_set_columns::split_referred_columns(&fk.referred_columns);
            Ok(ast::TableConstraint::ForeignKey {
                name: fk.name.as_ref().map(fold_ident),
                columns: fk.columns.iter().map(fold_ident).collect(),
                foreign_table: referenced_table_name(&fk.foreign_table)?,
                referred_columns,
                on_delete: fk.on_delete.map(convert_referential_action),
                on_delete_set_columns,
                on_update: fk.on_update.map(convert_referential_action),
                deferral,
            })
        },
        T::Check(check) => {
            if check.enforced.is_some() {
                return unsupported("CHECK constraint with ENFORCED / NOT ENFORCED");
            }
            // An `EXCLUDE` constraint arrives as a `CHECK` around the pre-parse marker call.
            if let Some((decl, deferral)) = super::exclusion::classify_check(&check.expr)? {
                return Ok(ast::TableConstraint::Exclusion {
                    name: check.name.as_ref().map(fold_ident),
                    decl,
                    deferral,
                });
            }
            Ok(ast::TableConstraint::Check {
                name: check.name.as_ref().map(fold_ident),
                predicate_sql: check.expr.to_string(),
                expr: convert_expr(*check.expr)?,
            })
        },
        other => unsupported(&format!("table constraint `{other}`")),
    }
}

/// Extract plain column names from a PRIMARY KEY / UNIQUE constraint key list. sqlparser 0.62
/// models constraint columns as full index columns; ordering / operator-class / expression keys
/// are not modelled by the catalog, so anything but a bare identifier is rejected loudly.
fn constraint_column_names(columns: &[sql::IndexColumn]) -> Result<Vec<String>, Error> {
    columns
        .iter()
        .map(|key| {
            if key.operator_class.is_some()
                || key.column.options.asc.is_some()
                || key.column.options.nulls_first.is_some()
                || key.column.with_fill.is_some()
            {
                return unsupported("constraint key column with ordering / operator-class");
            }
            match &key.column.expr {
                sql::Expr::Identifier(ident) => Ok(fold_ident(ident)),
                _ => unsupported("constraint with an expression key column"),
            }
        })
        .collect()
}

/// Reject index-method hints attached to a PRIMARY KEY / UNIQUE constraint
/// (`USING <method>`, a named backing index, or trailing index options) — the
/// catalog does not model them yet.
pub(super) fn reject_index_hints(
    index_name: Option<&sql::Ident>,
    index_type: Option<&sql::IndexType>,
    index_options: &[sql::IndexOption],
) -> Result<(), Error> {
    if index_name.is_some() {
        return unsupported("constraint with a named backing index");
    }
    if index_type.is_some() {
        return unsupported("constraint with USING <method>");
    }
    if !index_options.is_empty() {
        return unsupported("constraint with index options");
    }
    Ok(())
}

/// Lower constraint characteristics (`[NOT] DEFERRABLE`, `INITIALLY {DEFERRED | IMMEDIATE}`,
/// `[NOT] ENFORCED`) to the constraint's [`ast::Deferral`].
///
/// `INITIALLY DEFERRED` implies `DEFERRABLE`; `NOT DEFERRABLE INITIALLY DEFERRED` contradicts itself
/// and is a syntax error (`42601`). `ENFORCED` is the only behaviour there is and is accepted;
/// `NOT ENFORCED` is refused (`0A000`).
pub(super) fn convert_characteristics(
    characteristics: Option<&sql::ConstraintCharacteristics>,
) -> Result<ast::Deferral, Error> {
    let Some(c) = characteristics else {
        return Ok(ast::Deferral::IMMEDIATE);
    };
    if c.enforced == Some(false) {
        return unsupported("NOT ENFORCED constraints");
    }
    let initially_deferred = matches!(c.initially, Some(sql::DeferrableInitial::Deferred));
    if c.deferrable == Some(false) && initially_deferred {
        return Err(Error::Syntax(
            "constraint declared INITIALLY DEFERRED must be DEFERRABLE".to_owned(),
        ));
    }
    Ok(ast::Deferral {
        deferrable: c.deferrable.unwrap_or(initially_deferred),
        initially_deferred,
    })
}

/// Map a sqlparser referential action onto the AST's own enum.
pub(super) const fn convert_referential_action(
    action: sql::ReferentialAction,
) -> ast::ReferentialAction {
    use sql::ReferentialAction as R;
    match action {
        R::Restrict => ast::ReferentialAction::Restrict,
        R::Cascade => ast::ReferentialAction::Cascade,
        R::SetNull => ast::ReferentialAction::SetNull,
        R::NoAction => ast::ReferentialAction::NoAction,
        R::SetDefault => ast::ReferentialAction::SetDefault,
    }
}

// === DROP TABLE / DROP INDEX ==============================================

/// Lower a `DROP` statement. `DROP <kind> a, b, ...` desugars into an internal
/// [`ast::Statement::Batch`] of single-object drops, executed in order within the one
/// statement transaction (so `DROP TABLE a, b` is atomic, per the standard); unsupported
/// object kinds are rejected with [`Error::Unsupported`].
pub(super) fn convert_drop(
    object_type: sql::ObjectType,
    if_exists: bool,
    cascade: bool,
    names: &[sql::ObjectName],
) -> Result<ast::Statement, Error> {
    if names.is_empty() {
        return unsupported("DROP with no object names");
    }
    let one = |name: &sql::ObjectName| -> Result<ast::Statement, Error> {
        match object_type {
            sql::ObjectType::Table => {
                let (schema, name) = table_ref_name(name)?;
                Ok(ast::Statement::DropTable(ast::DropTable {
                    schema,
                    name,
                    if_exists,
                    cascade,
                }))
            },
            sql::ObjectType::Index => {
                let (schema, name) = table_ref_name(name)?;
                Ok(ast::Statement::DropIndex(ast::DropIndex {
                    schema,
                    name,
                    if_exists,
                }))
            },
            sql::ObjectType::View => {
                let (schema, name) = table_ref_name(name)?;
                Ok(ast::Statement::DropView(ast::DropView {
                    schema,
                    name,
                    if_exists,
                    materialized: false,
                    cascade,
                }))
            },
            sql::ObjectType::Schema => Ok(ast::Statement::DropSchema(ast::DropSchema {
                name: object_name(name)?,
                if_exists,
                cascade,
            })),
            sql::ObjectType::Sequence => {
                let (schema, name) = table_ref_name(name)?;
                Ok(ast::Statement::DropSequence(ast::DropSequence {
                    schema,
                    name,
                    if_exists,
                    cascade,
                }))
            },
            _ => unsupported("DROP of an unsupported object kind"),
        }
    };
    match names {
        [single] => one(single),
        several => Ok(ast::Statement::Batch(
            several.iter().map(one).collect::<Result<Vec<_>, _>>()?,
        )),
    }
}
