//! A buffering stage answers to the statement's share and the server's share as well as to its own
//! work memory: past either share it spills as it would past its work memory, and what the
//! stages held is given back when they end. The spill files of the running statements together
//! answer to the spill limit.
//!
//! The shares, the spill limit, `spill_config` and `work_mem` are process-wide, so this lives in
//! its own test binary, runs its cases in one test, and resets them before returning.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::{
    Catalog, Error, ExecutionResult, IndexInfo, Row, Session, SpillConfig, analyze,
    held_by_statements, parse, plan, set_max_value_bytes, set_memory_shares, set_spill_config,
    set_spill_limit, set_stages_share, set_work_mem, spilled_bytes,
};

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

fn run(
    engine: &dyn StorageEngine,
    session: &mut Session,
    sql: &str,
) -> Result<ExecutionResult, Error> {
    let logical = analyze(parse(sql)?, &Cat(engine))?;
    session.execute(plan(logical))
}

fn rows(engine: &dyn StorageEngine, sql: &str) -> Result<Vec<Row>, Error> {
    // A session of its own: a session answers a query it ran before from its cache.
    let mut session = Session::new(engine);
    match run(engine, &mut session, sql)? {
        ExecutionResult::Rows { rows, .. } => Ok(rows),
        other => panic!("expected rows from {sql}, got {other:?}"),
    }
}

const QUERIES: &[&str] = &[
    "SELECT count(*), min(s) FROM (SELECT s FROM src ORDER BY s, id) x",
    "SELECT count(*) FROM (SELECT DISTINCT s FROM src) x",
    "SELECT count(*) FROM src a JOIN src b ON a.id = b.id",
];

#[test]
fn stages_spill_past_the_statement_and_the_server_share() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    run(engine, &mut session, "CREATE TABLE src (id INT, s TEXT)").unwrap();
    // 20 000 rows of about 1 KB: about 20 MB.
    run(
        engine,
        &mut session,
        "INSERT INTO src SELECT i, repeat('z', 1000) || i FROM generate_series(1, 20000) AS i",
    )
    .unwrap();
    let expected: Vec<Vec<Row>> = QUERIES.iter().map(|q| rows(engine, q).unwrap()).collect();

    // Each stage may hold 256 MiB: on its own, no query here needs the disk.
    let dir = std::env::temp_dir().join(format!("nusadb-shares-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let missing = dir.join("missing");
    let config = |dir: &std::path::Path| {
        Some(SpillConfig {
            dir: dir.to_path_buf(),
            threshold_bytes: 256 << 20,
        })
    };
    set_spill_config(config(&missing));
    for query in QUERIES {
        rows(engine, query).unwrap_or_else(|e| panic!("{query} went to disk: {e}"));
    }
    // A small statement share, then a small server share, sends every one of them to disk.
    for (statement, server) in [(4 << 20, 0), (0, 4 << 20)] {
        set_memory_shares(statement, server);
        set_spill_config(config(&missing));
        for query in QUERIES {
            assert!(
                rows(engine, query).is_err(),
                "{query} did not spill under the shares {statement} / {server}"
            );
        }
        set_spill_config(config(&dir));
        for (query, want) in QUERIES.iter().zip(&expected) {
            assert_eq!(&rows(engine, query).unwrap(), want, "{query}");
        }
        assert_eq!(held_by_statements(), 0, "a statement left memory held");
    }
    // A small stages share sends every stage to disk too, and holds back no aggregate that
    // collects its result, which answers to the server share alone.
    set_memory_shares(0, 0);
    set_stages_share(4 << 20);
    set_spill_config(config(&missing));
    for query in QUERIES {
        assert!(
            rows(engine, query).is_err(),
            "{query} did not spill under the stages share"
        );
    }
    set_spill_config(config(&dir));
    for (query, want) in QUERIES.iter().zip(&expected) {
        assert_eq!(&rows(engine, query).unwrap(), want, "{query}");
    }
    set_work_mem(256 << 20);
    let collected = "SELECT length(string_agg(s, ',')) FROM src";
    rows(engine, collected).unwrap_or_else(|e| panic!("{collected}: {e}"));
    set_work_mem(0);
    set_stages_share(0);
    assert_eq!(held_by_statements(), 0, "a statement left memory held");
    // An aggregate whose result is what it collects cannot spill: past a share it is refused.
    set_spill_config(config(&dir));
    let collect = "SELECT length(string_agg(s, ',')) FROM src";
    set_work_mem(256 << 20);
    set_memory_shares(0, 0);
    let whole = rows(engine, collect).unwrap();
    set_memory_shares(0, 4 << 20);
    let refused = rows(engine, collect).expect_err(collect);
    assert_eq!(refused.sqlstate(), "53200", "{refused}");
    assert_eq!(held_by_statements(), 0, "an aggregate left memory held");
    set_memory_shares(0, 0);
    assert_eq!(rows(engine, collect).unwrap(), whole);
    set_work_mem(0);

    // Each stage spills past 1 MiB; past a 2 MiB spill limit the statement is refused with 53400,
    // and its files are deleted.
    set_spill_config(Some(SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 1 << 20,
    }));
    set_spill_limit(2 << 20);
    for query in QUERIES {
        let refused = rows(engine, query).expect_err(query);
        assert_eq!(refused.sqlstate(), "53400", "{query}: {refused}");
        assert_eq!(spilled_bytes(), 0, "{query} left spill files counted");
    }
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "spill files left"
    );
    set_spill_limit(64 << 20);
    for (query, want) in QUERIES.iter().zip(&expected) {
        assert_eq!(&rows(engine, query).unwrap(), want, "{query}");
    }
    assert_eq!(spilled_bytes(), 0);
    rows_read_back_by_position_give_back_what_they_held(engine, &dir, &expected);
    spill_limit_holds_at_what_the_files_hold(engine, expected.first().unwrap());
    set_spill_limit(0);

    values_past_the_size_limit_are_refused(engine);
    set_spill_config(None);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A cursor's rows and a window's shifted rows spilled past the work memory are read back by
/// position from a pair of files; once they are gone, the spill files hold nothing, and later
/// statements still spill.
fn rows_read_back_by_position_give_back_what_they_held(
    engine: &dyn StorageEngine,
    dir: &std::path::Path,
    expected: &[Vec<Row>],
) {
    let mut session = Session::new(engine);
    for sql in [
        "BEGIN",
        "DECLARE c CURSOR FOR SELECT id, s FROM src ORDER BY id",
        "FETCH 1 FROM c",
    ] {
        run(engine, &mut session, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert!(spilled_bytes() > 0, "the cursor's rows did not spill");
    run(engine, &mut session, "COMMIT").unwrap();
    assert_eq!(
        spilled_bytes(),
        0,
        "a closed cursor left spill files counted"
    );

    let shifted =
        "SELECT count(l), max(l) FROM (SELECT lag(s, id % 3) OVER (ORDER BY id) AS l FROM src) x";
    let spilled = rows(engine, shifted).unwrap();
    assert_eq!(spilled_bytes(), 0, "{shifted} left spill files counted");
    set_spill_config(None);
    assert_eq!(rows(engine, shifted).unwrap(), spilled, "{shifted}");
    set_spill_config(Some(SpillConfig {
        dir: dir.to_path_buf(),
        threshold_bytes: 1 << 20,
    }));
    for (query, want) in QUERIES.iter().zip(expected) {
        assert_eq!(&rows(engine, query).unwrap(), want, "{query}");
    }
    assert_eq!(spilled_bytes(), 0);
}

/// The limit holds at what the files hold, not at a multiple of it: a statement whose files reach
/// more than the limit, though less than twice it, is refused. What a sort's files hold at most is
/// watched from another thread while it runs.
fn spill_limit_holds_at_what_the_files_hold(engine: &dyn StorageEngine, expected: &[Row]) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let watched = Arc::new(AtomicU64::new(0));
    let running = Arc::new(AtomicBool::new(true));
    let watcher = {
        let (watched, running) = (watched.clone(), running.clone());
        std::thread::spawn(move || {
            while running.load(Ordering::Relaxed) {
                watched.fetch_max(spilled_bytes(), Ordering::Relaxed);
                std::thread::yield_now();
            }
        })
    };
    let sort = QUERIES.first().copied().unwrap();
    assert_eq!(rows(engine, sort).unwrap(), expected, "{sort}");
    running.store(false, Ordering::Relaxed);
    watcher.join().unwrap();
    let most = watched.load(Ordering::Relaxed);
    assert!(most > 4 << 20, "the sort spilled {most} bytes");
    set_spill_limit(most - 1);
    let refused = rows(engine, sort).expect_err(sort);
    assert_eq!(refused.sqlstate(), "53400", "{sort}: {refused}");
    assert_eq!(spilled_bytes(), 0);
}

/// A value past the size limit of one value is refused with 54000, however it is made: a row value
/// nesting itself, text, an array or a document doubling itself, a repeat, a pad.
fn values_past_the_size_limit_are_refused(engine: &dyn StorageEngine) {
    set_max_value_bytes(1 << 20);
    for query in [
        "WITH RECURSIVE r(n, x) AS (SELECT 1, ROW(1) UNION ALL SELECT n + 1, ROW(x) FROM r \
         WHERE n < 100) SELECT max(n) FROM r",
        "WITH RECURSIVE r(n, s) AS (SELECT 1, 'x'::text UNION ALL SELECT n + 1, s || s FROM r \
         WHERE n < 24) SELECT max(n) FROM r",
        "SELECT length(repeat('ab', 600000))",
        "SELECT length(lpad('x', 2000000))",
        "SELECT length(concat(repeat('a', 600000), repeat('b', 600000)))",
        "WITH RECURSIVE r(n, j) AS (SELECT 1, '1'::jsonb UNION ALL SELECT n + 1, \
         jsonb_build_array(j, j) FROM r WHERE n < 22) SELECT max(n) FROM r",
        "WITH RECURSIVE r(n, j) AS (SELECT 1, '1'::jsonb UNION ALL SELECT n + 1, \
         jsonb_build_object('a', j, 'b', j) FROM r WHERE n < 20) SELECT max(n) FROM r",
        "WITH RECURSIVE r(n, a) AS (SELECT 1, ARRAY[1] UNION ALL SELECT n + 1, a || a FROM r \
         WHERE n < 30) SELECT max(n) FROM r",
        "WITH RECURSIVE r(n, a) AS (SELECT 1, ARRAY[1] UNION ALL SELECT n + 1, array_cat(a, a) \
         FROM r WHERE n < 30) SELECT max(n) FROM r",
        "WITH RECURSIVE r(n, j) AS (SELECT 1, '[1]'::jsonb UNION ALL SELECT n + 1, j || j FROM r \
         WHERE n < 30) SELECT max(n) FROM r",
    ] {
        let refused = rows(engine, query).expect_err(query);
        assert_eq!(refused.sqlstate(), "54000", "{query}: {refused}");
    }
    assert_eq!(
        rows(engine, "SELECT length(repeat('ab', 400000))").unwrap(),
        vec![vec![nusadb_sql::ast::Value::Int(800_000)]]
    );
    // Text in a JSON document counts as the string it becomes there, not as twice its length.
    assert_eq!(
        rows(
            engine,
            "SELECT length(json_build_array(repeat('x', 700000))::text)"
        )
        .unwrap(),
        vec![vec![nusadb_sql::ast::Value::Int(700_004)]]
    );
    set_max_value_bytes(0);
    assert_eq!(
        rows(engine, "SELECT length(repeat('ab', 600000))").unwrap(),
        vec![vec![nusadb_sql::ast::Value::Int(1_200_000)]]
    );
}
