//! Which objects an `information_schema` view shows to the session.
//!
//! Each view lists an object only to a role with some relationship to it, the rule of the
//! standard's views: a superuser sees every object; any other role sees what it owns (itself or
//! through a role it is a member of with inherited rights) and what it holds a privilege on, a
//! grant to `PUBLIC` included. Which privileges count depends on the view (a table's constraints,
//! for one, are not shown for `SELECT` alone). A definition (a view's query, a routine's body, a
//! trigger's `WHEN` condition) is shown only to the object's owner.
//!
//! The decisions of one statement come from one [`AccessBook`], which reads each access catalog
//! once, however many objects the view lists.

use super::*;
use crate::ast::{ObjectKind, Privilege};
use crate::rbac::AccessBook;

/// Every privilege on a table, any of which shows it.
pub(super) const TABLE_PRIVILEGES: [Privilege; 7] = [
    Privilege::Select,
    Privilege::Insert,
    Privilege::Update,
    Privilege::Delete,
    Privilege::Truncate,
    Privilege::References,
    Privilege::Trigger,
];

/// The privileges on a column, any of which shows it.
pub(super) const COLUMN_PRIVILEGES: [Privilege; 4] = [
    Privilege::Select,
    Privilege::Insert,
    Privilege::Update,
    Privilege::References,
];

/// The privileges on a table, other than `SELECT`, that show its constraints and triggers.
const TABLE_WRITE_PRIVILEGES: [Privilege; 6] = [
    Privilege::Insert,
    Privilege::Update,
    Privilege::Delete,
    Privilege::Truncate,
    Privilege::References,
    Privilege::Trigger,
];

/// The privileges on a column, other than `SELECT`, that show its table's constraints and
/// triggers.
const COLUMN_WRITE_PRIVILEGES: [Privilege; 3] =
    [Privilege::Insert, Privilege::Update, Privilege::References];

/// The privileges on a sequence, any of which shows it.
const SEQUENCE_PRIVILEGES: [Privilege; 3] =
    [Privilege::Select, Privilege::Update, Privilege::Usage];

/// The privileges on a schema, any of which shows it.
const SCHEMA_PRIVILEGES: [Privilege; 2] = [Privilege::Create, Privilege::Usage];

/// The access book of the statement's role.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn book(engine: &dyn StorageEngine, txn: TxnId) -> Result<AccessBook, Error> {
    AccessBook::load(engine, txn, &super::session_ctx::current_user())
}

/// The key a table, view or materialized view `schema.name` is owned and granted under.
pub(super) fn table_object(schema: &str, name: &str) -> String {
    format!("{schema}.{name}")
}

/// Whether the session sees the table, view or materialized view `object`: it owns it, or holds a
/// privilege on it or on one of its columns.
pub(super) fn sees_table(book: &AccessBook, object: &str) -> bool {
    book.holds_any(ObjectKind::Table, object, &TABLE_PRIVILEGES)
        || book.holds_on_any_column(object, &COLUMN_PRIVILEGES)
}

/// Whether the session sees the constraints and triggers of table `object`: it owns it, or holds a
/// privilege other than `SELECT` on it or on one of its columns.
pub(super) fn sees_table_rules(book: &AccessBook, object: &str) -> bool {
    book.holds_any(ObjectKind::Table, object, &TABLE_WRITE_PRIVILEGES)
        || book.holds_on_any_column(object, &COLUMN_WRITE_PRIVILEGES)
}

/// Whether the session sees column `column` of table or view `object`.
pub(super) fn sees_column(book: &AccessBook, object: &str, column: &str) -> bool {
    book.holds_on_column(object, column, &COLUMN_PRIVILEGES)
}

/// Whether the session sees the routine of `kind` keyed `key`: it owns it or may call it.
pub(super) fn sees_routine(book: &AccessBook, kind: ObjectKind, key: &str) -> bool {
    book.holds_any(kind, key, &[Privilege::Execute])
}

/// Whether the session sees the sequence keyed `key`.
pub(super) fn sees_sequence(book: &AccessBook, key: &str) -> bool {
    book.holds_any(ObjectKind::Sequence, key, &SEQUENCE_PRIVILEGES)
}

/// Whether the session sees the schema `name`. Every role may use `public` and
/// `information_schema`, and a session may use its own temporary schema, so those are seen too.
pub(super) fn sees_schema(book: &AccessBook, name: &str) -> bool {
    name == nusadb_core::PUBLIC_SCHEMA
        || name == "information_schema"
        || super::session_ctx::current_temp_schema().as_deref() == Some(name)
        || book.holds_any(ObjectKind::Schema, name, &SCHEMA_PRIVILEGES)
}
