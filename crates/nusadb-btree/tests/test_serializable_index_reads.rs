//! `SERIALIZABLE` read tracking: what a transaction read, and which concurrent commits into it
//! make its own commit fail with a serialization conflict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over scripted histories"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::engine::{ColumnDef, IndexDef, IndexKind, TableDef};
use nusadb_core::{ColumnType, Error, IndexId, IsolationLevel, StorageEngine, TableId, Tid, TxnId};

const SER: IsolationLevel = IsolationLevel::Serializable;
const RC: IsolationLevel = IsolationLevel::ReadCommitted;

/// The index key of `k`: big-endian, so byte order is numeric order.
fn key(k: u64) -> Vec<u8> {
    k.to_be_bytes().to_vec()
}

/// An opaque row carrying its key and a tag.
fn row(k: u64, tag: u8) -> Vec<u8> {
    let mut out = k.to_le_bytes().to_vec();
    out.push(tag);
    out
}

struct Fixture {
    engine: BtreeEngine,
    table: TableId,
    index: IndexId,
}

/// A table indexed on its key, holding a row for each of `keys`.
fn fixture(unique: bool, keys: impl IntoIterator<Item = u64>) -> Fixture {
    let engine = BtreeEngine::new();
    let txn = engine.begin(RC).unwrap();
    let table = engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: "t".to_owned(),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    ty: ColumnType::Bytes,
                    nullable: false,
                }],
            },
        )
        .unwrap();
    let index = engine
        .create_index(
            txn,
            &IndexDef {
                name: "t_k".to_owned(),
                table,
                columns: vec!["k".to_owned()],
                key_exprs: Vec::new(),
                predicate: None,
                include: Vec::new(),
                kind: IndexKind::BTree,
                unique,
            },
        )
        .unwrap();
    engine.commit(txn).unwrap();
    let f = Fixture {
        engine,
        table,
        index,
    };
    let txn = f.engine.begin(RC).unwrap();
    for k in keys {
        f.insert(txn, k, 0).unwrap();
    }
    f.engine.commit(txn).unwrap();
    f
}

impl Fixture {
    fn insert(&self, txn: TxnId, k: u64, tag: u8) -> nusadb_core::Result<Tid> {
        let tid = self.engine.insert(txn, self.table, &row(k, tag))?;
        self.engine.index_insert(txn, self.index, &key(k), tid)?;
        Ok(tid)
    }

    /// Change the row at `tid` to key `k` (an update that moves its index entry).
    fn move_to(&self, txn: TxnId, tid: Tid, k: u64) -> nusadb_core::Result<()> {
        let tid = self.engine.update(txn, self.table, tid, &row(k, 1))?;
        self.engine.index_insert(txn, self.index, &key(k), tid)
    }
}

const fn is_conflict<T: std::fmt::Debug>(r: &nusadb_core::Result<T>) -> bool {
    matches!(r, Err(Error::SerializationConflict { .. }))
}

#[test]
fn a_full_scan_sees_a_committed_insert_under_an_uncommitted_update() {
    // A row a concurrent transaction inserted and committed, then a third one updated and has not
    // committed: the committed insert below the in-flight version is still a phantom.
    let f = fixture(false, 1..=10);
    let x = f.engine.begin(SER).unwrap();
    let mut scan = f.engine.scan(x, f.table).unwrap();
    while scan.try_next().unwrap().is_some() {}
    drop(scan);
    f.insert(x, 1000, 1).unwrap();
    let y = f.engine.begin(SER).unwrap();
    let tid = f.insert(y, 50, 1).unwrap();
    f.engine.commit(y).unwrap();
    let z = f.engine.begin(RC).unwrap();
    f.move_to(z, tid, 51).unwrap();
    assert!(is_conflict(&f.engine.commit(x)));
    f.engine.rollback(z).unwrap();
}
