//! What one statement may hold in large values at once. With the counting allocator installed, as
//! the server installs it, every heap block of a megabyte or more a statement allocates counts
//! against its share until the block is freed or the statement ends: a value it makes, the copies
//! and operands it is made from, the rows its stages hold. A statement past its share is refused
//! with `53200` whichever way it holds them, and the next statement starts from nothing.
//!
//! The shares are process-wide, so this lives in its own test binary, runs its cases in one test,
//! and resets them before returning.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::ast::Value;
use nusadb_sql::memory::{self, Counted};
use nusadb_sql::{
    Catalog, Error, ExecutionResult, IndexInfo, Row, Session, SpillConfig, analyze, parse, plan,
    set_max_value_bytes, set_spill_config, set_work_mem,
};

#[global_allocator]
static ALLOCATOR: Counted<std::alloc::System> = Counted(std::alloc::System);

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

fn rows(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> Result<Vec<Row>, Error> {
    match run(engine, session, sql)? {
        ExecutionResult::Rows { rows, .. } => Ok(rows),
        other => panic!("expected rows from {sql}, got {other:?}"),
    }
}

/// `n` bytes of the letter `c`.
fn wide(c: char, n: usize) -> String {
    format!("repeat('{c}', {n})")
}

const MB: usize = 1_000_000;

#[test]
fn a_statement_holds_its_share_of_large_values_at_most() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);
    // One value may be 40 MiB; a statement, and every statement together, may hold 64 MiB.
    set_max_value_bytes(40 << 20);
    memory::set_large_block_shares(64 << 20, 64 << 20);
    three_values_at_once_are_refused(engine, &mut session);
    two_values_fit(engine, &mut session);
    a_cursor_reads_its_rows_back_within_the_share(engine, &mut session);
    a_recursive_round_answers_to_the_work_memory(engine, &mut session);
    documents_read_into_trees_are_counted(engine, &mut session);
    // Without shares nothing is refused.
    memory::set_large_block_shares(0, 0);
    let (a, b, c) = (wide('a', 30 * MB), wide('b', 30 * MB), wide('c', 30 * MB));
    assert_eq!(
        rows(
            engine,
            &mut session,
            &format!(
                "SELECT length(x) + length(y) + length(z) FROM (SELECT {a} x, {b} y, {c} z) s"
            )
        )
        .unwrap(),
        vec![vec![Value::Int(90_000_000)]]
    );
    set_max_value_bytes(0);
}

/// Each of these holds more large values at once than its share, each in another way.
fn three_values_at_once_are_refused(engine: &dyn StorageEngine, session: &mut Session) {
    let (a, b, c) = (wide('a', 30 * MB), wide('b', 30 * MB), wide('c', 30 * MB));
    for query in [
        // Three wide columns of one row.
        format!("SELECT length(x) + length(y) + length(z) FROM (SELECT {a} x, {b} y, {c} z) s"),
        // Three copies of one value.
        format!(
            "SELECT length(x) + length(y) + length(z) FROM (SELECT t x, t y, t z FROM \
             (SELECT {a} t) s) s2"
        ),
        // Three materialized CTEs, each of one wide row.
        format!(
            "WITH p AS MATERIALIZED (SELECT {a} t), q AS MATERIALIZED (SELECT {b} t), \
             r AS MATERIALIZED (SELECT {c} t) SELECT length(p.t) + length(q.t) + length(r.t) \
             FROM p, q, r"
        ),
        // A UNION of three wide rows.
        format!("SELECT sum(length(t)) FROM (SELECT {a} t UNION SELECT {b} UNION SELECT {c}) u"),
        // A sort of three wide rows.
        format!(
            "SELECT length(t) FROM (SELECT repeat(v.c, {}) t FROM (VALUES ('a'), ('b'), ('c')) \
             v(c) ORDER BY 1) s",
            30 * MB
        ),
        // Scalar subqueries of the select list.
        format!("SELECT length((SELECT {a})) + length((SELECT {b})) + length((SELECT {c}))"),
        // Two documents joined by ||: both are read whole and the document they make is written out
        // beside them.
        format!(
            "SELECT length((to_jsonb({}) || to_jsonb({}))::text)",
            wide('a', 12 * MB),
            wide('b', 12 * MB)
        ),
    ] {
        let refused = rows(engine, session, &query).expect_err(&query);
        assert_eq!(refused.sqlstate(), "53200", "{query}: {refused}");
        // What it held went with it: the next statement starts from nothing.
        assert_eq!(memory::held_by_statements(), 0, "{query}");
    }
    // A copy is refused before it is taken: the statement never held more than its share.
    let _ = memory::take_peak();
    let copies = format!(
        "SELECT length(x) + length(y) + length(z) FROM (SELECT t x, t y, t z FROM (SELECT {a} t) s) \
         s2"
    );
    assert_eq!(
        rows(engine, session, &copies).unwrap_err().sqlstate(),
        "53200"
    );
    let peak = memory::take_peak();
    assert!(peak <= 64 << 20, "{peak} bytes held at once");
    // A join of a CTE with itself copies its row into each side as it reads them, which nothing
    // asks room for: the join is refused at its next check, before it copies both into the row it
    // makes, so the statement holds the CTE's row and the two it read and no more.
    let _ = memory::take_peak();
    let joined = format!("WITH w AS (SELECT {a} t) SELECT length(x.t) + length(y.t) FROM w x, w y");
    assert_eq!(
        rows(engine, session, &joined).unwrap_err().sqlstate(),
        "53200"
    );
    let peak = memory::take_peak();
    assert!(peak <= 95 * MB, "{peak} bytes held at once");
}

/// Two values fit beside the copy a function reads of one; a value past the size limit of one value
/// is still `54000`; a value a statement returns is no longer its own once the statement is done.
fn two_values_fit(engine: &dyn StorageEngine, session: &mut Session) {
    assert_eq!(
        rows(
            engine,
            session,
            &format!(
                "SELECT length(x) + length(y) FROM (SELECT {} x, {} y) s",
                wide('a', 20 * MB),
                wide('b', 20 * MB)
            )
        )
        .unwrap(),
        vec![vec![Value::Int(40_000_000)]]
    );
    let too_large = rows(
        engine,
        session,
        &format!("SELECT length({})", wide('x', 50 * MB)),
    )
    .unwrap_err();
    assert_eq!(too_large.sqlstate(), "54000", "{too_large}");
    let returned = rows(engine, session, &format!("SELECT {}", wide('a', 30 * MB))).unwrap();
    assert_eq!(memory::held_by_statements(), 0);
    drop(returned);
}

/// A cursor's rows read back are the reading statement's: its query spills them, one at a time,
/// and `FETCH` reads them back.
fn a_cursor_reads_its_rows_back_within_the_share(
    engine: &dyn StorageEngine,
    session: &mut Session,
) {
    let dir = std::env::temp_dir().join(format!("nusadb-large-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    set_spill_config(Some(SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 1 << 20,
    }));
    run(engine, session, "BEGIN").unwrap();
    // A row is written to the spill file as one record made beside it: two rows held and the record of
    // one do not fit the share, so the cursor is refused before it makes the record.
    let _ = memory::take_peak();
    let refused = run(
        engine,
        session,
        &format!(
            "DECLARE wide CURSOR FOR SELECT repeat(v.c, {}) FROM (VALUES ('a'), ('b'), ('c')) v(c)",
            30 * MB
        ),
    )
    .unwrap_err();
    assert_eq!(refused.sqlstate(), "53200", "{refused}");
    let peak = memory::take_peak();
    assert!(peak <= 64 << 20, "{peak} bytes held at once");
    run(engine, session, "ROLLBACK").unwrap();
    run(engine, session, "BEGIN").unwrap();
    run(
        engine,
        session,
        &format!(
            "DECLARE cur CURSOR FOR SELECT repeat(v.c, {}) FROM (VALUES ('a'), ('b'), ('c')) v(c)",
            20 * MB
        ),
    )
    .unwrap();
    let refused = rows(engine, session, "FETCH ALL FROM cur").unwrap_err();
    assert_eq!(refused.sqlstate(), "53200", "{refused}");
    run(engine, session, "ROLLBACK").unwrap();
    // A sort whose runs each hold one wide row writes each row to its run as one record made
    // beside it, and reads one row of each run back to merge them: the records and those rows are
    // the statement's too, and it is refused before it holds more than its share.
    let _ = memory::take_peak();
    let refused = rows(
        engine,
        session,
        &format!(
            "SELECT count(*) FROM (SELECT DISTINCT repeat(v.c, {}) t FROM (VALUES ('a'), ('b'), \
             ('c')) v(c)) s",
            30 * MB
        ),
    )
    .unwrap_err();
    assert_eq!(refused.sqlstate(), "53200", "{refused}");
    let peak = memory::take_peak();
    assert!(peak <= 64 << 20, "{peak} bytes held at once");
    assert_eq!(memory::held_by_statements(), 0);
    // A CTE computed once spills its rows as they come, each as one record made beside the rows it
    // holds: the statement is refused before it makes the record that would take it past its share.
    let _ = memory::take_peak();
    let refused = rows(
        engine,
        session,
        &format!(
            "WITH w AS MATERIALIZED (SELECT repeat(v.c, {}) t FROM (VALUES ('a'), ('b'), ('c')) \
             v(c)) SELECT count(*) FROM w",
            30 * MB
        ),
    )
    .unwrap_err();
    assert_eq!(refused.sqlstate(), "53200", "{refused}");
    let peak = memory::take_peak();
    assert!(peak <= 64 << 20, "{peak} bytes held at once");
    set_spill_config(None);
    std::fs::remove_dir_all(&dir).unwrap();
    // A cursor's rows kept in memory are copied for each FETCH, and the copies are the fetching
    // statement's: it is refused as soon as they pass its share, here smaller than when the cursor
    // was declared, before it collects the rest.
    run(engine, session, "BEGIN").unwrap();
    run(
        engine,
        session,
        &format!(
            "DECLARE kept CURSOR FOR SELECT repeat(v.c, {}) FROM (VALUES ('a'), ('b')) v(c)",
            30 * MB
        ),
    )
    .unwrap();
    memory::set_large_block_shares(40 << 20, 40 << 20);
    let refused = rows(engine, session, "FETCH ALL FROM kept").unwrap_err();
    memory::set_large_block_shares(64 << 20, 64 << 20);
    assert_eq!(refused.sqlstate(), "53200", "{refused}");
    run(engine, session, "ROLLBACK").unwrap();
}

/// A recursive CTE holds each round's rows whole, so they answer to the work memory, one wide row as
/// much as many: a text doubled by every round is refused once a round makes more.
fn a_recursive_round_answers_to_the_work_memory(engine: &dyn StorageEngine, session: &mut Session) {
    // Its result spills, so what refuses it is the round.
    let dir = std::env::temp_dir().join(format!("nusadb-large-round-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    set_spill_config(Some(SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 16 << 20,
    }));
    set_work_mem(16 << 20);
    let refused = rows(
        engine,
        session,
        "WITH RECURSIVE r(t, n) AS (SELECT 'abcd'::text, 1 UNION ALL SELECT t || t, n + 1 FROM r \
         WHERE n < 30) SELECT max(n), max(length(t)) FROM r",
    )
    .unwrap_err();
    assert_eq!(refused.sqlstate(), "53200", "{refused}");
    assert!(refused.to_string().contains("one round"), "{refused}");
    set_work_mem(0);
    set_spill_config(None);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A JSON document read whole is read into a tree of small blocks far larger than its text; the tree
/// counts against the statement while it is held. Documents doubled by `||`, by the builders and by
/// `jsonb_set` are refused once their trees would take the statement past its share, and so is a
/// document read whole by a cast or an operator; an aggregate writes its document one value at a
/// time and answers.
fn documents_read_into_trees_are_counted(engine: &dyn StorageEngine, session: &mut Session) {
    let doubling = |start: &str, step: &str| {
        format!(
            "WITH RECURSIVE r(j, n) AS (SELECT {start}, 1 UNION ALL SELECT {step}, n + 1 FROM r \
             WHERE n < 40) SELECT max(n) FROM r"
        )
    };
    let objects = r#"'[{"a":1,"b":2}]'::jsonb"#;
    let summed = |rows: usize| {
        format!(
            "SELECT length(('[' || string_agg('{{\"a\":1,\"b\":2}}', ',') || ']')::jsonb::text) \
             FROM generate_series(1, {rows})"
        )
    };
    let aggregated = "(SELECT jsonb_agg(jsonb_build_object('a', i, 'b', i)) d FROM \
                      generate_series(1, 100000) i)";
    let numbers = |n: usize| format!("(SELECT jsonb_agg(i) d FROM generate_series(1, {n}) i)");
    for query in [
        doubling(objects, "j || j"),
        doubling("'[1,2]'::jsonb", "jsonb_build_array(j, j)"),
        doubling("'[1,2]'::json", "json_build_array(j, j)"),
        doubling(
            r#"'{"a":1,"b":2}'::jsonb"#,
            "jsonb_build_object('x', j, 'y', j)",
        ),
        doubling(
            r#"'{"a":1,"b":2}'::jsonb"#,
            "jsonb_set(jsonb_set(j, '{a}', j), '{b}', j)",
        ),
        doubling(objects, "row_to_json(ROW(j, j))::jsonb"),
        summed(200_000),
        // A reader that needs the whole document reads it whole.
        format!("SELECT d #> '{{0,a}}' FROM {aggregated} s"),
        format!("SELECT jsonb_strip_nulls(d) -> 0 FROM {aggregated} s"),
        // A builder reads each value it is given into a tree as it writes it (the text of what it
        // makes is written out without reading it again).
        format!("SELECT length(jsonb_build_array(d)::text) FROM {aggregated} s"),
        format!("SELECT length(jsonb_build_object('k', d)::text) FROM {aggregated} s"),
        format!("SELECT length(to_jsonb(d)::text) FROM {aggregated} s"),
        // Two documents held at once are asked for together.
        format!(
            "SELECT jsonb_array_length(jsonb_set(d, '{{0}}', d)) FROM {numbers} s",
            numbers = numbers(400_000)
        ),
    ] {
        let _ = memory::take_peak();
        let refused = rows(engine, session, &query).expect_err(&query);
        assert_eq!(refused.sqlstate(), "53200", "{query}: {refused}");
        let peak = memory::take_peak();
        assert!(peak <= 64 << 20, "{query}: {peak} bytes held at once");
        assert_eq!(memory::held_by_statements(), 0, "{query}");
    }
    documents_within_the_share_are_answered(engine, session, aggregated, &numbers(300_000));
    documents_read_by_items_are_answered(engine, session, aggregated);
}

/// A reader that needs only part of a document whose whole tree would pass the share reads its
/// elements or members one at a time, and answers as over the whole, within the share.
fn documents_read_by_items_are_answered(
    engine: &dyn StorageEngine,
    session: &mut Session,
    aggregated: &str,
) {
    let objects = "(SELECT jsonb_object_agg('k' || i, jsonb_build_object('a', i)) d FROM \
                   generate_series(1, 100000) i)";
    for (query, want) in [
        (
            format!(
                "SELECT jsonb_array_length(d), d -> 5 ->> 'a', d ->> -1, d @> '[{{\"a\":7}}]', \
                 '[{{\"b\":-1}}]' <@ d, d ? 'a', jsonb_typeof(d) FROM {aggregated} s"
            ),
            vec![
                Value::Int(100_000),
                Value::Text("6".to_owned()),
                Value::Text("{\"a\": 100000, \"b\": 100000}".to_owned()),
                Value::Bool(true),
                Value::Bool(false),
                Value::Bool(false),
                Value::Text("array".to_owned()),
            ],
        ),
        (
            format!(
                "SELECT d -> 'k77' ->> 'a', d ? 'k5', d @> '{{\"k9\":{{\"a\":9}}}}', \
                 jsonb_typeof(d) FROM {objects} s"
            ),
            vec![
                Value::Text("77".to_owned()),
                Value::Bool(true),
                Value::Bool(true),
                Value::Text("object".to_owned()),
            ],
        ),
        (
            format!("SELECT count(*) FROM jsonb_array_elements((SELECT d FROM {aggregated} s))"),
            vec![Value::Int(100_000)],
        ),
        (
            format!("SELECT count(*) FROM jsonb_each((SELECT d FROM {objects} s))"),
            vec![Value::Int(100_000)],
        ),
        (
            format!("SELECT min(k) FROM jsonb_object_keys((SELECT d FROM {objects} s)) k"),
            vec![Value::Text("k1".to_owned())],
        ),
    ] {
        let _ = memory::take_peak();
        assert_eq!(
            rows(engine, session, &query).unwrap(),
            vec![want],
            "{query}"
        );
        let peak = memory::take_peak();
        assert!(peak <= 64 << 20, "{query}: {peak} bytes held at once");
    }
    // An element too large for the share on its own is refused as it is read: a document of one
    // such element, stored while no share was set.
    memory::set_large_block_shares(0, 0);
    run(engine, session, "CREATE TABLE nested (d jsonb)").unwrap();
    run(
        engine,
        session,
        &format!("INSERT INTO nested SELECT jsonb_build_array(d) FROM {aggregated} s"),
    )
    .unwrap();
    memory::set_large_block_shares(64 << 20, 64 << 20);
    for query in [
        "SELECT d -> 0 -> 0 FROM nested",
        "SELECT count(*) FROM jsonb_array_elements((SELECT d FROM nested))",
    ] {
        let refused = rows(engine, session, query).expect_err(query);
        assert_eq!(refused.sqlstate(), "53200", "{query}: {refused}");
    }
    assert_eq!(
        rows(engine, session, "SELECT jsonb_array_length(d) FROM nested").unwrap(),
        vec![vec![Value::Int(1)]]
    );
    run(engine, session, "DROP TABLE nested").unwrap();
}

/// Documents whose trees fit the share are answered, and the statement never holds more than its
/// share while it reads and builds them.
fn documents_within_the_share_are_answered(
    engine: &dyn StorageEngine,
    session: &mut Session,
    aggregated: &str,
    numbers: &str,
) {
    // A tree's large blocks (here the vector of a long array) are
    // counted once, as they are made: the statement never holds more than its share.
    let _ = memory::take_peak();
    assert_eq!(
        rows(
            engine,
            session,
            &format!("SELECT jsonb_array_length(d || '[1]') FROM {numbers} s")
        )
        .unwrap(),
        vec![vec![Value::Int(300_001)]]
    );
    let peak = memory::take_peak();
    assert!(peak <= 64 << 20, "{peak} bytes held at once");
    // A text given to a builder is escaped straight into the document it makes: the statement holds
    // the text and the document, and no copy of either.
    for query in [
        format!(
            "SELECT length(jsonb_build_array({})::text)",
            wide('x', 25 * MB)
        ),
        format!("SELECT length(to_jsonb({})::text)", wide('x', 25 * MB)),
    ] {
        let _ = memory::take_peak();
        let answered = rows(engine, session, &query).unwrap();
        let peak = memory::take_peak();
        assert!(peak <= 64 << 20, "{query}: {peak} bytes held at once");
        assert!(
            matches!(answered.first().and_then(|row| row.first()), Some(Value::Int(n)) if *n >= 25_000_002),
            "{query}: {answered:?}"
        );
    }
    // The aggregate writes its document without a tree of it.
    assert_eq!(
        rows(
            engine,
            session,
            "SELECT length(('[' || string_agg('{\"a\":1,\"b\":2}', ',') || ']')::jsonb::text) \
             FROM generate_series(1, 20000)"
        )
        .unwrap(),
        vec![vec![Value::Int(360_000)]]
    );
    assert_eq!(
        rows(
            engine,
            session,
            &format!("SELECT length(d::text) FROM {aggregated} s")
        )
        .unwrap(),
        vec![vec![Value::Int(2_577_790)]]
    );
    assert_eq!(
        rows(
            engine,
            session,
            "SELECT jsonb_build_array(j, j) -> 1 -> 0 FROM (SELECT '[{\"a\":1}]'::jsonb j) s"
        )
        .unwrap(),
        vec![vec![Value::Json(r#"{"a":1}"#.to_owned())]]
    );
}
