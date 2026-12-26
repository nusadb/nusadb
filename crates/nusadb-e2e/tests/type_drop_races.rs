//! A user-defined type and a column or composite field being given it in another transaction:
//! whichever of the two statements comes second fails (`40001`, or `2BP01` when the column is
//! already committed), so no column or field is ever left using a type that was dropped.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ROOT, ok, one, open, refused};

/// An engine with schema `cc` holding the enum type `z` and the composite type `pr`, and a second
/// superuser session.
async fn setup() -> (Db, Conn) {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA cc",
        "CREATE TYPE cc.z AS ENUM ('a', 'b')",
        "CREATE TYPE cc.pr AS (x INT, y INT)",
    ] {
        ok(&mut db.root, sql).await;
    }
    let other = open(&db.engine, ROOT).await;
    (db, other)
}

#[tokio::test]
async fn a_drop_after_an_uncommitted_column_fails() {
    let (mut db, mut s2) = setup().await;
    let s1 = &mut db.root;
    ok(s1, "BEGIN").await;
    ok(s1, "CREATE TABLE ux (m cc.z, p cc.pr)").await;
    refused(&mut s2, "DROP TYPE cc.z", "40001").await;
    refused(&mut s2, "DROP TYPE cc.pr", "40001").await;
    refused(&mut s2, "DROP SCHEMA cc CASCADE", "40001").await;
    ok(s1, "COMMIT").await;
    ok(s1, "INSERT INTO ux VALUES ('b', ROW(1, 2))").await;
    assert_eq!(one(s1, "SELECT m FROM ux").await, "b");
    refused(&mut s2, "DROP TYPE cc.z", "2BP01").await;
}

#[tokio::test]
async fn a_column_after_an_uncommitted_drop_fails() {
    let (mut db, mut s2) = setup().await;
    let s1 = &mut db.root;
    ok(&mut s2, "BEGIN").await;
    ok(&mut s2, "DROP TYPE cc.z").await;
    refused(s1, "CREATE TABLE ux (m cc.z)", "40001").await;
    ok(s1, "CREATE TABLE uy (id INT)").await;
    refused(s1, "ALTER TABLE uy ADD COLUMN m cc.z", "40001").await;
    ok(&mut s2, "COMMIT").await;
    refused(s1, "CREATE TABLE ux (m cc.z)", "42704").await;
    // A composite field takes its type the same way.
    ok(&mut s2, "BEGIN").await;
    ok(&mut s2, "DROP TYPE cc.pr").await;
    refused(s1, "CREATE TYPE pf AS (p cc.pr)", "40001").await;
    ok(&mut s2, "ROLLBACK").await;
    ok(s1, "CREATE TYPE pf AS (p cc.pr)").await;
    refused(&mut s2, "DROP TYPE cc.pr", "2BP01").await;
}

#[tokio::test]
async fn a_field_after_an_uncommitted_drop_of_its_schema_fails() {
    let (mut db, mut s2) = setup().await;
    let s1 = &mut db.root;
    ok(s1, "BEGIN").await;
    ok(s1, "CREATE TYPE pf AS (p cc.pr)").await;
    refused(&mut s2, "DROP SCHEMA cc CASCADE", "40001").await;
    ok(s1, "COMMIT").await;
    refused(&mut s2, "DROP SCHEMA cc CASCADE", "2BP01").await;
}

/// A statement whose transaction read the catalogs before the other one committed still sees
/// what that one did.
#[tokio::test]
async fn a_commit_before_the_second_statement_is_seen() {
    let (mut db, mut s2) = setup().await;
    let s1 = &mut db.root;
    ok(s1, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    assert_eq!(
        one(
            s1,
            "SELECT count(*) FROM information_schema.schemata WHERE schema_name = 'cc'"
        )
        .await,
        "1"
    );
    ok(&mut s2, "DROP TYPE cc.z").await;
    refused(s1, "CREATE TABLE ux (m cc.z)", "40001").await;
    ok(s1, "ROLLBACK").await;
    // And the other way round.
    ok(s1, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    assert_eq!(
        one(
            s1,
            "SELECT count(*) FROM information_schema.schemata WHERE schema_name = 'cc'"
        )
        .await,
        "1"
    );
    ok(&mut s2, "CREATE TABLE uv (p cc.pr)").await;
    refused(s1, "DROP TYPE cc.pr", "2BP01").await;
    ok(s1, "ROLLBACK").await;
    ok(&mut s2, "INSERT INTO uv VALUES (ROW(1, 2))").await;
}
