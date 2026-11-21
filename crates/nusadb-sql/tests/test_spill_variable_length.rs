//! Every stage counts the bytes a variable-length value holds against its work memory, whatever
//! the value's type: byte strings and full-text queries weigh what their bytes weigh, as text
//! does. Over rows of such values a stage past the work memory goes to disk, answers what it
//! answers in memory, and leaves no spill file behind.
//!
//! `spill_config` is process-wide, so this lives in its own test binary, runs its cases in one
//! test, and resets it before returning.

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

fn rows(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> Vec<Row> {
    let ExecutionResult::Rows { mut rows, .. } =
        run(engine, session, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    else {
        panic!("expected rows from: {sql}");
    };
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// The spill files in `dir`.
fn spill_files(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("nusadb-spill-"))
                .collect()
        })
        .unwrap_or_default()
}

/// One query per kind of stage that holds rows, over the column `COL` stands for.
const SHAPES: &[&str] = &[
    // A sort.
    "SELECT id FROM src ORDER BY COL, id",
    // DISTINCT.
    "SELECT count(*) FROM (SELECT DISTINCT COL FROM src) s",
    // GROUP BY.
    "SELECT count(*), sum(n) FROM (SELECT COL, count(*) AS n FROM src GROUP BY COL) s",
    // A DISTINCT aggregate.
    "SELECT count(DISTINCT COL) FROM src",
    // UNION.
    "SELECT count(*) FROM (SELECT COL FROM src UNION SELECT COL FROM src) s",
    // A hash join whose build rows carry the value.
    "SELECT count(*) FROM src a JOIN src b ON a.id = b.id AND a.COL = b.COL",
    // A window over the value.
    "SELECT max(r) FROM (SELECT row_number() OVER (ORDER BY COL, id) AS r FROM src) s",
    // A recursive CTE that carries the value.
    "WITH RECURSIVE r(n, v) AS (SELECT id, COL FROM src WHERE id <= 2 \
     UNION ALL SELECT n + 2, v FROM r WHERE n < 240) SELECT count(*), max(n) FROM r",
    // A CTE read twice, so computed once.
    "WITH w AS (SELECT id, COL AS v FROM src) \
     SELECT count(*) FROM w x JOIN w y ON x.id = y.id WHERE x.v = y.v",
];

#[test]
fn stages_over_variable_length_values_spill_past_the_work_memory() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    run(
        engine,
        &mut session,
        "CREATE TABLE src (id INT, b BYTEA, q TSQUERY)",
    )
    .unwrap();
    // 120 rows of about 3 KB in each column: far past a 64 KiB work memory, though each value is a
    // single row-sized slot when only its fixed part is counted.
    run(
        engine,
        &mut session,
        "INSERT INTO src SELECT i, convert_to(repeat('x', 3000) || i, 'UTF8'), \
         (repeat('a', 3000) || i)::tsquery FROM generate_series(1, 120) AS i",
    )
    .unwrap();
    let queries: Vec<String> = ["b", "q"]
        .iter()
        .flat_map(|c| SHAPES.iter().map(move |shape| shape.replace("COL", c)))
        .collect();
    // The in-memory answers first.
    let expected: Vec<Vec<Row>> = queries
        .iter()
        .map(|q| rows(engine, &mut session, q))
        .collect();

    let dir = std::env::temp_dir().join(format!("nusadb-varlen-spill-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    set_spill_config(Some(SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 64 << 10,
    }));
    // A session of its own per pass: a session answers a query it ran before from its cache.
    let mut session = Session::new(engine);
    for (query, want) in queries.iter().zip(&expected) {
        assert_eq!(&rows(engine, &mut session, query), want, "{query}");
        assert!(
            spill_files(&dir).is_empty(),
            "spill files left after {query}"
        );
    }
    // Each of them does go to disk: with a spill directory that does not exist, every one fails.
    set_spill_config(Some(SpillConfig {
        dir: dir.join("missing"),
        threshold_bytes: 64 << 10,
    }));
    let mut session = Session::new(engine);
    for query in &queries {
        assert!(
            run(engine, &mut session, query).is_err(),
            "{query} did not spill"
        );
    }
    set_spill_config(None);
    std::fs::remove_dir_all(&dir).unwrap();
}
