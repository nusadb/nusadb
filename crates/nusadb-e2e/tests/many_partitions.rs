//! A parent with thousands of partitions or inheritance children is read, written and dropped
//! without its work nesting once per table, so the stack a statement needs does not grow with the
//! number of tables it reaches.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused};

/// How many partitions or children a parent gets.
const WIDE: usize = 3000;

/// How many levels of partitions a tree gets.
const DEEP: usize = 1000;

#[tokio::test]
async fn a_parent_with_thousands_of_partitions_is_read_and_dropped() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE p (k INT, v INT) PARTITION BY RANGE (k)").await;
    for i in 0..WIDE {
        ok(
            root,
            &format!(
                "CREATE TABLE p{i} PARTITION OF p FOR VALUES FROM ({i}) TO ({})",
                i + 1
            ),
        )
        .await;
    }
    ok(
        root,
        "INSERT INTO p SELECT g, g FROM generate_series(0, 2999) g",
    )
    .await;
    assert_eq!(one(root, "SELECT count(*) FROM p").await, "3000");
    assert_eq!(
        one(root, "SELECT sum(v) FROM p WHERE v >= 2990").await,
        "29945"
    );
    ok(root, "UPDATE p SET v = v + 1 WHERE v < 10").await;
    assert_eq!(one(root, "SELECT sum(v) FROM p WHERE k < 10").await, "55");
    ok(root, "CREATE MATERIALIZED VIEW mp AS SELECT k FROM p").await;
    assert_eq!(one(root, "SELECT count(*) FROM mp").await, "3000");
    ok(root, "DELETE FROM p WHERE k >= 10").await;
    assert_eq!(one(root, "SELECT count(*) FROM p").await, "10");
    refused(root, "DROP TABLE p", "2BP01").await;
    ok(root, "DROP TABLE p CASCADE").await;
    refused(root, "SELECT * FROM p1500", "42P01").await;
}

#[tokio::test]
async fn a_parent_with_thousands_of_children_is_read_and_dropped() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE par (k INT)").await;
    for i in 0..WIDE {
        ok(root, &format!("CREATE TABLE c{i} () INHERITS (par)")).await;
    }
    ok(root, "INSERT INTO c7 VALUES (7)").await;
    ok(root, "INSERT INTO par VALUES (1)").await;
    assert_eq!(one(root, "SELECT count(*) FROM par").await, "2");
    assert_eq!(one(root, "SELECT k FROM par WHERE k > 5").await, "7");
    refused(root, "DROP TABLE par", "2BP01").await;
    ok(root, "DROP TABLE par CASCADE").await;
    refused(root, "SELECT * FROM c2999", "42P01").await;
}

#[tokio::test]
async fn a_tree_of_many_levels_of_partitions_is_read_and_dropped() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE d0 (k INT) PARTITION BY RANGE (k)").await;
    for level in 1..DEEP {
        ok(
            root,
            &format!(
                "CREATE TABLE d{level} PARTITION OF d{} FOR VALUES FROM (0) TO (10) PARTITION BY \
                 RANGE (k)",
                level - 1
            ),
        )
        .await;
    }
    assert_eq!(one(root, "SELECT count(*) FROM d0").await, "0");
    ok(root, "CREATE MATERIALIZED VIEW md AS SELECT k FROM d0").await;
    ok(root, "DROP TABLE d0 CASCADE").await;
    refused(root, &format!("SELECT * FROM d{}", DEEP - 1), "42P01").await;
    refused(root, "SELECT * FROM md", "42P01").await;
}
