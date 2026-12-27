//! Whether a routine may read an object its record does not hold.
//!
//! A name of a routine body that its record does not hold, an unqualified one no schema of its path
//! held when it was made or a qualified one of an object that did not exist, is looked up at each
//! call, and the object found is read only when the routine's owner can vouch for it (see
//! [`crate::analyzer::RoutineNames::reached`]). Nothing is written when a call finds one: the check
//! is made again at the next call, so a call never writes a catalog row under its caller's
//! transaction, and no record can name an object a concurrent `DROP` removed. The analysis of a
//! body makes the check through its catalog; [`admitted`] is the same check for a sequence name a
//! body computes as it runs.

use nusadb_core::{StorageEngine, TxnId};

use crate::analyzer::{ReadKind, RoutineOf};
use crate::ast;
use crate::error::Error;

/// Whether a call of the routine `of` may read the object `name` of `schema` of `kind` its record
/// does not hold: the routine's owner (its table's owner, for a trigger) or a superuser owns it, or
/// it is in a schema other than the default one that the routine's owner owns and in which no other
/// role may create.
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
        && owner_of(ast::ObjectKind::Schema, schema, schema)? == routine_owner
        && !crate::rbac::schema_create_shared(engine, txn, schema, &routine_owner)?)
}
