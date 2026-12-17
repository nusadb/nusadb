//! Which objects an `information_schema` view shows to the session.
//!
//! Each view lists an object only to a role with some relationship to it, the rule of the
//! standard's views: a superuser sees every object; any other role sees what it owns (itself or
//! through a role it is a member of with inherited rights) and what it holds a privilege on, a
//! grant to `PUBLIC` included. Which privileges count depends on the view (a table's constraints,
//! for one, are not shown for `SELECT` alone). A definition (a view's query, a routine's body, a
//! trigger's `WHEN` condition) is shown only to the object's owner, as of the snapshot the
//! definition is read at too.
//!
//! The decisions of one statement come from one [`AccessBook`], which reads each access catalog
//! once, however many objects the view lists.

use super::*;
use crate::ast::{ObjectKind, Privilege};
use crate::rbac::{AccessBook, DefinitionOwners};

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

/// The keys tables and routines are owned and granted under, built for one row after another in one
/// buffer, and not at all for a superuser, who sees and owns every object: a key is `None` then,
/// and each check answers yes without one.
pub(super) struct ObjectKeys {
    /// Whether the session is a superuser.
    superuser: bool,
    /// The last key built.
    key: String,
}

impl ObjectKeys {
    /// The keys for the session `book` answers for.
    pub(super) const fn new(book: &AccessBook) -> Self {
        Self {
            superuser: book.is_superuser(),
            key: String::new(),
        }
    }

    /// The key the table, view or materialized view `name` of `schema` is owned and granted under,
    /// `schema.name`, or `None` for a superuser.
    pub(super) fn table(&mut self, schema: &str, name: &str) -> Option<&str> {
        if self.superuser {
            return None;
        }
        self.key.clear();
        self.key.push_str(schema);
        self.key.push('.');
        self.key.push_str(name);
        Some(&self.key)
    }

    /// The key the plain view filed under the catalog key `key` is owned and granted under (see
    /// [`super::ownership::view_object`]), or `None` for a superuser. It is the view's
    /// `schema.name` except for a default-schema view whose own name holds a dot, which only an
    /// earlier release could make.
    pub(super) fn view(&mut self, key: &str) -> Option<&str> {
        if self.superuser {
            return None;
        }
        let (schema, name) = super::ownership::relation_of(key);
        self.key.clear();
        self.key.push_str(schema);
        self.key.push('.');
        self.key.push_str(name);
        Some(&self.key)
    }

    /// The key of the function or procedure `name` of `schema` (its
    /// [`super::function::routine_key`]), or `None` for a superuser.
    pub(super) fn routine(&mut self, schema: &str, name: &str) -> Option<&str> {
        if self.superuser {
            return None;
        }
        self.key.clear();
        if schema != nusadb_core::PUBLIC_SCHEMA {
            self.key.push_str(schema);
            self.key.push('.');
        }
        self.key.push_str(name);
        Some(&self.key)
    }

    /// [`sees_table`] for `schema.name`.
    pub(super) fn sees_table(&mut self, book: &AccessBook, schema: &str, name: &str) -> bool {
        self.table(schema, name)
            .is_none_or(|object| sees_table(book, object))
    }

    /// [`sees_table_rules`] for `schema.name`.
    pub(super) fn sees_table_rules(&mut self, book: &AccessBook, schema: &str, name: &str) -> bool {
        self.table(schema, name)
            .is_none_or(|object| sees_table_rules(book, object))
    }

    /// Whether the session may read the definitions of the table, view or materialized view
    /// `schema.name` (its check clauses, its triggers' conditions) that the statement reads: it
    /// owns it (see [`DefinitionOwners::owns`]).
    ///
    /// # Errors
    /// Propagates storage errors.
    pub(super) fn owns_definition(
        &mut self,
        definitions: &mut DefinitionOwners<'_>,
        schema: &str,
        name: &str,
    ) -> Result<bool, Error> {
        self.table(schema, name).map_or(Ok(true), |object| {
            definitions.owns(ObjectKind::Table, object)
        })
    }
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
