//! SQL scalar functions — `CREATE`/`DROP FUNCTION` persistence + lookup.
//!
//! A function is persisted in an engine-scoped `nusadb_functions` catalog (`(name, param_count,
//! param_names, body, language, return_type)`), mirroring the view/procedure system-table pattern — no
//! storage-spine change. A SQL function's body is a `SELECT <expr>` that the analyzer inlines at the
//! call site (substituting the call's arguments for the body's `$1..$n` **or** the declared parameter
//! names), so it composes exactly like a built-in; its result type is the inlined body's type. A
//! NusaScript function's `BEGIN … END` body (under `language = "nusascript"`) is run by the
//! interpreter, which yields the value of its `RETURN expr` coerced to the stored `return_type`.
//!
//! The catalog schema grew over time — `param_names` (named-parameter calls), then `language`
//! (SQL vs NusaScript), then `return_type`, then `schema` and `param_types`, so the current row has
//! eight text columns. [`decode_function_row`] decodes the current shape and every older shape (six
//! without `schema` and `param_types`, five without `return_type`, four without `language`, three
//! without `param_names`), each older column defaulting sensibly (no schema → `public`, no types →
//! untyped parameters, no names → positional-only, no language → `SQL`, no return type → `TEXT`), so
//! the change needs no migration. A release that predates a column reads the leading columns it
//! knows and passes over the rest.
//!
//! A function lives in a schema; `(schema, name)` is unique, so a name carries one function per
//! schema (no overloading by parameter types). An unqualified call resolves through the
//! `search_path` (a temporary schema is never searched for a routine).

#![allow(clippy::wildcard_imports)]

use super::*;
use crate::FunctionDef;
use crate::planner::{CreateFunctionPlan, DropFunctionPlan};

/// Engine-scoped system catalog of functions: `(name, param_count, param_names, body, language,
/// return_type, schema, param_types)` text columns.
// `pub(super)` so the rename guard can scan for bodies that name a column.
pub(super) const FUNCTION_CATALOG: &str = "nusadb_functions";

/// The current eight-text-column schema of [`FUNCTION_CATALOG`]: `(name, param_count, param_names,
/// body, language, return_type, schema, param_types)`.
const FUNCTION_CATALOG_SCHEMA: [ColumnType; 8] = [ColumnType::Text; 8];

/// The six-column schema (`…, language, return_type`) of rows written before `schema` and
/// `param_types` were tracked: decoded as a fallback (the function is in `public`, its parameters
/// untyped).
const FUNCTION_CATALOG_SCHEMA_V6: [ColumnType; 6] = [ColumnType::Text; 6];

/// The five-column schema (`…, body, language`) of rows written before `return_type` was tracked —
/// decoded as a fallback (the return type defaults to `TEXT`) so the catalog needs no migration.
const FUNCTION_CATALOG_SCHEMA_V5: [ColumnType; 5] = [
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
];

/// The four-column schema (`name, param_count, param_names, body`) of rows written before `language`
/// was tracked — decoded as a fallback (the language is taken to be `SQL`) so the catalog needs no
/// migration.
const FUNCTION_CATALOG_SCHEMA_V4: [ColumnType; 4] = [
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
    ColumnType::Text,
];

/// The legacy three-column schema (`name, param_count, body`) of rows written before `param_names`
/// existed — decoded as a fallback so the catalog needs no migration.
const FUNCTION_CATALOG_SCHEMA_LEGACY: [ColumnType; 3] =
    [ColumnType::Text, ColumnType::Text, ColumnType::Text];

/// Encode a function's implementation language for the catalog's `language` column.
const fn encode_language(language: ast::FunctionLanguage) -> &'static str {
    match language {
        ast::FunctionLanguage::Sql => "sql",
        ast::FunctionLanguage::NusaScript => "nusascript",
    }
}

/// Decode the catalog's `language` column. Any value other than `nusascript` (including the empty
/// string of a fallback-decoded older row) is `SQL`.
const fn decode_language(text: &str) -> ast::FunctionLanguage {
    if text.eq_ignore_ascii_case("nusascript") {
        ast::FunctionLanguage::NusaScript
    } else {
        ast::FunctionLanguage::Sql
    }
}

/// Join parameter names for the `param_names` catalog column. Names are lowercase-folded identifiers,
/// so a comma never appears inside one; an empty list stores as the empty string. Shared with the
/// procedure catalog, which stores its `IN` parameter names the same way.
pub(super) fn encode_param_names(names: &[String]) -> String {
    names.join(",")
}

/// Split the `param_names` catalog column back into names. The empty string is no names (a
/// zero-parameter function, or a legacy row).
pub(super) fn decode_param_names(text: &str) -> Vec<String> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split(',').map(str::to_owned).collect()
    }
}

/// A decoded function-catalog row.
pub(super) struct DecodedFunction {
    pub(super) schema: String,
    pub(super) name: String,
    pub(super) param_types: Vec<Option<ColumnType>>,
    param_count: usize,
    param_names: Vec<String>,
    pub(super) language: ast::FunctionLanguage,
    pub(super) return_type: ColumnType,
    pub(super) body: String,
}

/// Every function-catalog row, decoded — for `information_schema.routines`. Empty when the catalog
/// does not exist yet.
pub(super) fn all_functions(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<DecodedFunction>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        out.push(decode_function_row(&bytes)?);
    }
    Ok(out)
}

/// Parse a stored return-type string back to a [`ColumnType`], defaulting to `TEXT` for an absent
/// (fallback-decoded older row) or unrecognisable value — a return type written by this engine via
/// [`super::ddl::type_name`] always parses, so the default only guards older rows and corruption.
fn decode_return_type(text: &str) -> ColumnType {
    crate::parser::parse_column_type(text).unwrap_or(ColumnType::Text)
}

/// Decode one catalog row, accepting the current six-column shape and the three older shapes (five
/// without `return_type`, four without `language`, three without `param_names`) so rows written by any
/// prior version still load. An older row has no return type (defaults to `TEXT`) and, before the
/// `language` column, is an `SQL` function.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per historical row shape, each a flat field mapping"
)]
fn decode_function_row(bytes: &[u8]) -> Result<DecodedFunction, Error> {
    // Current eight-column row.
    if let Ok(row) = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA)
        && let [
            ast::Value::Text(name),
            ast::Value::Text(count),
            ast::Value::Text(names),
            ast::Value::Text(body),
            ast::Value::Text(language),
            ast::Value::Text(return_type),
            ast::Value::Text(schema),
            ast::Value::Text(types),
        ] = row.as_slice()
    {
        return Ok(DecodedFunction {
            schema: schema.clone(),
            name: name.clone(),
            param_types: decode_param_types(types),
            param_count: count.parse::<usize>().unwrap_or(0),
            param_names: decode_param_names(names),
            language: decode_language(language),
            return_type: decode_return_type(return_type),
            body: body.clone(),
        });
    }
    // Six-column row (no `schema`, `param_types`): `(name, param_count, param_names, body,
    // language, return_type)`.
    if let Ok(row) = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA_V6)
        && let [
            ast::Value::Text(name),
            ast::Value::Text(count),
            ast::Value::Text(names),
            ast::Value::Text(body),
            ast::Value::Text(language),
            ast::Value::Text(return_type),
        ] = row.as_slice()
    {
        return Ok(DecodedFunction {
            schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
            param_types: Vec::new(),
            name: name.clone(),
            param_count: count.parse::<usize>().unwrap_or(0),
            param_names: decode_param_names(names),
            language: decode_language(language),
            return_type: decode_return_type(return_type),
            body: body.clone(),
        });
    }
    // Five-column row (no `return_type`): `(name, param_count, param_names, body, language)`.
    if let Ok(row) = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA_V5)
        && let [
            ast::Value::Text(name),
            ast::Value::Text(count),
            ast::Value::Text(names),
            ast::Value::Text(body),
            ast::Value::Text(language),
        ] = row.as_slice()
    {
        return Ok(DecodedFunction {
            schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
            param_types: Vec::new(),
            name: name.clone(),
            param_count: count.parse::<usize>().unwrap_or(0),
            param_names: decode_param_names(names),
            language: decode_language(language),
            return_type: ColumnType::Text,
            body: body.clone(),
        });
    }
    // Four-column row (no `language`): `(name, param_count, param_names, body)` — an `SQL` function.
    if let Ok(row) = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA_V4)
        && let [
            ast::Value::Text(name),
            ast::Value::Text(count),
            ast::Value::Text(names),
            ast::Value::Text(body),
        ] = row.as_slice()
    {
        return Ok(DecodedFunction {
            schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
            param_types: Vec::new(),
            name: name.clone(),
            param_count: count.parse::<usize>().unwrap_or(0),
            param_names: decode_param_names(names),
            language: ast::FunctionLanguage::Sql,
            return_type: ColumnType::Text,
            body: body.clone(),
        });
    }
    // Legacy three-column row: `(name, param_count, body)` with no parameter names.
    let row = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA_LEGACY)?;
    if let [
        ast::Value::Text(name),
        ast::Value::Text(count),
        ast::Value::Text(body),
    ] = row.as_slice()
    {
        return Ok(DecodedFunction {
            schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
            param_types: Vec::new(),
            name: name.clone(),
            param_count: count.parse::<usize>().unwrap_or(0),
            param_names: Vec::new(),
            language: ast::FunctionLanguage::Sql,
            return_type: ColumnType::Text,
            body: body.clone(),
        });
    }
    Err(Error::MalformedTuple { offset: 0 })
}

/// The key a routine is known by to the owner, grant and comment catalogs and to a trigger.
///
/// It is the bare name in the default schema (the form every routine had before routines had
/// schemas), else `schema.name`.
#[must_use]
pub fn routine_key(schema: &str, name: &str) -> String {
    if schema == nusadb_core::PUBLIC_SCHEMA {
        name.to_owned()
    } else {
        format!("{schema}.{name}")
    }
}

/// The schema and name a [`routine_key`] names.
pub(super) fn split_routine_key(key: &str) -> (&str, &str) {
    key.split_once('.')
        .unwrap_or((nusadb_core::PUBLIC_SCHEMA, key))
}

/// The schemas an unqualified routine name resolves through: `search_path` without any temporary
/// schema, which never holds a routine.
#[must_use]
pub fn routine_search_path(search_path: Vec<String>) -> Vec<String> {
    search_path
        .into_iter()
        .filter(|schema| !schema.starts_with(crate::TEMP_SCHEMA_PREFIX))
        .collect()
}

/// The session's routine search path, read where a statement runs: for a routine an analysis
/// left unresolved (a catalog that does not resolve routines answered it).
pub(super) fn session_routine_path() -> Vec<String> {
    routine_search_path(crate::search_path_schemas(
        super::session_ctx::setting("search_path").as_deref(),
    ))
}

/// Encode a list of parameter types for the catalog: each type name written as its byte length, a
/// colon, and the name.
pub(super) fn encode_param_types(types: &[ColumnType]) -> String {
    let mut out = String::new();
    for ty in types {
        let name = super::ddl::type_name(*ty);
        out.push_str(&name.len().to_string());
        out.push(':');
        out.push_str(&name);
    }
    out
}

/// Decode [`encode_param_types`]. A type that does not read back is untyped (`None`), as is every
/// parameter of a row that predates the column.
pub(super) fn decode_param_types(text: &str) -> Vec<Option<ColumnType>> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some((len, tail)) = rest.split_once(':') {
        let Ok(len) = len.parse::<usize>() else {
            break;
        };
        let Some(name) = tail.get(..len) else {
            break;
        };
        out.push(crate::parser::parse_column_type(name).ok());
        rest = tail.get(len..).unwrap_or_default();
    }
    out
}

/// The routine key of the function a trigger's `EXECUTE FUNCTION` names: `schema.name` as written,
/// or an unqualified name resolved through the session's search path. Calling it needs `USAGE` on
/// its schema and `EXECUTE` on it, as for a direct call.
///
/// # Errors
/// `42883` when no function of the name is found; `42501` when the session may not call it.
pub(super) fn resolve_trigger_function(
    engine: &dyn StorageEngine,
    txn: TxnId,
    target: &str,
) -> Result<String, Error> {
    let found = if let Some((schema, name)) = target.split_once('.') {
        lookup_function_definition_in(engine, txn, schema, name)?
    } else {
        resolve_function_definition(engine, txn, &session_routine_path(), target)?
    };
    let name = target.rsplit('.').next().unwrap_or(target);
    let Some(found) = found else {
        return Err(Error::UnknownFunction(target.to_owned()));
    };
    require_execute(engine, txn, ast::ObjectKind::Function, &found.schema, name)?;
    Ok(routine_key(&found.schema, name))
}

/// [`crate::analyzer`]'s routine-call privilege check, made against the session's role.
///
/// # Errors
/// `42501` when the session may not call the routine.
pub(super) fn require_execute(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ast::ObjectKind,
    schema: &str,
    name: &str,
) -> Result<(), Error> {
    let session =
        crate::rbac::ResolvedSession::resolve(engine, txn, &super::session_ctx::current_user())?;
    if schema != nusadb_core::PUBLIC_SCHEMA
        && !session.has_privilege(
            engine,
            txn,
            ast::ObjectKind::Schema,
            schema,
            ast::Privilege::Usage,
        )?
    {
        return Err(Error::PermissionDenied(format!(
            "permission denied for schema {schema}"
        )));
    }
    let key = routine_key(schema, name);
    if session.has_privilege(engine, txn, kind, &key, ast::Privilege::Execute)? {
        return Ok(());
    }
    Err(Error::PermissionDenied(format!(
        "permission denied for function {name}"
    )))
}

/// Whether `schema` exists; the default schema always does.
pub(super) fn schema_exists(engine: &dyn StorageEngine, schema: &str) -> Result<bool, Error> {
    Ok(schema == nusadb_core::PUBLIC_SCHEMA || engine.lookup_schema(schema)?.is_some())
}

/// `CREATE [OR REPLACE] FUNCTION ...`: persist the definition in its schema. Without `OR REPLACE`,
/// a function of the same name in that schema is an error.
pub(super) fn run_create_function(
    plan: &CreateFunctionPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if !schema_exists(engine, &plan.schema)? {
        return Err(Error::SchemaNotFound {
            name: plan.schema.clone(),
        });
    }
    let key = routine_key(&plan.schema, &plan.name);
    let replacing = lookup_function_definition_in(engine, txn, &plan.schema, &plan.name)?.is_some();
    if replacing {
        if !plan.or_replace {
            return Err(Error::FunctionExists { name: key });
        }
        super::ownership::require(engine, txn, ast::ObjectKind::Function, &key, "replace")?;
    }
    let cat = ensure_function_catalog(engine, txn)?;
    delete_function_row(engine, txn, &plan.schema, &plan.name)?;
    let row = [
        ast::Value::Text(plan.name.clone()),
        ast::Value::Text(plan.param_count.to_string()),
        ast::Value::Text(encode_param_names(&plan.param_names)),
        ast::Value::Text(plan.body.clone()),
        ast::Value::Text(encode_language(plan.language).to_owned()),
        ast::Value::Text(super::ddl::type_name(plan.return_type)),
        ast::Value::Text(plan.schema.clone()),
        ast::Value::Text(encode_param_types(&plan.param_types)),
    ];
    engine.insert(txn, cat, &row::encode(&row, &FUNCTION_CATALOG_SCHEMA)?)?;
    if !replacing {
        super::ownership::record(engine, txn, ast::ObjectKind::Function, &key)?;
    }
    Ok(ExecutionResult::FunctionCreated)
}

/// The text a missing routine is named by: `name(types)` with the types the statement listed (none
/// when it listed none), after the schema when the statement named one.
pub(super) fn routine_display(target: &crate::planner::RoutineTarget) -> String {
    let mut out = target.written_schema.as_ref().map_or_else(
        || target.name.clone(),
        |schema| format!("{schema}.{}", target.name),
    );
    let names: Vec<String> = target
        .arg_types
        .iter()
        .flatten()
        .map(|t| super::ddl::type_name(*t))
        .collect();
    out.push('(');
    out.push_str(&names.join(", "));
    out.push(')');
    out
}

/// Whether the input parameter types a `DROP` (or `GRANT`) lists match what is recorded. A routine
/// recorded without types (made by an earlier release) matches any list of its arity.
pub(super) fn arg_types_match(
    listed: Option<&[ColumnType]>,
    recorded: &[Option<ColumnType>],
) -> bool {
    let Some(listed) = listed else {
        return true;
    };
    if listed.len() != recorded.len() {
        return false;
    }
    listed.iter().zip(recorded).all(|(want, have)| {
        have.is_none_or(|have| super::ddl::type_name(have) == super::ddl::type_name(*want))
    })
}

/// `DROP FUNCTION [IF EXISTS] name [(types)] [, ...]`.
pub(super) fn run_drop_function(
    plan: &DropFunctionPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    for target in &plan.routines {
        let found = match (&target.schema, &target.written_schema) {
            (Some(schema), _) => all_functions(engine, txn)?
                .into_iter()
                .find(|f| f.schema == *schema && f.name == target.name),
            (None, Some(_)) => None,
            (None, None) => {
                resolve_function_definition(engine, txn, &session_routine_path(), &target.name)?
                    .and_then(|def| {
                        all_functions(engine, txn)
                            .ok()?
                            .into_iter()
                            .find(|f| f.schema == def.schema && f.name == target.name)
                    })
            },
        };
        let Some(found) = found.filter(|f| {
            arg_types_match(
                target.arg_types.as_deref(),
                &input_types(f.param_count, &f.param_types),
            )
        }) else {
            if let Some(schema) = &target.written_schema
                && !schema_exists(engine, schema)?
            {
                if plan.if_exists {
                    crate::notice::skipped_missing(&format!("schema \"{schema}\""));
                    continue;
                }
                return Err(Error::SchemaNotFound {
                    name: schema.clone(),
                });
            }
            if plan.if_exists {
                crate::notice::skipped_missing(&format!("function {}", routine_display(target)));
                continue;
            }
            return Err(Error::FunctionNotFound {
                name: routine_display(target),
            });
        };
        let key = routine_key(&found.schema, &found.name);
        super::ownership::require(engine, txn, ast::ObjectKind::Function, &key, "drop")?;
        refuse_if_called(engine, txn, &found.schema, &found.name)?;
        delete_function_row(engine, txn, &found.schema, &found.name)?;
        super::comment::forget(engine, txn, &super::comment::function_key(&key))?;
        super::ownership::forget(engine, txn, ast::ObjectKind::Function, &key)?;
    }
    Ok(ExecutionResult::FunctionDropped)
}

/// One catalog of stored definitions [`refuse_if_called`] reads: what the definition is, the catalog,
/// its accepted row widths, the columns holding SQL text, and the column naming the definition.
type DefinitionScan = (
    &'static str,
    &'static str,
    &'static [usize],
    &'static [usize],
    usize,
);

/// Refuse to drop the function `name` of `schema` while a stored definition calls it: a view, a
/// materialized view, a row-level security policy, a trigger or a column default. Its text is read
/// for a call of the name, unqualified or qualified with `schema`; another function made under the
/// name later must not take its place in a definition made over this one. `CASCADE` does not drop
/// the dependents: drop them first.
///
/// # Errors
/// `2BP01` naming the first dependent found.
pub(super) fn refuse_if_called(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<(), Error> {
    let scans: [DefinitionScan; 5] = [
        ("view", super::VIEW_CATALOG, &[2], &[1], 0),
        (
            "materialized view",
            super::MATVIEW_CATALOG,
            &[3, 2],
            &[1],
            0,
        ),
        ("policy", super::POLICY_CATALOG, &[8, 7], &[4, 5], 1),
        (
            "trigger",
            super::trigger::TRIGGER_CATALOG,
            &[9, 8, 7],
            &[5, 6],
            0,
        ),
        (
            "column default of table",
            super::coldefault::DEFAULT_CATALOG,
            &[3],
            &[2],
            0,
        ),
    ];
    for (kind, catalog, widths, texts, label) in scans {
        for row in super::ddl::scan_text_catalog(engine, txn, catalog, widths)? {
            let calls = texts
                .iter()
                .filter_map(|&i| row.get(i))
                .any(|text| text_calls(text, schema, name));
            if calls {
                let what = row.get(label).cloned().unwrap_or_default();
                return Err(Error::DependentObjects(format!(
                    "cannot drop function {name} because other objects depend on it: {kind} \
                     {what} calls it"
                )));
            }
        }
    }
    Ok(())
}

/// Whether `text` holds a call of `name` (case-insensitive), unqualified or qualified with
/// `schema`. A name inside a string reads as a call too, which only refuses a drop more often.
fn text_calls(text: &str, schema: &str, name: &str) -> bool {
    let lower = text.to_lowercase();
    let bytes = lower.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'"';
    let mut from = 0;
    while let Some(at) = lower.get(from..).and_then(|rest| rest.find(name)) {
        let start = from + at;
        let end = start + name.len();
        from = end;
        let after = lower.get(end..).unwrap_or_default().trim_start();
        if !after.starts_with('(') || bytes.get(end).is_some_and(|b| ident(*b)) {
            continue;
        }
        match start.checked_sub(1).and_then(|i| bytes.get(i)) {
            Some(b'.') => {
                let qualifier = lower.get(..start - 1).unwrap_or_default();
                let qualifier = qualifier.trim_end_matches('"');
                if qualifier.ends_with(schema) {
                    return true;
                }
            },
            Some(b) if ident(*b) => {},
            _ => return true,
        }
    }
    false
}

/// The types recorded for a routine's `count` parameters: what the row holds, or untyped.
fn input_types(count: usize, recorded: &[Option<ColumnType>]) -> Vec<Option<ColumnType>> {
    if recorded.len() == count {
        recorded.to_vec()
    } else {
        vec![None; count]
    }
}

impl DecodedFunction {
    fn into_def(self) -> FunctionDef {
        FunctionDef {
            param_types: input_types(self.param_count, &self.param_types),
            schema: self.schema,
            param_count: self.param_count,
            param_names: self.param_names,
            language: self.language,
            return_type: self.return_type,
            body: self.body,
        }
    }
}

/// The definition of function `key` (a [`routine_key`]) under `txn`'s snapshot.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn lookup_function_definition(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<FunctionDef>, Error> {
    let (schema, name) = split_routine_key(key);
    lookup_function_definition_in(engine, txn, schema, name)
}

/// The definition of function `name` in `schema` under `txn`'s snapshot.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn lookup_function_definition_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<Option<FunctionDef>, Error> {
    Ok(all_functions(engine, txn)?
        .into_iter()
        .find(|f| f.schema == schema && f.name == name)
        .map(DecodedFunction::into_def))
}

/// The definition of function `name` resolved through `search_path`: the one in the first schema
/// of the path that holds a function of the name.
///
/// # Errors
/// Propagates storage/decode errors.
pub fn resolve_function_definition(
    engine: &dyn StorageEngine,
    txn: TxnId,
    search_path: &[String],
    name: &str,
) -> Result<Option<FunctionDef>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(None);
    };
    let mut best: Option<(usize, DecodedFunction)> = None;
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let f = decode_function_row(&bytes)?;
        if f.name != name {
            continue;
        }
        if let Some(rank) = search_path.iter().position(|s| *s == f.schema)
            && best.as_ref().is_none_or(|(r, _)| rank < *r)
        {
            best = Some((rank, f));
        }
    }
    Ok(best.map(|(_, f)| f.into_def()))
}

/// Look up the function catalog, creating it (lazily) if it does not exist yet.
fn ensure_function_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? {
        return Ok(schema.id);
    }
    let columns = [
        "name",
        "param_count",
        "param_names",
        "body",
        "language",
        "return_type",
        "schema",
        "param_types",
    ]
    .into_iter()
    .map(|name| ColumnDef {
        name: name.to_owned(),
        ty: ColumnType::Text,
        nullable: false,
    })
    .collect();
    let def = TableDef {
        schema: "public".to_owned(),
        name: FUNCTION_CATALOG.to_owned(),
        columns,
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// Remove the function `name` of `schema`, returning whether one was deleted.
pub(super) fn delete_function_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let f = decode_function_row(&bytes)?;
        if f.schema == schema && f.name == name {
            victims.push(tid);
        }
    }
    let deleted = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> ast::Value {
        ast::Value::Text(s.to_owned())
    }

    /// A row written by any prior catalog shape still decodes, with the columns that shape lacked
    /// taking their documented defaults. This pins the on-disk backward-compat contract so a future
    /// schema change cannot silently break loading old function definitions.
    #[test]
    fn decode_function_row_accepts_every_historical_shape() {
        // Current eight-column shape: a schema and the parameters' types.
        let eight = row::encode(
            &[
                text("f8"),
                text("2"),
                text("a,b"),
                text("SELECT $1 + $2"),
                text("sql"),
                text("INT"),
                text("app"),
                text(&encode_param_types(&[ColumnType::Int, ColumnType::Text])),
            ],
            &FUNCTION_CATALOG_SCHEMA,
        )
        .expect("encode eight-column row");
        let d = decode_function_row(&eight).expect("decode eight-column row");
        assert_eq!((d.schema.as_str(), d.name.as_str()), ("app", "f8"));
        assert_eq!(
            d.param_types,
            vec![Some(ColumnType::Int), Some(ColumnType::Text)]
        );

        // Six-column shape (no schema, no types): the default schema, untyped parameters.
        let six = row::encode(
            &[
                text("f6"),
                text("2"),
                text("a,b"),
                text("SELECT $1 + $2"),
                text("nusascript"),
                text("BIGINT"),
            ],
            &FUNCTION_CATALOG_SCHEMA_V6,
        )
        .expect("encode six-column row");
        let d = decode_function_row(&six).expect("decode six-column row");
        assert_eq!(d.schema, "public");
        assert!(d.param_types.is_empty());
        assert_eq!(d.name, "f6");
        assert_eq!(d.param_count, 2);
        assert_eq!(d.param_names, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(d.language, ast::FunctionLanguage::NusaScript);
        assert_eq!(d.return_type, ColumnType::BigInt);
        assert_eq!(d.body, "SELECT $1 + $2");

        // Five-column shape (no `return_type`): defaults to TEXT, language preserved.
        let five = row::encode(
            &[
                text("f5"),
                text("1"),
                text("x"),
                text("SELECT $1"),
                text("nusascript"),
            ],
            &FUNCTION_CATALOG_SCHEMA_V5,
        )
        .expect("encode five-column row");
        let d = decode_function_row(&five).expect("decode five-column row");
        assert_eq!(d.name, "f5");
        assert_eq!(d.language, ast::FunctionLanguage::NusaScript);
        assert_eq!(d.return_type, ColumnType::Text);

        // Four-column shape (no `language`): an SQL function, return type TEXT.
        let four = row::encode(
            &[text("f4"), text("1"), text("x"), text("SELECT $1")],
            &FUNCTION_CATALOG_SCHEMA_V4,
        )
        .expect("encode four-column row");
        let d = decode_function_row(&four).expect("decode four-column row");
        assert_eq!(d.name, "f4");
        assert_eq!(d.param_names, vec!["x".to_owned()]);
        assert_eq!(d.language, ast::FunctionLanguage::Sql);
        assert_eq!(d.return_type, ColumnType::Text);

        // Legacy three-column shape (no `param_names`): positional-only, SQL, TEXT.
        let three = row::encode(
            &[text("f3"), text("1"), text("SELECT $1")],
            &FUNCTION_CATALOG_SCHEMA_LEGACY,
        )
        .expect("encode three-column row");
        let d = decode_function_row(&three).expect("decode three-column row");
        assert_eq!(d.name, "f3");
        assert_eq!(d.param_count, 1);
        assert!(d.param_names.is_empty());
        assert_eq!(d.language, ast::FunctionLanguage::Sql);
        assert_eq!(d.return_type, ColumnType::Text);
        assert_eq!(d.body, "SELECT $1");
    }
}
