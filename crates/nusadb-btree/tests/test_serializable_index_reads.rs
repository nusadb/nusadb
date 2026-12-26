//! `SERIALIZABLE` over reads through an index. An index scan records the key range it covered,
//! so a concurrent transaction that commits a write into that range (a new key, a key moved in or
//! out, a changed or deleted row the scan returned) is a read-write antidependency, exactly as
//! for a full table scan. A key outside every range read does not conflict, and nothing changes
//! under `READ COMMITTED` or `REPEATABLE READ`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over scripted histories"
)]

use std::ops::Bound;

use nusadb_btree::BtreeEngine;
use nusadb_core::engine::{ColumnDef, IndexDef, IndexKind, ScanDirection, TableDef};
use nusadb_core::{ColumnType, Error, IndexId, IsolationLevel, StorageEngine, TableId, Tid, TxnId};

const SER: IsolationLevel = IsolationLevel::Serializable;
const RR: IsolationLevel = IsolationLevel::RepeatableRead;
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

    /// The `(tid, key)` of every row the scan returns.
    fn read(
        &self,
        txn: TxnId,
        lo: Bound<u64>,
        hi: Bound<u64>,
        direction: ScanDirection,
        limit: Option<usize>,
    ) -> Vec<(Tid, u64)> {
        let bound = |b: Bound<u64>| match b {
            Bound::Included(k) => Bound::Included(key(k)),
            Bound::Excluded(k) => Bound::Excluded(key(k)),
            Bound::Unbounded => Bound::Unbounded,
        };
        let mut scan = self
            .engine
            .index_scan_directed_limited(txn, self.index, bound(lo), bound(hi), direction, limit)
            .unwrap();
        let mut out = Vec::new();
        while let Some((tid, tuple)) = scan.try_next().unwrap() {
            out.push((tid, u64::from_le_bytes(tuple[..8].try_into().unwrap())));
        }
        out
    }

    fn point(&self, txn: TxnId, k: u64) -> Vec<(Tid, u64)> {
        self.read(
            txn,
            Bound::Included(k),
            Bound::Included(k),
            ScanDirection::Forward,
            None,
        )
    }

    fn range(&self, txn: TxnId, lo: u64, hi: u64) -> Vec<(Tid, u64)> {
        self.read(
            txn,
            Bound::Included(lo),
            Bound::Included(hi),
            ScanDirection::Forward,
            None,
        )
    }
}

const fn is_conflict<T: std::fmt::Debug>(r: &nusadb_core::Result<T>) -> bool {
    matches!(r, Err(Error::SerializationConflict { .. }))
}

/// Run a two-transaction history at `level`: both begin, `x_read` then `y_read`, `x_write` then
/// `y_write`, then `x` commits and `y` commits. Returns whether both committed.
fn both_commit(
    f: &Fixture,
    level: IsolationLevel,
    x_read: impl FnOnce(&Fixture, TxnId),
    y_read: impl FnOnce(&Fixture, TxnId),
    x_write: impl FnOnce(&Fixture, TxnId) -> nusadb_core::Result<()>,
    y_write: impl FnOnce(&Fixture, TxnId) -> nusadb_core::Result<()>,
) -> bool {
    let x = f.engine.begin(level).unwrap();
    let y = f.engine.begin(level).unwrap();
    x_read(f, x);
    y_read(f, y);
    let xw = x_write(f, x);
    let yw = y_write(f, y);
    assert!(
        !is_conflict(&xw) && !is_conflict(&yw),
        "the writes are disjoint: no write-write conflict ({xw:?}, {yw:?})"
    );
    xw.unwrap();
    yw.unwrap();
    let xc = f.engine.commit(x);
    let yc = f.engine.commit(y);
    for r in [&xc, &yc] {
        assert!(r.is_ok() || is_conflict(r), "{r:?}");
    }
    xc.is_ok() && yc.is_ok()
}

/// The write skew `x` reads key `a`, `y` reads key `b`, `x` inserts `b`, `y` inserts `a`.
fn insert_skew(f: &Fixture, level: IsolationLevel, a: u64, b: u64) -> bool {
    both_commit(
        f,
        level,
        |f, t| {
            f.point(t, a);
        },
        |f, t| {
            f.point(t, b);
        },
        |f, t| f.insert(t, b, 1).map(drop),
        |f, t| f.insert(t, a, 1).map(drop),
    )
}

#[test]
fn a_point_lookup_that_found_rows_conflicts_with_an_insert_under_its_key() {
    let f = fixture(false, 1..=100);
    assert!(
        !insert_skew(&f, SER, 10, 20),
        "SERIALIZABLE let a write skew over two indexed point lookups commit"
    );
}

#[test]
fn an_empty_point_lookup_conflicts_with_an_insert_of_the_key_it_looked_for() {
    let f = fixture(false, 1..=100);
    assert!(
        !insert_skew(&f, SER, 777, 888),
        "SERIALIZABLE let a write skew over two empty index lookups commit"
    );
}

#[test]
fn a_primary_key_lookup_conflicts_with_an_insert_of_the_key_it_looked_for() {
    let f = fixture(true, 1..=100);
    assert!(
        !insert_skew(&f, SER, 777, 888),
        "SERIALIZABLE let a write skew over two unique-key lookups commit"
    );
}

#[test]
fn a_range_read_conflicts_with_an_insert_inside_the_range() {
    let f = fixture(false, (1..=100).map(|k| k * 10));
    assert!(!both_commit(
        &f,
        SER,
        |f, t| assert_eq!(f.range(t, 100, 200).len(), 11),
        |f, t| assert_eq!(f.range(t, 300, 400).len(), 11),
        |f, t| f.insert(t, 355, 1).map(drop),
        |f, t| f.insert(t, 155, 1).map(drop),
    ));
}

#[test]
fn an_ordered_limit_read_conflicts_with_an_insert_before_where_it_stopped() {
    let f = fixture(false, (10..=100).map(|k| k * 10));
    // `x` reads the lowest key (100), `y` the highest (1000); each then inserts a key that would
    // have changed what the other's `LIMIT 1` returned.
    assert!(!both_commit(
        &f,
        SER,
        |f, t| {
            let got = f.read(
                t,
                Bound::Unbounded,
                Bound::Unbounded,
                ScanDirection::Forward,
                Some(1),
            );
            assert_eq!(got.iter().map(|r| r.1).collect::<Vec<_>>(), vec![100]);
        },
        |f, t| {
            let got = f.read(
                t,
                Bound::Unbounded,
                Bound::Unbounded,
                ScanDirection::Backward,
                Some(1),
            );
            assert_eq!(got.iter().map(|r| r.1).collect::<Vec<_>>(), vec![1000]);
        },
        |f, t| f.insert(t, 5000, 1).map(drop),
        |f, t| f.insert(t, 5, 1).map(drop),
    ));
}

#[test]
fn an_ordered_limit_read_does_not_conflict_with_an_insert_past_where_it_stopped() {
    let f = fixture(false, (10..=100).map(|k| k * 10));
    let x = f.engine.begin(SER).unwrap();
    let got = f.read(
        x,
        Bound::Unbounded,
        Bound::Unbounded,
        ScanDirection::Forward,
        Some(1),
    );
    assert_eq!(got.len(), 1);
    f.insert(x, 1, 1).unwrap();
    // A concurrent insert of a key above the one the `LIMIT` stopped at commits first.
    let y = f.engine.begin(SER).unwrap();
    f.insert(y, 555, 1).unwrap();
    f.engine.commit(y).unwrap();
    f.engine
        .commit(x)
        .expect("a key past where the LIMIT stopped was never read");
}

#[test]
fn lookups_of_many_keys_conflict_with_an_insert_under_any_of_them() {
    // The shape of an IN list, `= ANY (...)`, or the inner side of a join: one lookup per key.
    let f = fixture(false, 1..=100);
    assert!(!both_commit(
        &f,
        SER,
        |f, t| {
            for k in [700, 701, 702] {
                f.point(t, k);
            }
        },
        |f, t| {
            for k in [800, 801, 802] {
                f.point(t, k);
            }
        },
        |f, t| f.insert(t, 801, 1).map(drop),
        |f, t| f.insert(t, 702, 1).map(drop),
    ));
}

#[test]
fn doctors_on_call_through_an_index_cannot_both_go_on_call() {
    // Each doctor checks through the index that nobody is on call (key 1 = on call, 0 = off),
    // then puts themselves on call: an update that moves their key into the range the other read.
    let f = fixture(false, []);
    let setup = f.engine.begin(RC).unwrap();
    let alice = f.insert(setup, 0, b'a').unwrap();
    let bob = f.insert(setup, 0, b'b').unwrap();
    f.engine.commit(setup).unwrap();
    assert!(!both_commit(
        &f,
        SER,
        |f, t| assert!(f.point(t, 1).is_empty()),
        |f, t| assert!(f.point(t, 1).is_empty()),
        |f, t| f.move_to(t, alice, 1),
        |f, t| f.move_to(t, bob, 1),
    ));
    let check = f.engine.begin(RC).unwrap();
    assert_eq!(
        f.point(check, 1).len(),
        1,
        "exactly one doctor went on call"
    );
    f.engine.commit(check).unwrap();
}

#[test]
fn moving_a_read_row_out_of_the_range_conflicts() {
    let f = fixture(false, 1..=100);
    let x = f.engine.begin(SER).unwrap();
    let got = f.range(x, 10, 20);
    assert_eq!(got.len(), 11);
    f.insert(x, 1000, 1).unwrap();
    let y = f.engine.begin(SER).unwrap();
    f.move_to(y, got[0].0, 5000).unwrap();
    f.engine.commit(y).unwrap();
    assert!(is_conflict(&f.engine.commit(x)));
}

#[test]
fn deleting_a_read_row_conflicts() {
    let f = fixture(false, 1..=100);
    let x = f.engine.begin(SER).unwrap();
    let got = f.point(x, 50);
    assert_eq!(got.len(), 1);
    f.insert(x, 1000, 1).unwrap();
    let y = f.engine.begin(SER).unwrap();
    f.engine.delete(y, f.table, got[0].0).unwrap();
    f.engine.commit(y).unwrap();
    assert!(is_conflict(&f.engine.commit(x)));
}

/// Three transactions in a ring: each looks up one key through the index and inserts the key the
/// next one looked up. No serial order gives every lookup its empty answer, so under
/// `SERIALIZABLE` they cannot all commit, whatever order they commit in; under `REPEATABLE READ`
/// they all do.
fn ring_commits(level: IsolationLevel, order: [usize; 3]) -> usize {
    let f = fixture(false, 1..=10);
    let keys = [100, 200, 300];
    let txns: Vec<TxnId> = (0..3).map(|_| f.engine.begin(level).unwrap()).collect();
    for (i, &t) in txns.iter().enumerate() {
        assert!(f.point(t, keys[i]).is_empty());
    }
    for (i, &t) in txns.iter().enumerate() {
        f.insert(t, keys[(i + 1) % 3], 1).unwrap();
    }
    order
        .iter()
        .filter(|&&i| {
            let r = f.engine.commit(txns[i]);
            assert!(r.is_ok() || is_conflict(&r), "{r:?}");
            r.is_ok()
        })
        .count()
}

#[test]
fn a_three_transaction_ring_cannot_all_commit() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        assert!(ring_commits(SER, order) < 3, "{order:?}");
        assert_eq!(ring_commits(RR, order), 3, "{order:?}");
    }
}

/// Insert a row for each of `keys` and their index entries as one batch, which the engine applies
/// in runs, releasing the index latch between them.
fn insert_batch(f: &Fixture, txn: TxnId, keys: impl IntoIterator<Item = u64>) {
    let entries = keys
        .into_iter()
        .map(|k| (key(k), f.engine.insert(txn, f.table, &row(k, 2)).unwrap()))
        .collect();
    f.engine.index_insert_batch(txn, f.index, entries).unwrap();
}

/// A batch of index entries large enough to go in several runs, committed into a range a
/// `SERIALIZABLE` transaction read, conflicts; the same batch outside the range does not.
#[test]
fn a_batch_of_index_entries_in_a_read_range_conflicts() {
    for (batch, conflicts) in [(1001..=2000, true), (5001..=6000, false)] {
        let f = fixture(false, 1..=10);
        let reader = f.engine.begin(SER).unwrap();
        assert!(f.range(reader, 1000, 3000).is_empty());
        let writer = f.engine.begin(RC).unwrap();
        insert_batch(&f, writer, batch.clone());
        f.engine.commit(writer).unwrap();
        f.insert(reader, 900_000, 1).unwrap();
        let r = f.engine.commit(reader);
        assert_eq!(is_conflict(&r), conflicts, "{batch:?}: {r:?}");
        assert!(r.is_ok() || conflicts, "{r:?}");
    }
}

/// Commit-time range walks run while another transaction keeps applying batches of entries into
/// the range in runs. Before each reader commits, a third transaction commits one insert into the
/// table, so the table's write version moves and the reader's commit walks its range: an insert
/// inside the range must fail the reader, one outside it must not, and the uncommitted entries the
/// walk meets on the way are no conflict either way.
#[test]
fn range_walks_run_alongside_an_uncommitted_index_batch() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let f = fixture(false, 1..=10);
    let writer = f.engine.begin(RC).unwrap();
    let stop = AtomicBool::new(false);
    let batches = AtomicUsize::new(0);
    let mut overlapped = 0;
    // Outcomes are judged after the batch thread has stopped, so a wrong one fails the test
    // instead of leaving the thread running.
    let mut wrong = Vec::new();
    std::thread::scope(|scope| {
        let batch = scope.spawn(|| {
            let mut n = 0_u64;
            while !stop.load(Ordering::Relaxed) {
                insert_batch(&f, writer, (0..500).map(|j| 1000 + (n * 500 + j) % 8000));
                n += 1;
                batches.fetch_add(1, Ordering::Relaxed);
            }
        });
        for i in 0..200_u64 {
            let reader = f.engine.begin(SER).unwrap();
            let _ = f.range(reader, 1000, 9000);
            let inside = i % 2 == 1;
            let other = f.engine.begin(RC).unwrap();
            f.insert(other, if inside { 9000 } else { 800_000 + i }, 3)
                .unwrap();
            f.engine.commit(other).unwrap();
            f.insert(reader, 900_000 + i, 1).unwrap();
            let before = batches.load(Ordering::Relaxed);
            let r = f.engine.commit(reader);
            if batches.load(Ordering::Relaxed) > before {
                overlapped += 1;
            }
            if (inside && !is_conflict(&r)) || (!inside && r.is_err()) {
                wrong.push(format!("reader {i} (insert inside: {inside}): {r:?}"));
            }
        }
        stop.store(true, Ordering::Relaxed);
        batch.join().unwrap();
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(
        overlapped > 0,
        "no reader committed while a batch was being applied"
    );
    f.engine.commit(writer).unwrap();
}

#[test]
fn disjoint_keys_in_the_same_index_commit() {
    let f = fixture(false, 1..=100);
    assert!(
        both_commit(
            &f,
            SER,
            |f, t| {
                f.point(t, 777);
                f.range(t, 10, 20);
            },
            |f, t| {
                f.point(t, 888);
                f.range(t, 30, 40);
            },
            |f, t| f.insert(t, 555, 1).map(drop),
            |f, t| f.insert(t, 666, 1).map(drop),
        ),
        "keys outside every range read must not conflict"
    );
}

#[test]
fn read_committed_and_repeatable_read_are_unchanged() {
    for level in [RC, RR] {
        let f = fixture(false, 1..=100);
        assert!(insert_skew(&f, level, 10, 20), "{level:?}");
        let f = fixture(false, 1..=100);
        assert!(insert_skew(&f, level, 777, 888), "{level:?}");
    }
}

#[test]
fn many_lookups_fall_back_to_the_whole_table() {
    // Past the per-table cap the ranges give way to one record of the whole table: coarser, so a
    // key nobody looked up now conflicts, but the memory a long run of lookups holds is bounded.
    let f = fixture(false, 1..=10);
    let x = f.engine.begin(SER).unwrap();
    for k in 100_000..105_000 {
        f.point(x, k);
    }
    f.insert(x, 1, 1).unwrap();
    let y = f.engine.begin(SER).unwrap();
    f.insert(y, 50, 1).unwrap();
    f.engine.commit(y).unwrap();
    assert!(is_conflict(&f.engine.commit(x)));

    // Below the cap the same unrelated insert does not conflict.
    let x = f.engine.begin(SER).unwrap();
    for k in 100_000..101_000 {
        f.point(x, k);
    }
    f.insert(x, 2, 1).unwrap();
    let y = f.engine.begin(SER).unwrap();
    f.insert(y, 60, 1).unwrap();
    f.engine.commit(y).unwrap();
    f.engine.commit(x).unwrap();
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

/// A second table, `y`, next to the fixture's.
fn other_table(f: &Fixture) -> TableId {
    let txn = f.engine.begin(RC).unwrap();
    let y = f
        .engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: "y".to_owned(),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    ty: ColumnType::Bytes,
                    nullable: false,
                }],
            },
        )
        .unwrap();
    f.engine.commit(txn).unwrap();
    y
}

/// How the first transaction reads the fixture's table.
#[derive(Clone, Copy, Debug)]
enum ReadBy {
    FullScan,
    Index,
}

/// `x` reads table `t` and writes `y`; `emptier` reads `y` in full and then empties `t`, either by
/// dropping and recreating it (the way `TRUNCATE` empties a table) or by deleting its rows. It
/// commits, or with `emptier_commits = false` is still open, when `x` commits. Returns `x`'s outcome.
fn empty_after_read(
    read_by: ReadBy,
    drop_it: bool,
    emptier_commits: bool,
) -> nusadb_core::Result<()> {
    let f = fixture(false, 1..=10);
    let other = other_table(&f);
    let x = f.engine.begin(SER).unwrap();
    match read_by {
        ReadBy::FullScan => {
            let mut scan = f.engine.scan(x, f.table).unwrap();
            while scan.try_next().unwrap().is_some() {}
        },
        ReadBy::Index => assert_eq!(f.range(x, 1, 10).len(), 10),
    }
    f.engine.insert(x, other, &row(1, 1)).unwrap();
    let emptier = f.engine.begin(SER).unwrap();
    let mut scan = f.engine.scan(emptier, other).unwrap();
    while scan.try_next().unwrap().is_some() {}
    drop(scan);
    if drop_it {
        f.engine.drop_table(emptier, f.table).unwrap();
        f.engine
            .create_table(
                emptier,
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
    } else {
        for (tid, _) in f.range(emptier, 1, 10) {
            f.engine.delete(emptier, f.table, tid).unwrap();
        }
    }
    if emptier_commits {
        f.engine.commit(emptier).unwrap();
    }
    let r = f.engine.commit(x);
    if !emptier_commits {
        assert!(
            is_conflict(&f.engine.commit(emptier)),
            "it read y, which x wrote"
        );
    }
    r
}

#[test]
fn a_table_dropped_after_it_was_read_conflicts_like_deleted_rows() {
    for read_by in [ReadBy::FullScan, ReadBy::Index] {
        for drop_it in [false, true] {
            let r = empty_after_read(read_by, drop_it, true);
            assert!(is_conflict(&r), "{read_by:?} drop={drop_it}: {r:?}");
        }
        // A drop still in flight when the reader commits is not a conflict yet; the dropper
        // then fails on what it read.
        let r = empty_after_read(read_by, true, false);
        assert!(r.is_ok(), "{read_by:?} in flight: {r:?}");
        // A transaction that reads a table and then empties it itself commits.
        let f = fixture(false, 1..=10);
        let other = other_table(&f);
        let x = f.engine.begin(SER).unwrap();
        read_all(&f, x, f.table, f.index, read_by);
        f.engine.drop_table(x, f.table).unwrap();
        create_plain(&f, x, "t");
        f.engine.insert(x, other, &row(1, 1)).unwrap();
        f.engine.commit(x).unwrap();
    }
}

/// Create table `name` with one `Bytes` column in `txn`.
fn create_plain(f: &Fixture, txn: TxnId, name: &str) -> TableId {
    f.engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: name.to_owned(),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    ty: ColumnType::Bytes,
                    nullable: false,
                }],
            },
        )
        .unwrap()
}

/// Create table `name` with one `Bytes` column in `txn`, and an index on it.
fn create_named(f: &Fixture, txn: TxnId, name: &str) -> (TableId, IndexId) {
    let table = create_plain(f, txn, name);
    let index = f
        .engine
        .create_index(
            txn,
            &IndexDef {
                name: format!("{name}_k"),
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
    (table, index)
}

/// Read `table` the way `read_by` says, through `index` for an index read.
fn read_all(f: &Fixture, txn: TxnId, table: TableId, index: IndexId, read_by: ReadBy) {
    let mut scan = match read_by {
        ReadBy::FullScan => f.engine.scan(txn, table).unwrap(),
        ReadBy::Index => f
            .engine
            .index_scan_directed_limited(
                txn,
                index,
                Bound::Unbounded,
                Bound::Unbounded,
                ScanDirection::Forward,
                None,
            )
            .unwrap(),
    };
    while scan.try_next().unwrap().is_some() {}
}

/// A table this transaction created and read, then lost again to a savepoint rollback (nested or
/// not) or dropped itself, is no conflict: nobody else could see it, let alone drop it.
#[test]
fn tables_this_transaction_created_and_lost_again_are_not_conflicts() {
    for read_by in [ReadBy::FullScan, ReadBy::Index] {
        let f = fixture(false, 1..=10);
        let x = f.engine.begin(SER).unwrap();
        f.engine.savepoint(x, "a").unwrap();
        let (tmp, tmp_k) = create_named(&f, x, "tmp");
        f.engine.insert(x, tmp, &row(1, 1)).unwrap();
        read_all(&f, x, tmp, tmp_k, read_by);
        f.engine.rollback_to(x, "a").unwrap();
        f.insert(x, 100, 1).unwrap();
        assert!(f.engine.commit(x).is_ok(), "{read_by:?} rolled back");

        let x = f.engine.begin(SER).unwrap();
        f.engine.savepoint(x, "outer").unwrap();
        let (one, one_k) = create_named(&f, x, "one");
        read_all(&f, x, one, one_k, read_by);
        f.engine.savepoint(x, "inner").unwrap();
        let (two, two_k) = create_named(&f, x, "two");
        read_all(&f, x, two, two_k, read_by);
        f.engine.rollback_to(x, "inner").unwrap();
        f.engine.rollback_to(x, "outer").unwrap();
        f.insert(x, 101, 1).unwrap();
        assert!(f.engine.commit(x).is_ok(), "{read_by:?} nested");

        let x = f.engine.begin(SER).unwrap();
        f.engine.savepoint(x, "a").unwrap();
        let (gone, gone_k) = create_named(&f, x, "gone");
        read_all(&f, x, gone, gone_k, read_by);
        f.engine.release_savepoint(x, "a").unwrap();
        f.engine.drop_table(x, gone).unwrap();
        f.insert(x, 102, 1).unwrap();
        assert!(
            f.engine.commit(x).is_ok(),
            "{read_by:?} released and dropped"
        );
    }
}

/// A drop this transaction rolled back to a savepoint is not its own any more: when another
/// transaction then drops the table it read and commits first, that is a conflict.
#[test]
fn a_drop_rolled_back_to_a_savepoint_does_not_hide_a_later_one() {
    for read_by in [ReadBy::FullScan, ReadBy::Index] {
        let f = fixture(false, 1..=10);
        let other = other_table(&f);
        let x = f.engine.begin(SER).unwrap();
        read_all(&f, x, f.table, f.index, read_by);
        f.engine.savepoint(x, "a").unwrap();
        f.engine.drop_table(x, f.table).unwrap();
        f.engine.rollback_to(x, "a").unwrap();
        let dropper = f.engine.begin(RC).unwrap();
        f.engine.drop_table(dropper, f.table).unwrap();
        f.engine.commit(dropper).unwrap();
        f.engine.insert(x, other, &row(1, 1)).unwrap();
        let r = f.engine.commit(x);
        assert!(is_conflict(&r), "{read_by:?}: {r:?}");
    }
}

#[test]
fn a_prepared_reader_is_checked_at_prepare_and_keeps_no_read_set_after() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engine.wal");
    let engine = BtreeEngine::open(&path).unwrap();
    let f = {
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
                    unique: false,
                },
            )
            .unwrap();
        engine.commit(txn).unwrap();
        Fixture {
            engine,
            table,
            index,
        }
    };

    // A reader whose range a concurrent insert committed into is refused at PREPARE.
    let x = f.engine.begin(SER).unwrap();
    assert!(f.point(x, 7).is_empty());
    f.insert(x, 100, 1).unwrap();
    let y = f.engine.begin(SER).unwrap();
    f.insert(y, 7, 1).unwrap();
    f.engine.commit(y).unwrap();
    let refused = f.engine.prepare_transaction(x, "x", "alice", "db");
    assert!(is_conflict(&refused), "{refused:?}");

    // A reader that prepares first has passed its check; a later insert into its range does not
    // reach it, before or after a restart.
    let x = f.engine.begin(SER).unwrap();
    assert!(f.point(x, 8).is_empty());
    f.insert(x, 101, 1).unwrap();
    f.engine
        .prepare_transaction(x, "x2", "alice", "db")
        .unwrap();
    let y = f.engine.begin(SER).unwrap();
    f.insert(y, 8, 1).unwrap();
    f.engine.commit(y).unwrap();
    let Fixture { engine, .. } = f;
    drop(engine);
    let engine = BtreeEngine::open(&path).unwrap();
    engine.commit_prepared("x2", None).unwrap();
}
