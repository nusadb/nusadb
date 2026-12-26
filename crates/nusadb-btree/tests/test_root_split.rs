//! A root leaf that splits into three leaves keeps every row.
//!
//! Leaves split by bytes, and a leaf holding a small row, a row near the page size and another
//! small row fits no two pages, so it splits into three and publishes two separators. When that
//! leaf is the root, the first separator grows a new root and the second must go into that root:
//! growing a second root would leave the first leaf, and its rows, out of the tree.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_btree::node;
use nusadb_btree::store::MemPageStore;
use nusadb_btree::tree::ClusteredTree;
use nusadb_core::engine::{ColumnDef, TableDef};
use nusadb_core::{ColumnType, IsolationLevel, PageStore, StorageEngine, TableId};

const RC: IsolationLevel = IsolationLevel::ReadCommitted;

fn table_def() -> TableDef {
    TableDef {
        schema: "public".to_owned(),
        name: "t".to_owned(),
        columns: vec![ColumnDef {
            name: "v".to_owned(),
            ty: ColumnType::Bytes,
            nullable: false,
        }],
    }
}

fn lengths(engine: &BtreeEngine, table: TableId) -> Vec<(u8, usize)> {
    let txn = engine.begin(RC).unwrap();
    let mut scan = engine.scan(txn, table).unwrap();
    let mut out = Vec::new();
    while let Some((_, tuple)) = scan.try_next().unwrap() {
        out.push((tuple[0], tuple.len()));
    }
    drop(scan);
    engine.commit(txn).unwrap();
    out
}

/// An UPDATE that grows the middle row of a one-leaf table near the page size: the leaf splits in
/// three and all three rows stay, also after a restart replays the log.
#[test]
fn growing_the_middle_row_of_a_one_leaf_table_keeps_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let table;
    {
        let engine = BtreeEngine::open(&wal).unwrap();
        let txn = engine.begin(RC).unwrap();
        table = engine.create_table(txn, &table_def()).unwrap();
        engine.insert(txn, table, &[1; 2000]).unwrap();
        let middle = engine.insert(txn, table, &[2; 2000]).unwrap();
        engine.insert(txn, table, &[3; 2000]).unwrap();
        engine.commit(txn).unwrap();

        let txn = engine.begin(RC).unwrap();
        engine.update(txn, table, middle, &[2; 7000]).unwrap();
        engine.commit(txn).unwrap();
        assert_eq!(
            lengths(&engine, table),
            vec![(1, 2000), (2, 7000), (3, 2000)]
        );

        let txn = engine.begin(RC).unwrap();
        engine.insert(txn, table, &[4; 10]).unwrap();
        engine.commit(txn).unwrap();
    }
    let engine = BtreeEngine::open(&wal).unwrap();
    assert_eq!(
        lengths(&engine, table),
        vec![(1, 2000), (2, 7000), (3, 2000), (4, 10)],
        "after replaying the log"
    );
}

/// The same split straight on the tree: a row near the page size inserted between two small ones
/// in the root leaf leaves a root over three leaves, all reachable by scan and by lookup.
#[test]
fn a_root_leaf_split_into_three_leaves_keeps_every_key() {
    let store = MemPageStore::default();
    let mut tree = ClusteredTree::create(&store).unwrap();
    tree.insert(10, &[1; 100]).unwrap();
    tree.insert(30, &[3; 100]).unwrap();
    tree.insert(20, &vec![2; node::MAX_TUPLE]).unwrap();

    let keys: Vec<u64> = tree.scan().unwrap().into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, vec![10, 20, 30]);
    for key in [10, 20, 30] {
        assert!(tree.get(key).unwrap().is_some(), "key {key}");
    }
    let root = store.read_page(tree.root()).unwrap();
    assert!(!node::is_leaf(&root));
    assert_eq!(
        node::interior_entries(&root).len(),
        2,
        "one root over three leaves"
    );
}
