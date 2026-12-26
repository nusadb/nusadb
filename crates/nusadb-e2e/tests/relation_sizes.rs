//! `nusadb_relation_sizes` gives the pages each table and each of its indexes take now: they grow
//! with the rows written, a dropped index leaves the list, and only a superuser reads it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused};

const SIZES: &str = "SELECT string_agg(name || ':' || kind || ':' || pages || ':' || size_bytes, \
                     ',' ORDER BY kind DESC, name) FROM nusadb_relation_sizes \
                     WHERE schema = 'app' AND \"table\" = 't'";

/// `(name, kind, pages, bytes)` of each row [`SIZES`] reads.
async fn sizes(db: &mut Db) -> Vec<(String, String, u64, u64)> {
    one(&mut db.root, SIZES)
        .await
        .split(',')
        .map(|row| {
            let f: Vec<&str> = row.split(':').collect();
            (
                f[0].to_owned(),
                f[1].to_owned(),
                f[2].parse().unwrap(),
                f[3].parse().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn relation_sizes_follow_the_rows_written() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(
        &mut db.root,
        "CREATE TABLE app.t (id INT PRIMARY KEY, pad TEXT)",
    )
    .await;
    ok(&mut db.root, "CREATE INDEX t_pad ON app.t (pad)").await;
    let empty = sizes(&mut db).await;
    let names: Vec<(&str, &str)> = empty
        .iter()
        .map(|(n, k, _, _)| (n.as_str(), k.as_str()))
        .collect();
    assert_eq!(names[0], ("t", "table"), "{empty:?}");
    assert!(names.contains(&("t_pad", "index")), "{empty:?}");
    for (_, _, pages, bytes) in &empty {
        assert_eq!(*bytes, pages * 8192);
    }

    ok(
        &mut db.root,
        "INSERT INTO app.t SELECT g, repeat('x', 200) || g FROM generate_series(1, 20000) g",
    )
    .await;
    let full = sizes(&mut db).await;
    let table_pages = full[0].2;
    // 20000 rows of a little over 200 bytes each: at least 500 pages of 8 KiB.
    assert!(table_pages >= 500, "{full:?}");
    let pad = full.iter().find(|r| r.0 == "t_pad").unwrap();
    let pad_before = empty.iter().find(|r| r.0 == "t_pad").unwrap();
    assert!(pad.2 > pad_before.2 + 100, "{pad:?} after {pad_before:?}");

    ok(&mut db.root, "DROP INDEX app.t_pad").await;
    assert!(
        sizes(&mut db).await.iter().all(|r| r.0 != "t_pad"),
        "a dropped index leaves the list"
    );
    refused(
        &mut db.alice,
        "SELECT * FROM nusadb_relation_sizes",
        "42501",
    )
    .await;
}
