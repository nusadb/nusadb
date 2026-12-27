//! The body of a SQL function runs in full: a body that is a `SELECT` of an expression with any
//! other clause (`WHERE`, `LIMIT`, `OFFSET`, `GROUP BY`, `HAVING`, `ORDER BY`, `DISTINCT`, a `WITH`
//! clause, an aggregate, a window or a set-returning function) is run as a scalar subquery for each
//! call: no row gives `NULL`, and more than one is `21000`. Only a body that is the expression
//! alone is inlined where it is called.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Conn, ROOT, ok, one, open, refused, run, run_as};

/// A fresh engine with the role `bob`, and a session of the superuser on it.
async fn fresh() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "CREATE ROLE bob LOGIN").await;
    (engine, root)
}

/// The single value of a one-row, one-column result, `None` for `NULL`.
async fn value(conn: &mut Conn, sql: &str) -> Option<String> {
    let rows = ok(conn, sql).await;
    assert_eq!(rows.len(), 1, "`{sql}` should return one row: {rows:?}");
    rows[0][0].clone()
}

/// The first column of each row of `sql`, `None` for `NULL`.
async fn column(conn: &mut Conn, sql: &str) -> Vec<Option<String>> {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| row[0].clone())
        .collect()
}

fn some(values: &[&str]) -> Vec<Option<String>> {
    values.iter().map(|v| Some((*v).to_owned())).collect()
}

/// A policy calling a function whose body is `SELECT true WHERE EXISTS (...)` shows no row while
/// the `EXISTS` finds nothing, and every row once it does.
#[tokio::test]
async fn a_policy_function_with_a_where_grants_only_what_its_query_finds() {
    let (engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE grants (who TEXT)",
        "CREATE FUNCTION may_read() RETURNS BOOLEAN AS $$ \
         SELECT true WHERE EXISTS (SELECT 1 FROM grants WHERE who = current_user) $$ LANGUAGE sql",
        "CREATE TABLE secrets (v INT)",
        "INSERT INTO secrets VALUES (1), (2)",
        "ALTER TABLE secrets ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON secrets FOR SELECT USING (coalesce(may_read(), false))",
        "GRANT SELECT ON secrets TO bob",
        "GRANT SELECT ON grants TO bob",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(value(&mut root, "SELECT may_read()").await, None);
    let mut bob = open(&engine, "bob").await;
    let count = "SELECT count(*) FROM secrets";
    for extended in [false, true] {
        let rows = run_as(&mut bob, count, extended).await.unwrap();
        assert_eq!(rows, vec![some(&["0"])], "extended: {extended}");
    }
    ok(&mut root, "INSERT INTO grants VALUES ('bob')").await;
    assert_eq!(one(&mut bob, count).await, "2");
    assert_eq!(
        value(&mut bob, "SELECT may_read()").await.as_deref(),
        Some("true")
    );
    assert_eq!(value(&mut root, "SELECT may_read()").await, None);
}

/// Each clause a body may hold decides its value as it decides the rows of the query.
#[tokio::test]
async fn each_clause_of_a_body_takes_part() {
    let (_engine, mut root) = fresh().await;
    let cases: [(&str, &str, Option<&str>); 13] = [
        ("SELECT 1 WHERE false", "INT", None),
        ("SELECT 1 WHERE true", "INT", Some("1")),
        ("SELECT 1 LIMIT 0", "INT", None),
        ("SELECT 1 FETCH FIRST 0 ROWS ONLY", "INT", None),
        ("SELECT 1 OFFSET 1", "INT", None),
        ("SELECT 1 OFFSET 0", "INT", Some("1")),
        ("SELECT count(*) HAVING false", "BIGINT", None),
        ("SELECT DISTINCT 2", "INT", Some("2")),
        (
            "SELECT generate_series(1, 3) ORDER BY 1 DESC LIMIT 1",
            "INT",
            Some("3"),
        ),
        (
            "SELECT generate_series(1, 3) ORDER BY 1 LIMIT 1 OFFSET 1",
            "INT",
            Some("2"),
        ),
        (
            "WITH c AS (SELECT 7 AS v) SELECT (SELECT v FROM c)",
            "INT",
            Some("7"),
        ),
        ("SELECT row_number() OVER ()", "BIGINT", Some("1")),
        ("SELECT count(*) WHERE false", "BIGINT", Some("0")),
    ];
    for (i, (body, ty, want)) in cases.into_iter().enumerate() {
        ok(
            &mut root,
            &format!("CREATE FUNCTION c{i}() RETURNS {ty} AS $$ {body} $$ LANGUAGE sql"),
        )
        .await;
        assert_eq!(
            value(&mut root, &format!("SELECT c{i}()")).await.as_deref(),
            want,
            "{body}"
        );
    }
}

/// A body's parameters reach each of its own clauses, by name and by position.
#[tokio::test]
async fn the_arguments_reach_every_clause() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE FUNCTION pos(x INT) RETURNS INT AS $$ SELECT x WHERE x > 0 $$ LANGUAGE sql",
        "CREATE FUNCTION pos1(x INT) RETURNS INT AS $$ SELECT $1 WHERE $1 > 0 $$ LANGUAGE sql",
        "CREATE FUNCTION over_one(x INT) RETURNS INT AS $$ \
         SELECT x GROUP BY x HAVING x > 1 $$ LANGUAGE sql",
        "CREATE FUNCTION top_of(n INT) RETURNS INT AS $$ \
         SELECT generate_series(1, n) ORDER BY 1 DESC LIMIT 1 $$ LANGUAGE sql",
        "CREATE FUNCTION ordered(x INT) RETURNS INT AS $$ \
         SELECT x ORDER BY x LIMIT 1 $$ LANGUAGE sql",
        "CREATE FUNCTION longer(s TEXT) RETURNS TEXT AS $$ \
         SELECT s || '!' WHERE length(s) > 2 $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for (sql, want) in [
        ("SELECT pos(5)", Some("5")),
        ("SELECT pos(-5)", None),
        ("SELECT pos(NULL)", None),
        ("SELECT pos1(3)", Some("3")),
        ("SELECT pos1(0)", None),
        ("SELECT over_one(1)", None),
        ("SELECT over_one(2)", Some("2")),
        ("SELECT top_of(4)", Some("4")),
        ("SELECT top_of(0)", None),
        ("SELECT ordered(9)", Some("9")),
        ("SELECT longer('ab')", None),
        ("SELECT longer('abc')", Some("abc!")),
    ] {
        assert_eq!(value(&mut root, sql).await.as_deref(), want, "{sql}");
    }
}

/// A body that yields more than one row is `21000` when called, as the scalar subquery is.
#[tokio::test]
async fn a_body_with_more_than_one_row_is_refused_when_called() {
    let (_engine, mut root) = fresh().await;
    ok(
        &mut root,
        "CREATE FUNCTION all_of(n INT) RETURNS INT AS $$ SELECT generate_series(1, n) $$ \
         LANGUAGE sql",
    )
    .await;
    assert_eq!(
        value(&mut root, "SELECT all_of(1)").await.as_deref(),
        Some("1")
    );
    assert_eq!(value(&mut root, "SELECT all_of(0)").await, None);
    refused(&mut root, "SELECT all_of(2)", "21000").await;
}

/// A call of a function whose body is a query runs once for each row it is called for, wherever
/// the call is: the select list, `WHERE`, `GROUP BY`, an aggregate's argument, `RETURNING`, a view,
/// and with an aggregate of the caller as its argument. An aggregate of the body computes over the
/// call's one row, not over the caller's rows.
#[tokio::test]
async fn a_query_body_runs_for_each_call_wherever_it_is_called() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "CREATE FUNCTION pos(x INT) RETURNS INT AS $$ SELECT x WHERE x > 1 $$ LANGUAGE sql",
        "CREATE FUNCTION total(x INT) RETURNS BIGINT AS $$ SELECT sum(x) $$ LANGUAGE sql",
        "CREATE VIEW v AS SELECT a, pos(a) AS p FROM t",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(
        column(&mut root, "SELECT pos(a) FROM t ORDER BY a").await,
        vec![None, Some("2".to_owned()), Some("3".to_owned())]
    );
    assert_eq!(
        column(
            &mut root,
            "SELECT a FROM t WHERE pos(a) IS NOT NULL ORDER BY a"
        )
        .await,
        some(&["2", "3"])
    );
    assert_eq!(
        column(
            &mut root,
            "SELECT count(*) FROM t GROUP BY pos(a) IS NULL ORDER BY 1"
        )
        .await,
        some(&["1", "2"])
    );
    assert_eq!(one(&mut root, "SELECT sum(pos(a)) FROM t").await, "5");
    assert_eq!(one(&mut root, "SELECT pos(max(a)) FROM t").await, "3");
    assert_eq!(
        column(&mut root, "SELECT total(a) FROM t ORDER BY a").await,
        some(&["1", "2", "3"])
    );
    assert_eq!(
        column(&mut root, "SELECT p FROM v ORDER BY a").await,
        vec![None, Some("2".to_owned()), Some("3".to_owned())]
    );
    let returned = ok(&mut root, "UPDATE t SET a = a WHERE a = 2 RETURNING pos(a)").await;
    assert_eq!(returned, vec![some(&["2"])]);
}

/// A `STRICT` function whose body is a query returns `NULL` for a `NULL` argument and otherwise
/// runs the query.
#[tokio::test]
async fn a_strict_query_body_skips_a_null_argument() {
    let (_engine, mut root) = fresh().await;
    ok(
        &mut root,
        "CREATE FUNCTION st(x INT) RETURNS INT STRICT AS $$ SELECT x WHERE x > 0 $$ LANGUAGE sql",
    )
    .await;
    for (sql, want) in [
        ("SELECT st(NULL)", None),
        ("SELECT st(-1)", None),
        ("SELECT st(2)", Some("2")),
    ] {
        assert_eq!(value(&mut root, sql).await.as_deref(), want, "{sql}");
    }
}

/// `CREATE OR REPLACE` between an expression body and a query body changes how the next call
/// runs, plans already made included.
#[tokio::test]
async fn replacing_a_body_changes_how_it_runs() {
    let (_engine, mut root) = fresh().await;
    let call = "SELECT rep()";
    ok(
        &mut root,
        "CREATE FUNCTION rep() RETURNS INT AS $$ SELECT 5 $$ LANGUAGE sql",
    )
    .await;
    for extended in [false, true] {
        assert_eq!(
            run_as(&mut root, call, extended).await.unwrap(),
            vec![some(&["5"])]
        );
    }
    ok(
        &mut root,
        "CREATE OR REPLACE FUNCTION rep() RETURNS INT AS $$ SELECT 5 WHERE false $$ LANGUAGE sql",
    )
    .await;
    for extended in [false, true] {
        assert_eq!(
            run_as(&mut root, call, extended).await.unwrap(),
            vec![vec![None]]
        );
    }
    ok(
        &mut root,
        "CREATE OR REPLACE FUNCTION rep() RETURNS INT AS $$ SELECT 6 $$ LANGUAGE sql",
    )
    .await;
    assert_eq!(one(&mut root, call).await, "6");
}

/// A body cannot take its `LIMIT` or `OFFSET` from a parameter: `0A000` when it is made or
/// replaced.
#[tokio::test]
async fn a_limit_from_a_parameter_is_refused_when_made() {
    let (_engine, mut root) = fresh().await;
    for body in ["SELECT 1 LIMIT $1", "SELECT 1 OFFSET $1"] {
        refused(
            &mut root,
            &format!("CREATE FUNCTION f(n INT) RETURNS INT AS $$ {body} $$ LANGUAGE sql"),
            "0A000",
        )
        .await;
    }
    ok(
        &mut root,
        "CREATE FUNCTION f(n INT) RETURNS INT AS $$ SELECT n $$ LANGUAGE sql",
    )
    .await;
    refused(
        &mut root,
        "CREATE OR REPLACE FUNCTION f(n INT) RETURNS INT AS $$ SELECT 1 LIMIT $1 $$ LANGUAGE sql",
        "0A000",
    )
    .await;
    assert_eq!(one(&mut root, "SELECT f(4)").await, "4");
}

/// A copy of the fixture's log in `dir`, opened as a server opens a database.
///
/// The fixture `sql_function_bodies_from_an_earlier_release.wal` is the log of a database an
/// earlier release wrote, which ran each of these bodies as its first expression alone:
///
/// - the role `bob`; `grants (who TEXT)`, empty and readable by `bob`; `may_read()`, `SELECT true
///   WHERE EXISTS (SELECT 1 FROM grants WHERE who = current_user)`; `secrets (v INT)` holding two
///   rows, with row-level security on, the policy `p` (`FOR SELECT USING (coalesce(may_read(),
///   false))`) and readable by `bob`;
/// - `one_if_false()`, `SELECT 1 WHERE false`; `lim()`, `SELECT 1 LIMIT 0`; `off()`, `SELECT 1
///   OFFSET 1`; `over_one(x INT)`, `SELECT x GROUP BY x HAVING x > 1`; `top_of(n INT)`, `SELECT
///   generate_series(1, n) ORDER BY 1 DESC LIMIT 1`; `all_of(n INT)`, `SELECT generate_series(1,
///   n)`; `total(x INT)`, `SELECT sum(x)`; `first_n(n INT)`, `SELECT 1 LIMIT $1`;
/// - `nums (n INT)` holding 1, 2 and 3, and the view `picked`, `SELECT n, over_one(n) AS kept FROM
///   nums`, both readable by `bob`.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sql_function_bodies_from_an_earlier_release.wal"),
        &wal,
    )
    .expect("copy the fixture");
    Arc::new(BtreeEngine::open(&wal).expect("open the engine"))
}

/// The functions an earlier release made run their whole body once read by this one: the policy
/// hides the rows, each clause takes part, and a body that takes its `LIMIT` from a parameter is
/// refused with `0A000` naming the function rather than run without it.
#[tokio::test]
async fn functions_an_earlier_release_made_run_their_whole_body() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    let mut bob = open(&engine, "bob").await;
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secrets").await, "0");
    for (sql, want) in [
        ("SELECT may_read()", None),
        ("SELECT one_if_false()", None),
        ("SELECT lim()", None),
        ("SELECT off()", None),
        ("SELECT over_one(1)", None),
        ("SELECT over_one(2)", Some("2")),
        ("SELECT top_of(3)", Some("3")),
        ("SELECT all_of(1)", Some("1")),
    ] {
        assert_eq!(value(&mut root, sql).await.as_deref(), want, "{sql}");
    }
    refused(&mut root, "SELECT all_of(2)", "21000").await;
    assert_eq!(
        column(&mut root, "SELECT total(n) FROM nums ORDER BY n").await,
        some(&["1", "2", "3"])
    );
    assert_eq!(
        column(&mut bob, "SELECT kept FROM picked ORDER BY n").await,
        vec![None, Some("2".to_owned()), Some("3".to_owned())]
    );
    match run(&mut root, "SELECT first_n(0)").await {
        Err(code) => assert_eq!(code, "0A000"),
        Ok(rows) => panic!("a LIMIT from a parameter should be refused, got {rows:?}"),
    }
    ok(&mut root, "INSERT INTO grants VALUES ('bob')").await;
    assert_eq!(one(&mut bob, "SELECT count(*) FROM secrets").await, "2");
}
