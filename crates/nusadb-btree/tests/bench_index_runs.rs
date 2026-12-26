//! Index insert throughput probe (ignored; run manually in release): what the engine-wide
//! transaction and log locks cost a bulk index load, alone and with concurrent writers.
//!
//! Each writer owns a table with one index, so the per-index latch never serializes writers; what
//! they share is the transaction lock and the log lock every index entry records its undo entry
//! and its log record under. The probe times `index_insert_batch` alone (rows are inserted before
//! the clock starts) on a durable engine, with one writer and with eight.
//!
//! `cargo test -p nusadb-btree --release --test bench_index_runs -- --ignored --nocapture`

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "manual perf probe, not a CI gate"
)]

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use nusadb_btree::BtreeEngine;
use nusadb_core::engine::{ColumnDef, IndexDef, IndexKind, TableDef, Tid};
use nusadb_core::{ColumnType, IsolationLevel, StorageEngine};

const RC: IsolationLevel = IsolationLevel::ReadCommitted;
const ENTRIES_PER_WRITER: u32 = 200_000;
const BATCH: u32 = 10_000;

fn key(n: u32) -> Vec<u8> {
    let mut k = n.wrapping_mul(2_654_435_761).to_be_bytes().to_vec();
    k.extend_from_slice(&n.to_be_bytes());
    k
}

/// Time `writers` threads each loading `ENTRIES_PER_WRITER` index entries in batches.
fn run(writers: u32) -> Duration {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(BtreeEngine::open(dir.path().join("btree.wal")).unwrap());
    let barrier = Arc::new(Barrier::new(writers as usize));
    #[expect(
        clippy::needless_collect,
        reason = "every writer is spawned before any is joined, or they would run one by one"
    )]
    let handles: Vec<_> = (0..writers)
        .map(|w| {
            let engine = Arc::clone(&engine);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let txn = engine.begin(RC).unwrap();
                let table = engine
                    .create_table(
                        txn,
                        &TableDef {
                            schema: "public".to_owned(),
                            name: format!("t{w}"),
                            columns: vec![ColumnDef {
                                name: "v".to_owned(),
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
                            name: format!("i{w}"),
                            table,
                            columns: vec!["v".to_owned()],
                            key_exprs: Vec::new(),
                            predicate: None,
                            include: Vec::new(),
                            kind: IndexKind::BTree,
                            unique: false,
                        },
                    )
                    .unwrap();
                engine.commit(txn).unwrap();
                let txn = engine.begin(RC).unwrap();
                let rows: Vec<Vec<u8>> = (0..ENTRIES_PER_WRITER).map(key).collect();
                let tids: Vec<Tid> = engine.insert_batch(txn, table, &rows).unwrap();
                barrier.wait();
                let start = Instant::now();
                for (chunk, tids) in rows.chunks(BATCH as usize).zip(tids.chunks(BATCH as usize)) {
                    let entries: Vec<(Vec<u8>, Tid)> =
                        chunk.iter().cloned().zip(tids.iter().copied()).collect();
                    engine.index_insert_batch(txn, index, entries).unwrap();
                }
                let took = start.elapsed();
                engine.commit(txn).unwrap();
                took
            })
        })
        .collect();
    handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .max()
        .unwrap()
}

#[test]
#[ignore = "manual perf probe, run with --release -- --ignored --nocapture"]
fn index_insert_batch_throughput() {
    for writers in [1_u32, 8] {
        let mut best = Duration::MAX;
        for _ in 0..3 {
            best = best.min(run(writers));
        }
        let entries = f64::from(writers * ENTRIES_PER_WRITER);
        println!(
            "writers {writers}: {:.0} index entries/s ({best:?} for {entries} entries, best of 3)",
            entries / best.as_secs_f64()
        );
    }
}
