//! Who may change or remove an object.
//!
//! Restructuring or removing an object is its owner's right (or a superuser's), never a grantable
//! privilege. The owner catalog records views, sequences, functions, procedures and types as well
//! as tables and schemas. A view or materialized view shares the table namespace and is recorded
//! under [`ObjectKind::Table`] as `schema.name`; an index and a trigger belong to their table's
//! owner.
//!
//! An object created before its kind recorded owners has no row and reads as the bootstrap
//! superuser's (see [`crate::rbac`]), so only a superuser reaches it. Replacing an object keeps its
//! owner and its grants: the row is written when the object first appears.

use nusadb_core::{StorageEngine, TxnId};

use super::session_ctx;
use crate::ast::ObjectKind;
use crate::error::Error;
use crate::rbac::ResolvedSession;

/// The session must own `object` or be a superuser, to `action` it (`drop`, `replace`, `drop an
/// index on`).
///
/// # Errors
/// [`Error::PermissionDenied`] when it does not; propagates storage errors.
pub(super) fn require(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
    action: &str,
) -> Result<(), Error> {
    let session = ResolvedSession::resolve(engine, txn, &session_ctx::current_user())?;
    require_as(engine, txn, &session, kind, object, action)
}

/// [`require`], for a caller that already resolved the session.
pub(super) fn require_as(
    engine: &dyn StorageEngine,
    txn: TxnId,
    session: &ResolvedSession,
    kind: ObjectKind,
    object: &str,
    action: &str,
) -> Result<(), Error> {
    if session.is_superuser() || session.owns_object(engine, txn, kind, object)? {
        return Ok(());
    }
    Err(Error::PermissionDenied(format!(
        "must be the owner of {} `{object}` to {action} it",
        kind.noun()
    )))
}

/// The session must be a superuser, to `action`.
///
/// # Errors
/// [`Error::PermissionDenied`] when it is not; propagates storage errors.
pub(super) fn require_superuser(
    engine: &dyn StorageEngine,
    txn: TxnId,
    action: &str,
) -> Result<(), Error> {
    let session = ResolvedSession::resolve(engine, txn, &session_ctx::current_user())?;
    if session.is_superuser() {
        return Ok(());
    }
    Err(Error::PermissionDenied(format!(
        "must be a superuser to {action}"
    )))
}

/// The `(schema, name)` of a view or materialized view from its catalog key, which is bare in the
/// default schema.
pub(super) fn relation_of(key: &str) -> (&str, &str) {
    let (schema, name) = crate::analyzer::split_qualified(key);
    (schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA), name)
}

/// The session must own the table or view `schema.name`, or be a superuser.
///
/// # Errors
/// [`Error::PermissionDenied`] when it does not; propagates storage errors.
pub(super) fn require_relation(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
    action: &str,
) -> Result<(), Error> {
    require(
        engine,
        txn,
        ObjectKind::Table,
        &format!("{schema}.{name}"),
        action,
    )
}

/// Record the session's user as the owner of a new object.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<(), Error> {
    crate::rbac::set_owner(engine, txn, kind, object, &session_ctx::current_user())
}

/// Forget the owner of a removed object and the grants on it, so a later object of the name starts
/// with neither.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn forget(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<(), Error> {
    crate::rbac::clear_owner(engine, txn, kind, object)?;
    if kind == ObjectKind::Sequence {
        crate::rbac::forget_legacy_sequence(engine, txn, object)?;
        super::seqcatalog::forget_identity(engine, txn, object)?;
    }
    crate::rbac::delete_grants_on(engine, txn, kind, object)
}
