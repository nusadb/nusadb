//! What the temporary schemas of sessions that ended with an earlier server process left in the
//! catalogs.
//!
//! A session's temporary tables and schema never outlive the process, but the rows other catalogs
//! keep for them do when the process stops without ending the session (a crash): owners and grants,
//! comments, column defaults and the sequences of `SERIAL` columns, enum and composite column
//! types, vector index declarations, policies, triggers. Temporary schema names are numbered again
//! from the start by a new process, so a later session handed the same name would find them.
//!
//! Which schema was a session's temporary one is recorded, not guessed from its name: the
//! transaction that makes a session's temporary schema records it in the engine-scoped catalog
//! `nusadb_temp_schemas`, and dropping the schema (as the session ends) removes the row. As a
//! database opens no session lives, so a schema the catalog still names is one whose session ended
//! with the process, and its entries are cleared as the session's teardown would have cleared them.
//!
//! Catalog keys spell an object of the default schema by its bare name and any other object as
//! `schema.name`, so an object of the default schema named `"nusadb_temp_5.s"` has the key of `s`
//! in the temporary schema `nusadb_temp_5`, and a table `t` of a schema named `nusadb_temp_5.x`
//! (which an earlier release let users create) has the key `nusadb_temp_5.x.t`, which starts like
//! the keys of `nusadb_temp_5`. So what is cleared is told apart by the relations that exist, never
//! by a prefix alone: an entry under a key that names a table, view or sequence of another schema
//! that exists is left to it. Nothing is cleared for a recorded schema while a table, view or
//! sequence of the default schema (or one whose schema was never recorded) is named under it: its
//! entries are kept and logged instead. Entries an earlier release left for its sessions'
//! temporary schemas carry no record and are kept too. In both cases no session is given the name
//! for its temporary schema afterwards, so none finds what is left there.
//!
//! The engine logs a sequence's creation outside the creating transaction, so a process that stops
//! while a session creates a `SERIAL` column leaves the sequence behind with none of the catalog
//! rows the transaction wrote. So before a session creates a sequence in its temporary schema, a
//! transaction of its own commits a row naming the schema and the sequence to the engine-scoped
//! catalog `nusadb_temp_sequences`. A sequence such a row names, that exists as the database opens
//! and that nothing committed (see [`uncommitted_sequences`]), was left by that creation: it is
//! dropped, with its dead schema or, when the same transaction was making the schema (a session's
//! first temporary table), on its own. A sequence no row names is never dropped as a database
//! opens, whatever its name and whatever catalogs miss it: a release before 0.1.0-beta.11 records
//! none of its sequences, so one it committed under a temporary schema's name looks the same. Its
//! dead schema's entries are kept instead, and the sequence stays, with its value.
//!
//! Both catalogs sit in the reserved `nusadb_*` namespace. A table of either name without its shape
//! is never read or written: nothing is recorded in it, and nothing it would name is cleared at the
//! next open.
#![allow(clippy::wildcard_imports)]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{PoisonError, RwLock};

use super::*;

/// Engine-scoped catalog of the temporary schemas sessions made: one text column, the name.
const CATALOG: &str = "nusadb_temp_schemas";

/// The catalog's single column.
const CATALOG_COLUMN: &str = "name";

/// `(name)`, text.
const CATALOG_SCHEMA: [ColumnType; 1] = [ColumnType::Text];

/// Engine-scoped catalog of the sequences sessions are creating in their temporary schemas:
/// `(schema, sequence key, creating transaction)`. A row is committed before the sequence exists.
const SEQUENCES: &str = "nusadb_temp_sequences";

/// The columns of [`SEQUENCES`], in order.
const SEQUENCES_COLUMNS: [(&str, ColumnType); 3] = [
    ("schema", ColumnType::Text),
    ("name", ColumnType::Text),
    ("txn", ColumnType::Int),
];

/// `(schema, sequence key, transaction)`.
const SEQUENCES_SCHEMA: [ColumnType; 3] = [ColumnType::Text, ColumnType::Text, ColumnType::Int];

/// What the catalog's name resolves to.
enum Found {
    Missing,
    Catalog(nusadb_core::TableId),
    Foreign,
}

fn find(engine: &dyn StorageEngine, txn: TxnId) -> Result<Found, Error> {
    Ok(match engine.lookup_table_as_of(txn, CATALOG)? {
        None => Found::Missing,
        Some(t)
            if matches!(t.columns.as_slice(), [c]
                if c.name == CATALOG_COLUMN && c.ty == ColumnType::Text && !c.nullable) =>
        {
            Found::Catalog(t.id)
        },
        Some(_) => Found::Foreign,
    })
}

/// The catalog, created when it is missing; `None` when a table that is not the catalog holds its
/// name.
fn ensure(engine: &dyn StorageEngine, txn: TxnId) -> Result<Option<nusadb_core::TableId>, Error> {
    Ok(match find(engine, txn)? {
        Found::Catalog(id) => Some(id),
        Found::Foreign => None,
        Found::Missing => Some(crate::executor::create_catalog_table(
            engine,
            txn,
            &TableDef {
                schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
                name: CATALOG.to_owned(),
                columns: vec![ColumnDef {
                    name: CATALOG_COLUMN.to_owned(),
                    ty: ColumnType::Text,
                    nullable: false,
                }],
            },
        )?),
    })
}

/// What the name of [`SEQUENCES`] resolves to.
fn find_sequences(engine: &dyn StorageEngine, txn: TxnId) -> Result<Found, Error> {
    Ok(match engine.lookup_table_as_of(txn, SEQUENCES)? {
        None => Found::Missing,
        Some(t)
            if t.columns.len() == SEQUENCES_COLUMNS.len()
                && t.columns
                    .iter()
                    .zip(SEQUENCES_COLUMNS)
                    .all(|(c, (name, ty))| c.name == name && c.ty == ty && !c.nullable) =>
        {
            Found::Catalog(t.id)
        },
        Some(_) => Found::Foreign,
    })
}

/// [`SEQUENCES`], created when it is missing; `None` when a table that is not it holds its name.
fn ensure_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<nusadb_core::TableId>, Error> {
    Ok(match find_sequences(engine, txn)? {
        Found::Catalog(id) => Some(id),
        Found::Foreign => None,
        Found::Missing => Some(crate::executor::create_catalog_table(
            engine,
            txn,
            &TableDef {
                schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
                name: SEQUENCES.to_owned(),
                columns: SEQUENCES_COLUMNS
                    .into_iter()
                    .map(|(name, ty)| ColumnDef {
                        name: name.to_owned(),
                        ty,
                        nullable: false,
                    })
                    .collect(),
            },
        )?),
    })
}

/// A noted sequence: the row of [`SEQUENCES`] that names it.
struct Noted {
    tid: nusadb_core::Tid,
    schema: String,
    name: String,
    txn: i64,
}

/// Every row of [`SEQUENCES`].
fn noted_rows(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Noted>, Error> {
    let Found::Catalog(catalog) = find_sequences(engine, txn)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, catalog)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [
            ast::Value::Text(schema),
            ast::Value::Text(name),
            ast::Value::Int(by),
        ] = row::decode(&bytes, &SEQUENCES_SCHEMA)?.as_slice()
        {
            out.push(Noted {
                tid,
                schema: schema.clone(),
                name: name.clone(),
                txn: *by,
            });
        }
    }
    Ok(out)
}

/// Note, before the engine logs the creation of the sequence `name` in the temporary schema
/// `schema` by the transaction `txn`, that `txn` is creating it: in a transaction of its own that
/// commits first, so the row is on disk whatever becomes of `txn`. If the process stops before
/// `txn` commits, the next open finds the sequence named here with nothing that committed it, and
/// drops it. Rows that earlier transactions of the session left for the schema go: each of those
/// committed or rolled back, and only a creation by `txn` can still be open. The row is a help to
/// that clean up only, so a failure to write it is not the statement's: the sequence is then kept
/// at the next open, as any sequence no row names is.
pub(super) fn note_sequence(engine: &dyn StorageEngine, txn: TxnId, schema: &str, name: &str) {
    let Ok(by) = i64::try_from(txn.0) else {
        return;
    };
    let own = match engine.begin(nusadb_core::IsolationLevel::default()) {
        Ok(own) => own,
        Err(e) => {
            tracing::debug!(error = %e, "could not note a temporary sequence before creating it");
            return;
        },
    };
    let written = (|| -> Result<(), Error> {
        let Some(catalog) = ensure_sequences(engine, own)? else {
            return Ok(());
        };
        for noted in noted_rows(engine, own)? {
            if noted.schema == schema && noted.txn != by {
                engine.delete(own, catalog, noted.tid)?;
            }
        }
        let row = [
            ast::Value::Text(schema.to_owned()),
            ast::Value::Text(name.to_owned()),
            ast::Value::Int(by),
        ];
        engine.insert(own, catalog, &row::encode(&row, &SEQUENCES_SCHEMA)?)?;
        Ok(())
    })();
    let ended = match written {
        Ok(()) => super::deferred::commit(engine, own),
        Err(e) => {
            let _ = super::deferred::rollback(engine, own);
            Err(e)
        },
    };
    if let Err(e) = ended {
        tracing::debug!(error = %e, "could not note a temporary sequence before creating it");
    }
}

/// Forget the sequences noted for the temporary schema `name`, as its session ends and drops it.
///
/// # Errors
/// Storage errors.
pub(super) fn forget_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<(), Error> {
    let Found::Catalog(catalog) = find_sequences(engine, txn)? else {
        return Ok(());
    };
    for noted in noted_rows(engine, txn)? {
        if noted.schema == name {
            engine.delete(txn, catalog, noted.tid)?;
        }
    }
    Ok(())
}

/// Every row: `(address, name)`.
fn rows(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<(nusadb_core::Tid, String)>, Error> {
    let Found::Catalog(catalog) = find(engine, txn)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, catalog)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        if let [ast::Value::Text(name)] = row::decode(&bytes, &CATALOG_SCHEMA)?.as_slice() {
            out.push((tid, name.clone()));
        }
    }
    Ok(out)
}

/// Record that `txn` made the temporary schema `name` of a session. It goes with `txn` if that
/// rolls back.
///
/// # Errors
/// Storage errors; `40001` when another transaction creates the catalog at the same moment.
pub(super) fn record(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<(), Error> {
    forget(engine, txn, name)?;
    let Some(catalog) = ensure(engine, txn)? else {
        return Ok(());
    };
    let row = [ast::Value::Text(name.to_owned())];
    engine.insert(txn, catalog, &row::encode(&row, &CATALOG_SCHEMA)?)?;
    Ok(())
}

/// Forget the schema `name`, as it is dropped.
///
/// # Errors
/// Storage errors.
pub(super) fn forget(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<(), Error> {
    let Found::Catalog(catalog) = find(engine, txn)? else {
        return Ok(());
    };
    for (tid, recorded) in rows(engine, txn)? {
        if recorded == name {
            engine.delete(txn, catalog, tid)?;
        }
    }
    Ok(())
}

/// The temporary schema names no session is given on an engine, as `(engine, name)`: those the
/// catalogs still keep entries under after the database opened. The engine is told apart by its
/// address.
static HELD: RwLock<Option<HashMap<usize, HashSet<String>>>> = RwLock::new(None);

/// The key an engine's held names are kept under.
fn engine_key(engine: &dyn StorageEngine) -> usize {
    std::ptr::from_ref(engine).cast::<()>() as usize
}

/// Whether the catalogs of `engine` keep entries under the schema name `name` that its open left
/// in place, so no session should take it for its temporary schema.
pub(super) fn is_held(engine: &dyn StorageEngine, name: &str) -> bool {
    HELD.read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|held| held.get(&engine_key(engine)))
        .is_some_and(|names| names.contains(name))
}

/// Replace the names held on `engine`.
fn hold(engine: &dyn StorageEngine, names: HashSet<String>) {
    let key = engine_key(engine);
    let mut guard = HELD.write().unwrap_or_else(PoisonError::into_inner);
    let held = guard.get_or_insert_with(HashMap::new);
    if names.is_empty() {
        held.remove(&key);
    } else {
        held.insert(key, names);
    }
    drop(guard);
}

/// What [`purge_dead_temporary_schemas`] found as a database opened.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeadTemporarySchemas {
    /// The recorded temporary schemas whose entries were cleared.
    pub cleared: Vec<String>,
    /// The recorded temporary schemas whose entries were kept, each with the objects named under
    /// it that keep it from being cleared: objects of the default schema, and views and sequences
    /// with no record of their schema that no session noted creating there.
    pub kept: Vec<(String, Vec<String>)>,
    /// Schemas that do not exist and that the catalogs keep entries for, with no record of being a
    /// session's temporary schema: what an earlier release's sessions left when its server process
    /// stopped. Their entries are kept.
    pub unrecorded: Vec<String>,
    /// Sequences a session noted creating in its temporary schema that nothing committed, dropped
    /// on their own rather than with a cleared schema: the schema's entries were kept, or no record
    /// names the schema (the transaction that made it made the sequence too, and the process
    /// stopped before either committed).
    pub uncommitted: Vec<String>,
}

/// Clear what the temporary schemas of sessions that ended with an earlier server process left in
/// the catalogs (see the module documentation).
///
/// Run as a database opens, before any session; `sequences` are the engine's sequence keys. Every
/// schema `nusadb_temp_schemas` records is one whose session ended with the process. Its entries
/// are cleared as its session's teardown would have cleared them, unless an object of the default
/// schema is named under it; a schema of the name that exists is left alone. Afterwards no session
/// is given the name of a schema whose entries were kept for its temporary schema.
///
/// # Errors
/// Propagates storage errors; the transaction is rolled back, so nothing changed.
pub fn purge_dead_temporary_schemas(
    engine: &dyn StorageEngine,
    sequences: &[String],
) -> Result<DeadTemporarySchemas, Error> {
    // No session lives as a database opens, so no temporary schema it records is anyone's.
    super::temp_schemas::forget_engine(engine);
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    let result = purge_in(engine, txn, sequences);
    match result {
        Ok(found) => {
            super::deferred::commit(engine, txn)?;
            let held = found
                .kept
                .iter()
                .map(|(schema, _)| schema)
                .chain(&found.unrecorded)
                .cloned()
                .collect();
            hold(engine, held);
            Ok(found)
        },
        Err(e) => {
            let _ = super::deferred::rollback(engine, txn);
            Err(e)
        },
    }
}

/// [`purge_dead_temporary_schemas`] inside `txn`.
fn purge_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    sequences: &[String],
) -> Result<DeadTemporarySchemas, Error> {
    // Made here, before any session, so that sessions making their temporary schemas at once do
    // not race to create it.
    let catalog = ensure(engine, txn)?;
    let noted_catalog = ensure_sequences(engine, txn)?;
    let noted = noted_rows(engine, txn)?;
    let attributed = super::object_schema::load(engine, txn)?;
    let views = view_keys(engine, txn)?;
    let mut found = DeadTemporarySchemas::default();
    let mut recorded = BTreeSet::new();
    let rows = rows(engine, txn)?;
    let relations = if rows.is_empty() {
        None
    } else {
        Some(Relations::read(
            engine,
            txn,
            sequences,
            &views,
            &attributed,
            rows.iter().map(|(_, schema)| schema.as_str()),
            &noted,
        )?)
    };
    for (tid, schema) in rows {
        recorded.insert(schema.clone());
        // A schema of the name that exists is not a session's: no session's temporary schema
        // outlives the process, and none is given the name of a schema that exists.
        if engine.lookup_schema(&schema)?.is_some() {
            if let Some(catalog) = catalog {
                engine.delete(txn, catalog, tid)?;
            }
            continue;
        }
        let Some(relations) = &relations else {
            continue;
        };
        let under = relations.under(&schema);
        if !under.namesakes.is_empty() {
            // A sequence a session noted creating there that nothing committed is that creation's
            // whatever else is named under the schema: its key is its own. It goes; the rest of
            // the schema's entries are kept. Its note goes below, so it is dropped now or never.
            for key in under
                .sequences
                .iter()
                .filter(|key| relations.uncommitted.contains(*key))
            {
                super::coldefault::drop_owned_sequence(key, engine, txn)?;
                found.uncommitted.push(key.clone());
            }
            found.kept.push((schema, under.namesakes));
            continue;
        }
        purge_dead_temporary_schema(engine, txn, &schema, &under)?;
        if let Some(catalog) = catalog {
            engine.delete(txn, catalog, tid)?;
        }
        found.cleared.push(schema);
    }
    found.cleared.sort();
    found.cleared.dedup();
    found.kept.sort();
    found.kept.dedup();
    found.unrecorded = unrecorded_schemas(engine, txn, &attributed, &views, &recorded)?;
    let unrecorded = drop_unrecorded_uncommitted(
        engine,
        txn,
        sequences,
        &attributed,
        &recorded,
        &found,
        &noted,
    )?;
    found.uncommitted.extend(unrecorded);
    found.uncommitted.sort();
    // Every creation they name has ended: committed, rolled back, or stopped with the process.
    if let Some(noted_catalog) = noted_catalog {
        for row in &noted {
            engine.delete(txn, noted_catalog, row.tid)?;
        }
    }
    Ok(found)
}

/// Drop the sequences a session noted creating in its temporary schema when no record names that
/// schema, and that nothing committed (see [`uncommitted_sequences`]): a session's first temporary
/// table makes its schema, and the process stopped before that transaction committed, so neither
/// the schema nor its record survived. A schema that exists, that a record names, or whose entries
/// are kept is left alone, and so is a sequence filed in a schema.
fn drop_unrecorded_uncommitted(
    engine: &dyn StorageEngine,
    txn: TxnId,
    sequences: &[String],
    attributed: &HashMap<(String, String), String>,
    recorded: &BTreeSet<String>,
    found: &DeadTemporarySchemas,
    noted: &[Noted],
) -> Result<Vec<String>, Error> {
    let existing: HashSet<&str> = sequences.iter().map(String::as_str).collect();
    let mut candidates = BTreeSet::new();
    for row in noted {
        let (schema, key) = (row.schema.as_str(), row.name.as_str());
        if !existing.contains(key)
            || !key
                .strip_prefix(schema)
                .is_some_and(|rest| rest.starts_with('.'))
            || recorded.contains(schema)
            || found.unrecorded.iter().any(|kept| kept == schema)
            || found.kept.iter().any(|(kept, _)| kept == schema)
            || super::object_schema::schema_of(attributed, super::object_schema::SEQUENCE, key)
                .is_some()
            || engine.lookup_schema(schema)?.is_some()
        {
            continue;
        }
        candidates.insert(key.to_owned());
    }
    let left = uncommitted_sequences(engine, txn, candidates)?;
    for key in &left {
        super::coldefault::drop_owned_sequence(key, engine, txn)?;
    }
    Ok(left.into_iter().collect())
}

/// The keys of every view and materialized view.
fn view_keys(engine: &dyn StorageEngine, txn: TxnId) -> Result<BTreeSet<String>, Error> {
    let mut keys = BTreeSet::new();
    for catalog in [super::VIEW_CATALOG, super::MATVIEW_CATALOG] {
        for row in super::ddl::scan_text_catalog(engine, txn, catalog, &[2])? {
            if let Some(key) = row.into_iter().next() {
                keys.insert(key);
            }
        }
    }
    Ok(keys)
}

/// The relations that exist as a database opens, read once for every recorded schema.
struct Relations<'a> {
    /// Every table as `(schema, catalog key)`.
    tables: Vec<(String, String)>,
    /// The keys of every view and materialized view.
    views: &'a BTreeSet<String>,
    /// The keys of every sequence.
    sequences: &'a [String],
    /// The recorded schemas of dotted view and sequence keys.
    attributed: &'a HashMap<(String, String), String>,
    /// The schemas that exist.
    live: BTreeSet<String>,
    /// Sequences a session noted creating that nothing committed (see [`uncommitted_sequences`]).
    uncommitted: BTreeSet<String>,
}

/// How the relations whose keys start with a dead temporary schema's prefix stand.
#[derive(Debug, Default)]
struct NamedUnder {
    /// Relations of the default schema, or of a schema no record names, filed under the prefix:
    /// their entries cannot be told apart from the dead schema's, so the schema's entries are all
    /// kept.
    namesakes: Vec<String>,
    /// The keys of relations of other schemas that exist (a schema named `nusadb_temp_<n>.x`, which
    /// an earlier release let users create): their entries are never cleared.
    others: HashSet<String>,
    /// The dead schema's own sequences: those recorded as filed in it, and those left by a
    /// creation in it that never committed.
    sequences: Vec<String>,
}

impl<'a> Relations<'a> {
    fn read<'s>(
        engine: &dyn StorageEngine,
        txn: TxnId,
        sequences: &'a [String],
        views: &'a BTreeSet<String>,
        attributed: &'a HashMap<(String, String), String>,
        recorded: impl Iterator<Item = &'s str>,
        noted: &[Noted],
    ) -> Result<Self, Error> {
        let tables = engine
            .list_tables_qualified_as_of(txn)?
            .into_iter()
            .map(|(schema, name)| {
                let key = super::coldefault::catalog_key(&schema, &name);
                (schema, key)
            })
            .collect();
        let live = engine
            .list_schemas()?
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        // Only an unfiled sequence a session noted creating under a recorded schema's prefix can be
        // a creation's leftover.
        let prefixes: Vec<String> = recorded.map(|schema| format!("{schema}.")).collect();
        let noted: HashSet<&str> = noted.iter().map(|row| row.name.as_str()).collect();
        let candidates: BTreeSet<String> = sequences
            .iter()
            .filter(|key| noted.contains(key.as_str()))
            .filter(|key| {
                prefixes
                    .iter()
                    .any(|prefix| key.starts_with(prefix.as_str()))
            })
            .filter(|key| {
                super::object_schema::schema_of(attributed, super::object_schema::SEQUENCE, key)
                    .is_none()
            })
            .cloned()
            .collect();
        let uncommitted = uncommitted_sequences(engine, txn, candidates)?;
        Ok(Self {
            tables,
            views,
            sequences,
            attributed,
            live,
            uncommitted,
        })
    }

    /// Whether `key` is filed under the prefix of a schema that exists other than `schema`.
    fn under_live(&self, schema: &str, key: &str) -> bool {
        self.live.iter().any(|live| {
            live != schema
                && key
                    .strip_prefix(live.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    }

    /// How the relations named under the dead schema `schema` stand.
    fn under(&self, schema: &str) -> NamedUnder {
        let prefix = format!("{schema}.");
        let mut under = NamedUnder::default();
        let mut namesakes = BTreeSet::new();
        for (table_schema, key) in &self.tables {
            if !key.starts_with(&prefix) {
                continue;
            }
            if table_schema == nusadb_core::PUBLIC_SCHEMA {
                namesakes.insert(key.clone());
            } else {
                under.others.insert(key.clone());
            }
        }
        let kinds = [
            (
                super::object_schema::VIEW,
                self.views.iter().collect::<Vec<_>>(),
            ),
            (
                super::object_schema::SEQUENCE,
                self.sequences.iter().collect(),
            ),
        ];
        for (kind, keys) in kinds {
            for key in keys.into_iter().filter(|key| key.starts_with(&prefix)) {
                match super::object_schema::schema_of(self.attributed, kind, key) {
                    Some(filed) if filed == schema => {
                        if kind == super::object_schema::SEQUENCE {
                            under.sequences.push(key.clone());
                        }
                    },
                    Some(nusadb_core::PUBLIC_SCHEMA) => {
                        namesakes.insert(key.clone());
                    },
                    Some(_) => {
                        under.others.insert(key.clone());
                    },
                    None if self.under_live(schema, key) => {
                        under.others.insert(key.clone());
                    },
                    None if kind == super::object_schema::SEQUENCE
                        && self.uncommitted.contains(key) =>
                    {
                        under.sequences.push(key.clone());
                    },
                    None => {
                        namesakes.insert(key.clone());
                    },
                }
            }
        }
        under.namesakes = namesakes.into_iter().collect();
        under
    }
}

/// The sequences among `candidates`, each one a session noted creating in its temporary schema,
/// that nothing committed: none owns them, the record of the sequences earlier releases made does
/// not hold them, and neither the sequence catalog nor a column default names them.
///
/// The engine logs a sequence's creation outside the creating transaction, so a server process
/// that stops before that transaction commits leaves the sequence with none of the catalog rows
/// the transaction wrote. The note says which creation made it; the catalogs say whether anything
/// committed it since, this release or an earlier one run on the database in between. Nothing is
/// reported until the record of earlier releases' sequences exists.
///
/// # Errors
/// Propagates storage errors.
fn uncommitted_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    mut candidates: BTreeSet<String>,
) -> Result<BTreeSet<String>, Error> {
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let Some(legacy) = crate::rbac::legacy_sequence_names(engine, txn)? else {
        return Ok(BTreeSet::new());
    };
    let owned = crate::rbac::owned_sequences(engine, txn)?;
    candidates.retain(|key| !legacy.contains(key) && !owned.contains(key));
    for def in super::seqcatalog::list(engine, txn)? {
        candidates.remove(&def.name);
    }
    let drawn = super::coldefault::sequences_drawn_from(engine, txn, &candidates)?;
    candidates.retain(|key| !drawn.contains(key));
    Ok(candidates)
}

/// Schemas that do not exist, that no row of `nusadb_temp_schemas` names (`recorded`), and that
/// the catalogs record objects as filed in: the schema of a sequence or view, or of a table whose
/// owner is recorded under its qualified key. Only names a session could be given for its
/// temporary schema are reported.
fn unrecorded_schemas(
    engine: &dyn StorageEngine,
    txn: TxnId,
    attributed: &HashMap<(String, String), String>,
    views: &BTreeSet<String>,
    recorded: &BTreeSet<String>,
) -> Result<Vec<String>, Error> {
    let live: BTreeSet<String> = engine
        .list_schemas()?
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    let candidate = |schema: &str| {
        schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
            && !live.contains(schema)
            && !recorded.contains(schema)
    };
    let mut out = BTreeSet::new();
    for schema in attributed.values() {
        if candidate(schema) {
            out.insert(schema.clone());
        }
    }
    // A table's owner is recorded under `schema.name`; a view's under its key, which is bare in
    // the default schema and carries its own record above.
    let owned =
        crate::rbac::owned_objects_where(engine, txn, crate::ast::ObjectKind::Table, |key| {
            !views.contains(key)
        })?;
    for key in owned {
        if live.iter().any(|schema| {
            key.strip_prefix(schema.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
        }) {
            continue;
        }
        if let Some((schema, _)) = key.split_once('.')
            && candidate(schema)
        {
            out.insert(schema.to_owned());
        }
    }
    Ok(out.into_iter().collect())
}

/// Clear what the dead temporary schema `schema` left in the catalogs, as the teardown of its
/// session (`DROP SCHEMA ... CASCADE`) would have. Only called when no relation of the default
/// schema is named under `schema`. An entry is cleared when its key is under the schema's prefix
/// and names no relation of another schema that exists (`under.others`), or when the catalog files
/// it by the schema's own name; nothing is cleared by a prefix another schema's keys share.
fn purge_dead_temporary_schema(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    under: &NamedUnder,
) -> Result<(), Error> {
    use crate::ast::ObjectKind;
    let prefix = format!("{schema}.");
    let own = |object: &str| object.starts_with(&prefix) && !under.others.contains(object);
    let tables = crate::rbac::owned_objects_where(engine, txn, ObjectKind::Table, own)?;
    for key in &tables {
        let name = &key[prefix.len()..];
        super::delete_vector_indexes_for_table(engine, txn, schema, name)?;
        let edge_key = crate::analyzer::qualified_display(schema, name);
        super::inheritance::remove_edges_for(engine, txn, &edge_key)?;
        super::partition::remove_for(engine, txn, &edge_key)?;
    }
    for index in super::list_vector_indexes(engine, txn)? {
        if index.schema == schema {
            super::delete_vector_index(engine, txn, &index.name)?;
        }
    }
    // Column defaults, and the sequences of `SERIAL` and identity columns with them.
    super::coldefault::drop_defaults_where(engine, txn, own)?;
    for key in &under.sequences {
        super::coldefault::drop_owned_sequence(key, engine, txn)?;
    }
    super::delete_column_types_in_schema(engine, txn, schema)?;
    for kind in [ObjectKind::Table, ObjectKind::Sequence] {
        crate::rbac::clear_owners_where(engine, txn, kind, own)?;
        crate::rbac::delete_grants_where(engine, txn, kind, own)?;
    }
    // Policies, row-level security markers, triggers, constraint timings and comments, each filed
    // by schema name.
    super::purge_schema_catalogs(engine, txn, schema)?;
    crate::rbac::clear_owner(engine, txn, ObjectKind::Schema, schema)?;
    crate::rbac::delete_grants_where(engine, txn, ObjectKind::Schema, |o| o == schema)?;
    Ok(())
}
