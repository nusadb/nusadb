//! Owner and grant keys an earlier release could give to two objects at once.
//!
//! The owner, grant and comment catalogs name a table, view, sequence or routine by one text key,
//! `schema.name`, read back by splitting it at the first dot. A view or a routine of the default
//! schema is keyed by its name alone. That reading is unambiguous only while no schema name holds
//! a dot and no default-schema view or routine name does, which this release requires of every new
//! name (`42602`). A data directory made by an earlier release may still hold such names:
//!
//! - a schema whose name holds a dot (`"a.b"`): the key of each of its objects is also the key of
//!   an object of schema `a` (or of the default schema) whose own name starts with `b.`;
//! - a default-schema plain view whose name holds a dot (`"a.b"` or `"public.b"`): its key is also
//!   the key of the relation `b` of schema `a` (or of the default schema);
//! - a default-schema function or procedure whose name holds a dot: its key is also the key of the
//!   routine of the same kind named after the first dot in the schema named before it.
//!
//! The keys such a name produces, and every key one of them shares with another object, are
//! *ambiguous*: the rows filed under them may belong to either object, so none of them is used.
//! Such an object is a superuser's alone, as if it had no owner or grant rows: any other role is
//! refused every privilege on it, owns none of it, sees it in no `information_schema` view, and
//! cannot create an object under its key. Nothing is rewritten: a superuser renames or moves the
//! object (or drops the schema), after which the next open of the database finds the keys
//! unambiguous again.
//!
//! The keys are read once per engine, when the database opens ([`note_ambiguous_keys`]), and kept
//! with the engine. No new such name can be made by this release, so a set read at open can only
//! name more keys than the catalogs still hold, never fewer: a stale entry makes access stricter,
//! not looser. An engine with no entry holds no ambiguous key: the server reads them as it opens
//! each database, and code that opens an engine itself calls [`note_ambiguous_keys`] the same way.
//! The set holds no owner or grant, only keys.

#![allow(
    clippy::redundant_pub_crate,
    reason = "the access checks in rbac and the analyzer's name check read these; the module stays \
              crate-private"
)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, Weak};

use nusadb_core::{StorageEngine, TxnId};

use crate::ast::ObjectKind;
use crate::error::Error;

/// The ambiguous keys of one engine.
#[derive(Debug, Default)]
pub struct AmbiguousKeys {
    /// The schemas whose names hold a dot.
    dotted_schemas: Vec<String>,
    /// The other keys, per kind: those of default-schema views and routines whose names hold a
    /// dot.
    keys: HashSet<(ObjectKind, String)>,
}

impl AmbiguousKeys {
    /// Whether the set names no key.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dotted_schemas.is_empty() && self.keys.is_empty()
    }

    /// Whether the `kind` key `key` is ambiguous: a dotted schema itself, a key of an object of a
    /// dotted schema (or one an object of another schema shares with it), or a key a dotted
    /// default-schema view or routine produces.
    #[must_use]
    pub fn contains(&self, kind: ObjectKind, key: &str) -> bool {
        match kind {
            ObjectKind::Schema => self.dotted_schemas.iter().any(|s| s == key),
            ObjectKind::Database | ObjectKind::Type => false,
            ObjectKind::Table
            | ObjectKind::Sequence
            | ObjectKind::Function
            | ObjectKind::Procedure => {
                self.dotted_schemas.iter().any(|schema| {
                    key.strip_prefix(schema.as_str())
                        .is_some_and(|rest| rest.starts_with('.'))
                }) || self.keys.contains(&(kind, key.to_owned()))
            },
        }
    }

    /// One line per ambiguous name, for the server log.
    #[must_use]
    pub fn describe(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .dotted_schemas
            .iter()
            .map(|schema| format!("schema \"{schema}\""))
            .collect();
        let mut keys: Vec<String> = self
            .keys
            .iter()
            .map(|(kind, key)| match kind {
                ObjectKind::Table => format!("view filed under \"{key}\""),
                other => format!("{} \"{key}\"", other.noun()),
            })
            .collect();
        keys.sort();
        out.extend(keys);
        out
    }
}

/// One engine's entry: its ambiguous keys, and the engine itself.
struct Entry {
    /// A handle on the engine: an entry whose engine is gone is no longer its address's, so a later
    /// engine at the same address never takes its keys.
    engine: Weak<dyn StorageEngine>,
    /// The keys.
    keys: Arc<AmbiguousKeys>,
}

/// The ambiguous keys of each engine that holds any, by the engine's address.
static REGISTRY: RwLock<Option<HashMap<usize, Entry>>> = RwLock::new(None);

/// Whether any engine holds an ambiguous key, so a check on an engine with none costs one load.
static ANY: AtomicBool = AtomicBool::new(false);

/// The key an engine's set is kept under: its address, stable while it is open.
fn engine_key(engine: &dyn StorageEngine) -> usize {
    std::ptr::from_ref(engine).cast::<()>().addr()
}

/// The ambiguous keys of `engine`, or `None` when it holds none.
#[must_use]
pub(crate) fn of(engine: &dyn StorageEngine) -> Option<Arc<AmbiguousKeys>> {
    if !ANY.load(Ordering::Acquire) {
        return None;
    }
    REGISTRY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|sets| sets.get(&engine_key(engine)))
        .filter(|entry| entry.engine.strong_count() > 0)
        .map(|entry| Arc::clone(&entry.keys))
}

/// Whether the `kind` key `key` of `engine` is ambiguous (see [`AmbiguousKeys::contains`]).
#[must_use]
pub(crate) fn is_ambiguous(engine: &dyn StorageEngine, kind: ObjectKind, key: &str) -> bool {
    of(engine).is_some_and(|keys| keys.contains(kind, key))
}

/// Keep `keys` as the set of `engine`, replacing any earlier one.
fn keep(engine: &Arc<dyn StorageEngine>, keys: &Arc<AmbiguousKeys>) {
    let mut guard = REGISTRY.write().unwrap_or_else(PoisonError::into_inner);
    let sets = guard.get_or_insert_with(HashMap::new);
    // Entries of engines that are gone are dropped.
    sets.retain(|_, entry| entry.engine.strong_count() > 0);
    let at = engine_key(&**engine);
    if keys.is_empty() {
        sets.remove(&at);
    } else {
        sets.insert(
            at,
            Entry {
                engine: Arc::downgrade(engine),
                keys: Arc::clone(keys),
            },
        );
    }
    // Stored under the lock, so two writers cannot leave it out of step with the map.
    ANY.store(!sets.is_empty(), Ordering::Release);
    drop(guard);
}

/// Read the ambiguous keys of `engine` from its catalogs and keep them with it.
///
/// What an earlier open left is replaced. A server calls it as it opens a database, before any
/// session reaches it. Returns the set read.
///
/// # Errors
/// Propagates storage errors; nothing is kept then.
pub fn note_ambiguous_keys(engine: &Arc<dyn StorageEngine>) -> Result<Arc<AmbiguousKeys>, Error> {
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    let read = read_keys(&**engine, txn);
    let _ = super::deferred::rollback(&**engine, txn);
    let keys = Arc::new(read?);
    keep(engine, &keys);
    Ok(keys)
}

/// The ambiguous keys `txn` reads in the catalogs of `engine`.
fn read_keys(engine: &dyn StorageEngine, txn: TxnId) -> Result<AmbiguousKeys, Error> {
    let schemas: Vec<String> = engine
        .list_schemas()?
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    let mut found = AmbiguousKeys {
        dotted_schemas: schemas
            .iter()
            .filter(|s| s.contains('.'))
            .cloned()
            .collect(),
        keys: HashSet::new(),
    };
    // A dotted view key names a default-schema view when it was recorded there, when it starts
    // with the default schema's name (no other schema's view is keyed so), or when an earlier
    // release filed it without a record and no schema is named before its first dot.
    let attributed = super::object_schema::load(engine, txn)?;
    for tuple in super::ddl::scan_catalog_tuples(engine, txn, super::VIEW_CATALOG)? {
        let key = super::ddl::catalog_key(tuple.as_ref(), super::VIEW_CATALOG)?;
        let Some((before, _)) = key.split_once('.') else {
            continue;
        };
        let default_schema =
            super::object_schema::schema_of(&attributed, super::object_schema::VIEW, key)
                .map_or_else(
                    || before == nusadb_core::PUBLIC_SCHEMA || !schemas.iter().any(|s| s == before),
                    |schema| schema == nusadb_core::PUBLIC_SCHEMA,
                );
        if default_schema {
            found
                .keys
                .insert((ObjectKind::Table, super::ownership::view_object(key)));
        }
    }
    for function in super::function::all_functions(engine, txn)? {
        if function.schema == nusadb_core::PUBLIC_SCHEMA && function.name.contains('.') {
            found.keys.insert((ObjectKind::Function, function.name));
        }
    }
    for procedure in super::procedure::all_procedures(engine, txn)? {
        if procedure.schema == nusadb_core::PUBLIC_SCHEMA && procedure.name.contains('.') {
            found.keys.insert((ObjectKind::Procedure, procedure.name));
        }
    }
    Ok(found)
}

/// Refuse (`42602`) a new name that would make a key ambiguous: a schema name holding a dot, or a
/// dotted name for a plain or materialized view, function or procedure of the default schema.
/// `what` names the object (`schema`, `view`, `materialized view`, `function`, `procedure`).
///
/// # Errors
/// `42602` for such a name.
pub(crate) fn refuse_dotted_name(
    what: &str,
    schema: Option<&str>,
    name: &str,
) -> Result<(), Error> {
    if !name.contains('.') {
        return Ok(());
    }
    let message = match schema {
        None => format!("invalid schema name \"{name}\": a schema name may not contain a dot"),
        Some(schema) if schema == nusadb_core::PUBLIC_SCHEMA => format!(
            "invalid {what} name \"{name}\": a {what} of schema \"{schema}\" may not have a name \
             that contains a dot"
        ),
        Some(_) => return Ok(()),
    };
    Err(Error::Coded {
        message,
        sqlstate: "42602",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> AmbiguousKeys {
        AmbiguousKeys {
            dotted_schemas: vec!["public.app".to_owned()],
            keys: [
                (ObjectKind::Table, "app.v".to_owned()),
                (ObjectKind::Function, "app.f".to_owned()),
            ]
            .into_iter()
            .collect(),
        }
    }

    #[test]
    fn a_dotted_schema_shuts_its_own_key_and_every_key_under_it() {
        let keys = keys();
        assert!(keys.contains(ObjectKind::Schema, "public.app"));
        assert!(!keys.contains(ObjectKind::Schema, "public"));
        for kind in [
            ObjectKind::Table,
            ObjectKind::Sequence,
            ObjectKind::Function,
            ObjectKind::Procedure,
        ] {
            assert!(keys.contains(kind, "public.app.w"), "{kind:?}");
            // A key that only starts with the schema's name is another schema's.
            assert!(!keys.contains(kind, "public.application.w"), "{kind:?}");
            assert!(!keys.contains(kind, "public.app"), "{kind:?}");
        }
        assert!(!keys.contains(ObjectKind::Type, "public.app.t"));
        assert!(!keys.contains(ObjectKind::Database, "public.app.d"));
    }

    #[test]
    fn a_dotted_default_schema_name_shuts_its_key_of_its_kind_only() {
        let keys = keys();
        assert!(keys.contains(ObjectKind::Table, "app.v"));
        assert!(keys.contains(ObjectKind::Function, "app.f"));
        assert!(!keys.contains(ObjectKind::Procedure, "app.f"));
        assert!(!keys.contains(ObjectKind::Function, "app.v"));
        assert!(!keys.contains(ObjectKind::Table, "public.v"));
    }

    #[test]
    fn a_dot_is_refused_where_it_would_make_a_key_ambiguous() {
        for refused in [
            refuse_dotted_name("schema", None, "a.b"),
            refuse_dotted_name("view", Some("public"), "a.b"),
            refuse_dotted_name("function", Some("public"), "public.f"),
        ] {
            assert!(
                matches!(
                    refused,
                    Err(Error::Coded {
                        sqlstate: "42602",
                        ..
                    })
                ),
                "{refused:?}"
            );
        }
        for allowed in [
            refuse_dotted_name("schema", None, "app"),
            refuse_dotted_name("view", Some("s"), "a.b"),
            refuse_dotted_name("procedure", Some("public"), "ab"),
        ] {
            assert!(allowed.is_ok(), "{allowed:?}");
        }
    }
}
