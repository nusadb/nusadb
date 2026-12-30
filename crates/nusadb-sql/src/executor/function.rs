//! SQL scalar functions — `CREATE`/`DROP FUNCTION` persistence + lookup.
//!
//! A function is persisted in an engine-scoped `nusadb_functions` catalog (`(name, param_count,
//! param_names, body, language, return_type, schema, param_types, attributes)`), mirroring the
//! view/procedure system-table pattern, with no storage-spine change. A SQL function's body is a `SELECT <expr>` that the analyzer inlines at the
//! call site (substituting the call's arguments for the body's `$1..$n` **or** the declared parameter
//! names), so it composes exactly like a built-in; its result type is the inlined body's type. A
//! NusaScript function's `BEGIN … END` body (under `language = "nusascript"`) is run by the
//! interpreter, which yields the value of its `RETURN expr` coerced to the stored `return_type`.
//!
//! The catalog schema grew over time — `param_names` (named-parameter calls), then `language`
//! (SQL vs NusaScript), then `return_type`, then `schema` and `param_types`, then `attributes`,
//! then `names`, so the current row has ten text columns. [`decode_function_row`] decodes the
//! current shape and every older shape (nine without `names`, eight without `attributes`, six
//! without `schema` and `param_types`, five without `return_type`, four without `language`, three
//! without `param_names`), each older column
//! defaulting sensibly (no attributes → `VOLATILE`, not strict; no schema → `public`, no types →
//! untyped parameters, no names → positional-only, no language → `SQL`, no return type → `TEXT`), so
//! the change needs no migration. A release that predates a column reads the leading columns it
//! knows and passes over the rest.
//!
//! A function lives in a schema; `(schema, name)` is unique, so a name carries one function per
//! schema (no overloading by parameter types). An unqualified call resolves through the
//! `search_path` (a temporary schema is never searched for a routine).
//!
//! The `names` column keeps what the body's names resolve through wherever the function is
//! called from ([`crate::analyzer::RoutineNames`]): the schemas of the search path in force when it
//! was made (those that existed), and for a SQL function what the body's unqualified names
//! resolved to then. A row without it (written by an earlier release, or replaced by one) resolves
//! as if made under the default path, `"$user", public`, with the function's owner as `$user`: an
//! earlier release reads the nine columns it knows, and whatever it writes back leaves the record
//! out, which falls back to that path, never to the caller's.

#![allow(clippy::wildcard_imports)]

use super::*;
use crate::FunctionDef;
use crate::planner::{CreateFunctionPlan, DropFunctionPlan};

/// Engine-scoped system catalog of functions: `(name, param_count, param_names, body, language,
/// return_type, schema, param_types, attributes)` text columns, each row followed by the record of
/// [`FUNCTION_CATALOG_SCHEMA`].
// `pub(super)` so the rename guard can scan for bodies that name a column.
pub(super) const FUNCTION_CATALOG: &str = "nusadb_functions";

/// The ten-text-column shape a [`FUNCTION_CATALOG`] row is written in: `(name, param_count,
/// param_names, body, language, return_type, schema, param_types, attributes, names)`. The last,
/// the record of what the body's names resolve through, is not a declared column of the catalog,
/// so a reader of the nine (an earlier release, a `SELECT` of the catalog) passes over it.
const FUNCTION_CATALOG_SCHEMA: [ColumnType; 10] = [ColumnType::Text; 10];

/// The nine-column schema (`…, param_types, attributes`) of rows written before `names` was kept:
/// decoded as a fallback (the body resolves through the default path, see the module docs).
const FUNCTION_CATALOG_SCHEMA_V9: [ColumnType; 9] = [ColumnType::Text; 9];

/// The eight-column schema (`…, schema, param_types`) of rows written before `attributes` was
/// tracked: decoded as a fallback (the function is `VOLATILE` and not strict).
const FUNCTION_CATALOG_SCHEMA_V8: [ColumnType; 8] = [ColumnType::Text; 8];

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

/// The `return_type` text of a function declared `RETURNS trigger`. A release that does not know
/// it reads it as `TEXT`, the placeholder such a function was always stored with.
const TRIGGER_RETURN_TYPE: &str = "TRIGGER";

/// Whether a stored `return_type` text is [`TRIGGER_RETURN_TYPE`].
const fn is_trigger_return(text: &str) -> bool {
    text.eq_ignore_ascii_case(TRIGGER_RETURN_TYPE)
}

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

/// Encode a function's attributes for the catalog's `attributes` column: its volatility, then
/// `strict` when it is strict (`"immutable strict"`, `"volatile"`).
fn encode_attributes(attributes: ast::FunctionAttributes) -> String {
    let volatility = attributes.volatility.word();
    if attributes.strict {
        format!("{volatility} strict")
    } else {
        volatility.to_owned()
    }
}

/// Decode the catalog's `attributes` column. A word it does not know is passed over, so a value a
/// later release writes still reads; no volatility word is `VOLATILE`.
fn decode_attributes(text: &str) -> ast::FunctionAttributes {
    let mut attributes = ast::FunctionAttributes::default();
    for word in text.split_whitespace() {
        match word {
            "immutable" => attributes.volatility = ast::FunctionVolatility::Immutable,
            "stable" => attributes.volatility = ast::FunctionVolatility::Stable,
            "volatile" => attributes.volatility = ast::FunctionVolatility::Volatile,
            "strict" => attributes.strict = true,
            _ => {},
        }
    }
    attributes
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
    pub(super) param_count: usize,
    param_names: Vec<String>,
    pub(super) language: ast::FunctionLanguage,
    pub(super) return_type: ColumnType,
    /// Whether the row records `RETURNS trigger`.
    returns_trigger: bool,
    pub(super) body: String,
    pub(super) attributes: ast::FunctionAttributes,
    /// What the body's names resolve through, as kept with it; `None` for a row without the
    /// record (see the module docs).
    pub(super) record: Option<crate::analyzer::RoutineNames>,
    /// Whether the record is of the complete form, which the database's first open by this release
    /// leaves as it is ([`super::legacy_records`]).
    pub(super) complete: bool,
}

impl DecodedFunction {
    /// The parameter names, in order; empty for a function stored without them.
    pub(super) fn param_names(&self) -> Vec<String> {
        self.param_names.clone()
    }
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

/// A routine's schema, name and body, with its record still as the catalog keeps it, for a scan
/// that reads the record of only the few routines whose text could name what it looks for.
pub(super) struct RoutineSource {
    pub schema: String,
    pub name: String,
    pub body: String,
    pub record: RecordText,
}

/// A routine's record, as text the catalog row holds, or as read from a row of an older shape.
pub(super) enum RecordText {
    /// The text of the record column, not decoded yet.
    Text(String),
    /// What a row of an older shape gave.
    Decoded(Option<Box<crate::analyzer::RoutineNames>>),
}

impl RecordText {
    /// The record, decoded.
    pub(super) fn decode(&self) -> Option<crate::analyzer::RoutineNames> {
        match self {
            Self::Text(text) => crate::analyzer::RoutineNames::decode(text),
            Self::Decoded(record) => record.as_deref().cloned(),
        }
    }
}

/// Every function as a [`RoutineSource`].
///
/// # Errors
/// Propagates storage and decode errors.
pub(super) fn all_function_sources(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<RoutineSource>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if let Ok(mut row) = row::decode(&bytes, &FUNCTION_CATALOG_SCHEMA)
            && row.len() == 10
            && row.iter().all(|v| matches!(v, ast::Value::Text(_)))
        {
            let mut take = |at: usize| match row.get_mut(at) {
                Some(ast::Value::Text(text)) => std::mem::take(text),
                _ => String::new(),
            };
            out.push(RoutineSource {
                name: take(0),
                body: take(3),
                schema: take(6),
                record: RecordText::Text(take(9)),
            });
            continue;
        }
        let f = decode_function_row(&bytes)?;
        out.push(RoutineSource {
            schema: f.schema,
            name: f.name,
            body: f.body,
            record: RecordText::Decoded(f.record.map(Box::new)),
        });
    }
    Ok(out)
}

/// The functions some trigger runs (`EXECUTE FUNCTION`), as `(schema, name)`.
pub(super) fn functions_run_by_triggers(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<HashSet<(String, String)>, Error> {
    Ok(super::trigger::all_triggers(engine, txn)?
        .iter()
        .filter_map(|(_, _, trig)| super::trigger::execute_function_target(&trig.action))
        .map(|key| {
            let (schema, name) = split_routine_key(key);
            (schema.to_owned(), name.to_owned())
        })
        .collect())
}

impl DecodedFunction {
    /// Whether the function is listed as returning `trigger`: it was declared so, or it is a
    /// NusaScript function an earlier release stored with the `TEXT` placeholder that a trigger
    /// runs (`run_by_triggers`) or whose body returns `NEW` or `OLD`.
    pub(super) fn is_trigger_function(&self, run_by_triggers: &HashSet<(String, String)>) -> bool {
        if self.returns_trigger {
            return true;
        }
        if self.language != ast::FunctionLanguage::NusaScript
            || self.return_type != ColumnType::Text
        {
            return false;
        }
        // A body can only return `NEW` or `OLD` if it holds one of the words, so most bodies are
        // passed over without the parse a catalog read would otherwise pay for each of them.
        let mentions_row = |word: &[u8]| {
            self.body
                .as_bytes()
                .windows(word.len())
                .any(|w| w.eq_ignore_ascii_case(word))
        };
        run_by_triggers.contains(&(self.schema.clone(), self.name.clone()))
            || ((mentions_row(b"new") || mentions_row(b"old"))
                && crate::parser::parse_script(&self.body)
                    .is_ok_and(|block| crate::parser::returns_trigger_row(&block)))
    }
}

/// Parse a stored return-type string back to a [`ColumnType`], defaulting to `TEXT` for an absent
/// (fallback-decoded older row) or unrecognisable value — a return type written by this engine via
/// [`super::ddl::type_name`] always parses, so the default only guards older rows and corruption.
fn decode_return_type(text: &str) -> ColumnType {
    crate::parser::parse_column_type(text).unwrap_or(ColumnType::Text)
}

/// The catalog row `bytes` decoded ([`decode_function_row`]) when `wanted` takes its
/// `(schema, name)`, `None` otherwise. A row of the current shape is checked by its name before its
/// record and its types are decoded, which a lookup of one function over every row of the catalog
/// would otherwise pay for at each row.
///
/// # Errors
/// A row of no shape the catalog was ever written in.
fn decode_function_row_if(
    bytes: &[u8],
    wanted: impl Fn(&str, &str) -> bool,
) -> Result<Option<DecodedFunction>, Error> {
    if let Ok(row) = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA)
        && let (Some(ast::Value::Text(name)), Some(ast::Value::Text(schema))) =
            (row.first(), row.get(6))
        && !wanted(schema, name)
    {
        return Ok(None);
    }
    let f = decode_function_row(bytes)?;
    Ok(wanted(&f.schema, &f.name).then_some(f))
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
    // Current ten-column row.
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
            ast::Value::Text(attributes),
            ast::Value::Text(record),
        ] = row.as_slice()
    {
        let (record, complete) = crate::analyzer::RoutineNames::decode_kept(record);
        return Ok(DecodedFunction {
            schema: schema.clone(),
            name: name.clone(),
            param_types: decode_param_types(types),
            param_count: count.parse::<usize>().unwrap_or(0),
            param_names: decode_param_names(names),
            language: decode_language(language),
            return_type: decode_return_type(return_type),
            returns_trigger: is_trigger_return(return_type),
            body: body.clone(),
            attributes: decode_attributes(attributes),
            record,
            complete,
        });
    }
    // Nine-column row (no `names`).
    if let Ok(row) = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA_V9)
        && let [
            ast::Value::Text(name),
            ast::Value::Text(count),
            ast::Value::Text(names),
            ast::Value::Text(body),
            ast::Value::Text(language),
            ast::Value::Text(return_type),
            ast::Value::Text(schema),
            ast::Value::Text(types),
            ast::Value::Text(attributes),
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
            returns_trigger: is_trigger_return(return_type),
            body: body.clone(),
            attributes: decode_attributes(attributes),
            record: None,
            complete: false,
        });
    }
    // Eight-column row (no `attributes`).
    if let Ok(row) = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA_V8)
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
            returns_trigger: is_trigger_return(return_type),
            body: body.clone(),
            attributes: ast::FunctionAttributes::default(),
            record: None,
            complete: false,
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
            returns_trigger: is_trigger_return(return_type),
            body: body.clone(),
            attributes: ast::FunctionAttributes::default(),
            record: None,
            complete: false,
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
            returns_trigger: false,
            body: body.clone(),
            attributes: ast::FunctionAttributes::default(),
            record: None,
            complete: false,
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
            returns_trigger: false,
            body: body.clone(),
            attributes: ast::FunctionAttributes::default(),
            record: None,
            complete: false,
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
            returns_trigger: false,
            body: body.clone(),
            attributes: ast::FunctionAttributes::default(),
            record: None,
            complete: false,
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

thread_local! {
    /// The routine bodies running on this thread, innermost last (see [`running_body`]).
    static RUNNING_BODIES: std::cell::RefCell<Vec<Option<RunningBody>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A running routine body or trigger action, as its statements read it.
#[derive(Debug, Clone)]
pub(super) struct RunningBody {
    /// What its statements resolve their names through.
    pub names: std::sync::Arc<crate::analyzer::RoutineNames>,
    /// The routine or trigger, as an error from one of its statements names it.
    pub label: std::sync::Arc<str>,
    /// The temporary tables this run of a function's body made, which its statements read after
    /// its path.
    pub made: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    /// Whether it runs where its result decides something for another role than the session's
    /// (see [`crate::analyzer::protected_context`]): called from a view, a policy, a materialized
    /// view, a trigger, or a body running so.
    pub protected: bool,
}

impl RunningBody {
    /// Which tables of the session's temporary schema its statements read by a name its record and
    /// its path do not hold. None for a trigger's action, which runs for whoever writes the table.
    /// Any for a routine the session calls itself, as its own statements would. In a protected run,
    /// those its call made, or any when the session runs as its owner or as a superuser (see
    /// [`crate::analyzer::Temporary`]), so that the caller's temporary tables cannot steer it.
    pub(super) fn temporary(&self) -> crate::analyzer::Temporary {
        if matches!(
            self.names.of,
            Some(crate::analyzer::RoutineOf::Trigger { .. })
        ) {
            return crate::analyzer::Temporary::None;
        }
        if !self.protected {
            return crate::analyzer::Temporary::Any;
        }
        crate::analyzer::Temporary::Made(self.made.borrow().clone())
    }

    /// Whether a call made now runs protected: `called` (the call's own mark, from where it was
    /// analyzed), or a protected body is running on this thread.
    pub(super) fn call_is_protected(called: bool) -> bool {
        called || running().is_some_and(|body| body.protected)
    }

    /// Note that `stmt`, one of its statements about to run, makes the temporary table it names.
    /// A `CREATE TEMP TABLE IF NOT EXISTS` of a name the session's temporary schema already holds
    /// (as `catalog` reads it) makes nothing, and the call does not read the table there: its
    /// caller made it or could write it, an earlier call of the routine in the session included.
    pub(super) fn note_made(&self, stmt: &crate::ast::Statement, catalog: &dyn crate::Catalog) {
        let crate::ast::Statement::CreateTable(create) = stmt else {
            return;
        };
        if !create.temporary || create.schema.is_some() {
            return;
        }
        if create.if_not_exists
            && let Some(temp) = catalog.temp_schema()
        {
            match catalog.lookup_table_in(&temp, &create.name) {
                Ok(None) => {},
                Ok(Some(_)) | Err(_) => return,
            }
        }
        let mut made = self.made.borrow_mut();
        if !made.contains(&create.name) {
            made.push(create.name.clone());
        }
    }

    /// Refuse to run it while its record keeps it frozen
    /// ([`crate::analyzer::RoutineNames::frozen_error`]).
    ///
    /// # Errors
    /// The error naming the routine or trigger and why it does not run.
    pub(super) fn refuse_frozen(&self) -> Result<(), Error> {
        self.names.frozen_error(&self.label).map_or(Ok(()), Err)
    }
}

/// Run `work` with [`running`] answering `body`: the routine or trigger action whose statements
/// `work` runs, or `None` for text that resolves through the session, and put back the answer
/// before, also when `work` unwinds. A `DO` block is the text of whatever runs it and leaves the
/// answer as it is.
pub(super) fn running_body<R>(body: Option<RunningBody>, work: impl FnOnce() -> R) -> R {
    /// Takes the entry off again.
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            RUNNING_BODIES.with(|bodies| {
                bodies.borrow_mut().pop();
            });
        }
    }
    RUNNING_BODIES.with(|bodies| bodies.borrow_mut().push(body));
    let _pop = Pop;
    work()
}

/// The routine body whose statements run on this thread now, if they are one's.
pub(super) fn running() -> Option<RunningBody> {
    RUNNING_BODIES.with(|bodies| bodies.borrow().last().cloned().flatten())
}

/// The session's routine search path, read where a statement runs: for a routine an analysis
/// left unresolved (a catalog that does not resolve routines answered it). A statement of a
/// running routine body reads the path the routine keeps instead.
pub(super) fn session_routine_path() -> Vec<String> {
    if let Some(body) = running() {
        return routine_search_path(body.names.path.clone());
    }
    let role = super::session_ctx::current_user();
    routine_search_path(crate::search_path_schemas_for(
        super::session_ctx::setting("search_path").as_deref(),
        || super::eval::with_exec_context(|engine, _| role_schema(engine, &role)).flatten(),
    ))
}

/// The schema `"$user"` in a `search_path` names for `role`: the schema named after the role, when
/// one exists.
#[must_use]
pub fn role_schema(engine: &dyn StorageEngine, role: &str) -> Option<String> {
    engine
        .lookup_schema(role)
        .ok()
        .flatten()
        .map(|_| role.to_owned())
}

/// The schemas the `search_path` value `value` names for `role` (see
/// [`crate::search_path_schemas_for`]).
pub(super) fn search_path_for(
    engine: &dyn StorageEngine,
    value: Option<&str>,
    role: &str,
) -> Vec<String> {
    crate::search_path_schemas_for(value, || role_schema(engine, role))
}

/// The search path of the statement running on this thread, for its role.
pub(super) fn pinned_search_path(engine: &dyn StorageEngine) -> Vec<String> {
    search_path_for(
        engine,
        super::session_ctx::setting("search_path").as_deref(),
        &super::session_ctx::current_user(),
    )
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
    // A qualified target is split where the routine key is: at its first dot.
    let (found, name) = if let Some((schema, name)) = target.split_once('.') {
        (
            lookup_function_definition_in(engine, txn, schema, name)?,
            name,
        )
    } else {
        (
            resolve_function_definition(engine, txn, &session_routine_path(), target)?,
            target,
        )
    };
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
    } else {
        super::ambiguous_keys::refuse_dotted_name("function", Some(&plan.schema), &plan.name)?;
        super::ownership::require_key_free(engine, txn, ast::ObjectKind::Function, &key)?;
    }
    let cat = ensure_function_catalog(engine, txn)?;
    delete_function_row(engine, txn, &plan.schema, &plan.name)?;
    let row = [
        ast::Value::Text(plan.name.clone()),
        ast::Value::Text(plan.param_count.to_string()),
        ast::Value::Text(encode_param_names(&plan.param_names)),
        ast::Value::Text(plan.body.clone()),
        ast::Value::Text(encode_language(plan.language).to_owned()),
        ast::Value::Text(if plan.returns_trigger {
            TRIGGER_RETURN_TYPE.to_owned()
        } else {
            super::ddl::type_name(plan.return_type)
        }),
        ast::Value::Text(plan.schema.clone()),
        ast::Value::Text(encode_param_types(&plan.param_types)),
        ast::Value::Text(encode_attributes(plan.attributes)),
        ast::Value::Text(
            kept_names(
                engine,
                txn,
                &plan.names,
                &super::session_ctx::current_user(),
                &plan.body,
                Some(&format!(
                    "function {}()",
                    crate::analyzer::qualified_display(&plan.schema, &plan.name)
                )),
            )?
            .encode(),
        ),
    ];
    engine.insert(txn, cat, &row::encode(&row, &FUNCTION_CATALOG_SCHEMA)?)?;
    if !replacing {
        super::ownership::record(engine, txn, ast::ObjectKind::Function, &key)?;
    }
    Ok(ExecutionResult::FunctionCreated)
}

/// What a routine made now keeps for its body's names: `names`, with only the schemas of its path
/// that exist, so a schema made later under a name the path held never comes between the body
/// and what it reads, and without any binding to a temporary schema, whose name another session
/// gets later (see [`crate::analyzer::NameBindings::without_temporary`]). `role` is the role whose
/// `"$user"` the path was read for: a schema of its name that another role owns
/// ([`own_schema_trusted`]) is left out of the path, and so is any binding to it. A record that
/// binds a type name outside the default schema raises the data format before it is written
/// ([`super::object_schema::mark_schema_type_names`]). The record notes the owner of each schema
/// it names ([`noted_owners`]), so that a schema dropped and made again by another role is told
/// from it later ([`trusted_names`]); a body whose text does not tokenize is kept
/// [`Frozen::Unreadable`](crate::analyzer::Frozen::Unreadable).
///
/// # Errors
/// Propagates storage errors; `40001` while another transaction raises the data format.
pub(super) fn kept_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    names: &crate::analyzer::RoutineNames,
    role: &str,
    text: &str,
    made: Option<&str>,
) -> Result<crate::analyzer::RoutineNames, Error> {
    let foreign =
        names.path.iter().any(|schema| schema == role) && !own_schema_trusted(engine, txn, role)?;
    let mut path = Vec::with_capacity(names.path.len());
    for schema in &names.path {
        let left_out = schema.starts_with(crate::TEMP_SCHEMA_PREFIX) || (foreign && schema == role);
        if !left_out && schema_exists(engine, schema)? {
            path.push(schema.clone());
        }
    }
    let mut bindings = names.bindings.without_temporary();
    if foreign {
        bindings = bindings.without_schema(role);
    }
    // A record naming a type of another schema than the default one raises the data format first,
    // as a view's or a policy's does.
    if bindings.binds_types_outside_default() {
        super::object_schema::mark_schema_type_names(engine, txn)?;
    }
    let reached = reached_unbound(&names.reads.found, &bindings, |schema| {
        foreign && schema == role
    });
    let mut kept = crate::analyzer::RoutineNames {
        bindings,
        path,
        qualified: names.qualified.clone(),
        reached,
        ..Default::default()
    };
    let (owners, frozen) = noted_owners(engine, txn, &kept, text, &[])?;
    kept.owners = owners;
    kept.frozen = frozen.or_else(|| names.frozen.clone());
    kept.qualified = Vec::new();
    if let Some(label) = made {
        let unbound = names.reads.unbound();
        if !unbound.is_empty() && kept.frozen.is_none() {
            let whose = if label.starts_with("trigger ") {
                "the owner of its table"
            } else {
                "its owner"
            };
            crate::notice::notice(format!(
                "{label} reads {}, not found yet: each call reads one only if {whose}, a \
                 superuser or, for a sequence, the role calling owns it",
                unbound.join(", ")
            ));
        }
    }
    // What it reads is held until the transaction ends, so a drop of it beside this one fails.
    super::drop_deps::hold_what_text_names(engine, txn, text, &kept)?;
    Ok(kept)
}

/// Each object of `found`, what the analysis of a body found it reaching, that `bindings` do not
/// hold, outside a temporary schema and the schemas `left_out` says: the objects a record keeps as
/// reached ([`crate::analyzer::RoutineNames::reached`]).
pub(super) fn reached_unbound(
    found: &[(crate::analyzer::ReadKind, String, String)],
    bindings: &crate::analyzer::NameBindings,
    left_out: impl Fn(&str) -> bool,
) -> Vec<(crate::analyzer::ReadKind, String, String)> {
    use crate::analyzer::ReadKind;
    found
        .iter()
        .filter(|(kind, schema, name)| {
            let bound = match kind {
                ReadKind::Relation => bindings.relation_schema(name),
                ReadKind::Sequence => bindings.sequence_schema(name),
                ReadKind::Function => bindings.function_schema(name),
                ReadKind::Type => bindings.type_schema(name),
                ReadKind::Procedure => None,
            };
            !schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
                && crate::analyzer::distrusted_schema(schema).is_none()
                && !left_out(schema)
                && bound != Some(schema.as_str())
        })
        .cloned()
        .collect()
}

/// Each schema a record names with the owner it notes for it.
type NotedOwners = Vec<(String, String)>;

/// The owners a record notes for the schemas it names: those of `names`' path and bindings, those
/// the analysis of the body found it naming qualified ([`RoutineNames::qualified`]), and every
/// name `text` writes before a dot ([`crate::parser::text_qualifiers`]). A schema that exists is
/// noted with its owner now, or the owner `noted` already holds for it; one that does not with
/// [`ABSENT_OWNER`](crate::analyzer::ABSENT_OWNER). A temporary schema is never noted. Text that
/// does not tokenize notes what the record names and freezes the routine
/// ([`Frozen::Unreadable`](crate::analyzer::Frozen::Unreadable)), as what it reads is not known.
///
/// [`RoutineNames::qualified`]: crate::analyzer::RoutineNames::qualified
///
/// # Errors
/// Propagates storage errors.
pub(super) fn noted_owners(
    engine: &dyn StorageEngine,
    txn: TxnId,
    names: &crate::analyzer::RoutineNames,
    text: &str,
    noted: &[(String, String)],
) -> Result<(NotedOwners, Option<crate::analyzer::Frozen>), Error> {
    let mut schemas = names.schemas();
    let written = crate::parser::text_qualifiers(text);
    for schema in names.qualified.iter().chain(written.iter().flatten()) {
        if !schemas.contains(schema) {
            schemas.push(schema.clone());
        }
    }
    schemas.retain(|schema| {
        !schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
            && crate::analyzer::distrusted_schema(schema).is_none()
    });
    let mut present = Vec::with_capacity(schemas.len());
    let mut owners = Vec::with_capacity(schemas.len());
    for schema in schemas {
        if let Some((_, owner)) = noted.iter().find(|(s, _)| *s == schema) {
            owners.push((schema, owner.clone()));
        } else if schema_exists(engine, &schema)? {
            present.push(schema);
        } else {
            owners.push((schema, crate::analyzer::ABSENT_OWNER.to_owned()));
        }
    }
    let objects: Vec<(ast::ObjectKind, String)> = present
        .iter()
        .map(|schema| (ast::ObjectKind::Schema, schema.clone()))
        .collect();
    let holders = crate::rbac::decided_owners(engine, txn, &objects)?;
    owners.extend(present.into_iter().zip(holders));
    let frozen = written
        .is_none()
        .then_some(crate::analyzer::Frozen::Unreadable);
    Ok((owners, frozen))
}

/// `names`, the record of a routine or trigger whose owner is `owner` (the owner of the trigger's
/// table, for a trigger), with every schema it names that is not the one it was made over shut off
/// ([`crate::analyzer::RoutineNames::distrust`]): a schema now owned by a role that is neither
/// `owner`, a superuser nor the role the record noted as its owner when it was made. Such a schema
/// was dropped and made again under the name by another role (or given away to one), so what is in
/// it never answers the body; a call that needs it fails instead. The schemas judged are those the
/// record names ([`crate::analyzer::RoutineNames::schemas`]): a record notes every schema its text
/// names. A schema the record noted as absent ([`crate::analyzer::ABSENT_OWNER`]) or noted no
/// owner for (a record kept before owners were) is trusted only when `owner` or a superuser owns
/// it.
///
/// # Errors
/// Propagates storage errors: a schema whose owner cannot be read is never trusted.
pub(super) fn trusted_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    mut names: crate::analyzer::RoutineNames,
    of: crate::analyzer::RoutineOf,
) -> Result<crate::analyzer::RoutineNames, Error> {
    let (owner_kind, owner_schema, owner_name) = of.owner_object();
    let owner = (
        owner_kind,
        match owner_kind {
            ast::ObjectKind::Table => format!("{owner_schema}.{owner_name}"),
            _ => routine_key(owner_schema, owner_name),
        },
    );
    names.of = Some(of);
    let mut schemas = Vec::new();
    for schema in names.schemas() {
        if schema != nusadb_core::PUBLIC_SCHEMA
            && !schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
            && crate::analyzer::distrusted_schema(&schema).is_none()
            && engine.lookup_schema(&schema)?.is_some()
        {
            schemas.push(schema);
        }
    }
    if schemas.is_empty() {
        return Ok(names);
    }
    let mut objects: Vec<(ast::ObjectKind, String)> = schemas
        .iter()
        .map(|schema| (ast::ObjectKind::Schema, schema.clone()))
        .collect();
    objects.push(owner);
    let mut holders = crate::rbac::decided_owners(engine, txn, &objects)?;
    let owner = holders.pop().unwrap_or_default();
    let mut superusers: Vec<(String, bool)> = Vec::new();
    let mut distrusted = Vec::new();
    for (schema, holder) in schemas.into_iter().zip(holders) {
        let noted = names
            .noted_owner(&schema)
            .filter(|noted| *noted != crate::analyzer::ABSENT_OWNER);
        if holder == owner || noted == Some(holder.as_str()) {
            continue;
        }
        let known = superusers
            .iter()
            .find(|(role, _)| *role == holder)
            .map(|(_, superuser)| *superuser);
        let superuser = if let Some(superuser) = known {
            superuser
        } else {
            let superuser = holder == crate::BOOTSTRAP_SUPERUSER
                || crate::rbac::lookup_role(engine, txn, &holder)?.is_some_and(|r| r.superuser);
            superusers.push((holder.clone(), superuser));
            superuser
        };
        if !superuser {
            distrusted.push(schema);
        }
    }
    Ok(names.distrust(distrusted))
}

/// Whether the schema named after `role` is one a routine of `role` may resolve its names
/// through by `"$user"`: one `role` owns, or a superuser does. A role with `CREATEDB` may make a
/// schema of any free name, so a schema called after another role is not that role's by its name.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn own_schema_trusted(
    engine: &dyn StorageEngine,
    txn: TxnId,
    role: &str,
) -> Result<bool, Error> {
    let holder = crate::rbac::object_owner(engine, txn, ast::ObjectKind::Schema, role)?;
    Ok(holder == role
        || holder == crate::BOOTSTRAP_SUPERUSER
        || crate::rbac::lookup_role(engine, txn, &holder)?.is_some_and(|r| r.superuser))
}

/// What a routine or trigger action an earlier release made resolves its names through while it
/// has no record: nothing, as every call is refused
/// ([`Frozen::Unchecked`](crate::analyzer::Frozen::Unchecked)) until the database's first open by
/// this release as a primary gives it one ([`super::legacy_records`]).
pub(super) fn unchecked_names() -> crate::analyzer::RoutineNames {
    crate::analyzer::RoutineNames {
        frozen: Some(crate::analyzer::Frozen::Unchecked),
        ..Default::default()
    }
}

/// What the body of the routine `name` of `schema` (of `kind`) resolves its names through when it
/// keeps no record of its own (an earlier release made it): the default path, `"$user", public`,
/// with the routine's owner as `$user` (see [`default_names_for`]).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn default_routine_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ast::ObjectKind,
    schema: &str,
    name: &str,
) -> Result<crate::analyzer::RoutineNames, Error> {
    let owner = crate::rbac::object_owner(engine, txn, kind, &routine_key(schema, name))?;
    default_names_for(engine, txn, &owner)
}

/// The record a routine body or a trigger's action that keeps none resolves its names through:
/// the default path, `"$user", public`, read for `owner`. `"$user"` names the schema called after
/// `owner` only when `owner` or a superuser owns it: a schema of that name another role made (one
/// with `CREATEDB` can make a schema of any free name, `nusadb-root` included) is passed over, so
/// it never comes between the body and the default schema.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn default_names_for(
    engine: &dyn StorageEngine,
    txn: TxnId,
    owner: &str,
) -> Result<crate::analyzer::RoutineNames, Error> {
    let own = match role_schema(engine, owner) {
        Some(schema) if own_schema_trusted(engine, txn, owner)? => Some(schema),
        _ => None,
    };
    Ok(crate::analyzer::RoutineNames {
        bindings: crate::analyzer::NameBindings::default(),
        path: routine_search_path(crate::search_path_schemas_for(None, || own.clone())),
        ..Default::default()
    })
}

/// Bind the body of the function `name` of `schema` again, as `ALTER FUNCTION ... OWNER TO` does:
/// its names resolve from now on as they do now, through the path it keeps (for a function an
/// earlier release made, the default path read for its owner, who is the new one by now). A row of
/// a shape older than the nine-column one is left as it is; it keeps resolving through the
/// default path read for its owner.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn rebind_function(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(());
    };
    let mut found = None;
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let f = decode_function_row(&bytes)?;
        if f.schema == schema && f.name == name {
            found = Some((tid, bytes, f));
            break;
        }
    }
    drop(scan);
    let Some((tid, bytes, f)) = found else {
        return Ok(());
    };
    let mut values = declared_columns(&bytes)?;
    let path = match &f.record {
        Some(names) => names.path.clone(),
        None => default_routine_names(engine, txn, ast::ObjectKind::Function, schema, name)?.path,
    };
    let catalog = super::ExecCatalog::new(engine, txn);
    let (bindings, reads) = function_body_names(&f, &path, &catalog);
    let owner = crate::rbac::object_owner(
        engine,
        txn,
        ast::ObjectKind::Function,
        &routine_key(schema, name),
    )?;
    let names = kept_names(
        engine,
        txn,
        &crate::analyzer::RoutineNames {
            bindings,
            path,
            qualified: reads.schemas.clone(),
            reads,
            ..Default::default()
        },
        &owner,
        &f.body,
        None,
    )?;
    values.push(ast::Value::Text(names.encode()));
    engine.delete(txn, cat.id, tid)?;
    engine.insert(
        txn,
        cat.id,
        &row::encode(&values, &FUNCTION_CATALOG_SCHEMA)?,
    )?;
    Ok(())
}

/// Give each function whose record is not complete its record (see [`super::legacy_records`]);
/// returns a line for each one left frozen, and, once this release has noted the database
/// (`revisited`), one for each sequence such a function reads.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn record_legacy_functions(
    engine: &dyn StorageEngine,
    txn: TxnId,
    revisited: bool,
) -> Result<Vec<String>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut pending = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let f = decode_function_row(&bytes)?;
        if !f.complete {
            pending.push((tid, bytes, f));
        }
    }
    drop(scan);
    let catalog = super::ExecCatalog::new(engine, txn);
    let mut frozen = Vec::new();
    let total = pending.len();
    for (done, (tid, bytes, f)) in pending.into_iter().enumerate() {
        super::legacy_records::note_progress("functions", done, total);
        let mut values = declared_columns(&bytes)?;
        let parses = if f.language == ast::FunctionLanguage::Sql && !f.returns_trigger {
            matches!(crate::parse(&f.body), Ok(ast::Statement::Select(_)))
        } else {
            super::legacy_records::script_parses(&f.body)
        };
        let legacy = super::legacy_records::Legacy {
            base: f.record.clone(),
            default_path: default_routine_names(
                engine,
                txn,
                ast::ObjectKind::Function,
                &f.schema,
                &f.name,
            )?
            .path,
            text: &f.body,
            parses,
            label: format!(
                "function {}()",
                crate::analyzer::qualified_display(&f.schema, &f.name)
            ),
            owner: crate::rbac::object_owner(
                engine,
                txn,
                ast::ObjectKind::Function,
                &routine_key(&f.schema, &f.name),
            )?,
            home: Some(&f.schema),
            revisited,
        };
        let (names, line) = super::legacy_records::completed(engine, txn, legacy, |path| {
            Ok(function_body_names(&f, path, &catalog))
        })?;
        frozen.extend(line);
        values.push(ast::Value::Text(names.encode()));
        super::legacy_records::rewrite_row(engine, txn, cat.id, tid, &values, |v| {
            row::encode(v, &FUNCTION_CATALOG_SCHEMA)
        })?;
    }
    Ok(frozen)
}

/// Note `new` instead of `old` as the owner of each schema the record of a function noted `old`
/// for, as `ALTER ROLE old RENAME TO new` leaves the role owning what it owned.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn rename_owner_in_records(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(());
    };
    let mut renamed = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let Ok(row) = row::decode(&bytes, &FUNCTION_CATALOG_SCHEMA)
            && let Some(ast::Value::Text(record)) = row.get(FUNCTION_CATALOG_SCHEMA_V9.len())
            && let Some(record) = super::legacy_records::renamed_owner_record(record, old, new)
        {
            renamed.push((tid, row, record));
        }
    }
    drop(scan);
    for (tid, mut values, record) in renamed {
        values.truncate(FUNCTION_CATALOG_SCHEMA_V9.len());
        values.push(ast::Value::Text(record));
        super::legacy_records::rewrite_row(engine, txn, cat.id, tid, &values, |v| {
            row::encode(v, &FUNCTION_CATALOG_SCHEMA)
        })?;
    }
    Ok(())
}

/// The nine declared columns of the catalog row `bytes`, of whatever shape it was written in: a
/// record it holds is left off, and a column an older row lacks is filled with what reads back as
/// that row read (the empty text, which decodes as the column's default, and `public` for the
/// schema), so the row can be written back with a record.
///
/// # Errors
/// A row of no shape the catalog was ever written in.
fn declared_columns(bytes: &[u8]) -> Result<Vec<ast::Value>, Error> {
    if let Ok(mut row) = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA) {
        row.truncate(FUNCTION_CATALOG_SCHEMA_V9.len());
        return Ok(row);
    }
    let empty = || ast::Value::Text(String::new());
    let mut row = [
        &FUNCTION_CATALOG_SCHEMA_V9[..],
        &FUNCTION_CATALOG_SCHEMA_V8[..],
        &FUNCTION_CATALOG_SCHEMA_V6[..],
        &FUNCTION_CATALOG_SCHEMA_V5[..],
        &FUNCTION_CATALOG_SCHEMA_V4[..],
    ]
    .iter()
    .find_map(|shape| row::decode(bytes, shape).ok());
    if row.is_none() {
        // `(name, param_count, body)`: no parameter names.
        let mut legacy = row::decode(bytes, &FUNCTION_CATALOG_SCHEMA_LEGACY)?;
        legacy.insert(2, empty());
        row = Some(legacy);
    }
    let mut row = row.unwrap_or_default();
    while row.len() < FUNCTION_CATALOG_SCHEMA_V9.len() {
        row.push(if row.len() == 6 {
            ast::Value::Text(nusadb_core::PUBLIC_SCHEMA.to_owned())
        } else {
            empty()
        });
    }
    Ok(row)
}

/// What the body of `f` resolves its unqualified names to through `path`, and what else its
/// analysis finds it naming, as `CREATE FUNCTION` records them.
pub(super) fn function_body_names(
    f: &DecodedFunction,
    path: &[String],
    catalog: &dyn crate::Catalog,
) -> (crate::analyzer::NameBindings, crate::analyzer::BodyReads) {
    if f.language == ast::FunctionLanguage::Sql && !f.returns_trigger {
        crate::analyzer::sql_function_body_bindings(
            &f.name,
            &f.body,
            &f.param_names,
            &input_types(f.param_count, &f.param_types),
            path,
            catalog,
        )
    } else {
        crate::analyzer::script_body_bindings(&f.body, &f.param_names, path, catalog)
    }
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
        if !dropping
            .iter()
            .any(|(s, n, _)| *s == found.schema && *n == found.name)
        {
            let types = input_types(found.param_count, &found.param_types);
            dropping.push((found.schema, found.name, types));
        }
    }
    // A function a stored definition calls is held; the definitions are recorded when they are
    // made. The functions of the list go together, so one calling another holds nothing up.
    let _dropping = super::drop_deps::DroppingFunctions::enter(
        dropping
            .iter()
            .map(|(schema, name, _)| (schema.as_str(), name.as_str())),
    );
    for (schema, name, param_types) in &dropping {
        super::routine_deps::refuse_if_called(engine, txn, schema, name, param_types)?;
        // So is one a routine's body or a trigger's action calls.
        super::drop_deps::refuse_if_named(
            engine,
            txn,
            super::drop_deps::Kind::Function,
            schema,
            name,
            &format!("function {}()", routine_key(schema, name)),
        )?;
    }
    for (schema, name, _) in &dropping {
        let key = routine_key(schema, name);
        delete_function_row(engine, txn, schema, name)?;
        super::comment::forget(engine, txn, &super::comment::function_key(&key))?;
        super::ownership::forget(engine, txn, ast::ObjectKind::Function, &key)?;
    }
    Ok(ExecutionResult::FunctionDropped)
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
    /// The definition, with what its body's names resolve through: the record it keeps, with the
    /// schemas it may not trust shut off ([`trusted_names`]). A function an earlier release made
    /// that has no record yet is [`Frozen::Unchecked`](crate::analyzer::Frozen::Unchecked).
    fn into_def(self, engine: &dyn StorageEngine, txn: TxnId) -> Result<FunctionDef, Error> {
        let names = match self.record {
            Some(names) => {
                let of = crate::analyzer::RoutineOf::Function {
                    schema: self.schema.clone(),
                    name: self.name.clone(),
                };
                trusted_names(engine, txn, names, of)?
            },
            None => unchecked_names(),
        };
        Ok(FunctionDef {
            param_types: input_types(self.param_count, &self.param_types),
            schema: self.schema,
            param_count: self.param_count,
            param_names: self.param_names,
            language: self.language,
            return_type: self.return_type,
            body: self.body,
            attributes: self.attributes,
            names: std::sync::Arc::new(names),
        })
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
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(None);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        if let Some(f) = decode_function_row_if(&bytes, |s, n| s == schema && n == name)? {
            drop(scan);
            return f.into_def(engine, txn).map(Some);
        }
    }
    Ok(None)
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
        let Some(f) = decode_function_row_if(&bytes, |_, n| n == name)? else {
            continue;
        };
        if let Some(rank) = search_path.iter().position(|s| *s == f.schema)
            && best.as_ref().is_none_or(|(r, _)| rank < *r)
        {
            best = Some((rank, f));
        }
    }
    best.map(|(_, f)| f.into_def(engine, txn)).transpose()
}

/// Hold the function `name` of `schema` until `txn` ends: its catalog row is locked shared, so no
/// other transaction drops or replaces it meanwhile. `false` when there is no such function, or a
/// transaction that committed after `txn`'s snapshot dropped it.
///
/// # Errors
/// `40001` when another transaction holds it for a drop or a replacement.
pub(super) fn hold_function(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, FUNCTION_CATALOG)? else {
        return Ok(false);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if decode_function_row_if(&bytes, |s, n| s == schema && n == name)?.is_some() {
            drop(scan);
            let locked = engine.lock_row_current(
                txn,
                cat.id,
                tid,
                nusadb_core::engine::RowLockMode::Shared,
            )?;
            return Ok(!matches!(locked, nusadb_core::engine::LockedRow::Deleted));
        }
    }
    Ok(false)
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
        "attributes",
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
        if decode_function_row_if(&bytes, |s, n| s == schema && n == name)?.is_some() {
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

    fn nine(return_type: &str, language: &str, body: &str) -> Vec<u8> {
        let row = [
            "f",
            "0",
            "",
            body,
            language,
            return_type,
            "public",
            "",
            "volatile",
        ]
        .map(|v| ast::Value::Text(v.to_owned()));
        row::encode(&row, &FUNCTION_CATALOG_SCHEMA_V9).expect("encode")
    }

    #[test]
    fn trigger_return_type_is_kept_and_read_by_earlier_shapes_as_text() {
        let stored = nine(TRIGGER_RETURN_TYPE, "nusascript", "BEGIN RETURN 1; END");
        let d = decode_function_row(&stored).expect("decode");
        assert!(d.returns_trigger);
        assert_eq!(d.return_type, ColumnType::Text);
        assert!(d.is_trigger_function(&HashSet::new()));
    }

    #[test]
    fn text_placeholder_of_an_earlier_release_reads_as_trigger_when_used_as_one() {
        let run_by = HashSet::from([("public".to_owned(), "f".to_owned())]);
        // A body that returns a trigger row.
        let d = decode_function_row(&nine("TEXT", "nusascript", "BEGIN RETURN NEW; END"))
            .expect("decode");
        assert!(!d.returns_trigger);
        assert!(d.is_trigger_function(&HashSet::new()));
        // The row word in any case, inside a branch.
        let body = "BEGIN IF TG_OP = 'DELETE' THEN return old; END IF; RETURN NULL; END";
        let d = decode_function_row(&nine("TEXT", "nusascript", body)).expect("decode");
        assert!(d.is_trigger_function(&HashSet::new()));
        // A body run by a trigger.
        let d = decode_function_row(&nine("TEXT", "nusascript", "BEGIN RETURN 'x'; END"))
            .expect("decode");
        assert!(!d.is_trigger_function(&HashSet::new()));
        assert!(d.is_trigger_function(&run_by));
        // Neither a SQL function nor one of another return type.
        let d = decode_function_row(&nine("TEXT", "sql", "SELECT 'x'")).expect("decode");
        assert!(!d.is_trigger_function(&run_by));
        let d =
            decode_function_row(&nine("INT", "nusascript", "BEGIN RETURN 1; END")).expect("decode");
        assert!(!d.is_trigger_function(&run_by));
    }

    fn text(s: &str) -> ast::Value {
        ast::Value::Text(s.to_owned())
    }

    /// A row written by any prior catalog shape still decodes, with the columns that shape lacked
    /// taking their documented defaults. This pins the on-disk backward-compat contract so a future
    /// schema change cannot silently break loading old function definitions.
    #[test]
    fn decode_function_row_reads_the_declared_attributes() {
        // Nine-column shape: the declared attributes too.
        let nine = row::encode(
            &[
                text("f9"),
                text("1"),
                text("a"),
                text("SELECT $1"),
                text("sql"),
                text("INT"),
                text("public"),
                text(&encode_param_types(&[ColumnType::Int])),
                text("immutable strict"),
            ],
            &FUNCTION_CATALOG_SCHEMA_V9,
        )
        .expect("encode nine-column row");
        let d = decode_function_row(&nine).expect("decode nine-column row");
        assert_eq!(d.name, "f9");
        assert_eq!(
            d.attributes,
            ast::FunctionAttributes {
                volatility: ast::FunctionVolatility::Immutable,
                strict: true,
            }
        );
        // An earlier release reads the leading eight columns of such a row and passes over the
        // rest.
        let old = row::decode(&nine, &FUNCTION_CATALOG_SCHEMA_V8).expect("leading eight columns");
        assert_eq!(old.len(), 8);
        assert_eq!(d.record, None);
        // Current ten-column shape: the routine's record too, which a release that reads nine
        // columns passes over.
        let names = crate::analyzer::RoutineNames {
            bindings: crate::analyzer::NameBindings::default(),
            path: vec!["app".to_owned(), "public".to_owned()],
            ..Default::default()
        };
        let mut values = row::decode(&nine, &FUNCTION_CATALOG_SCHEMA_V9).expect("nine columns");
        values.push(text(&names.encode()));
        let ten = row::encode(&values, &FUNCTION_CATALOG_SCHEMA).expect("encode ten-column row");
        let d = decode_function_row(&ten).expect("decode ten-column row");
        assert_eq!((d.name.as_str(), d.record), ("f9", Some(names)));
        let old = row::decode(&ten, &FUNCTION_CATALOG_SCHEMA_V9).expect("leading nine columns");
        assert_eq!(old.len(), 9);
    }

    #[test]
    fn decode_function_row_accepts_every_historical_shape() {
        // Eight-column shape: a schema and the parameters' types, no attributes (VOLATILE, not
        // strict).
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
            &FUNCTION_CATALOG_SCHEMA_V8,
        )
        .expect("encode eight-column row");
        let d = decode_function_row(&eight).expect("decode eight-column row");
        assert_eq!((d.schema.as_str(), d.name.as_str()), ("app", "f8"));
        assert_eq!(d.attributes, ast::FunctionAttributes::default());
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
