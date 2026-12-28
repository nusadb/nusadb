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

/// A body that is an expression calling `nextval` takes one value for each call that runs it per
/// row: a `STRICT` call over a volatile argument and a call whose aggregate argument the body reads
/// inside a subquery, both evaluated once in the caller's scope first.
#[tokio::test]
async fn a_sequence_call_in_a_body_run_per_row_takes_a_value_each_call() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE SEQUENCE ids START 100",
        "CREATE TABLE nums (n BIGINT)",
        "INSERT INTO nums VALUES (1), (2), (3)",
        "CREATE FUNCTION px(x INT) RETURNS BIGINT STRICT AS \
         $$ SELECT nextval('ids') + x - x $$ LANGUAGE sql",
        "CREATE FUNCTION pa(x BIGINT) RETURNS BIGINT AS \
         $$ SELECT nextval('ids') + (SELECT x) - x $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for (sql, want) in [
        ("SELECT px((random() * 0)::INT)", "100"),
        ("SELECT px((random() * 0)::INT)", "101"),
        ("SELECT pa(max(n)) FROM nums", "102"),
        ("SELECT pa(count(*)) FROM nums", "103"),
    ] {
        assert_eq!(one(&mut root, sql).await, want, "{sql}");
    }
}

/// A sequence or advisory lock call in a body query is allowed where the same query written as a
/// statement allows it: in the select list of a query without `FROM`, and anywhere in a body that
/// is an expression. In its `WHERE`, `HAVING` or `ORDER BY` it is refused (`0A000`), inlined or run
/// per row, as the statement is, and the refused call takes no value of the sequence.
#[tokio::test]
async fn a_sequence_call_in_a_clause_of_a_query_body_is_refused_as_in_a_statement() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE SEQUENCE ids START 100",
        "CREATE TABLE t (v INT)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "CREATE FUNCTION w1(x INT) RETURNS BIGINT STRICT AS \
         $$ SELECT x WHERE nextval('ids') > 0 $$",
        "CREATE FUNCTION w2(x INT) RETURNS BIGINT AS $$ SELECT x WHERE nextval('ids') > 0 $$",
        "CREATE FUNCTION w3(x INT) RETURNS BIGINT STRICT AS \
         $$ SELECT x WHERE nusadb_try_advisory_lock(7) $$",
        "CREATE FUNCTION w4(x INT) RETURNS BIGINT STRICT AS \
         $$ SELECT x + nextval('ids') ORDER BY 1 $$",
        "CREATE FUNCTION w5(x INT) RETURNS BIGINT STRICT AS \
         $$ SELECT max(x) HAVING nextval('ids') > 0 $$",
        "CREATE FUNCTION w9(x INT) RETURNS BIGINT STRICT AS \
         $$ SELECT x WHERE currval('ids') > 0 $$",
        "CREATE FUNCTION w12(x BIGINT) RETURNS BIGINT AS \
         $$ SELECT x WHERE nextval('ids') > (SELECT x) - x $$",
        "CREATE FUNCTION w13(x INT) RETURNS BIGINT AS \
         $$ SELECT x ORDER BY nusadb_try_advisory_lock(9) $$",
        "CREATE FUNCTION w8(x INT) RETURNS BIGINT STRICT AS \
         $$ SELECT CASE WHEN nextval('ids') > 0 THEN x END $$",
        "CREATE FUNCTION w11(x INT) RETURNS BIGINT STRICT AS \
         $$ SELECT setval('ids', 1000 + x) $$",
    ] {
        ok(&mut root, sql).await;
    }
    for sql in [
        "SELECT w1(1)",
        "SELECT w1((random() * 0)::INT)",
        "SELECT w1(v) FROM t",
        "SELECT w2(1)",
        "SELECT w2((random() * 0)::INT)",
        "SELECT w3((random() * 0)::INT)",
        "SELECT w4((random() * 0)::INT)",
        "SELECT w5((random() * 0)::INT)",
        "SELECT w9((random() * 0)::INT)",
        "SELECT w12(sum(v)) FROM t",
        "SELECT w13(1)",
        "SELECT w13((random() * 0)::INT)",
        // The same clauses written as statements.
        "SELECT 1 WHERE nextval('ids') > 0",
        "SELECT max(v) FROM t HAVING nextval('ids') > 0",
        "SELECT 1 + nextval('ids') ORDER BY 1",
        "SELECT 1 ORDER BY nusadb_try_advisory_lock(9)",
        "SELECT setval('ids', max(v)) FROM t",
    ] {
        refused(&mut root, sql, "0A000").await;
    }
    // No refused call took a value or a lock.
    assert_eq!(one(&mut root, "SELECT nextval('ids')").await, "100");
    for key in [7, 9] {
        let sql = format!("SELECT nusadb_advisory_unlock({key})");
        assert_eq!(one(&mut root, &sql).await, "false", "{sql}");
    }
    // A call in the select list of a query without `FROM` takes one value per call.
    assert_eq!(
        value(&mut root, "SELECT w8((random() * 0)::INT)").await,
        Some("0".into())
    );
    assert_eq!(
        value(&mut root, "SELECT w11((random() * 0)::INT)").await,
        Some("1000".into())
    );
    assert_eq!(one(&mut root, "SELECT nextval('ids')").await, "1001");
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
///   nums`, both readable by `bob`;
/// - `docs (id INT, owner TEXT)` holding `(1, 'alice')` and `(2, 'bob')` and `allowed (who TEXT)`
///   holding `alice`, both readable by `bob`; `granted(owner TEXT)`, `SELECT EXISTS (SELECT 1 FROM
///   allowed WHERE who = owner)`, which that release read with the `owner` of each row of `docs`;
///   row-level security on `docs` with the policy `pd` (`FOR SELECT USING
///   (granted(current_user))`), which showed `bob` the row of `alice`;
/// - `plus_id(x INT)`, `SELECT x + id`, which read `id` from the query calling it;
/// - `victim (a INT)` holding 1, 2 and 3, and `del()`, `WITH d AS (DELETE FROM victim WHERE a = 1
///   RETURNING a) SELECT 1`, whose delete that release never ran.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sql_function_bodies_from_an_earlier_release.wal"),
        &wal,
    )
    .expect("copy the fixture");
    let engine: Arc<dyn StorageEngine> =
        Arc::new(BtreeEngine::open(&wal).expect("open the engine"));
    // The server records what the routines of an earlier release read before any session runs.
    wire_session::open_as_the_server_does(&*engine);
    engine
}

/// The functions an earlier release made run their whole body once read by this one: the policy
/// hides the rows, each clause takes part, and a body that takes its `LIMIT` from a parameter is
/// refused with `0A000` naming the function rather than run without it. A parameter in a subquery
/// is the argument, a body that read a column of its caller is refused with `42703`, and one that
/// deletes in its `WITH` clause is refused with `0A000` and deletes nothing.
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
    assert!(ok(&mut bob, "SELECT id FROM docs").await.is_empty());
    assert_eq!(
        column(&mut root, "SELECT granted('bob') FROM docs ORDER BY id").await,
        some(&["false", "false"])
    );
    refused(&mut root, "SELECT plus_id(1) FROM docs", "42703").await;
    refused(&mut root, "SELECT del()", "0A000").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM victim").await, "3");
    ok(&mut root, "INSERT INTO allowed VALUES ('bob')").await;
    assert_eq!(
        column(&mut bob, "SELECT id FROM docs ORDER BY id").await,
        some(&["1", "2"])
    );
}

/// A parameter used inside a subquery of the body is the argument of the call, never a column of
/// the query that calls the function: a policy calling `granted(current_user)` shows `bob` none of
/// the rows of `alice`, whose name is the only one granted, though the table holds a column named
/// as the parameter.
#[tokio::test]
async fn a_parameter_inside_a_subquery_is_the_argument_not_a_column_of_the_caller() {
    let (engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE docs (id INT, owner TEXT)",
        "INSERT INTO docs VALUES (1, 'alice'), (2, 'bob')",
        "CREATE TABLE grants (who TEXT)",
        "INSERT INTO grants VALUES ('alice')",
        "GRANT SELECT ON docs TO bob",
        "GRANT SELECT ON grants TO bob",
        "CREATE FUNCTION granted(owner TEXT) RETURNS BOOLEAN AS $$ \
         SELECT EXISTS (SELECT 1 FROM grants WHERE who = owner) $$ LANGUAGE sql",
        "CREATE FUNCTION granted_q(owner TEXT) RETURNS BOOLEAN AS $$ \
         SELECT true WHERE EXISTS (SELECT 1 FROM grants WHERE who = owner) $$ LANGUAGE sql",
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pd ON docs FOR SELECT USING (granted(current_user))",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(
        ok(
            &mut root,
            "SELECT granted('bob'), granted('alice'), granted_q('bob')"
        )
        .await,
        vec![vec![
            Some("false".to_owned()),
            Some("true".to_owned()),
            None
        ]]
    );
    for call in ["granted('bob')", "coalesce(granted_q('bob'), false)"] {
        assert_eq!(
            column(&mut root, &format!("SELECT {call} FROM docs ORDER BY id")).await,
            some(&["false", "false"]),
            "{call}"
        );
    }
    let mut bob = open(&engine, "bob").await;
    for extended in [false, true] {
        let rows = run_as(&mut bob, "SELECT id FROM docs", extended)
            .await
            .unwrap();
        assert!(rows.is_empty(), "extended: {extended}: {rows:?}");
    }
    ok(&mut root, "INSERT INTO grants VALUES ('bob')").await;
    assert_eq!(one(&mut bob, "SELECT count(*) FROM docs").await, "2");
}

/// Parameters by name and by position reach subqueries at any depth, in `EXISTS`, `IN`, scalar
/// subqueries, a derived table and a common table expression of the body, inlined or run as a
/// query; a column of a table the body reads wins over a parameter of its name there; an argument
/// that is a column of the caller is read there even where a table of the body has a column of the
/// same name, and a caller column named as a parameter does not take its place.
#[tokio::test]
async fn parameters_reach_nested_subqueries_at_any_depth() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE g (who TEXT, n INT)",
        "INSERT INTO g VALUES ('a', 1), ('b', 2), ('b', 3)",
        "CREATE TABLE callers (who TEXT, k TEXT)",
        "INSERT INTO callers VALUES ('a', 'b'), ('b', 'zz')",
        // depth 2, by name and by position, inlined
        "CREATE FUNCTION e2(k TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM g \
         WHERE n IN (SELECT n FROM g WHERE who = k)) $$ LANGUAGE sql",
        "CREATE FUNCTION e2p(k TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM g \
         WHERE n IN (SELECT n FROM g WHERE who = $1)) $$ LANGUAGE sql",
        // depth 3 in a scalar subquery
        "CREATE FUNCTION s3(k TEXT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM g \
         WHERE n > (SELECT min(n) FROM g WHERE who IN (SELECT who FROM g WHERE who = k))) \
         $$ LANGUAGE sql",
        // a common table expression and a derived table inside a subquery
        "CREATE FUNCTION c2(k TEXT) RETURNS BIGINT AS $$ SELECT (SELECT sum(n) FROM (SELECT n \
         FROM g WHERE who = k AND n >= 0 * length($1)) d) $$ LANGUAGE sql",
        // the same as queries
        "CREATE FUNCTION e2q(k TEXT) RETURNS BOOLEAN AS $$ SELECT true WHERE EXISTS (SELECT 1 \
         FROM g WHERE n IN (SELECT n FROM g WHERE who = k)) $$ LANGUAGE sql",
        "CREATE FUNCTION c2q(k TEXT) RETURNS BIGINT AS $$ WITH m AS (SELECT n FROM g WHERE n IN \
         (SELECT n FROM g WHERE who = $1 AND who = k)) SELECT (SELECT sum(n) FROM m) WHERE true \
         $$ LANGUAGE sql",
        // a column of the body's table named as the caller's
        "CREATE FUNCTION same(x TEXT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM g \
         WHERE g.who = x) $$ LANGUAGE sql",
        // inside a subquery a column of the body's table wins over a parameter of its name
        "CREATE FUNCTION cw(n INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM g \
         WHERE n > 1) $$ LANGUAGE sql",
        "CREATE FUNCTION cwp(n INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM g \
         WHERE n > $1) $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for (call, want) in [
        ("e2('b')", "true"),
        ("e2('zz')", "false"),
        ("e2p('a')", "true"),
        ("e2p('zz')", "false"),
        ("s3('a')", "2"),
        ("s3('b')", "1"),
        ("c2('b')", "5"),
        ("e2q('b')", "true"),
        ("c2q('b')", "5"),
        ("same('b')", "2"),
        ("cw(100)", "2"),
        ("cwp(1)", "2"),
        ("cwp(2)", "1"),
    ] {
        assert_eq!(
            one(&mut root, &format!("SELECT {call}")).await,
            want,
            "{call}"
        );
    }
    assert_eq!(value(&mut root, "SELECT e2q('zz')").await, None);
    // The caller's `who` is the argument; `g` has a `who` of its own.
    assert_eq!(
        column(&mut root, "SELECT same(who) FROM callers ORDER BY who").await,
        some(&["1", "2"])
    );
    assert_eq!(
        column(&mut root, "SELECT e2(k) FROM callers ORDER BY who").await,
        some(&["true", "false"])
    );
    assert_eq!(
        column(&mut root, "SELECT c2q(k) FROM callers ORDER BY who").await,
        vec![Some("5".to_owned()), None]
    );
    // The caller has a column named as the parameter: the argument is what the body reads.
    ok(&mut root, "CREATE TABLE named (k TEXT)").await;
    ok(&mut root, "INSERT INTO named VALUES ('b')").await;
    assert_eq!(one(&mut root, "SELECT e2('zz') FROM named").await, "false");
    assert_eq!(
        one(&mut root, "SELECT count(*) FROM named WHERE e2('a')").await,
        "1"
    );
    // A correlated call: the argument is a column of the enclosing query.
    assert_eq!(
        one(
            &mut root,
            "SELECT count(*) FROM callers c WHERE EXISTS (SELECT 1 FROM named WHERE e2(c.k))"
        )
        .await,
        "1"
    );
}

/// A name in the body that is neither a parameter nor a column of a table the body reads is
/// refused with `42703` when the function is called, wherever the caller has a column of that
/// name, rather than read from the caller.
#[tokio::test]
async fn a_body_never_reads_a_column_of_the_caller() {
    let (engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE g (who TEXT)",
        "INSERT INTO g VALUES ('a')",
        "CREATE TABLE callers (id INT, owner TEXT)",
        "INSERT INTO callers VALUES (1, 'a')",
        "CREATE FUNCTION nested() RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM g \
         WHERE who = owner) $$ LANGUAGE sql",
        "CREATE FUNCTION nested_q() RETURNS BOOLEAN AS $$ SELECT true WHERE EXISTS (SELECT 1 \
         FROM g WHERE who = owner) $$ LANGUAGE sql",
        "CREATE FUNCTION plus_id(x INT) RETURNS INT AS $$ SELECT x + id $$ LANGUAGE sql",
        "CREATE FUNCTION qualified(x INT) RETURNS INT AS $$ SELECT x + callers.id $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for call in ["nested()", "nested_q()", "plus_id(1)", "qualified(1)"] {
        refused(&mut root, &format!("SELECT {call} FROM callers"), "42703").await;
    }
    // As a policy it is refused when made or, if made, when the table is read.
    ok(&mut root, "ALTER TABLE callers ENABLE ROW LEVEL SECURITY").await;
    ok(&mut root, "GRANT SELECT ON callers TO bob").await;
    ok(&mut root, "GRANT SELECT ON g TO bob").await;
    let policy = "CREATE POLICY pc ON callers FOR SELECT USING (nested())";
    if let Err(code) = run(&mut root, policy).await {
        assert_eq!(code, "42703");
    } else {
        let mut bob = open(&engine, "bob").await;
        refused(&mut bob, "SELECT count(*) FROM callers", "42703").await;
    }
}

/// A function whose body is a query, calling a volatile function, runs for each call: two calls in
/// a row give two values, and a common table expression written `AS NOT MATERIALIZED` that calls it
/// is computed once, as for a volatile built-in.
#[tokio::test]
async fn a_volatile_query_body_runs_for_each_call() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE SEQUENCE sq",
        "CREATE FUNCTION nx() RETURNS BIGINT AS $$ SELECT nextval('sq') WHERE true $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(one(&mut root, "SELECT nx()").await, "1");
    assert_eq!(one(&mut root, "SELECT nx()").await, "2");
    assert_eq!(
        one(
            &mut root,
            "WITH c AS NOT MATERIALIZED (SELECT nx() AS v) SELECT a.v = b.v FROM c a, c b"
        )
        .await,
        "true"
    );
}

/// A body cannot modify data, lock rows, or use `FETCH ... WITH TIES` without `ORDER BY`: `0A000`
/// when the function is made.
#[tokio::test]
async fn what_a_body_cannot_hold_is_refused_when_made() {
    let (_engine, mut root) = fresh().await;
    ok(&mut root, "CREATE TABLE victim (a INT)").await;
    ok(&mut root, "INSERT INTO victim VALUES (1), (2)").await;
    for body in [
        "WITH d AS (DELETE FROM victim WHERE a = 1 RETURNING a) SELECT 1",
        "WITH d AS (INSERT INTO victim VALUES (9) RETURNING a) SELECT 1",
        "WITH d AS (UPDATE victim SET a = a + 1 RETURNING a) SELECT (SELECT count(*) FROM d)",
        "SELECT 1 WHERE false FOR UPDATE",
        "SELECT 1 LIMIT 0 FOR UPDATE",
        "SELECT 1 FETCH FIRST 1 ROWS WITH TIES",
    ] {
        refused(
            &mut root,
            &format!("CREATE FUNCTION f() RETURNS BIGINT AS $$ {body} $$ LANGUAGE sql"),
            "0A000",
        )
        .await;
    }
    ok(
        &mut root,
        "CREATE FUNCTION f() RETURNS INT AS $$ SELECT 1 ORDER BY 1 FETCH FIRST 1 ROWS WITH TIES \
         $$ LANGUAGE sql",
    )
    .await;
    assert_eq!(one(&mut root, "SELECT f()").await, "1");
    assert_eq!(one(&mut root, "SELECT count(*) FROM victim").await, "2");
}

/// A parameter as a whole key of `GROUP BY`, `ORDER BY` or `DISTINCT ON`, of any type, is read as
/// its value, and the second argument, separator and `ORDER BY` of an aggregate take parameters.
#[tokio::test]
async fn parameters_as_keys_and_in_every_part_of_an_aggregate() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE FUNCTION gt(k TEXT) RETURNS TEXT AS $$ SELECT k GROUP BY k ORDER BY k $$ \
         LANGUAGE sql",
        "CREATE FUNCTION gb(k BOOLEAN) RETURNS BIGINT AS $$ SELECT count(*) GROUP BY k $$ \
         LANGUAGE sql",
        "CREATE FUNCTION gn(k INT) RETURNS INT AS $$ SELECT k GROUP BY k $$ LANGUAGE sql",
        "CREATE FUNCTION gf(k FLOAT) RETURNS FLOAT AS $$ SELECT k GROUP BY k $$ LANGUAGE sql",
        "CREATE FUNCTION dk(k TEXT) RETURNS TEXT AS $$ SELECT DISTINCT ON (k) k $$ LANGUAGE sql",
        "CREATE FUNCTION co(x FLOAT, y FLOAT) RETURNS FLOAT AS $$ SELECT corr(x, y) $$ \
         LANGUAGE sql",
        "CREATE FUNCTION sa(x TEXT, sep TEXT) RETURNS TEXT AS $$ SELECT string_agg(x, sep) $$ \
         LANGUAGE sql",
        "CREATE FUNCTION ao(x INT, y INT) RETURNS INT[] AS $$ SELECT array_agg(x ORDER BY y) $$ \
         LANGUAGE sql",
        "CREATE FUNCTION inner_key(k INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM \
         (SELECT 1 AS one) s GROUP BY k) $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for (call, want) in [
        ("gt('a')", "a"),
        ("gb(true)", "1"),
        ("gn(-1)", "-1"),
        ("gn(2)", "2"),
        ("gf(1.5)", "1.5"),
        ("dk('x')", "x"),
        ("sa('a', '-')", "a"),
        ("ao(7, 1)::TEXT", "{7}"),
        ("inner_key(2)", "1"),
    ] {
        assert_eq!(
            one(&mut root, &format!("SELECT {call}")).await,
            want,
            "{call}"
        );
    }
    assert_eq!(value(&mut root, "SELECT co(1, 2)").await, None);
    assert_eq!(value(&mut root, "SELECT gt(NULL)").await, None);
}

/// A policy that reads its own table through a function whose body is a query is refused with
/// `42P17`, as when the function is inlined.
#[tokio::test]
async fn a_policy_reading_its_own_table_through_a_query_body_is_refused() {
    let (engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE r (id INT, owner TEXT)",
        "INSERT INTO r VALUES (1, 'bob')",
        "GRANT SELECT ON r TO bob",
        "CREATE FUNCTION rq() RETURNS BOOLEAN AS $$ SELECT true WHERE EXISTS (SELECT 1 FROM r \
         WHERE owner = current_user) $$ LANGUAGE sql",
        "CREATE FUNCTION rf() RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM r \
         WHERE owner = current_user) $$ LANGUAGE sql",
        "ALTER TABLE r ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pr ON r FOR SELECT USING (coalesce(rq(), false))",
    ] {
        ok(&mut root, sql).await;
    }
    let mut bob = open(&engine, "bob").await;
    refused(&mut bob, "SELECT count(*) FROM r", "42P17").await;
    ok(&mut root, "DROP POLICY pr ON r").await;
    ok(&mut root, "CREATE POLICY pf ON r FOR SELECT USING (rf())").await;
    refused(&mut bob, "SELECT count(*) FROM r", "42P17").await;
}

/// An argument that is more than a value read where the call is (an aggregate, a window function,
/// a subquery, a volatile call) is computed once, where the call is, also when the body reads its
/// parameter inside a subquery: an aggregate counts the caller's rows, not the subquery's, and a
/// volatile call runs once per call, not once per row the subquery reads.
#[tokio::test]
async fn an_argument_read_inside_a_subquery_of_the_body_is_computed_where_the_call_is() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE c (v INT, g INT)",
        "INSERT INTO c VALUES (1, 1), (2, 0), (3, 1), (4, 0), (5, 1)",
        "CREATE TABLE one (z INT)",
        "INSERT INTO one VALUES (0)",
        "CREATE SEQUENCE s",
        "CREATE FUNCTION fe(x BIGINT) RETURNS BIGINT AS $$ SELECT (SELECT x FROM one) $$ \
         LANGUAGE sql",
        "CREATE FUNCTION fe1(x BIGINT) RETURNS BIGINT AS $$ SELECT (SELECT $1 FROM one) $$ \
         LANGUAGE sql",
        "CREATE FUNCTION ex(x BIGINT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM one \
         WHERE x > 7) $$ LANGUAGE sql",
        "CREATE FUNCTION distinct_f(x FLOAT) RETURNS BIGINT AS $$ SELECT (SELECT count(DISTINCT \
         x) FROM c) $$ LANGUAGE sql",
        "CREATE FUNCTION distinct_n(x BIGINT) RETURNS BIGINT AS $$ SELECT (SELECT count(DISTINCT \
         x) FROM c) $$ LANGUAGE sql",
        "CREATE TABLE names (who TEXT)",
        "INSERT INTO names VALUES ('a')",
        "CREATE FUNCTION named(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
         names WHERE who = owner) $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for f in ["fe", "fe1"] {
        assert_eq!(
            column(&mut root, &format!("SELECT {f}(max(v)) FROM c")).await,
            some(&["5"]),
            "{f}"
        );
        assert_eq!(
            column(&mut root, &format!("SELECT {f}(count(*)) FROM c")).await,
            some(&["5"]),
            "{f}"
        );
        assert_eq!(
            ok(
                &mut root,
                &format!("SELECT g, {f}(sum(v)) FROM c GROUP BY g ORDER BY g")
            )
            .await,
            vec![some(&["0", "6"]), some(&["1", "9"])],
            "{f}"
        );
        assert_eq!(
            column(
                &mut root,
                &format!("SELECT {f}(sum(v) OVER (ORDER BY v)) FROM c ORDER BY v")
            )
            .await,
            some(&["1", "3", "6", "10", "15"]),
            "{f}"
        );
        assert_eq!(
            column(
                &mut root,
                &format!("SELECT count(*) FROM c HAVING {f}(max(v)) = 5")
            )
            .await,
            some(&["5"]),
            "{f}"
        );
        assert_eq!(
            column(&mut root, &format!("SELECT {f}((SELECT max(v) FROM c))")).await,
            some(&["5"]),
            "{f}"
        );
    }
    assert_eq!(
        ok(
            &mut root,
            "SELECT g, ex(sum(v)) FROM c GROUP BY g ORDER BY g"
        )
        .await,
        vec![some(&["0", "false"]), some(&["1", "true"])]
    );
    // A subquery that finds no row gives a NULL of its type.
    assert_eq!(
        value(&mut root, "SELECT fe((SELECT max(v) FROM c WHERE v > 9))").await,
        None
    );
    assert_eq!(
        ok(
            &mut root,
            "SELECT named((SELECT max(who) FROM names)), named((SELECT max(who) FROM names \
             WHERE false))"
        )
        .await,
        vec![some(&["true", "false"])]
    );
    // A column is still read row by row.
    assert_eq!(
        column(&mut root, "SELECT fe(v) FROM c ORDER BY 1").await,
        some(&["1", "2", "3", "4", "5"])
    );
    // A volatile argument is one value for the whole call.
    assert_eq!(one(&mut root, "SELECT distinct_f(random())").await, "1");
    assert_eq!(one(&mut root, "SELECT distinct_n(nextval('s'))").await, "1");
    assert_eq!(one(&mut root, "SELECT nextval('s')").await, "2");
    // A set-returning function is refused in an argument, as for a built-in.
    refused(&mut root, "SELECT fe(generate_series(1, 3))", "0A000").await;
    refused(&mut root, "SELECT abs(generate_series(1, 3))", "0A000").await;
}

/// Inside a subquery of a body, a column named like a parameter is the column wherever it is read:
/// as a sort key, a grouping key, a `DISTINCT ON` key and as an output name, at any depth. A name
/// no column answers there is the parameter, and as a whole key it is read as its value.
#[tokio::test]
async fn a_column_named_like_a_parameter_is_the_column_in_every_clause_of_a_subquery() {
    let (_engine, mut root) = fresh().await;
    ok(&mut root, "CREATE TABLE h (k INT, v INT)").await;
    ok(&mut root, "INSERT INTO h VALUES (1, 10), (2, 20), (2, 30)").await;
    for (function, body, want) in [
        (
            "oa(x INT) RETURNS INT",
            "SELECT (SELECT v AS x FROM h ORDER BY x DESC LIMIT 1)",
            "30",
        ),
        (
            "oa2(x INT) RETURNS INT",
            "SELECT (SELECT m FROM (SELECT v AS x, v AS m FROM h ORDER BY x DESC LIMIT 1) s)",
            "30",
        ),
        (
            "gbk(k INT) RETURNS BIGINT",
            "SELECT (SELECT count(*) FROM (SELECT k FROM h GROUP BY k) s)",
            "2",
        ),
        (
            "gbk2(k INT) RETURNS BIGINT",
            "SELECT (SELECT max(c) FROM (SELECT k, count(*) AS c FROM h GROUP BY k) s)",
            "2",
        ),
        (
            "gbk3(k INT) RETURNS BIGINT",
            "SELECT (SELECT count(*) FROM (SELECT n FROM (SELECT k AS n FROM h GROUP BY k) s1) \
             s2)",
            "2",
        ),
        (
            "obk(k INT) RETURNS INT",
            "SELECT (SELECT v FROM h ORDER BY k DESC, v LIMIT 1)",
            "20",
        ),
        (
            "obk2(k INT) RETURNS INT",
            "SELECT (SELECT w FROM (SELECT v AS w FROM h ORDER BY k DESC, v LIMIT 1) s)",
            "20",
        ),
        (
            "dok(k INT) RETURNS BIGINT",
            "SELECT (SELECT count(*) FROM (SELECT DISTINCT ON (k) k, v FROM h ORDER BY k, v) s)",
            "2",
        ),
        (
            "ox(x INT) RETURNS INT",
            "SELECT (SELECT v FROM h ORDER BY x, v DESC LIMIT 1)",
            "30",
        ),
        (
            "gx(x INT) RETURNS BIGINT",
            "SELECT (SELECT count(*) FROM (SELECT x AS a, count(*) FROM h GROUP BY x) s)",
            "1",
        ),
        (
            "dx(x INT) RETURNS BIGINT",
            "SELECT (SELECT count(*) FROM (SELECT DISTINCT ON (x) v FROM h ORDER BY x, v) s)",
            "1",
        ),
    ] {
        ok(
            &mut root,
            &format!("CREATE FUNCTION {function} AS $$ {body} $$ LANGUAGE sql"),
        )
        .await;
        let name = &function[..function.find('(').unwrap()];
        for arg in ["1", "2"] {
            assert_eq!(
                one(&mut root, &format!("SELECT {name}({arg})")).await,
                want,
                "{name}({arg})"
            );
        }
    }
}

/// A body reads the tables of the database: a common table expression of the query that calls
/// the function, named like one of them, does not take its place, in either form of body and at
/// any depth. An argument still reads the caller's.
#[tokio::test]
async fn a_body_does_not_read_a_common_table_expression_of_the_caller() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE grants (who TEXT)",
        "INSERT INTO grants VALUES ('alice')",
        "CREATE TABLE one (z INT)",
        "INSERT INTO one VALUES (0)",
        "CREATE FUNCTION granted(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 \
         FROM grants WHERE who = owner) $$ LANGUAGE sql",
        "CREATE FUNCTION granted2(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 \
         FROM one WHERE EXISTS (SELECT 1 FROM grants WHERE who = $1)) $$ LANGUAGE sql",
        "CREATE FUNCTION granted_q(owner TEXT) RETURNS BOOLEAN AS $$ SELECT true WHERE EXISTS \
         (SELECT 1 FROM grants WHERE who = owner) $$ LANGUAGE sql",
        "CREATE FUNCTION plain(x BIGINT) RETURNS BIGINT AS $$ SELECT x $$ LANGUAGE sql",
        "CREATE FUNCTION nested(x BIGINT) RETURNS BIGINT AS $$ SELECT (SELECT x FROM one) $$ \
         LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    let cte = "WITH grants AS (SELECT 'bob'::TEXT AS who)";
    for query in [
        "SELECT granted('bob'), granted2('bob'), coalesce(granted_q('bob'), false)",
        "SELECT (SELECT granted('bob')), (SELECT granted2('bob') FROM one), (SELECT \
         coalesce(granted_q('bob'), false) FROM one)",
    ] {
        assert_eq!(
            ok(&mut root, &format!("{cte} {query}")).await,
            vec![some(&["false", "false", "false"])],
            "{query}"
        );
    }
    assert_eq!(
        ok(
            &mut root,
            &format!(
                "{cte}, x AS (SELECT granted('bob') AS a, granted2('bob') AS b FROM grants) \
                 SELECT a, b FROM x"
            )
        )
        .await,
        vec![some(&["false", "false"])]
    );
    assert_eq!(
        ok(
            &mut root,
            "WITH w AS (SELECT 'alice'::TEXT AS n) SELECT granted(n), granted2(n) FROM w"
        )
        .await,
        vec![some(&["true", "true"])]
    );
    assert_eq!(
        ok(
            &mut root,
            "WITH c AS (SELECT 7 AS v) SELECT plain((SELECT max(v) FROM c)), nested((SELECT \
             max(v) FROM c))"
        )
        .await,
        vec![some(&["7", "7"])]
    );
}

/// A name qualified with the function's own name (`f.x`) is the parameter `x`, also inside a
/// subquery where a column has the same name, in either form of body, unless a relation or an
/// alias named `f` is in scope there: the relation wins.
#[tokio::test]
async fn a_parameter_qualified_with_the_function_name_is_the_parameter() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE grants (who TEXT, owner TEXT)",
        "INSERT INTO grants VALUES ('alice', 'alice')",
        "CREATE TABLE one (z INT)",
        "INSERT INTO one VALUES (0)",
        "CREATE FUNCTION addq(x INT) RETURNS INT AS $$ SELECT addq.x + 1 $$ LANGUAGE sql",
        "CREATE FUNCTION mayq(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
         grants WHERE who = mayq.owner) $$ LANGUAGE sql",
        "CREATE FUNCTION mayq2(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
         one WHERE EXISTS (SELECT 1 FROM grants WHERE who = MAYQ2.owner)) $$ LANGUAGE sql",
        "CREATE FUNCTION mayqq(owner TEXT) RETURNS BOOLEAN AS $$ SELECT true WHERE EXISTS \
         (SELECT 1 FROM grants WHERE who = mayqq.owner) $$ LANGUAGE sql",
        "CREATE FUNCTION may(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
         grants WHERE who = owner) $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(one(&mut root, "SELECT addq(1)").await, "2");
    assert_eq!(
        ok(
            &mut root,
            "SELECT mayq('bob'), mayq('alice'), mayq2('bob'), mayq2('alice'), \
             coalesce(mayqq('bob'), false), mayqq('alice')"
        )
        .await,
        vec![some(&["false", "true", "false", "true", "false", "true"])]
    );
    // Unqualified, the column of the same name is read.
    assert_eq!(one(&mut root, "SELECT may('bob')").await, "true");

    // A relation or an alias named like the function is the relation, at depth 1 and 2, and a
    // quoted name keeps its case.
    for sql in [
        "CREATE TABLE orders (id INT, customer INT)",
        "INSERT INTO orders VALUES (1, 1), (2, 1), (3, 2)",
        "CREATE FUNCTION o(customer INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM \
         orders o WHERE o.customer = $1) $$ LANGUAGE sql",
        "CREATE FUNCTION o2(customer INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM one \
         WHERE EXISTS (SELECT 1 FROM orders o2 WHERE o2.customer = $1)) $$ LANGUAGE sql",
        "CREATE FUNCTION orders(customer INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM \
         orders WHERE orders.customer = $1) $$ LANGUAGE sql",
        "CREATE FUNCTION \"CntFor\"(c INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM \
         orders WHERE customer = \"CntFor\".c) + \"CntFor\".c - c $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(
        ok(
            &mut root,
            "SELECT o(1), o(2), o(3), o2(1), o2(3), orders(1), orders(2), orders(3), \
             \"CntFor\"(1), \"CntFor\"(3)"
        )
        .await,
        vec![some(&["2", "1", "0", "1", "0", "2", "1", "0", "2", "0"])]
    );
}

/// A policy calling a function that reads a table under an alias named like the function reads
/// the table, not the parameter: a role sees only the rows the table grants it.
#[tokio::test]
async fn an_alias_named_like_the_function_is_the_alias_in_a_policy() {
    let (engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE members (team INT, usr TEXT)",
        "INSERT INTO members VALUES (1, 'bob'), (2, 'alice')",
        "CREATE TABLE team_docs (team INT, body TEXT)",
        "INSERT INTO team_docs VALUES (1, 'bob team doc'), (2, 'alice team secret')",
        "GRANT SELECT ON members TO bob",
        "GRANT SELECT ON team_docs TO bob",
        "CREATE FUNCTION member2(team INT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
         members member2 WHERE member2.team = $1 AND member2.usr = current_user) $$ \
         LANGUAGE sql",
        "ALTER TABLE team_docs ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON team_docs FOR SELECT USING (member2(team))",
    ] {
        ok(&mut root, sql).await;
    }
    let mut bob = open(&engine, "bob").await;
    assert_eq!(
        column(&mut bob, "SELECT body FROM team_docs ORDER BY team").await,
        some(&["bob team doc"])
    );
    assert_eq!(
        ok(&mut bob, "SELECT member2(1), member2(2)").await,
        vec![some(&["true", "false"])]
    );
}

/// A recursive common table expression of the calling query, named like a table the body reads,
/// does not take its place, in either form of body and at depth 1 and 2, nor through a policy.
#[tokio::test]
async fn a_recursive_common_table_expression_of_the_caller_is_not_read_by_a_body() {
    let (engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE r (n INT)",
        "INSERT INTO r VALUES (100)",
        "CREATE FUNCTION mr(x INT) RETURNS INT AS $$ SELECT (SELECT max(n) FROM r) + x - x $$ \
         LANGUAGE sql",
        "CREATE FUNCTION mr0() RETURNS INT AS $$ SELECT (SELECT max(n) FROM r) $$ LANGUAGE sql",
        "CREATE FUNCTION mr2() RETURNS INT AS $$ SELECT (SELECT (SELECT max(n) FROM r) WHERE \
         EXISTS (SELECT 1 FROM r)) $$ LANGUAGE sql",
        "CREATE FUNCTION mrq(x INT) RETURNS INT AS $$ SELECT x + (SELECT max(n) FROM r) - x \
         WHERE true $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for call in [
        "mr(n)",
        "mr0()",
        "mr2()",
        "mrq(n)",
        "(SELECT mr0())",
        "(SELECT mr2())",
    ] {
        assert_eq!(
            column(
                &mut root,
                &format!(
                    "WITH RECURSIVE r(n, m) AS (SELECT 1, 100 UNION ALL SELECT n + 1, {call} \
                     FROM r WHERE n < 3) SELECT m FROM r ORDER BY n"
                )
            )
            .await,
            some(&["100", "100", "100"]),
            "{call}"
        );
    }
    // The query's own reference to its working table is still the working table.
    assert_eq!(
        column(
            &mut root,
            "WITH RECURSIVE r(n, m) AS (SELECT 1, 0 UNION ALL SELECT n + 1, (SELECT max(n) FROM \
             r) FROM r WHERE n < 3) SELECT m FROM r ORDER BY n"
        )
        .await,
        some(&["0", "1", "2"])
    );
    for sql in [
        "CREATE TABLE grants (who TEXT)",
        "INSERT INTO grants VALUES ('alice')",
        "CREATE TABLE docs (id INT, secret TEXT)",
        "INSERT INTO docs VALUES (1, 's1'), (2, 's2')",
        "GRANT SELECT ON grants TO bob",
        "GRANT SELECT ON docs TO bob",
        "CREATE FUNCTION granted(w TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
         grants WHERE who = w) $$ LANGUAGE sql",
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON docs FOR SELECT USING (granted(current_user))",
    ] {
        ok(&mut root, sql).await;
    }
    let mut bob = open(&engine, "bob").await;
    assert_eq!(
        column(
            &mut bob,
            "WITH RECURSIVE grants(who) AS (SELECT 'bob'::TEXT UNION SELECT d.secret FROM docs d, \
             grants g) SELECT who FROM grants"
        )
        .await,
        some(&["bob"])
    );
}

/// A call whose argument is a call of an inlined function over a column is inlined too, and a
/// body that reads a parameter only outside its subqueries is inlined whatever the argument; a
/// call run per row gives what the inlined call would, also for a body that is a query.
#[tokio::test]
async fn calls_inlined_or_run_per_row_give_the_same_values() {
    let (_engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE grants (who TEXT)",
        "INSERT INTO grants VALUES ('bob')",
        "CREATE TABLE t (id INT, owner TEXT)",
        "INSERT INTO t VALUES (1, 'bob'), (2, 'alice'), (3, 'bob')",
        "CREATE FUNCTION ident(x TEXT) RETURNS TEXT AS $$ SELECT x $$ LANGUAGE sql",
        "CREATE FUNCTION allowed_o(o TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
         grants WHERE who = o) $$ LANGUAGE sql",
        "CREATE FUNCTION allowed_q(o TEXT) RETURNS BOOLEAN AS $$ SELECT true WHERE EXISTS \
         (SELECT 1 FROM grants WHERE who = o) $$ LANGUAGE sql",
        "CREATE FUNCTION outside(o TEXT) RETURNS BOOLEAN AS $$ SELECT o = 'bob' OR EXISTS \
         (SELECT 1 FROM grants WHERE who = 'nobody') $$ LANGUAGE sql",
        "CREATE FUNCTION fact(n INT) RETURNS INT AS $$ SELECT CASE WHEN n <= 1 THEN 1 ELSE n * \
         fact(n - 1) END WHERE true $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for filter in [
        "allowed_o(owner)",
        "allowed_o(ident(owner))",
        "allowed_o(CASE WHEN id > 0 THEN owner END)",
        "allowed_o(CASE WHEN id > 0 THEN (SELECT owner) END)",
        "coalesce(allowed_q(owner), false)",
        "coalesce(allowed_q(ident(owner)), false)",
        "outside(ident(owner))",
        "outside((SELECT max(who) FROM grants WHERE who = owner))",
    ] {
        assert_eq!(
            column(
                &mut root,
                &format!("SELECT id FROM t WHERE {filter} ORDER BY id")
            )
            .await,
            some(&["1", "3"]),
            "{filter}"
        );
    }
    // A body that calls its own function is refused, as when it is inlined.
    refused(&mut root, "SELECT fact(5)", "54000").await;
}

/// A column of a table the body reads named like a position (`"$1"`) is that column, never the
/// argument, whichever way the call runs: inlined, per row over its argument values, as a query,
/// or through a common table expression; a body naming such a column that no table has is
/// refused. A policy over such a function grants what its table says.
#[tokio::test]
async fn a_column_named_like_a_position_is_never_the_argument() {
    let (engine, mut root) = fresh().await;
    for sql in [
        "CREATE TABLE cap (\"$1\" INT, v INT)",
        "INSERT INTO cap VALUES (5, 1), (5, 2), (7, 2)",
        "CREATE TABLE cap2 (\"$2\" INT, v INT)",
        "INSERT INTO cap2 VALUES (9, 1)",
        "CREATE TABLE nocap (v INT)",
        "INSERT INTO nocap VALUES (1)",
        "CREATE FUNCTION idi(x INT) RETURNS INT AS $$ SELECT x $$ LANGUAGE sql",
        "CREATE FUNCTION gcap(a INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM cap WHERE \
         v = a) $$ LANGUAGE sql",
        "CREATE FUNCTION gcap1(a INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM cap \
         WHERE v = $1) $$ LANGUAGE sql",
        "CREATE FUNCTION gcapq(a INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM cap \
         WHERE v = a) WHERE true $$ LANGUAGE sql",
        "CREATE FUNCTION gcapw(a INT) RETURNS BIGINT AS $$ WITH c AS (SELECT 1 AS k) SELECT \
         (SELECT count(*) FROM cap WHERE v = a) $$ LANGUAGE sql",
        "CREATE FUNCTION gcap5(a INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM cap \
         WHERE \"$1\" = 5 AND v = a) $$ LANGUAGE sql",
        "CREATE FUNCTION g2(a INT, b INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM cap2 \
         WHERE v = b) $$ LANGUAGE sql",
        "CREATE FUNCTION ncap(a INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM nocap \
         WHERE \"$1\" = a) $$ LANGUAGE sql",
        "CREATE FUNCTION ncapq(a INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) FROM nocap \
         WHERE \"$1\" = a) WHERE true $$ LANGUAGE sql",
        "CREATE FUNCTION ncapw(a INT) RETURNS BIGINT AS $$ WITH c AS (SELECT 1 AS k) SELECT \
         (SELECT count(*) FROM nocap WHERE \"$1\" = a) $$ LANGUAGE sql",
    ] {
        ok(&mut root, sql).await;
    }
    for (sql, want) in [
        (
            "SELECT gcap(2), gcap((SELECT 2)), gcap(idi(2)), gcap(max(v)) FROM cap",
            ["2", "2", "2", "2"],
        ),
        (
            "SELECT gcap1(2), gcap1((SELECT 2)), gcapq(2), gcapq((SELECT 2)) FROM cap LIMIT 1",
            ["2", "2", "2", "2"],
        ),
        (
            "SELECT gcapw(2), gcapw((SELECT 2)), gcap5((SELECT 2)), gcap5(max(v)) FROM cap",
            ["2", "2", "1", "1"],
        ),
        (
            "SELECT g2(0, 1), g2((SELECT 0), 1), g2((SELECT 0), (SELECT 1)), g2(0, (SELECT 9))",
            ["1", "1", "1", "0"],
        ),
    ] {
        assert_eq!(ok(&mut root, sql).await, vec![some(&want)], "{sql}");
    }
    for sql in [
        "SELECT ncap(1)",
        "SELECT ncap((SELECT 1))",
        "SELECT ncap(max(v)) FROM nocap",
        "SELECT ncapq(1)",
        "SELECT ncapq((SELECT 1))",
        "SELECT ncapw(1)",
    ] {
        refused(&mut root, sql, "42703").await;
    }
    for sql in [
        "CREATE TABLE secrets (id INT, owner TEXT, body TEXT)",
        "INSERT INTO secrets VALUES (1, 'bob', 'bob note'), (2, 'alice', 'alice secret'), \
         (3, 'carol', 'carol secret')",
        "GRANT SELECT ON secrets TO bob",
        "CREATE TABLE shared_with (owner TEXT, reader TEXT)",
        "INSERT INTO shared_with VALUES ('bob', 'bob')",
        "GRANT SELECT ON shared_with TO bob",
        "CREATE FUNCTION may_read(o TEXT) RETURNS BOOLEAN AS $$ SELECT true WHERE EXISTS \
         (SELECT 1 FROM shared_with s WHERE s.owner = o AND s.reader = current_user) $$ \
         LANGUAGE sql",
        "ALTER TABLE secrets ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON secrets FOR SELECT USING (coalesce(may_read(owner), false))",
    ] {
        ok(&mut root, sql).await;
    }
    let mut bob = open(&engine, "bob").await;
    let bobs = some(&["bob note"]);
    assert_eq!(
        column(&mut bob, "SELECT body FROM secrets ORDER BY id").await,
        bobs
    );
    ok(&mut root, "ALTER TABLE shared_with ADD COLUMN \"$1\" TEXT").await;
    for reader in ["bob", "carol"] {
        ok(
            &mut root,
            &format!("UPDATE shared_with SET \"$1\" = '{reader}'"),
        )
        .await;
        assert_eq!(
            column(&mut bob, "SELECT body FROM secrets ORDER BY id").await,
            bobs,
            "{reader}"
        );
    }
}

/// The notices `sql` raises on `conn`, which must not refuse it.
async fn notices_of(conn: &mut wire_session::Conn, sql: &str) -> Vec<String> {
    wire_session::send(
        conn,
        nusadb_wire::FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut raised = Vec::new();
    loop {
        match wire_session::next(conn).await {
            nusadb_wire::BackendMessage::NoticeResponse { message, .. } => raised.push(message),
            nusadb_wire::BackendMessage::Error { code, .. } => panic!("`{sql}`: {code}"),
            nusadb_wire::BackendMessage::ReadyForQuery(_) => return raised,
            _ => {},
        }
    }
}

/// Making a function whose body reads, inside a subquery, a column named like one of its
/// parameters raises a notice saying the column is read there and how to read the parameter.
#[tokio::test]
async fn making_a_function_says_when_a_column_takes_the_place_of_a_parameter() {
    let (engine, _) = fresh().await;
    // Protocol minor 3 receives the notices a statement raises.
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(nusadb_wire::handle_client(server, Arc::clone(&engine)));
    let mut root = nusadb_wire::Connection::new(client);
    wire_session::send(
        &mut root,
        nusadb_wire::FrontendMessage::Startup {
            major: 1,
            minor: 3,
            user: ROOT.to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    while !matches!(
        wire_session::next(&mut root).await,
        nusadb_wire::BackendMessage::ReadyForQuery(_)
    ) {}
    ok(&mut root, "CREATE TABLE grants (who TEXT, owner TEXT)").await;
    ok(&mut root, "CREATE TABLE orders (id INT, customer INT)").await;
    // What a notice must name: the parameter, how to read it, and whether `function.parameter`
    // is offered, which it is not where a relation has the function's name.
    let may = Some(("\"owner\"", "$1", Some("may.owner")));
    for (sql, warned) in [
        (
            "CREATE FUNCTION may(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
             grants WHERE who = owner) $$ LANGUAGE sql",
            may,
        ),
        (
            "CREATE FUNCTION may1(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 \
             FROM grants WHERE who = $1) $$ LANGUAGE sql",
            None,
        ),
        (
            "CREATE FUNCTION mayq(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 \
             FROM grants WHERE who = mayq.owner) $$ LANGUAGE sql",
            None,
        ),
        (
            "CREATE FUNCTION other(z TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS (SELECT 1 FROM \
             grants WHERE who = z) $$ LANGUAGE sql",
            None,
        ),
        // A function calling one whose parameter a column takes the place of is not warned.
        (
            "CREATE FUNCTION caller1(x TEXT) RETURNS BOOLEAN AS $$ SELECT may(x) $$ LANGUAGE sql",
            None,
        ),
        (
            "CREATE FUNCTION caller2(id INT) RETURNS BOOLEAN AS $$ SELECT may('a') AND id > 0 $$ \
             LANGUAGE sql",
            None,
        ),
        (
            "CREATE FUNCTION caller3(z INT, owner TEXT) RETURNS BOOLEAN AS $$ SELECT may(owner) \
             $$ LANGUAGE sql",
            None,
        ),
        (
            "CREATE OR REPLACE FUNCTION may(owner TEXT) RETURNS BOOLEAN AS $$ SELECT EXISTS \
             (SELECT 1 FROM grants WHERE who = owner) $$ LANGUAGE sql",
            may,
        ),
        // `orders.customer` would read the table here: only the position or a rename is offered.
        (
            "CREATE FUNCTION orders(customer INT) RETURNS BIGINT AS $$ SELECT (SELECT count(*) \
             FROM orders WHERE orders.customer = customer) $$ LANGUAGE sql",
            Some(("\"customer\"", "$1", None)),
        ),
    ] {
        let raised = notices_of(&mut root, sql).await;
        let Some((name, position, qualified)) = warned else {
            assert!(raised.is_empty(), "{sql}: {raised:?}");
            continue;
        };
        assert_eq!(raised.len(), 1, "{sql}: {raised:?}");
        let message = &raised[0];
        assert!(
            message.contains(&format!("{name} inside a subquery reads the column"))
                && message.contains(&format!("write {position}"))
                && message.contains("or rename it"),
            "{message}"
        );
        match qualified {
            Some(qualified) => assert!(message.contains(qualified), "{message}"),
            None => assert!(!message.contains("orders.customer"), "{message}"),
        }
    }
}
