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
    let name = target.written_schema.as_ref().map_or_else(
        || target.name.clone(),
        |schema| format!("{schema}.{}", target.name),
    );
    signature_display(&name, target.all_types.as_deref())
}

/// `name(types)`: the types an argument list wrote, each without a length it was written without.
pub fn signature_display(name: &str, listed: Option<&[ColumnType]>) -> String {
    let names: Vec<String> = listed
        .unwrap_or_default()
        .iter()
        .map(|ty| match ty {
            ColumnType::VarChar(0) => "VARCHAR".to_owned(),
            ColumnType::Char(0) => "CHAR".to_owned(),
            ColumnType::Vector(0) => "VECTOR".to_owned(),
            other => super::ddl::type_name(*other),
        })
        .collect();
    format!("{name}({})", names.join(", "))
}

/// The argument list a statement wrote after a routine's name (see [`crate::ast::RoutineRef`]).
#[derive(Debug, Clone, Copy)]
pub struct ListedSignature<'a> {
    /// The input parameters' types, or `None` when no list is written.
    pub inputs: Option<&'a [ColumnType]>,
    /// Every listed type, `OUT` entries too.
    pub all: Option<&'a [ColumnType]>,
    /// Whether an entry is written `OUT`.
    pub out_written: bool,
}

impl<'a> ListedSignature<'a> {
    /// The list a `DROP` names a routine with.
    pub fn of_target(target: &'a crate::planner::RoutineTarget) -> Self {
        Self {
            inputs: target.arg_types.as_deref(),
            all: target.all_types.as_deref(),
            out_written: target.out_written,
        }
    }

    /// The list a statement names a routine with.
    pub fn of_ref(routine: &'a ast::RoutineRef) -> Self {
        Self {
            inputs: routine.arg_types.as_deref(),
            all: routine.all_types.as_deref(),
            out_written: routine.out_written,
        }
    }

    /// Whether the list names a routine whose input parameters have the types `inputs` and, for a
    /// procedure, whose parameters (`OUT` ones too, in order) have the types `params`: no list
    /// names any routine of the name; a function's list names its input parameters; a procedure's
    /// names its input parameters (unless an entry is written `OUT`) or every parameter.
    pub fn matches(
        &self,
        inputs: &[Option<ColumnType>],
        params: Option<&[Option<ColumnType>]>,
    ) -> bool {
        let Some(listed) = self.inputs else {
            return true;
        };
        params.map_or_else(
            || types_match(listed, inputs),
            |params| {
                (!self.out_written && types_match(listed, inputs))
                    || self.all.is_some_and(|all| types_match(all, params))
            },
        )
    }
}

/// Whether listed types name the recorded parameter types, one for one. A parameter recorded
/// without a type (made by an earlier release) matches any listed type.
fn types_match(listed: &[ColumnType], recorded: &[Option<ColumnType>]) -> bool {
    listed.len() == recorded.len()
        && listed
            .iter()
            .zip(recorded)
            .all(|(want, have)| have.is_none_or(|have| same_signature_type(*want, have)))
}

/// Whether the type an argument list names is the type a parameter was declared with. A routine's
/// signature does not hold lengths, precisions or scales, so they are not compared: `varchar` names a
/// `VARCHAR(10)` parameter, `numeric` a `NUMERIC(10,2)` one, `bpchar` or `char` a `CHAR(3)` one. A
/// parameter declared `VARCHAR` or `CHAR` without a length is recorded as `TEXT`, which a listed
/// `varchar` or `char` therefore names too; a listed `text` names `TEXT` only.
fn same_signature_type(listed: ColumnType, declared: ColumnType) -> bool {
    use ColumnType as T;
    match (listed, declared) {
        (T::VarChar(_) | T::Char(_), T::Text)
        | (T::VarChar(_), T::VarChar(_))
        | (T::Char(_), T::Char(_))
        | (T::Numeric { .. }, T::Numeric { .. })
        | (T::Bit(_), T::Bit(_))
        | (T::VarBit(_), T::VarBit(_))
        | (T::Vector(_), T::Vector(_)) => true,
        _ => listed == declared,
    }
}

/// `DROP FUNCTION [IF EXISTS] name [(types)] [, ...]`.
pub(super) fn run_drop_function(
    plan: &DropFunctionPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let mut dropping = Vec::new();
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
            ListedSignature::of_target(target)
                .matches(&input_types(f.param_count, &f.param_types), None)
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
        if !dropping.contains(&(found.schema.clone(), found.name.clone())) {
            dropping.push((found.schema, found.name));
        }
    }
    // Every function the statement names is found before any goes, so a body among them that
    // calls another of them does not hold it.
    let spared = Spared {
        functions: &dropping,
        schema: None,
    };
    for (schema, name) in &dropping {
        refuse_if_called(engine, txn, schema, name, &spared)?;
    }
    for (schema, name) in &dropping {
        let key = routine_key(schema, name);
        delete_function_row(engine, txn, schema, name)?;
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

/// The routines a drop takes away with the function it checks, whose bodies [`refuse_if_called`]
/// does not read: they are gone once the statement commits.
pub(super) struct Spared<'a> {
    /// Functions the same statement drops, as `(schema, name)`.
    pub(super) functions: &'a [(String, String)],
    /// A schema the statement drops with every routine in it.
    pub(super) schema: Option<&'a str>,
}

/// Refuse to drop the function `name` of `schema` while a stored definition calls it: a view, a
/// materialized view, a row-level security policy, a trigger (its `WHEN` condition or its
/// function), a column default or generated column, a table or domain `CHECK`, an index key or
/// predicate, or the body of another function or procedure. Its text is read for a call of the
/// name, bare or quoted, unqualified or qualified with `schema`; another function made under the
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
    spared: &Spared<'_>,
) -> Result<(), Error> {
    let depends = |kind: &str, what: &str| {
        Error::DependentObjects(format!(
            "cannot drop function {name} because other objects depend on it: {kind} {what} \
             calls it"
        ))
    };
    let scans: [DefinitionScan; 6] = [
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
        ("domain", super::DOMAIN_CATALOG, &[2], &[1], 0),
    ];
    for (kind, catalog, widths, texts, label) in scans {
        for row in super::ddl::scan_text_catalog(engine, txn, catalog, widths)? {
            let calls = texts
                .iter()
                .filter_map(|&i| row.get(i))
                .any(|text| text_calls(text, schema, name));
            if calls {
                return Err(depends(kind, &row.get(label).cloned().unwrap_or_default()));
            }
        }
    }
    for (namespace, table) in engine.list_tables_qualified_as_of(txn)? {
        let Some(def) = engine.lookup_table_as_of_in(txn, &namespace, &table)? else {
            continue;
        };
        for c in engine.list_constraints_as_of(txn, def.id)? {
            // The checks the engine derives from a column's declared type are its own, not
            // written by anyone, and call built-in functions only.
            if c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX) {
                continue;
            }
            let text = c.expr.as_deref().map(String::from_utf8_lossy);
            if text.is_some_and(|text| text_calls(&text, schema, name)) {
                return Err(depends(
                    "constraint",
                    &format!("{} of table {table}", c.name),
                ));
            }
        }
        for index in engine.list_indexes_as_of(txn, def.id)? {
            let calls = index
                .key_exprs
                .iter()
                .chain(&index.predicate)
                .any(|text| text_calls(text, schema, name));
            if calls {
                return Err(depends("index", &index.name));
            }
        }
    }
    let spared_schema = |of: &str| spared.schema == Some(of);
    for f in all_functions(engine, txn)? {
        let gone = spared_schema(&f.schema)
            || spared
                .functions
                .iter()
                .any(|(s, n)| *s == f.schema && *n == f.name);
        if !gone && text_calls(&f.body, schema, name) {
            return Err(depends("function", &routine_key(&f.schema, &f.name)));
        }
    }
    for p in super::procedure::all_procedures(engine, txn)? {
        if !spared_schema(&p.schema) && text_calls(&p.body, schema, name) {
            return Err(depends("procedure", &routine_key(&p.schema, &p.name)));
        }
    }
    Ok(())
}

/// A name as [`text_calls`] compares it: each character lowercased on its own and the final form
/// of sigma read as the other, so every spelling a reader could resolve to the name (an unquoted
/// one in any case, or the quoted name itself) compares equal to it. Names that differ only in
/// case compare equal too, which only refuses a drop more often.
fn fold_name(name: &str) -> String {
    name.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == '\u{3c2}' { '\u{3c3}' } else { c })
        .collect()
}

/// A token of stored SQL text as [`text_calls`] reads it.
#[derive(PartialEq)]
enum CallToken {
    /// An identifier, bare or quoted, folded by [`fold_name`].
    Name(String),
    /// A punctuation character.
    Punct(char),
    /// A number, or the `$n` of a parameter.
    Other,
}

/// Split `text` into [`CallToken`]s, skipping white space and comments, and push the content of
/// every string literal (quoted or dollar-quoted) to `strings`: a body or a dynamic statement in a
/// string is read as text of its own.
fn call_tokens(text: &str, strings: &mut Vec<String>) -> Vec<CallToken> {
    let chars: Vec<char> = text.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(c) = at(i) {
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && at(i + 1) == Some('-') {
            while at(i).is_some_and(|c| c != '\n') {
                i += 1;
            }
        } else if c == '/' && at(i + 1) == Some('*') {
            let mut depth = 0usize;
            while at(i).is_some() {
                if at(i) == Some('/') && at(i + 1) == Some('*') {
                    depth += 1;
                    i += 2;
                } else if at(i) == Some('*') && at(i + 1) == Some('/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c == '"' || c == '\'' {
            // A doubled quote stands for itself; an unterminated literal runs to the end.
            let quote = c;
            let mut content = String::new();
            i += 1;
            while let Some(d) = at(i) {
                i += 1;
                if d != quote {
                    content.push(d);
                } else if at(i) == Some(quote) {
                    content.push(quote);
                    i += 1;
                } else {
                    break;
                }
            }
            if quote == '"' {
                out.push(CallToken::Name(fold_name(&content)));
            } else {
                strings.push(content);
                out.push(CallToken::Other);
            }
        } else if c == '$' && at(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            i += 1;
            while at(i).is_some_and(|d| d.is_ascii_digit()) {
                i += 1;
            }
            out.push(CallToken::Other);
        } else if c == '$' {
            // `$tag$ ... $tag$`: the tag is letters, digits and underscores.
            let mut j = i + 1;
            while at(j).is_some_and(|d| d.is_alphanumeric() || d == '_') {
                j += 1;
            }
            if at(j) == Some('$') {
                let tag: String = chars.get(i..=j).unwrap_or_default().iter().collect();
                let rest: String = chars.get(j + 1..).unwrap_or_default().iter().collect();
                let (content, consumed) =
                    rest.find(&tag).map_or((rest.as_str(), rest.len()), |end| {
                        (rest.get(..end).unwrap_or_default(), end + tag.len())
                    });
                strings.push(content.to_owned());
                i = j + 1 + rest.get(..consumed).unwrap_or_default().chars().count();
                out.push(CallToken::Other);
            } else {
                out.push(CallToken::Punct(c));
                i += 1;
            }
        } else if c.is_ascii_digit() {
            while at(i).is_some_and(|d| d.is_ascii_digit()) {
                i += 1;
            }
            out.push(CallToken::Other);
        } else if c.is_alphanumeric() || c == '_' {
            let begin = i;
            while at(i).is_some_and(|d| d.is_alphanumeric() || d == '_' || d == '$') {
                i += 1;
            }
            let word: String = chars.get(begin..i).unwrap_or_default().iter().collect();
            out.push(CallToken::Name(fold_name(&word)));
        } else {
            out.push(CallToken::Punct(c));
            i += 1;
        }
    }
    out
}

/// Whether `text` holds a call of the function `name` of `schema`: the name, bare or quoted, in
/// any case, followed by `(`, unqualified or qualified with `schema`. Comments are skipped, and
/// the text of every string literal is read too, so a call in a quoted body or a dynamic statement
/// counts. Every reading errs towards a call, which only refuses a drop more often.
fn text_calls(text: &str, schema: &str, name: &str) -> bool {
    let name = fold_name(name);
    let schema = fold_name(schema);
    let mut pending = vec![text.to_owned()];
    while let Some(text) = pending.pop() {
        let tokens = call_tokens(&text, &mut pending);
        for (i, token) in tokens.iter().enumerate() {
            if *token != CallToken::Name(name.clone())
                || tokens.get(i + 1) != Some(&CallToken::Punct('('))
            {
                continue;
            }
            let qualifier = match i.checked_sub(1).and_then(|d| tokens.get(d)) {
                Some(CallToken::Punct('.')) => i.checked_sub(2).and_then(|q| tokens.get(q)),
                _ => None,
            };
            match qualifier {
                Some(CallToken::Name(other)) if *other != schema => {},
                _ => return true,
            }
        }
    }
    false
}

#[cfg(test)]
mod text_call_tests {
    use super::text_calls;

    #[test]
    fn a_call_is_found_however_the_name_is_spelled() {
        for text in [
            "hq(v) > 0",
            "\"hq\"(v) > 0",
            "NOT \"hq\"(v)",
            "NOT\"hq\"(v)",
            "SELECT public.\"hq\" (1) AS x",
            "SELECT \"public\".hq(1)",
            "SELECT \"PUBLIC\" . \"HQ\"  (1)",
            "SELECT public . hq (1)",
            "EXECUTE FUNCTION \"HQ\"()",
            "coalesce(HQ (v), 0)",
            "hq/* a comment */(v)",
            "hq -- a comment\n(v)",
            "db.public.hq(1)",
            "SELECT 'it''s', hq(1)",
            "BEGIN EXECUTE 'SELECT hq(1)'; END",
            "BEGIN EXECUTE $q$SELECT \"hq\"(1)$q$; END",
            "SELECT '--', hq(1)",
            "SELECT 1, hq(1) FROM t WHERE v>1AND hq(v) > 0",
        ] {
            assert!(text_calls(text, "public", "hq"), "{text}");
        }
        for text in [
            "xhq(v)",
            "hq_2(v)",
            "other.hq(1)",
            "\"other\".\"hq\"(1)",
            "hq + 1",
            "SELECT hq FROM t",
            "SELECT \"hq\" FROM t",
        ] {
            assert!(!text_calls(text, "public", "hq"), "{text}");
        }
    }

    #[test]
    fn a_quoted_name_matches_in_any_case_and_with_quotes_inside() {
        assert!(text_calls("\"MixQ\"(v)", "public", "MixQ"));
        assert!(text_calls("mixq(v)", "public", "MixQ"));
        assert!(text_calls("\"h\"\"q\"(v)", "public", "h\"q"));
        assert!(text_calls("\"a b\" (v)", "public", "a b"));
        assert!(text_calls("sq.\"Σ\"(v)", "SQ", "σ"));
        assert!(text_calls("SQ.ΑΣ(v)", "sq", "ας"));
    }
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
mod signature_tests {
    use super::{ColumnType as T, ListedSignature, same_signature_type};

    #[test]
    fn a_signature_type_is_compared_without_its_modifiers() {
        let numeric = |precision, scale| T::Numeric { precision, scale };
        for (listed, declared) in [
            (T::VarChar(0), T::VarChar(10)),
            (T::VarChar(3), T::VarChar(10)),
            (T::VarChar(0), T::Text),
            (T::Char(0), T::Char(3)),
            (T::Char(7), T::Char(3)),
            (T::Char(0), T::Text),
            (numeric(0, 0), numeric(10, 2)),
            (numeric(5, 1), numeric(0, 0)),
            (T::Bit(1), T::Bit(4)),
            (T::VarBit(None), T::VarBit(Some(6))),
            (T::Vector(0), T::Vector(3)),
            (T::Text, T::Text),
            (T::Int, T::Int),
        ] {
            assert!(
                same_signature_type(listed, declared),
                "{listed:?} {declared:?}"
            );
        }
        for (listed, declared) in [
            (T::Text, T::VarChar(10)),
            (T::Text, T::Char(3)),
            (T::VarChar(0), T::Char(3)),
            (T::Char(0), T::VarChar(3)),
            (T::Int, T::BigInt),
            (T::Float, numeric(10, 2)),
            (T::Bit(4), T::VarBit(Some(4))),
        ] {
            assert!(
                !same_signature_type(listed, declared),
                "{listed:?} {declared:?}"
            );
        }
    }

    #[test]
    fn a_list_names_the_inputs_or_for_a_procedure_every_parameter() {
        let listed = |inputs: &'static [T], all: &'static [T], out_written| ListedSignature {
            inputs: Some(inputs),
            all: Some(all),
            out_written,
        };
        let (int, text) = (Some(T::Int), Some(T::Text));
        // `p(a INT, OUT b INT, OUT c TEXT)`.
        let inputs = [int];
        let params = [int, int, text];
        assert!(listed(&[T::Int], &[T::Int], false).matches(&inputs, Some(&params)));
        assert!(
            listed(
                &[T::Int, T::Int, T::Text],
                &[T::Int, T::Int, T::Text],
                false
            )
            .matches(&inputs, Some(&params))
        );
        assert!(
            listed(&[T::Int], &[T::Int, T::Int, T::Text], true).matches(&inputs, Some(&params))
        );
        assert!(
            !listed(&[T::Int, T::Int], &[T::Int, T::Int], false).matches(&inputs, Some(&params))
        );
        assert!(!listed(&[T::Int], &[T::Int, T::Int], true).matches(&inputs, Some(&params)));
        // A function's list names its inputs only, whatever it writes `OUT`.
        assert!(listed(&[T::Int], &[T::Int, T::Text], true).matches(&inputs, None));
        assert!(
            !listed(
                &[T::Int, T::Int, T::Text],
                &[T::Int, T::Int, T::Text],
                false
            )
            .matches(&inputs, None)
        );
        // No list names any routine of the name; an untyped parameter takes any type.
        let none = ListedSignature {
            inputs: None,
            all: None,
            out_written: false,
        };
        assert!(none.matches(&inputs, Some(&params)));
        assert!(listed(&[T::Text], &[T::Text], false).matches(&[None], None));
        assert!(!listed(&[T::Text, T::Text], &[T::Text, T::Text], false).matches(&[None], None));
    }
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
