//! Records for the routines and trigger actions an earlier release made.
//!
//! A routine, and a trigger's action statement, made by this release keeps a record of what its
//! names resolve to and of the owner of every schema it names ([`crate::analyzer::RoutineNames`]).
//! One an earlier release made keeps none, so what it reads would depend on what is made under its
//! names later, by anyone allowed to. The first time this release opens a database as a primary,
//! [`record_legacy_routines`] gives each of them its record, made the way `CREATE` makes one: its
//! body is analyzed under the path it resolves through (the default path, `"$user", public`, read
//! for its owner, or the table's owner for a trigger), each name is bound to what it resolves to
//! then, and the owner of each schema it names is noted. What exists at that moment is trusted, as
//! the body read it before the upgrade, whoever made it. A binding of an unqualified name to an
//! object that neither the routine's owner nor a superuser owns, in whatever schema, is kept and
//! listed in `information_schema.nusadb_routine_foreign_reads` for review: it may
//! be an object another role made under a name the body reads, which callers read before the
//! upgrade too. A name that resolves to nothing then is looked up at each call, as any name a
//! routine made now leaves unbound, and read only when its owner may vouch for the object found
//! (see [`crate::analyzer::RoutineNames::reached`]). A body that does not read as SQL is frozen: every
//! call is refused until it is replaced. A record of an earlier form this release wrote (one that
//! did not note every schema its text names) is completed the same way, keeping what it holds.

use nusadb_core::{StorageEngine, TxnId};

use crate::analyzer::{BodyReads, Frozen, NameBindings, ReadKind, RoutineNames};
use crate::ast;
use crate::error::Error;

use super::session_ctx;

/// Give every routine and trigger action an earlier release made a record of what it reads.
///
/// Every record of an earlier form is completed the same way (see the module docs). Run as a
/// database opens, before any session; returns a line for each routine or trigger left frozen now,
/// and one line counting those given bindings to objects of other roles, the ones handled at an
/// earlier open left out. Opening again finds nothing left to do.
///
/// Once the records are kept, the database is marked as noted by this release, in a transaction of
/// its own. That mark only decides whether what an earlier release changes later is reported as
/// changed; nothing is read or refused by it. So a mark that cannot be written (the
/// engine is out of the memory its limits give it) is a line of its own, not a failed open, and the
/// next open tries again.
///
/// # Errors
/// Storage errors; the transaction is rolled back and nothing is recorded.
pub fn record_legacy_routines(engine: &dyn StorageEngine) -> Result<Vec<String>, Error> {
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    // No owner row is written while the records are completed: the owner catalog is read once.
    let outcome = session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
        crate::rbac::with_owner_snapshot(engine, txn, || record_all(engine, txn))
    });
    let mut lines = match outcome {
        Ok(lines) => {
            super::deferred::commit(engine, txn)?;
            lines
        },
        Err(e) => {
            let _ = super::deferred::rollback(engine, txn);
            return Err(e);
        },
    };
    if let Err(e) = mark_noted(engine) {
        lines.push(format!(
            "could not mark the database as noted by this release ({e}); a definition an earlier \
             release changes before the next open that marks it is noted as one made before the \
             upgrade, not reported as changed"
        ));
    }
    Ok(lines)
}

/// [`super::seq_identity::mark_noted`] in a transaction of its own, committed when it wrote.
///
/// # Errors
/// Storage errors; the transaction is rolled back.
fn mark_noted(engine: &dyn StorageEngine) -> Result<(), Error> {
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    let outcome = session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
        super::seq_identity::mark_noted(engine, txn)
    });
    match outcome {
        Ok(()) => super::deferred::commit(engine, txn),
        Err(e) => {
            let _ = super::deferred::rollback(engine, txn);
            Err(e)
        },
    }
}

/// The work of [`record_legacy_routines`] under `txn`.
///
/// # Errors
/// Propagates storage errors.
fn record_all(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<String>, Error> {
    {
        // A record of who made a sequence that an earlier release dropped is removed first, so
        // that no sequence is read as the one it records.
        super::seq_identity::collect_makers(engine, txn)?;
        // Once this release has noted the database, whatever an earlier release made or changed
        // since is reported with each sequence it reads.
        let revisited = super::seq_identity::noted_before(engine, txn)?;
        let mut lines = super::function::record_legacy_functions(engine, txn, revisited)?;
        lines.extend(super::procedure::record_legacy_procedures(
            engine, txn, revisited,
        )?);
        lines.extend(super::trigger::record_legacy_triggers(
            engine, txn, revisited,
        )?);
        lines.extend(super::seq_identity::record_legacy_definitions(
            engine, txn, revisited,
        )?);
        let foreign = lines
            .iter()
            .filter(|line| line.starts_with(FOREIGN_LINE))
            .count();
        lines.retain(|line| !line.starts_with(FOREIGN_LINE));
        if foreign > 0 {
            lines.push(format!(
                "{foreign} routines and triggers an earlier release made read objects of other \
                 roles by unqualified names, kept as they were read before; review them in \
                 information_schema.nusadb_routine_foreign_reads"
            ));
        }
        Ok(lines)
    }
}

/// How many records of a kind a pass completes between two progress lines.
const REPORT_EVERY: usize = 1000;

/// Log, every [`REPORT_EVERY`] records, how many of the `total` records of `kind` (`functions`)
/// the pass has completed before the one at `done`, so an open over many routines is seen working.
pub(super) fn note_progress(kind: &str, done: usize, total: usize) {
    if done > 0 && done.is_multiple_of(REPORT_EVERY) {
        tracing::info!(
            done,
            total,
            "recorded what {done} of {total} {kind} of an earlier release read"
        );
    }
}

/// The start of the line [`completed`] gives for a routine bound to objects of other roles, counted
/// by [`record_legacy_routines`]: a NUL, which no message starts with.
const FOREIGN_LINE: &str = "\u{0}foreign";

/// A routine body or trigger action to be given its record.
pub(super) struct Legacy<'a> {
    /// The record it keeps already, of an earlier form; `None` when an earlier release made it.
    pub base: Option<RoutineNames>,
    /// The path it resolves its names through when `base` keeps none.
    pub default_path: Vec<String>,
    /// Its text: the body, or the action statement.
    pub text: &'a str,
    /// Whether the text parses as what it is: a body that does not is frozen
    /// ([`Frozen::Unreadable`]).
    pub parses: bool,
    /// The routine or trigger as a message names it (`function f()`).
    pub label: String,
    /// The role it runs its body for: the routine's owner, or the owner of the trigger's table.
    pub owner: String,
    /// The schema of a routine an earlier release made, where a sequence its body names without a
    /// schema is looked for when its path does not find one ([`completed`]); `None` for a trigger.
    pub home: Option<&'a str>,
    /// Whether this release noted the database before
    /// ([`super::seq_identity::noted_before`]): the record was made or changed since by an
    /// earlier release, and each sequence the text reads is reported ([`completed`]).
    pub revisited: bool,
}

/// The record `legacy` keeps from now on, its body analyzed by `analyze` under the path given to
/// it, as its kind's `CREATE` analyzes it; with it, the line naming it when it is frozen, or a line
/// starting with `FOREIGN_LINE` when it is bound to objects of other roles, and a line for each
/// sequence bound in its own schema. A routine an earlier release made read a sequence its body
/// names without a schema through the search path of whoever called it; when its path now finds
/// none of the name, the sequence of the routine's own schema is bound, where an earlier release
/// read one for a column default of a table in that schema.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn completed(
    engine: &dyn StorageEngine,
    txn: TxnId,
    mut legacy: Legacy<'_>,
    analyze: impl FnOnce(&[String]) -> Result<(NameBindings, BodyReads), Error>,
) -> Result<(RoutineNames, Vec<String>), Error> {
    let made_earlier = legacy.base.is_none();
    let (path, base_bindings, noted) = match legacy.base.take() {
        Some(base) => (base.path, base.bindings, base.owners),
        None => (
            std::mem::take(&mut legacy.default_path),
            NameBindings::default(),
            Vec::new(),
        ),
    };
    let mut kept_path = Vec::with_capacity(path.len());
    for schema in &path {
        if !schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
            && super::function::schema_exists(engine, schema)?
        {
            kept_path.push(schema.clone());
        }
    }
    let (found, reads) = analyze(&kept_path)?;
    let mut found = found.without_temporary();
    let mut bindings = base_bindings.merged(&found).without_temporary();
    let mut lines = Vec::new();
    if made_earlier && let Some(home) = legacy.home {
        let at_home = bind_home_sequences(engine, txn, &legacy, home, &mut bindings, &mut lines)?;
        found = found.merged(&at_home);
    }
    if bindings.binds_types_outside_default() {
        super::object_schema::mark_schema_type_names(engine, txn)?;
    }
    let reached = super::function::reached_unbound(&reads.found, &bindings, |_| false);
    let mut names = RoutineNames {
        bindings,
        path: kept_path,
        qualified: reads.schemas,
        reached,
        ..Default::default()
    };
    let (owners, unreadable) =
        super::function::noted_owners(engine, txn, &names, legacy.text, &noted)?;
    names.owners = owners;
    names.qualified = Vec::new();
    if unreadable.is_some() || !legacy.parses {
        names.frozen = Some(Frozen::Unreadable);
    }
    // What its names without a schema were bound to of other roles, counted apart.
    let unqualified = if names.frozen.is_none() {
        foreign_bindings(engine, txn, &found, &legacy.owner)?
    } else {
        Vec::new()
    };
    if names.frozen.is_none() {
        names.foreign.clone_from(&unqualified);
        if legacy.revisited {
            revisited_sequences(
                engine,
                txn,
                &legacy,
                &found,
                &reads.found,
                &mut names,
                &mut lines,
            )?;
        }
    }
    let line = names.frozen_message(&legacy.label).map_or_else(
        || {
            (!unqualified.is_empty()).then(|| {
                format!(
                    "{FOREIGN_LINE}{} reads {}",
                    legacy.label,
                    unqualified.join(", ")
                )
            })
        },
        |(message, _)| Some(message),
    );
    lines.extend(line);
    Ok((names, lines))
}

/// Report each sequence the text of `legacy`, made or changed by an earlier release since this
/// release noted the database, reads now: those its names without a schema were bound to
/// (`found`), and those it names with one (`reads`). One that neither its owner nor a superuser
/// owns is listed in `names` for review, however the text names it.
///
/// # Errors
/// Propagates storage errors.
fn revisited_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    legacy: &Legacy<'_>,
    found: &NameBindings,
    reads: &[(ReadKind, String, String)],
    names: &mut RoutineNames,
    lines: &mut Vec<String>,
) -> Result<(), Error> {
    let owned = if legacy.home.is_some() {
        "routine"
    } else {
        "table"
    };
    let mut read: Vec<(String, String)> = Vec::new();
    let named = found
        .sequences()
        .iter()
        .map(|(name, schema)| (schema.to_owned(), name.to_owned()));
    let qualified = reads
        .iter()
        .filter(|(kind, schema, _)| {
            *kind == ReadKind::Sequence && !schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
        })
        .map(|(_, schema, name)| (schema.clone(), name.clone()));
    for sequence in named.chain(qualified) {
        if !read.contains(&sequence) {
            read.push(sequence);
        }
    }
    for (schema, name) in read {
        let foreign = super::seq_identity::revisited_read(
            engine,
            txn,
            (&schema, &name),
            (&legacy.owner, owned),
            &legacy.label,
            lines,
        )?;
        let shown = format!("{} {schema}.{name}", ReadKind::Sequence.word());
        if foreign && !names.foreign.contains(&shown) {
            names.foreign.push(shown);
        }
    }
    Ok(())
}

/// Bind in `bindings` each sequence the body of the routine `legacy` of the schema `home` names
/// without a schema that `bindings` do not bind, to the sequence of the name in `home`, when there
/// is one (see [`completed`]), noting a line in `lines` for each, which names the sequence's owner
/// when neither the routine's owner nor a superuser owns it. Gives what it bound, so that such a
/// sequence is listed for review as one of another role.
///
/// # Errors
/// Propagates storage errors.
fn bind_home_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    legacy: &Legacy<'_>,
    home: &str,
    bindings: &mut NameBindings,
    lines: &mut Vec<String>,
) -> Result<NameBindings, Error> {
    let mut bound = NameBindings::default();
    if home == nusadb_core::PUBLIC_SCHEMA || home.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Ok(bound);
    }
    let label = &legacy.label;
    let mut names = Vec::new();
    // A body that does not tokenize names nothing to bind.
    let _ = crate::parser::rewrite_sequence_names(legacy.text, &mut |written| {
        if let Some([name]) = super::coldefault::sequence_text_parts(written).as_deref()
            && !names.contains(name)
        {
            names.push(name.clone());
        }
        Ok(written.to_owned())
    });
    for name in names {
        if bindings.sequence_schema(&name).is_none()
            && super::sequence_in(engine, txn, home, &name)?
        {
            bindings.bind_sequence(&name, home);
            bound.bind_sequence(&name, home);
            let whose = foreign_owner(
                engine,
                txn,
                ast::ObjectKind::Sequence,
                &super::function::routine_key(home, &name),
                &legacy.owner,
            )?
            .map(|owner| {
                format!(
                    ", which {owner} owns, not the routine's owner; it is listed in \
                     information_schema.nusadb_routine_foreign_reads"
                )
            })
            .unwrap_or_default();
            lines.push(format!(
                "{label} reads the sequence {name} it names without a schema as {home}.{name}, the \
                 one of its own schema{whose}"
            ));
        }
    }
    Ok(bound)
}

/// The owner of the object `key` of `kind` when neither `owner` nor a superuser is it: a role whose
/// object a routine or trigger of `owner` was bound to as the database was upgraded.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn foreign_owner(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ast::ObjectKind,
    key: &str,
    owner: &str,
) -> Result<Option<String>, Error> {
    let object_owner = crate::rbac::object_owner(engine, txn, kind, key)?;
    if object_owner == owner
        || crate::rbac::ResolvedSession::resolve(engine, txn, &object_owner)?.is_superuser()
    {
        return Ok(None);
    }
    Ok(Some(object_owner))
}

/// Each object an unqualified name of the body resolves to now (`found`) that neither `owner` nor a
/// superuser owns, as a message names it (`table public.cfg`), whatever schema it is in: who owns
/// the schema does not say who made the object in it.
///
/// # Errors
/// Propagates storage errors.
fn foreign_bindings(
    engine: &dyn StorageEngine,
    txn: TxnId,
    found: &NameBindings,
    owner: &str,
) -> Result<Vec<String>, Error> {
    let mut superusers: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut trusted = |role: &str| -> Result<bool, Error> {
        if role == owner {
            return Ok(true);
        }
        if let Some(known) = superusers.get(role) {
            return Ok(*known);
        }
        let superuser = crate::rbac::ResolvedSession::resolve(engine, txn, role)?.is_superuser();
        superusers.insert(role.to_owned(), superuser);
        Ok(superuser)
    };
    let routine_key = super::function::routine_key;
    let mut foreign = Vec::new();
    let mut check = |kind: ReadKind,
                     object_kind: ast::ObjectKind,
                     key: String,
                     schema: &str,
                     name: &str|
     -> Result<(), Error> {
        let object_owner = crate::rbac::object_owner(engine, txn, object_kind, &key)?;
        if !trusted(&object_owner)? {
            let shown = format!("{schema}.{name}");
            foreign.push(match kind {
                ReadKind::Function | ReadKind::Procedure => format!("{} {shown}()", kind.word()),
                _ => format!("{} {shown}", kind.word()),
            });
        }
        Ok(())
    };
    for (name, schema) in found.relations() {
        check(
            ReadKind::Relation,
            ast::ObjectKind::Table,
            format!("{schema}.{name}"),
            schema,
            name,
        )?;
    }
    for (name, schema) in found.sequences() {
        check(
            ReadKind::Sequence,
            ast::ObjectKind::Sequence,
            routine_key(schema, name),
            schema,
            name,
        )?;
    }
    for (name, schema) in found.functions() {
        check(
            ReadKind::Function,
            ast::ObjectKind::Function,
            routine_key(schema, name),
            schema,
            name,
        )?;
    }
    Ok(foreign)
}

/// Whether `body`, a NusaScript block or a list of SQL statements, parses.
pub(super) fn script_parses(body: &str) -> bool {
    if crate::parser::is_script(body) {
        crate::parser::parse_script(body).is_ok()
    } else {
        crate::parser::parse_statements(body).is_ok()
    }
}

/// Why calls of a routine or firing of a trigger whose record is `names` (`None`: it keeps none)
/// are refused, as `information_schema.nusadb_frozen_routines` gives it; `None` when they are not.
fn frozen_reason(names: Option<&RoutineNames>) -> Option<String> {
    match names {
        None => Some("not checked yet".to_owned()),
        Some(names) => match names.frozen.as_ref()? {
            Frozen::Unreadable => Some("its text does not read as SQL".to_owned()),
            Frozen::Unchecked => Some("not checked yet".to_owned()),
        },
    }
}

/// `information_schema.nusadb_frozen_routines`: one row per function, procedure or trigger whose
/// calls or firings are refused ([`Frozen`]), with why. A superuser sees every one; any other role
/// sees the routines it owns and the triggers of the tables it owns.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn frozen_routines(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<super::Row>, Error> {
    routine_rows(engine, txn, frozen_reason, None)
}

/// What a routine or trigger whose record is `names` reads of other roles by unqualified names, as
/// `information_schema.nusadb_routine_foreign_reads` gives it; `None` when it reads none.
fn foreign_reason(names: Option<&RoutineNames>) -> Option<String> {
    let names = names?;
    (!names.foreign.is_empty()).then(|| names.foreign.join(", "))
}

/// `information_schema.nusadb_routine_foreign_reads`: one row per function, procedure or trigger an
/// earlier release made whose unqualified names were bound, as this release first opened the
/// database, to objects that neither its owner nor a superuser owns, with those objects: the names
/// of a routine body or trigger action found through its path, a sequence a routine body was bound
/// to in its own schema, and a sequence a trigger's `WHEN` condition was bound to; and one per
/// view, materialized view, policy and column default an earlier release made that names such a
/// sequence by its name alone ([`super::seq_identity`]). One an earlier release made or changed
/// after this release noted the database is listed with each such sequence it reads, however it
/// names it. Each was read so before the upgrade and stays bound; an operator reviews them, and
/// replaces a routine that should read another object. Who sees which row is as for
/// [`frozen_routines`].
///
/// # Errors
/// Propagates storage errors.
pub(super) fn foreign_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<super::Row>, Error> {
    let mut rows = routine_rows(
        engine,
        txn,
        foreign_reason,
        Some(|kept| foreign_reason(Some(kept))),
    )?;
    // The views, materialized views, policies and column defaults bound the same way, each shown
    // to a role that owns it (the table of a policy or a default).
    let book = super::info_access::book(engine, txn)?;
    let mut keys = super::info_access::ObjectKeys::new(&book);
    let mut definitions = book.definitions(engine, txn);
    let catalog = ast::Value::Text(session_ctx::current_database());
    for read in super::seq_identity::foreign_reads(engine, txn)? {
        let owned = read.table.as_deref().unwrap_or(&read.name);
        if !keys.owns_definition(&mut definitions, &read.schema, owned)? {
            continue;
        }
        rows.push(vec![
            catalog.clone(),
            ast::Value::Text(read.schema),
            ast::Value::Text(read.name),
            ast::Value::Text(read.kind.to_owned()),
            read.table.map_or(ast::Value::Null, ast::Value::Text),
            ast::Value::Text(read.reads),
        ]);
    }
    Ok(rows)
}

/// One row per function, procedure or trigger the session may see for which `reason` gives a text
/// for its record (a trigger's, when it has an action statement), or `condition_reason` for the
/// record of its `WHEN` condition, with them.
///
/// # Errors
/// Propagates storage errors.
fn routine_rows(
    engine: &dyn StorageEngine,
    txn: TxnId,
    reason: fn(Option<&RoutineNames>) -> Option<String>,
    condition_reason: Option<fn(&RoutineNames) -> Option<String>>,
) -> Result<Vec<super::Row>, Error> {
    let frozen_reason = reason;
    let book = super::info_access::book(engine, txn)?;
    let mut keys = super::info_access::ObjectKeys::new(&book);
    let mut definitions = book.definitions(engine, txn);
    let catalog = ast::Value::Text(session_ctx::current_database());
    let text = |s: &str| ast::Value::Text(s.to_owned());
    let mut rows = Vec::new();
    let mut push = |kind: &str, schema: &str, name: &str, table: Option<&str>, reason: String| {
        rows.push(vec![
            catalog.clone(),
            text(schema),
            text(name),
            text(kind),
            table.map_or(ast::Value::Null, text),
            ast::Value::Text(reason),
        ]);
    };
    for f in super::function::all_functions(engine, txn)? {
        let Some(reason) = frozen_reason(f.record.as_ref()) else {
            continue;
        };
        if let Some(key) = keys.routine(&f.schema, &f.name)
            && !definitions.owns(ast::ObjectKind::Function, key)?
        {
            continue;
        }
        push("FUNCTION", &f.schema, &f.name, None, reason);
    }
    for p in super::procedure::all_procedures(engine, txn)? {
        let Some(reason) = frozen_reason(p.record()) else {
            continue;
        };
        if let Some(key) = keys.routine(&p.schema, &p.name)
            && !definitions.owns(ast::ObjectKind::Procedure, key)?
        {
            continue;
        }
        push("PROCEDURE", &p.schema, &p.name, None, reason);
    }
    for t in super::trigger::triggers_with_records(engine, txn)? {
        // The action of a trigger running a function keeps no record of its own; its `WHEN`
        // condition's record is read for what it reads of other roles, and is never frozen.
        let action = (super::trigger::execute_function_target(&t.action).is_none())
            .then(|| frozen_reason(t.record.as_ref()))
            .flatten();
        let when = condition_reason.and_then(|reason| t.when_kept.as_ref().and_then(reason));
        let reason = match (action, when) {
            (Some(action), Some(when)) => format!("{action}, {when}"),
            (Some(reason), None) | (None, Some(reason)) => reason,
            (None, None) => continue,
        };
        if let Some(key) = keys.table(&t.schema, &t.table)
            && !definitions.owns(ast::ObjectKind::Table, key)?
        {
            continue;
        }
        push("TRIGGER", &t.schema, &t.name, Some(&t.table), reason);
    }
    Ok(rows)
}

/// The record `text` with the role `old` it noted as the owner of a schema noted as owned by `new`
/// instead, as `ALTER ROLE ... RENAME TO` leaves the role; `None` when it notes no such owner, and
/// for a record not yet of the complete form, which the upgrade completes from the catalog as it
/// is then.
#[must_use]
pub(super) fn renamed_owner_record(text: &str, old: &str, new: &str) -> Option<String> {
    let (Some(mut names), true) = crate::analyzer::RoutineNames::decode_kept(text) else {
        return None;
    };
    let mut renamed = false;
    for (_, owner) in &mut names.owners {
        if owner == old {
            new.clone_into(owner);
            renamed = true;
        }
    }
    renamed.then(|| names.encode())
}

/// Replace the catalog row at `tid` of `table` with `values`, which carry its new record, in the
/// shape `encode` writes.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn rewrite_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
    tid: nusadb_core::Tid,
    values: &[ast::Value],
    encode: impl FnOnce(&[ast::Value]) -> Result<Vec<u8>, Error>,
) -> Result<(), Error> {
    let bytes = encode(values)?;
    engine.delete(txn, table, tid)?;
    engine.insert(txn, table, &bytes)?;
    Ok(())
}
