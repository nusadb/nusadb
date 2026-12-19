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
use nusadb_wire::{
    BackendMessage, Connection, DescribeTarget, FrontendMessage, TxnStatus, handle_client,
};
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

/// Run one statement on its own through Parse / Bind / Execute / `Sync`, asking for its rows in
/// binary, and return the response without the parse and bind acknowledgements.
async fn binary_alone(conn: &mut Conn, sql: &str) -> Vec<String> {
    send(
        conn,
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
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
            result_formats: vec![1],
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

/// How many holds of advisory lock `key` the session has: release until one is refused.
async fn advisory_holds(conn: &mut Conn, key: i64) -> usize {
    let mut held = 0;
    while q(conn, &format!("SELECT nusadb_advisory_unlock({key})")).await
        == ["T", "D:true", "C:SELECT 1", "Z:I"]
    {
        held += 1;
    }
    held
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_that_did_what_a_rollback_keeps_is_not_run_again() {
    let (engine, mut c) = setup_hot().await;
    for sql in [
        "CREATE FUNCTION take_lock() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT nusadb_try_advisory_lock(42) $$",
        "CREATE FUNCTION take_lock_script() RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN PERFORM nusadb_try_advisory_lock(42); RETURN 1; END $$",
        "CREATE VIEW locking AS SELECT take_lock() AS taken",
        "CREATE TABLE stamped (id INT PRIMARY KEY)",
        "CREATE FUNCTION stamp() RETURNS TRIGGER LANGUAGE nusascript AS \
         $$ BEGIN PERFORM nusadb_try_advisory_lock(42); RETURN NEW; END $$",
        "CREATE TRIGGER stamp BEFORE INSERT ON stamped FOR EACH ROW EXECUTE FUNCTION stamp()",
        "CREATE SEQUENCE calls",
        "CREATE FUNCTION give_up() RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN PERFORM nextval('calls'); RAISE EXCEPTION 'busy' USING ERRCODE = '40001'; END $$",
    ] {
        assert_eq!(q(&mut c, sql).await.last().map(String::as_str), Some("Z:I"));
    }
    // A lock taken through a function, a routine, a view or a trigger is not given back by the
    // rollback, so the group is not run again: the conflict reaches the client and the lock is
    // held once.
    for first in [
        "SELECT take_lock()",
        "SELECT take_lock_script()",
        "SELECT taken FROM locking",
        "INSERT INTO stamped VALUES (1)",
    ] {
        let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
        let out = pipeline(&mut c, &[first, "UPDATE hot SET n = n + 1 WHERE k = 1"]).await;
        holder.await.unwrap();
        assert_eq!(
            out.get(out.len() - 2).map(String::as_str),
            Some("E:40001"),
            "{first}"
        );
        assert_eq!(advisory_holds(&mut c, 42).await, 1, "{first}");
    }
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM stamped").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
    // A routine that raises a conflict itself runs once, in a group as alone.
    let out = pipeline(&mut c, &["INSERT INTO t VALUES (1)", "SELECT give_up()"]).await;
    assert_eq!(out, ["C:INSERT 1", "E:40001", "Z:I"]);
    let out = pipeline(&mut c, &["SELECT give_up()"]).await;
    assert_eq!(out, ["E:40001", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT nextval('calls')").await,
        ["T", "D:3", "C:SELECT 1", "Z:I"]
    );
    // A statement alone is not run again either once it took a lock.
    let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
    let out = q(
        &mut c,
        "UPDATE hot SET n = n + 1 WHERE k = 1 AND take_lock_script() = 1",
    )
    .await;
    holder.await.unwrap();
    assert_eq!(out, ["E:40001", "Z:I"]);
    assert_eq!(advisory_holds(&mut c, 42).await, 1);
    // Nor is one whose rows are asked for in binary, which runs it buffered rather than streamed.
    let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
    let out = binary_alone(
        &mut c,
        "UPDATE hot SET n = n + 1 WHERE k = 1 AND take_lock_script() = 1",
    )
    .await;
    holder.await.unwrap();
    assert_eq!(out, ["E:40001", "Z:I"]);
    assert_eq!(advisory_holds(&mut c, 42).await, 1);
    // A group that did nothing of the kind is still run again.
    let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (2)",
            "UPDATE hot SET n = n + 1 WHERE k = 1",
        ],
    )
    .await;
    holder.await.unwrap();
    assert_eq!(out, ["C:INSERT 1", "C:UPDATE 1", "Z:I"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_or_the_timeout_stops_the_retries_of_a_group() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    // Open by hand to keep the cancel key.
    let (client, server) = tokio::io::duplex(64 * 1024);
    let _server = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut c = Connection::new(client);
    send(
        &mut c,
        FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "nusadb-root".to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    let mut key = None;
    loop {
        match next(&mut c).await {
            BackendMessage::BackendKeyData { pid, secret } => key = Some((pid, secret)),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    let (pid, secret) = key.unwrap();
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY)",
        "CREATE TABLE hot (k INT PRIMARY KEY, n INT)",
        "INSERT INTO hot VALUES (1, 0)",
    ] {
        assert_eq!(q(&mut c, sql).await.last().map(String::as_str), Some("Z:I"));
    }
    // A cancel request that arrives while the server waits to run the group again ends it with
    // 57014, not with the conflict once the retries run out.
    let holder = hold_hot_row(&engine, std::time::Duration::from_secs(2)).await;
    let started = std::time::Instant::now();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert!(nusadb_wire::cancel::cancel(pid, secret));
    });
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (1)",
            "UPDATE hot SET n = n + 1 WHERE k = 1",
        ],
    )
    .await;
    canceller.await.unwrap();
    assert_eq!(out.get(out.len() - 2).map(String::as_str), Some("E:57014"));
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    // The statement timeout counts from the group's first attempt, across its retries.
    assert_eq!(
        q(&mut c, "SET statement_timeout = 100").await,
        ["C:SET", "Z:I"]
    );
    let started = std::time::Instant::now();
    let out = pipeline(
        &mut c,
        &[
            "INSERT INTO t VALUES (1)",
            "UPDATE hot SET n = n + 1 WHERE k = 1",
        ],
    )
    .await;
    let took = started.elapsed();
    assert_eq!(out, ["C:INSERT 1", "E:57014", "Z:I"]);
    assert!(took >= std::time::Duration::from_millis(100), "{took:?}");
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    holder.await.unwrap();
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_whose_replies_were_sent_is_not_run_again() {
    let (engine, mut c) = setup_hot().await;
    // More than 64 KiB of rows leave the server before the conflict: running the group again
    // would send them twice, so the conflict reaches the client and nothing is applied.
    let holder = hold_hot_row(&engine, std::time::Duration::from_millis(50)).await;
    let out = pipeline(
        &mut c,
        &[
            "SELECT repeat('x', 1000) FROM generate_series(1, 100)",
            "INSERT INTO t VALUES (1)",
            "UPDATE hot SET n = n + 1 WHERE k = 1",
        ],
    )
    .await;
    holder.await.unwrap();
    let rows = out.iter().filter(|m| m.starts_with("D:")).count();
    let rest: Vec<&str> = out
        .iter()
        .filter(|m| !m.starts_with("D:"))
        .map(String::as_str)
        .collect();
    assert_eq!(rows, 100);
    assert_eq!(rest, ["C:SELECT 100", "C:INSERT 1", "E:40001", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn a_refused_simple_query_rolls_the_pipeline_back() {
    let (_engine, mut c) = setup().await;
    // A query refused before it runs (a syntax error) ends the pipeline's transaction too: the
    // statements before it are rolled back.
    execute_unsynced(&mut c, "INSERT INTO t VALUES (1)").await;
    execute_unsynced(&mut c, "INSERT INTO t VALUES (2)").await;
    send(
        &mut c,
        FrontendMessage::Query {
            sql: "INSERT INTO t VALUES (3); SELEC 1".to_owned(),
        },
    )
    .await;
    let mut out = until_ready(&mut c).await;
    out.extend(sync(&mut c).await);
    out.retain(|m| m != "ParseComplete" && m != "BindComplete");
    assert_eq!(out, ["C:INSERT 1", "C:INSERT 1", "E:42601", "Z:I", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_that_set_a_sequence_or_cancelled_a_session_is_not_run_again() {
    let (engine, mut c) = setup_hot().await;
    assert_eq!(
        q(&mut c, "CREATE SEQUENCE seq").await,
        ["C:CREATE SEQUENCE", "Z:I"]
    );
    // A rollback leaves a sequence where setval put it, and a cancel request stays sent, so a
    // group that did either is not run again: the conflict reaches the client.
    for first in [
        "SELECT setval('seq', 100)",
        "SELECT nusadb_cancel_session(999999)",
    ] {
        let holder = hold_hot_row(&engine, std::time::Duration::from_millis(20)).await;
        let out = pipeline(&mut c, &[first, "UPDATE hot SET n = n + 1 WHERE k = 1"]).await;
        holder.await.unwrap();
        assert_eq!(
            out.get(out.len() - 2).map(String::as_str),
            Some("E:40001"),
            "{first}: {out:?}"
        );
    }
    assert_eq!(
        q(&mut c, "SELECT nextval('seq')").await,
        ["T", "D:101", "C:SELECT 1", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT n FROM hot WHERE k = 1").await,
        ["T", "D:20", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn a_portal_refused_before_it_runs_fails_the_open_block() {
    let (_engine, mut c) = setup().await;
    // A statement prepared under a name is parsed when its portal runs. Run with a row limit (the
    // buffered path), its syntax error fails the block like any other error.
    for (max_rows, describe) in [(1, false), (0, true), (1, true)] {
        assert_eq!(q(&mut c, "BEGIN").await, ["C:BEGIN", "Z:T"]);
        assert_eq!(
            q(&mut c, "INSERT INTO t VALUES (1)").await,
            ["C:INSERT 1", "Z:T"]
        );
        send(
            &mut c,
            FrontendMessage::Parse {
                name: "bad".to_owned(),
                sql: "SELEC 1".to_owned(),
                param_types: vec![],
            },
        )
        .await;
        send(
            &mut c,
            FrontendMessage::Bind {
                portal: String::new(),
                statement: "bad".to_owned(),
                params: vec![],
                result_formats: vec![],
            },
        )
        .await;
        if describe {
            send(
                &mut c,
                FrontendMessage::Describe {
                    target: DescribeTarget::Portal,
                    name: String::new(),
                },
            )
            .await;
        }
        send(
            &mut c,
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows,
            },
        )
        .await;
        send(&mut c, FrontendMessage::Sync).await;
        let out = until_ready(&mut c).await;
        assert!(out.contains(&"E:42601".to_owned()), "{out:?}");
        assert_eq!(out.last().map(String::as_str), Some("Z:E"), "{out:?}");
        assert_eq!(q(&mut c, "SELECT 1").await, ["E:25P02", "Z:E"]);
        assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"]);
        send(
            &mut c,
            FrontendMessage::Close {
                target: DescribeTarget::Statement,
                name: "bad".to_owned(),
            },
        )
        .await;
        send(&mut c, FrontendMessage::Sync).await;
        until_ready(&mut c).await;
    }
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}
