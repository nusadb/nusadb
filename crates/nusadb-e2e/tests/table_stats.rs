//! `nusadb_table_stats` gives each table's estimated row count, the count and size its last
//! `ANALYZE` measured, and the writes since.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused};

const ROW: &str = "SELECT estimated_rows || '|' || coalesce(analyzed_rows::text, '-') || '|' || \
                   coalesce(size_bytes::text, '-') || '|' || changes_since_analyze \
                   FROM nusadb_table_stats WHERE schema = 'app' AND \"table\" = 't'";

#[tokio::test]
async fn a_tables_estimates_follow_writes_and_analyze() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE app.t (id INT PRIMARY KEY, pad TEXT)").await;
    assert_eq!(one(root, ROW).await, "0|-|-|0");
    ok(
        root,
        "INSERT INTO app.t SELECT g, repeat('x', 100) FROM generate_series(1, 1000) g",
    )
    .await;
    assert_eq!(one(root, ROW).await, "1000|-|-|1000");
    ok(root, "ANALYZE app.t").await;
    let after: Vec<String> = one(root, ROW).await.split('|').map(str::to_owned).collect();
    assert_eq!(&after[..2], ["1000", "1000"]);
    let size: u64 = after[2].parse().unwrap();
    // 1000 rows of a little over 100 bytes each, in whole 8 KiB pages.
    assert!(
        size.is_multiple_of(8192) && (100_000..200_000).contains(&size),
        "{size}"
    );
    assert_eq!(after[3], "0");
    ok(root, "DELETE FROM app.t WHERE id <= 100").await;
    assert_eq!(
        one(root, ROW).await,
        format!("900|1000|{size}|100"),
        "the size and the analyzed count are as of the last ANALYZE"
    );
    // An empty table measures zero bytes.
    ok(root, "CREATE TABLE app.e (a INT)").await;
    ok(root, "ANALYZE app.e").await;
    assert_eq!(
        one(
            root,
            "SELECT size_bytes FROM nusadb_table_stats WHERE \"table\" = 'e'"
        )
        .await,
        "0"
    );
    refused(&mut db.alice, "SELECT * FROM nusadb_table_stats", "42501").await;
}
