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

/// The `(schema, name)` of a view or materialized view from its catalog key, which is bare in the
/// default schema. A key holding a dot reads as `schema.name`; [`relation_in`] reads the key of an
/// object whose schema is known.
pub(super) fn relation_of(key: &str) -> (&str, &str) {
    let (schema, name) = crate::analyzer::split_qualified(key);
    (schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA), name)
}

/// The `(schema, name)` of the relation of `schema` filed under the catalog key `key`: the key
/// itself in the default schema, which may hold a dot of its own.
pub(super) fn relation_in<'a>(schema: &'a str, key: &'a str) -> (&'a str, &'a str) {
    if schema == nusadb_core::PUBLIC_SCHEMA {
        return (schema, key);
    }
    let name = key
        .strip_prefix(schema)
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(key);
    (schema, name)
}

/// The owner catalog's key of the view or materialized view filed under the catalog key `key`.
pub(super) fn view_object(key: &str) -> String {
    let (schema, name) = relation_of(key);
    format!("{schema}.{name}")
}

/// The owner catalog's key of the view or materialized view (`held`) filed under the catalog key
/// `key`, or `None` when that key is not the object's alone.
///
/// A materialized view's owner row is its backing table's, `schema.name` of the schema it was
/// filed in (the default schema for a key with no recorded schema). A view's row is filed as `schema.name` read from the key, so the row of a
/// default-schema view whose own name holds a dot (`"app.v"`) is also the row of the table `v` of
/// schema `app`. An earlier release let both exist; such a view reads as the bootstrap
/// superuser's, and its owner row stays the table's.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn relation_owner_key(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    held: super::Relation,
) -> Result<Option<String>, Error> {
    if held == super::Relation::MaterializedView {
        let (schema, name) = super::matview_parts(engine, txn, key)?;
        return Ok(Some(format!("{schema}.{name}")));
    }
    let (schema, name) = relation_of(key);
    if schema != nusadb_core::PUBLIC_SCHEMA {
        let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
        if engine.lookup_table_as_of_in(txn, schema, name)?.is_some() {
            return Ok(None);
        }
    }
    Ok(Some(format!("{schema}.{name}")))
}

/// [`require`] for the view or materialized view (`held`) filed under `key`: one whose owner key
/// is not its own (see [`relation_owner_key`]) is a superuser's to `action`.
///
/// # Errors
/// [`Error::PermissionDenied`] when the session may not; propagates storage errors.
pub(super) fn require_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    held: super::Relation,
    action: &str,
) -> Result<(), Error> {
    if let Some(object) = relation_owner_key(engine, txn, key, held)? {
        return require(engine, txn, ObjectKind::Table, &object, action);
    }
    let session = ResolvedSession::resolve(engine, txn, &session_ctx::current_user())?;
    if session.is_superuser() {
        return Ok(());
    }
    Err(Error::PermissionDenied(format!(
        "must be a superuser to {action} view `{key}`: a table of another schema is filed under \
         the same name, so the view has no owner of its own"
    )))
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

/// Refuse to file a new or renamed object under `object`, a key an earlier release could give to
/// two objects (see [`super::ambiguous_keys`]), unless the session is a superuser: its owner and
/// grant rows would replace those of the object that holds the key.
///
/// # Errors
/// [`Error::PermissionDenied`] for such a key; propagates storage errors.
pub(super) fn require_key_free(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<(), Error> {
    if !super::ambiguous_keys::is_ambiguous(engine, kind, object) {
        return Ok(());
    }
    let session = ResolvedSession::resolve(engine, txn, &session_ctx::current_user())?;
    if session.is_superuser() {
        return Ok(());
    }
    Err(Error::PermissionDenied(format!(
        "must be a superuser to create {} `{object}`: an object an earlier release made is \
         filed under the same name",
        kind.noun()
    )))
}

/// Record the session's user as the owner of a new object. A grant left under the name by an
/// object that is gone does not pass to the new one (see [`crate::rbac::forget_grants_left_under`]).
///
/// # Errors
/// `40001` while another transaction is changing the grants filed under the name; propagates
/// storage errors.
pub(super) fn record(
    engine: &dyn StorageEngine,
    txn: TxnId,
    kind: ObjectKind,
    object: &str,
) -> Result<(), Error> {
    require_key_free(engine, txn, kind, object)?;
    crate::rbac::forget_grants_left_under(engine, txn, kind, object)?;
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
    if matches!(kind, ObjectKind::Function | ObjectKind::Procedure) {
        // A routine made again under the name starts with `EXECUTE` held by every role.
        crate::rbac::set_builtin_grant_revoked(
            engine,
            txn,
            kind,
            object,
            crate::ast::Privilege::Execute,
            false,
        )?;
    }
    if kind == ObjectKind::Sequence {
        crate::rbac::forget_legacy_sequence(engine, txn, object)?;
        super::seqcatalog::forget_identity(engine, txn, object)?;
    }
    crate::rbac::delete_grants_on(engine, txn, kind, object)
}
