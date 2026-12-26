//! A table leaf takes a new row in place: the entries after it shift right and the entry is written
//! into the gap, and the leaf is decoded and rebuilt only when it splits.
//!
//! The leaf format does not change, so the in-place insert must leave exactly the bytes the full
//! rewrite of earlier releases leaves. That rewrite is kept here as the reference writer, and every
//! test that changes a leaf checks both writers agree byte for byte, in both directions: a page the
//! new insert wrote is the page the earlier writer would have written (so an earlier release reads
//! it), and the new insert continues a page the earlier writer produced (so pages already on disk
//! keep working). The tree tests run over the simulation page store, with injected write failures
//! for the paths a failed page write takes; the engine tests cover rollback, crash recovery from
//! every prefix of the log, a restart after a checkpoint, and concurrent writers with readers.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use nusadb_btree::BtreeEngine;
use nusadb_btree::node::{self, Entry};
use nusadb_btree::tree::ClusteredTree;
use nusadb_core::engine::{ColumnDef, TableDef};
use nusadb_core::{
    ColumnType, IsolationLevel, PAGE_SIZE, PageId, PageStore, Result, Rng, StorageEngine, TableId,
};
use nusadb_sim::{FaultRates, FaultingStorage, SimRng, SimStorage};

type Page = [u8; PAGE_SIZE];

const RC: IsolationLevel = IsolationLevel::ReadCommitted;

// --- the two leaf writers -----------------------------------------------------------------------

/// The leaf insert of earlier releases, kept as the reference: decode every entry, insert the new
/// one, check the list fits a scratch copy, then rewrite the whole leaf. `None` for a duplicate key,
/// `Some(false)` when the entry does not fit (the page is left as it was).
fn earlier_release_insert(
    page: &mut Page,
    key: u64,
    stored: &[u8],
    overflow: bool,
) -> Option<bool> {
    let mut entries = node::leaf_entries(page);
    let Err(at) = entries.binary_search_by_key(&key, |e| e.key) else {
        return None;
    };
    entries.insert(
        at,
        Entry {
            key,
            stored: stored.to_vec(),
            overflow,
        },
    );
    let mut probe = *page;
    if !node::write_leaf_entries(&mut probe, &entries) {
        return Some(false);
    }
    assert!(node::write_leaf_entries(page, &entries));
    Some(true)
}

/// The in-place insert, with the same answers as [`earlier_release_insert`].
fn in_place_insert(page: &mut Page, key: u64, stored: &[u8], overflow: bool) -> Option<bool> {
    let slot = node::leaf_insert_point(page, key)?;
    Some(node::leaf_insert_at(page, slot, key, stored, overflow))
}

/// A leaf with header fields that are not the defaults, so a writer that touched them would show.
fn fresh_leaf(rng: &mut SimRng) -> Page {
    let mut page = [0u8; PAGE_SIZE];
    node::init_leaf(&mut page);
    if rng.next_u64().is_multiple_of(2) {
        node::set_right_link(&mut page, Some(PageId(rng.next_u64() % 1000)));
        node::set_high_key(&mut page, 1_000_000 + rng.next_u64() % 1000);
    }
    page
}

/// A stored value of `len` bytes that does not repeat.
fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = SimRng::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    (0..len).map(|_| (rng.next_u64() & 0xff) as u8).collect()
}

/// Where a key lands among the keys a leaf already holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Position {
    Start,
    Middle,
    End,
}

fn position(model: &BTreeMap<u64, (Vec<u8>, bool)>, key: u64) -> Position {
    match (model.keys().next(), model.keys().next_back()) {
        (Some(&first), _) if key < first => Position::Start,
        (_, Some(&last)) if key < last => Position::Middle,
        _ => Position::End,
    }
}

fn decoded(page: &Page) -> BTreeMap<u64, (Vec<u8>, bool)> {
    node::leaf_entries(page)
        .into_iter()
        .map(|e| (e.key, (e.stored, e.overflow)))
        .collect()
}

// --- leaf level ---------------------------------------------------------------------------------

/// Seeded workloads of inserts at random positions with random sizes, inline values and overflow
/// stubs, run against three copies of one leaf: one changed only by the in-place insert, one only
/// by the earlier writer, and one by a writer picked at random per insert. After every insert all
/// three are byte-identical and say the same thing about duplicates and fullness, and the leaf
/// decodes to the model. Starts, middles and ends are all exercised, and every leaf ends full.
#[test]
fn in_place_leaf_insert_writes_the_bytes_of_the_earlier_full_rewrite() {
    let mut positions = BTreeSet::new();
    for seed in 1..=300_u64 {
        let mut rng = SimRng::new(seed);
        let start = fresh_leaf(&mut rng);
        let (mut new, mut old, mut mixed) = (start, start, start);
        let mut model: BTreeMap<u64, (Vec<u8>, bool)> = BTreeMap::new();
        let mut refusals = 0;
        let mut step = 0_u64;
        while refusals < 4 {
            step += 1;
            let key = rng.next_u64() % 5000;
            let overflow = rng.next_u64().is_multiple_of(9);
            let len = if overflow {
                node::OVERFLOW_STUB
            } else {
                match rng.next_u64() % 10 {
                    0 => 0,
                    1 => usize::try_from(rng.next_u64() % 3000).unwrap(),
                    _ => usize::try_from(rng.next_u64() % 400).unwrap(),
                }
            };
            let stored = bytes(seed * 100_000 + step, len);
            let a = in_place_insert(&mut new, key, &stored, overflow);
            let b = earlier_release_insert(&mut old, key, &stored, overflow);
            let c = if rng.next_u64().is_multiple_of(2) {
                in_place_insert(&mut mixed, key, &stored, overflow)
            } else {
                earlier_release_insert(&mut mixed, key, &stored, overflow)
            };
            assert_eq!(
                a, b,
                "seed {seed} step {step}: the writers disagree on key {key}"
            );
            assert_eq!(a, c, "seed {seed} step {step}: the mixed page disagrees");
            assert!(
                new == old,
                "seed {seed} step {step}: bytes differ from the earlier writer"
            );
            assert!(
                new == mixed,
                "seed {seed} step {step}: bytes differ on the mixed page"
            );
            match a {
                Some(true) => {
                    positions.insert(position(&model, key));
                    model.insert(key, (stored, overflow));
                },
                Some(false) => refusals += 1,
                None => assert!(model.contains_key(&key)),
            }
        }
        assert_eq!(
            decoded(&new),
            model,
            "seed {seed}: leaf does not decode to the model"
        );
        for (key, (stored, overflow)) in &model {
            assert_eq!(
                node::leaf_find(&new, *key),
                Some((stored.as_slice(), *overflow)),
                "seed {seed}: key {key}"
            );
        }
    }
    assert_eq!(
        positions,
        BTreeSet::from([Position::Start, Position::Middle, Position::End]),
        "every position was exercised"
    );
}

/// Inserts at the start, the middle and the end of a leaf land in key order, and each one is the
/// page the earlier writer produces.
#[test]
fn inserts_at_the_start_middle_and_end_of_a_leaf() {
    let mut rng = SimRng::new(7);
    let mut page = fresh_leaf(&mut rng);
    let mut reference = page;
    for (key, len) in [
        (50, 30),
        (10, 5),
        (30, 0),
        (90, 120),
        (20, 7),
        (70, 64),
        (95, 1),
    ] {
        let stored = bytes(key, len);
        assert_eq!(in_place_insert(&mut page, key, &stored, false), Some(true));
        assert_eq!(
            earlier_release_insert(&mut reference, key, &stored, false),
            Some(true)
        );
        assert!(page == reference, "key {key}: bytes differ");
    }
    let keys: Vec<u64> = node::leaf_entries(&page).iter().map(|e| e.key).collect();
    assert_eq!(keys, vec![10, 20, 30, 50, 70, 90, 95]);
    assert_eq!(
        in_place_insert(&mut page, 30, b"x", false),
        None,
        "a duplicate is refused"
    );
    assert!(
        page == reference,
        "a refused duplicate leaves the page alone"
    );
}

/// A leaf whose entries add up to exactly its capacity takes the last one in place, then refuses
/// even the smallest entry and stays as it was; the earlier writer agrees at every step.
#[test]
fn a_leaf_that_exactly_fills_then_refuses() {
    let mut rng = SimRng::new(11);
    let mut page = fresh_leaf(&mut rng);
    let mut reference = page;
    // Seven entries of 1,010 bytes (1,000 bytes plus the 10-byte entry header) and one that takes
    // the rest of the leaf.
    let header = node::leaf_entry_size(&[]);
    let last = node::LEAF_CAPACITY - 7 * (1000 + header) - header;
    let mut sizes = vec![1000; 7];
    sizes.push(last);
    for (i, len) in sizes.iter().enumerate() {
        let key = (i as u64 + 1) * 10;
        let stored = bytes(key, *len);
        assert_eq!(in_place_insert(&mut page, key, &stored, false), Some(true));
        assert_eq!(
            earlier_release_insert(&mut reference, key, &stored, false),
            Some(true)
        );
        assert!(page == reference);
    }
    let used: usize = node::leaf_entries(&page)
        .iter()
        .map(|e| node::leaf_entry_size(&e.stored))
        .sum();
    assert_eq!(used, node::LEAF_CAPACITY, "the leaf is exactly full");
    let before = page;
    assert_eq!(in_place_insert(&mut page, 5, &[], false), Some(false));
    assert_eq!(
        earlier_release_insert(&mut reference, 5, &[], false),
        Some(false)
    );
    assert!(page == before, "a refused insert leaves the page untouched");
    assert!(page == reference);
}

// --- tree level, over the simulation page store -------------------------------------------------

/// A page store over [`FaultingStorage`] that can also refuse writes to one chosen page, for the
/// path a failed leaf write takes.
struct FailOnePage {
    inner: FaultingStorage,
    fail: AtomicU64,
    armed: AtomicBool,
}

impl FailOnePage {
    fn new(rates: FaultRates, seed: u64) -> Self {
        Self {
            inner: FaultingStorage::new(SimStorage::new(), rates, seed),
            fail: AtomicU64::new(u64::MAX),
            armed: AtomicBool::new(false),
        }
    }

    fn fail_writes_to(&self, page: Option<PageId>) {
        self.fail
            .store(page.map_or(u64::MAX, |p| p.0), Ordering::SeqCst);
        self.armed.store(page.is_some(), Ordering::SeqCst);
    }

    fn pages(&self) -> usize {
        self.inner.inner().len()
    }
}

impl PageStore for FailOnePage {
    fn read_page(&self, id: PageId) -> Result<Page> {
        self.inner.read_page(id)
    }

    fn write_page(&self, id: PageId, page: &Page) -> Result<()> {
        if self.armed.load(Ordering::SeqCst) && self.fail.load(Ordering::SeqCst) == id.0 {
            return Err(nusadb_core::Error::Io(std::io::Error::other(
                "refused write",
            )));
        }
        self.inner.write_page(id, page)
    }

    fn allocate_page(&self) -> Result<PageId> {
        self.inner.allocate_page()
    }

    fn deallocate_page(&self, id: PageId) -> Result<()> {
        self.inner.deallocate_page(id)
    }

    fn fsync(&self) -> Result<()> {
        self.inner.fsync()
    }
}

fn check_tree(tree: &ClusteredTree<'_>, model: &BTreeMap<u64, Vec<u8>>, context: &str) {
    let scanned = tree.scan().unwrap();
    let keys: Vec<u64> = scanned.iter().map(|(k, _)| *k).collect();
    assert_eq!(
        keys,
        model.keys().copied().collect::<Vec<_>>(),
        "{context}: scan keys"
    );
    for (key, value) in scanned {
        assert_eq!(model.get(&key), Some(&value), "{context}: value of {key}");
    }
    for (key, value) in model {
        assert_eq!(
            tree.get(*key).unwrap().as_ref(),
            Some(value),
            "{context}: get {key}"
        );
    }
}

/// Seeded random-order inserts, inline and chained, into a tree over the simulation store: leaves
/// fill, split and grow interior levels, every key reads back by scan and by point lookup, and a
/// duplicate is refused without writing anything.
#[test]
fn random_order_inserts_split_and_read_back() {
    for seed in 1..=6_u64 {
        let store = FailOnePage::new(FaultRates::default(), seed);
        let mut tree = ClusteredTree::create(&store).unwrap();
        let mut rng = SimRng::new(seed);
        let mut model = BTreeMap::new();
        for step in 0..3000_u64 {
            let key = rng.next_u64() % 1_000_000;
            if model.contains_key(&key) {
                let pages = store.pages();
                assert!(
                    tree.insert(key, b"dup").is_err(),
                    "a duplicate row id is refused"
                );
                assert_eq!(
                    store.pages(),
                    pages,
                    "a refused duplicate allocates nothing"
                );
                continue;
            }
            let len = match rng.next_u64() % 50 {
                0 => node::MAX_TUPLE + 1 + usize::try_from(rng.next_u64() % 20_000).unwrap(),
                1 => node::MAX_TUPLE,
                _ => 24 + usize::try_from(rng.next_u64() % 600).unwrap(),
            };
            let value = bytes(seed * 1_000_000 + step, len);
            tree.insert(key, &value).unwrap();
            model.insert(key, value);
        }
        assert!(tree.root() != PageId(0), "seed {seed}: the root split");
        check_tree(&tree, &model, &format!("seed {seed}"));
    }
}

/// A root leaf filled exactly by in-place inserts takes no more: the next row splits it, the tree
/// grows a root over two leaves, and every row reads back.
#[test]
fn a_full_leaf_splits_on_the_next_insert() {
    let store = FailOnePage::new(FaultRates::default(), 1);
    let mut tree = ClusteredTree::create(&store).unwrap();
    let first_root = tree.root();
    let header = node::leaf_entry_size(&[]);
    let mut model = BTreeMap::new();
    for key in 1..=7_u64 {
        let value = bytes(key, 1000);
        tree.insert(key, &value).unwrap();
        model.insert(key, value);
    }
    let value = bytes(8, node::LEAF_CAPACITY - 7 * (1000 + header) - header);
    tree.insert(8, &value).unwrap();
    model.insert(8, value);
    assert_eq!(
        tree.root(),
        first_root,
        "an exactly full leaf has not split"
    );
    assert!(node::is_leaf(&store.read_page(first_root).unwrap()));
    check_tree(&tree, &model, "full leaf");

    tree.insert(9, &[]).unwrap();
    model.insert(9, Vec::new());
    assert_ne!(tree.root(), first_root, "the next insert split the leaf");
    let root = store.read_page(tree.root()).unwrap();
    assert!(!node::is_leaf(&root), "the new root is an interior node");
    check_tree(&tree, &model, "after the split");
}

/// A leaf write that fails leaves nothing behind: an inline row is simply absent, and a chained
/// row's chain pages are handed back because no stub ever referenced them.
#[test]
fn a_failed_leaf_write_leaves_nothing_behind() {
    let store = FailOnePage::new(FaultRates::default(), 1);
    let mut tree = ClusteredTree::create(&store).unwrap();
    tree.insert(1, &bytes(1, 100)).unwrap();
    let leaf = tree.root();
    let before = store.read_page(leaf).unwrap();
    let pages = store.pages();

    store.fail_writes_to(Some(leaf));
    assert!(tree.insert(2, &bytes(2, 100)).is_err());
    assert!(tree.insert(3, &bytes(3, 3 * node::MAX_TUPLE)).is_err());
    store.fail_writes_to(None);

    assert!(
        store.read_page(leaf).unwrap() == before,
        "the leaf is as it was"
    );
    assert_eq!(
        store.pages(),
        pages,
        "the chain of the failed row was freed"
    );
    let mut model = BTreeMap::from([(1, bytes(1, 100))]);
    check_tree(&tree, &model, "after the failed writes");
    let chained = bytes(3, 3 * node::MAX_TUPLE);
    tree.insert(3, &chained).unwrap();
    model.insert(3, chained);
    check_tree(&tree, &model, "after a retry");
}

/// Deterministic simulation: random inserts while the store refuses a seeded share of writes.
/// Every insert that succeeded reads back exactly; one that failed is either absent or complete,
/// never torn; the scan stays sorted without duplicates.
#[test]
fn inserts_under_injected_write_failures_never_tear_a_row() {
    for seed in 1..=8_u64 {
        let rates = FaultRates {
            write_fail: 0.02,
            ..FaultRates::default()
        };
        let store = FailOnePage::new(rates, seed);
        let Ok(mut tree) = ClusteredTree::create(&store) else {
            continue;
        };
        let mut rng = SimRng::new(seed ^ 0xABCD);
        let mut acked = BTreeMap::new();
        let mut failed = BTreeMap::new();
        for step in 0..1500_u64 {
            let key = rng.next_u64() % 100_000;
            if acked.contains_key(&key) || failed.contains_key(&key) {
                continue;
            }
            let len = if rng.next_u64().is_multiple_of(40) {
                node::MAX_TUPLE + 100
            } else {
                24 + usize::try_from(rng.next_u64() % 500).unwrap()
            };
            let value = bytes(seed * 1_000_000 + step, len);
            match tree.insert(key, &value) {
                Ok(()) => {
                    acked.insert(key, value);
                },
                Err(_) => {
                    failed.insert(key, value);
                },
            }
        }
        assert!(!failed.is_empty(), "seed {seed}: no write was refused");
        for (key, value) in &acked {
            assert_eq!(
                tree.get(*key).unwrap().as_ref(),
                Some(value),
                "seed {seed}: key {key}"
            );
        }
        for (key, value) in &failed {
            if let Some(found) = tree.get(*key).unwrap() {
                assert_eq!(&found, value, "seed {seed}: failed key {key} is torn");
            }
        }
        let keys: Vec<u64> = tree.scan().unwrap().into_iter().map(|(k, _)| k).collect();
        assert!(
            keys.windows(2).all(|w| w[0] < w[1]),
            "seed {seed}: scan sorted, no dups"
        );
    }
}

// --- engine level -------------------------------------------------------------------------------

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

fn create(engine: &BtreeEngine, name: &str) -> TableId {
    let txn = engine.begin(RC).unwrap();
    let table = engine.create_table(txn, &table_def(name)).unwrap();
    engine.commit(txn).unwrap();
    table
}

fn rows(engine: &BtreeEngine, table: TableId) -> BTreeSet<Vec<u8>> {
    let Ok(txn) = engine.begin(RC) else {
        return BTreeSet::new();
    };
    let mut out = BTreeSet::new();
    if let Ok(mut scan) = engine.scan(txn, table) {
        while let Some((_, tuple)) = scan.try_next().unwrap() {
            out.insert(tuple.to_vec());
        }
    }
    engine.commit(txn).unwrap();
    out
}

/// Rows of mixed sizes, chained ones among them, inserted one by one and in batches, then rolled
/// back whole and to a savepoint: the leaves the inserts filled and split give back exactly the
/// rows that were there before, and the table keeps taking rows afterwards.
#[test]
fn rollback_undoes_in_place_inserts_and_splits() {
    let engine = BtreeEngine::new();
    let table = create(&engine, "t");
    let txn = engine.begin(RC).unwrap();
    let kept: Vec<Vec<u8>> = (0..50).map(|i| bytes(i, 120)).collect();
    engine.insert_batch(txn, table, &kept).unwrap();
    engine.commit(txn).unwrap();
    let want: BTreeSet<Vec<u8>> = kept.iter().cloned().collect();

    let txn = engine.begin(RC).unwrap();
    for i in 0..400_u64 {
        let len = if i % 97 == 0 {
            20_000
        } else {
            30 + (i as usize * 13) % 700
        };
        engine.insert(txn, table, &bytes(1000 + i, len)).unwrap();
    }
    let batch: Vec<Vec<u8>> = (0..2000).map(|i| bytes(5000 + i, 200)).collect();
    engine.insert_batch(txn, table, &batch).unwrap();
    engine.rollback(txn).unwrap();
    assert_eq!(
        rows(&engine, table),
        want,
        "rollback restored the committed rows"
    );

    let txn = engine.begin(RC).unwrap();
    let before: Vec<Vec<u8>> = (0..300).map(|i| bytes(9000 + i, 250)).collect();
    engine.insert_batch(txn, table, &before).unwrap();
    engine.savepoint(txn, "sp").unwrap();
    let after: Vec<Vec<u8>> = (0..900).map(|i| bytes(20_000 + i, 250)).collect();
    engine.insert_batch(txn, table, &after).unwrap();
    engine.rollback_to(txn, "sp").unwrap();
    engine.commit(txn).unwrap();
    let mut want = want;
    want.extend(before);
    assert_eq!(
        rows(&engine, table),
        want,
        "rollback to the savepoint kept the earlier rows"
    );
    engine.purge().unwrap();
    assert_eq!(rows(&engine, table), want, "purge changed nothing visible");
}

/// Crash recovery from every prefix of the log: a seeded history of committed and rolled-back
/// transactions inserting rows of mixed sizes (chained ones among them) into leaves that fill and
/// split. Each prefix recovers to exactly some prefix of the committed history, and the full log to
/// all of it.
#[test]
fn recovery_from_any_log_prefix_matches_a_committed_prefix() {
    for seed in 1..=3_u64 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.wal");
        let mut rng = SimRng::new(seed);
        let mut live = BTreeSet::new();
        let mut snapshots = vec![live.clone()];
        {
            let engine = BtreeEngine::open(&path).unwrap();
            let table = create(&engine, "t");
            for txn_no in 0..30_u64 {
                let txn = engine.begin(RC).unwrap();
                let n = 1 + rng.next_u64() % 40;
                let fresh: Vec<Vec<u8>> = (0..n)
                    .map(|i| {
                        let len = if rng.next_u64().is_multiple_of(60) {
                            9000
                        } else {
                            40 + (rng.next_u64() % 500) as usize
                        };
                        bytes(seed * 1_000_000 + txn_no * 1000 + i, len)
                    })
                    .collect();
                if rng.next_u64().is_multiple_of(2) {
                    engine.insert_batch(txn, table, &fresh).unwrap();
                } else {
                    for row in &fresh {
                        engine.insert(txn, table, row).unwrap();
                    }
                }
                if rng.next_u64().is_multiple_of(5) {
                    engine.rollback(txn).unwrap();
                } else {
                    engine.commit(txn).unwrap();
                    live.extend(fresh);
                    snapshots.push(live.clone());
                }
            }
        }
        let wal = std::fs::read(&path).unwrap();
        let stride = (wal.len() / 48).max(1);
        let mut cuts: Vec<usize> = (0..wal.len()).step_by(stride).collect();
        cuts.push(wal.len());
        let mut previous = 0;
        for cut in cuts {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.wal");
            std::fs::write(&path, &wal[..cut]).unwrap();
            let engine = BtreeEngine::open(&path).unwrap();
            let state = match engine.lookup_table("t").unwrap() {
                Some(t) => rows(&engine, t.id),
                None => BTreeSet::new(),
            };
            let index = (previous..snapshots.len())
                .find(|&i| snapshots[i] == state)
                .unwrap_or_else(|| panic!("seed {seed} cut {cut}: no committed prefix matches"));
            previous = index;
            if cut == wal.len() {
                assert_eq!(
                    index,
                    snapshots.len() - 1,
                    "seed {seed}: the full log lost commits"
                );
            }
        }
    }
}

/// Rows inserted before a checkpoint come back from its page segments, rows after it from the log,
/// across a restart without a clean shutdown and a second checkpoint over the recovered pages.
#[test]
fn a_restart_after_a_checkpoint_reads_the_in_place_pages() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let mut want = BTreeSet::new();
    let table;
    {
        let engine = BtreeEngine::open(&wal).unwrap();
        table = create(&engine, "t");
        let txn = engine.begin(RC).unwrap();
        let first: Vec<Vec<u8>> = (0..3000).map(|i| bytes(i, 200)).collect();
        engine.insert_batch(txn, table, &first).unwrap();
        engine.commit(txn).unwrap();
        want.extend(first);
        engine.checkpoint().unwrap();
        let txn = engine.begin(RC).unwrap();
        let second: Vec<Vec<u8>> = (0..2000).map(|i| bytes(100_000 + i, 300)).collect();
        engine.insert_batch(txn, table, &second).unwrap();
        engine.commit(txn).unwrap();
        want.extend(second);
    }
    let engine = BtreeEngine::open(&wal).unwrap();
    assert_eq!(
        rows(&engine, table),
        want,
        "recovered from the image and the log"
    );
    engine.checkpoint().unwrap();
    drop(engine);
    let engine = BtreeEngine::open(&wal).unwrap();
    assert_eq!(
        rows(&engine, table),
        want,
        "recovered from the second image"
    );
}

/// Concurrent writers into one table and into their own tables while readers scan: every reader
/// sees whole rows only, the counts never go backwards, and at the end every row is there once.
#[test]
fn concurrent_writers_and_readers_see_whole_rows() {
    let engine = Arc::new(BtreeEngine::new());
    let shared = create(&engine, "shared");
    let own: Vec<TableId> = (0..4)
        .map(|i| create(&engine, &format!("own{i}")))
        .collect();
    let done = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..4_u64)
        .map(|w| {
            let engine = Arc::clone(&engine);
            let own = own[w as usize];
            std::thread::spawn(move || {
                for round in 0..40_u64 {
                    let rows: Vec<Vec<u8>> = (0..50_u64)
                        .map(|i| {
                            let seed = w * 1_000_000 + round * 1000 + i;
                            let len = if i == 7 {
                                10_000
                            } else {
                                24 + (seed % 400) as usize
                            };
                            let mut row = bytes(seed, len);
                            row[..8].copy_from_slice(&seed.to_le_bytes());
                            row
                        })
                        .collect();
                    let txn = engine.begin(RC).unwrap();
                    if round % 2 == 0 {
                        engine.insert_batch(txn, shared, &rows).unwrap();
                    } else {
                        for row in &rows {
                            engine.insert(txn, shared, row).unwrap();
                        }
                    }
                    engine.insert_batch(txn, own, &rows).unwrap();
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
                let mut last = 0;
                while !done.load(Ordering::SeqCst) {
                    let seen = rows(&engine, shared);
                    assert!(seen.len() >= last, "the visible row count went backwards");
                    assert_eq!(seen.len() % 50, 0, "a reader saw part of a transaction");
                    for row in &seen {
                        let seed = u64::from_le_bytes(row[..8].try_into().unwrap());
                        let len = if seed % 1000 == 7 {
                            10_000
                        } else {
                            24 + (seed % 400) as usize
                        };
                        let mut want = bytes(seed, len);
                        want[..8].copy_from_slice(&seed.to_le_bytes());
                        assert_eq!(row, &want, "a reader saw a torn row");
                    }
                    last = seen.len();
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
    assert_eq!(rows(&engine, shared).len(), 4 * 40 * 50);
    for table in own {
        assert_eq!(rows(&engine, table).len(), 40 * 50);
    }
}
