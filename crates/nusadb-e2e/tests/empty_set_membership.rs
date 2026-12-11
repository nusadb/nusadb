//! Nothing is a member of an empty set, a `NULL` included: `x IN (subquery)` and `x = ANY
//! (subquery)` are false and `x NOT IN (subquery)`, `x <> ALL (subquery)` and `x > ALL (subquery)`
//! are true when the subquery returns no rows, whatever `x` is, in every place a query can hold
//! one and for every pair of types the comparison takes. A set that holds a `NULL` and not the
//! probe still makes the answer `NULL`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one};

/// The values of a one-column result, in order (`NULL` as `-`).
async fn column(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_else(|| "-".to_owned()))
        .collect()
}

async fn tables(conn: &mut Conn) {
    for sql in [
        "CREATE TABLE d (id INT, a INT, b BIGINT, s SMALLINT, n NUMERIC(6, 2), f DOUBLE PRECISION, \
         dd DATE, ts TIMESTAMP, tz TIMESTAMPTZ, t TEXT)",
        "INSERT INTO d VALUES (1, 1, 1, 1, 1, 1, DATE '2025-01-01', TIMESTAMP '2025-01-01 00:00:00', \
         TIMESTAMPTZ '2025-01-01 00:00:00+00', 'x'), \
         (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
    ] {
        ok(conn, sql).await;
    }
}

#[tokio::test]
async fn a_null_probe_is_no_member_of_an_empty_subquery() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    tables(root).await;
    // Each probe column against each subquery column it compares with, over no rows.
    let pairs = [
        ("a", "a"),
        ("a", "b"),
        ("a", "s"),
        ("a", "n"),
        ("b", "f"),
        ("n", "a"),
        ("t", "t"),
        ("dd", "dd"),
        ("dd", "ts"),
        ("dd", "tz"),
        ("tz", "dd"),
    ];
    for (probe, set) in pairs {
        let empty = format!("SELECT {set} FROM d WHERE id = 99");
        for (op, both) in [
            (format!("{probe} NOT IN ({empty})"), true),
            (format!("{probe} <> ALL ({empty})"), true),
            (format!("{probe} > ALL ({empty})"), true),
            (format!("NOT ({probe} IN ({empty}))"), true),
            (format!("({probe} IN ({empty})) IS FALSE"), true),
            (format!("{probe} IN ({empty})"), false),
            (format!("{probe} = ANY ({empty})"), false),
            (format!("{probe} < SOME ({empty})"), false),
        ] {
            let kept = column(root, &format!("SELECT id FROM d WHERE {op} ORDER BY id")).await;
            let expected: &[&str] = if both { &["1", "2"] } else { &[] };
            assert_eq!(kept, expected, "WHERE {op}");
            // In the select list the NULL row's answer is the empty set's, not NULL.
            let value = column(root, &format!("SELECT {op} FROM d WHERE id = 2")).await;
            assert_eq!(value, [both.to_string()], "SELECT {op}");
        }
    }
    // Correlated: the subquery is empty for some rows and not for others (row 1 meets a set
    // holding only a NULL, row 2 an empty one).
    assert_eq!(
        column(
            root,
            "SELECT o.id FROM d o WHERE o.a NOT IN (SELECT i.a FROM d i WHERE i.id = o.id + 5) \
             ORDER BY 1"
        )
        .await,
        ["1", "2"]
    );
    assert_eq!(
        column(
            root,
            "SELECT o.a IN (SELECT i.b FROM d i WHERE i.id > o.id) FROM d o ORDER BY o.id"
        )
        .await,
        ["-", "false"]
    );
    // A set that is not empty still decides by its values and its NULLs.
    for (sql, expected) in [
        ("SELECT NULL::int IN (SELECT a FROM d WHERE id = 1)", "-"),
        (
            "SELECT NULL::int NOT IN (SELECT a FROM d WHERE id = 1)",
            "-",
        ),
        ("SELECT 5 NOT IN (SELECT a FROM d)", "-"),
        ("SELECT 5 NOT IN (SELECT a FROM d WHERE id = 2)", "-"),
        ("SELECT 1 IN (SELECT a FROM d)", "true"),
        ("SELECT 5 IN (SELECT a FROM d WHERE id = 1)", "false"),
        ("SELECT 5 <> ALL (SELECT a FROM d WHERE id = 1)", "true"),
        (
            "SELECT NULL::int = ANY (SELECT a FROM d WHERE id = 99)",
            "false",
        ),
        (
            "SELECT NULL::int <> ALL (SELECT b FROM d WHERE id = 99)",
            "true",
        ),
        ("SELECT NULL::int = ANY ('{}'::int[])", "false"),
        ("SELECT NULL::int <> ALL ('{}'::int[])", "true"),
        ("SELECT NULL::int = ANY (ARRAY[1, 2])", "-"),
    ] {
        let got = column(root, sql).await;
        assert_eq!(got, [expected], "{sql}");
    }
}

#[tokio::test]
async fn stored_objects_see_a_null_probe_outside_an_empty_set() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    tables(root).await;
    for sql in [
        "CREATE TABLE gone (a INT, b BIGINT)",
        "CREATE VIEW kept AS SELECT id FROM d WHERE a NOT IN (SELECT b FROM gone)",
        "CREATE VIEW flags AS SELECT id, a IN (SELECT a FROM gone) AS hit FROM d",
        "CREATE FUNCTION outside(k INT) RETURNS BOOLEAN LANGUAGE nusascript AS $$ \
         BEGIN RETURN (SELECT a FROM d WHERE id = k) NOT IN (SELECT b FROM gone); END $$",
        "CREATE TABLE log (id INT, outside BOOLEAN)",
        "CREATE FUNCTION note() RETURNS TRIGGER LANGUAGE nusascript AS $$ BEGIN \
         INSERT INTO log VALUES (NEW.id, NEW.a NOT IN (SELECT a FROM gone)); RETURN NEW; END $$",
        "CREATE TRIGGER noted AFTER INSERT ON d FOR EACH ROW EXECUTE FUNCTION note()",
        "INSERT INTO d (id, a) VALUES (3, NULL)",
        "CREATE ROLE reader LOGIN",
        "GRANT SELECT ON d TO reader",
        "GRANT SELECT ON gone TO reader",
        "ALTER TABLE d ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY outside_gone ON d FOR SELECT USING (a NOT IN (SELECT a FROM gone))",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(
        column(root, "SELECT id FROM kept ORDER BY 1").await,
        ["1", "2", "3"]
    );
    assert_eq!(
        column(root, "SELECT hit FROM flags ORDER BY id").await,
        ["false", "false", "false"]
    );
    assert_eq!(one(root, "SELECT outside(2)").await, "true");
    assert_eq!(column(root, "SELECT outside FROM log").await, ["true"]);
    let mut reader = wire_session::session(&db, "reader").await;
    assert_eq!(
        column(&mut reader, "SELECT id FROM d ORDER BY 1").await,
        ["1", "2", "3"]
    );
}
