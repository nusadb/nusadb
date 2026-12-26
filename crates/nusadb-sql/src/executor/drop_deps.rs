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
        DROPPING_SCHEMAS.with(|s| {
            s.borrow_mut().pop();
        });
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

/// The policies and triggers outside `gone` whose stored text reads one of its relations.
fn attached_reading(
    engine: &dyn StorageEngine,
    txn: TxnId,
    gone: &Gone,
) -> Result<Vec<Dependent>, Error> {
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
        if policy_reads(engine, txn, &schema, &table, &texts, names.as_ref(), gone)? {
            out.push(Dependent::Policy(schema, table, policy.name));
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
        if gone.names.iter().any(|(schema, name)| {
            !super::temp_schemas::is_temporary(engine, schema)
                && record_names(
                    &trig.action,
                    trig.record.as_ref(),
                    Kind::Relation,
                    schema,
                    name,
                )
        }) {
            out.push(Dependent::Trigger(trig.schema, trig.table, trig.name));
        }
    }
    Ok(out)
}

/// Whether the policy of `schema.table` whose predicates are `texts` and whose names were bound as
/// `names` record reads a relation of `gone`: as its analysis reads it, or, when a predicate does
/// not analyze now, as its text names it.
fn policy_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    texts: &[&str],
    names: Option<&crate::analyzer::NameBindings>,
    gone: &Gone,
) -> Result<bool, Error> {
    let Some(on) = engine.lookup_table_as_of_in(txn, schema, table)? else {
        return Ok(false);
    };
    for sql in texts {
        // Analyzed for what it reads, never run: as the superuser, so no privilege or policy of the
        // role dropping the object changes what the text is found to read.
        let (analyzed, reads) = crate::analyzer::recording_reads(|| {
            session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
                let catalog = ExecCatalog::new(engine, txn);
                crate::analyzer::stored_calls(
                    crate::analyzer::StoredText::Policy {
                        sql,
                        table: &on,
                        names: names.cloned(),
                    },
                    &catalog,
                )
                .0
            })
        });
        let hit = if analyzed.is_ok() {
            reads.tables.iter().any(|id| gone.tables.contains(id))
                || reads.views.iter().any(|key| gone.views.contains(key))
        } else {
            gone.names
                .iter()
                .any(|(schema, name)| definition_names(sql, names, Kind::Relation, schema, name))
        };
        if hit {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What kind of object a name of a stored text is looked for as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Relation,
    Sequence,
    Type,
    Function,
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

/// The functions and procedures outside the schemas being dropped whose body reads one of
/// `named`: by the record it keeps, or by its text naming it qualified. An object of a temporary
/// schema is never one a routine reads: a routine never binds one, and its name is another
/// session's later.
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
    let reads = |body: &str, record: Option<&crate::analyzer::RoutineNames>| {
        let lower = body.to_lowercase();
        objects.iter().any(|(kind, schema, name)| {
            lower.contains(&name.to_lowercase()) && record_names(body, record, *kind, schema, name)
        })
    };
    let mut out = Vec::new();
    for f in super::function::all_functions(engine, txn)? {
        if being_dropped(&f.schema) || function_being_dropped(&f.schema, &f.name) {
            continue;
        }
        // A function does not depend on itself.
        if objects
            .iter()
            .any(|(kind, s, n)| *kind == Kind::Function && *s == f.schema && *n == f.name)
        {
            continue;
        }
        if reads(&f.body, f.record.as_ref()) {
            out.push(Dependent::Routine("function", f.schema, f.name));
        }
    }
    for p in super::procedure::all_procedures(engine, txn)? {
        if being_dropped(&p.schema) {
            continue;
        }
        if reads(&p.body, p.record()) {
            out.push(Dependent::Routine(
                "procedure",
                p.schema.clone(),
                p.name.clone(),
            ));
        }
    }
    Ok(out)
}

/// Whether the routine body or trigger action `text`, whose names resolve by `record` (`None`: one
/// kept without a record, which reads an unqualified name in the default schema), names the object
/// `name` of `schema` of `kind`: qualified with its schema, or bound to it by the record.
fn record_names(
    text: &str,
    record: Option<&crate::analyzer::RoutineNames>,
    kind: Kind,
    schema: &str,
    name: &str,
) -> bool {
    let (qualified, unqualified) = super::ddl::sql_mentions_table(text, schema, name);
    if qualified {
        return true;
    }
    record.map_or_else(
        || unqualified && schema == nusadb_core::PUBLIC_SCHEMA && spelled_as(text, kind, name),
        |record| bound_schema(&record.bindings, kind, name) == Some(schema),
    )
}

/// Whether the text `sql` of a view, materialized view or policy, whose unqualified names were
/// bound as `names` records (`None`: kept without a record), names the object `name` of `schema`
/// of `kind`: qualified with its schema, bound to it, or (a name the record does not hold) as one of
/// the default schema, where such a name of a type or of a definition without a record resolves.
fn definition_names(
    sql: &str,
    names: Option<&crate::analyzer::NameBindings>,
    kind: Kind,
    schema: &str,
    name: &str,
) -> bool {
    let (qualified, unqualified) = super::ddl::sql_mentions_table(sql, schema, name);
    if qualified {
        return true;
    }
    if !unqualified {
        return false;
    }
    names
        .and_then(|names| bound_schema(names, kind, name))
        .map_or_else(
            || {
                schema == nusadb_core::PUBLIC_SCHEMA
                    && (names.is_none() || kind == Kind::Type || kind == Kind::Function)
                    && spelled_as(sql, kind, name)
            },
            |bound| bound == schema,
        )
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
    refuse_if_named(
        engine,
        txn,
        Kind::Function,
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
                Kind::Function => tail.starts_with('('),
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
fn definition_naming(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: Kind,
    schema: &str,
    name: &str,
) -> Result<Option<Dependent>, Error> {
    let lower = name.to_lowercase();
    let spelled = |text: &str| text.to_lowercase().contains(&lower);
    if kind == Kind::Function {
        for trig in super::trigger::triggers_with_records(engine, txn)? {
            if !being_dropped(&trig.schema)
                && super::trigger::execute_function_target(&trig.action).is_none()
                && spelled(&trig.action)
                && record_names(&trig.action, trig.record.as_ref(), kind, schema, name)
            {
                return Ok(Some(Dependent::Trigger(trig.schema, trig.table, trig.name)));
            }
        }
        return Ok(None);
    }
    let bindings = super::view_bindings(engine, txn)?;
    for row in super::ddl::scan_text_catalog(engine, txn, VIEW_CATALOG, &[2])? {
        if let [key, def] = row.as_slice() {
            let (written, _) = crate::analyzer::split_qualified(key);
            let home = object_schema::filed_in(engine, txn, object_schema::VIEW, key)?
                .unwrap_or_else(|| written.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned());
            if !being_dropped(&home)
                && spelled(def)
                && definition_names(def, bindings.get(key), kind, schema, name)
            {
                return Ok(Some(Dependent::View(key.clone())));
            }
        }
    }
    for row in super::ddl::scan_text_catalog(engine, txn, MATVIEW_CATALOG, &[2])? {
        if let [key, def] = row.as_slice() {
            let (home, _) = matview_parts(engine, txn, key)?;
            if being_dropped(&home) || !spelled(def) {
                continue;
            }
            let types = super::matview_types(engine, txn, key)?;
            if definition_names(def, Some(&types), kind, schema, name) {
                return Ok(Some(Dependent::MaterializedView(key.clone())));
            }
        }
    }
    for (on_schema, table, policy) in super::all_policies(engine, txn)? {
        if being_dropped(&on_schema) {
            continue;
        }
        let names = super::lookup_policy_bindings(engine, txn, &on_schema, &table, &policy)?;
        let hit = [policy.using.as_deref(), policy.check.as_deref()]
            .into_iter()
            .flatten()
            .any(|sql| spelled(sql) && definition_names(sql, names.as_ref(), kind, schema, name));
        if hit {
            return Ok(Some(Dependent::Policy(on_schema, table, policy.name)));
        }
    }
    for trig in super::trigger::triggers_with_records(engine, txn)? {
        if being_dropped(&trig.schema) {
            continue;
        }
        // A `WHEN` reads no relation and binds no type: a type it names by name alone is the
        // default schema's.
        let when_hit = trig
            .when
            .as_deref()
            .is_some_and(|when| spelled(when) && definition_names(when, None, kind, schema, name));
        let action_hit = super::trigger::execute_function_target(&trig.action).is_none()
            && spelled(&trig.action)
            && record_names(&trig.action, trig.record.as_ref(), kind, schema, name);
        if when_hit || action_hit {
            return Ok(Some(Dependent::Trigger(trig.schema, trig.table, trig.name)));
        }
    }
    Ok(None)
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
}
