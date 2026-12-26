//! `ALTER <kind> name OWNER TO role`: give an object a new owner.
//!
//! The session must own the object (directly or through a role it inherits), be able to `SET ROLE`
//! to the new owner, and the new owner must be able to create the object where it lives (`CREATE`
//! on its schema; for a schema, the session needs `CREATEDB`, as creating one does). A superuser
//! may do it all. The grants the previous owner made on the object are credited to the new one.
//!
//! A table takes along the sequences created for its own `SERIAL` and identity columns, and its
//! indexes and triggers have no owner of their own. A sequence it only shares (a `LIKE ... INCLUDING
//! DEFAULTS` copy draws from its source's, a partition or an inheriting table from its parent's)
//! stays with its owner. A partition or an inheriting table keeps its owner.

use nusadb_core::{StorageEngine, TxnId};

use super::{ExecutionResult, Relation, session_ctx};
use crate::ast::{ObjectKind, OwnedKind, Privilege, RoleSpec};
use crate::error::Error;
use crate::planner::AlterOwnerPlan;
use crate::rbac::{self, ResolvedSession};

/// What the statement found: the owner catalog's `(kind, key)` of the object, the schema the new
/// owner needs `CREATE` on (none for a schema), and for a table, the table itself.
struct Target {
    kind: ObjectKind,
    key: String,
    schema: Option<String>,
    table: Option<nusadb_core::engine::TableSchema>,
}

/// Bind the body of the routine `target` names again, after its owner changed: its names resolve
/// from now on as they do now (nothing for another kind of object).
fn rebind_routine(target: &Target, engine: &dyn StorageEngine, txn: TxnId) -> Result<(), Error> {
    let Some(schema) = &target.schema else {
        return Ok(());
    };
    let (_, bare) = super::function::split_routine_key(&target.key);
    match target.kind {
        ObjectKind::Function => super::function::rebind_function(engine, txn, schema, bare),
        ObjectKind::Procedure => super::procedure::rebind_procedure(engine, txn, schema, bare),
        _ => Ok(()),
    }
}

/// Run `ALTER <kind> name OWNER TO role`.
///
/// # Errors
/// `42P01`/`42704`/`42883`/`3F000` when the object is missing, `42809` when it is of another kind,
/// `42704` for a missing role, `0A000` for a column's sequence, `42501` when the session may not
/// give it away, `40001` while another transaction creates, drops or renames the new owner;
/// propagates storage errors.
pub(super) fn run_alter_owner(
    plan: &AlterOwnerPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let done = ExecutionResult::OwnerChanged(plan.kind);
    let Some(target) = find(plan, engine, txn)? else {
        if plan.if_exists {
            let what = if plan.routine.is_some() {
                routine_written(plan)
            } else {
                format!("\"{}\"", plan.name)
            };
            crate::notice::skipped_missing(&format!(
                "{} {what}",
                plan.kind.keyword().to_ascii_lowercase(),
            ));
            return Ok(done);
        }
        return Err(missing(plan));
    };
    let user = session_ctx::current_user();
    let new_owner = match &plan.new_owner {
        RoleSpec::Named(name) => name.clone(),
        RoleSpec::CurrentUser => user.clone(),
        RoleSpec::SessionUser => session_ctx::session_user(),
    };
    // Held shared until the transaction ends, so the role cannot be dropped or renamed under the
    // object meanwhile (`40001` for whichever comes second), and then read as last committed.
    rbac::claim_role_names(
        engine,
        txn,
        [new_owner.as_str()],
        nusadb_core::engine::RowLockMode::Shared,
    )?;
    if !rbac::role_exists(engine, txn, &new_owner)? {
        return Err(Error::Coded {
            message: format!("role \"{new_owner}\" does not exist"),
            sqlstate: "42704",
        });
    }
    let old_owner = rbac::object_owner(engine, txn, target.kind, &target.key)?;
    let session = ResolvedSession::resolve(engine, txn, &user)?;
    if !session.is_superuser() {
        if !session.owns(&old_owner) {
            return Err(Error::PermissionDenied(format!(
                "must be the owner of {} `{}` to change its owner",
                target.kind.noun(),
                target.key
            )));
        }
        if !session.may_assume_role(&new_owner) {
            return Err(Error::PermissionDenied(format!(
                "must be able to SET ROLE \"{new_owner}\" to make it an owner"
            )));
        }
        match &target.schema {
            Some(schema) => {
                if !rbac::has_privilege(
                    engine,
                    txn,
                    &new_owner,
                    ObjectKind::Schema,
                    schema,
                    Privilege::Create,
                )? {
                    return Err(rbac::denied(ObjectKind::Schema, schema, Privilege::Create));
                }
            },
            None => {
                if !rbac::may_create_database(engine, txn, &user)? {
                    return Err(Error::PermissionDenied(
                        "must have CREATEDB to change the owner of a schema".to_owned(),
                    ));
                }
            },
        }
    }
    give(
        engine,
        txn,
        target.kind,
        &target.key,
        &old_owner,
        &new_owner,
    )?;
    rebind_routine(&target, engine, txn)?;
    let sequences = match &target.table {
        Some(table) => table_sequences(engine, txn, table, &old_owner)?,
        None => Vec::new(),
    };
    for sequence in &sequences {
        let from = rbac::object_owner(engine, txn, ObjectKind::Sequence, sequence)?;
        give(
            engine,
            txn,
            ObjectKind::Sequence,
            sequence,
            &from,
            &new_owner,
        )?;
    }
    Ok(done)
}

/// Record `to` as the owner of `key`, crediting it with `from`'s grants. A sequence an earlier
/// release created keeps the grants `PUBLIC` held on it, now as ordinary grants.
fn give(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    key: &str,
    from: &str,
    to: &str,
) -> Result<(), Error> {
    if kind == ObjectKind::Sequence {
        rbac::adopt_legacy_sequence(engine, txn, key, to)?;
    }
    rbac::change_owner(engine, txn, kind, key, from, to)
}

/// The error for an object that is not there.
fn missing(plan: &AlterOwnerPlan) -> Error {
    let display = crate::analyzer::qualified_display(&plan.schema, &plan.name);
    match plan.kind {
        OwnedKind::Table | OwnedKind::View | OwnedKind::MaterializedView => {
            Error::TableNotFound { name: display }
        },
        OwnedKind::Sequence => Error::Coded {
            message: format!("relation \"{display}\" does not exist"),
            sqlstate: "42P01",
        },
        OwnedKind::Function | OwnedKind::Procedure => Error::Coded {
            message: format!(
                "{} {} does not exist",
                plan.kind.keyword().to_ascii_lowercase(),
                routine_written(plan)
            ),
            sqlstate: "42883",
        },
        OwnedKind::Type | OwnedKind::Domain => Error::Coded {
            message: format!("type \"{}\" does not exist", plan.name),
            sqlstate: "42704",
        },
        OwnedKind::Schema => Error::SchemaNotFound {
            name: plan.name.clone(),
        },
    }
}

/// A function or procedure as the statement named it: `[schema.]name(types)`.
fn routine_written(plan: &AlterOwnerPlan) -> String {
    plan.routine.as_ref().map_or_else(
        || format!("{}()", plan.name),
        |routine| {
            let name = routine.schema.as_ref().map_or_else(
                || routine.name.clone(),
                |schema| format!("{schema}.{}", routine.name),
            );
            super::signature_display(&name, routine.all_types.as_deref())
        },
    )
}

/// An object of a kind the statement does not name.
fn wrong_kind(name: &str, what: &str) -> Error {
    Error::WrongObjectType(format!("\"{name}\" is not {what}"))
}

/// Find the object the statement names. `None` when nothing holds the name.
fn find(
    plan: &AlterOwnerPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Target>, Error> {
    let name = plan.name.as_str();
    let target = match plan.kind {
        OwnedKind::Table | OwnedKind::View | OwnedKind::MaterializedView | OwnedKind::Sequence => {
            return find_relation(plan, engine, txn);
        },
        OwnedKind::Function => {
            let listed = plan.routine.as_ref().map(super::ListedSignature::of_ref);
            let found = super::function::lookup_function_definition(engine, txn, name)?
                .filter(|f| listed.is_none_or(|l| l.matches(&f.param_types, None)));
            let Some(found) = found else {
                return Ok(None);
            };
            Target {
                kind: ObjectKind::Function,
                key: name.to_owned(),
                schema: Some(found.schema),
                table: None,
            }
        },
        OwnedKind::Procedure => {
            let (schema, bare) = super::function::split_routine_key(name);
            let listed = plan.routine.as_ref().map(super::ListedSignature::of_ref);
            let found = super::procedure::load_procedure(engine, txn, schema, bare)?.filter(|p| {
                listed.is_none_or(|l| l.matches(&p.input_types(), Some(&p.param_types())))
            });
            let Some(found) = found else {
                return Ok(None);
            };
            Target {
                kind: ObjectKind::Procedure,
                key: name.to_owned(),
                schema: Some(found.schema),
                table: None,
            }
        },
        OwnedKind::Type | OwnedKind::Domain => {
            if plan.missing {
                return Ok(None);
            }
            let domain = super::lookup_domain(engine, txn, name)?.is_some();
            if !domain && !super::type_exists(engine, txn, name)? {
                return Ok(None);
            }
            if plan.kind == OwnedKind::Domain && !domain {
                return Err(wrong_kind(name, "a domain"));
            }
            Target {
                kind: ObjectKind::Type,
                key: name.to_owned(),
                schema: Some(super::type_parts(engine, txn, name)?.0),
                table: None,
            }
        },
        OwnedKind::Schema => {
            super::temp_schemas::check_pinned(engine, txn, name)?;
            if name != nusadb_core::PUBLIC_SCHEMA && engine.lookup_schema(name)?.is_none() {
                return Ok(None);
            }
            Target {
                kind: ObjectKind::Schema,
                key: name.to_owned(),
                schema: None,
                table: None,
            }
        },
    };
    Ok(Some(target))
}

/// [`find`] for a table, view, materialized view or sequence.
fn find_relation(
    plan: &AlterOwnerPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Target>, Error> {
    let (schema, name) = (plan.schema.as_str(), plan.name.as_str());
    super::temp_schemas::check_pinned(engine, txn, schema)?;
    let display = crate::analyzer::qualified_display(schema, name);
    // The catalogs the engine keeps in the reserved namespace have no owner to change, whoever asks.
    if name.starts_with(crate::SYSTEM_TABLE_PREFIX) {
        return Err(Error::PermissionDenied(format!(
            "\"{display}\" is a system catalog; its owner cannot be changed"
        )));
    }
    let Some(held) = super::relation_named(engine, txn, schema, name)? else {
        return Ok(None);
    };
    let fits = match plan.kind {
        OwnedKind::Table => matches!(
            held,
            Relation::Table | Relation::View | Relation::MaterializedView
        ),
        OwnedKind::View => held == Relation::View,
        OwnedKind::MaterializedView => held == Relation::MaterializedView,
        _ => held == Relation::Sequence,
    };
    if !fits {
        let what = match plan.kind {
            OwnedKind::Table => "a table",
            OwnedKind::View => "a view",
            OwnedKind::MaterializedView => "a materialized view",
            _ => "a sequence",
        };
        return Err(wrong_kind(&display, what));
    }
    let target = if held == Relation::Sequence {
        if super::coldefault::all_column_sequences(engine, txn)?.contains(&display) {
            return Err(Error::Unsupported(format!(
                "changing the owner of sequence \"{display}\": it belongs to a column; \
                 change the owner of its table instead"
            )));
        }
        Target {
            kind: ObjectKind::Sequence,
            key: display,
            schema: Some(schema.to_owned()),
            table: None,
        }
    } else {
        Target {
            kind: ObjectKind::Table,
            // A view's owner row is filed by its catalog key, as its drop forgets it.
            key: if held == Relation::Table {
                format!("{schema}.{name}")
            } else {
                super::ownership::relation_owner_key(engine, txn, &display, held)?.ok_or_else(
                    || Error::Coded {
                        message: format!(
                            "the owner of view \"{display}\" cannot be changed: a table of \
                             another schema is filed under the same name; drop the view and \
                             create it again under a name of its own"
                        ),
                        sqlstate: "0A000",
                    },
                )?
            },
            schema: Some(schema.to_owned()),
            table: if held == Relation::Table {
                engine.lookup_table_as_of_in(txn, schema, name)?
            } else {
                None
            },
        }
    };
    Ok(Some(target))
}

/// The sequences that follow `table` to a new owner: each one its `SERIAL` and identity columns
/// draw from that was created for this table, and that `old_owner` (the table's owner) owns or that
/// predates owner records. A sequence another table drew from first (the source of a `LIKE` copy,
/// the parent of a partition or of an inheriting table) was created for that table; table ids only
/// grow, so it is the one with the lowest id among the tables that draw from it.
fn table_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &nusadb_core::engine::TableSchema,
    old_owner: &str,
) -> Result<Vec<String>, Error> {
    let key = super::coldefault::catalog_key(&table.schema, &table.name);
    let mut out = Vec::new();
    for (_, sql) in super::coldefault::load_defaults(&key, engine, txn)? {
        let Some(seq) = super::coldefault::serial_sequence(&sql) else {
            continue;
        };
        if engine.lookup_sequence(seq)?.is_none() || out.iter().any(|s| s == seq) {
            continue;
        }
        if first_table_drawing_from(engine, txn, seq)? != Some(table.id) {
            continue;
        }
        let owner = rbac::recorded_owner(engine, txn, ObjectKind::Sequence, seq)?;
        if owner.is_none_or(|owner| owner == old_owner) {
            out.push(seq.to_owned());
        }
    }
    Ok(out)
}

/// The table, of those whose `SERIAL` or identity column draws from `seq`, created first.
fn first_table_drawing_from(
    engine: &dyn StorageEngine,
    txn: TxnId,
    seq: &str,
) -> Result<Option<nusadb_core::TableId>, Error> {
    let mut first = None;
    for key in super::coldefault::tables_drawing_from(seq, engine, txn)? {
        // A key holding a dot is `schema.name`, or a default-schema table whose name holds the dot.
        let mut found = Vec::new();
        if let (Some(schema), name) = crate::analyzer::split_qualified(&key) {
            found.extend(engine.lookup_table_as_of_in(txn, schema, name)?);
        }
        found.extend(engine.lookup_table_as_of_in(txn, nusadb_core::PUBLIC_SCHEMA, &key)?);
        for table in found {
            first = Some(first.map_or(table.id, |id: nusadb_core::TableId| id.min(table.id)));
        }
    }
    Ok(first)
}
