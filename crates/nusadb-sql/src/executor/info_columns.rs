//! The parts of `information_schema.columns` and `information_schema.parameters` that name a
//! column's or a parameter's type and tell an identity column, and the rows of a view's columns.
//!
//! # Visibility
//!
//! The reference shows a column to a role that is a member of its table's owner or holds
//! `SELECT`, `INSERT`, `UPDATE` or `REFERENCES` on it (on the table or on the column). This engine
//! has listed every table's columns to every role, with their name, position, type and default.
//! It keeps doing so, but the columns added since (the type's `udt_*` names and the identity
//! flags) are `NULL` on a row the reference would not show the role, and a view's columns are
//! listed only to a role the reference would show them to.

use super::*;
use crate::rbac::ResolvedSession;

/// The privileges any of which shows a column to a role.
const COLUMN_PRIVILEGES: [crate::ast::Privilege; 4] = [
    crate::ast::Privilege::Select,
    crate::ast::Privilege::Insert,
    crate::ast::Privilege::Update,
    crate::ast::Privilege::References,
];

/// Whether the reference shows `column` of the table or view `object` (`schema.name`) to the
/// session: it owns it (through a role it is a member of), is a superuser, or holds one of
/// [`COLUMN_PRIVILEGES`] on the table or on the column.
pub(super) fn column_visible(
    session: &ResolvedSession,
    engine: &dyn StorageEngine,
    txn: TxnId,
    object: &str,
    column: &str,
) -> Result<bool, Error> {
    for privilege in COLUMN_PRIVILEGES {
        if session.has_column_privilege(engine, txn, object, column, privilege)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The reference's name of a built-in type (`udt_name`); `None` for an enum, which is named by
/// its own type.
pub(super) const fn udt_name(ty: ColumnType) -> Option<&'static str> {
    use nusadb_core::engine::ArrayElem as E;
    Some(match ty {
        ColumnType::Bool => "bool",
        ColumnType::Int => "int4",
        ColumnType::SmallInt => "int2",
        ColumnType::BigInt => "int8",
        ColumnType::Float => "float8",
        ColumnType::Real => "float4",
        ColumnType::Text => "text",
        ColumnType::VarChar(_) => "varchar",
        ColumnType::Char(_) => "bpchar",
        ColumnType::Bytes => "bytea",
        ColumnType::Timestamp => "timestamp",
        ColumnType::TimestampTz => "timestamptz",
        ColumnType::Date => "date",
        ColumnType::Time => "time",
        ColumnType::TimeTz => "timetz",
        ColumnType::Uuid => "uuid",
        ColumnType::Macaddr => "macaddr",
        ColumnType::Macaddr8 => "macaddr8",
        ColumnType::Inet => "inet",
        ColumnType::Cidr => "cidr",
        ColumnType::Bit(_) => "bit",
        ColumnType::VarBit(_) => "varbit",
        ColumnType::Range(kind) => kind.name(),
        ColumnType::Numeric { .. } => "numeric",
        ColumnType::Json => "json",
        ColumnType::Jsonb => "jsonb",
        ColumnType::Interval => "interval",
        ColumnType::Array(elem) => match elem {
            E::Bool => "_bool",
            E::Int => "_int4",
            E::Float => "_float8",
            E::Numeric => "_numeric",
            E::Text => "_text",
            E::Date => "_date",
            E::Time => "_time",
            E::Timestamp => "_timestamp",
            E::TimestampTz => "_timestamptz",
            E::Uuid => "_uuid",
        },
        ColumnType::Vector(_) => "vector",
        ColumnType::Geometry(kind) => kind.name(),
        ColumnType::Tsvector => "tsvector",
        ColumnType::Tsquery => "tsquery",
        ColumnType::Xml => "xml",
        ColumnType::Enum => return None,
    })
}

/// `udt_catalog`, `udt_schema` and `udt_name` of a value of type `ty`, whose enum type (for an
/// enum) is `enum_type`, a name that may carry its schema (`schema.name`). A built-in type lives
/// in no schema of this engine, so its `udt_schema` is `NULL`.
pub(super) fn udt_columns(ty: ColumnType, enum_type: Option<&str>) -> [ast::Value; 3] {
    let catalog = ast::Value::Text(super::session_ctx::current_database());
    if let Some(name) = udt_name(ty) {
        return [catalog, ast::Value::Null, ast::Value::Text(name.to_owned())];
    }
    match enum_type {
        Some(full) => {
            let (schema, name) = full
                .split_once('.')
                .unwrap_or((nusadb_core::PUBLIC_SCHEMA, full));
            [
                catalog,
                ast::Value::Text(schema.to_owned()),
                ast::Value::Text(name.to_owned()),
            ]
        },
        None => [catalog, ast::Value::Null, ast::Value::Null],
    }
}

/// `is_identity` and `identity_generation` of a column whose stored default is `default_sql`:
/// `YES` and `ALWAYS` or `BY DEFAULT` for an identity column, `NO` and `NULL` otherwise (a
/// `SERIAL` column included).
pub(super) fn identity_columns(
    default_sql: Option<&str>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<[ast::Value; 2], Error> {
    let yes = |generation: &str| {
        [
            ast::Value::Text("YES".to_owned()),
            ast::Value::Text(generation.to_owned()),
        ]
    };
    let Some(sql) = default_sql else {
        return Ok([ast::Value::Text("NO".to_owned()), ast::Value::Null]);
    };
    if coldefault::identity_always_sequence(sql).is_some() {
        return Ok(yes("ALWAYS"));
    }
    if coldefault::identity_by_default_sequence(sql).is_some() {
        return Ok(yes("BY DEFAULT"));
    }
    if let Some(sequence) = coldefault::serial_prefixed_sequence(sql)
        && seqcatalog::is_identity(engine, txn, sequence)?
    {
        return Ok(yes("BY DEFAULT"));
    }
    Ok([ast::Value::Text("NO".to_owned()), ast::Value::Null])
}

/// The rows `information_schema.columns` lists for the columns of every plain view the session may
/// see a column of, in the order of [`crate::planner::InfoSchemaView::Columns`]: each column's
/// result type (a column read straight from a table keeps that column's declared type, its length
/// and its enum type), nullable, with no default and not an identity column.
pub(super) fn view_column_rows(
    scope: &crate::planner::InfoSchemaScope,
    engine: &dyn StorageEngine,
    txn: TxnId,
    session: &ResolvedSession,
) -> Result<Vec<Row>, Error> {
    let mut views = super::ops::all_plain_views(engine, txn)?;
    views.retain(|(schema, name)| scope.admits(schema, name));
    if !session.is_superuser() {
        let objects: Vec<(crate::ast::ObjectKind, String)> = views
            .iter()
            .map(|(schema, name)| (crate::ast::ObjectKind::Table, format!("{schema}.{name}")))
            .collect();
        session.read_ahead(engine, txn, &objects)?;
    }
    let mut rows = Vec::new();
    if views.is_empty() {
        return Ok(rows);
    }
    for (schema, name) in views {
        let object = format!("{schema}.{name}");
        let Some(columns) = view_columns(engine, txn, &schema, &name) else {
            continue;
        };
        for (pos, column) in columns.into_iter().enumerate() {
            if !column_visible(session, engine, txn, &object, &column.name)? {
                continue;
            }
            let enum_type = match (&column.origin, column.ty) {
                (Some(origin), ColumnType::Enum) => super::lookup_enum_column(
                    engine,
                    txn,
                    &origin.schema,
                    &origin.table,
                    &origin.column,
                )?,
                _ => None,
            };
            let mut row =
                super::ops::column_row(&schema, &name, &column.name, pos, column.ty, true, None);
            row.extend(udt_columns(column.ty, enum_type.as_deref()));
            row.extend([ast::Value::Text("NO".to_owned()), ast::Value::Null]);
            rows.push(row);
        }
    }
    Ok(rows)
}

/// One result column of a view.
pub(super) struct ViewColumn {
    /// The column's name.
    pub(super) name: String,
    /// Its type: the declared type of the table column it reads straight from, else the type a
    /// `CAST` computing it names, else the type of the expression computing it.
    pub(super) ty: ColumnType,
    /// The table column it reads straight from, if any.
    origin: Option<describe::ColumnOrigin>,
}

/// The result columns of the view `schema.name`, as a query of `SELECT *` from it reads them;
/// `None` when its definition no longer analyzes (it reads something dropped since).
pub(super) fn view_columns(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Option<Vec<ViewColumn>> {
    let catalog = ExecCatalog {
        user: crate::BOOTSTRAP_SUPERUSER.to_owned(),
        ..ExecCatalog::new(engine, txn)
    };
    let sql = format!(
        "SELECT * FROM {}.{}",
        crate::analyzer::quote_identifier(schema),
        crate::analyzer::quote_identifier(name)
    );
    let statement = crate::parse(&sql).ok()?;
    let logical = crate::analyzer::analyze(statement, &catalog).ok()?;
    let physical = crate::planner::plan(logical.clone());
    let crate::planner::LogicalPlan::Select(plan) = logical else {
        return None;
    };
    let origins = describe::plan_column_origins(&physical, engine, txn).unwrap_or_default();
    let casts = cast_types(&catalog, schema, name);
    Some(
        plan.projection
            .into_iter()
            .enumerate()
            .map(|(at, p)| {
                let origin = origins.get(at).cloned().flatten();
                let cast = casts.get(at).copied().flatten();
                let ty = origin
                    .as_ref()
                    .map(|o| o.declared)
                    .or(cast)
                    .unwrap_or(p.expr.ty);
                ViewColumn {
                    name: p.name,
                    ty,
                    origin,
                }
            })
            .collect(),
    )
}

/// The type each result column of the view `schema.name` is cast to by its definition, by position,
/// where that type says more than the cast expression's type does: a length, a precision and
/// scale, or `REAL`. Empty when the definition is not a single `SELECT` listing its columns one by
/// one.
fn cast_types(catalog: &dyn crate::Catalog, schema: &str, name: &str) -> Vec<Option<ColumnType>> {
    let key = crate::analyzer::qualified_display(schema, name);
    let Ok(Some(sql)) = catalog.lookup_view(&key) else {
        return Vec::new();
    };
    crate::parser::projection_cast_types(&sql)
        .into_iter()
        .map(|ty| {
            ty.filter(|ty| {
                matches!(
                    ty,
                    ColumnType::VarChar(_)
                        | ColumnType::Char(_)
                        | ColumnType::Real
                        | ColumnType::Numeric { .. }
                )
            })
        })
        .collect()
}

/// `schema` with each column typed as `information_schema.columns` types it when `schema` is the
/// result of a plain view (see [`view_columns`]), and unchanged otherwise.
pub(super) fn with_view_column_types(
    mut schema: TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> TableSchema {
    if schema.id != nusadb_core::TableId(0) {
        return schema;
    }
    if let Some(columns) = view_columns(engine, txn, &schema.schema, &schema.name)
        && columns.len() == schema.columns.len()
    {
        for (column, typed) in schema.columns.iter_mut().zip(columns) {
            column.ty = typed.ty;
        }
    }
    schema
}

/// `information_schema.parameters`: one row per parameter of every function and procedure the
/// session may call (`EXECUTE`, which every role holds unless it was revoked from `PUBLIC`) or
/// owns, as the reference shows them. `specific_name` is the routine's name, which is unique in its
/// schema. A parameter of a routine an earlier release stored without types has no type (`NULL`).
pub(super) fn parameters(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let user = super::session_ctx::current_user();
    let session = ResolvedSession::resolve(engine, txn, &user)?;
    let mut rows = Vec::new();
    let mut push =
        |schema: &str, name: &str, params: Vec<(String, Option<String>, Option<ColumnType>)>| {
            for (pos, (mode, param, ty)) in params.into_iter().enumerate() {
                let nullable_int =
                    |v: Option<u32>| v.map_or(ast::Value::Null, |n| ast::Value::Int(i64::from(n)));
                let udt = ty.map_or_else(
                    || {
                        [
                            ast::Value::Text(super::session_ctx::current_database()),
                            ast::Value::Null,
                            ast::Value::Null,
                        ]
                    },
                    |ty| udt_columns(ty, None),
                );
                let mut row = vec![
                    ast::Value::Text(super::session_ctx::current_database()),
                    ast::Value::Text(schema.to_owned()),
                    ast::Value::Text(name.to_owned()),
                    ast::Value::Int(i64::try_from(pos + 1).unwrap_or(0)),
                    ast::Value::Text(mode),
                    ast::Value::Text("NO".to_owned()),
                    ast::Value::Text("NO".to_owned()),
                    param.map_or(ast::Value::Null, ast::Value::Text),
                    ty.map_or(ast::Value::Null, |ty| {
                        ast::Value::Text(super::ops::info_schema_data_type(ty).to_owned())
                    }),
                    nullable_int(ty.and_then(super::ops::char_max_length)),
                    nullable_int(ty.and_then(super::ops::numeric_precision)),
                    nullable_int(ty.and_then(super::ops::numeric_scale)),
                ];
                row.extend(udt);
                row.push(ast::Value::Null);
                rows.push(row);
            }
        };
    let execute = crate::ast::Privilege::Execute;
    for f in function::all_functions(engine, txn)? {
        let key = function::routine_key(&f.schema, &f.name);
        if !session.has_privilege(engine, txn, crate::ast::ObjectKind::Function, &key, execute)? {
            continue;
        }
        let names = f.param_names();
        let params = (0..f.param_count)
            .map(|at| {
                (
                    "IN".to_owned(),
                    names.get(at).cloned(),
                    f.param_types.get(at).copied().flatten(),
                )
            })
            .collect();
        push(&f.schema, &f.name, params);
    }
    for p in procedure::all_procedures(engine, txn)? {
        let key = function::routine_key(&p.schema, &p.name);
        if !session.has_privilege(
            engine,
            txn,
            crate::ast::ObjectKind::Procedure,
            &key,
            execute,
        )? {
            continue;
        }
        let params = p
            .params
            .iter()
            .map(|param| {
                let mode = match param.mode {
                    ast::ParamMode::In => "IN",
                    ast::ParamMode::Out => "OUT",
                    ast::ParamMode::InOut => "INOUT",
                };
                (mode.to_owned(), Some(param.name.clone()), param.ty)
            })
            .collect();
        push(&p.schema, &p.name, params);
    }
    Ok(rows)
}
