//! A `JOIN ... USING`, a `NATURAL JOIN` and `CREATE TABLE ... (LIKE t)` read columns no expression
//! of the statement names, and need the privilege to read them all the same.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{DENIED, Db, ok, one, refused};

/// `a` and `b` share `id` and `secret`; `alice` reads `id` and one column of its own on each.
async fn joined(db: &mut Db) {
    for sql in [
        "CREATE TABLE a (id INT, secret INT, v INT)",
        "CREATE TABLE b (id INT, secret INT, w INT)",
        "INSERT INTO a VALUES (1, 10, 1)",
        "INSERT INTO b VALUES (1, 10, 1)",
        "GRANT SELECT (id, v) ON a TO alice",
        "GRANT SELECT (id, w) ON b TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
}

#[tokio::test]
async fn using_needs_select_on_the_column_of_both_sides() {
    let mut db = Db::new().await;
    joined(&mut db).await;
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM a JOIN b USING (id)").await,
        "1"
    );
    for sql in [
        "SELECT count(*) FROM a JOIN b USING (secret)",
        "SELECT count(*) FROM a LEFT JOIN b USING (secret)",
        "SELECT count(*) FROM a RIGHT JOIN b USING (secret)",
        "SELECT count(*) FROM a FULL JOIN b USING (secret)",
    ] {
        refused(&mut db.alice, sql, DENIED).await;
    }
    ok(&mut db.owner, "GRANT SELECT (secret) ON a TO alice").await;
    refused(
        &mut db.alice,
        "SELECT count(*) FROM a JOIN b USING (secret)",
        DENIED,
    )
    .await;
    ok(&mut db.owner, "REVOKE SELECT (secret) ON a FROM alice").await;
    ok(&mut db.owner, "GRANT SELECT (secret) ON b TO alice").await;
    refused(
        &mut db.alice,
        "SELECT count(*) FROM a JOIN b USING (secret)",
        DENIED,
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT (secret) ON a TO alice").await;
    assert_eq!(
        one(
            &mut db.alice,
            "SELECT count(*) FROM a JOIN b USING (secret)"
        )
        .await,
        "1"
    );
}

#[tokio::test]
async fn natural_join_needs_select_on_every_common_column() {
    let mut db = Db::new().await;
    joined(&mut db).await;
    refused(
        &mut db.alice,
        "SELECT count(*) FROM a NATURAL JOIN b",
        DENIED,
    )
    .await;
    refused(
        &mut db.alice,
        "SELECT id, v, w FROM a NATURAL JOIN b",
        DENIED,
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON a TO alice").await;
    refused(
        &mut db.alice,
        "SELECT count(*) FROM a NATURAL JOIN b",
        DENIED,
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON b TO alice").await;
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM a NATURAL JOIN b").await,
        "1"
    );
}

#[tokio::test]
async fn like_needs_select_on_the_whole_table() {
    let mut db = Db::new().await;
    ok(
        &mut db.owner,
        "CREATE TABLE src (id INT, secret TEXT DEFAULT 'x')",
    )
    .await;
    refused(&mut db.alice, "CREATE TABLE c1 (LIKE src)", DENIED).await;
    ok(&mut db.owner, "GRANT SELECT (id) ON src TO alice").await;
    refused(&mut db.alice, "CREATE TABLE c2 (LIKE src)", DENIED).await;
    ok(&mut db.owner, "GRANT INSERT ON src TO alice").await;
    refused(&mut db.alice, "CREATE TABLE c3 (LIKE src)", DENIED).await;
    ok(&mut db.owner, "GRANT SELECT ON src TO alice").await;
    ok(&mut db.alice, "CREATE TABLE c4 (LIKE src INCLUDING ALL)").await;
    ok(&mut db.owner, "CREATE TABLE c5 (LIKE src)").await;
}
