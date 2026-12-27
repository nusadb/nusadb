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
//! it was there before the upgrade. An object the body reads that does not exist then (dropped
//! under it by the earlier release) leaves it frozen: every call is refused, naming it, until it
//! is replaced, whatever is made under the name later. So does a body that does not read as SQL.
//! A record of an earlier form this release wrote (one that did not note every schema its text
//! names) is completed the same way, keeping what it holds.

use nusadb_core::{StorageEngine, TxnId};

use crate::analyzer::{BodyReads, Frozen, NameBindings, ReadKind, RoutineNames};
use crate::ast;
use crate::error::Error;

use super::{ExecCatalog, session_ctx};

/// Give every routine and trigger action an earlier release made a record of what it reads.
///
/// Every record of an earlier form is completed the same way (see the module docs). Run as a
/// database opens, before any session; returns a line for each routine or trigger left frozen now
/// (`function f() reads table t, ...`), the ones handled at an earlier open left out. Opening again
/// finds nothing left to do.
///
/// # Errors
/// Storage errors; the transaction is rolled back and nothing is recorded.
pub fn record_legacy_routines(engine: &dyn StorageEngine) -> Result<Vec<String>, Error> {
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    let outcome = session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
        let mut frozen = super::function::record_legacy_functions(engine, txn)?;
        frozen.extend(super::procedure::record_legacy_procedures(engine, txn)?);
        frozen.extend(super::trigger::record_legacy_triggers(engine, txn)?);
        Ok(frozen)
    });
    match outcome {
        Ok(frozen) => {
            super::deferred::commit(engine, txn)?;
            Ok(frozen)
        },
        Err(e) => {
            let _ = super::deferred::rollback(engine, txn);
            Err(e)
        },
    }
}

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
}

/// The record `legacy` keeps from now on, its body analyzed by `analyze` under the path given to
/// it, as its kind's `CREATE` analyzes it; with it, the line naming it when it is frozen.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn completed(
    engine: &dyn StorageEngine,
    txn: TxnId,
    legacy: Legacy<'_>,
    analyze: impl FnOnce(&[String]) -> Result<(NameBindings, BodyReads), Error>,
) -> Result<(RoutineNames, Option<String>), Error> {
    let (path, base_bindings, noted) = match legacy.base {
        Some(base) => (base.path, base.bindings, base.owners),
        None => (legacy.default_path, NameBindings::default(), Vec::new()),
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
    let found = found.without_temporary();
    let bindings = base_bindings.merged(&found).without_temporary();
    if bindings.binds_types_outside_default() {
        super::object_schema::mark_schema_type_names(engine, txn)?;
    }
    let mut names = RoutineNames {
        bindings,
        path: kept_path,
        qualified: reads.schemas.clone(),
        ..Default::default()
    };
    let (owners, unreadable) =
        super::function::noted_owners(engine, txn, &names, legacy.text, &noted)?;
    names.owners = owners;
    names.qualified = Vec::new();
    names.frozen = if unreadable.is_some() || !legacy.parses {
        Some(Frozen::Unreadable)
    } else {
        let missing = missing_reads(engine, txn, &reads)?;
        let foreign = foreign_bindings(engine, txn, &found, &names, &legacy.owner)?;
        if missing.is_empty() {
            (!foreign.is_empty()).then_some(Frozen::Foreign(foreign))
        } else {
            Some(Frozen::Missing(missing))
        }
    };
    let line = names
        .frozen_message(&legacy.label)
        .map(|(message, _)| message);
    Ok((names, line))
}

/// Each object an unqualified name of the body resolves to now (`found`) that neither `owner` nor a
/// superuser owns, in a schema other than one `owner` owns (as `names` notes each schema's owner),
/// as a message names it (`table public.cfg`). The default schema does not count as `owner`'s even
/// when it is, as every role may make objects in it unless that is revoked: an object another role
/// made in it under a name the body reads would otherwise be read by every caller.
///
/// # Errors
/// Propagates storage errors.
fn foreign_bindings(
    engine: &dyn StorageEngine,
    txn: TxnId,
    found: &NameBindings,
    names: &RoutineNames,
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
        if schema != nusadb_core::PUBLIC_SCHEMA && names.noted_owner(schema) == Some(owner) {
            return Ok(());
        }
        let object_owner = crate::rbac::object_owner(engine, txn, object_kind, &key)?;
        if !trusted(&object_owner)? {
            let shown = format!("{schema}.{name}");
            foreign.push(match kind {
                ReadKind::Function => format!("function {shown}()"),
                ReadKind::Relation | ReadKind::Sequence => format!("{} {shown}", kind.word()),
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

/// Each object `reads` names that does not exist now, as a message names it (`table gatepub`,
/// `table app.flags`, `function helper()`): an unqualified name no schema of the path held, or a
/// qualified one that is not there. An object of a temporary schema is left out.
///
/// # Errors
/// Propagates storage errors.
fn missing_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
    reads: &BodyReads,
) -> Result<Vec<String>, Error> {
    let shown = |kind: ReadKind, name: String| match kind {
        ReadKind::Function => format!("function {name}()"),
        ReadKind::Relation | ReadKind::Sequence => format!("{} {name}", kind.word()),
    };
    let mut missing: Vec<String> = reads
        .unresolved
        .iter()
        .map(|(kind, name)| shown(*kind, name.clone()))
        .collect();
    let catalog = ExecCatalog::new(engine, txn);
    for (kind, schema, name) in &reads.qualified {
        // A name looked for along the path is already shown unqualified.
        if schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
            || reads.unresolved.iter().any(|(k, n)| k == kind && n == name)
        {
            continue;
        }
        let exists = match kind {
            ReadKind::Relation => {
                crate::Catalog::lookup_table_in(&catalog, schema, name)?.is_some()
                    || crate::Catalog::lookup_view(
                        &catalog,
                        &crate::analyzer::qualified_display(schema, name),
                    )?
                    .is_some()
            },
            ReadKind::Sequence => crate::Catalog::sequence_in(&catalog, schema, name)?,
            ReadKind::Function => {
                crate::Catalog::lookup_function_in(&catalog, schema, name)?.is_some()
            },
        };
        let entry = shown(*kind, format!("{schema}.{name}"));
        if !exists && !missing.contains(&entry) {
            missing.push(entry);
        }
    }
    Ok(missing)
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
            Frozen::Missing(objects) => {
                Some(format!("reads {}, which did not exist", objects.join(", ")))
            },
            Frozen::Foreign(objects) => Some(format!(
                "reads {}, which another role made under a name it reads",
                objects.join(", ")
            )),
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
        if super::trigger::execute_function_target(&t.action).is_some() {
            continue;
        }
        let Some(reason) = frozen_reason(t.record.as_ref()) else {
            continue;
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
