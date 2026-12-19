//! The extended-query pipeline: the statements sent between two `Sync` messages outside a
//! transaction block share one implicit transaction, which `Sync` commits, or rolls back when any
//! of them failed. Driven over an in-memory duplex stream against a real `BtreeEngine`.

#![allow(
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, Connection, FrontendMessage, TxnStatus, handle_client};
use tokio::io::DuplexStream;

type Conn = Connection<DuplexStream>;

async fn send(conn: &mut Conn, msg: FrontendMessage) {
    conn.write_frame(&msg.encode().unwrap()).await.unwrap();
}

async fn next(conn: &mut Conn) -> BackendMessage {
    let frame = conn.read_frame().await.unwrap().unwrap();
    BackendMessage::decode(&frame).unwrap()
}

/// Connect as `user` and consume the handshake up to the first `ReadyForQuery`.
async fn open(
    engine: &Arc<dyn StorageEngine>,
    user: &str,
) -> (Conn, tokio::task::JoinHandle<std::io::Result<()>>) {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: user.to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    while !matches!(next(&mut conn).await, BackendMessage::ReadyForQuery(_)) {}
    (conn, handle)
}

/// Render one backend message compactly: `C:<tag>`, `E:<sqlstate>`, `D:<fields>`, `T` for a row
/// description, `Z:<I|T|E>`, or the message's debug form.
fn render(msg: &BackendMessage) -> String {
    match msg {
        BackendMessage::CommandComplete { tag } => format!("C:{tag}"),
        BackendMessage::Error { code, .. } => format!("E:{code}"),
        BackendMessage::DataRow { values } => {
            let fields: Vec<String> = values
                .iter()
                .map(|v| {
                    v.as_ref().map_or_else(
                        || "NULL".to_owned(),
                        |b| String::from_utf8_lossy(b).into_owned(),
                    )
                })
                .collect();
            format!("D:{}", fields.join(","))
        },
        BackendMessage::RowDescription { .. } | BackendMessage::RowDescriptionTyped { .. } => {
            "T".to_owned()
        },
        BackendMessage::ReadyForQuery(status) => match status {
            TxnStatus::Idle => "Z:I".to_owned(),
            TxnStatus::InTransaction => "Z:T".to_owned(),
            TxnStatus::Failed => "Z:E".to_owned(),
        },
        other => format!("{other:?}"),
    }
}

/// Every message up to and including `ReadyForQuery`, rendered.
async fn until_ready(conn: &mut Conn) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let msg = next(conn).await;
        let done = matches!(msg, BackendMessage::ReadyForQuery(_));
        out.push(render(&msg));
        if done {
            return out;
        }
    }
}

/// Send a simple query and return its rendered response.
async fn q(conn: &mut Conn, sql: &str) -> Vec<String> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    until_ready(conn).await
}

/// Send one pipeline: each statement as Parse / Bind / Execute in the unnamed portal, then one
/// `Sync`, and return the rendered response without the parse and bind acknowledgements.
async fn pipeline(conn: &mut Conn, statements: &[&str]) -> Vec<String> {
    for sql in statements {
        send(
            conn,
            FrontendMessage::Parse {
                name: String::new(),
                sql: (*sql).to_owned(),
                param_types: vec![],
            },
        )
        .await;
        send(
            conn,
            FrontendMessage::Bind {
                portal: String::new(),
                statement: String::new(),
                params: vec![],
                result_formats: vec![],
            },
        )
        .await;
        send(
            conn,
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows: 0,
            },
        )
        .await;
    }
    send(conn, FrontendMessage::Sync).await;
    until_ready(conn)
        .await
        .into_iter()
        .filter(|m| m != "ParseComplete" && m != "BindComplete")
        .collect()
}

async fn setup() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    assert_eq!(
        q(&mut c, "CREATE TABLE t (id INT PRIMARY KEY)").await,
        ["C:CREATE TABLE", "Z:I"]
    );
    (engine, c)
}

#[tokio::test]
async fn an_error_rolls_back_the_whole_pipeline() {
    let (_engine, mut c) = setup().await;
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (1)",
            "INSERT INTO t VALUES (2)",
            "INSERT INTO t VALUES (1)",
            "INSERT INTO t VALUES (3)",
        ],
    )
    .await;
    assert_eq!(out, ["C:INSERT 1", "C:INSERT 1", "E:23505", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
    // A pipeline without an error commits all of its statements at its `Sync`.
    let out = pipeline(
        &mut c,
        &["INSERT INTO t VALUES (1)", "INSERT INTO t VALUES (2)"],
    )
    .await;
    assert_eq!(out, ["C:INSERT 1", "C:INSERT 1", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:2", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn other_sessions_see_the_pipeline_only_after_its_sync() {
    let (engine, mut c) = setup().await;
    let (mut other, _h) = open(&engine, "nusadb-root").await;
    for sql in ["INSERT INTO t VALUES (1)", "INSERT INTO t VALUES (2)"] {
        for msg in [
            FrontendMessage::Parse {
                name: String::new(),
                sql: sql.to_owned(),
                param_types: vec![],
            },
            FrontendMessage::Bind {
                portal: String::new(),
                statement: String::new(),
                params: vec![],
                result_formats: vec![],
            },
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows: 0,
            },
        ] {
            send(&mut c, msg).await;
        }
    }
    for want in ["ParseComplete", "BindComplete", "C:INSERT 1"].repeat(2) {
        assert_eq!(render(&next(&mut c).await), want);
    }
    assert_eq!(
        q(&mut other, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
    send(&mut c, FrontendMessage::Sync).await;
    assert_eq!(until_ready(&mut c).await, ["Z:I"]);
    assert_eq!(
        q(&mut other, "SELECT count(*) FROM t").await,
        ["T", "D:2", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn transaction_control_inside_a_pipeline() {
    let (_engine, mut c) = setup().await;
    // `BEGIN` turns the implicit transaction into a block that keeps what ran before it.
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (1)",
            "BEGIN",
            "INSERT INTO t VALUES (2)",
        ],
    )
    .await;
    assert_eq!(out, ["C:INSERT 1", "C:BEGIN", "C:INSERT 1", "Z:T"]);
    assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"]);
    // `COMMIT` ends the implicit transaction early: an error after it rolls back only what follows.
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (3)",
            "COMMIT",
            "INSERT INTO t VALUES (4)",
            "INSERT INTO t VALUES (1)",
        ],
    )
    .await;
    assert_eq!(
        out,
        ["C:INSERT 1", "C:COMMIT", "C:INSERT 1", "E:23505", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT id FROM t ORDER BY id").await,
        ["T", "D:1", "D:2", "D:3", "C:SELECT 3", "Z:I"]
    );
    // A savepoint needs a transaction block, which the implicit transaction is not.
    let out = pipeline(&mut c, &["INSERT INTO t VALUES (5)", "SAVEPOINT s"]).await;
    assert_eq!(out, ["C:INSERT 1", "E:25P01", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:3", "C:SELECT 1", "Z:I"]
    );
    // Inside an explicit block a pipeline's error fails the block, as a single statement's does.
    assert_eq!(q(&mut c, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    let out = pipeline(
        &mut c,
        &["INSERT INTO t VALUES (6)", "INSERT INTO t VALUES (1)"],
    )
    .await;
    assert_eq!(out, ["C:INSERT 1", "E:23505", "Z:E"]);
    assert_eq!(q(&mut c, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
}

#[tokio::test]
async fn a_lone_statement_that_runs_outside_transactions_still_runs() {
    let (_engine, mut c) = setup().await;
    // On its own it runs as it does outside a pipeline, and finds no such transaction.
    assert_eq!(
        pipeline(&mut c, &["COMMIT PREPARED 'nope'"]).await,
        ["E:42704", "Z:I"]
    );
    // After another statement of the pipeline it is inside the implicit transaction, and refused.
    let out = pipeline(
        &mut c,
        &["INSERT INTO t VALUES (1)", "COMMIT PREPARED 'nope'"],
    )
    .await;
    assert_eq!(out, ["C:INSERT 1", "E:25001", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}

/// Send each statement as Parse / Bind / Execute in the unnamed portal, with no `Sync`.
async fn execute_unsynced(conn: &mut Conn, sql: &str) {
    for msg in [
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: vec![],
        },
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: vec![],
            result_formats: vec![],
        },
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
    ] {
        send(conn, msg).await;
    }
}

/// Everything up to the `ReadyForQuery` of the next `Sync`, without the parse and bind
/// acknowledgements.
async fn sync(conn: &mut Conn) -> Vec<String> {
    send(conn, FrontendMessage::Sync).await;
    until_ready(conn)
        .await
        .into_iter()
        .filter(|m| m != "ParseComplete" && m != "BindComplete")
        .collect()
}

#[tokio::test]
async fn a_simple_query_before_sync_runs_in_the_pipeline_transaction() {
    let (_engine, mut c) = setup().await;
    assert_eq!(
        q(&mut c, "INSERT INTO t VALUES (2)").await,
        ["C:INSERT 1", "Z:I"]
    );
    // The query fails: the statement before it in the pipeline is rolled back with it.
    execute_unsynced(&mut c, "INSERT INTO t VALUES (1)").await;
    send(
        &mut c,
        FrontendMessage::Query {
            sql: "INSERT INTO t VALUES (2)".to_owned(),
        },
    )
    .await;
    let mut out = until_ready(&mut c).await;
    out.extend(sync(&mut c).await);
    out.retain(|m| m != "ParseComplete" && m != "BindComplete");
    assert_eq!(out, ["C:INSERT 1", "E:23505", "Z:I", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT id FROM t ORDER BY id").await,
        ["T", "D:2", "C:SELECT 1", "Z:I"]
    );
    // The query succeeds: both are committed when it ends.
    execute_unsynced(&mut c, "INSERT INTO t VALUES (3)").await;
    send(
        &mut c,
        FrontendMessage::Query {
            sql: "INSERT INTO t VALUES (4); INSERT INTO t VALUES (5)".to_owned(),
        },
    )
    .await;
    let mut out = until_ready(&mut c).await;
    out.extend(sync(&mut c).await);
    out.retain(|m| m != "ParseComplete" && m != "BindComplete");
    assert_eq!(
        out,
        ["C:INSERT 1", "C:INSERT 1", "C:INSERT 1", "Z:I", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:4", "C:SELECT 1", "Z:I"]
    );
    // `BEGIN` in the query turns the implicit transaction into a block that keeps the statement.
    execute_unsynced(&mut c, "INSERT INTO t VALUES (6)").await;
    send(
        &mut c,
        FrontendMessage::Query {
            sql: "BEGIN".to_owned(),
        },
    )
    .await;
    let mut out = until_ready(&mut c).await;
    out.retain(|m| m != "ParseComplete" && m != "BindComplete");
    assert_eq!(out, ["C:INSERT 1", "C:BEGIN", "Z:T"]);
    assert_eq!(sync(&mut c).await, ["Z:T"]);
    assert_eq!(q(&mut c, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:4", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn a_simple_query_after_a_failed_statement_waits_for_sync() {
    let (_engine, mut c) = setup().await;
    assert_eq!(
        q(&mut c, "INSERT INTO t VALUES (1)").await,
        ["C:INSERT 1", "Z:I"]
    );
    execute_unsynced(&mut c, "INSERT INTO t VALUES (1)").await;
    send(
        &mut c,
        FrontendMessage::Query {
            sql: "INSERT INTO t VALUES (9)".to_owned(),
        },
    )
    .await;
    // The query is skipped like the rest of the pipeline: one reply set, ended by the `Sync`.
    assert_eq!(sync(&mut c).await, ["E:23505", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT id FROM t ORDER BY id").await,
        ["T", "D:1", "C:SELECT 1", "Z:I"]
    );
}

/// A second session holds row `k = 1` of `hot` until it commits, `hold` later.
async fn hold_hot_row(
    engine: &Arc<dyn StorageEngine>,
    hold: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    let (mut other, _h) = open(engine, "nusadb-root").await;
    assert_eq!(q(&mut other, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    assert_eq!(
        q(&mut other, "UPDATE hot SET n = n + 10 WHERE k = 1").await,
        ["C:UPDATE 1", "Z:T"]
    );
    tokio::spawn(async move {
        tokio::time::sleep(hold).await;
        assert_eq!(q(&mut other, "COMMIT").await, ["C:COMMIT", "Z:I"]);
    })
}

async fn setup_hot() -> (Arc<dyn StorageEngine>, Conn) {
    let (engine, mut c) = setup().await;
    assert_eq!(
        q(&mut c, "CREATE TABLE hot (k INT PRIMARY KEY, n INT)").await,
        ["C:CREATE TABLE", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "INSERT INTO hot VALUES (1, 0), (2, 0)").await,
        ["C:INSERT 2", "Z:I"]
    );
    (engine, c)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_conflict_runs_the_pipeline_group_again() {
    let (engine, mut c) = setup_hot().await;
    let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (5)",
            "UPDATE hot SET n = n + 1 WHERE k = 1",
            "UPDATE hot SET n = n + 1 WHERE k = 2",
        ],
    )
    .await;
    holder.await.unwrap();
    // The client sees one clean run: the replies of the attempts that failed were never sent.
    assert_eq!(out, ["C:INSERT 1", "C:UPDATE 1", "C:UPDATE 1", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT k, n FROM hot ORDER BY k").await,
        ["T", "D:1,11", "D:2,1", "C:SELECT 2", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT id FROM t").await,
        ["T", "D:5", "C:SELECT 1", "Z:I"]
    );
    // A simple query that ends the group is part of it, and runs again with it.
    let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
    execute_unsynced(&mut c, "INSERT INTO t VALUES (6)").await;
    send(
        &mut c,
        FrontendMessage::Query {
            sql: "UPDATE hot SET n = n + 1 WHERE k = 1".to_owned(),
        },
    )
    .await;
    let mut out = until_ready(&mut c).await;
    out.extend(sync(&mut c).await);
    out.retain(|m| m != "ParseComplete" && m != "BindComplete");
    holder.await.unwrap();
    assert_eq!(out, ["C:INSERT 1", "C:UPDATE 1", "Z:I", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT k, n FROM hot ORDER BY k").await,
        ["T", "D:1,22", "D:2,1", "C:SELECT 2", "Z:I"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pipeline_group_is_not_run_again_when_it_cannot_be() {
    let (engine, mut c) = setup_hot().await;
    // With the retry switched off the conflict reaches the client and nothing is applied.
    assert_eq!(
        q(&mut c, "SET max_autocommit_retries = 0").await,
        ["C:SET", "Z:I"]
    );
    let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (5)",
            "UPDATE hot SET n = n + 1 WHERE k = 1",
        ],
    )
    .await;
    holder.await.unwrap();
    assert_eq!(out, ["C:INSERT 1", "E:40001", "Z:I"]);
    assert_eq!(
        q(&mut c, "RESET max_autocommit_retries").await,
        ["C:SET", "Z:I"]
    );
    // A statement whose effect the rollback does not undo keeps the group from running again.
    let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (5)",
            "SELECT nusadb_try_advisory_lock(7)",
            "UPDATE hot SET n = n + 1 WHERE k = 1",
        ],
    )
    .await;
    holder.await.unwrap();
    assert_eq!(
        out,
        ["C:INSERT 1", "D:true", "C:SELECT 1", "E:40001", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}

/// Send a `Bind` of a prepared statement that does not exist: an error that leaves the
/// transaction as it was.
async fn bind_unknown(conn: &mut Conn) {
    send(
        conn,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: "nosuch".to_owned(),
            params: vec![],
            result_formats: vec![],
        },
    )
    .await;
}

#[tokio::test]
async fn an_error_outside_any_statement_still_rolls_back_the_pipeline() {
    let (_engine, mut c) = setup().await;
    // A `Bind` error after a statement: `Sync` rolls the statement back.
    execute_unsynced(&mut c, "INSERT INTO t VALUES (1)").await;
    bind_unknown(&mut c).await;
    send(
        &mut c,
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
    )
    .await;
    assert_eq!(sync(&mut c).await, ["C:INSERT 1", "E:26000", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
    // A simple query after such an error is skipped, and commits nothing.
    execute_unsynced(&mut c, "INSERT INTO t VALUES (2)").await;
    bind_unknown(&mut c).await;
    send(
        &mut c,
        FrontendMessage::Query {
            sql: "INSERT INTO t VALUES (3)".to_owned(),
        },
    )
    .await;
    assert_eq!(sync(&mut c).await, ["C:INSERT 1", "E:26000", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn a_statement_that_runs_outside_transactions_may_open_a_pipeline() {
    // `CHECKPOINT` needs an engine with a log.
    let dir = std::env::temp_dir().join(format!("nusadb-pipeline-first-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let engine: Arc<dyn StorageEngine> =
        Arc::new(BtreeEngine::open(dir.join("btree.wal")).unwrap());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    assert_eq!(
        q(&mut c, "CREATE TABLE t (id INT PRIMARY KEY)").await,
        ["C:CREATE TABLE", "Z:I"]
    );
    // First in the pipeline it runs on its own; the statements after it share the implicit
    // transaction, which an error then rolls back without undoing the first.
    for first in ["CHECKPOINT", "VACUUM t"] {
        let tag = if first == "CHECKPOINT" {
            "C:CHECKPOINT"
        } else {
            "C:VACUUM"
        };
        let out = pipeline(&mut c, &[first, "INSERT INTO t VALUES (1)"]).await;
        assert_eq!(out, [tag, "C:INSERT 1", "Z:I"], "{first}");
        let out = pipeline(
            &mut c,
            &[
                first,
                "INSERT INTO t VALUES (2)",
                "INSERT INTO t VALUES (1)",
            ],
        )
        .await;
        assert_eq!(out, [tag, "C:INSERT 1", "E:23505", "Z:I"], "{first}");
        assert_eq!(
            q(&mut c, "SELECT id FROM t ORDER BY id").await,
            ["T", "D:1", "C:SELECT 1", "Z:I"]
        );
        assert_eq!(q(&mut c, "DELETE FROM t").await, ["C:DELETE 1", "Z:I"]);
    }
    drop(c);
    let _ = std::fs::remove_dir_all(&dir);
}
