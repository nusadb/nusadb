//! Sort-based spilling GROUP BY: a grouped aggregate with spill-to-disk enabled must
//! return the same rows as the in-memory group-by, whether the input fits the budget or overflows
//! into sorted runs that are merged and folded group-by-group.
//!
//! The compared aggregates are order-INSENSITIVE (SUM/COUNT/AVG/MIN/MAX), so the result is identical
//! regardless of within-group row order. (For an order-sensitive aggregate like `ARRAY_AGG` without
//! an explicit `ORDER BY`, SQL leaves the order unspecified, and the sort-based path may legitimately
//! differ from the hash-based path — so those are not part of the oracle.)
//!
//! `spill_config` is process-wide, so this lives in its own test binary, its tests run one at a time
//! ([`SERIAL`]), and each resets the config to `None` before returning.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::{
    Catalog, Error, ExecutionResult, IndexInfo, Row, Session, SpillConfig, analyze, parse, plan,
    set_spill_config,
};

/// The tests of this binary set the process-wide spill configuration, so they run one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Cat<'a>(&'a dyn StorageEngine);
impl Catalog for Cat<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        self.0.lookup_table(name).map_err(Into::into)
    }
    fn list_indexes(&self, _: &str) -> Result<Vec<IndexInfo>, Error> {
        Ok(Vec::new())
    }
}

fn exec(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> ExecutionResult {
    let logical = analyze(parse(sql).unwrap(), &Cat(engine)).unwrap();
    session.execute(plan(logical)).unwrap()
}

/// Result rows as a multiset (group order is unspecified, so sort before comparing).
fn rows(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> Vec<Row> {
    let ExecutionResult::Rows { mut rows, .. } = exec(engine, session, sql) else {
        panic!("expected rows from: {sql}");
    };
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

#[test]
fn spilling_group_by_matches_in_memory_then_resets() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);

    exec(
        engine,
        &mut session,
        "CREATE TABLE t (grp INT, v INT, pad TEXT)",
    );
    // ~30 distinct groups (incl. a NULL group every 11th), each with several rows; `pad` widens rows
    // so a 64-byte budget forces many sorted runs that must be merged and folded.
    for i in 0..300 {
        let grp = if i % 11 == 0 {
            "NULL".to_owned()
        } else {
            (i % 30).to_string()
        };
        exec(
            engine,
            &mut session,
            &format!("INSERT INTO t VALUES ({grp}, {}, 'pad-{i}')", i * 3),
        );
    }

    let dir = std::env::temp_dir();
    let sql = "SELECT grp, COUNT(*), SUM(v), MIN(v), MAX(v), AVG(v) FROM t GROUP BY grp";

    set_spill_config(None);
    let baseline = rows(engine, &mut session, sql);
    assert!(
        baseline.len() >= 30,
        "expected ~31 groups, got {}",
        baseline.len()
    );

    // Build fits a generous budget → in-memory sort fast path inside the sort-based group-by.
    set_spill_config(Some(SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 8 * 1024 * 1024,
    }));
    assert_eq!(
        rows(engine, &mut session, sql),
        baseline,
        "spilling group-by (fits budget) must match in-memory"
    );

    // Tiny budget → sorted runs spilled and merged, folded group-by-group.
    set_spill_config(Some(SpillConfig {
        dir,
        threshold_bytes: 64,
    }));
    assert_eq!(
        rows(engine, &mut session, sql),
        baseline,
        "spilling group-by (disk runs merged + folded) must match in-memory"
    );

    set_spill_config(None);
}

/// A grouped aggregate whose aggregates keep a fixed-size state folds its input as it streams:
/// the groups that fit the work memory are folded in memory, every other group is sorted and
/// folded from the sort, and the answer is the in-memory one whatever share of the groups fits.
#[test]
fn groups_folded_in_memory_and_from_the_sort_give_the_in_memory_answer() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    exec(
        engine,
        &mut session,
        "CREATE TABLE g (k INT, j TEXT, v INT, f FLOAT, b BOOLEAN)",
    );
    exec(
        engine,
        &mut session,
        "INSERT INTO g SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE i % 400 END, \
         'j' || (i % 3), i, i * 0.5, i % 5 = 0 FROM generate_series(1, 6000) AS i",
    );
    let sql = "SELECT k, j, count(*), count(v), sum(v), avg(v), min(v), max(v), min(f), \
               stddev(f), bool_and(b), bool_or(b), bit_or(v) FILTER (WHERE v > 10) \
               FROM g GROUP BY k, j";
    set_spill_config(None);
    let baseline = rows(engine, &mut session, sql);
    assert!(baseline.len() > 1000, "{} groups", baseline.len());
    let dir = std::env::temp_dir();
    // A budget for none, a few, about half and all of the groups.
    for threshold_bytes in [64, 64 << 10, 512 << 10, 64 << 20] {
        set_spill_config(Some(SpillConfig {
            dir: dir.clone(),
            threshold_bytes,
        }));
        let mut fresh = Session::new(engine);
        assert_eq!(
            rows(engine, &mut fresh, sql),
            baseline,
            "budget {threshold_bytes}"
        );
    }
    // An input whose first rows repeat a few groups and whose later rows bring many new ones: the
    // first groups are held and keep folding, and the later ones are sorted.
    exec(engine, &mut session, "CREATE TABLE late (k INT, v INT)");
    exec(
        engine,
        &mut session,
        "INSERT INTO late SELECT CASE WHEN i <= 30000 THEN i % 7 ELSE i END, i \
         FROM generate_series(1, 40000) AS i",
    );
    set_spill_config(None);
    let sql = "SELECT k, count(*), sum(v), min(v), max(v) FROM late GROUP BY k";
    let baseline = rows(engine, &mut session, sql);
    assert_eq!(baseline.len(), 10007);
    for threshold_bytes in [256 << 10, 1 << 20, 4 << 20] {
        set_spill_config(Some(SpillConfig {
            dir: dir.clone(),
            threshold_bytes,
        }));
        let mut fresh = Session::new(engine);
        assert_eq!(
            rows(engine, &mut fresh, sql),
            baseline,
            "budget {threshold_bytes}"
        );
    }
    // A table large enough for the vectorized path: its groups fold there while they fit the work
    // memory, and the statement goes to the row path, which spills, when they do not.
    set_spill_config(None);
    exec(engine, &mut session, "CREATE TABLE big (k INT, v INT)");
    exec(
        engine,
        &mut session,
        "INSERT INTO big SELECT i % 20000, i FROM generate_series(1, 60000) AS i",
    );
    let sql = "SELECT k, count(*), sum(v), min(v), max(v) FROM big GROUP BY k";
    let baseline = rows(engine, &mut session, sql);
    assert_eq!(baseline.len(), 20000);
    for threshold_bytes in [64 << 10, 1 << 20, 256 << 20] {
        set_spill_config(Some(SpillConfig {
            dir: dir.clone(),
            threshold_bytes,
        }));
        let mut fresh = Session::new(engine);
        assert_eq!(
            rows(engine, &mut fresh, sql),
            baseline,
            "budget {threshold_bytes}"
        );
    }
    set_spill_config(None);
}

/// The held groups of such a fold go on meeting rows after the groups of the others have filled the
/// memory: those rows are folded into the group held for them, never sorted into a second row of it.
#[test]
fn held_groups_fold_their_rows_after_the_others_fill_the_memory() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    let dir = std::env::temp_dir();
    exec(engine, &mut session, "CREATE TABLE recur (k INT, v INT)");
    exec(
        engine,
        &mut session,
        "INSERT INTO recur SELECT CASE WHEN i <= 30000 OR i % 5 = 0 THEN i % 7 ELSE i END, i \
         FROM generate_series(1, 60000) AS i",
    );
    set_spill_config(None);
    let sql = "SELECT k, count(*), sum(v), min(v), max(v) FROM recur GROUP BY k";
    let baseline = rows(engine, &mut session, sql);
    assert_eq!(baseline.len(), 24007);
    for threshold_bytes in [256 << 10, 1 << 20, 4 << 20] {
        set_spill_config(Some(SpillConfig {
            dir: dir.clone(),
            threshold_bytes,
        }));
        let mut fresh = Session::new(engine);
        assert_eq!(
            rows(engine, &mut fresh, sql),
            baseline,
            "budget {threshold_bytes}"
        );
    }
    set_spill_config(None);
}
