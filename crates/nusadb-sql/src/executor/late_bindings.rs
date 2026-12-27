//! Recording what a call of a routine bound as it ran.
//!
//! A name of a routine body that its record does not hold, an unqualified one no schema of its path
//! held when it was made or a qualified one of an object that did not exist, is bound at the first
//! call that finds an object its owner may vouch for (see [`crate::analyzer::RoutineNames::reached`]).
//! The analysis of the call keeps each such binding ([`crate::analyzer::take_late_bindings`]), and
//! when the statement that made the call ends, [`record`] writes it into the routine's record, so
//! later calls read the object without the check and a `DROP` of it is refused as for a binding
//! made with the routine.
//!
//! The write is a transaction of its own, so the caller's statement and transaction stay as they
//! were: it is not undone with the caller's, and a failure of it (another session writing the same
//! routine at once, a standby, which commits no writes) leaves the record as it was, the next call
//! checking the object again. Nothing is written for a caller in a read-only transaction. Each
//! binding is checked again under the new transaction's snapshot before it is written: the object
//! must exist, committed, be the one the routine's path finds first for an unqualified name, and
//! still pass the owner check.

use nusadb_core::{IsolationLevel, StorageEngine, TxnId};

use crate::analyzer::{LateBinding, ReadKind, RoutineNames, RoutineOf};
use crate::ast;
use crate::error::Error;

/// Write the bindings the calls of the statement just run on this thread made into their routines'
/// records (see the module docs). `caller` is the statement's transaction.
pub(super) fn record(engine: &dyn StorageEngine, caller: TxnId) {
    let pending = crate::analyzer::take_late_bindings();
    if pending.is_empty() || super::read_only::is_read_only(engine, caller) {
        return;
    }
    for binding in pending {
        let Ok(txn) = engine.begin(IsolationLevel::default()) else {
            return;
        };
        let written = super::session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
            record_one(engine, txn, &binding)
        });
        if matches!(written, Ok(true)) {
            if super::deferred::commit(engine, txn).is_err() {
                let _ = super::deferred::rollback(engine, txn);
            }
        } else {
            let _ = super::deferred::rollback(engine, txn);
        }
    }
}

/// Write `binding` into its routine's record under `txn`, when it still holds (see the module
/// docs); whether it was written.
///
/// # Errors
/// Propagates storage errors.
fn record_one(
    engine: &dyn StorageEngine,
    txn: TxnId,
    binding: &LateBinding,
) -> Result<bool, Error> {
    if !exists(engine, txn, binding)?
        || !admitted(
            engine,
            txn,
            &binding.of,
            binding.kind,
            &binding.schema,
            &binding.name,
        )?
    {
        return Ok(false);
    }
    let update = |names: &mut RoutineNames| -> bool { bind(names, binding) };
    match &binding.of {
        RoutineOf::Function { schema, name } => {
            super::function::rerecord_function(engine, txn, schema, name, update)
        },
        RoutineOf::Procedure { schema, name } => {
            super::procedure::rerecord_procedure(engine, txn, schema, name, update)
        },
        RoutineOf::Trigger {
            schema,
            table,
            name,
        } => super::trigger::rerecord_trigger(engine, txn, (schema, table, name), update),
    }
}

/// Add `binding` to `names`, unless the record is frozen, already holds the name, or (for an
/// unqualified name) its path finds another schema first; whether it changed.
fn bind(names: &mut RoutineNames, binding: &LateBinding) -> bool {
    if names.frozen.is_some() {
        return false;
    }
    let (kind, schema, name) = (binding.kind, binding.schema.as_str(), binding.name.as_str());
    let reached = names
        .reached
        .iter()
        .any(|(k, s, n)| *k == kind && s == schema && n == name);
    if reached {
        return false;
    }
    let bindings = &mut names.bindings;
    if binding.unqualified && names.path.iter().any(|s| s == schema) {
        match kind {
            ReadKind::Relation if bindings.relation_schema(name).is_none() => {
                bindings.bind_relation(name, schema);
                return true;
            },
            ReadKind::Sequence if bindings.sequence_schema(name).is_none() => {
                bindings.bind_sequence(name, schema);
                return true;
            },
            ReadKind::Function if bindings.function_schema(name).is_none() => {
                bindings.bind_function(name, schema);
                return true;
            },
            ReadKind::Type if bindings.type_schema(name).is_none() => {
                bindings.bind_type_in_body(name, schema);
                return true;
            },
            ReadKind::Procedure => {},
            _ => return false,
        }
    }
    if kind == ReadKind::Type {
        return false;
    }
    names
        .reached
        .push((kind, schema.to_owned(), name.to_owned()));
    true
}

/// Whether the object `binding` names exists under `txn`'s snapshot.
///
/// # Errors
/// Propagates storage errors.
fn exists(engine: &dyn StorageEngine, txn: TxnId, binding: &LateBinding) -> Result<bool, Error> {
    let catalog = super::ExecCatalog::new(engine, txn);
    let (schema, name) = (binding.schema.as_str(), binding.name.as_str());
    Ok(match binding.kind {
        ReadKind::Relation => {
            crate::Catalog::lookup_table_in(&catalog, schema, name)?.is_some()
                || crate::Catalog::lookup_view(
                    &catalog,
                    &crate::analyzer::qualified_display(schema, name),
                )?
                .is_some()
        },
        ReadKind::Sequence => crate::Catalog::sequence_in(&catalog, schema, name)?,
        ReadKind::Function => crate::Catalog::lookup_function_in(&catalog, schema, name)?.is_some(),
        ReadKind::Procedure => {
            crate::Catalog::lookup_procedure(&catalog, Some(schema), name)?.is_some()
        },
        ReadKind::Type => {
            crate::Catalog::type_schema(
                &catalog,
                &crate::analyzer::qualified_display(schema, name),
            )?
            .as_deref()
                == Some(schema)
        },
    })
}

/// Whether a call of the routine `of` may read the object `name` of `schema` of `kind` its record
/// does not hold: the routine's owner (its table's owner, for a trigger) or a superuser owns it, or
/// it is in a schema other than the default one that the routine's owner owns.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn admitted(
    engine: &dyn StorageEngine,
    txn: TxnId,
    of: &RoutineOf,
    kind: ReadKind,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    let owner_of = |kind: ast::ObjectKind, schema: &str, name: &str| {
        crate::rbac::owner_of(engine, txn, kind, schema, name)
    };
    let (owner_kind, owner_schema, owner_name) = of.owner_object();
    let routine_owner = owner_of(owner_kind, owner_schema, owner_name)?;
    let object_owner = owner_of(kind.object_kind(), schema, name)?;
    if object_owner == routine_owner || crate::rbac::role_is_superuser(engine, txn, &object_owner) {
        return Ok(true);
    }
    Ok(schema != nusadb_core::PUBLIC_SCHEMA
        && owner_of(ast::ObjectKind::Schema, schema, schema)? == routine_owner)
}
