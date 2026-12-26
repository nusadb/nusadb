//! What recording index reads under `SERIALIZABLE` costs (ignored; run manually in release).
//!
//! 1. Read-heavy: reader threads run `SERIALIZABLE` transactions of point lookups and one short
//!    range through an index, while one writer keeps inserting into the same table, so every
//!    reader's commit runs the read check. Reports reader transactions per second.
//! 2. Contention: threads run `SERIALIZABLE` transactions that look up a few random keys and
//!    insert one random key from the same key space. Reports the share that fail with `40001`.
//!
//! `cargo test -p nusadb-btree --release --test bench_serializable_index_reads -- --ignored --nocapture`

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "manual perf probe, not a CI gate"
)]

use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nusadb_btree::BtreeEngine;
use nusadb_core::engine::{ColumnDef, IndexDef, IndexKind, TableDef};
use nusadb_core::{ColumnType, Error, IndexId, IsolationLevel, StorageEngine, TableId};

const ROWS: u64 = 100_000;
const READERS: usize = 4;
const RUN: Duration = Duration::from_secs(5);

const fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 16
}

fn tuple(key: u64) -> Vec<u8> {
    let mut t = key.to_le_bytes().to_vec();
    t.extend_from_slice(&(key ^ 0x5555).to_le_bytes());
    t
}

fn setup(rows: u64) -> (Arc<BtreeEngine>, TableId, IndexId) {
    let engine = Arc::new(BtreeEngine::new());
    let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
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
                unique: false,
            },
        )
        .unwrap();
    for k in 0..rows {
        let tid = engine.insert(txn, table, &tuple(k)).unwrap();
        engine
            .index_insert(txn, index, &k.to_be_bytes(), tid)
            .unwrap();
    }
    engine.commit(txn).unwrap();
    (engine, table, index)
}

fn drain(engine: &BtreeEngine, txn: nusadb_core::TxnId, index: IndexId, lo: u64, hi: u64) -> usize {
    let mut scan = engine
        .index_scan(
            txn,
            index,
            Bound::Included(lo.to_be_bytes().to_vec()),
            Bound::Included(hi.to_be_bytes().to_vec()),
        )
        .unwrap();
    let mut n = 0;
    while scan.try_next().unwrap().is_some() {
        n += 1;
    }
    n
}

#[test]
#[ignore = "manual perf probe: run with --release -- --ignored --nocapture"]
fn read_heavy_serializable_throughput() {
    for with_writer in [false, true] {
        let (engine, table, index) = setup(ROWS);
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicU64::new(0));
        let conflicts = Arc::new(AtomicU64::new(0));
        let writer = with_writer.then(|| {
            let (engine, stop) = (Arc::clone(&engine), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut k = ROWS * 10;
                while !stop.load(Ordering::Relaxed) {
                    let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
                    let tid = engine.insert(txn, table, &tuple(k)).unwrap();
                    engine
                        .index_insert(txn, index, &k.to_be_bytes(), tid)
                        .unwrap();
                    engine.commit(txn).unwrap();
                    k += 1;
                }
            })
        });
        let start = Instant::now();
        let readers: Vec<_> = (0..READERS)
            .map(|r| {
                let (engine, stop, done, conflicts) = (
                    Arc::clone(&engine),
                    Arc::clone(&stop),
                    Arc::clone(&done),
                    Arc::clone(&conflicts),
                );
                std::thread::spawn(move || {
                    let mut seed = 0x9E37_79B9 ^ r as u64;
                    while !stop.load(Ordering::Relaxed) {
                        let txn = engine.begin(IsolationLevel::Serializable).unwrap();
                        for _ in 0..20 {
                            let k = lcg(&mut seed) % ROWS;
                            drain(&engine, txn, index, k, k);
                        }
                        let lo = lcg(&mut seed) % (ROWS - 50);
                        drain(&engine, txn, index, lo, lo + 49);
                        match engine.commit(txn) {
                            Ok(()) => {},
                            Err(Error::SerializationConflict { .. }) => {
                                conflicts.fetch_add(1, Ordering::Relaxed);
                            },
                            Err(e) => panic!("{e:?}"),
                        }
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        std::thread::sleep(RUN);
        stop.store(true, Ordering::Relaxed);
        for h in readers {
            h.join().unwrap();
        }
        if let Some(h) = writer {
            h.join().unwrap();
        }
        let secs = start.elapsed().as_secs_f64();
        let n = done.load(Ordering::Relaxed);
        println!(
            "read-heavy writer={with_writer}: {:.0} reader txn/s ({n} txns, {} conflicts) over {secs:.1}s",
            n as f64 / secs,
            conflicts.load(Ordering::Relaxed)
        );
    }
}

#[test]
#[ignore = "manual perf probe: run with --release -- --ignored --nocapture"]
fn contention_conflict_rate() {
    for space in [1_000u64, 100_000] {
        let (engine, table, index) = setup(space);
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicU64::new(0));
        let conflicts = Arc::new(AtomicU64::new(0));
        let start = Instant::now();
        let workers: Vec<_> = (0..READERS)
            .map(|r| {
                let (engine, stop, done, conflicts) = (
                    Arc::clone(&engine),
                    Arc::clone(&stop),
                    Arc::clone(&done),
                    Arc::clone(&conflicts),
                );
                std::thread::spawn(move || {
                    let mut seed = 0x51_7CC1 ^ r as u64;
                    while !stop.load(Ordering::Relaxed) {
                        let txn = engine.begin(IsolationLevel::Serializable).unwrap();
                        for _ in 0..5 {
                            let k = lcg(&mut seed) % space;
                            drain(&engine, txn, index, k, k);
                        }
                        let k = lcg(&mut seed) % space;
                        let written = engine
                            .insert(txn, table, &tuple(k))
                            .and_then(|tid| engine.index_insert(txn, index, &k.to_be_bytes(), tid));
                        let outcome = match written {
                            Ok(()) => engine.commit(txn),
                            Err(e) => {
                                let _ = engine.rollback(txn);
                                Err(e)
                            },
                        };
                        match outcome {
                            Ok(()) => {},
                            Err(Error::SerializationConflict { .. }) => {
                                conflicts.fetch_add(1, Ordering::Relaxed);
                            },
                            Err(e) => panic!("{e:?}"),
                        }
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        std::thread::sleep(RUN);
        stop.store(true, Ordering::Relaxed);
        for h in workers {
            h.join().unwrap();
        }
        let secs = start.elapsed().as_secs_f64();
        let n = done.load(Ordering::Relaxed);
        let c = conflicts.load(Ordering::Relaxed);
        println!(
            "contention keys={space}: {:.0} txn/s, {c} of {n} failed with 40001 ({:.3}%)",
            n as f64 / secs,
            c as f64 * 100.0 / n.max(1) as f64
        );
    }
}
