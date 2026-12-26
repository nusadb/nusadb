//! Index entries are inserted in runs: one hold of the index latch, one transaction-lock round
//! trip for the run's undo entries and one log-lock round trip for its log records. The observable
//! behaviour must be the per-entry path's: the same index contents, the same uniqueness outcome,
//! the same prefix left for rollback when an entry fails part way, the same recovery from the log,
//! and the same answers under concurrent writers and readers.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic"
)]

use std::collections::BTreeSet;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nusadb_btree::BtreeEngine;
use nusadb_core::engine::{ColumnDef, IndexDef, IndexKind, TableDef, Tid};
use nusadb_core::{ColumnType, IndexId, IsolationLevel, StorageEngine, TableId, TxnId};

const RC: IsolationLevel = IsolationLevel::ReadCommitted;

/// More entries than one run holds, so a batch spans several runs.
const ROWS: u32 = 1300;

fn table_def(name: &str) -> TableDef {
    TableDef {
        schema: "public".to_owned(),
        name: name.to_owned(),
        columns: vec![ColumnDef {
            name: "v".to_owned(),
            ty: ColumnType::Bytes,
            nullable: false,
        }],
    }
}

fn index_def(name: &str, table: TableId, unique: bool) -> IndexDef {
    IndexDef {
        name: name.to_owned(),
        table,
        columns: vec!["v".to_owned()],
        key_exprs: Vec::new(),
        predicate: None,
        include: Vec::new(),
        kind: IndexKind::BTree,
        unique,
    }
}

/// The index key of row `n`: big-endian so key order is numeric order, scrambled so a batch in row
/// order is not already sorted.
fn key(n: u32) -> Vec<u8> {
    n.wrapping_mul(2_654_435_761).to_be_bytes().to_vec()
}

/// Every `(key, row)` the index resolves for a fresh reader, in index order.
fn index_rows(engine: &BtreeEngine, index: IndexId) -> Vec<(u64, Vec<u8>)> {
    let txn = engine.begin(RC).unwrap();
    let mut scan = engine
        .index_scan(txn, index, Bound::Unbounded, Bound::Unbounded)
        .unwrap();
    let mut out = Vec::new();
    while let Some((tid, tuple)) = scan.try_next().unwrap() {
        out.push((tid.page.0, tuple.to_vec()));
    }
    drop(scan);
    engine.commit(txn).unwrap();
    out
}

fn insert_rows(engine: &BtreeEngine, txn: TxnId, table: TableId, from: u32, to: u32) -> Vec<Tid> {
    let rows: Vec<Vec<u8>> = (from..to).map(key).collect();
    engine.insert_batch(txn, table, &rows).unwrap()
}

struct Setup {
    table: TableId,
    single: IndexId,
    batched: IndexId,
    unique: IndexId,
}

fn setup(engine: &BtreeEngine) -> Setup {
    let txn = engine.begin(RC).unwrap();
    let table = engine.create_table(txn, &table_def("t")).unwrap();
    let single = engine
        .create_index(txn, &index_def("single", table, false))
        .unwrap();
    let batched = engine
        .create_index(txn, &index_def("batched", table, false))
        .unwrap();
    let unique = engine
        .create_index(txn, &index_def("unique", table, true))
        .unwrap();
    engine.commit(txn).unwrap();
    Setup {
        table,
        single,
        batched,
        unique,
    }
}

/// A batch spanning several runs builds the index the per-entry path builds, on a plain and on a
/// unique index, and both come back the same after a restart that replays the log and after one
/// that loads a checkpoint.
#[test]
fn a_batch_of_several_runs_matches_single_inserts_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let s;
    let want;
    {
        let engine = BtreeEngine::open(&wal).unwrap();
        s = setup(&engine);
        let txn = engine.begin(RC).unwrap();
        let tids = insert_rows(&engine, txn, s.table, 0, ROWS);
        let mut entries = Vec::new();
        for (n, tid) in (0..ROWS).zip(&tids) {
            engine.index_insert(txn, s.single, &key(n), *tid).unwrap();
            entries.push((key(n), *tid));
        }
        engine
            .index_insert_batch(txn, s.batched, entries.clone())
            .unwrap();
        engine.index_insert_batch(txn, s.unique, entries).unwrap();
        engine.commit(txn).unwrap();
        want = index_rows(&engine, s.single);
        assert_eq!(want.len(), ROWS as usize);
        assert_eq!(index_rows(&engine, s.batched), want);
        assert_eq!(index_rows(&engine, s.unique), want);
    }
    let engine = BtreeEngine::open(&wal).unwrap();
    for index in [s.single, s.batched, s.unique] {
        assert_eq!(index_rows(&engine, index), want, "after replaying the log");
    }
    engine.checkpoint().unwrap();
    drop(engine);
    let engine = BtreeEngine::open(&wal).unwrap();
    for index in [s.single, s.batched, s.unique] {
        assert_eq!(
            index_rows(&engine, index),
            want,
            "after loading the checkpoint"
        );
    }
}

/// A duplicate key part way through a batch, in a later run than the first, fails the batch with
/// the unique error and leaves the entries before it in the transaction: they read back inside it,
/// a rollback to a savepoint taken before the batch removes them, and what commits replays the
/// same after a restart.
#[test]
fn a_duplicate_part_way_leaves_the_earlier_entries_for_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let s;
    let committed;
    {
        let engine = BtreeEngine::open(&wal).unwrap();
        s = setup(&engine);
        let txn = engine.begin(RC).unwrap();
        let first = insert_rows(&engine, txn, s.table, 0, 10);
        let early: Vec<(Vec<u8>, Tid)> = (0..10).map(key).zip(first).collect();
        engine.index_insert_batch(txn, s.unique, early).unwrap();
        engine.savepoint(txn, "sp").unwrap();

        let tids = insert_rows(&engine, txn, s.table, 10, 10 + ROWS);
        let mut entries: Vec<(Vec<u8>, Tid)> = (10..10 + ROWS).map(key).zip(tids).collect();
        // Sorted, the batch is applied in key order; the duplicate repeats the key that sorts at
        // about two thirds of the batch, well past the first run.
        let mut sorted: Vec<Vec<u8>> = entries.iter().map(|(k, _)| k.clone()).collect();
        sorted.sort();
        let dup_key = sorted[sorted.len() * 2 / 3].clone();
        // The second row carries the same bytes, so whichever of the pair goes in first, the index
        // resolves the key to a row holding it.
        let extra = engine.insert(txn, s.table, &dup_key).unwrap();
        entries.push((dup_key.clone(), extra));
        let err = engine
            .index_insert_batch(txn, s.unique, entries)
            .expect_err("a duplicate key in the batch");
        assert!(err.to_string().contains("unique index unique"), "{err}");

        // Every entry that sorts before the duplicate went in, plus its first occurrence.
        let inside: BTreeSet<Vec<u8>> = {
            let mut scan = engine
                .index_scan(txn, s.unique, Bound::Unbounded, Bound::Unbounded)
                .unwrap();
            let mut keys = BTreeSet::new();
            while let Some((_, tuple)) = scan.try_next().unwrap() {
                keys.insert(tuple.to_vec());
            }
            keys
        };
        let expected: BTreeSet<Vec<u8>> = (0..10)
            .map(key)
            .chain(sorted.iter().take_while(|k| **k <= dup_key).cloned())
            .collect();
        assert_eq!(
            inside, expected,
            "the entries before the duplicate are applied"
        );

        engine.rollback_to(txn, "sp").unwrap();
        engine.commit(txn).unwrap();
        committed = index_rows(&engine, s.unique);
        assert_eq!(
            committed.len(),
            10,
            "only the entries before the savepoint stay"
        );
    }
    let engine = BtreeEngine::open(&wal).unwrap();
    assert_eq!(
        index_rows(&engine, s.unique),
        committed,
        "after replaying the log"
    );
}

fn history(path: &Path) -> (Setup, Vec<usize>) {
    let engine = BtreeEngine::open(path).unwrap();
    let s = setup(&engine);
    let mut committed = vec![0];
    let mut total = 0;
    for round in 0..12_u32 {
        let txn = engine.begin(RC).unwrap();
        let from = round * 400;
        let tids = insert_rows(&engine, txn, s.table, from, from + 400);
        let entries: Vec<(Vec<u8>, Tid)> = (from..from + 400).map(key).zip(tids).collect();
        engine
            .index_insert_batch(txn, s.batched, entries.clone())
            .unwrap();
        engine.index_insert_batch(txn, s.unique, entries).unwrap();
        if round % 4 == 3 {
            engine.rollback(txn).unwrap();
        } else {
            engine.commit(txn).unwrap();
            total += 400;
            committed.push(total);
        }
    }
    (s, committed)
}

/// Recovery from every prefix of the log: each prefix shows whole committed transactions only,
/// and the indexes always hold exactly one entry per visible row.
#[test]
fn recovery_from_any_log_prefix_keeps_indexes_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.wal");
    let (s, committed) = history(&path);
    let wal = std::fs::read(&path).unwrap();
    let stride = (wal.len() / 40).max(1);
    let mut cuts: Vec<usize> = (0..wal.len()).step_by(stride).collect();
    cuts.push(wal.len());
    for cut in cuts {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.wal");
        std::fs::write(&path, &wal[..cut]).unwrap();
        let engine = BtreeEngine::open(&path).unwrap();
        if engine.lookup_index("unique").unwrap().is_none() {
            continue;
        }
        let txn = engine.begin(RC).unwrap();
        let mut scan = engine.scan(txn, s.table).unwrap();
        let mut rows = 0;
        while scan.try_next().unwrap().is_some() {
            rows += 1;
        }
        drop(scan);
        engine.commit(txn).unwrap();
        assert!(
            committed.contains(&rows),
            "cut {cut}: {rows} rows is no committed prefix"
        );
        assert_eq!(
            index_rows(&engine, s.batched).len(),
            rows,
            "cut {cut}: plain index"
        );
        assert_eq!(
            index_rows(&engine, s.unique).len(),
            rows,
            "cut {cut}: unique index"
        );
    }
}

/// Writers batching into one index concurrently while readers scan it: a reader sees whole
/// transactions only, every entry resolves to its own row, and nothing is lost.
#[test]
fn concurrent_batches_into_one_index() {
    let engine = Arc::new(BtreeEngine::new());
    let s = setup(&engine);
    let done = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..6_u32)
        .map(|w| {
            let engine = Arc::clone(&engine);
            std::thread::spawn(move || {
                for round in 0..10_u32 {
                    let from = w * 100_000 + round * 300;
                    let txn = engine.begin(RC).unwrap();
                    let tids = insert_rows(&engine, txn, s.table, from, from + 300);
                    let entries: Vec<(Vec<u8>, Tid)> =
                        (from..from + 300).map(key).zip(tids).collect();
                    engine
                        .index_insert_batch(txn, s.batched, entries.clone())
                        .unwrap();
                    engine.index_insert_batch(txn, s.unique, entries).unwrap();
                    engine.commit(txn).unwrap();
                }
            })
        })
        .collect();
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let engine = Arc::clone(&engine);
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    for index in [s.batched, s.unique] {
                        let rows = index_rows(&engine, index);
                        assert_eq!(rows.len() % 300, 0, "a reader saw part of a transaction");
                        assert!(
                            rows.windows(2).all(|w| w[0].1 < w[1].1),
                            "index order, each key once"
                        );
                    }
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    done.store(true, Ordering::SeqCst);
    for r in readers {
        r.join().unwrap();
    }
    for index in [s.batched, s.unique] {
        assert_eq!(index_rows(&engine, index).len(), 6 * 10 * 300);
    }
}
