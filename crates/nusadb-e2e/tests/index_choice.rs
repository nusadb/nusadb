//! Without statistics the planner's choice between indexes is the same every time: an index whose
//! whole key the WHERE fixes by equality wins over one it fixes only a prefix of, and between two
//! indexes that rank the same the one created first wins. The order the engine hands the indexes
//! out in is the order they were created, not the order of a hash map, so a table with several
//! indexes gets one plan for a query, in every session and after every restart.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Conn, ROOT, ok, open};

/// The access line of `sql`'s plan: the first line naming a scan.
async fn access(conn: &mut Conn, sql: &str) -> String {
    ok(conn, &format!("EXPLAIN {sql}"))
        .await
        .into_iter()
        .filter_map(|row| row[0].clone())
        .find(|line| line.contains("Scan"))
        .map(|line| line.trim().to_owned())
        .unwrap()
}

/// Eight tables, each with three indexes that a query on `project_id` and `trace_id` could use.
async fn setup(conn: &mut Conn) {
    for t in 0..8 {
        for sql in [
            format!(
                "CREATE TABLE t{t} (project_id INT NOT NULL, ts BIGINT NOT NULL, trace_id TEXT NOT NULL, payload TEXT)"
            ),
            format!(
                "INSERT INTO t{t} SELECT g % 4, g, 'tr' || (g % 50), 'p' || g FROM generate_series(1, 400) g"
            ),
            format!("CREATE INDEX t{t}_z_p_ts ON t{t} (project_id, ts)"),
            format!("CREATE INDEX t{t}_b_trace ON t{t} (trace_id)"),
            format!("CREATE INDEX t{t}_a_p_payload ON t{t} (project_id, payload)"),
        ] {
            ok(conn, &sql).await;
        }
    }
}

async fn check(conn: &mut Conn) {
    for t in 0..8 {
        // the whole key fixed by equality beats a fixed prefix of a longer key
        assert_eq!(
            access(
                conn,
                &format!("SELECT ts FROM t{t} WHERE project_id = 1 AND trace_id = 'tr5'")
            )
            .await,
            format!("IndexScan: t{t} using t{t}_b_trace"),
        );
        // two indexes with the same fixed prefix rank the same: the first one created wins,
        // whatever its name
        assert_eq!(
            access(conn, &format!("SELECT ts FROM t{t} WHERE project_id = 1")).await,
            format!("IndexScan: t{t} using t{t}_z_p_ts"),
        );
        let rows = ok(
            conn,
            &format!("SELECT count(*) FROM t{t} WHERE project_id = 1 AND trace_id = 'tr5'"),
        )
        .await;
        assert_eq!(rows[0][0].as_deref(), Some("4"));
    }
}

/// Open the engine at `path`, waiting for the sessions of the previous open to let go of it.
async fn reopen(path: &std::path::Path) -> Arc<dyn StorageEngine> {
    for _ in 0..1000 {
        if let Ok(engine) = BtreeEngine::open(path) {
            return Arc::new(engine);
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("the engine at {} did not close", path.display());
}

#[tokio::test]
async fn the_choice_is_the_same_in_every_session_and_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    {
        let engine = reopen(&path).await;
        let mut conn = open(&engine, ROOT).await;
        setup(&mut conn).await;
        check(&mut conn).await;
        let mut other = open(&engine, ROOT).await;
        check(&mut other).await;
    }
    for _ in 0..3 {
        let engine = reopen(&path).await;
        let mut conn = open(&engine, ROOT).await;
        check(&mut conn).await;
    }
}

#[tokio::test]
async fn an_index_created_inside_the_transaction_keeps_the_order() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut conn = open(&engine, ROOT).await;
    ok(&mut conn, "BEGIN").await;
    setup(&mut conn).await;
    check(&mut conn).await;
    ok(&mut conn, "COMMIT").await;
    check(&mut conn).await;
}
