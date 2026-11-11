//! Keeping a session's temporary schema to that session.
//!
//! A session's first temporary table makes its temporary schema (`nusadb_temp_<n>`), and the end
//! of the session drops it. Nothing in it belongs to anyone else: another session that reaches a
//! relation there, whether by a qualified name, through its `search_path`, or through the body of
//! a view or routine it runs, is refused. A non-superuser has no access to the schema (`42501`), as
//! if it held no `USAGE` on it, and its `search_path` passes over it; a superuser is told that the
//! temporary tables of other sessions cannot be reached (`0A000`).
//!
//! The engine does not say which schemas are temporary, so the schemas live sessions made are
//! recorded here, per engine, as they are made and dropped. A schema with the temporary prefix that
//! is not recorded is not anyone's temporary schema: an earlier release let users create such
//! names, and their tables stay readable and writable. A statement that runs with no session (work
//! the server does on its own) is never refused.
//!
//! Every resolution of a name into a schema ends in [`check`], so no statement reaches another
//! session's temporary schema by a path of its own. The test costs one prefix comparison for any
//! other schema.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::{PoisonError, RwLock};

use nusadb_core::StorageEngine;

use crate::error::Error;

/// The temporary schemas live sessions made, as `(engine, schema name)`. The engine is told apart
/// by its address, which is stable while sessions on it run.
static LIVE: RwLock<BTreeSet<(usize, String)>> = RwLock::new(BTreeSet::new());

thread_local! {
    /// Set while this thread does the server's own work on a temporary schema (dropping it when its
    /// session ends), which may run on a thread a different session's statement last ran on.
    static SERVER_WORK: Cell<bool> = const { Cell::new(false) };
}

/// Run `work` as the server's own work: no temporary schema is kept out of it.
pub(super) fn as_server_work<R>(work: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            SERVER_WORK.set(self.0);
        }
    }
    let _reset = Reset(SERVER_WORK.replace(true));
    work()
}

/// The key an engine's schemas are recorded under.
fn engine_key(engine: &dyn StorageEngine) -> usize {
    std::ptr::from_ref(engine).cast::<()>().addr()
}

/// Record that a session made its temporary schema `name` on `engine`.
pub(super) fn note_made(engine: &dyn StorageEngine, name: &str) {
    LIVE.write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((engine_key(engine), name.to_owned()));
}

/// Record that the temporary schema `name` on `engine` is gone (its session ended).
pub(super) fn note_gone(engine: &dyn StorageEngine, name: &str) {
    if !name.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return;
    }
    LIVE.write()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(engine_key(engine), name.to_owned()));
}

/// Whether `schema` is the temporary schema of a session other than the one whose own temporary
/// schema is `own`. `own` is `None` for a statement with no session, which is never kept out.
#[must_use]
pub fn is_other_sessions(engine: &dyn StorageEngine, schema: &str, own: Option<&str>) -> bool {
    if !schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return false;
    }
    let Some(own) = own else {
        return false;
    };
    own != schema
        && !SERVER_WORK.get()
        && LIVE
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&(engine_key(engine), schema.to_owned()))
}

/// Refuse a relation in `schema` when that is another session's temporary schema.
///
/// # Errors
/// `0A000` for a superuser, `42501` for any other role, when `schema` is the temporary schema of
/// another session (see the module docs).
pub fn check(
    engine: &dyn StorageEngine,
    schema: &str,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Result<(), Error> {
    if !is_other_sessions(engine, schema, own) {
        return Ok(());
    }
    Err(refusal(schema, superuser()))
}

/// [`check`] for a catalog key: `schema.name`, or a bare name of the default schema.
///
/// # Errors
/// As [`check`].
pub fn check_key(
    engine: &dyn StorageEngine,
    key: &str,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Result<(), Error> {
    if !key.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Ok(());
    }
    match key.split_once('.') {
        Some((schema, _)) => check(engine, schema, own, superuser),
        None => Ok(()),
    }
}

/// What a superuser is told when it reaches another session's temporary schema.
const SUPERUSER_REFUSAL: &str = "cannot access temporary tables of other sessions";

/// The refusal of a statement that creates a relation in another session's temporary schema: a
/// superuser is told it cannot create there (`42P16`), any other role keeps its `42501`.
#[must_use]
pub fn as_create_refusal(error: Error) -> Error {
    match error {
        Error::Coded {
            message,
            sqlstate: "0A000",
        } if message == SUPERUSER_REFUSAL => Error::Coded {
            message: "cannot create relations in temporary schemas of other sessions".to_owned(),
            sqlstate: "42P16",
        },
        other => other,
    }
}

/// The error another session's temporary schema `schema` is refused with.
fn refusal(schema: &str, superuser: bool) -> Error {
    if superuser {
        Error::Coded {
            message: SUPERUSER_REFUSAL.to_owned(),
            sqlstate: "0A000",
        }
    } else {
        Error::Coded {
            message: format!("permission denied for schema {schema}"),
            sqlstate: "42501",
        }
    }
}

/// The schemas of `path` an unqualified name may resolve through.
///
/// A non-superuser's path passes over another session's temporary schema, as over a schema it has
/// no access to; a superuser's keeps it, and a name found there is refused by [`check`].
#[must_use]
pub fn visible_search_path(
    engine: &dyn StorageEngine,
    mut path: Vec<String>,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Vec<String> {
    if path
        .iter()
        .any(|schema| is_other_sessions(engine, schema, own))
        && !superuser()
    {
        path.retain(|schema| !is_other_sessions(engine, schema, own));
    }
    path
}

/// [`check`] for the statement running on this thread: its session's own temporary schema and its
/// role are the pinned ones.
///
/// # Errors
/// As [`check`]; propagates a failed read of the role.
pub(super) fn check_pinned(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    schema: &str,
) -> Result<(), Error> {
    if !schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Ok(());
    }
    let own = super::session_ctx::current_temp_schema();
    if !is_other_sessions(engine, schema, own.as_deref()) {
        return Ok(());
    }
    let user = super::session_ctx::current_user();
    let superuser = crate::rbac::principal(engine, txn, &user)?.superuser;
    Err(refusal(schema, superuser))
}

/// [`check_pinned`] for a catalog key: `schema.name`, or a bare name of the default schema.
///
/// # Errors
/// As [`check_pinned`].
pub(super) fn check_key_pinned(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    key: &str,
) -> Result<(), Error> {
    if !key.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Ok(());
    }
    match key.split_once('.') {
        Some((schema, _)) => check_pinned(engine, txn, schema),
        None => Ok(()),
    }
}

/// Whether `schema` is the temporary schema of another session than the one running on this thread.
#[must_use]
pub(super) fn is_other_sessions_pinned(engine: &dyn StorageEngine, schema: &str) -> bool {
    schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
        && is_other_sessions(
            engine,
            schema,
            super::session_ctx::current_temp_schema().as_deref(),
        )
}

/// Whether `schema` is a live session's temporary schema, this session's own or another's.
#[must_use]
pub(super) fn is_temporary(engine: &dyn StorageEngine, schema: &str) -> bool {
    schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
        && LIVE
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&(engine_key(engine), schema.to_owned()))
}

/// A partition must be temporary exactly when its partitioned table is: a temporary partition of
/// a permanent table would hold rows other sessions write through the parent, and a permanent one
/// of a temporary table would outlive it.
///
/// # Errors
/// `42809` when one of the two is temporary and the other is not.
pub(super) fn require_partition_like_parent(
    engine: &dyn StorageEngine,
    partition_schema: &str,
    parent_schema: &str,
    parent: &str,
) -> Result<(), Error> {
    match (
        is_temporary(engine, partition_schema),
        is_temporary(engine, parent_schema),
    ) {
        (true, false) => Err(Error::Coded {
            message: format!(
                "cannot create a temporary relation as partition of permanent relation \"{parent}\""
            ),
            sqlstate: "42809",
        }),
        (false, true) => Err(Error::Coded {
            message: format!(
                "cannot create a permanent relation as partition of temporary relation \"{parent}\""
            ),
            sqlstate: "42809",
        }),
        _ => Ok(()),
    }
}

/// A foreign key joins two temporary tables or two permanent ones: one from a temporary table into
/// a permanent table would let the temporary table's rows refuse other sessions' changes to theirs,
/// and one the other way would outlive the temporary table.
///
/// # Errors
/// `42P16` when one of the two tables is temporary and the other is not.
pub(super) fn require_reference_like_table(
    engine: &dyn StorageEngine,
    table_schema: &str,
    referenced_schema: &str,
) -> Result<(), Error> {
    match (
        is_temporary(engine, table_schema),
        is_temporary(engine, referenced_schema),
    ) {
        (true, false) => Err(Error::Coded {
            message: "constraints on temporary tables may reference only temporary tables"
                .to_owned(),
            sqlstate: "42P16",
        }),
        (false, true) => Err(Error::Coded {
            message: "constraints on permanent tables may reference only permanent tables"
                .to_owned(),
            sqlstate: "42P16",
        }),
        _ => Ok(()),
    }
}

/// The inheritance descendants (catalog keys) that a statement of a session reaches.
///
/// `own` is the session's own temporary schema. Another session's temporary tables are passed over,
/// as if they were not there.
#[must_use]
pub fn visible_descendants(
    engine: &dyn StorageEngine,
    mut keys: Vec<String>,
    own: Option<&str>,
) -> Vec<String> {
    keys.retain(|key| {
        !key.starts_with(crate::TEMP_SCHEMA_PREFIX)
            || !key
                .split_once('.')
                .is_some_and(|(schema, _)| is_other_sessions(engine, schema, own))
    });
    keys
}

/// Look up table `name` (a catalog key, see [`check_key`]) for a statement's catalog, refusing
/// another session's temporary table.
///
/// # Errors
/// As [`check`]; propagates storage errors.
pub fn catalog_lookup_table(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    name: &str,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Result<Option<nusadb_core::TableSchema>, Error> {
    check_key(engine, name, own, superuser)?;
    engine.lookup_table_as_of(txn, name).map_err(Into::into)
}

/// Look up table `name` of `schema` for a statement's catalog, refusing another session's
/// temporary table.
///
/// # Errors
/// As [`check`]; propagates storage errors.
pub fn catalog_lookup_table_in(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    schema: &str,
    name: &str,
    own: Option<&str>,
    superuser: impl FnOnce() -> bool,
) -> Result<Option<nusadb_core::TableSchema>, Error> {
    check(engine, schema, own, superuser)?;
    engine
        .lookup_table_as_of_in(txn, schema, name)
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use nusadb_btree::BtreeEngine;

    use super::*;

    #[test]
    fn only_a_live_schema_of_another_session_is_kept_out() {
        let engine = BtreeEngine::new();
        let elsewhere = BtreeEngine::new();
        note_made(&engine, "nusadb_temp_9001");
        let other = Some("nusadb_temp_9002");
        assert!(is_other_sessions(&engine, "nusadb_temp_9001", other));
        // The session's own schema, a statement with no session, a schema no session made (one an
        // earlier release let a user create), and the same name on another engine.
        assert!(!is_other_sessions(
            &engine,
            "nusadb_temp_9001",
            Some("nusadb_temp_9001")
        ));
        assert!(!is_other_sessions(&engine, "nusadb_temp_9001", None));
        assert!(!is_other_sessions(&engine, "nusadb_temp_9003", other));
        assert!(!is_other_sessions(&elsewhere, "nusadb_temp_9001", other));
        assert!(!is_other_sessions(&engine, "public", other));
        assert!(is_temporary(&engine, "nusadb_temp_9001"));
        assert!(!is_temporary(&engine, "nusadb_temp_9003"));
        // The server's own work on the schema, and only while it runs.
        assert!(as_server_work(|| !is_other_sessions(
            &engine,
            "nusadb_temp_9001",
            other
        )));
        assert!(is_other_sessions(&engine, "nusadb_temp_9001", other));
        note_gone(&engine, "nusadb_temp_9001");
        assert!(!is_other_sessions(&engine, "nusadb_temp_9001", other));
        assert!(!is_temporary(&engine, "nusadb_temp_9001"));
    }

    #[test]
    fn a_superuser_and_any_other_role_are_refused_with_their_own_codes() {
        let engine = BtreeEngine::new();
        note_made(&engine, "nusadb_temp_9101");
        let other = Some("nusadb_temp_9102");
        let code = |r: Result<(), Error>| r.err().map(|e| e.sqlstate().to_owned());
        assert_eq!(
            code(check(&engine, "nusadb_temp_9101", other, || true)).as_deref(),
            Some("0A000")
        );
        assert_eq!(
            code(check(&engine, "nusadb_temp_9101", other, || false)).as_deref(),
            Some("42501")
        );
        assert_eq!(
            code(check_key(&engine, "nusadb_temp_9101.t", other, || false)).as_deref(),
            Some("42501")
        );
        // A bare name is the default schema's, whatever it starts with.
        assert!(check_key(&engine, "nusadb_temp_9101", other, || false).is_ok());
        assert!(
            check(
                &engine,
                "nusadb_temp_9101",
                Some("nusadb_temp_9101"),
                || false
            )
            .is_ok()
        );
        assert!(check(&engine, "nusadb_temp_9101", None, || false).is_ok());
    }

    #[test]
    fn a_search_path_and_a_parents_descendants_pass_over_another_sessions_schema() {
        let engine = BtreeEngine::new();
        note_made(&engine, "nusadb_temp_9201");
        let other = Some("nusadb_temp_9202");
        let path = vec!["nusadb_temp_9201".to_owned(), "public".to_owned()];
        assert_eq!(
            visible_search_path(&engine, path.clone(), other, || false),
            vec!["public".to_owned()]
        );
        assert_eq!(
            visible_search_path(&engine, path.clone(), other, || true),
            path
        );
        assert_eq!(
            visible_search_path(&engine, path.clone(), Some("nusadb_temp_9201"), || false),
            path
        );
        let below = vec![
            "nusadb_temp_9201.c".to_owned(),
            "c2".to_owned(),
            "nusadb_temp_9203.c".to_owned(),
        ];
        assert_eq!(
            visible_descendants(&engine, below.clone(), other),
            vec!["c2".to_owned(), "nusadb_temp_9203.c".to_owned()]
        );
        assert_eq!(visible_descendants(&engine, below.clone(), None), below);
    }

    #[test]
    fn partitions_and_keys_join_tables_of_one_persistence() {
        let engine = BtreeEngine::new();
        note_made(&engine, "nusadb_temp_9301");
        let code = |r: Result<(), Error>| r.err().map(|e| e.sqlstate().to_owned());
        let temp = "nusadb_temp_9301";
        assert_eq!(
            code(require_partition_like_parent(&engine, temp, "public", "p")).as_deref(),
            Some("42809")
        );
        assert_eq!(
            code(require_partition_like_parent(&engine, "public", temp, "p")).as_deref(),
            Some("42809")
        );
        assert!(require_partition_like_parent(&engine, temp, temp, "p").is_ok());
        assert!(require_partition_like_parent(&engine, "public", "app", "p").is_ok());
        assert_eq!(
            code(require_reference_like_table(&engine, temp, "public")).as_deref(),
            Some("42P16")
        );
        assert_eq!(
            code(require_reference_like_table(&engine, "public", temp)).as_deref(),
            Some("42P16")
        );
        assert!(require_reference_like_table(&engine, temp, temp).is_ok());
        // A schema no session made is permanent, whatever its name.
        assert!(require_reference_like_table(&engine, "nusadb_temp_9399", "public").is_ok());
    }
}
