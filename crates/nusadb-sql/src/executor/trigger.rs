//! Trigger persistence + firing.
//!
//! A trigger is a triggered SQL statement attached to a table's `INSERT`/`UPDATE`/`DELETE`. Its
//! definition (timing, events, granularity, optional `WHEN` guard, and action SQL) is persisted in
//! an engine-scoped system catalog `nusadb_triggers`, mirroring the view/policy catalog pattern — no
//! storage-spine change. When the owning table is written, the DML executor ([`super::dml`]) loads
//! the relevant triggers once and fires them: per affected row (`FOR EACH ROW`, with `NEW`/`OLD`
//! bound) or once per statement (`FOR EACH STATEMENT`).
//!
//! `NEW.col` / `OLD.col` references in the action and `WHEN` bodies are bound by substituting them
//! with the affected row's literal values ([`substitute_row_refs`]; a `NULL` as `column_null` binds
//! it) before the body is analyzed and run re-entrantly in the same transaction. Each firing checks
//! the stack first ([`crate::stack::check`]), so a (possibly mutual) self-firing trigger cascade is
//! refused with `54001` when its statement's stack runs low, never overflowing it.
#![allow(clippy::wildcard_imports)]

use super::*;
use crate::parser::{ScriptBlock, ScriptStmt, TriggerReturn};
use crate::planner::{AlterTriggerPlan, CreateTriggerPlan, DropTriggerPlan};

/// Engine-scoped system catalog of trigger definitions. Eight text columns:
/// `(name, table, timing, events, for_each, when, action, enabled)`. `when` is empty when there is
/// no guard; `events` is a comma-separated list of canonical event keywords; `enabled` is `"t"` /
/// `"f"` (`ALTER TABLE ... {ENABLE|DISABLE} TRIGGER`). Created lazily — no treaty change. A catalog
/// created before the `enabled` column existed has seven columns; [`ensure_trigger_catalog`]
/// upgrades it in place on the next trigger DDL, and every reader tolerates the legacy width via
/// [`decode_catalog_row`] (a legacy row is enabled).
// `pub(super)` so the rename guard can scan for triggers whose WHEN/body name a column.
pub(super) const TRIGGER_CATALOG: &str = "nusadb_triggers";

/// The eleven-text-column shape a [`TRIGGER_CATALOG`] row is written in: the nine declared
/// columns, then the record of what the names of the trigger's action statement resolve through
/// ([`crate::analyzer::RoutineNames`], see [`action_names`]), then the record of the `WHEN`
/// condition ([`made_when_record`]). The records are not declared columns of the catalog: a reader
/// of the nine (an earlier release, a `SELECT` of the catalog) passes over them, and a row such a
/// reader writes back without them resolves its action through the default path read for the
/// table's owner ([`default_action_names`]), and its condition as a trigger an earlier release made
/// does. The action record is empty for an `EXECUTE FUNCTION` action, whose function keeps its own
/// record, and the condition record for a trigger without a `WHEN`.
const TRIGGER_CATALOG_SCHEMA: [ColumnType; 11] = [ColumnType::Text; 11];

/// The nine declared columns and the action record, kept for reading rows written without the
/// record of the `WHEN` condition.
const TRIGGER_CATALOG_SCHEMA_V10: [ColumnType; 10] = [ColumnType::Text; 10];

/// The nine declared columns, kept for reading rows written without the record.
const TRIGGER_CATALOG_SCHEMA_V9: [ColumnType; 9] = [ColumnType::Text; 9];

/// The pre-`schema` eight-column schema, kept for reading rows written before the upgrade.
const TRIGGER_CATALOG_SCHEMA_PRE_SCHEMA: [ColumnType; 8] = [ColumnType::Text; 8];

/// The pre-`enabled` seven-column schema, kept for reading rows written before that upgrade.
const TRIGGER_CATALOG_SCHEMA_LEGACY: [ColumnType; 7] = [ColumnType::Text; 7];

/// Decode one trigger-catalog row, tolerating both earlier widths. The widest decode is tried
/// first, so a current row can never be mistaken for an older one.
///
/// A pre-`enabled` row is padded with `"t"`, the only behaviour back then.
///
/// A pre-`schema` row is read as belonging to the default namespace. That is a migration decision
/// and not a recovered fact: such a row names a table but not the namespace, and `CREATE TRIGGER`
/// resolved through the session temp schema and search path, so it could have meant another one.
/// Reading it as any namespace is what let a trigger declared on one table fire on a same-named
/// table somewhere else — the behaviour this column exists to stop — so the ambiguity is resolved
/// towards the narrower reading. A trigger created on a table outside the default namespace before
/// this column existed must be recreated.
/// [`decode_catalog_row`] for the cross-catalog schema purge, which lives in the parent module.
pub(super) fn decode_catalog_row_for_purge(bytes: &[u8]) -> Result<Vec<ast::Value>, Error> {
    decode_catalog_row(bytes)
}

fn decode_catalog_row(bytes: &[u8]) -> Result<Vec<ast::Value>, Error> {
    if let Ok(row) = row::decode(bytes, &TRIGGER_CATALOG_SCHEMA) {
        return Ok(row);
    }
    // A row without the records reads with empty ones: its action and its condition resolve as
    // those of a trigger an earlier release made do.
    let no_record = || ast::Value::Text(String::new());
    if let Ok(mut row) = row::decode(bytes, &TRIGGER_CATALOG_SCHEMA_V10) {
        row.push(no_record());
        return Ok(row);
    }
    if let Ok(mut row) = row::decode(bytes, &TRIGGER_CATALOG_SCHEMA_V9) {
        row.push(no_record());
        row.push(no_record());
        return Ok(row);
    }
    if let Ok(mut row) = row::decode(bytes, &TRIGGER_CATALOG_SCHEMA_PRE_SCHEMA) {
        row.push(ast::Value::Text(
            nusadb_core::engine::PUBLIC_SCHEMA.to_owned(),
        ));
        row.push(no_record());
        row.push(no_record());
        return Ok(row);
    }
    let mut row = row::decode(bytes, &TRIGGER_CATALOG_SCHEMA_LEGACY)?;
    row.push(ast::Value::Text("t".to_owned()));
    row.push(ast::Value::Text(
        nusadb_core::engine::PUBLIC_SCHEMA.to_owned(),
    ));
    row.push(no_record());
    row.push(no_record());
    Ok(row)
}

/// Whether a decoded trigger row is attached to `schema.table`.
fn trigger_row_is_for(row: &[ast::Value], schema: &str, table: &str) -> bool {
    matches!((row.get(1), row.get(8)),
        (Some(ast::Value::Text(t)), Some(ast::Value::Text(s))) if t == table && s == schema)
}

/// A trigger definition decoded from the catalog (its owning table is implied by the lookup).
struct StoredTrigger {
    name: String,
    timing: ast::TriggerTiming,
    events: Vec<ast::TriggerEvent>,
    for_each: ast::TriggerForEach,
    when: Option<String>,
    action: String,
    /// Whether the trigger fires (`ALTER TABLE ... DISABLE TRIGGER` flips this off).
    enabled: bool,
    /// The table the trigger is declared on, as `(schema, name)`: the one it fires for, or a
    /// partitioned table above it.
    on: (String, String),
    /// For a trigger with a `WHEN` condition, what the condition resolves its names through as the
    /// trigger fires ([`when_record`]): the functions it was recorded calling when it was made (see
    /// [`super::routine_deps`]), the sequences it names, and the default schema; filled as the
    /// triggers are loaded.
    when_record: Option<std::sync::Arc<crate::analyzer::RoutineNames>>,
    /// The record the `WHEN` condition kept when the trigger was made, or the upgrade pass gave it
    /// ([`made_when_record`]): the owners it noted for the schemas it names and the sequences it
    /// names. `None` for a trigger without a condition, or one an earlier release made and no pass
    /// has completed.
    when_kept: Option<crate::analyzer::RoutineNames>,
    /// What the names of the action statement resolve through, as kept with the trigger. A trigger
    /// kept without it gets the default path read for its table's owner as the triggers are loaded
    /// ([`default_action_names`]), once per statement rather than per row it fires for; `None`
    /// until then, and for an `EXECUTE FUNCTION` action.
    action_record: Option<std::sync::Arc<crate::analyzer::RoutineNames>>,
}

// === DDL: CREATE / DROP TRIGGER ===========================================

/// `CREATE [OR REPLACE] TRIGGER ...`: persist the definition in the trigger catalog. Without
/// `OR REPLACE`, a same-named trigger on the table is an error.
pub(super) fn run_create_trigger(
    plan: &CreateTriggerPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if !plan.or_replace && trigger_exists(engine, txn, &plan.schema, &plan.table, &plan.name)? {
        return Err(Error::TriggerExists {
            name: plan.name.clone(),
            table: plan.table.clone(),
        });
    }
    check_partition_trigger_name(
        &plan.schema,
        &plan.table,
        &plan.name,
        matches!(plan.for_each, ast::TriggerForEach::Row),
        engine,
        txn,
    )?;
    // `INSTEAD OF` attaches to a VIEW (it replaces the write), is row-level only, and takes no
    // `WHEN` guard; `BEFORE`/`AFTER` attach to a real table — the reference engine's rules.
    let view_key = crate::analyzer::qualified_display(&plan.schema, &plan.table);
    let is_view = super::lookup_view_definition(engine, txn, &view_key)?.is_some();
    if matches!(plan.timing, ast::TriggerTiming::InsteadOf) {
        if !is_view {
            return Err(Error::Coded {
                message: format!(
                    "\"{}\" is a table; INSTEAD OF triggers attach to views",
                    plan.table
                ),
                sqlstate: "42809", // wrong_object_type
            });
        }
        if !matches!(plan.for_each, ast::TriggerForEach::Row) {
            return Err(Error::Coded {
                message: "INSTEAD OF triggers must be FOR EACH ROW".to_owned(),
                sqlstate: "0A000",
            });
        }
        if plan.when.is_some() {
            return Err(Error::Coded {
                message: "INSTEAD OF triggers cannot have WHEN conditions".to_owned(),
                sqlstate: "0A000",
            });
        }
    } else if is_view {
        return Err(Error::Coded {
            message: format!(
                "\"{}\" is a view; views need INSTEAD OF triggers, not BEFORE/AFTER",
                plan.table
            ),
            sqlstate: "42809", // wrong_object_type
        });
    }
    // An `EXECUTE FUNCTION` action names a function that must already exist and be a callable
    // NusaScript routine — validate now (as the reference engine does at CREATE TRIGGER time)
    // rather than only when the trigger first fires.
    // The function is bound when the trigger is made: an unqualified name is resolved through the
    // search path now and stored with its schema, so a later search path cannot change which
    // function fires.
    let (action, record) = if let Some(func_name) = execute_function_target(&plan.action) {
        let key = super::function::resolve_trigger_function(engine, txn, func_name)?;
        load_trigger_function(&key, engine, txn)?;
        (format!("EXECUTE FUNCTION {key}()"), String::new())
    } else {
        let label = format!(
            "trigger {} on {}",
            plan.name,
            crate::analyzer::qualified_display(&plan.schema, &plan.table)
        );
        let names = action_names(engine, txn, &plan.schema, &plan.table, &plan.action, &label)?;
        (plan.action.clone(), names.encode())
    };
    // A type the `WHEN` condition names by name alone, and a sequence it names as a literal, is
    // found through the search path of the session making the trigger, and stored with its schema.
    let (when, when_noted) = plan
        .when
        .as_deref()
        .map(|when| bind_when_types(when, plan, engine, txn))
        .transpose()?
        .map_or((None, None), |(when, noted)| (Some(when), noted));
    // The `WHEN` condition must analyze, as the reference requires: a function it calls is found
    // now, through the search path of the session making the trigger, and recorded.
    let made = super::routine_deps::make_trigger(
        engine,
        txn,
        &plan.schema,
        &plan.table,
        &plan.name,
        when.as_deref(),
        &action,
    )?;
    if let Some(when) = when.as_deref() {
        check_when_rows(plan, when, engine, txn)?;
    }
    let when_kept = when_kept_text(engine, txn, &made, when.as_deref(), when_noted)?;
    let cat = ensure_trigger_catalog(engine, txn)?;
    delete_trigger_row(engine, txn, &plan.schema, &plan.table, &plan.name)?;
    let events: Vec<&str> = plan.events.iter().map(|e| e.as_str()).collect();
    let row = [
        ast::Value::Text(plan.name.clone()),
        ast::Value::Text(plan.table.clone()),
        ast::Value::Text(plan.timing.as_str().to_owned()),
        ast::Value::Text(events.join(",")),
        ast::Value::Text(plan.for_each.as_str().to_owned()),
        ast::Value::Text(when.unwrap_or_default()),
        ast::Value::Text(action),
        ast::Value::Text("t".to_owned()),
        ast::Value::Text(plan.schema.clone()),
        ast::Value::Text(record),
        ast::Value::Text(when_kept),
    ];
    engine.insert(txn, cat, &row::encode(&row, &TRIGGER_CATALOG_SCHEMA)?)?;
    made.record(engine, txn)?;
    Ok(ExecutionResult::TriggerCreated)
}

/// What the names of the action statement `action` of a trigger made now on `schema.table` resolve
/// through when it fires: the schemas of the search path in force (with `$user` read for the role
/// making it, temporary and missing schemas left out), and the schema each unqualified table, view,
/// sequence, function and type the statement names was found in now, with `NEW` and `OLD` standing
/// for rows of nulls: rows of the table's columns, or of a view's output columns for an
/// `INSTEAD OF` trigger. What the analysis does not reach binds nothing and is looked up in the
/// path when the trigger fires.
///
/// # Errors
/// Propagates storage errors.
fn action_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    action: &str,
    label: &str,
) -> Result<crate::analyzer::RoutineNames, Error> {
    let path = super::function::session_routine_path();
    let (bindings, reads) = action_body_names(engine, txn, schema, table, action, &path)?;
    super::function::kept_names(
        engine,
        txn,
        &crate::analyzer::RoutineNames {
            bindings,
            path,
            qualified: reads.schemas.clone(),
            reads,
            ..Default::default()
        },
        &super::session_ctx::current_user(),
        action,
        Some(label),
    )
}

/// What the unqualified names of the action statement `action` of a trigger on `schema.table`
/// resolve to through `path`, and what else its analysis finds it naming, with `NEW` and `OLD`
/// standing for rows of nulls (see [`action_names`]).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn action_body_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    action: &str,
    path: &[String],
) -> Result<(crate::analyzer::NameBindings, crate::analyzer::BodyReads), Error> {
    let names = std::sync::Arc::new(crate::analyzer::RoutineNames {
        bindings: crate::analyzer::NameBindings::default(),
        path: path.to_vec(),
        ..Default::default()
    });
    let catalog = ExecCatalog::for_routine_body(engine, txn);
    // A view an `INSTEAD OF` trigger is made on: its output columns are the rows' shape.
    let on = engine
        .lookup_table_as_of_in(txn, schema, table)?
        .or_else(|| {
            let key = crate::analyzer::qualified_display(schema, table);
            crate::analyzer::view_output_schema(table, &key, &catalog).ok()
        });
    let (Some(on), Ok(mut stmt)) = (on, crate::parse(action)) else {
        return Ok(Default::default());
    };
    let nulls: Vec<ast::Value> = on.columns.iter().map(|_| ast::Value::Null).collect();
    let refs = RowRefs {
        schema: &on,
        old: Some(&nulls),
        new: Some(&nulls),
        function_body: false,
    };
    // A reference to a column the row lacks is read as `NULL` by the analysis below, so the
    // relations it names are still found.
    let _ = substitute_row_refs(&mut stmt, &refs);
    let (((), mut reads), bindings) = crate::analyzer::recording_bindings(|| {
        crate::analyzer::recording_body_reads(|| {
            crate::analyzer::in_routine_body_of(
                &catalog,
                &names,
                crate::analyzer::Temporary::None,
                |body| {
                    crate::analyzer::analyze_action_in(stmt, body);
                },
            );
        })
    });
    let bindings = crate::analyzer::settled_action_bindings(bindings, &mut reads);
    Ok((bindings, reads))
}

/// Give each trigger action whose record is not complete its record (see
/// [`super::legacy_records`]); returns a line for each one left frozen. An `EXECUTE FUNCTION`
/// action keeps none: its function keeps its own. Once this release has noted the database
/// (`revisited`), a line reports each sequence such an action or a condition reads
/// ([`record_legacy_conditions`]).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn record_legacy_triggers(
    engine: &dyn StorageEngine,
    txn: TxnId,
    revisited: bool,
) -> Result<Vec<String>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut pending = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        let (
            Some(ast::Value::Text(name)),
            Some(ast::Value::Text(table)),
            Some(ast::Value::Text(action)),
            Some(ast::Value::Text(schema)),
            Some(ast::Value::Text(record)),
        ) = (row.first(), row.get(1), row.get(6), row.get(8), row.get(9))
        else {
            continue;
        };
        if execute_function_target(action).is_some()
            || crate::analyzer::RoutineNames::is_complete(record)
        {
            continue;
        }
        let what = (
            name.clone(),
            schema.clone(),
            table.clone(),
            action.clone(),
            crate::analyzer::RoutineNames::decode(record),
        );
        pending.push((tid, row, what));
    }
    drop(scan);
    let mut frozen = Vec::new();
    let total = pending.len();
    for (done, (tid, mut row, (name, schema, table, action, base))) in
        pending.into_iter().enumerate()
    {
        super::legacy_records::note_progress("triggers", done, total);
        let on = (schema.clone(), table.clone());
        let legacy = super::legacy_records::Legacy {
            base,
            default_path: default_action_names(engine, txn, &on)?.path,
            text: &action,
            parses: crate::parse(&action).is_ok(),
            label: format!(
                "trigger {name} on {}",
                crate::analyzer::qualified_display(&schema, &table)
            ),
            owner: crate::rbac::object_owner(
                engine,
                txn,
                ast::ObjectKind::Table,
                &format!("{schema}.{table}"),
            )?,
            home: None,
            revisited,
        };
        let (names, line) = super::legacy_records::completed(engine, txn, legacy, |path| {
            action_body_names(engine, txn, &schema, &table, &action, path)
        })?;
        frozen.extend(line);
        if let Some(slot) = row.get_mut(9) {
            *slot = ast::Value::Text(names.encode());
        }
        super::legacy_records::rewrite_row(engine, txn, cat.id, tid, &row, |v| {
            row::encode(v, &TRIGGER_CATALOG_SCHEMA)
        })?;
    }
    frozen.extend(record_legacy_conditions(engine, txn, cat.id, revisited)?);
    Ok(frozen)
}

/// Give the `WHEN` condition of every trigger an earlier release made the record a condition this
/// release makes keeps ([`made_when_record`]), as the database opens. A sequence the condition
/// names without a schema is bound the way an earlier release read it for a column default of the
/// table: the sequence of the table's own schema, else of the default schema, and the condition is
/// stored naming it with its schema. Returns a line for each such name bound outside the default
/// schema, and for each found in neither, which is left as written and read in the default schema.
/// Once this release has noted the database (`revisited`), a condition without its complete record
/// was made or changed since by an earlier release: a line reports each sequence it reads, and one
/// that neither the owner of the table nor a superuser owns is listed for review, however the
/// condition names it.
///
/// # Errors
/// Propagates storage errors.
#[expect(
    clippy::too_many_lines,
    reason = "reads, binds and rewrites each condition in one pass, as the steps share its row"
)]
fn record_legacy_conditions(
    engine: &dyn StorageEngine,
    txn: TxnId,
    cat: nusadb_core::TableId,
    revisited: bool,
) -> Result<Vec<String>, Error> {
    let mut pending = Vec::new();
    let mut scan = engine.scan(txn, cat)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        let (
            Some(ast::Value::Text(name)),
            Some(ast::Value::Text(table)),
            Some(ast::Value::Text(when)),
            Some(ast::Value::Text(schema)),
            Some(ast::Value::Text(kept)),
        ) = (row.first(), row.get(1), row.get(5), row.get(8), row.get(10))
        else {
            continue;
        };
        if when.is_empty() || crate::analyzer::RoutineNames::is_complete(kept) {
            continue;
        }
        let what = (name.clone(), table.clone(), when.clone(), schema.clone());
        pending.push((tid, row, what));
    }
    drop(scan);
    let mut lines = Vec::new();
    for (tid, mut row, (name, table, when, schema)) in pending {
        let label = format!(
            "trigger {name} on {}",
            crate::analyzer::qualified_display(&schema, &table)
        );
        let table_owner = crate::rbac::object_owner(
            engine,
            txn,
            ast::ObjectKind::Table,
            &format!("{schema}.{table}"),
        )?;
        let mut foreign = Vec::new();
        let bound = crate::parser::rewrite_sequence_names(&when, &mut |text| {
            if super::coldefault::sequence_text_parts(text).is_none_or(|parts| parts.len() != 1) {
                return Ok(text.to_owned());
            }
            let Some((found, seq)) =
                super::coldefault::stored_sequence(text, &schema, engine, txn)?
            else {
                lines.push(format!(
                    "{label}: its WHEN condition names the sequence {text}, found in neither \
                     {schema} nor {}; it reads the default schema's sequence of that name once one \
                     exists",
                    nusadb_core::PUBLIC_SCHEMA
                ));
                return Ok(text.to_owned());
            };
            let owner = super::legacy_records::foreign_owner(
                engine,
                txn,
                ast::ObjectKind::Sequence,
                &super::function::routine_key(&found, &seq),
                &table_owner,
            )?;
            if let Some(owner) = &owner {
                foreign.push(format!("sequence {found}.{seq}"));
                lines.push(format!(
                    "{label}: its WHEN condition reads the sequence {text} as {found}.{seq}, which \
                     {owner} owns, not the owner of the table; it is listed in \
                     information_schema.nusadb_routine_foreign_reads"
                ));
            } else if found != nusadb_core::PUBLIC_SCHEMA {
                lines.push(format!(
                    "{label}: its WHEN condition reads the sequence {text} as {found}.{seq}, the \
                     one of the table's schema, and is kept naming it so"
                ));
            }
            Ok(super::coldefault::bound_sequence_text(&found, &seq))
        });
        // A condition that does not tokenize is kept as written.
        let when = bound.unwrap_or(when);
        let calls = super::routine_deps::recorded_names(
            engine,
            txn,
            super::routine_deps::Kind::Trigger,
            &schema,
            &table,
            &name,
        )?;
        let noted = if revisited {
            revisited_condition_sequences(
                engine,
                txn,
                (&when, &schema, &table),
                (&label, &table_owner),
                &mut foreign,
                &mut lines,
            )?
        } else {
            legacy_condition_sequences(
                engine,
                txn,
                (&when, &schema, &table),
                (&label, &table_owner),
                &mut foreign,
                &mut lines,
            )?
        };
        let mut kept = made_when_record(engine, txn, calls, &when, noted)?;
        kept.foreign = foreign;
        if let Some(slot) = row.get_mut(5) {
            *slot = ast::Value::Text(when);
        }
        if let Some(slot) = row.get_mut(10) {
            *slot = ast::Value::Text(kept.encode());
        }
        super::legacy_records::rewrite_row(engine, txn, cat, tid, &row, |v| {
            row::encode(v, &TRIGGER_CATALOG_SCHEMA)
        })?;
    }
    Ok(lines)
}

/// [`legacy_condition_sequences`] for a condition an earlier release made or changed since this
/// release noted the database: each sequence it reads is reported in `lines` under `label`, and one
/// that neither `table_owner` nor a superuser owns is added to `foreign`, however the condition
/// names it. A line the binding of a name without a schema gave for the sequence is replaced.
///
/// # Errors
/// Propagates storage errors.
fn revisited_condition_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    (when, schema, table): (&str, &str, &str),
    (label, table_owner): (&str, &str),
    foreign: &mut Vec<String>,
    lines: &mut Vec<String>,
) -> Result<Option<crate::analyzer::NameBindings>, Error> {
    let noted = engine
        .lookup_table_as_of_in(txn, schema, table)?
        .and_then(|on| {
            when_sequence_names(
                when,
                &on,
                vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
                engine,
                txn,
            )
        });
    for identity in noted.iter().flat_map(|names| names.identities().iter()) {
        let seen = format!("sequence {}.{}", identity.schema, identity.name);
        let bound = format!("as {}.{}", identity.schema, identity.name);
        let own = format!("{label}: ");
        lines.retain(|line| !(line.starts_with(&own) && line.contains(&bound)));
        let other = super::seq_identity::revisited_read(
            engine,
            txn,
            (&identity.schema, &identity.name),
            (table_owner, "table"),
            label,
            lines,
        )?;
        if other && !foreign.contains(&seen) {
            foreign.push(seen);
        } else if !other {
            foreign.retain(|f| *f != seen);
        }
    }
    Ok(noted)
}

/// Every sequence the `WHEN` condition `when` of a trigger an earlier release made on `table` of
/// `schema` names by a name known now, whatever the spelling, read as that release read it as the
/// trigger fired: through the default schema. Each it names by a name alone that neither
/// `table_owner` nor a superuser owns is added to `foreign` and reported in `lines` under `label`,
/// unless `foreign` holds it already.
///
/// # Errors
/// Propagates storage errors.
fn legacy_condition_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    (when, schema, table): (&str, &str, &str),
    (label, table_owner): (&str, &str),
    foreign: &mut Vec<String>,
    lines: &mut Vec<String>,
) -> Result<Option<crate::analyzer::NameBindings>, Error> {
    // Every sequence it names by a name known now, whatever the spelling, read as an earlier
    // release read it as the trigger fired: through the default schema.
    let noted = engine
        .lookup_table_as_of_in(txn, schema, table)?
        .and_then(|on| {
            when_sequence_names(
                when,
                &on,
                vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
                engine,
                txn,
            )
        });
    // A sequence it names with its schema is the one it asked for, whoever owns it.
    for identity in noted.iter().flat_map(|names| {
        names
            .identities()
            .iter()
            .filter(|i| names.sequence_schema(&i.name) == Some(i.schema.as_str()))
    }) {
        let seen = format!("sequence {}.{}", identity.schema, identity.name);
        if foreign.contains(&seen) {
            continue;
        }
        if let Some(owner) = super::legacy_records::foreign_owner(
            engine,
            txn,
            ast::ObjectKind::Sequence,
            &super::function::routine_key(&identity.schema, &identity.name),
            table_owner,
        )? {
            lines.push(format!(
                "{label}: its WHEN condition reads the sequence {}.{}, which {owner} owns, \
                     not the owner of the table; it is listed in \
                     information_schema.nusadb_routine_foreign_reads",
                identity.schema, identity.name
            ));
            foreign.push(seen);
        }
    }
    Ok(noted)
}

/// Note `new` instead of `old` as the owner of each schema the action record or the `WHEN` record of
/// a trigger noted `old` for (see [`super::function::rename_owner_in_records`]).
///
/// # Errors
/// Propagates storage errors.
pub(super) fn rename_owner_in_records(
    engine: &dyn StorageEngine,
    txn: TxnId,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(());
    };
    let mut renamed = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let mut row = decode_catalog_row(&bytes)?;
        let mut changed = false;
        for at in [9, 10] {
            if let Some(slot) = row.get_mut(at)
                && let ast::Value::Text(record) = slot
                && let Some(record) = super::legacy_records::renamed_owner_record(record, old, new)
            {
                *slot = ast::Value::Text(record);
                changed = true;
            }
        }
        if changed {
            renamed.push((tid, row));
        }
    }
    drop(scan);
    for (tid, row) in renamed {
        super::legacy_records::rewrite_row(engine, txn, cat.id, tid, &row, |v| {
            row::encode(v, &TRIGGER_CATALOG_SCHEMA)
        })?;
    }
    Ok(())
}

/// What the action statement of a trigger on `on` that keeps no record resolves its names through
/// (an earlier release made it, or one wrote its row back): the default path, `"$user", public`,
/// with the owner of the table as `$user`.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn default_action_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    on: &(String, String),
) -> Result<crate::analyzer::RoutineNames, Error> {
    let key = format!("{}.{}", on.0, on.1);
    let owner = crate::rbac::object_owner(engine, txn, ast::ObjectKind::Table, &key)?;
    super::function::default_names_for(engine, txn, &owner)
}

/// Refuse a `WHEN` that names a row its trigger never has (`42P17`): a statement-level trigger has
/// neither, a trigger that fires on `INSERT` has no `OLD` row, and one that fires on `DELETE` no
/// `NEW` row. An `UPDATE` trigger has both. The condition has analyzed already, so every column it
/// names exists.
fn check_when_rows(
    plan: &CreateTriggerPlan,
    when: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(table) = engine.lookup_table_as_of_in(txn, &plan.schema, &plan.table)? else {
        return Ok(());
    };
    let nulls = vec![ast::Value::Null; table.columns.len()];
    // Whether the condition names a row the references leave out: binding it fails.
    let names_missing_row = |old: bool, new: bool| -> Result<bool, Error> {
        let mut stmt = crate::parse(&format!("SELECT ({when}) AS w"))?;
        let refs = RowRefs {
            schema: &table,
            old: old.then_some(nulls.as_slice()),
            new: new.then_some(nulls.as_slice()),
            function_body: false,
        };
        match substitute_row_refs(&mut stmt, &refs) {
            Ok(()) => Ok(false),
            Err(Error::InvalidStatement(_)) => Ok(true),
            Err(e) => Err(e),
        }
    };
    let names_old = names_missing_row(false, true)?;
    let names_new = names_missing_row(true, false)?;
    let refusal = |message: &str| Error::Coded {
        message: message.to_owned(),
        sqlstate: "42P17",
    };
    if matches!(plan.for_each, ast::TriggerForEach::Statement) && (names_old || names_new) {
        return Err(refusal(
            "statement trigger's WHEN condition cannot reference column values",
        ));
    }
    if names_old && plan.events.contains(&ast::TriggerEvent::Insert) {
        return Err(refusal(
            "INSERT trigger's WHEN condition cannot reference OLD values",
        ));
    }
    if names_new && plan.events.contains(&ast::TriggerEvent::Delete) {
        return Err(refusal(
            "DELETE trigger's WHEN condition cannot reference NEW values",
        ));
    }
    Ok(())
}

/// `ALTER TRIGGER name ON table RENAME TO new_name`: rewrite the catalog row under the new name,
/// preserving every other field (including the enabled flag). The old name must exist and the new
/// name must be free on the same table.
pub(super) fn run_alter_trigger(
    plan: &AlterTriggerPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    super::ownership::require_relation(
        engine,
        txn,
        &plan.schema,
        &plan.table,
        "rename a trigger on",
    )?;
    if plan.new_name != plan.name
        && trigger_exists(engine, txn, &plan.schema, &plan.table, &plan.new_name)?
    {
        return Err(Error::TriggerExists {
            name: plan.new_name.clone(),
            table: plan.table.clone(),
        });
    }
    refuse_inherited_trigger(&plan.schema, &plan.table, &plan.name, "rename", engine, txn)?;
    if plan.new_name != plan.name {
        let row = has_row_trigger(engine, txn, &plan.schema, &plan.table, &plan.name)?;
        check_partition_trigger_name(&plan.schema, &plan.table, &plan.new_name, row, engine, txn)?;
    }
    let cat = ensure_trigger_catalog(engine, txn)?;
    let mut renamed = false;
    let mut scan = engine.scan(txn, cat)?;
    let mut rewrites = Vec::new();
    while let Some((tid, bytes)) = scan.try_next()? {
        let mut row = decode_catalog_row(&bytes)?;
        if row_matches(&row, &plan.schema, &plan.table, &plan.name) {
            *row.first_mut().ok_or_else(|| internal_index(0))? =
                ast::Value::Text(plan.new_name.clone());
            rewrites.push((tid, row::encode(&row, &TRIGGER_CATALOG_SCHEMA)?));
            renamed = true;
        }
    }
    drop(scan);
    for (tid, bytes) in rewrites {
        engine.update(txn, cat, tid, &bytes)?;
    }
    if !renamed {
        return Err(Error::TriggerNotFound {
            name: plan.name.clone(),
            table: plan.table.clone(),
        });
    }
    super::comment::rename_trigger(
        engine,
        txn,
        &plan.schema,
        &plan.table,
        &plan.name,
        &plan.new_name,
    )?;
    super::routine_deps::rename_trigger(
        engine,
        txn,
        &plan.schema,
        &plan.table,
        &plan.name,
        &plan.new_name,
    )?;
    Ok(ExecutionResult::TriggerAltered)
}

/// `ALTER TABLE table {ENABLE|DISABLE} TRIGGER {name|ALL}`: flip the enabled flag on the matching
/// catalog row(s). A named trigger must exist; `ALL` (`name == None`) succeeds even when the table
/// has no triggers, matching the reference behavior.
pub(super) fn set_triggers_enabled(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    name: Option<&str>,
    enabled: bool,
) -> Result<(), Error> {
    // `ALL` on a catalog that does not even exist yet is a no-op; a named trigger is not found.
    if engine.lookup_table_as_of(txn, TRIGGER_CATALOG)?.is_none() {
        return name.map_or(Ok(()), |name| {
            Err(Error::TriggerNotFound {
                name: name.to_owned(),
                table: table.to_owned(),
            })
        });
    }
    // Route through `ensure` so a legacy seven-column catalog is upgraded before rows are
    // rewritten at the eight-column width.
    let cat = ensure_trigger_catalog(engine, txn)?;
    let flag = ast::Value::Text(if enabled { "t" } else { "f" }.to_owned());
    let mut matched = false;
    let mut scan = engine.scan(txn, cat)?;
    let mut rewrites = Vec::new();
    while let Some((tid, bytes)) = scan.try_next()? {
        let mut row = decode_catalog_row(&bytes)?;
        let is_target = name.map_or_else(
            || trigger_row_is_for(&row, schema, table),
            |name| row_matches(&row, schema, table, name),
        );
        if is_target {
            *row.get_mut(7).ok_or_else(|| internal_index(7))? = flag.clone();
            rewrites.push((tid, row::encode(&row, &TRIGGER_CATALOG_SCHEMA)?));
            matched = true;
        }
    }
    drop(scan);
    for (tid, bytes) in rewrites {
        engine.update(txn, cat, tid, &bytes)?;
    }
    if !matched && let Some(name) = name {
        return Err(Error::TriggerNotFound {
            name: name.to_owned(),
            table: table.to_owned(),
        });
    }
    Ok(())
}

/// `DROP TRIGGER [IF EXISTS] name ON table`.
pub(super) fn run_drop_trigger(
    plan: &DropTriggerPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if trigger_exists(engine, txn, &plan.schema, &plan.table, &plan.name)? {
        super::ownership::require_relation(
            engine,
            txn,
            &plan.schema,
            &plan.table,
            "drop a trigger on",
        )?;
    }
    refuse_inherited_trigger(&plan.schema, &plan.table, &plan.name, "drop", engine, txn)?;
    let removed = delete_trigger_row(engine, txn, &plan.schema, &plan.table, &plan.name)?;
    super::comment::forget(
        engine,
        txn,
        &super::comment::trigger_key(&plan.schema, &plan.table, &plan.name),
    )?;
    if !removed && !plan.if_exists {
        return Err(Error::TriggerNotFound {
            name: plan.name.clone(),
            table: plan.table.clone(),
        });
    }
    if !removed {
        crate::notice::skipped_missing(&format!(
            "trigger \"{}\" for relation \"{}\"",
            plan.name, plan.table
        ));
    }
    Ok(ExecutionResult::TriggerDropped)
}

/// Look up the trigger catalog, creating it (lazily) if it does not exist yet. Its nine declared
/// columns leave out the record each row carries after them (see [`TRIGGER_CATALOG_SCHEMA`]). A
/// legacy seven-column catalog (created before the `enabled` column existed) is upgraded in place:
/// every row is rewritten at the eight-column width (enabled) and the declared schema gains the
/// `enabled` column, so a plain `SELECT * FROM nusadb_triggers` decodes cleanly afterwards.
fn ensure_trigger_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? {
        if schema.columns.len() < 9 {
            upgrade_legacy_catalog(engine, txn, schema.id, schema.columns.len())?;
        }
        return Ok(schema.id);
    }
    let columns = [
        "name", "table", "timing", "events", "for_each", "when", "action", "enabled", "schema",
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
        name: TRIGGER_CATALOG.to_owned(),
        columns,
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// Upgrade a legacy seven-column trigger catalog: rewrite every row at the eight-column width
/// (legacy rows decode padded with enabled = `"t"`) and add the `enabled` column to the declared
/// schema, mirroring what `ALTER TABLE ADD COLUMN` does for user tables (rows first, then the
/// schema, all inside this transaction).
fn upgrade_legacy_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
    cat: nusadb_core::TableId,
    present: usize,
) -> Result<(), Error> {
    let mut rewrites = Vec::new();
    let mut scan = engine.scan(txn, cat)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        rewrites.push((tid, row::encode(&row, &TRIGGER_CATALOG_SCHEMA)?));
    }
    drop(scan);
    for (tid, bytes) in rewrites {
        engine.update(txn, cat, tid, &bytes)?;
    }
    // Add whichever of the later columns this catalog is missing, oldest first, so a catalog at
    // either earlier width lands at the current one.
    for name in ["enabled", "schema"].iter().skip(present.saturating_sub(7)) {
        engine.alter_table(
            txn,
            cat,
            &nusadb_core::AlterOp::AddColumn(ColumnDef {
                name: (*name).to_owned(),
                ty: ColumnType::Text,
                nullable: false,
            }),
        )?;
    }
    Ok(())
}

/// A trigger's name and the SQL text it keeps: its `WHEN` condition and its action.
pub(super) struct TriggerText {
    pub(super) name: String,
    pub(super) when: Option<String>,
    pub(super) action: String,
}

/// Every trigger, as `(schema, table, trigger)`.
pub(super) fn all_triggers(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, String, TriggerText)>, Error> {
    Ok(listed_triggers(engine, txn)?
        .into_iter()
        .map(|t| {
            (
                t.schema,
                t.table,
                TriggerText {
                    name: t.name,
                    when: t.when,
                    action: t.action,
                },
            )
        })
        .collect())
}

/// A trigger's stored texts with the record its action resolves its names by.
pub(super) struct RecordedTrigger {
    pub(super) schema: String,
    pub(super) table: String,
    pub(super) name: String,
    pub(super) when: Option<String>,
    pub(super) action: String,
    /// What the action's names resolve through, as kept with it; `None` for a trigger kept without
    /// it (see [`default_action_names`]).
    pub(super) record: Option<crate::analyzer::RoutineNames>,
    /// The record of the `WHEN` condition, if it keeps one (see [`made_when_record`]).
    pub(super) when_kept: Option<crate::analyzer::RoutineNames>,
}

/// Every trigger, with the record its action keeps.
///
/// # Errors
/// Storage errors.
pub(super) fn triggers_with_records(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<RecordedTrigger>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        let (Some(ast::Value::Text(schema)), Some(ast::Value::Text(table))) =
            (row.get(8), row.get(1))
        else {
            continue;
        };
        if let Some(trig) = decode_trigger(&row, schema, table)? {
            out.push(RecordedTrigger {
                schema: schema.clone(),
                table: table.clone(),
                name: trig.name,
                when: trig.when,
                action: trig.action,
                record: trig.action_record.map(|names| (*names).clone()),
                when_kept: trig.when_kept,
            });
        }
    }
    Ok(out)
}

/// A trigger as `information_schema.triggers` lists it.
pub(super) struct ListedTrigger {
    pub(super) schema: String,
    pub(super) table: String,
    pub(super) name: String,
    pub(super) timing: ast::TriggerTiming,
    pub(super) events: Vec<ast::TriggerEvent>,
    pub(super) for_each: ast::TriggerForEach,
    pub(super) when: Option<String>,
    pub(super) action: String,
}

/// Every trigger, with its timing, events, orientation, condition and action.
pub(super) fn listed_triggers(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<ListedTrigger>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        let (Some(ast::Value::Text(schema)), Some(ast::Value::Text(table))) =
            (row.get(8), row.get(1))
        else {
            continue;
        };
        if let Some(trig) = decode_trigger(&row, schema, table)? {
            out.push(ListedTrigger {
                schema: schema.clone(),
                table: table.clone(),
                name: trig.name,
                timing: trig.timing,
                events: trig.events,
                for_each: trig.for_each,
                when: trig.when,
                action: trig.action,
            });
        }
    }
    Ok(out)
}

/// The functions the `WHEN` condition `when` of a trigger on `table` calls, analyzed as it is
/// evaluated when the trigger fires, with `NEW` and `OLD` read as rows of nulls. A function called
/// by name alone is found through the search path of the session making the trigger (`names`
/// `None`), as the reference resolves a `WHEN` when the trigger is made, or (a trigger read again)
/// in the schema `names` binds it to, else the default schema, as it is found when the trigger
/// fires.
pub(super) fn when_calls(
    when: &str,
    table: &TableSchema,
    names: Option<&crate::analyzer::NameBindings>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> (Result<(), Error>, Vec<crate::analyzer::RoutineCall>) {
    let nulls = vec![ast::Value::Null; table.columns.len()];
    let refs = RowRefs {
        schema: table,
        old: Some(&nulls),
        new: Some(&nulls),
        function_body: false,
    };
    crate::analyzer::recording_calls(|| {
        let mut stmt = crate::parse(&format!("SELECT ({when}) AS w"))?;
        substitute_row_refs(&mut stmt, &refs)?;
        crate::analyzer::reading_stored_text(true, || {
            let superuser = crate::BOOTSTRAP_SUPERUSER.to_owned();
            let catalog = match names {
                None => ExecCatalog::for_stored_definition(
                    engine,
                    txn,
                    superuser,
                    super::function::session_routine_path(),
                ),
                Some(names) => ExecCatalog::for_stored_definition(
                    engine,
                    txn,
                    superuser,
                    vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
                )
                .binding(names.clone()),
            };
            // A type it names by name alone is the default schema's, as when the trigger fires.
            crate::analyzer::types_in_default_schema(|| crate::analyze(stmt, &catalog)).map(drop)
        })
    })
}

/// The `WHEN` condition `when` of the trigger `plan` makes, as it is stored: each type it names by
/// name alone and finds through the search path of the session making the trigger outside the
/// default schema written with that schema, since the condition is read with the default schema as
/// its search path when the trigger fires ([`crate::analyzer::binding_stored_types`]). A condition
/// that does not analyze is kept as written, for [`super::routine_deps::make_trigger`] to refuse.
/// Each sequence it names as a literal is then bound too ([`bind_when_sequences`]). With it, the
/// sequences the analysis found it naming by a name known now, whatever the spelling, each with its
/// identity ([`crate::analyzer::binding_stored_names`]): what its record keeps
/// ([`made_when_record`]). `None` for a condition that does not analyze.
///
/// # Errors
/// What [`bind_when_sequences`] returns; storage errors.
fn bind_when_types(
    when: &str,
    plan: &CreateTriggerPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(String, Option<crate::analyzer::NameBindings>), Error> {
    let Some(table) = engine.lookup_table_as_of_in(txn, &plan.schema, &plan.table)? else {
        return Ok((when.to_owned(), None));
    };
    let nulls = vec![ast::Value::Null; table.columns.len()];
    let refs = RowRefs {
        schema: &table,
        old: Some(&nulls),
        new: Some(&nulls),
        function_body: false,
    };
    let analyzed = crate::analyzer::reading_stored_text(true, || {
        crate::analyzer::binding_stored_names(when, || {
            let mut stmt = crate::parse(&format!("SELECT ({when}) AS w"))?;
            substitute_row_refs(&mut stmt, &refs)?;
            let catalog = ExecCatalog::for_stored_definition(
                engine,
                txn,
                crate::BOOTSTRAP_SUPERUSER.to_owned(),
                super::function::session_routine_path(),
            );
            crate::analyze(stmt, &catalog).map(drop)
        })
    });
    let (bound, noted) = analyzed.map_or_else(
        |_| (when.to_owned(), None),
        |((), bound, noted)| (bound, Some(noted)),
    );
    Ok((
        bind_when_sequences(&bound, &plan.schema, engine, txn)?,
        noted,
    ))
}

/// The sequences the `WHEN` condition `when` of a trigger on `table` names by a name known now,
/// analyzed with `path` as its search path, as [`bind_when_types`] finds them; `None` for a
/// condition that does not analyze.
fn when_sequence_names(
    when: &str,
    table: &TableSchema,
    path: Vec<String>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Option<crate::analyzer::NameBindings> {
    let nulls = vec![ast::Value::Null; table.columns.len()];
    let refs = RowRefs {
        schema: table,
        old: Some(&nulls),
        new: Some(&nulls),
        function_body: false,
    };
    let analyzed = crate::analyzer::reading_stored_text(true, || {
        crate::analyzer::binding_stored_names(when, || {
            let mut stmt = crate::parse(&format!("SELECT ({when}) AS w"))?;
            substitute_row_refs(&mut stmt, &refs)?;
            let catalog = ExecCatalog::for_stored_definition(
                engine,
                txn,
                crate::BOOTSTRAP_SUPERUSER.to_owned(),
                path,
            );
            crate::analyze(stmt, &catalog).map(drop)
        })
    });
    analyzed.ok().map(|((), _, noted)| noted)
}

/// Remove every trigger declared on `schema.table`, for when the table is dropped.
///
/// Without this the rows outlive their table, and a later table of the same name inherits triggers
/// nobody declared on it — the same shape as the orphaned policies the drop already cleans up.
pub(super) fn delete_triggers_for_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(());
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if trigger_row_is_for(&decode_catalog_row(&bytes)?, schema, table) {
            victims.push(tid);
        }
    }
    drop(scan);
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(())
}

/// `ALTER TABLE … RENAME TO`: re-key every trigger of `schema.old` to `schema.new`, so the renamed
/// table keeps firing them and the old name carries none.
pub(super) fn rename_triggers_for_table(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    old: &str,
    new: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(());
    };
    let mut moving = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        if trigger_row_is_for(&row, schema, old) {
            moving.push((tid, row));
        }
    }
    drop(scan);
    for (tid, mut row) in moving {
        engine.delete(txn, cat.id, tid)?;
        if let Some(table) = row.get_mut(1) {
            *table = ast::Value::Text(new.to_owned());
        }
        // `decode_catalog_row` pads a legacy row to the current width, so every row re-encodes at
        // the eleven-column shape, its records kept.
        let bytes = row::encode(&row, &TRIGGER_CATALOG_SCHEMA)?;
        engine.insert(txn, cat.id, &bytes)?;
    }
    Ok(())
}

/// Whether a trigger named `name` exists on `table`.
pub(super) fn trigger_exists(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    name: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(false);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        if row_matches(&row, schema, table, name) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Remove the `(table, name)` trigger row, returning whether one was deleted.
pub(super) fn delete_trigger_row(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    name: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(false);
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        if row_matches(&row, schema, table, name) {
            victims.push(tid);
        }
    }
    let deleted = !victims.is_empty();
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(deleted)
}

/// Whether a decoded catalog row is the trigger `(schema, table, name)`.
fn row_matches(row: &[ast::Value], schema: &str, table: &str, name: &str) -> bool {
    trigger_row_is_for(row, schema, table)
        && matches!(row.first(), Some(ast::Value::Text(n)) if n == name)
}

// === Firing ===============================================================

/// The triggers relevant to one DML statement on a table, partitioned by timing × granularity, loaded
/// once per statement so the per-row firing loop carries no catalog cost.
pub(super) struct TriggerSet {
    /// The event the statement performs (what `TG_OP` reports).
    event: ast::TriggerEvent,
    /// What conforming a row a trigger rewrote takes of the table, loaded at the first rewrite.
    conform: std::cell::OnceCell<super::dml::ConformContext>,
    before_row: Vec<StoredTrigger>,
    after_row: Vec<StoredTrigger>,
    before_stmt: Vec<StoredTrigger>,
    after_stmt: Vec<StoredTrigger>,
    /// `INSTEAD OF ... FOR EACH ROW` (views only): fires in place of the write.
    instead_row: Vec<StoredTrigger>,
}

impl TriggerSet {
    /// Whether no trigger of any timing/granularity fires for this statement — the streaming
    /// `INSERT ... SELECT` precondition (statement-level triggers must fire exactly once, which a
    /// per-batch [`insert_rows`](super::dml) pass cannot guarantee).
    pub(super) const fn is_empty(&self) -> bool {
        self.before_row.is_empty()
            && self.after_row.is_empty()
            && self.before_stmt.is_empty()
            && self.after_stmt.is_empty()
            && self.instead_row.is_empty()
    }

    /// Whether any per-row trigger fires before the write (gates the before-row loop).
    pub(super) const fn has_before_row(&self) -> bool {
        !self.before_row.is_empty()
    }

    /// Whether any per-row trigger fires after the write (gates the after-row loop).
    pub(super) const fn has_after_row(&self) -> bool {
        !self.after_row.is_empty()
    }

    /// Whether any per-row trigger fires at all — for `UPDATE`/`DELETE`, the signal that the old row
    /// image must be captured so `OLD.col` can be bound.
    pub(super) const fn needs_old_image(&self) -> bool {
        self.has_before_row() || self.has_after_row()
    }

    /// Fire the `BEFORE ... FOR EACH STATEMENT` triggers (once).
    pub(super) fn fire_stmt_before(
        &self,
        table: &TableSchema,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<(), Error> {
        fire_each(
            &self.before_stmt,
            self.event,
            table,
            None,
            None,
            engine,
            txn,
        )
    }

    /// This set, keeping its statement-level triggers only when `keep` is set. A statement that
    /// names a partitioned or inheritance parent fires the parent's statement triggers only, not
    /// those of the descendants its rows land in: those parts load their triggers with `keep`
    /// false (their row-level triggers still run).
    #[must_use]
    pub(super) fn statement_triggers_if(mut self, keep: bool) -> Self {
        if !keep {
            self.before_stmt.clear();
            self.after_stmt.clear();
        }
        self
    }

    /// Fire the `AFTER ... FOR EACH STATEMENT` triggers (once).
    pub(super) fn fire_stmt_after(
        &self,
        table: &TableSchema,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<(), Error> {
        fire_each(&self.after_stmt, self.event, table, None, None, engine, txn)
    }

    /// Fire the `BEFORE ... FOR EACH ROW` triggers for one affected row. A trigger function may
    /// rewrite the new row (`NEW.col := ...` then `RETURN NEW`), which `new` then holds, conformed
    /// to the table as a written row is; or return `NULL`, which skips the row: the caller must
    /// then leave it unwritten, and the triggers after the skipping one do not run.
    pub(super) fn fire_row_before(
        &self,
        table: &TableSchema,
        old: Option<&[ast::Value]>,
        mut new: Option<&mut Vec<ast::Value>>,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<BeforeRow, Error> {
        let mut rewritten = false;
        for trig in &self.before_row {
            let current = new.as_deref().map(Vec::as_slice);
            match fire_one(trig, self.event, table, old, current, engine, txn)? {
                Fired::Proceed => {},
                Fired::Skip => return Ok(BeforeRow::Skip),
                Fired::Replace(row) => {
                    if let Some(slot) = new.as_deref_mut() {
                        *slot = row;
                        rewritten = true;
                    }
                },
            }
        }
        if rewritten && let Some(slot) = new {
            if self.conform.get().is_none() {
                let _ = self
                    .conform
                    .set(super::dml::ConformContext::load(table, engine, txn)?);
            }
            if let Some(context) = self.conform.get() {
                let row = std::mem::take(slot);
                *slot = super::dml::conform_trigger_row(table, row, context)?;
            }
        }
        Ok(BeforeRow::Proceed)
    }

    /// Fire the `BEFORE ... FOR EACH ROW` triggers over a statement's rows, in order, dropping the
    /// rows a trigger skipped. `parts` splits an item into its old row and its new row.
    pub(super) fn fire_rows_before<T>(
        &self,
        table: &TableSchema,
        rows: &mut Vec<T>,
        parts: RowParts<T>,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<(), Error> {
        if !self.has_before_row() {
            return Ok(());
        }
        let mut failure = None;
        rows.retain_mut(|item| {
            if failure.is_some() {
                return true;
            }
            let (old, new) = parts(item);
            match self.fire_row_before(table, old, new, engine, txn) {
                Ok(BeforeRow::Proceed) => true,
                Ok(BeforeRow::Skip) => false,
                Err(e) => {
                    failure = Some(e);
                    true
                },
            }
        });
        failure.map_or(Ok(()), Err)
    }

    /// Fire the `AFTER ... FOR EACH ROW` triggers for one affected row.
    pub(super) fn fire_row_after(
        &self,
        table: &TableSchema,
        old: Option<&[ast::Value]>,
        new: Option<&[ast::Value]>,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<(), Error> {
        fire_each(&self.after_row, self.event, table, old, new, engine, txn)
    }

    /// Whether any `INSTEAD OF ... FOR EACH ROW` trigger replaces the write.
    pub(super) const fn has_instead_row(&self) -> bool {
        !self.instead_row.is_empty()
    }

    /// Fire the `INSTEAD OF ... FOR EACH ROW` triggers for one proposed row — the write itself.
    pub(super) fn fire_row_instead(
        &self,
        table: &TableSchema,
        old: Option<&[ast::Value]>,
        new: Option<&[ast::Value]>,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<(), Error> {
        fire_each(&self.instead_row, self.event, table, old, new, engine, txn)
    }
}

/// Splits a staged row item into its old row and its (mutable) new row.
pub(super) type RowParts<T> = fn(&mut T) -> (Option<&[ast::Value]>, Option<&mut Vec<ast::Value>>);

/// What the `BEFORE ... FOR EACH ROW` triggers decided for one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BeforeRow {
    /// Write the row (as the triggers left it).
    Proceed,
    /// A trigger returned `NULL`: leave the row unwritten.
    Skip,
}

/// What one trigger firing asks of the row it fired for (heeded for `BEFORE ... FOR EACH ROW`).
enum Fired {
    /// Go on with the row unchanged.
    Proceed,
    /// Go on with this row in place of the new row.
    Replace(Vec<ast::Value>),
    /// Skip the row.
    Skip,
}

/// Whether the view at `key` (schema-qualified; bare = `public`) has an enabled `INSTEAD OF`
/// trigger for `event` — the analyzer's gate for planning view DML as trigger firings.
pub fn view_has_instead_of_trigger(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    event: ast::TriggerEvent,
) -> Result<bool, Error> {
    let (schema, name) = crate::analyzer::split_qualified(key);
    let set = load_table_triggers(
        schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
        name,
        event,
        engine,
        txn,
    )?;
    Ok(set.has_instead_row())
}

/// Load the triggers on `table` that fire on `event`, partitioned by timing × granularity. The fast
/// path (no trigger catalog, or no matching trigger) costs a single catalog lookup.
pub(super) fn load_table_triggers(
    schema: &str,
    table: &str,
    event: ast::TriggerEvent,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<TriggerSet, Error> {
    let mut set = TriggerSet {
        event,
        conform: std::cell::OnceCell::new(),
        before_row: Vec::new(),
        after_row: Vec::new(),
        before_stmt: Vec::new(),
        after_stmt: Vec::new(),
        instead_row: Vec::new(),
    };
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(set);
    };
    // A partition also runs the row-level triggers of every partitioned table above it: a trigger
    // declared on a partitioned parent applies to each row whichever partition holds it, including
    // a partition attached after the trigger was created. Statement-level triggers are not
    // inherited, and neither is anything across a plain INHERITS edge.
    let ancestors = partition_ancestors(schema, table, engine, txn)?;
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        let trig = if let Some(trig) = decode_trigger(&row, schema, table)? {
            trig
        } else {
            let mut inherited = None;
            for (ancestor_schema, ancestor) in &ancestors {
                if let Some(trig) = decode_trigger(&row, ancestor_schema, ancestor)? {
                    inherited = Some(trig);
                    break;
                }
            }
            match inherited {
                Some(trig)
                    if trig.for_each == ast::TriggerForEach::Row
                        && trig.timing != ast::TriggerTiming::InsteadOf =>
                {
                    trig
                },
                _ => continue,
            }
        };
        // A disabled trigger stays in the catalog but never fires
        // (`ALTER TABLE ... DISABLE TRIGGER`).
        if !trig.enabled {
            continue;
        }
        if !trig.events.contains(&event) {
            continue;
        }
        match (trig.timing, trig.for_each) {
            (ast::TriggerTiming::Before, ast::TriggerForEach::Row) => set.before_row.push(trig),
            (ast::TriggerTiming::After, ast::TriggerForEach::Row) => set.after_row.push(trig),
            // INSTEAD OF is row-level only (enforced at CREATE); a statement-granularity row
            // in the catalog can only come from a hand-edited store — bucket it the same.
            (ast::TriggerTiming::InsteadOf, _) => set.instead_row.push(trig),
            (ast::TriggerTiming::Before, ast::TriggerForEach::Statement) => {
                set.before_stmt.push(trig);
            },
            (ast::TriggerTiming::After, ast::TriggerForEach::Statement) => {
                set.after_stmt.push(trig);
            },
        }
    }
    // Deterministic firing order: by trigger name within each bucket (SQL leaves it implementation-
    // defined; a stable order keeps results reproducible).
    for bucket in [
        &mut set.before_row,
        &mut set.after_row,
        &mut set.before_stmt,
        &mut set.after_stmt,
    ] {
        bucket.sort_by(|a, b| a.name.cmp(&b.name));
    }
    // A `WHEN` condition calls the functions recorded for it when the trigger was made, whatever
    // the search path of the statement that fires it.
    for trig in set
        .before_row
        .iter_mut()
        .chain(&mut set.after_row)
        .chain(&mut set.before_stmt)
        .chain(&mut set.after_stmt)
        .chain(&mut set.instead_row)
        .filter(|t| t.when.is_some())
    {
        let calls = super::routine_deps::recorded_names(
            engine,
            txn,
            super::routine_deps::Kind::Trigger,
            &trig.on.0,
            &trig.on.1,
            &trig.name,
        )?;
        trig.when_record = Some(std::sync::Arc::new(when_record(engine, txn, trig, calls)?));
    }
    fill_default_action_names(&mut set, engine, txn)?;
    Ok(set)
}

/// Give each trigger of `set` its record with the schemas it may not read shut off
/// ([`trusted_action_names`]): read here, once per statement, not at every row the trigger fires
/// for. A trigger an earlier release made that has no record yet is
/// [`Frozen::Unchecked`](crate::analyzer::Frozen::Unchecked).
///
/// # Errors
/// Propagates storage errors.
fn fill_default_action_names(
    set: &mut TriggerSet,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for trig in set
        .before_row
        .iter_mut()
        .chain(&mut set.after_row)
        .chain(&mut set.before_stmt)
        .chain(&mut set.after_stmt)
        .chain(&mut set.instead_row)
        .filter(|t| execute_function_target(&t.action).is_none())
    {
        let names = match &trig.action_record {
            Some(names) => trusted_action_names(engine, txn, trig, (**names).clone())?,
            None => super::function::unchecked_names(),
        };
        trig.action_record = Some(std::sync::Arc::new(names));
    }
    Ok(())
}

/// `names`, the record of the trigger `trig`, with every schema shut off that is not the one it was
/// made over or, for a schema it noted as absent, that neither the table's owner nor a superuser
/// owns ([`super::function::trusted_names`]).
///
/// # Errors
/// Propagates storage errors.
fn trusted_action_names(
    engine: &dyn StorageEngine,
    txn: TxnId,
    trig: &StoredTrigger,
    names: crate::analyzer::RoutineNames,
) -> Result<crate::analyzer::RoutineNames, Error> {
    let of = crate::analyzer::RoutineOf::Trigger {
        schema: trig.on.0.clone(),
        table: trig.on.1.clone(),
        name: trig.name.clone(),
    };
    super::function::trusted_names(engine, txn, names, of)
}

/// The partitioned tables above `schema.table`, nearest first, as `(schema, name)`; empty for a
/// table that is not a partition (one cheap probe when the database has no partitioning at all).
pub(super) fn partition_ancestors(
    schema: &str,
    table: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, String)>, Error> {
    const MAX_DEPTH: usize = 64;
    let mut out = Vec::new();
    if !super::partition::has_any(engine, txn)? {
        return Ok(out);
    }
    let edges = super::partition::partition_edges(engine, txn)?;
    let mut key = crate::analyzer::qualified_display(schema, table);
    // The depth cap guards a hand-edited catalog with a cycle; DDL cannot create one.
    while out.len() < MAX_DEPTH {
        let Some((_, parent)) = edges.iter().find(|(child, _)| *child == key) else {
            break;
        };
        let (parent_schema, parent_name) = crate::analyzer::split_qualified(parent);
        out.push((
            parent_schema
                .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
                .to_owned(),
            parent_name.to_owned(),
        ));
        key.clone_from(parent);
    }
    Ok(out)
}

/// Every partition below `schema.table`, at any depth, as `(schema, name)`.
fn partition_descendants(
    schema: &str,
    table: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, String)>, Error> {
    let mut out = Vec::new();
    if !super::partition::has_any(engine, txn)? {
        return Ok(out);
    }
    let edges = super::partition::partition_edges(engine, txn)?;
    let mut keys = vec![crate::analyzer::qualified_display(schema, table)];
    while let Some(key) = keys.pop() {
        for (child, _) in edges.iter().filter(|(_, parent)| *parent == key) {
            // A guard against a hand-edited catalog with a cycle; DDL cannot create one.
            if out.len() > edges.len() {
                return Ok(out);
            }
            let (child_schema, child_name) = crate::analyzer::split_qualified(child);
            out.push((
                child_schema
                    .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
                    .to_owned(),
                child_name.to_owned(),
            ));
            keys.push(child.clone());
        }
    }
    Ok(out)
}

/// Refuse a trigger named `name` on `schema.table` that would share its name with a trigger it runs
/// or that runs on a partition below it: a partition runs the row-level triggers of the tables above
/// it, so it cannot have one of their names, and a row-level trigger (`row`) on a partitioned table
/// runs on every partition below it, so the name must be free on each of them.
fn check_partition_trigger_name(
    schema: &str,
    table: &str,
    name: &str,
    row: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for (ancestor_schema, ancestor) in partition_ancestors(schema, table, engine, txn)? {
        if has_row_trigger(engine, txn, &ancestor_schema, &ancestor, name)? {
            return Err(Error::TriggerExists {
                name: name.to_owned(),
                table: table.to_owned(),
            });
        }
    }
    if row {
        for (sub_schema, sub) in partition_descendants(schema, table, engine, txn)? {
            if trigger_exists(engine, txn, &sub_schema, &sub, name)? {
                return Err(Error::TriggerExists {
                    name: name.to_owned(),
                    table: sub,
                });
            }
        }
    }
    Ok(())
}

/// Refuse changing (`action`: drop, rename) a trigger named `name` on the partition `schema.table`
/// when the partition only runs it because a table above it has it.
fn refuse_inherited_trigger(
    schema: &str,
    table: &str,
    name: &str,
    action: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if trigger_exists(engine, txn, schema, table, name)? {
        return Ok(());
    }
    for (ancestor_schema, ancestor) in partition_ancestors(schema, table, engine, txn)? {
        if has_row_trigger(engine, txn, &ancestor_schema, &ancestor, name)? {
            return Err(Error::Coded {
                message: format!(
                    "cannot {action} trigger \"{name}\" on table \"{table}\" because trigger \
                     \"{name}\" on table \"{ancestor}\" requires it; {action} it on \"{ancestor}\" \
                     instead"
                ),
                sqlstate: "2BP01", // dependent_objects_still_exist
            });
        }
    }
    Ok(())
}

/// Whether `schema.table` has a row-level trigger named `name`.
fn has_row_trigger(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    table: &str,
    name: &str,
) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(false);
    };
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        if let Some(trig) = decode_trigger(&row, schema, table)?
            && trig.name == name
            && trig.for_each == ast::TriggerForEach::Row
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuse to make `child` (and the partitions under it) a partition of `parent` when one of them
/// has a trigger named like a row-level trigger of `parent` or a table above it: the partition
/// would run both under one name.
pub(super) fn check_attach_trigger_names(
    parent_schema: &str,
    parent: &str,
    child_schema: &str,
    child: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, TRIGGER_CATALOG)? else {
        return Ok(());
    };
    let mut above = vec![(parent_schema.to_owned(), parent.to_owned())];
    above.extend(partition_ancestors(parent_schema, parent, engine, txn)?);
    let mut below = vec![(child_schema.to_owned(), child.to_owned())];
    below.extend(partition_descendants(child_schema, child, engine, txn)?);
    let mut inherited: Vec<String> = Vec::new();
    let mut own: Vec<(String, String)> = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = decode_catalog_row(&bytes)?;
        for (s, t) in &above {
            if let Some(trig) = decode_trigger(&row, s, t)?
                && trig.for_each == ast::TriggerForEach::Row
            {
                inherited.push(trig.name);
            }
        }
        for (s, t) in &below {
            if let Some(trig) = decode_trigger(&row, s, t)? {
                own.push((trig.name, t.clone()));
            }
        }
    }
    if let Some((name, table)) = own.into_iter().find(|(name, _)| inherited.contains(name)) {
        return Err(Error::TriggerExists { name, table });
    }
    Ok(())
}

/// Decode one catalog row into a [`StoredTrigger`] if it belongs to `table`; `None` otherwise.
fn decode_trigger(
    row: &[ast::Value],
    schema: &str,
    table: &str,
) -> Result<Option<StoredTrigger>, Error> {
    let text = |index: usize| -> Result<String, Error> {
        match row.get(index) {
            Some(ast::Value::Text(s)) => Ok(s.clone()),
            _ => Err(Error::MalformedTuple { offset: index }),
        }
    };
    // The namespace as well as the name: a row filed against `app.t` must not fire on `public.t`.
    // Matching on the name alone is what let a trigger declared on one table run on another user's
    // write to a same-named one, with the writer's privileges.
    if !trigger_row_is_for(row, schema, table) {
        return Ok(None);
    }
    let timing = match text(2)?.as_str() {
        "before" => ast::TriggerTiming::Before,
        "instead of" => ast::TriggerTiming::InsteadOf,
        _ => ast::TriggerTiming::After,
    };
    let events: Vec<ast::TriggerEvent> = text(3)?
        .split(',')
        .filter_map(ast::TriggerEvent::parse_keyword)
        .collect();
    let for_each = match text(4)?.as_str() {
        "statement" => ast::TriggerForEach::Statement,
        _ => ast::TriggerForEach::Row,
    };
    let when_text = text(5)?;
    let when = if when_text.is_empty() {
        None
    } else {
        Some(when_text)
    };
    Ok(Some(StoredTrigger {
        name: text(0)?,
        timing,
        events,
        for_each,
        when,
        action: text(6)?,
        // Column 7 exists on every row [`decode_catalog_row`] returns (legacy rows are padded
        // enabled); anything but the explicit "f" counts as enabled.
        enabled: text(7)? != "f",
        on: (schema.to_owned(), table.to_owned()),
        when_record: None,
        when_kept: crate::analyzer::RoutineNames::decode(&text(10)?),
        action_record: crate::analyzer::RoutineNames::decode(&text(9)?).map(std::sync::Arc::new),
    }))
}

/// Fire each trigger in `bucket` for the given `(old, new)` row binding.
fn fire_each(
    bucket: &[StoredTrigger],
    event: ast::TriggerEvent,
    table: &TableSchema,
    old: Option<&[ast::Value]>,
    new: Option<&[ast::Value]>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for trig in bucket {
        fire_one(trig, event, table, old, new, engine, txn)?;
    }
    Ok(())
}

/// Fire a single trigger: evaluate its `WHEN` guard (if any) and, if it passes, run its action with
/// `NEW`/`OLD` bound. Runs re-entrantly in the same transaction, once the stack check lets it.
fn fire_one(
    trig: &StoredTrigger,
    event: ast::TriggerEvent,
    table: &TableSchema,
    old: Option<&[ast::Value]>,
    new: Option<&[ast::Value]>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Fired, Error> {
    crate::stack::check()?;
    let mut refs = RowRefs {
        schema: table,
        old,
        new,
        function_body: false,
    };
    if let Some(when) = &trig.when
        && !eval_when(trig, when, &refs, engine, txn)?
    {
        return Ok(Fired::Proceed);
    }
    // `EXECUTE FUNCTION name()`: run the function's NusaScript body with `NEW`/`OLD` and the
    // trigger variables bound.
    if let Some(func_name) = execute_function_target(&trig.action) {
        refs.function_body = true;
        return fire_trigger_function(func_name, trig, event, &refs, engine, txn);
    }
    let mut stmt = crate::parse(&trig.action)?;
    substitute_row_refs(&mut stmt, &refs)?;
    // The action resolves its names by the trigger's record, whoever writes the table: never
    // through the writer's search path or temporary schema, nor the body of a routine whose
    // statement fired it.
    let names = trig.action_record.as_ref().map_or_else(
        || std::sync::Arc::new(super::function::unchecked_names()),
        std::sync::Arc::clone,
    );
    let body = super::function::RunningBody {
        names,
        label: format!(
            "trigger {} on {}",
            trig.name,
            crate::analyzer::qualified_display(&trig.on.0, &trig.on.1)
        )
        .into(),
        made: std::rc::Rc::default(),
        protected: true,
    };
    body.refuse_frozen()?;
    super::function::running_body(Some(body), || {
        let logical = super::analyze_routine_statement(stmt, engine, txn)?;
        super::dispatch_routine_statement(crate::plan(logical), engine, txn)
    })?;
    Ok(Fired::Proceed)
}

/// If `action` is the canonical `EXECUTE FUNCTION <name>()` form, return the function name. The
/// action text is generated by the parser in exactly this shape, so an exact prefix/suffix match is
/// sufficient (and can never collide with a data-statement action, which never starts this way).
pub(super) fn execute_function_target(action: &str) -> Option<&str> {
    let name = action
        .strip_prefix("EXECUTE FUNCTION ")?
        .strip_suffix("()")?;
    (!name.is_empty()).then_some(name)
}

/// Resolve an `EXECUTE FUNCTION` target to its definition, enforcing that it exists and is a callable
/// NusaScript routine that takes no parameters (a trigger passes none). Used both at CREATE TRIGGER
/// time (to fail fast) and at fire time (to run the body).
fn load_trigger_function(
    func_name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<crate::FunctionDef, Error> {
    let def = super::function::lookup_function_definition(engine, txn, func_name)?
        .ok_or_else(|| Error::UnknownFunction(func_name.to_owned()))?;
    if def.language != ast::FunctionLanguage::NusaScript || !crate::parser::is_script(&def.body) {
        return Err(Error::InvalidStatement(format!(
            "trigger function `{func_name}` must be a NusaScript function with a BEGIN … END body"
        )));
    }
    if def.param_count != 0 {
        return Err(Error::InvalidStatement(format!(
            "trigger function `{func_name}` must take no parameters"
        )));
    }
    Ok(def)
}

/// Fire an `EXECUTE FUNCTION` trigger: run the function's NusaScript body in the caller's
/// transaction with `OLD` bound to the old row's values, `NEW` to a record of variables the body may
/// assign (`NEW.col := ...`), and the trigger variables (`TG_OP`, `TG_NAME`, `TG_WHEN`, `TG_LEVEL`,
/// `TG_TABLE_NAME`, `TG_TABLE_SCHEMA`, `TG_RELNAME`, `TG_NARGS`). The row its `RETURN` names is
/// what a `BEFORE ... FOR EACH ROW` firing goes on with: `NEW` as the body left it, `OLD`, or
/// `NULL` to skip the row; a body that ends without naming one goes on with `NEW` as left. Runs
/// behind the shared depth guard, so cascades are still bounded.
fn fire_trigger_function(
    func_name: &str,
    trig: &StoredTrigger,
    event: ast::TriggerEvent,
    refs: &RowRefs<'_>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Fired, Error> {
    let def = load_trigger_function(func_name, engine, txn)?;
    let mut block = crate::parser::parse_script(&def.body)?;
    sub_script_block(&mut block, refs)?;
    let mut env = trigger_variables(trig, event, refs.schema);
    if let Some(new) = refs.new {
        for (column, value) in refs.schema.columns.iter().zip(new) {
            // A field read while NULL is bound like a NULL of its column (`column_null`).
            env.insert_typed(new_field(&column.name), value.clone(), column.ty);
        }
    }
    // The body's names resolve by the function's record, whoever writes the table.
    let body = super::function::RunningBody {
        names: def.names,
        label: format!(
            "function {}()",
            crate::analyzer::qualified_display(&def.schema, func_name)
        )
        .into(),
        made: std::rc::Rc::default(),
        protected: true,
    };
    body.refuse_frozen()?;
    let (env, returned) = super::function::running_body(Some(body), || {
        super::script::run_trigger_block(&block, env, engine, txn)
    })?;
    let Some(new) = refs.new else {
        // A DELETE: the row goes unless the body returned `NULL` (or `NEW`, which is null here).
        return Ok(match returned {
            Some(TriggerReturn::Null | TriggerReturn::New) => Fired::Skip,
            Some(TriggerReturn::Old) | None => Fired::Proceed,
        });
    };
    match returned {
        Some(TriggerReturn::Null) => Ok(Fired::Skip),
        Some(TriggerReturn::Old) => Ok(refs
            .old
            .map_or(Fired::Skip, |old| Fired::Replace(old.to_vec()))),
        Some(TriggerReturn::New) | None => {
            let mut row = new.to_vec();
            let mut changed = false;
            for (column, slot) in refs.schema.columns.iter().zip(row.iter_mut()) {
                let Some(value) = env.get(&new_field(&column.name)) else {
                    continue;
                };
                if value != slot {
                    *slot = match value {
                        ast::Value::Null => ast::Value::Null,
                        value => super::eval::cast_value(value.clone(), column.ty)?,
                    };
                    changed = true;
                }
            }
            Ok(if changed {
                Fired::Replace(row)
            } else {
                Fired::Proceed
            })
        },
    }
}

/// The variable holding field `column` of the `NEW` record in a trigger function's environment.
fn new_field(column: &str) -> String {
    format!("new.{column}")
}

/// The trigger variables a trigger function sees, describing the firing.
fn trigger_variables(
    trig: &StoredTrigger,
    event: ast::TriggerEvent,
    table: &TableSchema,
) -> super::script::Env {
    let text = |s: &str| ast::Value::Text(s.to_owned());
    let op = match event {
        ast::TriggerEvent::Insert => "INSERT",
        ast::TriggerEvent::Update => "UPDATE",
        ast::TriggerEvent::Delete => "DELETE",
    };
    let when = match trig.timing {
        ast::TriggerTiming::Before => "BEFORE",
        ast::TriggerTiming::After => "AFTER",
        ast::TriggerTiming::InsteadOf => "INSTEAD OF",
    };
    let level = match trig.for_each {
        ast::TriggerForEach::Row => "ROW",
        ast::TriggerForEach::Statement => "STATEMENT",
    };
    super::script::Env::from([
        ("tg_op".to_owned(), text(op)),
        ("tg_name".to_owned(), text(&trig.name)),
        ("tg_when".to_owned(), text(when)),
        ("tg_level".to_owned(), text(level)),
        ("tg_table_name".to_owned(), text(&table.name)),
        ("tg_table_schema".to_owned(), text(&table.schema)),
        ("tg_relname".to_owned(), text(&table.name)),
        // A trigger passes no arguments (`EXECUTE FUNCTION f()` only).
        ("tg_nargs".to_owned(), ast::Value::Int(0)),
    ])
}

/// Evaluate a `WHEN (cond)` guard of `trig` against the bound row: `SELECT (cond)` after
/// substitution. A `TRUE` result fires the trigger; `FALSE`/`NULL` skip it (SQL three-valued
/// semantics). The condition runs as the trigger's, whoever writes the table: through its record
/// ([`when_record`]), never the writer's search path or temporary schema, and a sequence it reaches
/// by a name the record does not hold is checked as one a trigger action reaches.
fn eval_when(
    trig: &StoredTrigger,
    when: &str,
    refs: &RowRefs<'_>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    let mut stmt = crate::parse(&format!("SELECT ({when}) AS w"))?;
    substitute_row_refs(&mut stmt, refs)?;
    let names = trig.when_record.clone().unwrap_or_else(|| {
        std::sync::Arc::new(crate::analyzer::RoutineNames {
            path: vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
            ..Default::default()
        })
    });
    let body = super::function::RunningBody {
        names,
        label: format!(
            "trigger {} on {}",
            trig.name,
            crate::analyzer::qualified_display(&trig.on.0, &trig.on.1)
        )
        .into(),
        made: std::rc::Rc::default(),
        protected: true,
    };
    let result = super::function::running_body(Some(body), || {
        let logical = crate::analyzer::reading_stored_text(true, || {
            super::analyze_routine_statement(stmt, engine, txn)
        })?;
        super::dispatch(crate::plan(logical), engine, txn)
    })?;
    match result {
        ExecutionResult::Rows { rows, .. } => Ok(matches!(
            rows.first().and_then(|r| r.first()),
            Some(ast::Value::Bool(true))
        )),
        _ => Ok(false),
    }
}

/// What the `WHEN` condition of `trig` resolves its names through as the trigger fires: the
/// functions `calls` binds (those it was recorded calling), the default schema for any other name,
/// as a trigger's condition has always been read, and, as names its record holds, the sequences it
/// names with their schema (each one it named was bound so when it was made, see
/// [`bind_when_sequences`]). Its schemas are judged as a trigger action's are
/// ([`trusted_action_names`]): one the record noted an owner for when the trigger was made, or when
/// the upgrade pass completed it ([`made_when_record`]), is trusted while that role, the table's
/// owner or a superuser owns it, and a sequence reached by any other name is admitted only when the
/// table's owner, a superuser or the role writing the table owns it.
///
/// # Errors
/// Propagates storage errors.
fn when_record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    trig: &StoredTrigger,
    calls: crate::analyzer::NameBindings,
) -> Result<crate::analyzer::RoutineNames, Error> {
    let mut names = trig.when_kept.as_ref().map_or_else(
        || crate::analyzer::RoutineNames {
            reached: trig.when.as_deref().map(when_sequences).unwrap_or_default(),
            ..Default::default()
        },
        |kept| crate::analyzer::RoutineNames {
            owners: kept.owners.clone(),
            reached: kept.reached.clone(),
            ..Default::default()
        },
    );
    // The sequences its record binds and notes by identity, with the functions it calls.
    names.bindings = match &trig.when_kept {
        Some(kept) => calls.merged(&kept.bindings.sequences_only()),
        None => calls,
    };
    names.path = vec![nusadb_core::PUBLIC_SCHEMA.to_owned()];
    trusted_action_names(engine, txn, trig, names)
}

/// The sequences the `WHEN` condition `when` names as whole literals with their schema, as names a
/// record holds.
fn when_sequences(when: &str) -> Vec<(crate::analyzer::ReadKind, String, String)> {
    let mut reached = Vec::new();
    // A condition that does not tokenize names nothing to hold.
    let _ = crate::parser::rewrite_sequence_names(when, &mut |text| {
        if let Some([schema, name]) = crate::analyzer::sequence_name_parts(text).as_deref() {
            reached.push((
                crate::analyzer::ReadKind::Sequence,
                schema.clone(),
                name.clone(),
            ));
        }
        Ok(text.to_owned())
    });
    reached
}

/// The text of the record the `WHEN` condition `when` of the trigger `made` keeps
/// ([`made_when_record`]), empty for a trigger without a condition. Each sequence the condition
/// notes is held against its drop until the transaction ends ([`super::seq_identity::hold`]).
///
/// # Errors
/// `40001` while a sequence it notes is being dropped; storage errors.
fn when_kept_text(
    engine: &dyn StorageEngine,
    txn: TxnId,
    made: &super::routine_deps::MadeTrigger,
    when: Option<&str>,
    noted: Option<crate::analyzer::NameBindings>,
) -> Result<String, Error> {
    // Each sequence the condition notes is held until the trigger is kept, against its drop.
    if let Some(noted) = &noted {
        super::seq_identity::hold(engine, txn, noted.identities())?;
    }
    when.map(|when| made_when_record(engine, txn, made.bindings(), when, noted))
        .transpose()
        .map(|names| names.map(|names| names.encode()).unwrap_or_default())
}

/// The record the `WHEN` condition `when` of a trigger keeps as the trigger is made, or as the
/// upgrade pass completes one an earlier release made: the functions `calls` binds, the sequences
/// the analysis of the condition found it naming (`noted`, [`bind_when_types`]: each name it bound,
/// and each sequence with its identity, whatever the spelling), and the owner of each schema it
/// names now, so a schema of another role it was made over (a function of a shared schema it calls)
/// is read as long as that role owns it, and one dropped and made again by someone else is not. A
/// condition that did not analyze (`noted` `None`) keeps the sequences its text names with their
/// schema.
///
/// # Errors
/// Propagates storage errors.
fn made_when_record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    calls: crate::analyzer::NameBindings,
    when: &str,
    noted: Option<crate::analyzer::NameBindings>,
) -> Result<crate::analyzer::RoutineNames, Error> {
    let (bindings, reached) = match noted {
        Some(noted) => {
            let reached = noted
                .identities()
                .iter()
                .map(|i| {
                    (
                        crate::analyzer::ReadKind::Sequence,
                        i.schema.clone(),
                        i.name.clone(),
                    )
                })
                .collect();
            (calls.merged(&noted), reached)
        },
        None => (calls, when_sequences(when)),
    };
    let mut names = crate::analyzer::RoutineNames {
        bindings,
        path: vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
        reached,
        ..Default::default()
    };
    let (owners, _) = super::function::noted_owners(engine, txn, &names, when, &[])?;
    names.owners = owners;
    Ok(names)
}

/// The `WHEN` condition `when` of a trigger on a table of `table_schema` with the name of each
/// sequence it calls `nextval`, `currval` or `setval` with as a literal written with the schema it
/// finds now, as a column default binds its sequences: a qualified name in its schema, an
/// unqualified one through the session's temporary schema and search path. The condition reads
/// that sequence whoever writes the table. A computed name is left to be checked as the trigger
/// fires ([`when_record`]).
///
/// # Errors
/// `42704` for a sequence that does not exist; `0A000` for a literal that is only part of the name
/// (`nextval('app.' || 'ids')`), or a temporary sequence named by a trigger on a table that is not
/// temporary; storage errors.
fn bind_when_sequences(
    when: &str,
    table_schema: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<String, Error> {
    let lower = when.to_ascii_lowercase();
    if !["nextval", "currval", "setval"]
        .iter()
        .any(|name| lower.contains(name))
    {
        return Ok(when.to_owned());
    }
    // A literal joined to more text is only part of the name: binding it alone would read another
    // sequence than the condition computes, so it is refused, as in a column default.
    if crate::parser::names_sequence_in_part(when)? {
        return Err(Error::Unsupported(
            "a sequence function in the WHEN condition of a trigger must name its sequence as one \
             quoted string literal right inside the call, optionally cast to regclass, as in \
             nextval('<sequence>'), not a literal joined to more text"
                .to_owned(),
        ));
    }
    crate::parser::rewrite_sequence_names(when, &mut |text| {
        let key = super::ops::sequence_key(engine, text)?;
        if engine.lookup_sequence(&key)?.is_none() {
            return Err(Error::ObjectNotFound(format!(
                "sequence \"{text}\" does not exist"
            )));
        }
        let (schema, name) = super::coldefault::sequence_key_parts(&key, engine, txn)?;
        if schema.starts_with(crate::TEMP_SCHEMA_PREFIX) && schema != table_schema {
            return Err(Error::Unsupported(format!(
                "the WHEN condition of a trigger on a table that is not temporary cannot use the \
                 temporary sequence \"{text}\""
            )));
        }
        Ok(super::coldefault::bound_sequence_text(&schema, &name))
    })
}

// === NEW/OLD substitution =================================================

/// The `NEW`/`OLD` row binding for one firing: resolves `new.col` / `old.col` to literal values,
/// or, in a trigger function's body (`function_body`), `new.col` to the variable the body may
/// assign and a row the event lacks to null. A `NULL` is bound by `column_null`, never more strictly
/// than the column's non-null literals.
struct RowRefs<'a> {
    schema: &'a TableSchema,
    old: Option<&'a [ast::Value]>,
    new: Option<&'a [ast::Value]>,
    function_body: bool,
}

impl RowRefs<'_> {
    /// Resolve a qualified column to what replaces it: `Some(expr)` for a `new.`/`old.` reference,
    /// `None` for any other qualifier (left untouched — it refers to a real table/alias).
    fn resolve(&self, qualifier: &str, column: &str) -> Result<Option<ast::Expr>, Error> {
        let (row, which) = match qualifier {
            "new" => (self.new, "NEW"),
            "old" => (self.old, "OLD"),
            _ => return Ok(None),
        };
        let (index, def) = self
            .schema
            .columns
            .iter()
            .enumerate()
            .find(|(_, c)| c.name == column)
            .ok_or_else(|| Error::ColumnNotFound {
                table: self.schema.name.clone(),
                column: column.to_owned(),
            })?;
        let Some(row) = row else {
            // A trigger function shared by several events reads the row its event lacks (`OLD`
            // in an INSERT, `NEW` in a DELETE) as null, so a branch on `TG_OP` can name both.
            if self.function_body {
                return Ok(Some(super::script::column_null(def.ty)));
            }
            return Err(Error::InvalidStatement(format!(
                "{which} is not available in this trigger event"
            )));
        };
        if self.function_body && which == "NEW" {
            // Bound when the body runs, to the field's current value (typed even when NULL).
            return Ok(Some(ast::Expr::Column(new_field(column))));
        }
        // Bound by `column_value`: typed by the column wherever its values are, so a NULL is never
        // stricter than them (`NEW.a + INTERVAL '1 day'` on a TIMESTAMPTZ column, `cardinality(NEW.ar)`
        // on an array column), bare for a text column (`NEW.tx = 1`).
        let value = row.get(index).ok_or_else(|| internal_index(index))?;
        Ok(Some(super::script::column_value(value, def.ty)))
    }
}

/// Replace every `NEW.col` / `OLD.col` reference in `stmt` with the bound row's literal value. Walks
/// the full statement (mirroring [`crate::params`]'s parameter substitution) so references nested in
/// subqueries, `CASE`, function arguments, etc. are all bound.
fn substitute_row_refs(stmt: &mut ast::Statement, refs: &RowRefs<'_>) -> Result<(), Error> {
    match stmt {
        ast::Statement::Select(select) => sub_select(select, refs),
        ast::Statement::SetOperation(set) => sub_set_body(&mut set.body, refs),
        ast::Statement::Insert(insert) => {
            match &mut insert.source {
                ast::InsertSource::Values(rows) => {
                    for row in rows.iter_mut() {
                        // A `None` cell is an explicit `DEFAULT` — nothing to substitute.
                        for expr in row.iter_mut().flatten() {
                            sub_expr(expr, refs)?;
                        }
                    }
                },
                ast::InsertSource::Select(select) => sub_select(select, refs)?,
                ast::InsertSource::DefaultValues => {},
            }
            sub_items(&mut insert.returning, refs)
        },
        ast::Statement::Update(update) => {
            for assignment in &mut update.assignments {
                if let Some(value) = &mut assignment.value {
                    sub_expr(value, refs)?;
                }
            }
            sub_from(update.from.as_mut(), refs)?;
            sub_opt(update.filter.as_mut(), refs)?;
            sub_items(&mut update.returning, refs)
        },
        ast::Statement::Delete(delete) => {
            sub_from(delete.using.as_mut(), refs)?;
            sub_opt(delete.filter.as_mut(), refs)?;
            sub_items(&mut delete.returning, refs)
        },
        // A trigger action is validated at CREATE time to be a data statement, so other statement
        // kinds never reach here.
        _ => Ok(()),
    }
}

fn sub_set_body(body: &mut ast::SelectBody, refs: &RowRefs<'_>) -> Result<(), Error> {
    crate::stack::grow_if_short(move || sub_set_body_step(body, refs))
}

/// [`sub_set_body`], with the stack to go on with.
fn sub_set_body_step(body: &mut ast::SelectBody, refs: &RowRefs<'_>) -> Result<(), Error> {
    match body {
        ast::SelectBody::Select(select) => sub_select(select, refs),
        ast::SelectBody::SetOp { left, right, .. } => {
            sub_set_body(left, refs)?;
            sub_set_body(right, refs)
        },
    }
}

fn sub_select(select: &mut ast::Select, refs: &RowRefs<'_>) -> Result<(), Error> {
    for cte in &mut select.with {
        match &mut cte.body {
            ast::CteBody::Query(q) => sub_set_body(q, refs)?,
            ast::CteBody::Modifying(stmt) => substitute_row_refs(stmt, refs)?,
        }
    }
    if let Some(ast::Distinct::On(exprs)) = &mut select.distinct {
        for expr in exprs {
            sub_expr(expr, refs)?;
        }
    }
    for item in &mut select.projection {
        if let ast::SelectItem::Expr { expr, .. } = item {
            sub_expr(expr, refs)?;
        }
    }
    sub_from(select.from.as_mut(), refs)?;
    sub_opt(select.filter.as_mut(), refs)?;
    sub_group_by(&mut select.group_by, refs)?;
    sub_opt(select.having.as_mut(), refs)?;
    for order in &mut select.order_by {
        sub_expr(&mut order.expr, refs)?;
    }
    Ok(())
}

fn sub_from(from: Option<&mut ast::FromClause>, refs: &RowRefs<'_>) -> Result<(), Error> {
    if let Some(from) = from {
        sub_table_ref(&mut from.base, refs)?;
        for join in &mut from.joins {
            sub_table_ref(&mut join.table, refs)?;
            if let ast::JoinCondition::On(expr) = &mut join.condition {
                sub_expr(expr, refs)?;
            }
        }
    }
    Ok(())
}

/// Substitute `NEW`/`OLD` row references inside a FROM item: a derived-table subquery, the cell
/// expressions of a `(VALUES ...)` derived table, or a `(SELECT ... UNION ...)` set-op body.
fn sub_table_ref(table: &mut ast::TableRef, refs: &RowRefs<'_>) -> Result<(), Error> {
    if let Some(subquery) = &mut table.subquery {
        sub_select(subquery, refs)?;
    }
    if let Some(values) = &mut table.values {
        for cell in values.iter_mut().flatten() {
            sub_expr(cell, refs)?;
        }
    }
    if let Some(set_op) = &mut table.set_op {
        sub_set_body(&mut set_op.body, refs)?;
    }
    Ok(())
}

fn sub_items(items: &mut [ast::SelectItem], refs: &RowRefs<'_>) -> Result<(), Error> {
    for item in items {
        if let ast::SelectItem::Expr { expr, .. } = item {
            sub_expr(expr, refs)?;
        }
    }
    Ok(())
}

fn sub_group_by(group_by: &mut ast::GroupBy, refs: &RowRefs<'_>) -> Result<(), Error> {
    match group_by {
        ast::GroupBy::Expressions(keys) => {
            for key in keys {
                sub_expr(key, refs)?;
            }
        },
        ast::GroupBy::Rollup(sets)
        | ast::GroupBy::Cube(sets)
        | ast::GroupBy::GroupingSets(sets) => {
            for group in sets {
                for expr in group {
                    sub_expr(expr, refs)?;
                }
            }
        },
    }
    Ok(())
}

fn sub_opt(expr: Option<&mut ast::Expr>, refs: &RowRefs<'_>) -> Result<(), Error> {
    expr.map_or(Ok(()), |e| sub_expr(e, refs))
}

fn sub_expr(expr: &mut ast::Expr, refs: &RowRefs<'_>) -> Result<(), Error> {
    crate::stack::grow_if_short(move || sub_expr_step(expr, refs))
}

/// [`sub_expr`], with the stack to go on with.
#[allow(
    clippy::too_many_lines,
    reason = "one exhaustive arm per Expr variant; mirrors crate::params substitution"
)]
fn sub_expr_step(expr: &mut ast::Expr, refs: &RowRefs<'_>) -> Result<(), Error> {
    match expr {
        ast::Expr::QualifiedColumn { table, column } => {
            if let Some(bound) = refs.resolve(&table.to_ascii_lowercase(), column)? {
                *expr = bound;
            }
            Ok(())
        },
        ast::Expr::Literal(_)
        | ast::Expr::Column(_)
        | ast::Expr::Parameter(_)
        | ast::Expr::Spliced(_) => Ok(()),
        ast::Expr::Binary { left, right, .. } | ast::Expr::IsDistinctFrom { left, right, .. } => {
            sub_expr(left, refs)?;
            sub_expr(right, refs)
        },
        ast::Expr::Unary { expr, .. }
        | ast::Expr::IsNull { expr, .. }
        | ast::Expr::IsJson { operand: expr, .. }
        | ast::Expr::IsBool { expr, .. }
        | ast::Expr::Cast { expr, .. } => sub_expr(expr, refs),
        ast::Expr::InList { expr, list, .. } => {
            sub_expr(expr, refs)?;
            for item in list {
                sub_expr(item, refs)?;
            }
            Ok(())
        },
        ast::Expr::Between {
            expr, low, high, ..
        } => {
            sub_expr(expr, refs)?;
            sub_expr(low, refs)?;
            sub_expr(high, refs)
        },
        ast::Expr::Overlaps { s1, e1, s2, e2 } => {
            sub_expr(s1, refs)?;
            sub_expr(e1, refs)?;
            sub_expr(s2, refs)?;
            sub_expr(e2, refs)
        },
        ast::Expr::Like { expr, pattern, .. }
        | ast::Expr::SimilarTo { expr, pattern, .. }
        | ast::Expr::RegexMatch { expr, pattern, .. } => {
            sub_expr(expr, refs)?;
            sub_expr(pattern, refs)
        },
        ast::Expr::Case {
            operand,
            branches,
            default,
        } => {
            sub_opt(operand.as_deref_mut(), refs)?;
            for branch in branches {
                sub_expr(&mut branch.when, refs)?;
                sub_expr(&mut branch.then, refs)?;
            }
            sub_opt(default.as_deref_mut(), refs)
        },
        ast::Expr::Coalesce(args)
        | ast::Expr::ScalarFunction { args, .. }
        | ast::Expr::FunctionCall { args, .. }
        | ast::Expr::SetReturning { args, .. } => {
            for arg in args {
                sub_expr(arg, refs)?;
            }
            Ok(())
        },
        ast::Expr::Aggregate { arg, filter, .. } => {
            sub_opt(arg.as_deref_mut(), refs)?;
            sub_opt(filter.as_deref_mut(), refs)
        },
        ast::Expr::Encrypt { value, key } | ast::Expr::Decrypt { value, key } => {
            sub_expr(value, refs)?;
            sub_expr(key, refs)
        },
        ast::Expr::ScalarSubquery(select)
        | ast::Expr::Exists {
            subquery: select, ..
        } => sub_select(select, refs),
        ast::Expr::InSubquery { expr, subquery, .. }
        | ast::Expr::QuantifiedComparison { expr, subquery, .. } => {
            sub_expr(expr, refs)?;
            sub_select(subquery, refs)
        },
        ast::Expr::QuantifiedArray { expr, array, .. } => {
            sub_expr(expr, refs)?;
            sub_expr(array, refs)
        },
        ast::Expr::Row(items) | ast::Expr::ArrayLiteral(items) => {
            for item in items {
                sub_expr(item, refs)?;
            }
            Ok(())
        },
        ast::Expr::Subscript { base, index } => {
            sub_expr(base, refs)?;
            sub_expr(index, refs)
        },
        ast::Expr::FieldAccess { base: inner, .. }
        | ast::Expr::AllFields(inner)
        | ast::Expr::CastNamed { expr: inner, .. } => sub_expr(inner, refs),
        ast::Expr::ArraySlice { base, lower, upper } => {
            sub_expr(base, refs)?;
            for bound in [lower, upper].into_iter().flatten() {
                sub_expr(bound, refs)?;
            }
            Ok(())
        },
        ast::Expr::WindowFunction(wf) => {
            for arg in &mut wf.args {
                sub_expr(arg, refs)?;
            }
            for partition in &mut wf.partition {
                sub_expr(partition, refs)?;
            }
            for order in &mut wf.order {
                sub_expr(&mut order.expr, refs)?;
            }
            if let Some(filter) = wf.filter.as_mut() {
                sub_expr(filter, refs)?;
            }
            sub_frame(wf.frame.as_mut(), refs)
        },
        ast::Expr::WithinGroup(wg) => {
            for arg in &mut wg.args {
                sub_expr(arg, refs)?;
            }
            for order in &mut wg.order_by {
                sub_expr(&mut order.expr, refs)?;
            }
            Ok(())
        },
    }
}

fn sub_frame(frame: Option<&mut ast::WindowFrame>, refs: &RowRefs<'_>) -> Result<(), Error> {
    let Some(frame) = frame else { return Ok(()) };
    sub_frame_bound(&mut frame.start, refs)?;
    if let Some(end) = &mut frame.end {
        sub_frame_bound(end, refs)?;
    }
    Ok(())
}

fn sub_frame_bound(bound: &mut ast::WindowFrameBound, refs: &RowRefs<'_>) -> Result<(), Error> {
    match bound {
        ast::WindowFrameBound::Preceding(e) | ast::WindowFrameBound::Following(e) => {
            sub_expr(e, refs)
        },
        ast::WindowFrameBound::UnboundedPreceding
        | ast::WindowFrameBound::CurrentRow
        | ast::WindowFrameBound::UnboundedFollowing => Ok(()),
    }
}

// === NEW/OLD substitution in a trigger-function body ======================

/// Substitute `NEW`/`OLD` row references throughout a NusaScript block: every embedded SQL statement
/// and every expression (in `DECLARE`/`SET`/`IF`/`WHILE`/`FOR`/`RAISE`) is bound to the firing row's
/// literal values, and each nested block (and the `EXCEPTION` handler) is walked.
fn sub_script_block(block: &mut ScriptBlock, refs: &RowRefs<'_>) -> Result<(), Error> {
    sub_script_stmts(&mut block.body, refs)?;
    if let Some(handler) = &mut block.handler {
        sub_script_stmts(handler, refs)?;
    }
    Ok(())
}

fn sub_script_stmts(stmts: &mut [ScriptStmt], refs: &RowRefs<'_>) -> Result<(), Error> {
    for stmt in stmts {
        sub_script_stmt(stmt, refs)?;
    }
    Ok(())
}

fn sub_script_stmt(stmt: &mut ScriptStmt, refs: &RowRefs<'_>) -> Result<(), Error> {
    // A trigger function returns the row the firing goes on with: `NEW`, `OLD` or `NULL`.
    if let ScriptStmt::Return(value) = stmt {
        let Some(value) = value else {
            return Ok(());
        };
        let row = match value {
            ast::Expr::Column(name) if name == "new" => TriggerReturn::New,
            ast::Expr::Column(name) if name == "old" => TriggerReturn::Old,
            ast::Expr::Literal(ast::Value::Null) => TriggerReturn::Null,
            _ => {
                return Err(Error::Coded {
                    message: "a trigger function must return NEW, OLD or NULL".to_owned(),
                    sqlstate: "42804",
                });
            },
        };
        *stmt = ScriptStmt::ReturnRow(row);
        return Ok(());
    }
    match stmt {
        ScriptStmt::Declare { default, .. } => sub_opt(default.as_mut(), refs),
        ScriptStmt::Assign { name, value } => {
            // `NEW.col := ...` must name a column of the row, in an event that has a new row.
            if let Some(column) = name.strip_prefix("new.") {
                refs.resolve("new", column)?;
            }
            sub_expr(value, refs)
        },
        ScriptStmt::If { arms, els } => {
            for (cond, body) in arms {
                sub_expr(cond, refs)?;
                sub_script_stmts(body, refs)?;
            }
            if let Some(els) = els {
                sub_script_stmts(els, refs)?;
            }
            Ok(())
        },
        ScriptStmt::While { cond, body } => {
            sub_expr(cond, refs)?;
            sub_script_stmts(body, refs)
        },
        ScriptStmt::For {
            low, high, body, ..
        } => {
            sub_expr(low, refs)?;
            sub_expr(high, refs)?;
            sub_script_stmts(body, refs)
        },
        ScriptStmt::Perform(expr) | ScriptStmt::Raise(expr) => sub_expr(expr, refs),
        ScriptStmt::RaiseMessage { args, .. } => {
            for arg in args {
                sub_expr(arg, refs)?;
            }
            Ok(())
        },
        ScriptStmt::RaiseWith(spec) => {
            match &mut spec.message {
                Some(crate::parser::RaiseText::Format { args, .. }) => {
                    for arg in args {
                        sub_expr(arg, refs)?;
                    }
                },
                Some(crate::parser::RaiseText::Value(expr)) => sub_expr(expr, refs)?,
                None => {},
            }
            for (_, expr) in &mut spec.options {
                sub_expr(expr, refs)?;
            }
            Ok(())
        },
        // Rewritten above.
        ScriptStmt::Return(_) | ScriptStmt::ReturnRow(_) => Ok(()),
        ScriptStmt::Sql(stmt) => substitute_row_refs(stmt, refs),
        ScriptStmt::SelectInto { query, targets, .. } => {
            // An `INTO NEW.col` target must name a column of the row, like `NEW.col := ...`.
            for target in targets.iter() {
                if let Some(column) = target.strip_prefix("new.") {
                    refs.resolve("new", column)?;
                }
            }
            substitute_row_refs(query, refs)
        },
        ScriptStmt::Block(block) => sub_script_block(block, refs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(v: &str) -> ast::Value {
        ast::Value::Text(v.to_owned())
    }

    /// Every row shape reads at the eleven-column width: a row with the records keeps them, a row
    /// without them reads with empty ones, and a reader of the nine declared columns, or of the
    /// ten an earlier build wrote, passes over what follows them.
    #[test]
    fn every_row_shape_reads_with_or_without_the_record() {
        let nine = [
            "t",
            "orders",
            "after",
            "insert",
            "row",
            "",
            "INSERT INTO audit VALUES (1)",
            "t",
            "app",
        ]
        .map(text);
        let names = crate::analyzer::RoutineNames {
            bindings: crate::analyzer::NameBindings::default(),
            path: vec!["app".to_owned(), "public".to_owned()],
            ..Default::default()
        };
        let when = crate::analyzer::RoutineNames {
            owners: vec![("shared".to_owned(), "carol".to_owned())],
            ..Default::default()
        };
        let mut ten = nine.to_vec();
        ten.push(text(&names.encode()));
        let mut eleven = ten.clone();
        eleven.push(text(&when.encode()));
        let bytes = row::encode(&eleven, &TRIGGER_CATALOG_SCHEMA).expect("eleven");
        let row = decode_catalog_row(&bytes).expect("decode eleven");
        let trig = decode_trigger(&row, "app", "orders")
            .expect("decode")
            .expect("for orders");
        assert_eq!(trig.action_record.as_deref(), Some(&names));
        assert_eq!(trig.when_kept.as_ref(), Some(&when));
        for (width, read) in [
            (9, &TRIGGER_CATALOG_SCHEMA_V9[..]),
            (10, &TRIGGER_CATALOG_SCHEMA_V10[..]),
        ] {
            assert_eq!(row::decode(&bytes, read).map(|r| r.len()).ok(), Some(width));
        }
        let bytes = row::encode(&ten, &TRIGGER_CATALOG_SCHEMA_V10).expect("ten");
        let row = decode_catalog_row(&bytes).expect("decode ten");
        assert_eq!(row.len(), 11);
        let trig = decode_trigger(&row, "app", "orders")
            .expect("decode")
            .expect("for orders");
        assert_eq!(trig.action_record.as_deref(), Some(&names));
        assert_eq!(trig.when_kept, None);
        let bytes = row::encode(&nine, &TRIGGER_CATALOG_SCHEMA_V9).expect("nine");
        let row = decode_catalog_row(&bytes).expect("decode nine");
        assert_eq!(row.len(), 11);
        let trig = decode_trigger(&row, "app", "orders")
            .expect("decode")
            .expect("for orders");
        assert_eq!(trig.action_record, None);
        let bytes = row::encode(&nine[..7], &TRIGGER_CATALOG_SCHEMA_LEGACY).expect("seven");
        let row = decode_catalog_row(&bytes).expect("decode seven");
        assert_eq!(row.len(), 11);
        assert!(
            decode_trigger(&row, "public", "orders")
                .expect("decode")
                .is_some()
        );
    }
}
