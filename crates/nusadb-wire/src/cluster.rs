//! Multiple databases — the **physical** model.
//!
//! Each database is a *physically isolated* storage engine over its own directory: separate
//! WAL/MVCC/recovery, so a heavy or corrupt database cannot affect another (the closest match to a
//! multi-database server). A connection resolves its database by name to exactly one engine and only
//! ever touches that engine, so isolation is automatic — there is no cross-database query and a
//! three-part `db.schema.table` name stays rejected, just like the reference servers.
//!
//! This module defines the [`DatabaseCluster`] port the wire server uses to resolve / create / drop
//! / list databases. The production manager (which opens one storage engine per database) lives in
//! `nusadb-server`, outside the wire crate, so the wire layer needs no storage-engine implementation
//! dependency. [`SingleDatabase`] is the trivial one-engine adapter for the embedded `serve(engine)`
//! entry point and tests.

use std::sync::Arc;

use nusadb_core::StorageEngine;

/// The default database a connection lands in when its startup message names none. Matches the
/// hard-coded `current_database()` value and the drivers' default `database` argument.
pub const DEFAULT_DATABASE: &str = "nusadb";

/// A user-facing failure of a cluster operation. The wire layer maps each to a `FATAL`/`ERROR`
/// response with the appropriate SQLSTATE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClusterError {
    /// `CREATE DATABASE` named a database that already exists (and `IF NOT EXISTS` was not given).
    AlreadyExists(String),
    /// `DROP DATABASE` named a database that does not exist (and `IF EXISTS` was not given), or a
    /// connection requested a database that does not exist.
    NotFound(String),
    /// `DROP DATABASE` named the database the calling connection is currently using.
    InUse(String),
    /// The database name is not a valid identifier for a physical database (empty, too long, or
    /// containing characters that are unsafe in a directory name).
    InvalidName(String),
    /// The operation is not supported by this cluster (e.g. creating a database in single-database
    /// embedded mode).
    Unsupported(String),
    /// The operation named a database the cluster will not let go — today, the default database,
    /// which every connection falls back to. The name is right and the caller has the rights; the
    /// cluster reserves it.
    Protected(String),
    /// The session may not do this to the database: it is not a superuser and does not own it, or
    /// lacks the `CREATEDB` attribute the statement needs. The message says which.
    PermissionDenied(String),
    /// An I/O error opening, creating, or removing a database's on-disk storage.
    Io(String),
}

impl std::fmt::Display for ClusterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyExists(n) => write!(f, "database \"{n}\" already exists"),
            Self::NotFound(n) => write!(f, "database \"{n}\" does not exist"),
            Self::InUse(n) => write!(f, "cannot drop the currently open database \"{n}\""),
            Self::InvalidName(n) => write!(f, "invalid database name \"{n}\""),
            Self::Unsupported(m) | Self::Protected(m) | Self::PermissionDenied(m) => {
                write!(f, "{m}")
            },
            Self::Io(m) => write!(f, "database storage error: {m}"),
        }
    }
}

impl std::error::Error for ClusterError {}

impl ClusterError {
    /// The SQLSTATE the wire reports for this error. `3D000` is *invalid catalog name* (unknown
    /// database); `42P04` is *duplicate database*; `55006` is *object in use*, which also answers a
    /// database the cluster reserves; `0A000` is *feature not supported*, which single-database mode
    /// genuinely is; `42501` is *insufficient privilege*; and `58030` is `io_error`, which is the
    /// caller's cue that the disk, not the statement, is the problem. None of these is `internal_error` any more: the last two used to
    /// be, and both told a caller the engine had faulted when it had not.
    #[must_use]
    pub const fn sqlstate(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "3D000",
            Self::AlreadyExists(_) => "42P04",
            Self::InvalidName(_) => "42602",
            Self::InUse(_) | Self::Protected(_) => "55006",
            Self::Unsupported(_) => "0A000",
            Self::PermissionDenied(_) => "42501",
            Self::Io(_) => "58030",
        }
    }
}

/// Who runs a database statement, as the role catalog of the database the session is connected
/// to describes them.
///
/// Roles are kept per database, so what a role is in one database says nothing about another:
/// `superuser` and `createdb` are the acting role's own attributes there (a membership does not
/// lend them), and the owner of a database is matched by name against the role the session logged
/// in as. A session that switched to another role with `SET ROLE` acts with that role's attributes
/// and owns no database, since a role of the same name in the connected database is not the
/// login that owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requester {
    /// The role the session logged in as.
    pub login: String,
    /// The role the session acts as: the one `SET ROLE` chose, else `login`.
    pub role: String,
    /// Whether the acting role is a superuser.
    pub superuser: bool,
    /// Whether the acting role holds the `CREATEDB` attribute.
    pub createdb: bool,
}

impl Requester {
    /// A superuser session logged in as `name`, for the server's own work and for tests.
    #[must_use]
    pub fn superuser(name: &str) -> Self {
        Self {
            login: name.to_owned(),
            role: name.to_owned(),
            superuser: true,
            createdb: true,
        }
    }

    /// Whether the session owns a database whose recorded owner is `owner`: it acts as the role it
    /// logged in as, and that role is the owner. A database with no recorded owner (one an earlier
    /// release created) is owned by no session; only a superuser acts on it.
    #[must_use]
    pub fn owns(&self, owner: Option<&str>) -> bool {
        self.role == self.login && owner == Some(self.role.as_str())
    }

    /// `CREATE DATABASE`: a superuser, or a role with `CREATEDB`.
    ///
    /// # Errors
    /// [`ClusterError::PermissionDenied`] for anyone else.
    pub fn may_create(&self) -> Result<(), ClusterError> {
        if self.superuser || self.createdb {
            return Ok(());
        }
        Err(ClusterError::PermissionDenied(
            "permission denied to create database".to_owned(),
        ))
    }

    /// `DROP DATABASE`, and any `ALTER DATABASE` other than `RENAME TO` and `OWNER TO`: a
    /// superuser, or the database's owner.
    ///
    /// # Errors
    /// [`ClusterError::PermissionDenied`] for anyone else.
    pub fn may_alter(&self, name: &str, owner: Option<&str>) -> Result<(), ClusterError> {
        if self.superuser || self.owns(owner) {
            return Ok(());
        }
        Err(ClusterError::PermissionDenied(format!(
            "must be owner of database {name}"
        )))
    }

    /// `ALTER DATABASE ... RENAME TO`: a superuser, or the database's owner holding `CREATEDB`.
    ///
    /// # Errors
    /// [`ClusterError::PermissionDenied`] for anyone else.
    pub fn may_rename(&self, name: &str, owner: Option<&str>) -> Result<(), ClusterError> {
        self.may_alter(name, owner)?;
        if self.superuser || self.createdb {
            return Ok(());
        }
        Err(ClusterError::PermissionDenied(
            "permission denied to rename database".to_owned(),
        ))
    }

    /// `ALTER DATABASE ... OWNER TO new_owner`: a superuser gives a database to any role. Its owner
    /// may name only itself, which changes nothing: a membership in the connected database is not a
    /// membership in the role that would own the database.
    ///
    /// # Errors
    /// [`ClusterError::PermissionDenied`] for anyone else.
    pub fn may_give(
        &self,
        name: &str,
        owner: Option<&str>,
        new_owner: &str,
    ) -> Result<(), ClusterError> {
        if self.superuser {
            return Ok(());
        }
        self.may_alter(name, owner)?;
        if new_owner != self.role {
            return Err(ClusterError::PermissionDenied(format!(
                "must be a superuser to give database {name} to role \"{new_owner}\""
            )));
        }
        Ok(())
    }
}

/// A cluster of physically-isolated databases. Each database resolves to its own
/// [`StorageEngine`]; a connection only ever touches the one its startup message selected.
pub trait DatabaseCluster: Send + Sync {
    /// Resolve (lazy-open) `name` to its engine, or `Ok(None)` if no such database exists. The name
    /// has already been identifier-folded by the SQL layer; the cluster matches it as stored.
    fn open(&self, name: &str) -> Result<Option<Arc<dyn StorageEngine>>, ClusterError>;

    /// Create database `name`, owned by the role `owner`. Returns `Ok(true)` when a new database was
    /// created, `Ok(false)` when it already existed and `if_not_exists` was set (otherwise
    /// [`ClusterError::AlreadyExists`]). The caller has checked that the session may create one
    /// ([`Requester::may_create`]).
    fn create(&self, name: &str, if_not_exists: bool, owner: &str) -> Result<bool, ClusterError>;

    /// [`create`](Self::create) for `CREATE DATABASE`, with `public_owner` as the role to record
    /// as the owner of the new database's `public` schema (the role that created the database and
    /// owns it, unless that is the bootstrap superuser). Nothing is recorded for a database that
    /// already existed. The provided method records no owner of `public`.
    fn create_owned(
        &self,
        name: &str,
        if_not_exists: bool,
        owner: &str,
        public_owner: Option<&str>,
    ) -> Result<bool, ClusterError> {
        let _ = public_owner;
        self.create(name, if_not_exists, owner)
    }

    /// Drop database `name` for `requester`, who must be allowed to
    /// ([`Requester::may_alter`], checked against the owner when the database is found, so a missing
    /// one answers as missing). `connected` is the database the calling connection is using: a
    /// connection cannot drop the database it is in ([`ClusterError::InUse`]). Returns `Ok(true)`
    /// when a database was dropped, `Ok(false)` when it was absent and `if_exists` was set.
    fn drop_database(
        &self,
        name: &str,
        if_exists: bool,
        connected: &str,
        requester: &Requester,
    ) -> Result<bool, ClusterError>;

    /// The recorded owner of database `name`: `Ok(None)` when it has none (an earlier release
    /// created it), [`ClusterError::NotFound`] when there is no such database. The default records
    /// no owners.
    fn owner(&self, name: &str) -> Result<Option<String>, ClusterError> {
        if self.list().iter().any(|n| n == name) {
            Ok(None)
        } else {
            Err(ClusterError::NotFound(name.to_owned()))
        }
    }

    /// Record `new_owner` as the owner of database `name`, for `requester`, who must be allowed to
    /// ([`Requester::may_give`], checked against the owner under the same lock as the change). The
    /// default keeps no owners and refuses.
    fn set_owner(
        &self,
        name: &str,
        new_owner: &str,
        requester: &Requester,
    ) -> Result<(), ClusterError> {
        let owner = self.owner(name)?;
        requester.may_give(name, owner.as_deref(), new_owner)?;
        Err(ClusterError::Unsupported(
            "this server keeps no database owners".to_owned(),
        ))
    }

    /// All database names, sorted.
    fn list(&self) -> Vec<String>;

    /// All databases with their recorded owners (`None` for one an earlier release created),
    /// sorted by name.
    fn list_owners(&self) -> Vec<(String, Option<String>)> {
        self.list().into_iter().map(|name| (name, None)).collect()
    }

    /// The default database a connection lands in when it requests none. Defaults to
    /// [`DEFAULT_DATABASE`].
    fn default_database(&self) -> String {
        DEFAULT_DATABASE.to_owned()
    }

    /// Why a role that is not a superuser may not connect now, or `None` when every role may: a
    /// server that opened its databases without checking what an earlier release left admits
    /// superusers only, so no one else makes an object under a name an unchecked routine reads.
    /// The default admits every role.
    fn superusers_only(&self) -> Option<String> {
        None
    }
}

/// The trivial single-database cluster: one engine, no `CREATE`/`DROP DATABASE`.
///
/// Used by the embedded [`serve`](crate::server::serve) entry point (which takes a bare engine) and
/// by tests. Resolving any database name yields the one engine, preserving the historical "database
/// parameter ignored" behavior for embedded callers.
pub struct SingleDatabase {
    engine: Arc<dyn StorageEngine>,
}

impl std::fmt::Debug for SingleDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleDatabase").finish_non_exhaustive()
    }
}

impl SingleDatabase {
    /// Wrap a single engine as a one-database cluster.
    #[must_use]
    pub fn new(engine: Arc<dyn StorageEngine>) -> Self {
        Self { engine }
    }
}

impl DatabaseCluster for SingleDatabase {
    fn open(&self, _name: &str) -> Result<Option<Arc<dyn StorageEngine>>, ClusterError> {
        // Single-database mode: the one engine answers for every requested name (the historical
        // behavior, where the startup database parameter was ignored).
        Ok(Some(Arc::clone(&self.engine)))
    }

    fn create(
        &self,
        _name: &str,
        _if_not_exists: bool,
        _owner: &str,
    ) -> Result<bool, ClusterError> {
        Err(ClusterError::Unsupported(
            "CREATE DATABASE requires the server's database manager (single-database mode)"
                .to_owned(),
        ))
    }

    fn drop_database(
        &self,
        _name: &str,
        _if_exists: bool,
        _connected: &str,
        _requester: &Requester,
    ) -> Result<bool, ClusterError> {
        Err(ClusterError::Unsupported(
            "DROP DATABASE requires the server's database manager (single-database mode)"
                .to_owned(),
        ))
    }

    fn owner(&self, _name: &str) -> Result<Option<String>, ClusterError> {
        // Every name resolves to the one engine, which records no owner: a superuser's alone.
        Ok(None)
    }

    fn list(&self) -> Vec<String> {
        vec![DEFAULT_DATABASE.to_owned()]
    }
}

/// Whether `name` is a valid physical-database name.
///
/// A non-empty, ≤63-char identifier of lowercase ASCII letters, digits, and underscores starting
/// with a letter or underscore. This is deliberately strict — the name becomes a directory under
/// `base/`, so anything that could escape the cluster root (`/`, `\`, `.`, `..`, NUL) or surprise the
/// filesystem is rejected.
#[must_use]
pub fn is_valid_database_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 63 {
        return false;
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or('\0');
    if !(first.is_ascii_lowercase() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_database_names() {
        assert!(is_valid_database_name("nusadb"));
        assert!(is_valid_database_name("shop"));
        assert!(is_valid_database_name("_private"));
        assert!(is_valid_database_name("tenant_42"));
        assert!(is_valid_database_name(&"a".repeat(63)));
    }

    #[test]
    fn invalid_database_names_are_rejected() {
        // Empty / too long.
        assert!(!is_valid_database_name(""));
        assert!(!is_valid_database_name(&"a".repeat(64)));
        // Path-traversal / filesystem-unsafe.
        assert!(!is_valid_database_name("."));
        assert!(!is_valid_database_name(".."));
        assert!(!is_valid_database_name("a/b"));
        assert!(!is_valid_database_name("a\\b"));
        assert!(!is_valid_database_name("a.b"));
        assert!(!is_valid_database_name("a\0b"));
        // Must start with a letter or underscore; case-folded lowercase only (SQL folds identifiers).
        assert!(!is_valid_database_name("1db"));
        assert!(!is_valid_database_name("Shop"));
        assert!(!is_valid_database_name("a b"));
    }
}
