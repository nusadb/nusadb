//! A join whose left input statistics say is small looks its keys up in the right table's index.
//! When the statistics are stale and the left input is large, the lookup gives up once the rows
//! it read pass the join's memory, and the join runs as it would without it, spilling: the query
//! answers instead of holding the whole left input, or failing on the work memory.
//!
//! The spill setting is process-wide, so this lives in its own test binary.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one};

#[tokio::test]
async fn a_left_input_larger_than_its_statistics_still_joins_within_work_mem() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    let dir = std::env::temp_dir().join(format!("nusadb-keyed-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    nusadb_sql::set_spill_config(Some(nusadb_sql::SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 1 << 20,
    }));
    for sql in [
        "CREATE TABLE r (id INT PRIMARY KEY, pad TEXT)",
        "INSERT INTO r SELECT g, repeat('p', 40) FROM generate_series(1, 20000) g",
        "CREATE TABLE l (lid INT PRIMARY KEY, k INT, pad TEXT)",
        "INSERT INTO l SELECT g, g, repeat('l', 60) FROM generate_series(1, 10) g",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
    let join = "SELECT count(*), sum(length(l.pad)), sum(r.id) FROM l JOIN r ON r.id = l.k";
    let plan: Vec<String> = ok(root, &format!("EXPLAIN {join}"))
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default())
        .collect();
    assert!(
        plan.iter()
            .any(|l| l.contains("(keys from the other side)")),
        "{plan:?}"
    );
    // While the statistics hold, the lookup answers.
    assert_eq!(one(root, join).await, "10");
    // Now the left input grows far past them, with few keys and then with many.
    ok(
        root,
        "INSERT INTO l SELECT g, g % 200 + 1, repeat('l', 60) FROM generate_series(11, 20000) g",
    )
    .await;
    ok(root, "SET work_mem = '256kB'").await;
    let rows = ok(root, join).await;
    // Each left row has its one right row: the keys 1..10 once, then 1..200 evenly.
    let expected_ids: i64 = (1..=10).sum::<i64>() + (11..=20000).map(|g| g % 200 + 1).sum::<i64>();
    assert_eq!(
        rows,
        vec![vec![
            Some("20000".to_owned()),
            Some("1200000".to_owned()),
            Some(expected_ids.to_string()),
        ]]
    );
    ok(root, "UPDATE l SET k = lid WHERE lid > 10").await;
    let rows = ok(root, join).await;
    assert_eq!(
        rows,
        vec![vec![
            Some("20000".to_owned()),
            Some("1200000".to_owned()),
            Some((1..=20000_i64).sum::<i64>().to_string()),
        ]]
    );
    ok(root, "RESET work_mem").await;
    nusadb_sql::set_spill_config(None);
    std::fs::remove_dir_all(&dir).unwrap();
}
