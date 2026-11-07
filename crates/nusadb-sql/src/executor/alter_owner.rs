//! `ALTER <kind> name OWNER TO role`: give an object a new owner.
//!
//! The session must own the object (directly or through a role it inherits), be able to `SET ROLE`
//! to the new owner, and the new owner must be able to create the object where it lives (`CREATE`
//! on its schema; for a schema, the session needs `CREATEDB`, as creating one does). A superuser
//! may do it all. The grants the previous owner made on the object are credited to the new one.
//!
//! A table takes the sequences of its `SERIAL` and identity columns along, and its indexes and
//! triggers have no owner of their own. A partition or an inheriting table keeps its owner.

use nusadb_core::{StorageEngine, TxnId};

use super::{ExecutionResult, Relation, session_ctx};
use crate::ast::{ObjectKind, OwnedKind, Privilege, RoleSpec};
use crate::error::Error;
use crate::planner::AlterOwnerPlan;
use crate::rbac::{self, ResolvedSession};

/// What the statement found: the owner catalog's `(kind, key)` of the object, the schema the new
/// owner needs `CREATE` on (none for a schema), and the sequences that follow a table.
struct Target {
    kind: ObjectKind,
    key: String,
    schema: Option<String>,
    sequences: Vec<String>,
}

/// Run `ALTER <kind> name OWNER TO role`.
///
/// # Errors
/// `42P01`/`42704`/`42883`/`3F000` when the object is missing, `42809` when it is of another kind,
/// `42704` for a missing role, `0A000` for a column's sequence, `42501` when the session may not
/// give it away; propagates storage errors.
pub(super) fn run_alter_owner(
    plan: &AlterOwnerPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let done = ExecutionResult::OwnerChanged(plan.kind);
    let Some(target) = find(plan, engine, txn)? else {
        if plan.if_exists {
            crate::notice::skipped_missing(&format!(
                "{} \"{}\"",
                plan.kind.keyword().to_ascii_lowercase(),
                plan.name
            ));
            return Ok(done);
        }
        return Err(missing(plan));
    };
    let user = session_ctx::current_user();
    let new_owner = match &plan.new_owner {
        RoleSpec::Named(name) => name.clone(),
        RoleSpec::CurrentUser | RoleSpec::SessionUser => user.clone(),
    };
    if new_owner != crate::BOOTSTRAP_SUPERUSER
        && rbac::lookup_role(engine, txn, &new_owner)?.is_none()
    {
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
    for sequence in &target.sequences {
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
                "{} {}() does not exist",
                plan.kind.keyword().to_ascii_lowercase(),
                plan.name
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
    let public = || Some(nusadb_core::PUBLIC_SCHEMA.to_owned());
    let name = plan.name.as_str();
    let target = match plan.kind {
        OwnedKind::Table | OwnedKind::View | OwnedKind::MaterializedView | OwnedKind::Sequence => {
            return find_relation(plan, engine, txn);
        },
        OwnedKind::Function => {
            if super::function::lookup_function_definition(engine, txn, name)?.is_none() {
                return Ok(None);
            }
            Target {
                kind: ObjectKind::Function,
                key: name.to_owned(),
                schema: public(),
                sequences: Vec::new(),
            }
        },
        OwnedKind::Procedure => {
            if !super::procedure::procedure_exists(engine, txn, name)? {
                return Ok(None);
            }
            Target {
                kind: ObjectKind::Procedure,
                key: name.to_owned(),
                schema: public(),
                sequences: Vec::new(),
            }
        },
        OwnedKind::Type | OwnedKind::Domain => {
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
                schema: public(),
                sequences: Vec::new(),
            }
        },
        OwnedKind::Schema => {
            if name != nusadb_core::PUBLIC_SCHEMA && engine.lookup_schema(name)?.is_none() {
                return Ok(None);
            }
            Target {
                kind: ObjectKind::Schema,
                key: name.to_owned(),
                schema: None,
                sequences: Vec::new(),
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
    let display = crate::analyzer::qualified_display(schema, name);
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
            sequences: Vec::new(),
        }
    } else {
        Target {
            kind: ObjectKind::Table,
            key: format!("{schema}.{name}"),
            schema: Some(schema.to_owned()),
            sequences: if held == Relation::Table {
                table_sequences(engine, txn, schema, name)?
            } else {
                Vec::new()
            },
        }
    };
    Ok(Some(target))
}

/// The sequences the `SERIAL` and identity columns of table `schema.name` draw from.
fn table_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<Vec<String>, Error> {
    let key = super::coldefault::catalog_key(schema, name);
    let mut out = Vec::new();
    for (_, sql) in super::coldefault::load_defaults(&key, engine, txn)? {
        if let Some(seq) = super::coldefault::serial_sequence(&sql)
            && engine.lookup_sequence(seq)?.is_some()
        {
            out.push(seq.to_owned());
        }
    }
    Ok(out)
}
