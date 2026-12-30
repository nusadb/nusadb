//! What a `DROP` would leave behind outside the object it drops.
//!
//! A view, a materialized view, a row-level security policy, a trigger and a routine keep the SQL
//! they were made from and read what that text names each time they are used. Left in place after
//! an object they read is dropped, they would read whatever object is made later under the name,
//! by whoever makes it. So a `DROP` of a table, a view, a materialized view, a sequence or a type
//! looks for every such definition outside the dropped object that reads it:
//!
//! - A policy or a trigger of another table that reads a dropped relation refuses the drop
//!   (`2BP01`), and with `CASCADE` is dropped with it. The views and materialized views that read
//!   it are dealt with by their own checks, which come next.
//! - A routine whose body reads a dropped object refuses the drop even with `CASCADE`: a routine is
//!   the user's code and replacing it is theirs to decide, as `DROP COLUMN` and `DROP FUNCTION`
//!   already have it.
//! - A view, a materialized view, a policy or a trigger that names a dropped sequence or type
//!   refuses the drop too, `CASCADE` or not.
//!
//! A definition reads a relation when its analysis reads it (a policy's predicate is analyzed the
//! way it is when it filters), or, for text the analysis cannot follow (a routine body, a trigger
//! action, a predicate that does not analyze now), when its text names the object qualified with its
//! schema, or names it unqualified and the record kept with the definition bound the name to the
//! object's schema. A definition kept without a record (an earlier release made it) reads an
//! unqualified name in the default schema.
//!
//! What goes with the drop itself is never counted: the policies and triggers of a dropped table,
//! and while `DROP SCHEMA ... CASCADE` runs, everything in the schema. Nothing is stored for this,
//! so a definition made by any release is found the same way.
#![allow(clippy::wildcard_imports)]

use std::cell::RefCell;
use std::collections::HashSet;

use super::*;

thread_local! {
    /// The schemas `DROP SCHEMA ... CASCADE` is dropping on this thread: what is in them goes with
    /// the statement, so it never holds up the drop of another of their objects.
    static DROPPING_SCHEMAS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Marks a schema as being dropped (see [`DROPPING_SCHEMAS`]) until it is dropped itself.
pub(super) struct DroppingSchema;

impl DroppingSchema {
    /// Mark `schema` as being dropped on this thread.
    pub(super) fn enter(schema: &str) -> Self {
        DROPPING_SCHEMAS.with(|s| s.borrow_mut().push(schema.to_owned()));
        Self
    }
}

impl Drop for DroppingSchema {
    fn drop(&mut self) {
        let last = DROPPING_SCHEMAS.with(|s| {
            let mut s = s.borrow_mut();
            s.pop();
            s.is_empty()
        });
        if last {
            ROUTINE_TEXTS.with(|r| r.borrow_mut().take());
        }
    }
}

/// Whether `schema` is being dropped by the statement running on this thread.
fn being_dropped(schema: &str) -> bool {
    DROPPING_SCHEMAS.with(|s| s.borrow().iter().any(|d| d == schema))
}

thread_local! {
    /// The functions, by schema and name, a `DROP FUNCTION` running on this thread drops: they go
    /// together, so one calling another (two that call each other, say) holds nothing up.
    static DROPPING_FUNCTIONS: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

/// Marks functions as being dropped (see [`DROPPING_FUNCTIONS`]) while it lives.
pub(super) struct DroppingFunctions(usize);

impl DroppingFunctions {
    /// Mark each function of `functions`, by schema and name, as being dropped on this thread.
    pub(super) fn enter<'f>(functions: impl IntoIterator<Item = (&'f str, &'f str)>) -> Self {
        DROPPING_FUNCTIONS.with(|d| {
            let mut d = d.borrow_mut();
            let before = d.len();
            d.extend(
                functions
                    .into_iter()
                    .map(|(s, n)| (s.to_owned(), n.to_owned())),
            );
            Self(d.len() - before)
        })
    }
}

impl Drop for DroppingFunctions {
    fn drop(&mut self) {
        DROPPING_FUNCTIONS.with(|d| {
            let mut d = d.borrow_mut();
            let keep = d.len().saturating_sub(self.0);
            d.truncate(keep);
        });
    }
}

/// Whether the function `name` of `schema` is being dropped by the statement on this thread.
fn function_being_dropped(schema: &str, name: &str) -> bool {
    DROPPING_FUNCTIONS.with(|d| d.borrow().iter().any(|(s, n)| s == schema && n == name))
}

/// The relations a `DROP` takes away: the one it names, the tables dropped with it, and the views
/// and materialized views that read them.
#[derive(Debug, Default)]
pub(super) struct Gone {
    tables: HashSet<nusadb_core::TableId>,
    views: HashSet<String>,
    /// Each as `(schema, bare name)`, for the definitions judged by their text.
    names: Vec<(String, String)>,
}

impl Gone {
    fn add_table(&mut self, id: nusadb_core::TableId, schema: &str, name: &str) {
        if self.tables.insert(id) {
            self.names.push((schema.to_owned(), name.to_owned()));
        }
    }

    fn add_view(&mut self, key: &str, schema: &str, name: &str) {
        if self.views.insert(key.to_owned()) {
            self.names.push((schema.to_owned(), name.to_owned()));
        }
    }

    /// Whether `table` of `schema` is one of the dropped tables: its policies and triggers go
    /// with it.
    fn holds_table(&self, schema: &str, table: &str) -> bool {
        self.names.iter().any(|(s, n)| s == schema && n == table)
    }
}

/// A definition outside a dropped object that reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Dependent {
    /// A row-level security policy, by its table's schema and name and its own name.
    Policy(String, String, String),
    /// A trigger, by its table's schema and name and its own name.
    Trigger(String, String, String),
    /// A plain view, by its catalog key.
    View(String),
    /// A materialized view, by its name.
    MaterializedView(String),
    /// A function or a procedure (`kind`), by its schema and name.
    Routine(&'static str, String, String),
}

impl Dependent {
    /// How a message names it.
    fn describe(&self) -> String {
        let table = crate::analyzer::qualified_display;
        match self {
            Self::Policy(schema, on, name) => {
                format!("policy {name} on table {}", table(schema, on))
            },
            Self::Trigger(schema, on, name) => {
                format!("trigger {name} on table {}", table(schema, on))
            },
            Self::View(key) => format!("view {key}"),
            Self::MaterializedView(name) => format!("materialized view {name}"),
            Self::Routine(kind, schema, name) => format!("{kind} {}()", table(schema, name)),
        }
    }
}

/// Before `dropped` goes: refuse while a routine reads it, or while a policy or a trigger of another
/// table reads it without `cascade`; with `cascade`, drop those policies and triggers. `below` are
/// the tables dropped with it (the partitions and inheritance children of a dropped table), and
/// `what` names it for a message. What the views and materialized views that read it do is left to
/// their own checks; they count here as dropped too, so a policy that reads one of them is found.
///
/// # Errors
/// `2BP01` naming a dependent; storage errors.
pub(super) fn drop_definitions_over(
    engine: &dyn StorageEngine,
    txn: TxnId,
    dropped: column_deps::Dropped<'_>,
    below: &[nusadb_core::TableId],
    what: &str,
    cascade: bool,
) -> Result<(), Error> {
    let gone = {
        let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
        gone_with(engine, txn, dropped, below)?
    };
    let routines = routines_reading(engine, txn, &Named::Relations(&gone))?;
    if let Some(routine) = routines.first() {
        return Err(routine_refusal(what, routine));
    }
    let attached = attached_reading(engine, txn, &gone)?;
    if let Some((dependent, _)) = attached.iter().find(|(_, how)| *how == Reading::ByText) {
        return Err(Error::DependentObjects(format!(
            "cannot drop {what} because {} names it in its text, and CASCADE drops only what is \
             known to read it; replace or drop it first",
            dependent.describe()
        )));
    }
    let attached: Vec<Dependent> = attached.into_iter().map(|(d, _)| d).collect();
    if attached.is_empty() {
        return Ok(());
    }
    if !cascade {
        let names: Vec<String> = attached.iter().map(Dependent::describe).collect();
        let verb = if attached.len() == 1 { "reads" } else { "read" };
        return Err(Error::DependentObjects(format!(
            "cannot drop {what} because other objects depend on it: {} {verb} it; use DROP ... \
             CASCADE to drop them too",
            names.join(", ")
        )));
    }
    for dependent in &attached {
        crate::notice::notice(format!("drop cascades to {}", dependent.describe()));
    }
    for dependent in attached {
        match dependent {
            Dependent::Policy(schema, table, name) => {
                super::delete_policy_row(engine, txn, &schema, &table, &name)?;
            },
            Dependent::Trigger(schema, table, name) => {
                super::trigger::delete_trigger_row(engine, txn, &schema, &table, &name)?;
                super::comment::forget(
                    engine,
                    txn,
                    &super::comment::trigger_key(&schema, &table, &name),
                )?;
            },
            _ => {},
        }
    }
    Ok(())
}

/// The refusal for a routine that reads what `what` names.
fn routine_refusal(what: &str, routine: &Dependent) -> Error {
    Error::DependentObjects(format!(
        "cannot drop {what} because {} reads it, and a routine is not dropped by CASCADE; drop the \
         routine first or replace its body",
        routine.describe()
    ))
}

/// The relations `dropped` and `below` take away, and the views and materialized views that read
/// them, directly or through each other.
fn gone_with(
    engine: &dyn StorageEngine,
    txn: TxnId,
    dropped: column_deps::Dropped<'_>,
    below: &[nusadb_core::TableId],
) -> Result<Gone, Error> {
    let mut gone = Gone::default();
    let mut tables: Vec<nusadb_core::TableId> = Vec::new();
    match dropped {
        column_deps::Dropped::Table(id, schema, name) => {
            gone.add_table(id, schema, name);
            tables.push(id);
        },
        column_deps::Dropped::View(key, schema, name) => gone.add_view(key, schema, name),
    }
    for id in below {
        if let Some(table) = engine.lookup_table_by_id_as_of(txn, *id)? {
            gone.add_table(*id, &table.schema, &table.name);
            tables.push(*id);
        }
    }
    // The plain views reading each, transitively, and the materialized views recorded for them.
    let mut readers = column_deps::relation_dependents(engine, txn, dropped)?;
    for id in below {
        if let Some(table) = engine.lookup_table_by_id_as_of(txn, *id)? {
            readers.extend(column_deps::relation_dependents(
                engine,
                txn,
                column_deps::Dropped::Table(*id, &table.schema, &table.name),
            )?);
        }
    }
    for reader in readers {
        if reader.kind == "view" {
            let (written, bare) = crate::analyzer::split_qualified(&reader.key);
            let schema = object_schema::filed_in(engine, txn, object_schema::VIEW, &reader.key)?
                .unwrap_or_else(|| written.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned());
            gone.add_view(&reader.key, &schema, bare);
        } else if let Some(table) = matview_table(engine, txn, &reader.key)? {
            gone.add_table(table.id, &table.schema, &table.name);
            tables.push(table.id);
        }
    }
    let mut keys: Vec<String> = gone.views.iter().cloned().collect();
    if let column_deps::Dropped::View(key, ..) = dropped
        && !keys.iter().any(|k| k == key)
    {
        keys.push(key.to_owned());
    }
    let reads: Vec<matview_tables::Read<'_>> = keys
        .iter()
        .map(|key| matview_tables::Read::View(key))
        .collect();
    // Each walk covers every view it meets, so a table a walk met is not walked from again: a chain
    // of views is walked once, not once per view of it.
    let mut met: HashSet<nusadb_core::TableId> = HashSet::new();
    for read in reads
        .into_iter()
        .chain(tables.iter().map(|id| matview_tables::Read::Table(*id)))
    {
        if let matview_tables::Read::Table(id) = read
            && met.contains(&id)
        {
            continue;
        }
        for matview in matview_tables::dependents_closure(engine, txn, read, &mut |_| Ok(()))? {
            if met.insert(matview.table)
                && let Some(table) = engine.lookup_table_by_id_as_of(txn, matview.table)?
            {
                gone.add_table(table.id, &table.schema, &table.name);
            }
        }
    }
    Ok(gone)
}

/// How surely a stored definition reads a dropped object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// Its analysis or the record kept with it shows that it reads the object, or its text names
    /// the object, with its schema, where only a relation stands: `CASCADE` may drop it.
    Known,
    /// Only its text names the object: it refuses the drop, `CASCADE` or not.
    ByText,
}

/// The policies and triggers outside `gone` whose stored text reads one of its relations, and how
/// surely each does.
fn attached_reading(
    engine: &dyn StorageEngine,
    txn: TxnId,
    gone: &Gone,
) -> Result<Vec<(Dependent, Reading)>, Error> {
    let mut out = Vec::new();
    let spelled = |text: &str| {
        let lower = text.to_lowercase();
        gone.names
            .iter()
            .any(|(_, name)| lower.contains(&name.to_lowercase()))
    };
    for (schema, table, policy) in super::all_policies(engine, txn)? {
        if being_dropped(&schema) || gone.holds_table(&schema, &table) {
            continue;
        }
        let texts: Vec<&str> = [policy.using.as_deref(), policy.check.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        if !texts.iter().any(|t| spelled(t)) {
            continue;
        }
        let names = super::lookup_policy_bindings(engine, txn, &schema, &table, &policy)?;
        if let Some(how) = policy_reads(engine, txn, &schema, &table, &texts, names.as_ref(), gone)?
        {
            out.push((Dependent::Policy(schema, table, policy.name), how));
        }
    }
    for trig in super::trigger::triggers_with_records(engine, txn)? {
        if being_dropped(&trig.schema)
            || gone.holds_table(&trig.schema, &trig.table)
            || super::trigger::execute_function_target(&trig.action).is_some()
            || !spelled(&trig.action)
        {
            continue;
        }
        let tokens = crate::parser::significant_tokens(&trig.action);
        let mut how = None;
        for (schema, name) in &gone.names {
            if super::temp_schemas::is_temporary(engine, schema) {
                continue;
            }
            how = surer(
                how,
                record_reading(
                    &trig.action,
                    tokens.as_deref(),
                    trig.record.as_ref(),
                    Kind::Relation,
                    schema,
                    name,
                ),
            );
        }
        if let Some(how) = how {
            out.push((Dependent::Trigger(trig.schema, trig.table, trig.name), how));
        }
    }
    Ok(out)
}

/// Of two readings of one definition, the one that holds the drop up the more: a reading by text
/// alone refuses even `CASCADE`.
const fn surer(a: Option<Reading>, b: Option<Reading>) -> Option<Reading> {
    match (a, b) {
        (Some(Reading::ByText), _) | (_, Some(Reading::ByText)) => Some(Reading::ByText),
        (Some(Reading::Known), _) | (_, Some(Reading::Known)) => Some(Reading::Known),
        _ => None,
    }
}

/// What the predicate `sql` of a policy on `on`, whose unqualified names were bound as `names`
/// records, reads as its analysis finds it; `None` when it does not analyze now. Analyzed for what
/// it reads, never run: as the superuser, so no privilege or policy of the session changes what it
/// is found to read.
fn policy_text_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
    on: &TableSchema,
    sql: &str,
    names: Option<&crate::analyzer::NameBindings>,
) -> Option<crate::analyzer::DefinitionReads> {
    let (analyzed, reads) = crate::analyzer::recording_reads(|| {
        session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
            let catalog = ExecCatalog::new(engine, txn);
            crate::analyzer::stored_calls(
                crate::analyzer::StoredText::Policy {
                    sql,
                    table: on,
                    names: names.cloned(),
                },
                &catalog,
            )
            .0
        })
    });
    analyzed.is_ok().then_some(reads)
}

/// Whether, and how surely, the policy of `schema.table` whose predicates are `texts` and whose
/// names were bound as `names` records reads a relation of `gone`: as its analysis reads it, or,
/// when a predicate does not analyze now, as its text names it.
fn policy_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    texts: &[&str],
    names: Option<&crate::analyzer::NameBindings>,
    gone: &Gone,
) -> Result<Option<Reading>, Error> {
    let Some(on) = engine.lookup_table_as_of_in(txn, schema, table)? else {
        return Ok(None);
    };
    let mut how = None;
    for sql in texts {
        let hit = match policy_text_reads(engine, txn, &on, sql, names) {
            Some(reads) => (reads.tables.iter().any(|id| gone.tables.contains(id))
                || reads.views.iter().any(|key| gone.views.contains(key)))
            .then_some(Reading::Known),
            None => gone
                .names
                .iter()
                .any(|(schema, name)| {
                    definition_names(sql, names, (Kind::Relation, schema, name), None)
                })
                .then_some(Reading::ByText),
        };
        how = surer(how, hit);
    }
    Ok(how)
}

/// What kind of object a name of a stored text is looked for as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Relation,
    Sequence,
    Type,
    Function,
    Procedure,
}

impl Kind {
    /// Whether it is a function or a procedure, which a body names before `(`.
    const fn is_routine(self) -> bool {
        matches!(self, Self::Function | Self::Procedure)
    }
}

/// What a `DROP` takes away, for [`routines_reading`].
pub(super) enum Named<'a> {
    /// The relations of a dropped table or view.
    Relations(&'a Gone),
    /// One sequence, type or function: its kind, schema and bare name.
    One(Kind, &'a str, &'a str),
}

impl Named<'_> {
    /// Each object, as `(kind, schema, bare name)`.
    fn each(&self) -> Vec<(Kind, &str, &str)> {
        match self {
            Self::Relations(gone) => gone
                .names
                .iter()
                .map(|(s, n)| (Kind::Relation, s.as_str(), n.as_str()))
                .collect(),
            Self::One(kind, schema, name) => vec![(*kind, *schema, *name)],
        }
    }
}

/// A function's or procedure's body, as the drop checks read it.
struct RoutineText {
    /// `function` or `procedure`.
    kind: &'static str,
    schema: String,
    name: String,
    body: String,
    /// The body in lower case, which a dropped object's name is looked for in first.
    lower: String,
    /// The body's tokens, read the first time they are needed.
    tokens: std::cell::OnceCell<Option<Vec<sqlparser::tokenizer::Token>>>,
    /// The record as the catalog keeps it, decoded the first time it is needed: most bodies do not
    /// spell a dropped object's name, and theirs is never read.
    record_text: super::function::RecordText,
    record: std::cell::OnceCell<Option<crate::analyzer::RoutineNames>>,
}

impl RoutineText {
    fn record(&self) -> Option<&crate::analyzer::RoutineNames> {
        self.record
            .get_or_init(|| self.record_text.decode())
            .as_ref()
    }

    fn tokens(&self) -> Option<&[sqlparser::tokenizer::Token]> {
        self.tokens
            .get_or_init(|| crate::parser::significant_tokens(&self.body))
            .as_deref()
    }
}

/// Every function's and procedure's body, read once for a statement, and, while
/// `DROP SCHEMA ... CASCADE` runs, the bodies each word of them stands in, so each member the
/// statement drops reads only the bodies that spell its name.
struct RoutineTexts {
    txn: TxnId,
    all: Vec<RoutineText>,
    by_word: Option<std::collections::HashMap<String, Vec<usize>>>,
}

thread_local! {
    /// The [`RoutineTexts`] of the `DROP SCHEMA ... CASCADE` running on this thread: the statement
    /// drops no routine outside the schemas it drops, so they hold for the whole of it.
    static ROUTINE_TEXTS: RefCell<Option<std::rc::Rc<RoutineTexts>>> = const { RefCell::new(None) };
}

/// Whether `c` may stand in an unquoted name.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The bodies of every function and procedure: kept for the statement while
/// `DROP SCHEMA ... CASCADE` runs (see [`ROUTINE_TEXTS`]), read afresh otherwise.
///
/// # Errors
/// Propagates storage errors.
fn routine_texts(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<std::rc::Rc<RoutineTexts>, Error> {
    let dropping_schema = DROPPING_SCHEMAS.with(|s| !s.borrow().is_empty());
    if dropping_schema
        && let Some(kept) = ROUTINE_TEXTS.with(|r| r.borrow().clone())
        && kept.txn == txn
    {
        return Ok(kept);
    }
    let mut all = Vec::new();
    let functions = super::function::all_function_sources(engine, txn)?;
    let procedures = super::procedure::all_procedure_sources(engine, txn)?;
    let sources = functions
        .into_iter()
        .map(|f| ("function", f))
        .chain(procedures.into_iter().map(|p| ("procedure", p)));
    for (kind, source) in sources {
        all.push(RoutineText {
            kind,
            lower: source.body.to_lowercase(),
            schema: source.schema,
            name: source.name,
            body: source.body,
            tokens: std::cell::OnceCell::new(),
            record_text: source.record,
            record: std::cell::OnceCell::new(),
        });
    }
    let by_word = dropping_schema.then(|| {
        let mut by_word: std::collections::HashMap<String, Vec<usize>> =
            std::collections::HashMap::new();
        for (at, routine) in all.iter().enumerate() {
            for word in routine.lower.split(|c: char| !is_word_char(c)) {
                if word.is_empty() {
                    continue;
                }
                let places = by_word.entry(word.to_owned()).or_default();
                if places.last() != Some(&at) {
                    places.push(at);
                }
            }
        }
        by_word
    });
    let texts = std::rc::Rc::new(RoutineTexts { txn, all, by_word });
    if dropping_schema {
        ROUTINE_TEXTS.with(|r| *r.borrow_mut() = Some(std::rc::Rc::clone(&texts)));
    }
    Ok(texts)
}

impl RoutineTexts {
    /// The places in [`Self::all`] of the bodies that may spell `name`: those it stands in as a
    /// word when it is one and the bodies are indexed, else every body.
    fn spelling(&self, name: &str) -> Vec<usize> {
        let lower = name.to_lowercase();
        match &self.by_word {
            Some(by_word) if !lower.is_empty() && lower.chars().all(is_word_char) => {
                by_word.get(&lower).cloned().unwrap_or_default()
            },
            _ => (0..self.all.len())
                .filter(|at| self.all.get(*at).is_some_and(|r| r.lower.contains(&lower)))
                .collect(),
        }
    }
}

/// The functions and procedures outside the schemas being dropped whose body reads one of
/// `named`: by the record it keeps, or by its text naming it (see [`record_reading`]). An object of
/// a temporary schema is never one a routine reads: a routine never binds one, and its name is
/// another session's later.
fn routines_reading(
    engine: &dyn StorageEngine,
    txn: TxnId,
    named: &Named<'_>,
) -> Result<Vec<Dependent>, Error> {
    let objects: Vec<(Kind, &str, &str)> = named
        .each()
        .into_iter()
        .filter(|(_, schema, _)| !super::temp_schemas::is_temporary(engine, schema))
        .collect();
    if objects.is_empty() {
        return Ok(Vec::new());
    }
    let texts = routine_texts(engine, txn)?;
    let mut places: Vec<usize> = objects
        .iter()
        .flat_map(|(_, _, name)| texts.spelling(name))
        .collect();
    places.sort_unstable();
    places.dedup();
    let mut out = Vec::new();
    for routine in places.into_iter().filter_map(|at| texts.all.get(at)) {
        if being_dropped(&routine.schema)
            || (routine.kind == "function"
                && function_being_dropped(&routine.schema, &routine.name))
        {
            continue;
        }
        // A routine does not depend on itself.
        if objects
            .iter()
            .any(|(kind, s, n)| kind.is_routine() && *s == routine.schema && *n == routine.name)
        {
            continue;
        }
        let reads = objects.iter().any(|(kind, schema, name)| {
            routine.lower.contains(&name.to_lowercase())
                && record_reading(
                    &routine.body,
                    routine.tokens(),
                    routine.record(),
                    *kind,
                    schema,
                    name,
                )
                .is_some()
        });
        if reads {
            out.push(Dependent::Routine(
                routine.kind,
                routine.schema.clone(),
                routine.name.clone(),
            ));
        }
    }
    Ok(out)
}

/// Whether, and how surely, the routine body or trigger action `text` (its significant `tokens`,
/// `None` when it does not tokenize), whose names resolve by `record` (`None`: one kept without a
/// record, which reads an unqualified name in the default schema), names the object `name` of
/// `schema` of `kind`. With a record, only the record decides: the object it binds a name to, or
/// names as one the body reached ([`crate::analyzer::RoutineNames::reached`]), whether written
/// with its schema or not, is known, and a name it binds to nothing holds no drop, as a call binds
/// such a name later only to an object the routine's owner may vouch for. Without a record, the
/// name written with the schema where only a relation stands ([`Spelling::qualified_relation`]) is
/// known; written with the schema anywhere else, or alone (a relation's anywhere, another object's
/// the way an object of `kind` is spelled), it is a reading by text. Any mention of the name in
/// text that does not tokenize is a reading by text.
fn record_reading(
    text: &str,
    tokens: Option<&[sqlparser::tokenizer::Token]>,
    record: Option<&crate::analyzer::RoutineNames>,
    kind: Kind,
    schema: &str,
    name: &str,
) -> Option<Reading> {
    let reached = |(read, s, n): &(crate::analyzer::ReadKind, String, String)| {
        s == schema && n == name && reached_kind(*read) == kind
    };
    if let Some(record) = record
        && (bound_schema(&record.bindings, kind, name) == Some(schema)
            || record.reached.iter().any(reached))
    {
        return Some(Reading::Known);
    }
    let Some(tokens) = tokens else {
        // What text that does not tokenize reads is not known: any mention of the name holds the
        // drop up.
        return text
            .to_lowercase()
            .contains(&name.to_lowercase())
            .then_some(Reading::ByText);
    };
    if record.is_some() {
        return None;
    }
    let spelling = spelling(tokens, kind, schema, name);
    if spelling.qualified_relation {
        return Some(Reading::Known);
    }
    // Without a record, a relation's name written alone anywhere counts, wherever it stands.
    let written = if kind == Kind::Relation {
        spelling.bare
    } else {
        spelling.alone
    };
    let alone = written && schema == nusadb_core::PUBLIC_SCHEMA;
    (spelling.qualified || alone).then_some(Reading::ByText)
}

/// The [`Kind`] a kind of object a record names as reached is dropped as: every kind a record
/// names holds up the drop of its object.
const fn reached_kind(kind: crate::analyzer::ReadKind) -> Kind {
    use crate::analyzer::ReadKind;
    match kind {
        ReadKind::Relation => Kind::Relation,
        ReadKind::Sequence => Kind::Sequence,
        ReadKind::Function => Kind::Function,
        ReadKind::Type => Kind::Type,
        ReadKind::Procedure => Kind::Procedure,
    }
}

/// Whether the text `sql` of a view, materialized view or policy, whose unqualified names were
/// bound as `names` records (`None`: kept without a record), names the object `name` of `schema`
/// of `kind`: qualified with its schema, bound to it, or (a name the record does not hold) as one of
/// the default schema, where such a name of a type or of a definition without a record resolves.
/// A sequence is named by a definition whose record notes the sequences it names by identity
/// ([`crate::analyzer::NameBindings::identities_noted`]) when the note lists it as `current`, the
/// sequence of the name now, whatever the text spells; the text is read only for a definition
/// without such a note. A note of another sequence that had the name names nothing a drop could
/// break: the definition refuses to read the sequence of the name now.
fn definition_names(
    sql: &str,
    names: Option<&crate::analyzer::NameBindings>,
    (kind, schema, name): (Kind, &str, &str),
    current: Option<crate::analyzer::SequenceMark>,
) -> bool {
    if kind == Kind::Sequence
        && let Some(names) = names.filter(|names| names.identities_noted())
    {
        return names
            .identity_of(schema, name)
            .is_some_and(|noted| Some(noted) == current);
    }
    let bound = names.and_then(|names| bound_schema(names, kind, name));
    let default_named = bound.is_none()
        && schema == nusadb_core::PUBLIC_SCHEMA
        && (names.is_none() || kind == Kind::Type || kind == Kind::Function);
    let Some(tokens) = crate::parser::significant_tokens(sql) else {
        let (qualified, unqualified) = super::ddl::sql_mentions_table(sql, schema, name);
        return qualified
            || (unqualified
                && bound.map_or_else(
                    || default_named && spelled_as(sql, kind, name),
                    |b| b == schema,
                ));
    };
    let spelling = spelling(&tokens, kind, schema, name);
    // A sequence's name alone is a string literal a sequence function is given, never a word.
    let alone_where_bound = if kind == Kind::Sequence {
        spelling.alone
    } else {
        spelling.bare
    };
    spelling.qualified
        || bound.map_or_else(
            || default_named && spelling.alone,
            |b| b == schema && alone_where_bound,
        )
}

/// What the tokens of a stored text spell of one object.
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent findings of one scan, read separately"
)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Spelling {
    /// Its name written with its schema (in a string literal, for a sequence).
    qualified: bool,
    /// Its name written with its schema where only a relation stands: after `FROM`, `JOIN`, `INTO`,
    /// `UPDATE`, `TABLE`, `ONLY`, `USING` or `TRUNCATE`, or after a comma of a `FROM` list.
    qualified_relation: bool,
    /// Its name written alone the way an object of its kind is spelled: a relation where only a
    /// relation stands, a sequence as a string literal (`nextval('name')`), a type after `::` or
    /// `AS`, a function before `(`.
    alone: bool,
    /// Its name written alone anywhere, neither qualified nor a qualifier itself.
    bare: bool,
}

/// Whether the word token `token` is the name `name`: as written when quoted, ignoring case when
/// not.
fn word_is(token: Option<&sqlparser::tokenizer::Token>, name: &str) -> bool {
    match token {
        Some(sqlparser::tokenizer::Token::Word(word)) => {
            if word.quote_style.is_some() {
                word.value == name
            } else {
                word.value.to_lowercase() == name.to_lowercase()
            }
        },
        _ => false,
    }
}

/// Whether `token` is an unquoted keyword after which only a relation's name stands.
const fn before_relation(token: Option<&sqlparser::tokenizer::Token>) -> bool {
    use sqlparser::keywords::Keyword;
    matches!(token, Some(sqlparser::tokenizer::Token::Word(word))
    if word.quote_style.is_none()
        && matches!(
            word.keyword,
            Keyword::FROM
                | Keyword::JOIN
                | Keyword::INTO
                | Keyword::UPDATE
                | Keyword::TABLE
                | Keyword::ONLY
                | Keyword::USING
                | Keyword::TRUNCATE
        ))
}

/// Whether the comma at `comma` of `tokens` separates the relations of a `FROM` (or `USING`) list:
/// walking back over what is nested in parentheses, `FROM` or `USING` comes before any keyword
/// that starts another clause. The `ON` condition of a join is part of the list.
fn in_from_list(tokens: &[sqlparser::tokenizer::Token], comma: usize) -> bool {
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::Token;
    let mut depth = 0usize;
    for token in tokens.get(..comma).unwrap_or_default().iter().rev() {
        match token {
            Token::RParen => depth += 1,
            Token::LParen => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            },
            Token::SemiColon if depth == 0 => return false,
            Token::Word(word) if depth == 0 && word.quote_style.is_none() => match word.keyword {
                Keyword::FROM | Keyword::USING => return true,
                Keyword::SELECT
                | Keyword::WHERE
                | Keyword::SET
                | Keyword::VALUES
                | Keyword::GROUP
                | Keyword::ORDER
                | Keyword::HAVING
                | Keyword::RETURNING
                | Keyword::INTO
                | Keyword::LIMIT
                | Keyword::WINDOW => return false,
                _ => {},
            },
            _ => {},
        }
    }
    false
}

/// Whether the token at `at` of `tokens` stands where only a relation's name does.
fn relation_place(tokens: &[sqlparser::tokenizer::Token], at: Option<usize>) -> bool {
    let Some(at) = at else {
        return false;
    };
    let token = tokens.get(at);
    before_relation(token)
        || (matches!(token, Some(sqlparser::tokenizer::Token::Comma)) && in_from_list(tokens, at))
}

/// Whether the string literal at `at` of `tokens` is the whole sequence name a `nextval`,
/// `currval` or `setval` call is given: right after the call's opening parenthesis, or right inside
/// a `CAST` there, and followed by the call's end or next argument, or by `::` or `AS` casting it.
/// A literal anywhere else (`new.s = 'ids'`, a part of `'app.' || 'ids'`) names no sequence.
fn sequence_name_place(tokens: &[sqlparser::tokenizer::Token], at: usize) -> bool {
    use sqlparser::tokenizer::Token;
    let get = |n: usize| at.checked_sub(n).and_then(|i| tokens.get(i));
    let word = |t: Option<&Token>, w: &str| {
        matches!(t, Some(Token::Word(word)) if word.quote_style.is_none()
            && word.value.eq_ignore_ascii_case(w))
    };
    let function_at = |n: usize| {
        ["nextval", "currval", "setval"]
            .iter()
            .any(|f| word(get(n), f))
            && !matches!(get(n + 1), Some(Token::Period))
    };
    let open = |n: usize| matches!(get(n), Some(Token::LParen));
    let placed = open(1) && (function_at(2) || (word(get(2), "cast") && open(3) && function_at(4)));
    let next = tokens.get(at + 1);
    placed
        && (matches!(
            next,
            Some(Token::RParen | Token::Comma | Token::DoubleColon)
        ) || word(next, "as"))
}

/// What `tokens` spell of the object `name` of `schema` of `kind`. String literals, comments and
/// the words of other names are passed over: only a sequence is looked for in a literal, the way
/// `nextval('name')` names it ([`sequence_name_place`]).
fn spelling(
    tokens: &[sqlparser::tokenizer::Token],
    kind: Kind,
    schema: &str,
    name: &str,
) -> Spelling {
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::Token;
    let same = |written: &str, name: &str| {
        let written = written.trim();
        written
            .strip_prefix('"')
            .and_then(|w| w.strip_suffix('"'))
            .map_or_else(
                || written.to_lowercase() == name.to_lowercase(),
                |quoted| quoted == name,
            )
    };
    let mut out = Spelling::default();
    for (at, token) in tokens.iter().enumerate() {
        let back = |n: usize| at.checked_sub(n);
        let token_back = |n: usize| back(n).and_then(|i| tokens.get(i));
        let next = tokens.get(at + 1);
        if kind == Kind::Sequence
            && let Token::SingleQuotedString(text) = token
        {
            if !sequence_name_place(tokens, at) {
                continue;
            }
            match text.split('.').collect::<Vec<_>>().as_slice() {
                [n] if same(n, name) => out.alone = true,
                [s, n] if same(s, schema) && same(n, name) => out.qualified = true,
                _ => {},
            }
            continue;
        }
        if !word_is(Some(token), name) || matches!(next, Some(Token::Period)) {
            continue;
        }
        if matches!(token_back(1), Some(Token::Period)) {
            if word_is(token_back(2), schema)
                && !matches!(token_back(3), Some(Token::Period))
                && (!kind.is_routine() || matches!(next, Some(Token::LParen)))
            {
                out.qualified = true;
                out.qualified_relation |= kind == Kind::Relation && relation_place(tokens, back(3));
            }
            continue;
        }
        out.bare = true;
        out.alone |= match kind {
            Kind::Relation => relation_place(tokens, back(1)),
            Kind::Sequence => false,
            Kind::Type => {
                matches!(token_back(1), Some(Token::DoubleColon))
                    || matches!(token_back(1), Some(Token::Word(w))
                        if w.quote_style.is_none() && w.keyword == Keyword::AS)
            },
            Kind::Function | Kind::Procedure => matches!(next, Some(Token::LParen)),
        };
    }
    out
}

/// [`refuse_if_named`] for the routine `name` of `kind` (`function` or `procedure`), a member of
/// `schema` that `DROP SCHEMA ... CASCADE` drops.
///
/// # Errors
/// `2BP01` while a routine or a trigger outside the schema calls it; storage errors.
pub(super) fn refuse_member_routine(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: &str,
    schema: &str,
    name: &str,
) -> Result<(), Error> {
    let of = if kind == "procedure" {
        Kind::Procedure
    } else {
        Kind::Function
    };
    refuse_if_named(
        engine,
        txn,
        of,
        schema,
        name,
        &format!("{kind} {schema}.{name}()"),
    )
}

/// The schema `bindings` bind the unqualified `name` of `kind` to.
fn bound_schema<'b>(
    bindings: &'b crate::analyzer::NameBindings,
    kind: Kind,
    name: &str,
) -> Option<&'b str> {
    match kind {
        Kind::Relation => bindings.relation_schema(name),
        Kind::Sequence => bindings.sequence_schema(name),
        Kind::Type => bindings.type_schema(name),
        Kind::Function => bindings.function_schema(name),
        Kind::Procedure => None,
    }
}

/// Whether `sql` spells the unqualified `name` the way an object of `kind` is spelled: a sequence
/// as a quoted literal (`nextval('name')`), a type after `::` or `AS`, a function before `(`. A
/// relation's name is taken wherever it stands. Erring toward a match, as the drop then is refused
/// rather than a definition left reading what is made under the name later.
fn spelled_as(sql: &str, kind: Kind, name: &str) -> bool {
    if kind == Kind::Relation {
        return true;
    }
    let is_part = |c: char| c.is_alphanumeric() || c == '_';
    let (sql, name) = (sql.to_lowercase(), name.to_lowercase());
    let mut from = 0;
    while let Some(offset) = sql[from..].find(&name) {
        let at = from + offset;
        let end = at + name.len();
        let before = sql[..at].chars().next_back();
        let after = sql[end..].chars().next();
        if !before.is_some_and(is_part) && !after.is_some_and(is_part) {
            let head = sql[..at].trim_end_matches('"').trim_end();
            let tail = sql[end..].trim_start_matches('"').trim_start();
            let hit = match kind {
                Kind::Sequence => before == Some('\'') && after == Some('\''),
                Kind::Type => {
                    head.ends_with("::")
                        || head
                            .strip_suffix("as")
                            .is_some_and(|rest| !rest.chars().next_back().is_some_and(is_part))
                },
                Kind::Function | Kind::Procedure => tail.starts_with('('),
                Kind::Relation => true,
            };
            if hit {
                return true;
            }
        }
        from = end;
    }
    false
}

/// Refuse to drop the sequence or type (`kind`) `name` of `schema` while a view, a materialized
/// view, a policy, a trigger or a routine outside the schemas being dropped names it; for a
/// function, while a routine's body or a trigger's action calls it (the other definitions are
/// checked by [`super::routine_deps`]). `what` names it for the message. `CASCADE` drops none of them.
///
/// # Errors
/// `2BP01` naming a dependent; storage errors.
pub(super) fn refuse_if_named(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: Kind,
    schema: &str,
    name: &str,
    what: &str,
) -> Result<(), Error> {
    if super::temp_schemas::is_temporary(engine, schema) {
        return Ok(());
    }
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    if let Some(routine) = routines_reading(engine, txn, &Named::One(kind, schema, name))?.first() {
        return Err(routine_refusal(what, routine));
    }
    let Some(dependent) = definition_naming(engine, txn, kind, schema, name)? else {
        return Ok(());
    };
    Err(Error::DependentObjects(format!(
        "cannot drop {what} because {} depends on it; drop or change it first",
        dependent.describe()
    )))
}

/// The first view, materialized view, policy or trigger outside the schemas being dropped that
/// names the sequence or type (`kind`) `name` of `schema`; for a function, the first trigger whose
/// action calls it.
#[expect(
    clippy::too_many_lines,
    reason = "one pass per kind of definition, each a few lines, read in the order a drop names them"
)]
fn definition_naming(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: Kind,
    schema: &str,
    name: &str,
) -> Result<Option<Dependent>, Error> {
    let lower = name.to_lowercase();
    let spelled = |text: &str| text.to_lowercase().contains(&lower);
    if kind.is_routine() {
        for trig in super::trigger::triggers_with_records(engine, txn)? {
            if !being_dropped(&trig.schema)
                && super::trigger::execute_function_target(&trig.action).is_none()
                && spelled(&trig.action)
                && record_reading(
                    &trig.action,
                    crate::parser::significant_tokens(&trig.action).as_deref(),
                    trig.record.as_ref(),
                    kind,
                    schema,
                    name,
                )
                .is_some()
            {
                return Ok(Some(Dependent::Trigger(trig.schema, trig.table, trig.name)));
            }
        }
        return Ok(None);
    }
    let current = if kind == Kind::Sequence {
        super::sequence_id(engine, txn, schema, name)?
    } else {
        None
    };
    // Each definition is judged by what it holds first, from records read once for all of them;
    // the schema it is filed in is looked up only for one that names the object.
    let (views, bindings) = super::views_naming(engine, txn, name, &lower)?;
    for (key, def) in &views {
        let names = bindings.get(key);
        if (spelled(def) || names.is_some_and(crate::analyzer::NameBindings::identities_noted))
            && definition_names(def, names, (kind, schema, name), current)
        {
            let (written, _) = crate::analyzer::split_qualified(key);
            let home = object_schema::filed_in(engine, txn, object_schema::VIEW, key)?
                .unwrap_or_else(|| written.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned());
            if !being_dropped(&home) {
                return Ok(Some(Dependent::View(key.clone())));
            }
        }
    }
    let matviews = super::ddl::scan_text_catalog(engine, txn, MATVIEW_CATALOG, &[2])?;
    if !matviews.is_empty() {
        let mut names = super::matview_names_of_all(engine, txn)?;
        for row in matviews {
            if let [key, def] = row.as_slice() {
                if kind != Kind::Sequence && !spelled(def) {
                    continue;
                }
                let types = names.remove(key).unwrap_or_default();
                if definition_names(def, Some(&types), (kind, schema, name), current) {
                    let (home, _) = matview_parts(engine, txn, key)?;
                    if !being_dropped(&home) {
                        return Ok(Some(Dependent::MaterializedView(key.clone())));
                    }
                }
            }
        }
    }
    let policies = super::all_policies(engine, txn)?;
    let policy_records = if policies.is_empty() {
        super::PolicyRecords::default()
    } else {
        super::PolicyRecords::load(engine, txn)?
    };
    for (on_schema, table, policy) in policies {
        if being_dropped(&on_schema) {
            continue;
        }
        let names = policy_records.bindings(&on_schema, &table, &policy);
        let hit = [policy.using.as_deref(), policy.check.as_deref()]
            .into_iter()
            .flatten()
            .any(|sql| {
                (spelled(sql)
                    || names
                        .as_ref()
                        .is_some_and(crate::analyzer::NameBindings::identities_noted))
                    && definition_names(sql, names.as_ref(), (kind, schema, name), current)
            });
        if hit {
            return Ok(Some(Dependent::Policy(on_schema, table, policy.name)));
        }
    }
    for trig in super::trigger::triggers_with_records(engine, txn)? {
        if being_dropped(&trig.schema) {
            continue;
        }
        // A `WHEN` reads no relation and binds no type: a type it names by name alone is the
        // default schema's. A sequence is named by one whose record is complete when the record
        // holds it among what it reached, found by the analysis of the condition whatever the
        // spelling; by the text of one without a record.
        let when_hit = trig.when.as_deref().is_some_and(|when| {
            trig.when_kept
                .as_ref()
                .filter(|_| kind == Kind::Sequence)
                .map_or_else(
                    || spelled(when) && definition_names(when, None, (kind, schema, name), None),
                    |kept| {
                        kept.bindings.identity_of(schema, name).map_or_else(
                            || {
                                kept.reached.iter().any(|(read, s, n)| {
                                    *read == crate::analyzer::ReadKind::Sequence
                                        && s == schema
                                        && n == name
                                })
                            },
                            |noted| Some(noted) == current,
                        )
                    },
                )
        });
        let action_hit = super::trigger::execute_function_target(&trig.action).is_none()
            && spelled(&trig.action)
            && record_reading(
                &trig.action,
                crate::parser::significant_tokens(&trig.action).as_deref(),
                trig.record.as_ref(),
                kind,
                schema,
                name,
            )
            .is_some();
        if when_hit || action_hit {
            return Ok(Some(Dependent::Trigger(trig.schema, trig.table, trig.name)));
        }
    }
    Ok(None)
}

/// Hold, until the transaction ends, what a definition being made reads: each schema of `schemas`
/// shared, as a transaction making an object in it does, each table of `tables` shared and each
/// plain view of `views` by its shared lock. A `DROP` of one of them holds it exclusively before it
/// looks for what reads it, so of the two, the one that comes second fails with `40001`, and a
/// definition is never left reading what was dropped beside its making. One dropped by a
/// transaction that committed before the lock was taken is gone when read again, which is `40001`
/// too.
///
/// # Errors
/// `40001` as above; storage errors.
fn hold_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schemas: &[String],
    tables: &[nusadb_core::TableId],
    views: &[String],
) -> Result<(), Error> {
    let mut held_schemas: Vec<&str> = Vec::new();
    for schema in schemas {
        if schema != nusadb_core::PUBLIC_SCHEMA
            && !schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
            && !held_schemas.contains(&schema.as_str())
            && engine.lookup_schema(schema)?.is_some()
        {
            lock_schema(
                engine,
                txn,
                schema,
                nusadb_core::engine::RowLockMode::Shared,
            )?;
            held_schemas.push(schema);
        }
    }
    let mut held_tables = Vec::with_capacity(tables.len());
    for id in tables {
        if !held_tables.contains(id) && engine.lookup_table_by_id_as_of(txn, *id)?.is_some() {
            engine.lock_table(txn, *id, nusadb_core::engine::TableLockMode::AccessShare)?;
            held_tables.push(*id);
        }
    }
    for view in views {
        lock_view(engine, txn, view, nusadb_core::engine::RowLockMode::Shared)?;
    }
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    let conflict = || Error::from(nusadb_core::Error::SerializationConflict { txn });
    for schema in held_schemas {
        if engine.lookup_schema(schema)?.is_none() {
            return Err(conflict());
        }
    }
    for id in held_tables {
        if engine.lookup_table_by_id_as_of(txn, id)?.is_none() {
            return Err(conflict());
        }
    }
    for view in views {
        if load_view_def(engine, txn, VIEW_CATALOG, view)?.is_none() {
            return Err(conflict());
        }
    }
    Ok(())
}

/// [`hold_reads`] for a routine body or a trigger action `text` being kept with the record
/// `names`: the schemas the record names and the body names qualified, and the tables and views
/// the record binds a name to or the body names with their schema.
///
/// # Errors
/// `40001` while one of them is being dropped, or was dropped since this transaction began;
/// storage errors.
pub(super) fn hold_what_text_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    text: &str,
    names: &crate::analyzer::RoutineNames,
) -> Result<(), Error> {
    use sqlparser::tokenizer::Token;
    let mut schemas = names.schemas();
    let mut relations: Vec<(String, String)> = names
        .bindings
        .relations()
        .iter()
        .map(|(name, schema)| (schema.clone(), name.clone()))
        .collect();
    if let Some(tokens) = crate::parser::significant_tokens(text) {
        let written = |token: Option<&Token>| match token {
            Some(Token::Word(word)) if word.quote_style.is_some() => Some(word.value.clone()),
            Some(Token::Word(word)) => Some(word.value.to_lowercase()),
            _ => None,
        };
        for at in 0..tokens.len() {
            if at > 0 && matches!(tokens.get(at - 1), Some(Token::Period)) {
                continue;
            }
            if let (Some(schema), Some(Token::Period), Some(name)) = (
                written(tokens.get(at)),
                tokens.get(at + 1),
                written(tokens.get(at + 2)),
            ) {
                if !schemas.contains(&schema) {
                    schemas.push(schema.clone());
                }
                relations.push((schema, name));
            }
        }
    }
    let mut tables = Vec::new();
    let mut views = Vec::new();
    for (schema, name) in relations {
        if crate::analyzer::distrusted_schema(&schema).is_some()
            || schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
        {
            continue;
        }
        if let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name)? {
            tables.push(table.id);
        } else {
            let key = crate::analyzer::qualified_display(&schema, &name);
            if load_view_def(engine, txn, VIEW_CATALOG, &key)?.is_some() && !views.contains(&key) {
                views.push(key);
            }
        }
    }
    hold_reads(engine, txn, &schemas, &tables, &views)
}

/// [`hold_reads`] for the policy being made on `schema.table` with the predicates `texts`, whose
/// unqualified names were bound as `names` records: the tables and views its analysis reads, and
/// their schemas.
///
/// # Errors
/// `40001` while one of them is being dropped, or was dropped since this transaction began;
/// storage errors.
pub(super) fn hold_what_a_policy_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    texts: &[&str],
    names: &crate::analyzer::NameBindings,
) -> Result<(), Error> {
    let Some(on) = engine.lookup_table_as_of_in(txn, schema, table)? else {
        return Ok(());
    };
    let mut schemas = Vec::new();
    let mut tables = Vec::new();
    let mut views = Vec::new();
    for sql in texts {
        let Some(reads) = policy_text_reads(engine, txn, &on, sql, Some(names)) else {
            continue;
        };
        for id in reads.tables {
            if let Some(read) = engine.lookup_table_by_id_as_of(txn, id)? {
                schemas.push(read.schema);
                tables.push(id);
            }
        }
        for key in reads.views {
            let (written, _) = crate::analyzer::split_qualified(&key);
            let home = object_schema::filed_in(engine, txn, object_schema::VIEW, &key)?
                .unwrap_or_else(|| written.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned());
            schemas.push(home);
            if !views.contains(&key) {
                views.push(key);
            }
        }
    }
    hold_reads(engine, txn, &schemas, &tables, &views)
}

#[cfg(test)]
mod tests {
    use super::{Kind, spelled_as};

    #[test]
    fn a_name_is_spelled_as_its_kind_is() {
        assert!(spelled_as("nextval('ids')", Kind::Sequence, "ids"));
        assert!(!spelled_as("SELECT ids FROM t", Kind::Sequence, "ids"));
        assert!(spelled_as("'ok'::mood = m", Kind::Type, "mood"));
        assert!(spelled_as("CAST(x AS mood)", Kind::Type, "mood"));
        assert!(!spelled_as("SELECT mood FROM t", Kind::Type, "mood"));
        assert!(!spelled_as("SELECT x AS moods FROM t", Kind::Type, "mood"));
        assert!(spelled_as("SELECT helper (1)", Kind::Function, "helper"));
        assert!(!spelled_as(
            "SELECT helper FROM t",
            Kind::Function,
            "helper"
        ));
        assert!(spelled_as("SELECT flags", Kind::Relation, "flags"));
    }

    /// Only a literal that is the whole name a sequence function is given names a sequence.
    #[test]
    fn a_sequence_is_named_by_the_literal_a_sequence_function_is_given() {
        let names = |sql: &str| {
            let tokens = crate::parser::significant_tokens(sql).expect("tokens");
            let found = super::spelling(&tokens, Kind::Sequence, "app", "ids");
            found.alone || found.qualified
        };
        for sql in [
            "nextval('ids')",
            "setval('app.ids', 5)",
            "nextval('ids'::regclass)",
            "nextval(CAST('app.ids' AS regclass))",
        ] {
            assert!(names(sql), "{sql}");
        }
        for sql in [
            "NEW.s = 'ids'",
            "lower('IDS') <> 'app.ids'",
            "nextval('ids' || 'x')",
            "x.nextval('ids')",
            "nextval(lower('ids'))",
        ] {
            assert!(!names(sql), "{sql}");
        }
    }
}
