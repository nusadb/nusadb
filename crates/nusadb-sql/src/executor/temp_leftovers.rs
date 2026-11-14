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
//! in the temporary schema `nusadb_temp_5`. Nothing is cleared for a recorded schema while a table,
//! view or sequence of the default schema (or one whose schema was never recorded) is named under
//! it: its entries are kept and logged instead. Entries an earlier release left for its sessions'
//! temporary schemas carry no record and are kept too. In both cases no session is given the name
//! for its temporary schema afterwards, so none finds what is left there.
//!
//! The catalog sits in the reserved `nusadb_*` namespace. A table of its name without its shape is
//! never read or written: nothing is recorded, and nothing is cleared at the next open.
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
    /// The recorded temporary schemas whose entries were kept, each with the objects of the
    /// default schema (or of an unrecorded schema) named under it that keep it from being cleared.
    pub kept: Vec<(String, Vec<String>)>,
    /// Schemas that do not exist and that the catalogs keep entries for, with no record of being a
    /// session's temporary schema: what an earlier release's sessions left when its server process
    /// stopped. Their entries are kept.
    pub unrecorded: Vec<String>,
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
    let attributed = super::object_schema::load(engine, txn)?;
    let views = view_keys(engine, txn)?;
    let mut found = DeadTemporarySchemas::default();
    let mut recorded = BTreeSet::new();
    for (tid, schema) in rows(engine, txn)? {
        recorded.insert(schema.clone());
        // A schema of the name that exists is not a session's: no session's temporary schema
        // outlives the process, and none is given the name of a schema that exists.
        if engine.lookup_schema(&schema)?.is_some() {
            if let Some(catalog) = catalog {
                engine.delete(txn, catalog, tid)?;
            }
            continue;
        }
        let named_under =
            default_schema_objects_under(engine, txn, &schema, sequences, &views, &attributed)?;
        if !named_under.is_empty() {
            found.kept.push((schema, named_under));
            continue;
        }
        purge_dead_temporary_schema(engine, txn, &schema, sequences, &attributed)?;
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
    Ok(found)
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

/// The tables, views and sequences whose key starts with `schema.` and that are not recorded as
/// filed in `schema`: objects of the default schema named with that prefix, and objects whose
/// schema an earlier release did not record.
fn default_schema_objects_under(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    sequences: &[String],
    views: &BTreeSet<String>,
    attributed: &HashMap<(String, String), String>,
) -> Result<Vec<String>, Error> {
    let prefix = format!("{schema}.");
    let mut out = BTreeSet::new();
    for (table_schema, name) in engine.list_tables_qualified_as_of(txn)? {
        if table_schema == nusadb_core::PUBLIC_SCHEMA && name.starts_with(&prefix) {
            out.insert(name);
        }
    }
    for (kind, keys) in [
        (super::object_schema::VIEW, views.iter().collect::<Vec<_>>()),
        (super::object_schema::SEQUENCE, sequences.iter().collect()),
    ] {
        for key in keys {
            if key.starts_with(&prefix)
                && super::object_schema::schema_of(attributed, kind, key) != Some(schema)
            {
                out.insert(key.clone());
            }
        }
    }
    Ok(out.into_iter().collect())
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
/// session (`DROP SCHEMA ... CASCADE`) would have. Only called when no object of the default
/// schema is named under `schema`, so every key under it is the schema's own.
fn purge_dead_temporary_schema(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    sequences: &[String],
    attributed: &HashMap<(String, String), String>,
) -> Result<(), Error> {
    use crate::ast::ObjectKind;
    let prefix = format!("{schema}.");
    let in_schema = |object: &str| object.starts_with(&prefix);
    let tables = crate::rbac::owned_objects_where(engine, txn, ObjectKind::Table, in_schema)?;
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
    super::coldefault::drop_defaults_in_schema(schema, engine, txn)?;
    // Only a sequence recorded as filed in the schema is its own.
    let filed_here = |key: &String| {
        super::object_schema::schema_of(attributed, super::object_schema::SEQUENCE, key)
            == Some(schema)
    };
    for key in sequences.iter().filter(|key| filed_here(key)) {
        super::coldefault::drop_owned_sequence(key, engine, txn)?;
    }
    super::delete_column_types_in_schema(engine, txn, schema)?;
    for kind in [ObjectKind::Table, ObjectKind::Sequence] {
        crate::rbac::clear_owners_where(engine, txn, kind, in_schema)?;
        crate::rbac::delete_grants_where(engine, txn, kind, in_schema)?;
    }
    // Policies, row-level security markers, triggers, constraint timings and comments.
    super::purge_schema_catalogs(engine, txn, schema)?;
    crate::rbac::clear_owner(engine, txn, ObjectKind::Schema, schema)?;
    crate::rbac::delete_grants_where(engine, txn, ObjectKind::Schema, |o| o == schema)?;
    Ok(())
}
