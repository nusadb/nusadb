//! The routines each stored definition calls, recorded as the definition is made.
//!
//! A view, a materialized view, a row-level security policy, a trigger (its `WHEN` condition and
//! its function), a column default or generated column, a table `CHECK`, an index key or partial
//! index predicate and a domain `CHECK` keep SQL text, and the text can call functions. When such a
//! definition is made or replaced, its text is analyzed the way it is analyzed where it is used,
//! and every function the analysis resolves is recorded, by schema, name and parameter types, in
//! the engine-scoped catalog [`CATALOG`]: one row per definition and function it calls. A
//! definition that calls no function has no row. The rows are written in the transaction that
//! makes the definition, so a rolled-back definition leaves none, and each function a row names is
//! held (its catalog row locked shared) until that transaction ends, so a concurrent `DROP
//! FUNCTION` and the definition never both commit.
//!
//! `DROP FUNCTION` reads the catalog: a function a definition calls is not dropped (`2BP01`). A row
//! whose definition is gone (dropped by a statement that does not tidy the catalog, or by an
//! earlier release) holds nothing and is removed then.
//!
//! A function a definition calls by its name alone is the one its creation resolved: a
//! materialized view's body as it is refreshed or kept up to date, and a trigger's `WHEN` as it
//! fires, call the functions recorded for them under the names they were called by, whatever the
//! search path then. A name the record does not hold means the default schema's function, the only
//! kind a definition an earlier release made could call. `CREATE TRIGGER` refuses a `WHEN` that
//! does not analyze, so every call a `WHEN` makes is recorded.
//!
//! A trigger's `WHEN` in a database an earlier release wrote may name a function that does not
//! exist. Its text does not analyze, so what it calls cannot all be told: what the analysis found
//! is recorded, with a row naming no routine ([`UNRESOLVED`]) that marks the definition. It keeps
//! working as before, is analyzed again as the database opens, as its table changes and as any
//! function is created, and the function it names is recorded once it exists.
//!
//! The routine bodies of functions and procedures are text the engine looks names up in when they
//! run, wherever they are called from, so no fixed routine can be recorded for them: they hold
//! nothing, as in the reference.
//!
//! An earlier release writes definitions without recording them. As a database opens, before any
//! session, [`sync_routine_dependencies`] reads every definition and brings the catalog in line:
//! a definition whose text is what its rows were recorded from (each row keeps a digest of it)
//! keeps them; any other is analyzed again, and rows of definitions that are gone are removed.
#![allow(clippy::wildcard_imports)]

use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::analyzer::{RoutineCall, StoredText};
use nusadb_core::engine::{ConstraintKind, Tid};

/// Engine-scoped catalog of the functions stored definitions call (see the module docs).
pub(super) const CATALOG: &str = "nusadb_dependencies";

/// The catalog's columns, in order.
const COLUMNS: [&str; 9] = [
    "kind",
    "schema",
    "relation",
    "name",
    "routine_kind",
    "routine_schema",
    "routine_name",
    "routine_args",
    "source",
];

/// Nine text columns.
const ROW_SCHEMA: [ColumnType; 9] = [ColumnType::Text; 9];

/// The `routine_kind` of a row naming a function.
const FUNCTION: &str = "function";

/// The `routine_kind` of the row that marks a definition whose text does not analyze now: it names
/// no routine (see the module documentation).
const UNRESOLVED: &str = "unresolved";

/// What kind of definition depends on a routine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Kind {
    View,
    MaterializedView,
    Policy,
    Trigger,
    ColumnDefault,
    GeneratedColumn,
    Check,
    Index,
    Domain,
}

impl Kind {
    const ALL: [Self; 9] = [
        Self::View,
        Self::MaterializedView,
        Self::Policy,
        Self::Trigger,
        Self::ColumnDefault,
        Self::GeneratedColumn,
        Self::Check,
        Self::Index,
        Self::Domain,
    ];

    /// The catalog's spelling of the kind.
    const fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::MaterializedView => "materialized view",
            Self::Policy => "policy",
            Self::Trigger => "trigger",
            Self::ColumnDefault => "column default",
            Self::GeneratedColumn => "generated column",
            Self::Check => "check constraint",
            Self::Index => "index",
            Self::Domain => "domain",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    /// Whether the definition belongs to a table (its `relation`).
    const fn on_table(self) -> bool {
        matches!(
            self,
            Self::Policy
                | Self::Trigger
                | Self::ColumnDefault
                | Self::GeneratedColumn
                | Self::Check
                | Self::Index
        )
    }
}

/// A definition that can call routines: its kind, and where it is. A view is named by its view
/// catalog key, a materialized view and a domain by their names; a definition of a table by the
/// table's schema and name and its own name (a column's, for a default or generated column).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct Dependent {
    pub(super) kind: Kind,
    pub(super) schema: String,
    pub(super) relation: String,
    pub(super) name: String,
}

impl Dependent {
    fn on(kind: Kind, schema: &str, relation: &str, name: &str) -> Self {
        Self {
            kind,
            schema: schema.to_owned(),
            relation: relation.to_owned(),
            name: name.to_owned(),
        }
    }

    fn view(key: &str) -> Self {
        Self::on(Kind::View, "", "", key)
    }

    fn matview(name: &str) -> Self {
        Self::on(Kind::MaterializedView, "", "", name)
    }

    fn domain(name: &str) -> Self {
        Self::on(Kind::Domain, "", "", name)
    }

    /// How a message names it.
    fn describe(&self) -> String {
        let table = || crate::analyzer::qualified_display(&self.schema, &self.relation);
        match self.kind {
            Kind::View => format!("view {}", self.name),
            Kind::MaterializedView => format!("materialized view {}", self.name),
            Kind::Policy => format!("policy {} on table {}", self.name, table()),
            Kind::Trigger => format!("trigger {} on table {}", self.name, table()),
            Kind::ColumnDefault => {
                format!(
                    "default value for column {} of table {}",
                    self.name,
                    table()
                )
            },
            Kind::GeneratedColumn => format!("column {} of table {}", self.name, table()),
            Kind::Check => format!("constraint {} on table {}", self.name, table()),
            Kind::Index => format!("index {}", self.name),
            Kind::Domain => format!("type {}", self.name),
        }
    }
}

/// Whether a definition of `kind` is held here under one key that names its schema too (a view
/// under its view catalog key, a materialized view and a domain under their names), while its row
/// keeps the schema and the bare name apart.
const fn keyed(kind: Kind) -> bool {
    matches!(kind, Kind::View | Kind::MaterializedView | Kind::Domain)
}

/// The `(schema, name)` a row keeps for `dependent`: a keyed definition's schema and its name in
/// it, any other's own fields. `attributed` is the object schema record keys are split by.
fn stored_names(
    dependent: &Dependent,
    attributed: &HashMap<(String, String), String>,
) -> (String, String) {
    if !keyed(dependent.kind) || !dependent.schema.is_empty() {
        return (dependent.schema.clone(), dependent.name.clone());
    }
    if dependent.kind == Kind::View {
        return super::ops::split_view_key(attributed, &dependent.name);
    }
    let kind = if dependent.kind == Kind::MaterializedView {
        super::object_schema::MATVIEW
    } else {
        super::object_schema::TYPE
    };
    super::object_schema::default_schema_split(attributed, kind, &dependent.name)
}

/// The definition a row names. A keyed definition is held under its key: the bare name in the
/// default schema, `schema.name` in another. A row an earlier release wrote keeps the key itself
/// in `name` and leaves `schema` empty, and reads the same.
fn stored_dependent(kind: Kind, schema: &str, relation: &str, name: &str) -> Dependent {
    if keyed(kind) && !schema.is_empty() {
        let key = if schema == nusadb_core::PUBLIC_SCHEMA {
            name.to_owned()
        } else {
            format!("{schema}.{name}")
        };
        return Dependent::on(kind, "", relation, &key);
    }
    Dependent::on(kind, schema, relation, name)
}

/// The rows of the catalog's view (`nusadb_dependencies`) from its stored rows, whose columns are
/// `names`: a row an earlier release wrote for a view, a materialized view or a domain, which left
/// `schema` empty and kept the qualified key in `name`, shows the schema and the bare name.
///
/// # Errors
/// Storage errors.
pub(super) fn listed_rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    names: &[String],
    mut rows: Vec<Vec<ast::Value>>,
) -> Result<Vec<Vec<ast::Value>>, Error> {
    let at = |column: &str| names.iter().position(|n| n == column);
    let (Some(kind_at), Some(schema_at), Some(name_at)) = (at("kind"), at("schema"), at("name"))
    else {
        return Ok(rows);
    };
    let attributed = super::object_schema::load(engine, txn)?;
    for row in &mut rows {
        let text = |i: usize| match row.get(i) {
            Some(ast::Value::Text(s)) => s.clone(),
            _ => String::new(),
        };
        let Some(kind) = Kind::parse(&text(kind_at)) else {
            continue;
        };
        if !keyed(kind) || !text(schema_at).is_empty() {
            continue;
        }
        let (schema, name) =
            stored_names(&Dependent::on(kind, "", "", &text(name_at)), &attributed);
        if let Some(slot) = row.get_mut(schema_at) {
            *slot = ast::Value::Text(schema);
        }
        if let Some(slot) = row.get_mut(name_at) {
            *slot = ast::Value::Text(name);
        }
    }
    Ok(rows)
}

/// One catalog row.
struct Row {
    tid: Tid,
    dependent: Dependent,
    routine_kind: String,
    routine_schema: String,
    routine_name: String,
    source: String,
}

impl Row {
    /// Whether the row marks an unresolved definition rather than naming a routine.
    fn marks_unresolved(&self) -> bool {
        self.routine_kind == UNRESOLVED
    }
}

/// The catalog's id, if it exists.
fn catalog_id(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<nusadb_core::TableId>, Error> {
    Ok(engine.lookup_table_as_of(txn, CATALOG)?.map(|t| t.id))
}

/// The catalog's id, creating it if it does not exist yet.
fn ensure(engine: &dyn StorageEngine, txn: TxnId) -> Result<nusadb_core::TableId, Error> {
    if let Some(id) = catalog_id(engine, txn)? {
        return Ok(id);
    }
    let def = TableDef {
        schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
        name: CATALOG.to_owned(),
        columns: COLUMNS
            .iter()
            .map(|name| ColumnDef {
                name: (*name).to_owned(),
                ty: ColumnType::Text,
                nullable: false,
            })
            .collect(),
    };
    super::create_catalog_table(engine, txn, &def)
}

/// Every row of the catalog. A row this build cannot read is passed over: it names nothing this
/// build knows to hold.
fn rows(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    rows_where(engine, txn, Select::All)
}

/// Which rows [`rows_where`] reads: each is told by a few columns before the row is read whole.
#[derive(Clone, Copy)]
enum Select<'a> {
    All,
    /// The rows of the definitions `scope` takes, by kind, schema, relation and name.
    Dependents(&'a dyn Fn(&Dependent) -> bool),
    /// The rows naming the function `.1` of schema `.0`.
    Calling(&'a str, &'a str),
    /// The rows that mark an unresolved definition.
    Unresolved,
}

/// The rows of the catalog [`Select`] takes.
fn rows_where(
    engine: &dyn StorageEngine,
    txn: TxnId,
    select: Select<'_>,
) -> Result<Vec<Row>, Error> {
    let Some(id) = catalog_id(engine, txn)? else {
        return Ok(Vec::new());
    };
    let text = |v: Option<&ast::Value>| match v {
        Some(ast::Value::Text(s)) => s.clone(),
        _ => String::new(),
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let wanted = match select {
            Select::All => true,
            Select::Dependents(scope) => {
                let Ok(cols) = row::decode_projected(&bytes, &ROW_SCHEMA, &[0, 1, 2, 3]) else {
                    continue;
                };
                Kind::parse(&text(cols.first())).is_some_and(|kind| {
                    scope(&stored_dependent(
                        kind,
                        &text(cols.get(1)),
                        &text(cols.get(2)),
                        &text(cols.get(3)),
                    ))
                })
            },
            Select::Calling(schema, name) => {
                let Ok(cols) = row::decode_projected(&bytes, &ROW_SCHEMA, &[5, 6]) else {
                    continue;
                };
                text(cols.first()) == schema && text(cols.get(1)) == name
            },
            Select::Unresolved => {
                let Ok(cols) = row::decode_projected(&bytes, &ROW_SCHEMA, &[4]) else {
                    continue;
                };
                text(cols.first()) == UNRESOLVED
            },
        };
        if !wanted {
            continue;
        }
        let Ok(values) = row::decode(&bytes, &ROW_SCHEMA) else {
            continue;
        };
        let text: Vec<&str> = values
            .iter()
            .map(|v| match v {
                ast::Value::Text(s) => s.as_str(),
                _ => "",
            })
            .collect();
        let [
            kind,
            schema,
            relation,
            name,
            routine_kind,
            routine_schema,
            routine_name,
            _args,
            source,
        ] = text.as_slice()
        else {
            continue;
        };
        let Some(kind) = Kind::parse(kind) else {
            continue;
        };
        out.push(Row {
            tid,
            dependent: stored_dependent(kind, schema, relation, name),
            routine_kind: (*routine_kind).to_owned(),
            routine_schema: (*routine_schema).to_owned(),
            routine_name: (*routine_name).to_owned(),
            source: (*source).to_owned(),
        });
    }
    Ok(out)
}

/// The digest a row keeps of the text it was recorded from: the hex of the first 16 bytes of the
/// text's SHA-256.
pub(super) fn digest(parts: &[&str]) -> String {
    let joined = parts.join("\u{0}");
    let mut out = String::with_capacity(32);
    for byte in super::crypto::sha256(joined.as_bytes()).iter().take(16) {
        for nibble in [byte >> 4, byte & 0xf] {
            out.extend(char::from_digit(u32::from(nibble), 16));
        }
    }
    out
}

/// The text of one definition, and what it is analyzed over.
enum Text {
    View {
        sql: String,
        names: Option<crate::analyzer::NameBindings>,
    },
    Matview {
        sql: String,
        path: Vec<String>,
        bound: Option<matview_tables::Bindings>,
        /// The schema each function the body calls by its name alone is read in: as the view's
        /// creation resolved them, or as recorded since; a name it does not hold means the default
        /// schema's function.
        names: crate::analyzer::NameBindings,
    },
    Policy {
        table: TableSchema,
        using: Option<String>,
        check: Option<String>,
        names: Option<crate::analyzer::NameBindings>,
    },
    Trigger {
        /// The table it fires for; `None` for a view's `INSTEAD OF` trigger, which has no `WHEN`.
        table: Option<TableSchema>,
        when: Option<String>,
        action: String,
        /// How the `WHEN` finds its functions: `None` for a trigger being made, through the search
        /// path of the session making it; else under these names, as it is read when it fires.
        names: Option<crate::analyzer::NameBindings>,
    },
    Default {
        sql: String,
    },
    TableExprs {
        table: TableSchema,
        exprs: Vec<String>,
    },
    Domain {
        base: String,
        checks: Vec<String>,
    },
}

impl Text {
    /// The digest of what the analysis of the text reads.
    fn source(&self) -> String {
        match self {
            Self::View { sql, names } => digest(&[
                sql,
                &names
                    .as_ref()
                    .map_or_else(String::new, crate::analyzer::NameBindings::encode),
                if names.is_some() { "1" } else { "0" },
            ]),
            Self::Matview { sql, path, .. } => digest(&[sql, &path.join(",")]),
            Self::Policy {
                using,
                check,
                names,
                ..
            } => digest(&[
                using.as_deref().unwrap_or_default(),
                check.as_deref().unwrap_or_default(),
                &names
                    .as_ref()
                    .map_or_else(String::new, crate::analyzer::NameBindings::encode),
                if names.is_some() { "1" } else { "0" },
            ]),
            Self::Trigger { when, action, .. } => digest(&[
                when.as_deref().unwrap_or_default(),
                action,
                TRIGGER_RECORD_FORM,
            ]),
            Self::Default { sql } => digest(&[sql]),
            Self::TableExprs { exprs, .. } => {
                let parts: Vec<&str> = exprs.iter().map(String::as_str).collect();
                digest(&parts)
            },
            Self::Domain { base, checks } => {
                let mut parts = vec![base.as_str()];
                parts.extend(checks.iter().map(String::as_str));
                digest(&parts)
            },
        }
    }

    /// The digest the rows of a definition whose text does not analyze carry: what they hold was
    /// found in this text, and is not all it calls.
    fn unresolved_source(&self) -> String {
        digest(&[&self.source(), UNRESOLVED])
    }

    /// The digest rows read from this same text carried before [`TRIGGER_RECORD_FORM`] was part of
    /// a trigger's, if it differs: the text is read again once, its functions bound as those rows
    /// bind them.
    fn earlier_source(&self) -> Option<String> {
        match self {
            Self::Trigger { when, action, .. } => {
                Some(digest(&[when.as_deref().unwrap_or_default(), action]))
            },
            _ => None,
        }
    }

    /// Read the functions a materialized view's body or a trigger's `WHEN` calls by name alone
    /// under `names`, as they are read where they are used. A materialized view keeps the types it
    /// was made with.
    fn reread_under(&mut self, names: crate::analyzer::NameBindings) {
        match self {
            Self::Matview { names: read, .. } => *read = names.with_types_of(read),
            Self::Trigger { names: read, .. } => *read = Some(names),
            _ => {},
        }
    }

    /// The functions the text calls, as the engine resolves them where the text is used. What the
    /// analysis recorded before it failed (a definition reading something an earlier release
    /// dropped) is returned too, with the failure.
    fn calls(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> (Result<(), Error>, Vec<RoutineCall>) {
        // A text whose parse holds no call of a function by name calls none: the analysis
        // resolves a function from such a call only.
        if !self.names_a_function() {
            return (Ok(()), Vec::new());
        }
        // Analyzed for what it calls, never run: as the superuser, so no privilege or policy of
        // the session making the definition changes what the text is found to call.
        session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
            self.calls_as_superuser(engine, txn)
        })
    }

    /// Whether the parse of the text holds a call of a function by name (or the text cannot be
    /// parsed, which the analysis reports): every function the analysis resolves comes from one.
    fn names_a_function(&self) -> bool {
        fn query(sql: &str) -> bool {
            crate::parse(sql).map_or(true, |stmt| format!("{stmt:?}").contains("FunctionCall {"))
        }
        fn expr(sql: &str) -> bool {
            crate::parser::parse_expression(sql)
                .map_or(true, |expr| format!("{expr:?}").contains("FunctionCall {"))
        }
        match self {
            Self::View { sql, .. } | Self::Matview { sql, .. } => query(sql),
            Self::Policy { using, check, .. } => {
                [using, check].into_iter().flatten().any(|e| expr(e))
            },
            Self::Trigger { when, action, .. } => {
                trigger::execute_function_target(action).is_some()
                    || when.as_deref().is_some_and(expr)
            },
            Self::Default { sql } => expr(sql),
            Self::TableExprs { exprs, .. } => exprs.iter().any(|e| expr(e)),
            Self::Domain { checks, .. } => checks.iter().any(|e| expr(e)),
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one arm per kind of definition, each the analysis it is used with"
    )]
    fn calls_as_superuser(
        &self,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> (Result<(), Error>, Vec<RoutineCall>) {
        let session = ExecCatalog::new(engine, txn);
        // An expression names no relation: its functions are found through the search path of the
        // session making the definition (the default one as a database opens), as the reference
        // resolves them when the definition is made.
        let made_under = ExecCatalog::for_stored_definition(
            engine,
            txn,
            crate::BOOTSTRAP_SUPERUSER.to_owned(),
            super::function::session_routine_path(),
        );
        match self {
            Self::View { sql, names } => crate::analyzer::stored_calls(
                StoredText::Query {
                    sql,
                    names: names.clone(),
                },
                &session,
            ),
            Self::Matview {
                sql,
                path,
                bound,
                names,
            } => {
                let catalog = ExecCatalog::for_stored_definition(
                    engine,
                    txn,
                    crate::BOOTSTRAP_SUPERUSER.to_owned(),
                    path.clone(),
                );
                let catalog = match bound {
                    Some(bound) => catalog.reading(bound.clone()),
                    None => catalog,
                };
                crate::analyzer::stored_calls(
                    StoredText::Query {
                        sql,
                        names: Some(names.clone()),
                    },
                    &catalog,
                )
            },
            Self::Policy {
                table,
                using,
                check,
                names,
            } => {
                let mut all = Vec::new();
                for sql in [using, check].into_iter().flatten() {
                    let (outcome, calls) = crate::analyzer::stored_calls(
                        StoredText::Policy {
                            sql,
                            table,
                            names: names.clone(),
                        },
                        &session,
                    );
                    merge(&mut all, calls);
                    if outcome.is_err() {
                        return (outcome, all);
                    }
                }
                (Ok(()), all)
            },
            Self::Trigger {
                table,
                when,
                action,
                names,
            } => {
                let mut all = Vec::new();
                if let Some(key) = trigger::execute_function_target(action)
                    && let Ok(Some(def)) =
                        super::function::lookup_function_definition(engine, txn, key)
                {
                    let (_, name) = super::function::split_routine_key(key);
                    all.push(RoutineCall {
                        schema: def.schema,
                        name: name.to_owned(),
                        param_types: def.param_types,
                        by_name: false,
                    });
                }
                if let (Some(when), Some(table)) = (when, table) {
                    let (outcome, calls) =
                        trigger::when_calls(when, table, names.as_ref(), engine, txn);
                    merge(&mut all, calls);
                    return (outcome, all);
                }
                (Ok(()), all)
            },
            Self::Default { sql } => {
                crate::analyzer::stored_calls(StoredText::Expr { sql }, &made_under)
            },
            Self::TableExprs { table, exprs } => {
                let mut all = Vec::new();
                for sql in exprs {
                    let (outcome, calls) = crate::analyzer::stored_calls(
                        StoredText::TableExpr { sql, table },
                        &made_under,
                    );
                    merge(&mut all, calls);
                    if outcome.is_err() {
                        return (outcome, all);
                    }
                }
                (Ok(()), all)
            },
            Self::Domain { base, checks } => {
                let ty = match crate::parser::parse_column_type(base) {
                    Ok(ty) => ty,
                    Err(e) => return (Err(e), Vec::new()),
                };
                let mut all = Vec::new();
                for sql in checks {
                    let (outcome, calls) = crate::analyzer::stored_calls(
                        StoredText::ValueExpr { sql, ty },
                        &made_under,
                    );
                    merge(&mut all, calls);
                    if outcome.is_err() {
                        return (outcome, all);
                    }
                }
                (Ok(()), all)
            },
        }
    }
}

/// Add `more` to `all`, each routine once.
fn merge(all: &mut Vec<RoutineCall>, more: Vec<RoutineCall>) {
    for call in more {
        if let Some(known) = all
            .iter_mut()
            .find(|c| c.schema == call.schema && c.name == call.name)
        {
            known.by_name |= call.by_name;
        } else {
            all.push(call);
        }
    }
}

/// What a trigger's digest is computed with beyond its text: the rows of a trigger recorded under a
/// digest without it are read again once, so that its `WHEN` is recorded in full.
const TRIGGER_RECORD_FORM: &str = "when analyzed";

/// Replace what is recorded for `dependent` (rows `existing` holds for it, in the catalog's order)
/// with one row per function `calls` names, the ones it calls by name alone first, so that the
/// first row of a name is the function the name means ([`recorded_names`]); and, for a definition
/// whose text did not analyze (`unresolved`), the row that marks it. Each function is held until
/// `txn` ends ([`hold`]). Whether anything changed.
fn write(
    engine: &dyn StorageEngine,
    txn: TxnId,
    dependent: &Dependent,
    source: &str,
    calls: &[RoutineCall],
    unresolved: bool,
    existing: &[&Row],
) -> Result<bool, Error> {
    let calls: Vec<&RoutineCall> = calls
        .iter()
        .filter(|call| call.by_name)
        .chain(calls.iter().filter(|call| !call.by_name))
        .collect();
    let wanted: Vec<(&str, &str, &str)> = calls
        .iter()
        .map(|call| (FUNCTION, call.schema.as_str(), call.name.as_str()))
        .chain(unresolved.then_some((UNRESOLVED, "", "")))
        .collect();
    let unchanged = existing.len() == wanted.len()
        && existing
            .iter()
            .zip(&wanted)
            .all(|(row, &(kind, schema, name))| {
                row.source == source
                    && row.routine_kind == kind
                    && row.routine_schema == schema
                    && row.routine_name == name
            });
    for call in &calls {
        hold(engine, txn, &call.schema, &call.name)?;
    }
    if unchanged {
        return Ok(false);
    }
    if let Some(id) = catalog_id(engine, txn)? {
        for row in existing {
            engine.delete(txn, id, row.tid)?;
        }
    }
    if wanted.is_empty() {
        return Ok(true);
    }
    let id = ensure(engine, txn)?;
    let attributed = if keyed(dependent.kind) {
        super::object_schema::load(engine, txn)?
    } else {
        HashMap::new()
    };
    let (dependent_schema, dependent_name) = stored_names(dependent, &attributed);
    let rows = calls
        .iter()
        .map(|call| {
            let types: Vec<ColumnType> = call.param_types.iter().flatten().copied().collect();
            let args = if types.len() == call.param_types.len() {
                super::function::encode_param_types(&types)
            } else {
                String::new()
            };
            (FUNCTION, call.schema.as_str(), call.name.as_str(), args)
        })
        .chain(unresolved.then(|| (UNRESOLVED, "", "", String::new())));
    for (routine_kind, routine_schema, routine_name, args) in rows {
        let values = [
            dependent.kind.as_str(),
            &dependent_schema,
            &dependent.relation,
            &dependent_name,
            routine_kind,
            routine_schema,
            routine_name,
            &args,
            source,
        ]
        .map(|v| ast::Value::Text(v.to_owned()));
        engine.insert(txn, id, &row::encode(&values, &ROW_SCHEMA)?)?;
    }
    Ok(true)
}

/// Hold the function `name` of `schema` until `txn` ends: lock its catalog row shared, so a
/// transaction dropping it and one making a definition that calls it never both commit.
///
/// # Errors
/// `40001` when another transaction holds it for a drop or a replacement, or dropped it since
/// `txn`'s snapshot.
fn hold(engine: &dyn StorageEngine, txn: TxnId, schema: &str, name: &str) -> Result<(), Error> {
    if super::function::hold_function(engine, txn, schema, name)? {
        return Ok(());
    }
    Err(Error::Coded {
        message: format!(
            "function {} was dropped by a concurrent transaction",
            super::function::routine_key(schema, name)
        ),
        sqlstate: "40001",
    })
}

/// Record what each of `texts` calls, replacing what was recorded for it, and remove what was
/// recorded for the other definitions `scope` covers.
fn record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    texts: Vec<(Dependent, Text)>,
    scope: impl Fn(&Dependent) -> bool,
) -> Result<(), Error> {
    let all = rows_where(engine, txn, Select::Dependents(&scope))?;
    let mut by_dependent: BTreeMap<&Dependent, Vec<&Row>> = BTreeMap::new();
    for row in &all {
        by_dependent.entry(&row.dependent).or_default().push(row);
    }
    let mut seen = Vec::with_capacity(texts.len());
    for (dependent, text) in texts {
        let existing = by_dependent.get(&dependent).cloned().unwrap_or_default();
        reread(engine, txn, &dependent, text, &existing)?;
        seen.push(dependent);
    }
    if let Some(id) = catalog_id(engine, txn)? {
        for (dependent, rows) in by_dependent {
            if !seen.contains(dependent) {
                for row in rows {
                    engine.delete(txn, id, row.tid)?;
                }
            }
        }
    }
    Ok(())
}

/// What [`reread`] did with a definition.
enum Reread {
    /// Its rows were recorded from its text: nothing was read.
    Current,
    /// Its text was analyzed and recorded; whether the rows changed.
    Recorded(bool),
    /// Its text does not analyze: what was found is recorded with the row that marks it.
    Unresolved {
        /// Whether the rows changed.
        changed: bool,
        /// Whether it was not marked before.
        first: bool,
        /// Why it does not analyze.
        why: Error,
    },
}

/// Bring what is recorded for `dependent` (its rows `existing`) in line with its `text`. Rows
/// recorded from this text stay. Otherwise the text is analyzed again, a function it calls by name
/// alone read as where it is used: in the schema the rows recorded from this same text bind the
/// name to (rows of a definition that does not analyze, or of an earlier build), else as the
/// default schema's function, the only kind a definition an earlier release made could call.
fn reread(
    engine: &dyn StorageEngine,
    txn: TxnId,
    dependent: &Dependent,
    mut text: Text,
    existing: &[&Row],
) -> Result<Reread, Error> {
    let source = text.source();
    if !existing.is_empty() && existing.iter().all(|row| row.source == source) {
        return Ok(Reread::Current);
    }
    let unresolved = text.unresolved_source();
    let earlier = text.earlier_source();
    let mut names = crate::analyzer::NameBindings::default();
    for row in existing {
        let same_text = row.source == source
            || row.source == unresolved
            || earlier.as_deref() == Some(row.source.as_str());
        if same_text && !row.marks_unresolved() {
            names.bind_function(&row.routine_name, &row.routine_schema);
        }
    }
    text.reread_under(names);
    let (outcome, calls) = text.calls(engine, txn);
    match outcome {
        Ok(()) => Ok(Reread::Recorded(write(
            engine, txn, dependent, &source, &calls, false, existing,
        )?)),
        Err(why) => {
            let first = !existing.iter().any(|row| row.source == unresolved);
            let changed = write(engine, txn, dependent, &unresolved, &calls, true, existing)?;
            Ok(Reread::Unresolved {
                changed,
                first,
                why,
            })
        },
    }
}

/// Record what the materialized view `name`, which the running statement made, calls: its body
/// read with each function it calls by name alone in the schema its creation found it in
/// (`functions`), whatever the search path of a later read.
///
/// # Errors
/// `40001` when a function the body calls is being dropped by another transaction; storage errors.
pub(super) fn record_made_matview(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    functions: &crate::analyzer::NameBindings,
) -> Result<(), Error> {
    let Some((dependent, mut text)) = matview_text(engine, txn, name)? else {
        return Ok(());
    };
    text.reread_under(functions.clone());
    let (outcome, calls) = text.calls(engine, txn);
    let (source, unresolved) = match outcome {
        Ok(()) => (text.source(), false),
        Err(_) => (text.unresolved_source(), true),
    };
    let rows = rows_where(engine, txn, Select::Dependents(&|d| *d == dependent))?;
    let existing: Vec<&Row> = rows.iter().collect();
    write(
        engine, txn, &dependent, &source, &calls, unresolved, &existing,
    )
    .map(drop)
}

/// A trigger the running statement makes, analyzed before it is stored ([`make_trigger`]).
pub(super) struct MadeTrigger {
    dependent: Dependent,
    source: String,
    calls: Vec<RoutineCall>,
}

/// Analyze the trigger `name` the running statement makes on the relation `relation` of `schema`:
/// its `WHEN` condition, the functions it calls found through the search path of the session
/// making it, as the reference does, and the function it runs (`action`, resolved).
///
/// # Errors
/// What analyzing the `WHEN` condition raises (`42883` for a function that does not exist): the
/// trigger is not made. Storage errors.
pub(super) fn make_trigger(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    relation: &str,
    name: &str,
    when: Option<&str>,
    action: &str,
) -> Result<MadeTrigger, Error> {
    let text = Text::Trigger {
        table: engine.lookup_table_as_of_in(txn, schema, relation)?,
        when: when.map(str::to_owned),
        action: action.to_owned(),
        names: None,
    };
    // Analyzed whatever it holds, as a condition naming no function can still fail to analyze.
    let (outcome, calls) = session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
        text.calls_as_superuser(engine, txn)
    });
    outcome?;
    Ok(MadeTrigger {
        dependent: Dependent::on(Kind::Trigger, schema, relation, name),
        source: text.source(),
        calls,
    })
}

impl MadeTrigger {
    /// The functions the trigger's `WHEN` condition calls, as [`recorded_names`] reads them once
    /// [`Self::record`] has stored them.
    pub(super) fn bindings(&self) -> crate::analyzer::NameBindings {
        let mut names = crate::analyzer::NameBindings::default();
        for call in self
            .calls
            .iter()
            .filter(|call| call.by_name)
            .chain(self.calls.iter().filter(|call| !call.by_name))
        {
            names.bind_function(&call.name, &call.schema);
        }
        names
    }

    /// Record what the trigger calls, once its row is stored.
    ///
    /// # Errors
    /// `40001` when a function it calls is being dropped by another transaction; storage errors.
    pub(super) fn record(self, engine: &dyn StorageEngine, txn: TxnId) -> Result<(), Error> {
        let rows = rows_where(engine, txn, Select::Dependents(&|d| *d == self.dependent))?;
        let existing: Vec<&Row> = rows.iter().collect();
        write(
            engine,
            txn,
            &self.dependent,
            &self.source,
            &self.calls,
            false,
            &existing,
        )
        .map(drop)
    }
}

/// Record for the place each definition `rename` maps it to what was recorded for it: a
/// definition renamed, or renamed with its table, calls what it called.
fn move_rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    rename: impl Fn(&Dependent) -> Option<Dependent>,
) -> Result<(), Error> {
    let Some(id) = catalog_id(engine, txn)? else {
        return Ok(());
    };
    let attributed = super::object_schema::load(engine, txn)?;
    let mut moves = Vec::new();
    let mut scan = engine.scan(txn, id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let Ok(mut values) = row::decode(&bytes, &ROW_SCHEMA) else {
            continue;
        };
        let text = |i: usize| match values.get(i) {
            Some(ast::Value::Text(s)) => s.clone(),
            _ => String::new(),
        };
        let Some(kind) = Kind::parse(&text(0)) else {
            continue;
        };
        let from = stored_dependent(kind, &text(1), &text(2), &text(3));
        if let Some(to) = rename(&from) {
            let (schema, name) = stored_names(&to, &attributed);
            for (slot, value) in values.iter_mut().skip(1).zip([schema, to.relation, name]) {
                *slot = ast::Value::Text(value);
            }
            moves.push((tid, row::encode(&values, &ROW_SCHEMA)?));
        }
    }
    drop(scan);
    for (tid, bytes) in moves {
        engine.update(txn, id, tid, &bytes)?;
    }
    Ok(())
}

/// The table `old` of `schema` is renamed to `new`: what its definitions call is recorded under
/// the new name.
///
/// # Errors
/// Storage errors.
pub(super) fn rename_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    move_rows(engine, txn, |d| {
        (d.kind.on_table() && d.schema == schema && d.relation == old)
            .then(|| Dependent::on(d.kind, schema, new, &d.name))
    })
}

/// The trigger `old` on the relation `table` of `schema` is renamed to `new`.
///
/// # Errors
/// Storage errors.
pub(super) fn rename_trigger(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    move_rows(engine, txn, |d| {
        (d.kind == Kind::Trigger && d.schema == schema && d.relation == table && d.name == old)
            .then(|| Dependent::on(Kind::Trigger, schema, table, new))
    })
}

/// The policy `old` on the table `table` of `schema` is renamed to `new`.
///
/// # Errors
/// Storage errors.
pub(super) fn rename_policy(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    move_rows(engine, txn, |d| {
        (d.kind == Kind::Policy && d.schema == schema && d.relation == table && d.name == old)
            .then(|| Dependent::on(Kind::Policy, schema, table, new))
    })
}

/// The view filed under the catalog key `old` is renamed to `new`.
///
/// # Errors
/// Storage errors.
pub(super) fn rename_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    move_rows(engine, txn, |d| {
        (d.kind == Kind::View && d.name == old).then(|| Dependent::view(new))
    })
}

/// The materialized view `old` is renamed to `new`.
///
/// # Errors
/// Storage errors.
pub(super) fn rename_matview(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    move_rows(engine, txn, |d| {
        (d.kind == Kind::MaterializedView && d.name == old).then(|| Dependent::matview(new))
    })
}

// --- The definitions of a table, a view, a materialized view, a domain -------------------------

/// The policies, triggers and column defaults of every table, read once, by table.
#[derive(Default)]
struct TableTexts {
    policies: HashMap<(String, String), Vec<crate::PolicyDef>>,
    triggers: HashMap<(String, String), Vec<trigger::TriggerText>>,
    defaults: HashMap<String, Vec<(String, String)>>,
}

impl TableTexts {
    /// Read them for every table, or (`only`) for one.
    fn load(
        engine: &dyn StorageEngine,
        txn: TxnId,
        only: Option<(&str, &str)>,
    ) -> Result<Self, Error> {
        let mut texts = Self::default();
        let wanted = |schema: &str, table: &str| only.is_none_or(|o| o == (schema, table));
        if let Some((schema, table)) = only {
            texts.policies.insert(
                (schema.to_owned(), table.to_owned()),
                super::lookup_policies_for(engine, txn, schema, table)?,
            );
        } else {
            for (schema, table, policy) in super::all_policies(engine, txn)? {
                texts
                    .policies
                    .entry((schema, table))
                    .or_default()
                    .push(policy);
            }
        }
        for (schema, table, trigger) in trigger::all_triggers(engine, txn)? {
            if wanted(&schema, &table) {
                texts
                    .triggers
                    .entry((schema, table))
                    .or_default()
                    .push(trigger);
            }
        }
        match only {
            Some((schema, table)) => {
                let key = coldefault::catalog_key(schema, table);
                let defaults = coldefault::load_defaults(&key, engine, txn)?;
                texts.defaults.insert(key, defaults);
            },
            None => {
                for (key, column, sql) in coldefault::all_defaults(engine, txn)? {
                    texts.defaults.entry(key).or_default().push((column, sql));
                }
            },
        }
        Ok(texts)
    }
}

/// Every definition of `table` that can call a function.
fn table_texts(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &TableSchema,
    texts: &TableTexts,
) -> Result<Vec<(Dependent, Text)>, Error> {
    let (schema, name) = (table.schema.as_str(), table.name.as_str());
    let on = |kind, own: &str| Dependent::on(kind, schema, name, own);
    let mut out = Vec::new();
    let key = coldefault::catalog_key(schema, name);
    for (column, sql) in texts.defaults.get(&key).into_iter().flatten() {
        if let Some(expr) = coldefault::generated_expr(sql) {
            out.push((
                on(Kind::GeneratedColumn, column),
                Text::TableExprs {
                    table: table.clone(),
                    exprs: vec![expr.to_owned()],
                },
            ));
        } else if !coldefault::draws_from_sequence(sql) {
            out.push((
                on(Kind::ColumnDefault, column),
                Text::Default { sql: sql.clone() },
            ));
        }
    }
    for c in engine.list_constraints_as_of(txn, table.id)? {
        // The checks the engine derives from a column's declared type call built-ins only.
        if c.kind != ConstraintKind::Check || c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
        {
            continue;
        }
        let Some(expr) = c.expr.as_deref() else {
            continue;
        };
        out.push((
            on(Kind::Check, &c.name),
            Text::TableExprs {
                table: table.clone(),
                exprs: vec![String::from_utf8_lossy(expr).into_owned()],
            },
        ));
    }
    for index in engine.list_indexes_as_of(txn, table.id)? {
        if index.key_exprs.is_empty() && index.predicate.is_none() {
            continue;
        }
        let exprs = index
            .key_exprs
            .iter()
            .chain(&index.predicate)
            .cloned()
            .collect();
        out.push((
            on(Kind::Index, &index.name),
            Text::TableExprs {
                table: table.clone(),
                exprs,
            },
        ));
    }
    let here = (schema.to_owned(), name.to_owned());
    for policy in texts.policies.get(&here).into_iter().flatten() {
        let names = super::lookup_policy_bindings(engine, txn, schema, name, policy)?;
        out.push((
            on(Kind::Policy, &policy.name),
            Text::Policy {
                table: table.clone(),
                using: policy.using.clone(),
                check: policy.check.clone(),
                names,
            },
        ));
    }
    out.extend(trigger_texts(schema, name, Some(table), texts));
    Ok(out)
}

/// The triggers declared on the relation `name` of `schema`: a table (`table`), or a view, whose
/// `INSTEAD OF` triggers call their function only.
fn trigger_texts(
    schema: &str,
    name: &str,
    table: Option<&TableSchema>,
    texts: &TableTexts,
) -> Vec<(Dependent, Text)> {
    let here = (schema.to_owned(), name.to_owned());
    texts
        .triggers
        .get(&here)
        .into_iter()
        .flatten()
        .map(|trigger| {
            (
                Dependent::on(Kind::Trigger, schema, name, &trigger.name),
                Text::Trigger {
                    table: table.cloned(),
                    when: trigger.when.clone(),
                    action: trigger.action.clone(),
                    names: Some(crate::analyzer::NameBindings::default()),
                },
            )
        })
        .collect()
}

/// One policy, trigger or index of a table, if it exists.
fn one_text(
    engine: &dyn StorageEngine,
    txn: TxnId,
    dependent: &Dependent,
) -> Result<Option<(Dependent, Text)>, Error> {
    let (schema, relation, name) = (
        dependent.schema.as_str(),
        dependent.relation.as_str(),
        dependent.name.as_str(),
    );
    let table = engine.lookup_table_as_of_in(txn, schema, relation)?;
    let text = match dependent.kind {
        Kind::Policy => {
            let Some(table) = table else {
                return Ok(None);
            };
            let Some(policy) = super::lookup_policies_for(engine, txn, schema, relation)?
                .into_iter()
                .find(|p| p.name == name)
            else {
                return Ok(None);
            };
            let names = super::lookup_policy_bindings(engine, txn, schema, relation, &policy)?;
            Text::Policy {
                table,
                using: policy.using,
                check: policy.check,
                names,
            }
        },
        Kind::Trigger => {
            let Some((_, _, trigger)) = trigger::all_triggers(engine, txn)?
                .into_iter()
                .find(|(s, t, trig)| s == schema && t == relation && trig.name == name)
            else {
                return Ok(None);
            };
            Text::Trigger {
                table,
                when: trigger.when,
                action: trigger.action,
                names: Some(crate::analyzer::NameBindings::default()),
            }
        },
        Kind::Index => {
            let Some(table) = table else {
                return Ok(None);
            };
            let Some(index) = engine
                .list_indexes_as_of(txn, table.id)?
                .into_iter()
                .find(|i| i.name == name)
            else {
                return Ok(None);
            };
            if index.key_exprs.is_empty() && index.predicate.is_none() {
                return Ok(None);
            }
            Text::TableExprs {
                table,
                exprs: index.key_exprs.into_iter().chain(index.predicate).collect(),
            }
        },
        _ => {
            let Some(table) = table else {
                return Ok(None);
            };
            let loaded = TableTexts::load(engine, txn, Some((schema, relation)))?;
            return Ok(table_texts(engine, txn, &table, &loaded)?
                .into_iter()
                .find(|(d, _)| d == dependent));
        },
    };
    Ok(Some((dependent.clone(), text)))
}

/// A plain view, if `key` names one.
fn view_text(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<(Dependent, Text)>, Error> {
    let Some(sql) = load_view_def(engine, txn, VIEW_CATALOG, key)? else {
        return Ok(None);
    };
    let names = super::lookup_view_bindings(engine, txn, key, &sql)?;
    Ok(Some((Dependent::view(key), Text::View { sql, names })))
}

/// A materialized view, if `name` names one.
fn matview_text(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<(Dependent, Text)>, Error> {
    let Some(sql) = load_view_def(engine, txn, MATVIEW_CATALOG, name)? else {
        return Ok(None);
    };
    let bound = match super::matview_table(engine, txn, name)? {
        Some(table) => matview_tables::load(engine, txn, table.id)?,
        None => None,
    };
    let path = super::matview_search_path(engine, txn, name)?;
    Ok(Some((
        Dependent::matview(name),
        Text::Matview {
            sql,
            path,
            bound,
            names: super::matview_types(engine, txn, name)?,
        },
    )))
}

/// A domain, if `name` names one with a `CHECK`.
fn domain_text(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Option<(Dependent, Text)>, Error> {
    Ok(super::lookup_domain(engine, txn, name)?.map(|def| {
        (
            Dependent::domain(name),
            Text::Domain {
                base: def.base_type_sql,
                checks: def.checks,
            },
        )
    }))
}

// --- After a statement --------------------------------------------------------------------------

/// What a statement leaves to record: the definitions of a table, a view, a materialized view or a
/// domain it made, replaced, renamed or dropped. A materialized view or a trigger the statement
/// makes is recorded as it is made, with what its creation resolved.
#[derive(Debug, Clone)]
pub(super) enum Touched {
    /// Every definition of a table.
    Table {
        schema: String,
        name: String,
    },
    /// One policy, trigger or index of a table.
    One(Dependent),
    View(String),
    Matview(String),
    Domain(String),
    /// Every definition whose text did not analyze: a function was made, which it may name.
    Unresolved,
}

/// What `plan` touches, read before it runs.
pub(super) fn touched_by(
    plan: &PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Vec<Touched> {
    let table = |schema: &str, name: &str| Touched::Table {
        schema: schema.to_owned(),
        name: name.to_owned(),
    };
    let one = |kind, schema: &str, table: &str, name: &str| {
        Touched::One(Dependent::on(kind, schema, table, name))
    };
    match plan {
        PhysicalPlan::CreateTable(p) => vec![table(&p.schema, &p.table)],
        PhysicalPlan::DropTable(p) => vec![table(&p.schema, &p.table)],
        PhysicalPlan::CreatePolicy(p) => vec![one(Kind::Policy, &p.schema, &p.table, &p.name)],
        PhysicalPlan::DropPolicy(p) => vec![one(Kind::Policy, &p.schema, &p.table, &p.name)],
        PhysicalPlan::RenamePolicy(p) => vec![
            one(Kind::Policy, &p.schema, &p.table, &p.name),
            one(Kind::Policy, &p.schema, &p.table, &p.new_name),
        ],
        PhysicalPlan::DropTrigger(p) => vec![one(Kind::Trigger, &p.schema, &p.table, &p.name)],
        PhysicalPlan::AlterTrigger(p) => vec![
            one(Kind::Trigger, &p.schema, &p.table, &p.name),
            one(Kind::Trigger, &p.schema, &p.table, &p.new_name),
        ],
        PhysicalPlan::CreateIndex(p) => engine
            .lookup_table_by_id_as_of(txn, p.def.table)
            .ok()
            .flatten()
            .map(|t| vec![one(Kind::Index, &t.schema, &t.name, &p.def.name)])
            .unwrap_or_default(),
        PhysicalPlan::AlterTable(p) => alter_touches(p, engine, txn),
        PhysicalPlan::CreateView(p) => vec![Touched::View(p.name.clone())],
        PhysicalPlan::DropView(p) => vec![
            Touched::View(p.name.clone()),
            Touched::Matview(p.name.clone()),
        ],
        PhysicalPlan::CreateFunction(_) => vec![Touched::Unresolved],
        PhysicalPlan::CreateDomain(p) => vec![Touched::Domain(p.name.clone())],
        PhysicalPlan::DropDomain(p) => vec![Touched::Domain(p.name.clone())],
        _ => Vec::new(),
    }
}

/// What an `ALTER TABLE` touches: the table, under its name before and after a rename, and a
/// partition it attaches or detaches.
fn alter_touches(
    plan: &crate::planner::AlterTablePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Vec<Touched> {
    use crate::planner::AlterTablePlan as A;
    let of = |table: &TableSchema| Touched::Table {
        schema: table.schema.clone(),
        name: table.name.clone(),
    };
    match plan {
        A::Apply { table, .. }
        | A::AddUniqueConstraint { table, .. }
        | A::AddForeignKey { table, .. }
        | A::AddCheck { table, .. }
        | A::AddExclusion { table, .. }
        | A::AlterConstraint { table, .. } => vec![of(table)],
        A::AddColumnWithConstraints { add, constraints } => std::iter::once(&**add)
            .chain(constraints)
            .flat_map(|p| alter_touches(p, engine, txn))
            .collect(),
        A::DropConstraint { table, .. } => engine
            .lookup_table_by_id_as_of(txn, *table)
            .ok()
            .flatten()
            .map(|t| vec![of(&t)])
            .unwrap_or_default(),
        A::AttachPartition {
            parent, partition, ..
        } => vec![of(parent), of(partition)],
        A::DetachPartition {
            parent,
            parent_schema,
            partition,
            partition_schema,
        } => vec![
            Touched::Table {
                schema: parent_schema.clone(),
                name: parent.clone(),
            },
            Touched::Table {
                schema: partition_schema.clone(),
                name: partition.clone(),
            },
        ],
        A::RenameTable {
            name, schema, old, ..
        } => vec![
            Touched::Table {
                schema: schema.clone(),
                name: old.clone(),
            },
            Touched::Table {
                schema: schema.clone(),
                name: name.clone(),
            },
            Touched::Matview(old.clone()),
            Touched::Matview(name.clone()),
        ],
        // A view, under its key before and after, and its `INSTEAD OF` triggers, filed under its
        // schema and name.
        A::RenameRelation(crate::planner::RenameRelationPlan {
            schema,
            name,
            new_name,
            ..
        }) => vec![
            Touched::View(crate::analyzer::qualified_display(schema, name)),
            Touched::View(crate::analyzer::qualified_display(schema, new_name)),
            Touched::Table {
                schema: schema.clone(),
                name: name.clone(),
            },
            Touched::Table {
                schema: schema.clone(),
                name: new_name.clone(),
            },
        ],
        A::Noop { .. }
        | A::RenameMissingMaterializedView { .. }
        | A::SetRls { .. }
        | A::SetRlsForce { .. }
        | A::SetTriggerEnabled { .. } => Vec::new(),
    }
}

/// Record the definitions `touched` names as they stand after the statement: what each calls now,
/// in place of what was recorded for it, and nothing for one that is gone.
///
/// # Errors
/// `40001` when a function a definition calls is being dropped by another transaction; storage
/// errors.
pub(super) fn after_statement(
    touched: &[Touched],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for item in touched {
        match item {
            Touched::Table { schema, name } => {
                record_table(engine, txn, schema, name)?;
                // A constraint added to a partitioned or inherited table is added to the tables
                // below it too.
                if super::inheritance::has_any(engine, txn)? {
                    let key = crate::analyzer::qualified_display(schema, name);
                    for child in super::inheritance::descendants(engine, txn, &key)? {
                        let (child_schema, child_name) = crate::analyzer::split_qualified(&child);
                        record_table(
                            engine,
                            txn,
                            child_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
                            child_name,
                        )?;
                    }
                }
            },
            Touched::One(dependent) => {
                let texts = one_text(engine, txn, dependent)?.into_iter().collect();
                record(engine, txn, texts, |d| d == dependent)?;
            },
            Touched::View(key) => {
                let texts = view_text(engine, txn, key)?.into_iter().collect();
                record(engine, txn, texts, |d| {
                    d.kind == Kind::View && d.name == *key
                })?;
            },
            Touched::Matview(name) => {
                let texts = matview_text(engine, txn, name)?.into_iter().collect();
                record(engine, txn, texts, |d| {
                    d.kind == Kind::MaterializedView && d.name == *name
                })?;
            },
            Touched::Domain(name) => {
                let texts = domain_text(engine, txn, name)?.into_iter().collect();
                record(engine, txn, texts, |d| {
                    d.kind == Kind::Domain && d.name == *name
                })?;
            },
            Touched::Unresolved => {
                let mut marked: Vec<Dependent> = rows_where(engine, txn, Select::Unresolved)?
                    .into_iter()
                    .map(|row| row.dependent)
                    .collect();
                marked.sort();
                marked.dedup();
                for dependent in marked {
                    let texts = text_of(engine, txn, &dependent)?.into_iter().collect();
                    record(engine, txn, texts, |d| *d == dependent)?;
                }
            },
        }
    }
    Ok(())
}

/// The text of `dependent`, if it exists.
fn text_of(
    engine: &dyn StorageEngine,
    txn: TxnId,
    dependent: &Dependent,
) -> Result<Option<(Dependent, Text)>, Error> {
    match dependent.kind {
        Kind::View => view_text(engine, txn, &dependent.name),
        Kind::MaterializedView => matview_text(engine, txn, &dependent.name),
        Kind::Domain => domain_text(engine, txn, &dependent.name),
        _ => one_text(engine, txn, dependent),
    }
}

/// Record the definitions of the table `name` of `schema` as they stand, and nothing for it if it
/// is gone.
fn record_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<(), Error> {
    let loaded = TableTexts::load(engine, txn, Some((schema, name)))?;
    let texts = match engine.lookup_table_as_of_in(txn, schema, name)? {
        Some(table) => table_texts(engine, txn, &table, &loaded)?,
        // A view keeps its triggers under its name.
        None => trigger_texts(schema, name, None, &loaded),
    };
    record(engine, txn, texts, |d| {
        d.kind.on_table() && d.schema == schema && d.relation == name
    })
}

// --- DROP FUNCTION ------------------------------------------------------------------------------

/// Whether `dependent` still exists.
fn exists(engine: &dyn StorageEngine, txn: TxnId, dependent: &Dependent) -> Result<bool, Error> {
    let (schema, table, name) = (
        dependent.schema.as_str(),
        dependent.relation.as_str(),
        dependent.name.as_str(),
    );
    Ok(match dependent.kind {
        Kind::View => load_view_def(engine, txn, VIEW_CATALOG, name)?.is_some(),
        Kind::MaterializedView => load_view_def(engine, txn, MATVIEW_CATALOG, name)?.is_some(),
        Kind::Domain => super::lookup_domain(engine, txn, name)?.is_some(),
        Kind::Policy => super::lookup_policies_for(engine, txn, schema, table)?
            .iter()
            .any(|p| p.name == name),
        Kind::Trigger => trigger::trigger_exists(engine, txn, schema, table, name)?,
        Kind::ColumnDefault | Kind::GeneratedColumn => {
            coldefault::load_defaults(&coldefault::catalog_key(schema, table), engine, txn)?
                .iter()
                .any(|(column, _)| column == name)
        },
        Kind::Check | Kind::Index => {
            let Some(def) = engine.lookup_table_as_of_in(txn, schema, table)? else {
                return Ok(false);
            };
            if dependent.kind == Kind::Check {
                engine
                    .list_constraints_as_of(txn, def.id)?
                    .iter()
                    .any(|c| c.name == name)
            } else {
                engine
                    .list_indexes_as_of(txn, def.id)?
                    .iter()
                    .any(|i| i.name == name)
            }
        },
    })
}

/// Refuse to drop the function `name` of `schema` while a stored definition calls it, as the
/// catalog records. A recorded definition that is gone holds nothing, and its rows are removed.
/// `CASCADE` does not drop the definitions: drop or change them first.
///
/// # Errors
/// `2BP01` naming every definition that calls it.
pub(super) fn refuse_if_called(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
    param_types: &[Option<ColumnType>],
) -> Result<(), Error> {
    let Some(id) = catalog_id(engine, txn)? else {
        return Ok(());
    };
    let mut held = Vec::new();
    for row in rows_where(engine, txn, Select::Calling(schema, name))? {
        if exists(engine, txn, &row.dependent)? {
            if !held.contains(&row.dependent) {
                held.push(row.dependent);
            }
        } else {
            engine.delete(txn, id, row.tid)?;
        }
    }
    if held.is_empty() {
        return Ok(());
    }
    let types: Vec<ColumnType> = param_types.iter().flatten().copied().collect();
    let shown = super::signature_display(&super::function::routine_key(schema, name), Some(&types));
    let detail: Vec<String> = held
        .iter()
        .map(|d| format!("{} depends on function {shown}", d.describe()))
        .collect();
    Err(Error::DependentObjects(format!(
        "cannot drop function {shown} because other objects depend on it: {}",
        detail.join(", ")
    )))
}

/// The functions recorded for `dependent`, as the names a definition's text is read under: each
/// called name bound to the schema of the function it was recorded calling, the first row of a
/// name being the function the definition calls by that name alone ([`write`]).
pub(super) fn recorded_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: Kind,
    schema: &str,
    relation: &str,
    name: &str,
) -> Result<crate::analyzer::NameBindings, Error> {
    let mut names = crate::analyzer::NameBindings::default();
    let want = Dependent::on(kind, schema, relation, name);
    for row in rows_where(engine, txn, Select::Dependents(&|d| *d == want))? {
        if !row.marks_unresolved() {
            names.bind_function(&row.routine_name, &row.routine_schema);
        }
    }
    Ok(names)
}

// --- As a database opens ------------------------------------------------------------------------

/// What [`sync_routine_dependencies`] did as a database opened.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncedDependencies {
    /// Definitions whose calls were recorded again: made or changed by an earlier release, or
    /// recorded from other text.
    pub recorded: usize,
    /// Definitions recorded that are gone (an earlier release dropped them): their rows were
    /// removed.
    pub forgotten: usize,
    /// Definitions whose text was found not to analyze (it names a function or reads something
    /// that is gone), each with why; what the analysis found before it failed is recorded, with
    /// the row that marks the definition. A definition marked so as the database opened before is
    /// not listed again.
    pub unanalyzed: Vec<(String, String)>,
}

/// Bring the record of the functions stored definitions call in line with the definitions.
///
/// Run as a database opens, before any session reaches it (see the module documentation): the
/// catalog is made if it does not exist, every definition whose text is not what its rows were
/// recorded from is analyzed and recorded, and the rows of definitions that are gone are removed.
///
/// # Errors
/// Propagates storage errors; the transaction is rolled back, so nothing changed.
pub fn sync_routine_dependencies(engine: &dyn StorageEngine) -> Result<SyncedDependencies, Error> {
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    match sync_in(engine, txn) {
        Ok(found) => {
            super::deferred::commit(engine, txn)?;
            Ok(found)
        },
        Err(e) => {
            let _ = super::deferred::rollback(engine, txn);
            Err(e)
        },
    }
}

/// [`sync_routine_dependencies`] inside `txn`.
fn sync_in(engine: &dyn StorageEngine, txn: TxnId) -> Result<SyncedDependencies, Error> {
    let id = ensure(engine, txn)?;
    let mut texts = Vec::new();
    let loaded = TableTexts::load(engine, txn, None)?;
    let mut tables = std::collections::HashSet::new();
    for (schema, name) in engine.list_tables_qualified_as_of(txn)? {
        if name.starts_with("nusadb_") && schema == nusadb_core::PUBLIC_SCHEMA {
            continue;
        }
        if let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name)? {
            texts.extend(table_texts(engine, txn, &table, &loaded)?);
            tables.insert((schema, name));
        }
    }
    // The triggers of views.
    for (schema, name) in loaded.triggers.keys() {
        if !tables.contains(&(schema.clone(), name.clone())) {
            texts.extend(trigger_texts(schema, name, None, &loaded));
        }
    }
    // Every view's definition and bindings in one pass over each catalog.
    let bindings = super::view_bindings(engine, txn)?;
    for row in super::ddl::scan_text_catalog(engine, txn, VIEW_CATALOG, &[2])? {
        if let [key, sql] = row.as_slice() {
            texts.push((
                Dependent::view(key),
                Text::View {
                    sql: sql.clone(),
                    names: bindings.get(key).cloned(),
                },
            ));
        }
    }
    for row in super::ddl::scan_text_catalog(engine, txn, MATVIEW_CATALOG, &[3, 2])? {
        if let Some(name) = row.first()
            && let Some(text) = matview_text(engine, txn, name)?
        {
            texts.push(text);
        }
    }
    for row in super::ddl::scan_text_catalog(engine, txn, DOMAIN_CATALOG, &[2])? {
        if let Some(name) = row.first()
            && let Some(text) = domain_text(engine, txn, name)?
        {
            texts.push(text);
        }
    }
    let all = rows(engine, txn)?;
    let mut by_dependent: BTreeMap<&Dependent, Vec<&Row>> = BTreeMap::new();
    for row in &all {
        by_dependent.entry(&row.dependent).or_default().push(row);
    }
    let mut synced = SyncedDependencies::default();
    let mut seen = Vec::with_capacity(texts.len());
    for (dependent, text) in texts {
        let existing = by_dependent.get(&dependent).cloned().unwrap_or_default();
        match reread(engine, txn, &dependent, text, &existing)? {
            Reread::Current | Reread::Recorded(false) => {},
            Reread::Recorded(true) => synced.recorded += 1,
            Reread::Unresolved {
                changed,
                first,
                why,
            } => {
                synced.recorded += usize::from(changed);
                if first {
                    synced
                        .unanalyzed
                        .push((dependent.describe(), why.to_string()));
                }
            },
        }
        seen.push(dependent);
    }
    seen.sort();
    for (dependent, rows) in by_dependent {
        if seen.binary_search(dependent).is_err() {
            synced.forgotten += 1;
            for row in rows {
                engine.delete(txn, id, row.tid)?;
            }
        }
    }
    Ok(synced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyed_definitions_are_stored_by_schema_and_bare_name() {
        let record = |kind: &str, key: &str| ((kind.to_owned(), key.to_owned()), "s".to_owned());
        let attributed = HashMap::from([
            record(super::super::object_schema::VIEW, "s.v"),
            record(super::super::object_schema::MATVIEW, "s.m"),
            record(super::super::object_schema::TYPE, "s.d"),
        ]);
        for (kind, key, schema, name) in [
            (Kind::View, "s.v", "s", "v"),
            (Kind::MaterializedView, "s.m", "s", "m"),
            (Kind::Domain, "s.d", "s", "d"),
            (Kind::MaterializedView, "x.m", "public", "x.m"),
            (Kind::View, "v", "public", "v"),
            (Kind::MaterializedView, "m", "public", "m"),
            (Kind::Domain, "d", "public", "d"),
        ] {
            let dependent = Dependent::on(kind, "", "", key);
            let stored = stored_names(&dependent, &attributed);
            assert_eq!(stored, (schema.to_owned(), name.to_owned()));
            assert_eq!(stored_dependent(kind, schema, "", name), dependent);
            // A row an earlier release wrote: the key in `name`, `schema` empty.
            assert_eq!(stored_dependent(kind, "", "", key), dependent);
        }
        // A definition of a table keeps its fields.
        let policy = Dependent::on(Kind::Policy, "s", "t", "p");
        assert_eq!(
            stored_names(&policy, &attributed),
            ("s".to_owned(), "p".to_owned())
        );
        assert_eq!(stored_dependent(Kind::Policy, "s", "t", "p"), policy);
    }
}
