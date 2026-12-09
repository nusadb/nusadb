//! `nusadb_table_partitions` names each partition and its partitioned table with their schemas, the
//! parent's strategy and key, and the partition's bound as the clause that declares it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, refused};

#[tokio::test]
async fn each_partition_is_listed_with_its_bound_as_sql() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.pt (k INT, v TEXT) PARTITION BY RANGE (k)",
        "CREATE TABLE app.pt1 PARTITION OF app.pt FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE app.pt_lo PARTITION OF app.pt FOR VALUES FROM (MINVALUE) TO (0)",
        "CREATE TABLE app.pt_d PARTITION OF app.pt DEFAULT",
        "CREATE TABLE pl (k TEXT) PARTITION BY LIST (k)",
        "CREATE TABLE pl1 PARTITION OF pl FOR VALUES IN ('a', 'b''c')",
        "CREATE TABLE ph (k INT) PARTITION BY HASH (k)",
        "CREATE TABLE ph0 PARTITION OF ph FOR VALUES WITH (MODULUS 2, REMAINDER 0)",
        "CREATE TABLE pd (d DATE, n INT) PARTITION BY RANGE (d, n)",
        "CREATE TABLE pd1 PARTITION OF pd FOR VALUES FROM ('2024-01-01', 0) TO ('2025-01-01', MAXVALUE)",
        "CREATE TABLE pe (t TEXT) PARTITION BY LIST (lower(t))",
        "CREATE TABLE pe1 PARTITION OF pe FOR VALUES IN ('x')",
    ] {
        ok(root, sql).await;
    }
    let rows: Vec<String> = ok(
        root,
        "SELECT * FROM nusadb_table_partitions ORDER BY 1, 2, 4",
    )
    .await
    .iter()
    .map(|r| {
        r.iter()
            .map(|c| c.clone().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("|")
    })
    .collect();
    assert_eq!(
        rows,
        [
            "app|pt|app|pt1|RANGE|k|FOR VALUES FROM (0) TO (10)",
            "app|pt|app|pt_d|RANGE|k|DEFAULT",
            "app|pt|app|pt_lo|RANGE|k|FOR VALUES FROM (MINVALUE) TO (0)",
            "public|pd|public|pd1|RANGE|d, n|FOR VALUES FROM ('2024-01-01', 0) TO ('2025-01-01', MAXVALUE)",
            "public|pe|public|pe1|LIST|(lower(t))|FOR VALUES IN ('x')",
            "public|ph|public|ph0|HASH|k|FOR VALUES WITH (MODULUS 2, REMAINDER 0)",
            "public|pl|public|pl1|LIST|k|FOR VALUES IN ('a', 'b''c')",
        ]
    );
    // The bound declares the partition again.
    ok(root, "ALTER TABLE pl DETACH PARTITION pl1").await;
    ok(
        root,
        "ALTER TABLE pl ATTACH PARTITION pl1 FOR VALUES IN ('a', 'b''c')",
    )
    .await;
    refused(
        &mut db.alice,
        "SELECT * FROM nusadb_table_partitions",
        "42501",
    )
    .await;
}
