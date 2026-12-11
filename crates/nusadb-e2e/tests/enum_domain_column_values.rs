//! A column of an enum or a domain type takes the values an `INSERT` into it takes, whether
//! `CREATE TABLE` or `ALTER TABLE ... ADD COLUMN` declares it: its default and its generation
//! expression are checked as such values, at the statement that declares them where their type
//! is wrong and at the write otherwise. The rows a table already holds take the column's checked
//! default, and the column is listed as `CREATE TABLE` lists it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, refused};

/// The rows of `sql`, each row's cells joined with `|` (`NULL` as `-`).
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

async fn types(conn: &mut Conn) {
    for sql in [
        "CREATE TYPE mood AS ENUM ('a', 'b')",
        "CREATE DOMAIN posint AS INT CHECK (VALUE > 0)",
        "CREATE DOMAIN filled AS INT NOT NULL",
    ] {
        ok(conn, sql).await;
    }
}

const COLUMNS: &str = "SELECT column_name, data_type, udt_name, is_nullable \
                       FROM information_schema.columns WHERE table_name = 't' \
                       ORDER BY ordinal_position";

#[tokio::test]
async fn an_added_enum_column_takes_the_values_of_the_enum() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    types(root).await;
    ok(root, "CREATE TABLE t (id INT)").await;
    ok(root, "INSERT INTO t VALUES (1), (2)").await;
    refused(
        root,
        "ALTER TABLE t ADD COLUMN c mood DEFAULT 'zzz'",
        "22P02",
    )
    .await;
    for default in ["7", "true", "now()"] {
        refused(
            root,
            &format!("ALTER TABLE t ADD COLUMN c mood DEFAULT {default}"),
            "42804",
        )
        .await;
    }
    ok(root, "ALTER TABLE t ADD COLUMN c mood DEFAULT 'b'").await;
    ok(root, "ALTER TABLE t ADD COLUMN d mood").await;
    refused(root, "INSERT INTO t (id, c) VALUES (3, 'zzz')", "22P02").await;
    refused(root, "UPDATE t SET d = 'zzz'", "22P02").await;
    ok(root, "INSERT INTO t (id, d) VALUES (3, 'a')").await;
    assert_eq!(
        lines(root, "SELECT id, c, d FROM t ORDER BY id").await,
        ["1|b|-", "2|b|-", "3|b|a"]
    );
    assert_eq!(
        lines(root, "SELECT id FROM t WHERE c = 'b' AND d < 'b'").await,
        ["3"],
        "the columns compare as the enum"
    );
    refused(root, "SELECT id FROM t WHERE c = 'zzz'", "22P02").await;
    assert_eq!(
        lines(root, COLUMNS).await,
        [
            "id|integer|int4|YES",
            "c|USER-DEFINED|mood|YES",
            "d|USER-DEFINED|mood|YES"
        ]
    );
}

#[tokio::test]
async fn an_added_domain_column_takes_the_values_of_the_domain() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    types(root).await;
    ok(root, "CREATE TABLE t (id INT)").await;
    ok(root, "INSERT INTO t VALUES (1)").await;
    refused(root, "ALTER TABLE t ADD COLUMN p posint DEFAULT 0", "23514").await;
    refused(
        root,
        "ALTER TABLE t ADD COLUMN p posint DEFAULT true",
        "42804",
    )
    .await;
    refused(root, "ALTER TABLE t ADD COLUMN f filled", "23502").await;
    ok(root, "ALTER TABLE t ADD COLUMN p posint DEFAULT 2.6").await;
    ok(root, "ALTER TABLE t ADD COLUMN f filled DEFAULT 4").await;
    refused(root, "INSERT INTO t (id, p) VALUES (2, 0)", "23514").await;
    refused(root, "UPDATE t SET p = -1", "23514").await;
    refused(root, "INSERT INTO t (id, f) VALUES (2, NULL)", "23502").await;
    ok(root, "INSERT INTO t (id, p) VALUES (2, 5)").await;
    assert_eq!(
        lines(root, "SELECT id, p, f FROM t ORDER BY id").await,
        ["1|3|4", "2|5|4"]
    );
    assert_eq!(
        lines(root, COLUMNS).await,
        [
            "id|integer|int4|YES",
            "p|integer|int4|YES",
            "f|integer|int4|NO"
        ]
    );
    // An empty table takes a default the domain refuses until a row takes it.
    ok(root, "CREATE TABLE e (id INT)").await;
    ok(root, "ALTER TABLE e ADD COLUMN p posint DEFAULT 0").await;
    refused(root, "INSERT INTO e (id) VALUES (1)", "23514").await;
}

#[tokio::test]
async fn a_domain_column_holds_the_range_of_its_base_type() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    types(root).await;
    ok(root, "CREATE DOMAIN small AS SMALLINT").await;
    ok(root, "CREATE DOMAIN wide AS BIGINT").await;
    ok(root, "CREATE TABLE t (id INT, p posint, s small, w wide)").await;
    for (sql, code) in [
        ("INSERT INTO t (id, p) VALUES (1, 5000000000)", "22003"),
        (
            "INSERT INTO t (id, p) VALUES (1, CAST(5000000000 AS BIGINT))",
            "22003",
        ),
        ("INSERT INTO t (id, s) VALUES (1, 70000)", "22003"),
        ("INSERT INTO t (id, p) VALUES (1, 0)", "23514"),
    ] {
        refused(root, sql, code).await;
    }
    ok(
        root,
        "INSERT INTO t VALUES (1, 2147483647, 32767, 5000000000)",
    )
    .await;
    refused(root, "UPDATE t SET p = p + 1", "22003").await;
    // A column `ADD COLUMN` adds holds the same range, and so does its default for the rows there.
    refused(
        root,
        "ALTER TABLE t ADD COLUMN q posint DEFAULT 5000000000",
        "22003",
    )
    .await;
    ok(root, "ALTER TABLE t ADD COLUMN q small").await;
    refused(root, "UPDATE t SET q = 40000", "22003").await;
    assert_eq!(
        lines(root, "SELECT id, p, s, w, q FROM t").await,
        ["1|2147483647|32767|5000000000|-"]
    );
}

#[tokio::test]
async fn a_declared_default_or_generation_of_an_enum_or_domain_column_is_checked() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    types(root).await;
    refused(root, "CREATE TABLE x (c mood DEFAULT 'zzz')", "22P02").await;
    refused(root, "CREATE TABLE x (c mood DEFAULT (1 + 0))", "42804").await;
    refused(
        root,
        "CREATE TABLE x (id INT, c mood GENERATED ALWAYS AS (id) STORED)",
        "42804",
    )
    .await;
    refused(root, "CREATE TABLE x (p posint DEFAULT 'x')", "42804").await;

    ok(root, "CREATE TABLE m (id INT, c mood DEFAULT 'a'::mood)").await;
    ok(root, "INSERT INTO m (id) VALUES (1)").await;
    assert_eq!(lines(root, "SELECT id, c FROM m").await, ["1|a"]);

    ok(root, "CREATE TABLE d (id INT, p posint DEFAULT 0)").await;
    refused(root, "INSERT INTO d (id) VALUES (1)", "23514").await;
    ok(root, "INSERT INTO d (id, p) VALUES (1, 1)").await;

    ok(root, "CREATE TABLE n (id INT, p posint DEFAULT 2.5)").await;
    ok(root, "INSERT INTO n (id) VALUES (1)").await;
    assert_eq!(lines(root, "SELECT id, p FROM n").await, ["1|3"]);

    ok(
        root,
        "CREATE TABLE g (id INT, p posint GENERATED ALWAYS AS (id - 5) STORED)",
    )
    .await;
    refused(root, "INSERT INTO g (id) VALUES (1)", "23514").await;
    ok(root, "INSERT INTO g (id) VALUES (9)").await;
    assert_eq!(lines(root, "SELECT id, p FROM g").await, ["9|4"]);
}
