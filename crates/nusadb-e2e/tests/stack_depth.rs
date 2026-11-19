//! Recursion through functions, triggers and views, and nesting composed across views, CTEs,
//! derived tables and subqueries: each statement is answered, or refused with `54001` ("stack depth
//! limit exceeded") once it needs more stack than a statement runs on, and the session goes on.
//!
//! The server runs in the test's own process, so these tests also show that no statement here
//! runs its thread out of stack: one that did would end the test run.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused, run_as};

/// `sql` is refused with `54001` over both protocols, saying the stack ran low.
async fn out_of_stack(conn: &mut Conn, sql: &str) {
    for extended in [false, true] {
        match run_as(conn, sql, extended).await {
            Err(code) => assert_eq!(code, "54001", "`{sql}` (extended: {extended})"),
            Ok(rows) => panic!("`{sql}` should be refused with 54001, got {rows:?}"),
        }
    }
    assert_eq!(one(conn, "SELECT 1").await, "1");
}

/// A function recursing through `k` nested `IF`s on each call.
fn recursive_function(name: &str, k: usize) -> String {
    format!(
        "CREATE FUNCTION {name}(n INT) RETURNS INT LANGUAGE nusascript AS $$BEGIN \
         IF n <= 0 THEN RETURN 0; END IF; {}RETURN {name}(n - 1) + 1;{} RETURN 0; END$$",
        "IF n > 0 THEN ".repeat(k),
        " END IF;".repeat(k)
    )
}

/// Recursion is bounded by the stack, not by a count of calls: a function nesting ten blocks per
/// call recurses past sixty-four calls, and a runaway one is refused with `54001`.
#[tokio::test]
async fn recursion_is_bounded_by_the_stack() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, &recursive_function("ten", 10)).await;
    for n in [64, 200] {
        assert_eq!(one(root, &format!("SELECT ten({n})")).await, n.to_string());
    }
    out_of_stack(root, "SELECT ten(100000)").await;
    ok(root, &recursive_function("ninety_six", 96)).await;
    assert_eq!(one(root, "SELECT ninety_six(40)").await, "40");
    out_of_stack(root, "SELECT ninety_six(100000)").await;
    // Through a query each level runs, and through a view each level reads.
    ok(root, "CREATE TABLE one (a INT)").await;
    ok(root, "INSERT INTO one VALUES (1)").await;
    ok(
        root,
        "CREATE FUNCTION through(n INT) RETURNS INT LANGUAGE nusascript AS $$BEGIN \
         IF n <= 0 THEN RETURN 0; END IF; \
         RETURN (SELECT max(x) FROM (SELECT through(n - 1) + a AS x FROM one) s); END$$",
    )
    .await;
    assert_eq!(one(root, "SELECT through(50)").await, "50");
    out_of_stack(root, "SELECT through(100000)").await;
    ok(root, "CREATE VIEW reads_one AS SELECT a FROM one").await;
    ok(
        root,
        "CREATE FUNCTION over_view(n INT) RETURNS INT LANGUAGE nusascript AS $$BEGIN \
         IF n <= 0 THEN RETURN 0; END IF; \
         RETURN (SELECT max(a) FROM reads_one) + over_view(n - 1); END$$",
    )
    .await;
    assert_eq!(one(root, "SELECT over_view(50)").await, "50");
    out_of_stack(root, "SELECT over_view(100000)").await;
    // A procedure calling itself.
    ok(root, "CREATE TABLE calls (a INT)").await;
    ok(
        root,
        "CREATE PROCEDURE spin() AS $$ INSERT INTO calls VALUES (1); CALL spin() $$",
    )
    .await;
    refused(root, "CALL spin()", "54001").await;
    assert_eq!(one(root, "SELECT count(*) FROM calls").await, "0");
}

/// A trigger that fires itself again is bounded by the stack: a cascade of sixty-four levels, each
/// running a body nested ten blocks deep, completes, and a runaway one is refused with `54001` and
/// leaves nothing behind.
#[tokio::test]
async fn trigger_cascades_are_bounded_by_the_stack() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE tr (a INT)").await;
    ok(root, "CREATE TABLE stop_at (n INT)").await;
    ok(root, "INSERT INTO stop_at VALUES (64)").await;
    ok(
        root,
        &format!(
            "CREATE FUNCTION again() RETURNS trigger LANGUAGE nusascript AS $$BEGIN \
             IF NEW.a < (SELECT max(n) FROM stop_at) THEN {}INSERT INTO tr VALUES (NEW.a + 1);{} \
             END IF; RETURN NEW; END$$",
            "IF NEW.a > 0 THEN ".repeat(10),
            " END IF;".repeat(10)
        ),
    )
    .await;
    ok(
        root,
        "CREATE TRIGGER again AFTER INSERT ON tr FOR EACH ROW EXECUTE FUNCTION again()",
    )
    .await;
    ok(root, "INSERT INTO tr VALUES (1)").await;
    assert_eq!(one(root, "SELECT count(*) FROM tr").await, "64");
    ok(root, "DELETE FROM tr").await;
    ok(root, "UPDATE stop_at SET n = 1000000").await;
    out_of_stack(root, "INSERT INTO tr VALUES (1)").await;
    assert_eq!(one(root, "SELECT count(*) FROM tr").await, "0");
}

/// Nesting composed across views, derived tables, subqueries and CTEs is answered as deep as the
/// stack holds, and refused with `54001` past it.
#[tokio::test]
async fn nesting_composed_across_definitions_is_answered_or_refused() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE vt (a INT)").await;
    ok(root, "INSERT INTO vt VALUES (1)").await;
    // Views over views, each a few derived tables deep.
    let derived = |k: usize, inner: &str| {
        format!("{}{inner}{}", "(SELECT a FROM ".repeat(k), ") s".repeat(k))
    };
    ok(root, "CREATE VIEW v0 AS SELECT a FROM vt").await;
    for i in 1..=100 {
        ok(
            root,
            &format!(
                "CREATE VIEW v{i} AS SELECT a FROM {}",
                derived(3, &format!("v{}", i - 1))
            ),
        )
        .await;
    }
    assert_eq!(one(root, "SELECT count(*) FROM v100").await, "1");
    // The same depth again under the outermost view: refused once the stack runs low, wherever
    // that is, and never past it.
    let mut deepest = String::from("v100");
    let mut answered = true;
    for _ in 0..40 {
        deepest = derived(50, &deepest);
        match run_as(root, &format!("SELECT count(*) FROM {deepest}"), false).await {
            Ok(rows) => {
                assert!(answered, "answered after a refusal");
                assert_eq!(rows[0][0].as_deref(), Some("1"));
            },
            Err(code) => {
                assert!(code == "54001", "{code}");
                answered = false;
            },
        }
    }
    assert!(!answered, "two thousand more levels should not fit");
    // Nested scalar subqueries over the view chain.
    assert_eq!(
        one(
            root,
            &format!(
                "SELECT {}max(a) FROM v50{}",
                "(SELECT ".repeat(200),
                ")".repeat(200)
            )
        )
        .await,
        "1"
    );
    // A chain of SQL functions, each reading the one before, inlined into the statement.
    ok(
        root,
        "CREATE FUNCTION f0(x INT) RETURNS INT LANGUAGE sql AS 'SELECT x + 1'",
    )
    .await;
    for i in 1..200 {
        ok(
            root,
            &format!(
                "CREATE FUNCTION f{i}(x INT) RETURNS INT LANGUAGE sql AS 'SELECT f{}(x) + 1'",
                i - 1
            ),
        )
        .await;
    }
    assert_eq!(one(root, "SELECT f199(0)").await, "200");
    // A SQL function cannot call itself: it is inlined where it is called.
    ok(
        root,
        "CREATE OR REPLACE FUNCTION f0(x INT) RETURNS INT LANGUAGE sql AS 'SELECT f5(x) + 1'",
    )
    .await;
    refused(root, "SELECT f10(0)", "54000").await;
    // A view made to read itself through another is refused, not inlined forever.
    ok(root, "CREATE VIEW cyc_a AS SELECT a FROM vt").await;
    ok(root, "CREATE VIEW cyc_b AS SELECT a FROM cyc_a").await;
    ok(root, "CREATE OR REPLACE VIEW cyc_a AS SELECT a FROM cyc_b").await;
    refused(root, "SELECT * FROM cyc_a", "42P17").await;
    assert_eq!(one(root, "SELECT count(*) FROM v100").await, "1");
}

/// Statements nested in their text up to the bound are answered; past it they are refused before
/// anything is built.
#[tokio::test]
async fn deeply_nested_statements_are_answered_up_to_the_bound() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for (sql, want) in [
        (
            format!("SELECT {}1{}", "(".repeat(900), ")".repeat(900)),
            "1",
        ),
        (
            format!(
                "SELECT {}",
                std::iter::repeat_n("1", 900)
                    .collect::<Vec<_>>()
                    .join(" + ")
            ),
            "900",
        ),
        (
            format!("SELECT {}1{}", "abs(".repeat(900), ")".repeat(900)),
            "1",
        ),
        (
            format!(
                "SELECT {}1{}",
                "CASE WHEN 1 = 1 THEN ".repeat(500),
                " END".repeat(500)
            ),
            "1",
        ),
        (
            format!("SELECT {}1{}", "(SELECT ".repeat(400), ")".repeat(400)),
            "1",
        ),
        (
            format!(
                "SELECT a FROM {}(SELECT 1 AS a) s0{}",
                "(SELECT a FROM ".repeat(400),
                ") s".repeat(400)
            ),
            "1",
        ),
    ] {
        for extended in [false, true] {
            let rows = run_as(root, &sql, extended)
                .await
                .unwrap_or_else(|code| panic!("`{}` refused with {code}", &sql[..40]));
            assert_eq!(rows[0][0].as_deref(), Some(want), "{}", &sql[..40]);
        }
    }
    refused(
        root,
        &format!("SELECT {}1{}", "(".repeat(1001), ")".repeat(1001)),
        "54001",
    )
    .await;
}
