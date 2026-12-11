//! `CREATE TABLE ... AS` and `SELECT ... INTO` give each column the type of the value it holds, as
//! the reference does: a count or a sum of integers is a `BIGINT`, a column read from a table keeps
//! its width, and a `SMALLINT` or `INTEGER` column refuses a value out of its range, as one
//! `CREATE TABLE` declares does. A column such a statement made in an earlier release, typed
//! `INTEGER` without that check, still takes every 64-bit value.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_core::engine::TableDef;
use nusadb_core::{ColumnDef, ColumnType, IsolationLevel};
use wire_session::{Conn, Db, ok, one, refused};

/// `name|data_type` of each column of `table`, in order.
async fn column_types(conn: &mut Conn, table: &str) -> Vec<String> {
    ok(
        conn,
        &format!(
            "SELECT column_name, data_type FROM information_schema.columns \
             WHERE table_name = '{table}' ORDER BY ordinal_position"
        ),
    )
    .await
    .into_iter()
    .map(|row| {
        row.into_iter()
            .map(Option::unwrap_or_default)
            .collect::<Vec<_>>()
            .join("|")
    })
    .collect()
}

async fn source(conn: &mut Conn) {
    for sql in [
        "CREATE TABLE src (i INT, s SMALLINT, b BIGINT, n NUMERIC(10, 2))",
        "INSERT INTO src VALUES (2000000000, 30000, 1, 1.5), (2000000000, 30000, 2, 2.5)",
    ] {
        ok(conn, sql).await;
    }
}

#[tokio::test]
async fn a_new_table_takes_the_types_of_its_query() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    source(root).await;
    ok(
        root,
        "CREATE TABLE totals AS SELECT count(*) AS c, sum(i) AS si, sum(s) AS ss, sum(b) AS sb, \
         max(s) AS ms, min(i) AS mi, sum(n) AS sn FROM src",
    )
    .await;
    assert_eq!(
        column_types(root, "totals").await,
        [
            "c|bigint",
            "si|bigint",
            "ss|bigint",
            "sb|numeric",
            "ms|smallint",
            "mi|integer",
            "sn|numeric",
        ]
    );
    assert_eq!(
        one(root, "SELECT si FROM totals").await,
        "4000000000",
        "the sum is kept whole"
    );
    ok(
        root,
        "SELECT i, s, b, row_number() OVER () AS rn INTO copied FROM src",
    )
    .await;
    assert_eq!(
        column_types(root, "copied").await,
        ["i|integer", "s|smallint", "b|bigint", "rn|bigint"]
    );
}

#[tokio::test]
async fn a_narrow_column_of_a_new_table_refuses_a_value_out_of_its_range() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    source(root).await;
    ok(
        root,
        "CREATE TABLE narrow AS SELECT i, s, sum(i) OVER () AS total FROM src",
    )
    .await;
    refused(root, "INSERT INTO narrow (i) VALUES (3000000000)", "22003").await;
    refused(root, "INSERT INTO narrow (s) VALUES (40000)", "22003").await;
    refused(root, "UPDATE narrow SET s = s + 10000", "22003").await;
    ok(root, "INSERT INTO narrow (total) VALUES (9000000000)").await;
    ok(root, "SELECT i, s INTO picked FROM src").await;
    refused(root, "INSERT INTO picked (i) VALUES (-3000000000)", "22003").await;
    ok(
        root,
        "INSERT INTO picked (i, s) VALUES (-2147483648, -32768)",
    )
    .await;
}

/// The table `old (total INTEGER, small SMALLINT)` as a `CREATE TABLE ... AS` of an earlier release
/// made it: the columns carry no range check.
fn earlier_release_table(db: &Db) {
    let txn = db.engine.begin(IsolationLevel::default()).unwrap();
    db.engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: "old".to_owned(),
                columns: vec![
                    ColumnDef {
                        name: "total".to_owned(),
                        ty: ColumnType::Int,
                        nullable: true,
                    },
                    ColumnDef {
                        name: "small".to_owned(),
                        ty: ColumnType::SmallInt,
                        nullable: true,
                    },
                ],
            },
        )
        .unwrap();
    db.engine.commit(txn).unwrap();
}

#[tokio::test]
async fn a_column_an_earlier_release_made_without_a_range_check_takes_any_64_bit_value() {
    let mut db = Db::new().await;
    earlier_release_table(&db);
    let root = &mut db.root;
    ok(root, "INSERT INTO old VALUES (5000000000, 70000)").await;
    ok(root, "INSERT INTO old (total) SELECT 9223372036854775807").await;
    ok(
        root,
        "UPDATE old SET small = -5000000000 WHERE total = 5000000000",
    )
    .await;
    assert_eq!(
        ok(root, "SELECT total, small FROM old ORDER BY total").await,
        [
            vec![
                Some("5000000000".to_owned()),
                Some("-5000000000".to_owned())
            ],
            vec![Some("9223372036854775807".to_owned()), None],
        ]
    );
    // A column declared INTEGER keeps refusing a value out of its range.
    ok(root, "CREATE TABLE declared (total INTEGER)").await;
    refused(root, "INSERT INTO declared VALUES (5000000000)", "22003").await;
}
