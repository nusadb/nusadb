//! Indexes on partitioned tables.
//!
//! A partitioned table stores no rows, so an index on it indexes nothing by itself: it stands for
//! one index on each partition. `CREATE INDEX` on a partitioned table creates the index on the
//! table and builds a matching index on every partition below it, at every level of
//! sub-partitioning; a partition created later (`PARTITION OF`) gets one when it is created, and a
//! table attached later (`ATTACH PARTITION`) adopts an equivalent index it already has (same
//! access method, key columns or expressions, predicate and `INCLUDE` columns) or gets one built.
//! Each partition's index is an ordinary index of that partition: a query that reads the
//! partition through the partitioned table scans it like any other index.
//!
//! # The link
//!
//! Which partition index belongs to which index of the partitioned table is recorded in an
//! engine-scoped SQL-layer catalog, `nusadb_partition_indexes`, one row per partition index:
//! `(index name, parent index name)`. Index names are kept by every operation that rebuilds an
//! index under the same name (`TRUNCATE`, `REINDEX`). A row counts only while it describes the
//! tree as it is: the child index lies on a direct partition of the table the parent index lies
//! on. An index takes its name in its table's schema, so two trees in two schemas may hold rows of
//! the same two names: the catalog keeps one row of a pair per tree that stands with it, and a
//! row beyond that is removed when an index of the pair is dropped ([`forget`]) or detached.
//!
//! The link decides what follows the partitioned table's index: `DROP INDEX` on it drops the
//! partitions' indexes too, and dropping one of those directly is refused (`2BP01`), as is
//! dropping the index of a sub-partitioned partition that is itself linked. `DETACH PARTITION`
//! unlinks the detached table's indexes, which it keeps as ordinary indexes of its own.
//!
//! # Names
//!
//! A partition's index is named as `CREATE INDEX` names an index of the partition it is given no
//! name for: `<partition>_<part>[_<part>...]_idx`, one part per key and `INCLUDE` column, and a
//! number appended (`_idx1`, `_idx2`, ...) when the name is taken (see `parser::index_name`).
//!
//! # Earlier releases
//!
//! An index created on a partitioned table by an earlier release has no partition indexes and no
//! links. It is left as it is: queries stay correct (each partition is read through its own
//! indexes, so it is read by a scan), a partition created or attached from now on gets its index,
//! and `DROP INDEX` followed by `CREATE INDEX` builds it on the existing partitions.
#![allow(clippy::wildcard_imports)]

use std::collections::{HashMap, HashSet};

use nusadb_core::{IndexDef, Tid};

use super::*;

/// Engine-scoped catalog linking each partition index to its partitioned table's index.
const CATALOG: &str = "nusadb_partition_indexes";

/// The catalog's column names, in order; both `TEXT NOT NULL`.
const CATALOG_COLUMNS: [&str; 2] = ["index_name", "parent_index"];

/// `(index_name, parent_index)`, both text.
const CATALOG_SCHEMA: [ColumnType; 2] = [ColumnType::Text; 2];

/// The deepest partition tree walked; DDL cannot build a cycle, so this only bounds a corrupt one.
const MAX_DEPTH: usize = 64;

/// The catalog's table, when it exists with the catalog's shape. A table of that name with another
/// shape holds no links and is never written.
fn catalog(engine: &dyn StorageEngine, txn: TxnId) -> Result<Option<nusadb_core::TableId>, Error> {
    Ok(engine.lookup_table_as_of(txn, CATALOG)?.and_then(|t| {
        let shaped = t.columns.len() == CATALOG_COLUMNS.len()
            && t.columns
                .iter()
                .zip(CATALOG_COLUMNS)
                .all(|(c, name)| c.name == name && c.ty == ColumnType::Text && !c.nullable);
        shaped.then_some(t.id)
    }))
}

fn ensure_catalog(engine: &dyn StorageEngine, txn: TxnId) -> Result<nusadb_core::TableId, Error> {
    if let Some(id) = catalog(engine, txn)? {
        return Ok(id);
    }
    if engine.lookup_table_as_of(txn, CATALOG)?.is_some() {
        return Err(Error::Coded {
            message: format!(
                "cannot link a partition index: a table named \"{CATALOG}\" exists and is not \
                 the catalog this engine keeps under that name; rename or drop it"
            ),
            sqlstate: "42P07",
        });
    }
    let def = TableDef {
        schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
        name: CATALOG.to_owned(),
        columns: CATALOG_COLUMNS
            .iter()
            .map(|name| ColumnDef {
                name: (*name).to_owned(),
                ty: ColumnType::Text,
                nullable: false,
            })
            .collect(),
    };
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// Every link row as `(address, index, parent index)`.
fn links(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<(Tid, String, String)>, Error> {
    let Some(catalog) = catalog(engine, txn)? else {
        return Ok(Vec::new());
    };
    let mut scan = engine.scan(txn, catalog)?;
    let mut out = Vec::new();
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &CATALOG_SCHEMA)?;
        if let (Some(ast::Value::Text(child)), Some(ast::Value::Text(parent))) =
            (row.first(), row.get(1))
        {
            out.push((tid, child.clone(), parent.clone()));
        }
    }
    Ok(out)
}

/// The link rows as one statement reads and writes them: the catalog is scanned once, and the
/// rows the statement adds or replaces are kept in step here, so building an index on many
/// partitions does not scan the whole catalog again for each of them.
struct Links {
    rows: Vec<(Tid, String, String)>,
}

impl Links {
    fn load(engine: &dyn StorageEngine, txn: TxnId) -> Result<Self, Error> {
        Ok(Self {
            rows: links(engine, txn)?,
        })
    }

    /// The index the link of `child` names as its parent, among the indexes in `standing`.
    fn standing_parent_of(&self, child: &str, standing: &HashSet<String>) -> Option<&str> {
        self.rows
            .iter()
            .find(|(_, c, p)| c == child && standing.contains(p))
            .map(|(_, _, p)| p.as_str())
    }

    /// Record `child`, an index of `partition`, as the partition index of `parent`. The catalog
    /// keeps one row of a pair of names per tree that stands with it, so a row is added only while
    /// it has fewer, and the rows of `child` that describe no tree any more are removed. Rows of
    /// `child` are looked at only when there are any: a new name costs one insert.
    fn link(
        &mut self,
        engine: &dyn StorageEngine,
        txn: TxnId,
        partition: &TableSchema,
        child: &str,
        parent: &str,
    ) -> Result<(), Error> {
        let catalog = ensure_catalog(engine, txn)?;
        if self.rows.iter().any(|(_, name, _)| name == child) {
            let edges = edge_index_names(engine, txn)?;
            let mut kept: HashMap<String, usize> = HashMap::new();
            let mut rows = Vec::with_capacity(self.rows.len());
            for (tid, name, linked) in std::mem::take(&mut self.rows) {
                let held = if name == child {
                    let trees = if linked == parent {
                        trees_besides(&edges, partition, child, parent) + 1
                    } else {
                        trees_of(&edges, &name, &linked)
                    };
                    let count = kept.entry(linked.clone()).or_default();
                    *count += 1;
                    *count <= trees
                } else {
                    true
                };
                if held {
                    rows.push((tid, name, linked));
                } else {
                    engine.delete(txn, catalog, tid)?;
                }
            }
            self.rows = rows;
            if kept.get(parent).copied().unwrap_or(0)
                > trees_besides(&edges, partition, child, parent)
            {
                return Ok(());
            }
        }
        let row = [
            ast::Value::Text(child.to_owned()),
            ast::Value::Text(parent.to_owned()),
        ];
        let tid = engine.insert(txn, catalog, &row::encode(&row, &CATALOG_SCHEMA)?)?;
        self.rows.push((tid, child.to_owned(), parent.to_owned()));
        Ok(())
    }
}

/// Drop the links that name the index `name`, on either side, beyond the trees that still stand
/// with them: called once the index is dropped.
///
/// # Errors
/// Storage errors.
pub(super) fn forget(engine: &dyn StorageEngine, txn: TxnId, name: &str) -> Result<(), Error> {
    forget_all(engine, txn, &HashSet::from([name]))
}

/// Drop the links that name any of the indexes `names`, on either side, beyond the trees that
/// still stand with them, in one pass over the catalog.
fn forget_all(engine: &dyn StorageEngine, txn: TxnId, names: &HashSet<&str>) -> Result<(), Error> {
    let Some(catalog) = catalog(engine, txn)? else {
        return Ok(());
    };
    let named: Vec<_> = links(engine, txn)?
        .into_iter()
        .filter(|(_, child, parent)| {
            names.contains(child.as_str()) || names.contains(parent.as_str())
        })
        .collect();
    if named.is_empty() {
        return Ok(());
    }
    let edges = edge_index_names(engine, txn)?;
    let mut kept: HashMap<(String, String), usize> = HashMap::new();
    for (tid, child, parent) in named {
        let trees = trees_of(&edges, &child, &parent);
        let count = kept.entry((child, parent)).or_default();
        *count += 1;
        if *count > trees {
            engine.delete(txn, catalog, tid)?;
        }
    }
    Ok(())
}

/// One partition edge: the partition's id, its index names and its parent's index names.
type Edge = (nusadb_core::TableId, HashSet<String>, HashSet<String>);

/// The index names on each side of every partition edge.
fn edge_index_names(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Edge>, Error> {
    let mut out = Vec::new();
    if !super::partition::has_any(engine, txn)? {
        return Ok(out);
    }
    let names = |table: &TableSchema| -> Result<HashSet<String>, Error> {
        Ok(engine
            .list_indexes_as_of(txn, table.id)?
            .into_iter()
            .map(|d| d.name)
            .collect())
    };
    for (child, parent) in super::partition::partition_edges(engine, txn)? {
        if let (Some(child), Some(parent)) = (
            table_of(&child, engine, txn)?,
            table_of(&parent, engine, txn)?,
        ) {
            out.push((child.id, names(&child)?, names(&parent)?));
        }
    }
    Ok(out)
}

/// How many trees stand with the link `(child, parent)`: partitions holding an index `child`
/// whose parent holds an index `parent`.
fn trees_of(edges: &[Edge], child: &str, parent: &str) -> usize {
    edges
        .iter()
        .filter(|(_, below, above)| below.contains(child) && above.contains(parent))
        .count()
}

/// [`trees_of`] but for the tree of `partition`'s edge.
fn trees_besides(edges: &[Edge], partition: &TableSchema, child: &str, parent: &str) -> usize {
    edges
        .iter()
        .filter(|(id, below, above)| {
            *id != partition.id && below.contains(child) && above.contains(parent)
        })
        .count()
}

/// The schema-qualified key of `table`, as the partition catalog names it.
fn key_of(table: &TableSchema) -> String {
    crate::analyzer::qualified_display(&table.schema, &table.name)
}

/// Resolve a schema-qualified partition-catalog key.
fn table_of(
    key: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<TableSchema>, Error> {
    let (schema, name) = crate::analyzer::split_qualified(key);
    Ok(engine.lookup_table_as_of_in(txn, schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA), name)?)
}

/// Whether `table` is a partitioned table.
fn is_partitioned(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    Ok(super::partition::has_any(engine, txn)?
        && super::partition::parent_key_parts(engine, txn, &key_of(table))?.is_some())
}

/// The direct partitions of `table`.
fn direct_partitions(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<TableSchema>, Error> {
    let key = key_of(table);
    let mut out = Vec::new();
    for (child, parent) in super::partition::partition_edges(engine, txn)? {
        if parent == key
            && let Some(partition) = table_of(&child, engine, txn)?
        {
            out.push(partition);
        }
    }
    Ok(out)
}

/// The indexes of `table` that stand for an index on each of its partitions: every index that
/// does not back a constraint (a `PRIMARY KEY` / `UNIQUE` / `FOREIGN KEY` reaches the partitions
/// as a constraint of its own).
fn own_indexes(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<IndexDef>, Error> {
    let backing = super::unique_index::backing_index_ids(table, engine)?;
    let mut out = Vec::new();
    for def in engine.list_indexes_as_of(txn, table.id)? {
        if let Some(id) = engine.lookup_table_index(def.table, &def.name)?
            && !backing.contains(&id)
        {
            out.push(def);
        }
    }
    Ok(out)
}

/// Whether two index definitions index the same rows under the same key: the same access method,
/// uniqueness, key columns or expressions, predicate and `INCLUDE` columns.
fn equivalent(a: &IndexDef, b: &IndexDef) -> bool {
    a.kind == b.kind
        && a.unique == b.unique
        && a.columns == b.columns
        && a.key_exprs == b.key_exprs
        && a.predicate == b.predicate
        && a.include == b.include
}

/// The name a new index of `partition` copied from `def` takes: the name `CREATE INDEX` gives an
/// index of the partition over the same key and `INCLUDE` columns when it names none.
fn child_index_name(
    partition: &TableSchema,
    def: &IndexDef,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<String, Error> {
    let parts = crate::parser::index_name_parts(def);
    crate::parser::choose_index_name(&partition.name, &parts, |name| {
        super::ddl::index_name_taken(engine, txn, &partition.schema, name)
    })
}

/// Give `partition` its index for the index `parent` of the partitioned table it belongs to, and
/// recurse below it when it is partitioned itself: an index already linked to `parent` is kept, an
/// equivalent one not linked to anything is adopted, and otherwise one is built over the
/// partition's rows.
fn ensure_on_partition(
    parent: &IndexDef,
    partition: &TableSchema,
    depth: usize,
    links: &mut Links,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if depth >= MAX_DEPTH {
        return Err(Error::Internal(format!(
            "the partitions below \"{}\" are nested more than {MAX_DEPTH} levels deep",
            partition.name
        )));
    }
    let existing = own_indexes(partition, engine, txn)?;
    // A link counts while its parent index stands on the table `parent` lies on (the partition's
    // parent): one left behind by an index dropped some other way names nothing there.
    let standing: HashSet<String> = engine
        .list_indexes_as_of(txn, parent.table)?
        .into_iter()
        .map(|d| d.name)
        .collect();
    let linked_to_parent = existing.iter().find(|def| {
        equivalent(def, parent)
            && links.standing_parent_of(&def.name, &standing) == Some(parent.name.as_str())
    });
    let child = if let Some(def) = linked_to_parent {
        // The row may be another tree's of the same names: this tree keeps its own.
        links.link(engine, txn, partition, &def.name, &parent.name)?;
        def.clone()
    } else if let Some(def) = existing.iter().find(|def| {
        equivalent(def, parent) && links.standing_parent_of(&def.name, &standing).is_none()
    }) {
        links.link(engine, txn, partition, &def.name, &parent.name)?;
        def.clone()
    } else {
        let def = IndexDef {
            name: child_index_name(partition, parent, engine, txn)?,
            table: partition.id,
            ..parent.clone()
        };
        super::ddl::build_index(&def, engine, txn)?;
        super::index_defs::copy_to_partition(engine, txn, parent, &def)?;
        links.link(engine, txn, partition, &def.name, &parent.name)?;
        def
    };
    if is_partitioned(partition, engine, txn)? {
        for below in direct_partitions(partition, engine, txn)? {
            ensure_on_partition(&child, &below, depth + 1, links, engine, txn)?;
        }
    }
    Ok(())
}

/// `CREATE INDEX` on `table`: when it is a partitioned table, build the index `def` (just created
/// on it) on every partition below it.
///
/// # Errors
/// Storage and index-build errors.
pub(super) fn created_on(
    table: &TableSchema,
    def: &IndexDef,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if !is_partitioned(table, engine, txn)? {
        return Ok(());
    }
    let mut links = Links::load(engine, txn)?;
    for partition in direct_partitions(table, engine, txn)? {
        ensure_on_partition(def, &partition, 1, &mut links, engine, txn)?;
    }
    Ok(())
}

/// A partition joined `parent` (`CREATE TABLE ... PARTITION OF` or `ATTACH PARTITION`): give it,
/// and every partition below it, an index for each index of `parent`.
///
/// The transaction first takes a shared lock on `parent`, held until it ends. A `CREATE INDEX` on
/// `parent` holds `parent` exclusively until its transaction ends, so the two conflict: whichever
/// comes second fails with the no-wait `40001`. Without it, a partition joining while another
/// transaction's `CREATE INDEX` on `parent` is uncommitted would see no such index and never get
/// one. Writers, which take the same shared lock, are not held up.
///
/// # Errors
/// `40001` for a concurrent `CREATE INDEX` on `parent`; storage and index-build errors.
pub(super) fn joined(
    parent: &TableSchema,
    partition: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    engine.lock_table(
        txn,
        parent.id,
        nusadb_core::engine::TableLockMode::AccessShare,
    )?;
    let mut links = Links::load(engine, txn)?;
    for def in own_indexes(parent, engine, txn)? {
        ensure_on_partition(&def, partition, 1, &mut links, engine, txn)?;
    }
    Ok(())
}

/// `DETACH PARTITION`: the detached table keeps its indexes as its own, unlinked from `parent`'s.
///
/// # Errors
/// Storage errors.
pub(super) fn detached(
    parent: &TableSchema,
    partition: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(catalog) = catalog(engine, txn)? else {
        return Ok(());
    };
    let parent_indexes: HashSet<String> = engine
        .list_indexes_as_of(txn, parent.id)?
        .into_iter()
        .map(|d| d.name)
        .collect();
    let own: HashSet<String> = engine
        .list_indexes_as_of(txn, partition.id)?
        .into_iter()
        .map(|d| d.name)
        .collect();
    // One row per index of the partition: a tree of the same names in another schema keeps its.
    let mut seen: HashSet<String> = HashSet::new();
    for (tid, child, linked_parent) in links(engine, txn)? {
        if own.contains(&child)
            && parent_indexes.contains(&linked_parent)
            && seen.insert(child.clone())
        {
            engine.delete(txn, catalog, tid)?;
        }
    }
    Ok(())
}

/// The partitioned table's index that the index `name` of `table` belongs to, if it is linked to
/// one that still stands over `table`'s partitioned parent.
fn live_parent(
    table: &TableSchema,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<(String, TableSchema)>, Error> {
    if !super::partition::has_any(engine, txn)? {
        return Ok(None);
    }
    let Some(parent_key) = super::partition::partition_parent(engine, txn, &key_of(table))? else {
        return Ok(None);
    };
    let Some(parent_table) = table_of(&parent_key, engine, txn)? else {
        return Ok(None);
    };
    let standing: HashSet<String> = engine
        .list_indexes_as_of(txn, parent_table.id)?
        .into_iter()
        .map(|d| d.name)
        .collect();
    Ok(links(engine, txn)?
        .into_iter()
        .find(|(_, child, parent)| child == name && standing.contains(parent))
        .map(|(_, _, parent)| (parent, parent_table)))
}

/// The partition indexes linked to the index `name` of `table`, at every level below it, deepest
/// first, as `(partition, index name)`.
///
/// # Errors
/// Storage errors.
pub(super) fn children_of(
    table: &TableSchema,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(TableSchema, String)>, Error> {
    Ok(linked_children(table, name, engine, txn)?
        .into_iter()
        .map(|(partition, child, _)| (partition, child))
        .collect())
}

/// [`children_of`], each with the name of the index above it that it is linked to.
fn linked_children(
    table: &TableSchema,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(TableSchema, String, String)>, Error> {
    let mut out = Vec::new();
    if !is_partitioned(table, engine, txn)? {
        return Ok(out);
    }
    let linked = links(engine, txn)?;
    let mut level = vec![(table.clone(), name.to_owned())];
    for _ in 0..MAX_DEPTH {
        let mut next = Vec::new();
        for (above, index) in &level {
            let Some(parent) = engine
                .list_indexes_as_of(txn, above.id)?
                .into_iter()
                .find(|d| d.name == *index)
            else {
                continue;
            };
            for partition in direct_partitions(above, engine, txn)? {
                for def in engine.list_indexes_as_of(txn, partition.id)? {
                    if equivalent(&def, &parent)
                        && linked
                            .iter()
                            .any(|(_, child, p)| *child == def.name && p == index)
                    {
                        next.push((partition.clone(), def.name, index.clone()));
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        out.extend(next.iter().cloned());
        level = next
            .into_iter()
            .map(|(partition, child, _)| (partition, child))
            .collect();
    }
    out.reverse();
    Ok(out)
}

/// The index `name` of `table` with the partition indexes linked to it, as `REINDEX INDEX` names
/// them: an index on a partitioned table stands for its partitions' indexes, which hold the
/// entries, so they are rebuilt with it.
///
/// # Errors
/// Storage errors.
pub(super) fn with_children(
    table: TableSchema,
    name: String,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(TableSchema, Option<String>)>, Error> {
    let mut out: Vec<(TableSchema, Option<String>)> = children_of(&table, &name, engine, txn)?
        .into_iter()
        .map(|(partition, child)| (partition, Some(child)))
        .collect();
    out.push((table, Some(name)));
    Ok(out)
}

/// `DROP INDEX name` on `table`: refuse dropping a partition's index that its partitioned
/// table's index requires (`2BP01`), and drop the partition indexes linked to it otherwise, before
/// the caller drops the index itself.
///
/// # Errors
/// `2BP01` for a linked partition index; storage errors.
pub(super) fn dropping(
    table: &TableSchema,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if let Some((parent_index, parent_table)) = live_parent(table, name, engine, txn)? {
        return Err(Error::Coded {
            message: format!(
                "cannot drop index \"{name}\" because index \"{parent_index}\" on partitioned \
                 table \"{}\" requires it; drop \"{parent_index}\" instead",
                crate::analyzer::qualified_display(&parent_table.schema, &parent_table.name)
            ),
            sqlstate: "2BP01", // dependent_objects_still_exist
        });
    }
    let children = linked_children(table, name, engine, txn)?;
    let mut dropped = Vec::new();
    for (partition, child, _) in &children {
        if let Some(id) = engine.lookup_table_index(partition.id, child)? {
            engine.drop_index(txn, id)?;
            dropped.push(id);
        }
        // A comment on the dropped index goes with it.
        super::comment::prune_table(engine, txn, &partition.schema, &partition.name)?;
    }
    super::index_defs::forget_all(engine, txn, &dropped)?;
    let mut names: HashSet<&str> = children
        .iter()
        .map(|(_, child, _)| child.as_str())
        .collect();
    names.insert(name);
    forget_all(engine, txn, &names)
}
