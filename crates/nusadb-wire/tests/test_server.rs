//! Tests for `server` (`src/server.rs`) — the connection state machine, driven over an
//! in-memory duplex stream against a real `BtreeEngine`.

#![allow(
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::panic,
    clippy::items_after_statements,
    reason = "integration test harness asserts via unwrap/panic; linear protocol scripts with \
              per-test local helper fns"
)]

use std::sync::Arc;
use std::time::Duration;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{
    AuthStore, BackendMessage, Connection, DescribeTarget, FrontendMessage, TxnStatus,
    handle_client, handle_client_with,
};
use tokio::io::{AsyncRead, AsyncWrite};

async fn next<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>) -> BackendMessage {
    let frame = conn.read_frame().await.unwrap().unwrap();
    BackendMessage::decode(&frame).unwrap()
}

async fn query<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>, sql: &str) {
    conn.write_frame(
        &FrontendMessage::Query {
            sql: sql.to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
}

fn cc(tag: &str) -> BackendMessage {
    BackendMessage::CommandComplete {
        tag: tag.to_owned(),
    }
}

/// Consume the post-auth handshake chatter — `BackendKeyData` and the startup `ParameterStatus`
/// reports — up to and including the initial `ReadyForQuery(Idle)`.
async fn consume_until_ready<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>) {
    loop {
        match next(conn).await {
            BackendMessage::ReadyForQuery(status) => {
                assert_eq!(status, TxnStatus::Idle);
                return;
            },
            BackendMessage::BackendKeyData { .. } | BackendMessage::ParameterStatus { .. } => {},
            other => panic!("unexpected pre-ready handshake message: {other:?}"),
        }
    }
}

/// Send Startup and consume `AuthOk` + `BackendKeyData` + `ParameterStatus`* + the initial
/// `ReadyForQuery`.
async fn start_session<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>) {
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(conn).await, BackendMessage::AuthOk);
    consume_until_ready(conn).await;
}

/// A unique-key point lookup runs on the reactor-inline path — the fires counter
/// advances across the round trip (anti-vacuous-gate: the pin fails if the gate stops
/// admitting it) and the returned row is exact. A candidate WITHOUT a unique index (range
/// predicate / non-indexed column) still answers correctly through the pool fallback.
#[tokio::test]
async fn point_get_runs_inline_and_fallback_stays_correct() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let _handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE pt3 (id INT PRIMARY KEY, v TEXT)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;
    query(
        &mut conn,
        "INSERT INTO pt3 VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    )
    .await;
    assert_eq!(next(&mut conn).await, cc("INSERT 3"));
    consume_until_ready(&mut conn).await;

    // The unique-key lookup: exactly one row, and the inline counter must advance (tests share
    // the process, so assert a monotonic increase, not an exact delta).
    let before = nusadb_wire::server::inline_point_get_count();
    query(&mut conn, "SELECT v FROM pt3 WHERE id = 2").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["v".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"b".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready(&mut conn).await;
    assert!(
        nusadb_wire::server::inline_point_get_count() > before,
        "the unique-key lookup must run on the inline point-get path"
    );

    // Repeat inside an explicit transaction — the inline path serves the open-txn state too.
    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    consume_until_ready_in_txn(&mut conn).await;
    let before_txn = nusadb_wire::server::inline_point_get_count();
    query(&mut conn, "SELECT v FROM pt3 WHERE id = 3").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["v".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"c".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready_in_txn(&mut conn).await;
    assert!(nusadb_wire::server::inline_point_get_count() > before_txn);
    query(&mut conn, "COMMIT").await;
    assert_eq!(next(&mut conn).await, cc("COMMIT"));
    consume_until_ready(&mut conn).await;

    // The TRUE PUNT path: an equality conjunct on a NON-indexed column IS a
    // syntactic candidate, but it plans to a SeqScan — the plan-shape gate refuses INSIDE the
    // inline attempt and re-dispatches the cloned statement to the pool. The result must be
    // exact and the fires counter must NOT advance (the extended-query tests never touch the
    // simple-query inline gate, so the counter is quiet across this window).
    let before_punt = nusadb_wire::server::inline_point_get_count();
    query(&mut conn, "SELECT id FROM pt3 WHERE v = 'a'").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"1".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready(&mut conn).await;
    assert_eq!(
        nusadb_wire::server::inline_point_get_count(),
        before_punt,
        "a punted candidate must not count as an inline run"
    );

    // A range predicate is not even a candidate (no equality conjunct) — it skips the inline
    // branch entirely and answers from the pool: two rows in key order.
    query(&mut conn, "SELECT v FROM pt3 WHERE id > 1 ORDER BY id").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["v".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"b".to_vec())]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"c".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 2"));
    consume_until_ready(&mut conn).await;

    // A miss on the inline path is an empty, well-formed result — not an error.
    query(&mut conn, "SELECT v FROM pt3 WHERE id = 99").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["v".to_owned()]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 0"));
    consume_until_ready(&mut conn).await;
}

/// Like [`consume_until_ready`] but inside a transaction block (`ReadyForQuery(InTransaction)`).
async fn consume_until_ready_in_txn<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>) {
    loop {
        match next(conn).await {
            BackendMessage::ReadyForQuery(status) => {
                assert_eq!(status, TxnStatus::InTransaction);
                return;
            },
            BackendMessage::BackendKeyData { .. } | BackendMessage::ParameterStatus { .. } => {},
            other => panic!("unexpected pre-ready message: {other:?}"),
        }
    }
}

/// The startup handshake reports run-time parameters (`ParameterStatus`) — at least `server_version`
/// (non-empty) — between authentication and the initial `ReadyForQuery`, so a client can configure
/// itself without a round-trip query.
#[tokio::test]
async fn startup_handshake_reports_parameter_status() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let _handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);

    // Collect every pre-ready frame; one must be ParameterStatus { server_version, <non-empty> }.
    let mut server_version = None;
    loop {
        match next(&mut conn).await {
            BackendMessage::ReadyForQuery(_) => break,
            BackendMessage::ParameterStatus { name, value } if name == "server_version" => {
                server_version = Some(value);
            },
            BackendMessage::ParameterStatus { .. } | BackendMessage::BackendKeyData { .. } => {},
            other => panic!("unexpected pre-ready handshake message: {other:?}"),
        }
    }
    assert_eq!(
        server_version.as_deref(),
        Some(nusadb_wire::VERSION),
        "handshake must report the release version as server_version"
    );
}

/// Explicit transactions over the wire: ROLLBACK discards, COMMIT persists, the transaction status
/// byte tracks `I`/`T`/`E`, and a failed statement aborts the transaction until ROLLBACK.
#[tokio::test]
async fn explicit_transactions_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // BEGIN moves the session into a transaction (status `T`).
    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );

    // An INSERT inside the transaction keeps status `T`.
    query(&mut conn, "INSERT INTO t VALUES (1)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );

    // ROLLBACK discards the insert and returns to `I`.
    query(&mut conn, "ROLLBACK").await;
    assert_eq!(next(&mut conn).await, cc("ROLLBACK"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    query(&mut conn, "SELECT id FROM t").await;
    // No RowDescription rows — the rolled-back insert is gone (SELECT 0).
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 0"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // BEGIN; INSERT; COMMIT persists the row.
    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );
    query(&mut conn, "INSERT INTO t VALUES (2)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );
    query(&mut conn, "COMMIT").await;
    assert_eq!(next(&mut conn).await, cc("COMMIT"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    query(&mut conn, "SELECT id FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"2".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // A failed statement inside a transaction aborts it (status `E`); intervening statements are
    // rejected until ROLLBACK.
    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );
    query(&mut conn, "SELECT * FROM ghost").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Failed)
    );
    // A statement in the aborted transaction is rejected.
    query(&mut conn, "INSERT INTO t VALUES (3)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Failed)
    );
    // ROLLBACK recovers.
    query(&mut conn, "ROLLBACK").await;
    assert_eq!(next(&mut conn).await, cc("ROLLBACK"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // The committed row 2 is still the only one (3 was never inserted).
    query(&mut conn, "SELECT id FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"2".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Savepoints over the wire: `SAVEPOINT` / `RELEASE` / `ROLLBACK TO SAVEPOINT` work inside a
/// transaction; `ROLLBACK TO SAVEPOINT` undoes only the work after the savepoint and recovers a
/// failed transaction; a savepoint outside a transaction block is rejected.
#[tokio::test]
async fn savepoints_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // A savepoint outside a transaction block is rejected.
    query(&mut conn, "SAVEPOINT sp").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // BEGIN; INSERT(1); SAVEPOINT sp1; INSERT(2); ROLLBACK TO sp1 undoes only the second insert.
    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );
    query(&mut conn, "INSERT INTO t VALUES (1)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );
    query(&mut conn, "SAVEPOINT sp1").await;
    assert_eq!(next(&mut conn).await, cc("SAVEPOINT"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );
    query(&mut conn, "INSERT INTO t VALUES (2)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );
    query(&mut conn, "ROLLBACK TO SAVEPOINT sp1").await;
    assert_eq!(next(&mut conn).await, cc("ROLLBACK"));
    // Still inside the transaction after rolling back to the savepoint.
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );

    // A failed statement aborts the transaction, but ROLLBACK TO SAVEPOINT recovers it.
    query(&mut conn, "SELECT * FROM ghost").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Failed)
    );
    query(&mut conn, "ROLLBACK TO SAVEPOINT sp1").await;
    assert_eq!(next(&mut conn).await, cc("ROLLBACK"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );

    query(&mut conn, "COMMIT").await;
    assert_eq!(next(&mut conn).await, cc("COMMIT"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Only row 1 survived: row 2 was undone by ROLLBACK TO SAVEPOINT.
    query(&mut conn, "SELECT id FROM t ORDER BY id").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"1".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    drop(conn);
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn full_session_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));

    let mut conn = Connection::new(client);

    // Startup handshake.
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    // DDL + DML, each acknowledged by CommandComplete then ReadyForQuery.
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL, name TEXT)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    query(&mut conn, "INSERT INTO t VALUES (1, 'alice')").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // SELECT returns RowDescription + one DataRow + CommandComplete.
    query(&mut conn, "SELECT id, name FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned(), "name".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"1".to_vec()), Some(b"alice".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // A bad statement comes back as an Error, and the session stays usable.
    query(&mut conn, "SELECT * FROM ghost").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `SET` / `SHOW` / `RESET` work over the wire against a per-connection GUC store, and
/// `current_setting` reflects an earlier `SET`: closing the gap where `SHOW <guc>` over the wire
/// was rejected with "session-control requires a Session".
#[tokio::test]
async fn set_show_and_reset_session_variable_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    // SET records the value; the tag is the standard `SET`.
    query(&mut conn, "SET search_path = 'myschema'").await;
    assert_eq!(next(&mut conn).await, cc("SET"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // SHOW reads it back as a one-row result (this is the statement that used to be rejected).
    query(&mut conn, "SHOW search_path").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["search_path".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"myschema".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SHOW"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // `current_setting` observes the same SET (session state persists across statements).
    query(&mut conn, "SELECT current_setting('search_path')").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::RowDescription { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"myschema".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // RESET clears it; SHOW then reports the standard default `"$user", public` (like the reference
    // engine), not the empty string.
    query(&mut conn, "RESET search_path").await;
    assert_eq!(next(&mut conn).await, cc("SET"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    query(&mut conn, "SHOW search_path").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["search_path".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"\"$user\", public".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SHOW"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // A well-known read-only GUC still reports its honest built-in default over the wire.
    query(&mut conn, "SHOW server_version").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["server_version".to_owned()]
        }
    );
    match next(&mut conn).await {
        BackendMessage::DataRow { values } => {
            assert_eq!(values.len(), 1);
            assert_eq!(values[0].as_deref(), Some(nusadb_wire::VERSION.as_bytes()));
        },
        other => panic!("expected a DataRow for SHOW server_version, got {other:?}"),
    }
    assert_eq!(next(&mut conn).await, cc("SHOW"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Drive the extended-query protocol: Parse → Bind → Describe → Execute → Sync, plus Close.
#[tokio::test]
async fn extended_query_prepared_statement() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    // Startup, then seed a table via a simple query.
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    query(&mut conn, "INSERT INTO t VALUES (1), (2), (3)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 3"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Parse → Bind → Describe(portal) → Execute → Sync.
    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: "SELECT id FROM t ORDER BY id".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);

    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params: vec![],
            result_formats: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::BindComplete);

    conn.write_frame(
        &FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: "p".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );

    // Execute with max_rows = 2 → two rows then PortalSuspended.
    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 2,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"1".to_vec())]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"2".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, BackendMessage::PortalSuspended);

    // Execute again → the last row then CommandComplete.
    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"3".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 3"));

    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Close the portal.
    conn.write_frame(
        &FrontendMessage::Close {
            target: DescribeTarget::Portal,
            name: "p".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::CloseComplete);

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Re-executing one prepared statement with different parameters returns each parameter's own rows.
/// The per-connection plan cache keys on the SQL text, and a parameterized statement has its `$1`
/// substituted with the bound value before planning; if such a plan were served from that cache, a
/// second execution would return the first parameter's rows. Each execution here fetches every row
/// (`max_rows = 0`), the path that plans and streams the result inline.
#[tokio::test]
async fn reused_prepared_statement_returns_each_parameters_rows() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    query(&mut conn, "INSERT INTO t VALUES (1), (2), (3)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 3"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Parse the parameterized statement once.
    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: "SELECT id FROM t WHERE id = $1".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);

    // Re-bind the same portal with a fresh parameter each round; every round must return only the
    // row matching that round's value, never a cached plan from an earlier value.
    for id in 1..=3_i64 {
        let bytes = id.to_string().into_bytes();
        conn.write_frame(
            &FrontendMessage::Bind {
                portal: "p".to_owned(),
                statement: "s".to_owned(),
                params: vec![Some(bytes.clone())],
                result_formats: vec![],
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::BindComplete);

        conn.write_frame(
            &FrontendMessage::Execute {
                portal: "p".to_owned(),
                max_rows: 0,
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            next(&mut conn).await,
            BackendMessage::DataRow {
                values: vec![Some(bytes)]
            }
        );
        assert_eq!(next(&mut conn).await, cc("SELECT 1"));

        conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
            .await
            .unwrap();
        assert_eq!(
            next(&mut conn).await,
            BackendMessage::ReadyForQuery(TxnStatus::Idle)
        );
    }

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `Describe(Portal)` must report row metadata WITHOUT executing the statement: a mutating
/// statement must not take effect until `Execute`.
#[tokio::test]
async fn describe_portal_does_not_execute_the_statement() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Parse + Bind an INSERT, then Describe its portal.
    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: "INSERT INTO t VALUES (1)".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);
    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params: vec![],
            result_formats: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::BindComplete);
    // Describe(Portal) on an INSERT → NoData (no result columns), and crucially no row is inserted.
    conn.write_frame(
        &FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: "p".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::NoData);
    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // The table must still be empty — Describe did not run the INSERT.
    query(&mut conn, "SELECT id FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 0"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Execute actually performs the insert. The portal ended with the implicit transaction at
    // `Sync`, so it is bound again from the prepared statement, which outlives it.
    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params: vec![],
            result_formats: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::BindComplete);
    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Now the row is visible.
    query(&mut conn, "SELECT id FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"1".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Describe(Statement) reports the real number of `$n` placeholders in the prepared statement,
/// not a hard-coded 0, so a driver that introspects parameter count binds correctly.
#[tokio::test]
async fn describe_statement_reports_parameter_count() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    // Parse a statement with two placeholders, then Describe the statement.
    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: "SELECT * FROM t WHERE a = $1 AND b = $2".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);

    conn.write_frame(
        &FrontendMessage::Describe {
            target: DescribeTarget::Statement,
            name: "s".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ParameterDescription { count: 2 }
    );
    assert_eq!(next(&mut conn).await, BackendMessage::NoData);

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Extended query with a `$1` parameter: Parse a parameterized statement, Bind a value,
/// and confirm Execute returns the matching row.
#[tokio::test]
async fn extended_query_with_parameter() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL, name TEXT)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;
    query(
        &mut conn,
        "INSERT INTO t VALUES (1, 'alice'), (2, 'bob'), (3, 'carol')",
    )
    .await;
    assert_eq!(next(&mut conn).await, cc("INSERT 3"));
    let _ = next(&mut conn).await;

    // Parse a parameterized query, bind id = 2, and execute.
    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: "SELECT name FROM t WHERE id = $1".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);

    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params: vec![Some(b"2".to_vec())],
            result_formats: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::BindComplete);

    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"bob".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));

    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A `Bind` requesting the binary result format makes `Execute` emit binary `DataRow`
/// fields — an INT comes back as its 8-byte big-endian encoding, not decimal text.
#[tokio::test]
async fn binary_result_format_emits_binary_data_rows() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;
    query(&mut conn, "INSERT INTO t VALUES (1)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    let _ = next(&mut conn).await;

    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: "SELECT id FROM t".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);

    // Request the binary format for the single result column.
    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params: vec![],
            result_formats: vec![1],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::BindComplete);

    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    // `1` in binary = i64 big-endian, not the text "1".
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(1_i64.to_be_bytes().to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));

    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `COPY t FROM STDIN` drives the COPY sub-protocol: the server replies `CopyInResponse`, gathers
/// the client's `CopyData`/`CopyDone` stream (reassembled across chunks), bulk-loads it, and reports
/// `COPY n`. A `\N` field becomes SQL NULL.
#[tokio::test]
async fn copy_from_stdin_bulk_loads_rows() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL, name TEXT)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;

    query(&mut conn, "COPY t (id, name) FROM STDIN").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyInResponse {
            format: 0,
            columns: 2
        }
    );

    // Two chunks, split mid-line, to exercise reassembly. Row 3's name is `\N` (NULL).
    conn.write_frame(
        &FrontendMessage::CopyData {
            data: b"1\talice\n2\t".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(
        &FrontendMessage::CopyData {
            data: b"bob\n3\t\\N\n".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::CopyDone.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(next(&mut conn).await, cc("COPY 3"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    query(&mut conn, "SELECT id, name FROM t ORDER BY id").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned(), "name".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"1".to_vec()), Some(b"alice".to_vec())]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"2".to_vec()), Some(b"bob".to_vec())]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"3".to_vec()), None]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 3"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `COPY FROM` with a bad row aborts the whole load (all-or-nothing) and the session recovers.
#[tokio::test]
async fn copy_from_stdin_bad_row_aborts_the_load() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;

    query(&mut conn, "COPY t FROM STDIN").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyInResponse {
            format: 0,
            columns: 1
        }
    );
    // `oops` is not an integer → the load fails.
    conn.write_frame(
        &FrontendMessage::CopyData {
            data: b"1\noops\n".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::CopyDone.encode().unwrap())
        .await
        .unwrap();
    // The value error reports the data-exception class (22...), not the generic internal-error
    // code — a client can tell a bad value from an engine fault.
    match next(&mut conn).await {
        BackendMessage::Error { code, .. } => assert!(
            code.starts_with("22"),
            "an invalid COPY value should report a 22-class SQLSTATE, got {code}"
        ),
        other => panic!("expected an error, got {other:?}"),
    }
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Nothing was committed (all-or-nothing).
    query(&mut conn, "SELECT id FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 0"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A COPY that violates a unique/primary key reports the integrity-violation class (`23505`), not
/// the generic internal-error code — a client can branch on a duplicate the same as for an INSERT.
#[tokio::test]
async fn copy_from_stdin_duplicate_key_reports_integrity_class() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE u (id INT PRIMARY KEY)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;
    query(&mut conn, "INSERT INTO u VALUES (1)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;

    query(&mut conn, "COPY u FROM STDIN").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyInResponse {
            format: 0,
            columns: 1
        }
    );
    // Loading id 1 again collides with the existing primary key.
    conn.write_frame(
        &FrontendMessage::CopyData {
            data: b"1\n".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::CopyDone.encode().unwrap())
        .await
        .unwrap();
    match next(&mut conn).await {
        BackendMessage::Error { code, .. } => {
            assert_eq!(
                code, "23505",
                "a duplicate key in COPY should report unique_violation"
            );
        },
        other => panic!("expected an error, got {other:?}"),
    }
    consume_until_ready(&mut conn).await;

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `CHECKPOINT` holds up every session of the database while it runs, so it is a superuser's:
/// a role without the attribute, or a login with no role at all, is refused with `42501`, and a
/// superuser role that is not the bootstrap one runs it. The role decided on is the one the session
/// acts as: a superuser login that switched to a plain role is refused, and a member of a
/// superuser role runs it only once it has switched to that role.
#[tokio::test]
async fn checkpoint_is_refused_to_a_role_that_is_not_a_superuser() {
    // A durable engine: only it checkpoints.
    let dir = nusadb_test_utils::temp_dir();
    let engine: Arc<dyn StorageEngine> =
        Arc::new(BtreeEngine::open(dir.path().join("db")).unwrap());
    let mut outcomes = Vec::new();
    for (user, statements) in [
        (
            "nusadb-root",
            &[
                "CREATE ROLE plain LOGIN",
                "CREATE ROLE boss SUPERUSER LOGIN",
                "GRANT boss TO plain",
                "SET ROLE plain",
                "CHECKPOINT",
                "RESET ROLE",
                "CHECKPOINT",
            ][..],
        ),
        ("plain", &["CHECKPOINT", "SET ROLE boss", "CHECKPOINT"][..]),
        ("nobody", &["CHECKPOINT"][..]),
        ("boss", &["CHECKPOINT"][..]),
    ] {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        for sql in statements {
            query(&mut conn, sql).await;
            let (refused, outcome) = match next(&mut conn).await {
                BackendMessage::Error { code, .. } => (true, code),
                BackendMessage::CommandComplete { tag } => (false, tag),
                other => panic!("unexpected {other:?}"),
            };
            consume_until_ready(&mut conn).await;
            if *sql == "CHECKPOINT" {
                outcomes.push(format!("{user}: {outcome}"));
            } else {
                assert!(!refused, "{user}: {sql}: {outcome}");
            }
        }
        conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
            .await
            .unwrap();
        drop(conn);
        handle.await.unwrap().unwrap();
    }
    assert_eq!(
        outcomes,
        [
            "nusadb-root: 42501",
            "nusadb-root: CHECKPOINT",
            "plain: 42501",
            "plain: CHECKPOINT",
            "nobody: 42501",
            "boss: CHECKPOINT",
        ]
    );
}

/// `CHECKPOINT` inside a transaction block cannot quiesce the engine (this connection's own
/// transaction is active), so it reports the prerequisite-state class (`55000`), not the generic
/// internal-error code the raw I/O error would map to.
#[tokio::test]
async fn checkpoint_inside_a_transaction_reports_prerequisite_state() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "nusadb-root".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    consume_until_ready_in_txn(&mut conn).await;

    query(&mut conn, "CHECKPOINT").await;
    match next(&mut conn).await {
        BackendMessage::Error { code, .. } => assert_eq!(
            code, "55000",
            "CHECKPOINT inside a transaction should report object_not_in_prerequisite_state"
        ),
        other => panic!("expected an error, got {other:?}"),
    }
    // Drain to the next ReadyForQuery (any transaction status) — the error's aftermath is not what
    // this test asserts.
    loop {
        if matches!(next(&mut conn).await, BackendMessage::ReadyForQuery(_)) {
            break;
        }
    }

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `COPY t TO STDOUT` streams the table's rows back as `CopyOutResponse` + `CopyData` + `CopyDone`,
/// then `COPY n`. A NULL renders as the `\N` marker.
#[tokio::test]
async fn copy_to_stdout_streams_rows() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL, name TEXT)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;
    query(&mut conn, "INSERT INTO t VALUES (1, 'alice'), (2, NULL)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;

    query(&mut conn, "COPY t (id, name) TO STDOUT").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyOutResponse {
            format: 0,
            columns: 2
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyData {
            data: b"1\talice\n2\t\\N\n".to_vec()
        }
    );
    assert_eq!(next(&mut conn).await, BackendMessage::CopyDone);
    assert_eq!(next(&mut conn).await, cc("COPY 2"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `COPY ... TO STDOUT` renders a boolean as the interchange `t`/`f` — the form the load side reads
/// back — rather than the `true`/`false` display text a `SELECT` would show.
#[tokio::test]
async fn copy_to_stdout_renders_booleans_as_t_f() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE flags (id INT NOT NULL, ok BOOL)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;
    query(&mut conn, "INSERT INTO flags VALUES (1, true), (2, false)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;

    query(&mut conn, "COPY flags (id, ok) TO STDOUT").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyOutResponse {
            format: 0,
            columns: 2
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyData {
            data: b"1\tt\n2\tf\n".to_vec()
        }
    );
    assert_eq!(next(&mut conn).await, BackendMessage::CopyDone);
    assert_eq!(next(&mut conn).await, cc("COPY 2"));
    consume_until_ready(&mut conn).await;

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `COPY FROM STDIN` aborts once the cumulative `CopyData` exceeds the configured byte cap
/// instead of buffering without bound. The session stays in protocol sync and nothing is loaded.
#[tokio::test]
async fn copy_from_stdin_aborts_when_over_byte_cap() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    // A tiny 8-byte cap so a small payload trips the guard.
    let handle = tokio::spawn(handle_client_with(
        server,
        engine,
        None,
        None,
        None,
        None,
        None,
        Some(Duration::from_mins(1)),
        Some(8),
    ));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await; // ReadyForQuery
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;

    query(&mut conn, "COPY t FROM STDIN").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyInResponse {
            format: 0,
            columns: 1
        }
    );
    // First chunk (6 bytes) is under the cap; the second pushes the cumulative total over 8.
    conn.write_frame(
        &FrontendMessage::CopyData {
            data: b"1\n2\n3\n".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(
        &FrontendMessage::CopyData {
            data: b"4\n5\n6\n7\n".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::CopyDone.encode().unwrap())
        .await
        .unwrap();
    // The load is rejected with an error, and the session recovers to ReadyForQuery.
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // Nothing was committed — the over-cap load loaded zero rows.
    query(&mut conn, "SELECT id FROM t").await;
    let _ = next(&mut conn).await; // RowDescription
    assert_eq!(next(&mut conn).await, cc("SELECT 0"));
    let _ = next(&mut conn).await; // ReadyForQuery

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A connection that opens but never finishes the handshake is dropped after `handshake_timeout`,
/// freeing its slot, even though no idle timeout is configured (slowloris defence).
#[tokio::test]
async fn handshake_timeout_drops_a_stalled_connection() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    // No idle timeout, but a short handshake deadline that always applies.
    let handle = tokio::spawn(handle_client_with(
        server,
        engine,
        None,
        None,
        None,
        None,
        None,
        Some(Duration::from_millis(50)),
        None,
    ));
    // The client connects and then stalls — it never sends a Startup frame.
    let mut conn = Connection::new(client);

    // The server must close the connection on its own once the handshake deadline elapses, well
    // within this generous bound. A read on the client side then sees end-of-stream.
    let closed = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("server did not drop the stalled connection within the timeout");
    closed.unwrap().unwrap();
    assert!(
        conn.read_frame().await.unwrap().is_none(),
        "server should have closed the connection after the handshake timeout"
    );
}

/// Drive the client side of a SCRAM-SHA-256 handshake up to `client-final`, returning the
/// connection positioned to read the server's response. `password` is what the client proves.
async fn scram_handshake<S>(conn: &mut Connection<S>, user: &str, password: &str)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use nusadb_wire::auth::scram;

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: user.to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        next(conn).await,
        BackendMessage::AuthSasl {
            mechanisms: vec!["SCRAM-SHA-256".to_owned()],
        },
    );

    let client_nonce = scram::generate_nonce().unwrap();
    let client_first_bare = format!("n={user},r={client_nonce}");
    let client_first = format!("n,,{client_first_bare}");
    conn.write_frame(
        &FrontendMessage::SaslInitialResponse {
            mechanism: "SCRAM-SHA-256".to_owned(),
            data: client_first.into_bytes(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();

    let BackendMessage::AuthSaslContinue { data } = next(conn).await else {
        panic!("expected AuthSaslContinue");
    };
    let server_first_msg = String::from_utf8(data).unwrap();
    let server_first = scram::ServerFirst::parse(&server_first_msg).unwrap();
    let client_final = scram::client_final_message(
        password,
        "n,,",
        &client_first_bare,
        &server_first_msg,
        &server_first,
    )
    .unwrap();
    conn.write_frame(
        &FrontendMessage::SaslResponse {
            data: client_final.into_bytes(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
}

/// A correct password completes the SCRAM handshake and the session then works normally.
#[tokio::test]
async fn scram_authentication_succeeds_with_correct_password() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let auth = Arc::new(AuthStore::from_passwords([("alice", "s3cret")]).unwrap());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client_with(
        server,
        engine,
        None,
        None,
        None,
        Some(auth),
        None,
        None,
        None,
    ));
    let mut conn = Connection::new(client);

    scram_handshake(&mut conn, "alice", "s3cret").await;

    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::AuthSaslFinal { .. }
    ));
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    // The authenticated session runs queries normally.
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    let _ = next(&mut conn).await; // CommandComplete
    let _ = next(&mut conn).await; // ReadyForQuery

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A wrong password fails the handshake with an error and never reaches the query loop.
#[tokio::test]
async fn scram_authentication_fails_with_wrong_password() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let auth = Arc::new(AuthStore::from_passwords([("alice", "s3cret")]).unwrap());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client_with(
        server,
        engine,
        None,
        None,
        None,
        Some(auth),
        None,
        None,
        None,
    ));
    let mut conn = Connection::new(client);

    scram_handshake(&mut conn, "alice", "wrong-password").await;

    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// The server hands each session a `BackendKeyData`; a `CancelRequest` with that key on a fresh
/// connection is handled cleanly. With no statement in flight the cancel is a no-op, so the session
/// survives (the per-statement token is reset before each statement).
#[tokio::test]
async fn cancel_request_is_handled_and_an_idle_session_survives() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    let BackendMessage::BackendKeyData { pid, secret } = next(&mut conn).await else {
        panic!("expected BackendKeyData after AuthOk");
    };
    assert_ne!(pid, 0);
    // Skip the startup ParameterStatus reports up to the initial ReadyForQuery.
    consume_until_ready(&mut conn).await;

    // A separate connection sends a cancel request for this session's key.
    let (cancel_client, cancel_server) = tokio::io::duplex(1024);
    let cancel_handle = tokio::spawn(handle_client(cancel_server, Arc::clone(&engine)));
    let mut cancel_conn = Connection::new(cancel_client);
    cancel_conn
        .write_frame(
            &FrontendMessage::CancelRequest { pid, secret }
                .encode()
                .unwrap(),
        )
        .await
        .unwrap();
    // The cancel protocol is fire-and-disconnect (no read), so flush before dropping.
    cancel_conn.flush_now().await.unwrap();
    drop(cancel_conn);
    cancel_handle.await.unwrap().unwrap(); // the cancel connection closed cleanly

    // The original session is unharmed by a between-statement cancel.
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// An error inside an extended-query pipeline is reported, and the server then skips messages
/// until the next Sync (skip-until-Sync semantics).
#[tokio::test]
async fn extended_query_error_skips_until_sync() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    // Bind to a statement that was never parsed → Error, then the pipeline is poisoned until Sync.
    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "ghost".to_owned(),
            params: vec![],
            result_formats: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));

    // An Execute after the error is ignored (no reply) — only Sync gets a response.
    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn unknown_statement_and_portal_are_client_errors_not_engine_faults() {
    // Naming a statement or portal that does not exist is a mistake in the client's use of the
    // extended-query protocol. Reported as the internal-error class it reads to a driver, pool or
    // retry layer as "the server broke" — those layers branch on the SQLSTATE class, never on the
    // message. Each of the three paths below is asserted by CODE.
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    // Each case leaves the pipeline poisoned until Sync, so resynchronise between them.
    async fn code_of<S>(conn: &mut Connection<S>, frame: FrontendMessage) -> String
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        conn.write_frame(&frame.encode().unwrap()).await.unwrap();
        let code = match next(conn).await {
            BackendMessage::Error { code, .. } => code,
            other => panic!("expected an Error, got {other:?}"),
        };
        conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
            .await
            .unwrap();
        assert_eq!(
            next(conn).await,
            BackendMessage::ReadyForQuery(TxnStatus::Idle)
        );
        code
    }

    // Bind naming a statement that was never parsed → invalid_sql_statement_name.
    assert_eq!(
        code_of(
            &mut conn,
            FrontendMessage::Bind {
                portal: "p".to_owned(),
                statement: "ghost".to_owned(),
                params: vec![],
                result_formats: vec![],
            }
        )
        .await,
        "26000"
    );

    // Describe naming a statement that was never parsed → the same class.
    assert_eq!(
        code_of(
            &mut conn,
            FrontendMessage::Describe {
                target: DescribeTarget::Statement,
                name: "ghost".to_owned(),
            }
        )
        .await,
        "26000"
    );

    // Describe naming a portal that was never bound → invalid_cursor_name. This is the path that
    // discards the engine's own classification, so it is the one most likely to regress.
    assert_eq!(
        code_of(
            &mut conn,
            FrontendMessage::Describe {
                target: DescribeTarget::Portal,
                name: "ghost".to_owned(),
            }
        )
        .await,
        "34000"
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn describe_portal_reports_the_engines_own_error_class() {
    // Describing a portal resolves its row shape by analyzing the statement, so it can fail the same
    // ways execution does. The class must be the engine's own: a portal over a missing table is
    // `42P01`, exactly as executing it would report. Reporting the internal-error class here would
    // mean one statement answers with two different classes depending on whether the driver sent
    // Describe or Execute first.
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: "SELECT * FROM no_such_table".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);
    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params: vec![],
            result_formats: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::BindComplete);

    conn.write_frame(
        &FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: "p".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    match next(&mut conn).await {
        // Asserted by CODE, not by message: a driver branches on the class, and an assertion on the
        // text would pass just as well with the class flattened.
        BackendMessage::Error { code, .. } => assert_eq!(code, "42P01"),
        other => panic!("expected an Error naming the missing table, got {other:?}"),
    }

    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn rejects_missing_startup() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(4096);
    let handle = tokio::spawn(handle_client(server, engine));

    let mut conn = Connection::new(client);
    // Send a Query before Startup → server replies Error and closes.
    query(&mut conn, "SELECT 1").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));
    handle.await.unwrap().unwrap();
}

/// `Describe(Statement)` on a prepared statement that declares more `$n` placeholders than the
/// wire's u16 `ParameterDescription` count can carry must fail cleanly — not silently saturate the
/// reported count to `u16::MAX`, which would under-report the real parameter count.
#[tokio::test]
async fn describe_statement_with_too_many_params_fails_rather_than_saturating() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    // `$65536` → parameter_count = 65536, one past u16::MAX (the wire count field's capacity).
    conn.write_frame(
        &FrontendMessage::Parse {
            name: "big".to_owned(),
            sql: "SELECT $65536".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);

    conn.write_frame(
        &FrontendMessage::Describe {
            target: DescribeTarget::Statement,
            name: "big".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    // A clean error, NOT a ParameterDescription { count: u16::MAX } that under-reports.
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Row-level security is enforced by the **connection's authenticated user** over the wire,
/// not just in unit tests: a non-superuser connection is filtered by policy, the bootstrap
/// superuser bypasses RLS. This is the live-enforcement path we flagged as a pre-publish blocker.
#[tokio::test]
async fn row_level_security_is_enforced_per_connection_user() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    // Open a trust-on-startup connection declaring `user`, completing the handshake.
    async fn connect(
        engine: &Arc<dyn StorageEngine>,
        user: &str,
    ) -> (
        Connection<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        (conn, handle)
    }

    // Send `sql`, drain to ReadyForQuery, asserting no error.
    async fn run_ok(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) {
        query(conn, sql).await;
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => {
                    panic!("unexpected error for `{sql}`: {message}")
                },
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
    }

    // Send a single-column `SELECT id`, returning the id cells (raw bytes) in row order.
    async fn select_ids(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> Vec<Vec<u8>> {
        query(conn, sql).await;
        let mut ids = Vec::new();
        loop {
            match next(conn).await {
                BackendMessage::DataRow { values } => {
                    ids.push(values[0].clone().expect("non-null id"));
                },
                BackendMessage::Error { message, .. } => {
                    panic!("unexpected error for `{sql}`: {message}")
                },
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        ids
    }

    async fn terminate(
        mut conn: Connection<tokio::io::DuplexStream>,
        handle: tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
            .await
            .unwrap();
        drop(conn);
        handle.await.unwrap().unwrap();
    }

    // As the bootstrap superuser: create the table, enable RLS, and add an owner-scoped policy.
    let (mut su, su_handle) = connect(&engine, "nusadb-root").await;
    run_ok(&mut su, "CREATE TABLE doc (id INT NOT NULL, owner TEXT)").await;
    run_ok(
        &mut su,
        "INSERT INTO doc VALUES (1, 'alice'), (2, 'bob'), (3, 'alice')",
    )
    .await;
    run_ok(&mut su, "ALTER TABLE doc ENABLE ROW LEVEL SECURITY").await;
    // A policy names only roles that exist.
    run_ok(&mut su, "CREATE ROLE alice").await;
    run_ok(
        &mut su,
        "CREATE POLICY own ON doc FOR SELECT TO alice USING (owner = CURRENT_USER)",
    )
    .await;
    // Privileges are checked before row-level security: the policy narrows *which rows* a permitted
    // read returns, it does not itself grant the read. Without this the non-superuser connections
    // below would be refused outright and the test would stop exercising RLS at all. `PUBLIC` keeps
    // the grant off the policy's own `TO alice` axis, so the filtering assertions still isolate the
    // policy.
    run_ok(&mut su, "GRANT SELECT ON doc TO PUBLIC").await;
    // The superuser bypasses RLS: it sees all three rows.
    assert_eq!(
        select_ids(&mut su, "SELECT id FROM doc ORDER BY id")
            .await
            .len(),
        3
    );
    terminate(su, su_handle).await;

    // A non-superuser connection is filtered by the policy: alice sees only her two rows, and the
    // predicate's CURRENT_USER resolves to *this connection's* user.
    let (mut alice, alice_handle) = connect(&engine, "alice").await;
    assert_eq!(
        select_ids(&mut alice, "SELECT id FROM doc ORDER BY id").await,
        vec![b"1".to_vec(), b"3".to_vec()]
    );
    // COPY does not pass through the RLS-aware analyzer, so it fails closed for a non-superuser on
    // an RLS table — no wire path escapes enforcement.
    query(&mut alice, "COPY doc TO STDOUT").await;
    let mut copy_refused = false;
    loop {
        match next(&mut alice).await {
            BackendMessage::Error { message, .. } => {
                assert!(
                    message.contains("row-level security"),
                    "COPY refusal should cite row-level security, got: {message}"
                );
                copy_refused = true;
            },
            BackendMessage::ReadyForQuery(_) => break,
            other => panic!("unexpected message during COPY refusal: {other:?}"),
        }
    }
    assert!(
        copy_refused,
        "COPY must be refused for a non-superuser on an RLS table"
    );
    terminate(alice, alice_handle).await;

    // A different non-superuser the policy does not name sees nothing (default-deny).
    let (mut carol, carol_handle) = connect(&engine, "carol").await;
    assert!(
        select_ids(&mut carol, "SELECT id FROM doc")
            .await
            .is_empty()
    );
    terminate(carol, carol_handle).await;
}

/// `COPY` is gated by the privilege catalog, not just by row-level security.
///
/// `COPY` never reaches the analyzer — the wire layer drives it straight against the engine — so
/// the privilege check the analyzer would have raised has to be raised at that gate instead.
/// Before it was, `COPY t TO STDOUT` read every row of any non-RLS table for any connected role,
/// and `COPY t FROM STDIN` wrote it: a complete bypass of the feature privileges exist to provide.
#[tokio::test]
async fn copy_is_refused_without_the_matching_table_privilege() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    async fn connect(
        engine: &Arc<dyn StorageEngine>,
        user: &str,
    ) -> (
        Connection<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        (conn, handle)
    }

    /// Drain a statement, returning the error message if one arrived. A refused `COPY FROM` must
    /// be refused before the server asks for its data: if it asks, the load is abandoned and the
    /// outcome says so instead of waiting for a refusal that only comes after an upload.
    async fn outcome(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> Option<String> {
        query(conn, sql).await;
        let mut err = None;
        let mut asked_for_data = false;
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => err = Some(message),
                BackendMessage::CopyInResponse { .. } => {
                    asked_for_data = true;
                    conn.write_frame(
                        &FrontendMessage::CopyFail {
                            message: "abandoned by the test".to_owned(),
                        }
                        .encode()
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                },
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        if asked_for_data {
            return Some(format!(
                "the server asked for the data of `{sql}` before refusing it"
            ));
        }
        err
    }

    let (mut su, su_handle) = connect(&engine, "nusadb-root").await;
    assert!(
        outcome(&mut su, "CREATE TABLE secret (id INT NOT NULL)")
            .await
            .is_none()
    );
    assert!(
        outcome(&mut su, "INSERT INTO secret VALUES (1), (2)")
            .await
            .is_none()
    );
    assert!(outcome(&mut su, "CREATE ROLE app LOGIN").await.is_none());

    // No grants: both directions must be refused, on a table with no row-level security at all.
    let (mut app, app_handle) = connect(&engine, "app").await;
    let read = outcome(&mut app, "COPY secret TO STDOUT")
        .await
        .expect("COPY TO must be refused without SELECT");
    assert!(
        read.contains("permission denied"),
        "refusal should name the privilege, got: {read}"
    );
    let write = outcome(&mut app, "COPY secret FROM STDIN")
        .await
        .expect("COPY FROM must be refused without INSERT");
    assert!(
        write.contains("permission denied"),
        "refusal should name the privilege, got: {write}"
    );

    // SELECT opens the read side and leaves the write side shut — one grant must not imply both.
    assert!(
        outcome(&mut su, "GRANT SELECT ON secret TO app")
            .await
            .is_none()
    );
    assert!(
        outcome(&mut app, "COPY secret TO STDOUT").await.is_none(),
        "COPY TO should be permitted once SELECT is granted"
    );
    assert!(
        outcome(&mut app, "COPY secret FROM STDIN")
            .await
            .is_some_and(|m| m.contains("permission denied")),
        "COPY FROM still needs INSERT"
    );

    // A qualified COPY must be checked against the object it will actually touch.
    //
    // The privilege catalog keys tables by canonical `schema.name`. When the qualifier is dropped
    // on the way to that key, owning a same-named table in the default schema buys access to a
    // table in another one — and owning it is self-serve, because creating a table makes you its
    // owner. The load resolves `app_ns.orders`; a check keyed `public.orders` is asking about a
    // different table entirely.
    assert!(outcome(&mut su, "CREATE SCHEMA app_ns").await.is_none());
    assert!(
        outcome(&mut su, "CREATE TABLE app_ns.orders (id INT NOT NULL)")
            .await
            .is_none()
    );
    assert!(
        outcome(&mut su, "INSERT INTO app_ns.orders VALUES (42)")
            .await
            .is_none()
    );
    // `app` owns a same-named table in the default schema, and nothing in `app_ns`.
    assert!(
        outcome(&mut app, "CREATE TABLE orders (id INT NOT NULL)")
            .await
            .is_none()
    );
    let cross = outcome(&mut app, "COPY app_ns.orders TO STDOUT")
        .await
        .expect("owning public.orders must not grant access to app_ns.orders");
    assert!(
        cross.contains("permission denied"),
        "refusal should name the privilege, got: {cross}"
    );
    let cross_write = outcome(&mut app, "COPY app_ns.orders FROM STDIN")
        .await
        .expect("owning public.orders must not grant writes to app_ns.orders");
    assert!(
        cross_write.contains("permission denied"),
        "refusal should name the privilege, got: {cross_write}"
    );

    // And the check is not merely refusing everything qualified: a real grant on the real object
    // opens it, so the key it builds is the one the catalog actually holds.
    assert!(
        outcome(&mut su, "GRANT SELECT ON app_ns.orders TO app")
            .await
            .is_none()
    );
    assert!(
        outcome(&mut app, "COPY app_ns.orders TO STDOUT")
            .await
            .is_none(),
        "COPY TO should be permitted once SELECT is granted on the qualified table"
    );

    terminate_conn(app, app_handle).await;
    terminate_conn(su, su_handle).await;
}

/// `REVOKE CREATE ON SCHEMA public FROM PUBLIC` takes effect over the wire: a plain role can no
/// longer create tables in `public` (42501), nor mint a schema of its own, while its temporary
/// tables and a later explicit grant keep working.
#[tokio::test]
async fn schema_create_privilege_is_enforced_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    async fn connect(
        engine: &Arc<dyn StorageEngine>,
        user: &str,
    ) -> (
        Connection<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        (conn, handle)
    }

    /// Drain a statement, returning `(sqlstate, message)` if an error arrived.
    async fn outcome(
        conn: &mut Connection<tokio::io::DuplexStream>,
        sql: &str,
    ) -> Option<(String, String)> {
        query(conn, sql).await;
        let mut err = None;
        loop {
            match next(conn).await {
                BackendMessage::Error { code, message } => err = Some((code, message)),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        err
    }

    let (mut su, su_handle) = connect(&engine, "nusadb-root").await;
    for sql in [
        "CREATE ROLE app LOGIN",
        "GRANT USAGE ON SCHEMA public TO app",
    ] {
        assert_eq!(outcome(&mut su, sql).await, None, "{sql}");
    }

    let (mut app, app_handle) = connect(&engine, "app").await;
    // The built-in default: creating in `public` works before anything is revoked.
    assert_eq!(
        outcome(&mut app, "CREATE TABLE early (id BIGINT)").await,
        None
    );

    for sql in [
        "REVOKE CREATE ON SCHEMA public FROM PUBLIC",
        "REVOKE CREATE ON SCHEMA public FROM app",
    ] {
        assert_eq!(outcome(&mut su, sql).await, None, "{sql}");
    }

    let (code, message) = outcome(&mut app, "CREATE TABLE evil (id BIGINT)")
        .await
        .expect("CREATE TABLE in a locked public schema must be refused");
    assert_eq!(code, "42501", "{message}");
    assert!(message.contains("schema \"public\""), "{message}");

    let (code, message) = outcome(&mut app, "CREATE SCHEMA evil_schema")
        .await
        .expect("a role without CREATEDB must not create a schema");
    assert_eq!(code, "42501", "{message}");

    // A temporary table lives in the connection's own temp schema and needs no grant.
    assert_eq!(
        outcome(&mut app, "CREATE TEMP TABLE scratch (id BIGINT)").await,
        None
    );

    assert_eq!(
        outcome(&mut su, "GRANT CREATE ON SCHEMA public TO app").await,
        None
    );
    assert_eq!(
        outcome(&mut app, "CREATE TABLE fine (id BIGINT)").await,
        None
    );

    terminate_conn(app, app_handle).await;
    terminate_conn(su, su_handle).await;
}

/// `COPY (<query>) TO STDOUT` is gated by the query's own analysis, not by a flat table check.
///
/// The query form carries no table name — the object it reads is whatever the inner SELECT names.
/// The dispatch gate that guards the table form keys its privilege check on that (empty) table name,
/// so before the fix every `COPY (SELECT ...) TO STDOUT` was refused with `permission denied on
/// table ` (empty) even for the table's owner. The query form must instead be analyzed exactly like
/// a direct SELECT: refused when the role lacks SELECT on the referenced table, and streamed once it
/// holds it.
#[tokio::test]
async fn copy_query_to_stdout_is_gated_by_the_querys_analysis() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    async fn connect(
        engine: &Arc<dyn StorageEngine>,
        user: &str,
    ) -> (
        Connection<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        (conn, handle)
    }

    /// Drain a plain statement, returning the error message if one arrived.
    async fn outcome(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> Option<String> {
        query(conn, sql).await;
        let mut err = None;
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => err = Some(message),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        err
    }

    /// Drive a `COPY ... TO STDOUT`: `Ok` with the concatenated `CopyData` payload, or `Err` with
    /// the relayed error message.
    async fn copy_out(
        conn: &mut Connection<tokio::io::DuplexStream>,
        sql: &str,
    ) -> Result<Vec<u8>, String> {
        query(conn, sql).await;
        let mut payload = Vec::new();
        let mut err = None;
        loop {
            match next(conn).await {
                BackendMessage::CopyData { data } => payload.extend_from_slice(&data),
                BackendMessage::Error { message, .. } => err = Some(message),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        err.map_or(Ok(payload), Err)
    }

    let (mut su, su_handle) = connect(&engine, "nusadb-root").await;
    assert!(
        outcome(
            &mut su,
            "CREATE TABLE ledger (id INT NOT NULL, amount INT NOT NULL)"
        )
        .await
        .is_none()
    );
    assert!(
        outcome(&mut su, "INSERT INTO ledger VALUES (1, 10), (2, 20)")
            .await
            .is_none()
    );
    assert!(outcome(&mut su, "CREATE ROLE reader LOGIN").await.is_none());

    // No grant yet: the query form is refused because its analysis raises SELECT on `ledger`, not
    // because of a flat (empty-named) table check.
    let (mut reader, reader_handle) = connect(&engine, "reader").await;
    let refused = copy_out(
        &mut reader,
        "COPY (SELECT id, amount FROM ledger) TO STDOUT",
    )
    .await
    .expect_err("COPY (query) must be refused without SELECT on the referenced table");
    assert!(
        refused.contains("permission denied"),
        "refusal should name the privilege, got: {refused}"
    );

    // Granting SELECT opens it — the empty-table-name check no longer denies the owner-equivalent.
    assert!(
        outcome(&mut su, "GRANT SELECT ON ledger TO reader")
            .await
            .is_none()
    );
    let streamed = copy_out(
        &mut reader,
        "COPY (SELECT id, amount FROM ledger ORDER BY id) TO STDOUT",
    )
    .await
    .expect("COPY (query) should stream once SELECT is granted");
    assert_eq!(
        streamed, b"1\t10\n2\t20\n",
        "the query form must stream exactly the SELECT's rows"
    );

    terminate_conn(reader, reader_handle).await;
    terminate_conn(su, su_handle).await;
}

/// A set-returning function in the SELECT list with ORDER BY on its output must stream every
/// expanded row over the wire, not just report the count. The plan is `Sort` above `ProjectSet`;
/// the streaming path reported `SELECT 3` while delivering zero `DataRow`s.
#[tokio::test]
async fn srf_with_order_by_streams_every_row() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    query(
        &mut conn,
        "SELECT unnest(ARRAY[30,10,20]) AS v ORDER BY v DESC",
    )
    .await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["v".to_owned()]
        }
    );
    let mut rows = Vec::new();
    let tag = loop {
        match next(&mut conn).await {
            BackendMessage::DataRow { values } => rows.push(values),
            BackendMessage::CommandComplete { tag } => break tag,
            other => panic!("unexpected frame: {other:?}"),
        }
    };
    assert_eq!(
        rows,
        vec![
            vec![Some(b"30".to_vec())],
            vec![Some(b"20".to_vec())],
            vec![Some(b"10".to_vec())],
        ],
        "every expanded, sorted row must be delivered"
    );
    assert_eq!(tag, "SELECT 3");
    consume_until_ready(&mut conn).await;

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Close a connection and join its task.
async fn terminate_conn(
    mut conn: Connection<tokio::io::DuplexStream>,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
) {
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A multi-row `SELECT` streams every row to the socket in order: `RowDescription`,
/// then one `DataRow` per row, then `CommandComplete` with the right count — the streamed frame
/// sequence is exactly what the buffered path produced.
#[tokio::test]
async fn large_select_streams_every_row_in_order() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    // Drain a statement to ReadyForQuery, asserting no error.
    async fn ok(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) {
        query(conn, sql).await;
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => panic!("unexpected error: {message}"),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
    }

    const N: i64 = 60;
    ok(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    let tuples = (0..N)
        .map(|i| format!("({i})"))
        .collect::<Vec<_>>()
        .join(", ");
    ok(&mut conn, &format!("INSERT INTO t VALUES {tuples}")).await;

    // RowDescription first.
    query(&mut conn, "SELECT id FROM t ORDER BY id").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );
    // Then exactly N DataRows, in ascending id order.
    for i in 0..N {
        match next(&mut conn).await {
            BackendMessage::DataRow { values } => {
                assert_eq!(values, vec![Some(i.to_string().into_bytes())], "row {i}");
            },
            other => panic!("expected DataRow {i}, got {other:?}"),
        }
    }
    // Then CommandComplete with the full count, then ReadyForQuery.
    assert_eq!(next(&mut conn).await, cc("SELECT 60"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Send Startup with a chosen protocol `minor` and consume the post-auth setup.
async fn start_session_minor<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
    minor: u16,
) {
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(conn).await, BackendMessage::AuthOk);
    consume_until_ready(conn).await;
}

/// A `minor >= 1` connection receives the typed `RowDescriptionTyped` (with per-column
/// type tags); a `minor = 0` connection receives the classic names-only `RowDescription`
/// (byte-identical to 1.0). Same query, two connections, two shapes.
#[tokio::test]
async fn typed_row_description_negotiated_by_minor() {
    use nusadb_core::ColumnType;
    use nusadb_wire::column_type_tag;

    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    // minor = 1 → typed metadata.
    start_session_minor(&mut conn, 1).await;
    query(
        &mut conn,
        "CREATE TABLE t (id INT NOT NULL, name TEXT, ok BOOL)",
    )
    .await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    query(&mut conn, "SELECT id, name, ok FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescriptionTyped {
            columns: vec![
                ("id".to_owned(), column_type_tag(ColumnType::Int)),
                ("name".to_owned(), column_type_tag(ColumnType::Text)),
                ("ok".to_owned(), column_type_tag(ColumnType::Bool)),
            ],
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 0"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    drop(conn);
    handle.await.unwrap().unwrap();

    // minor = 0 → classic untyped RowDescription (regression: 1.0 byte-identical).
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session_minor(&mut conn, 0).await;
    query(&mut conn, "SELECT id, name, ok FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned(), "name".to_owned(), "ok".to_owned()],
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 0"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `INSERT/UPDATE ... RETURNING` runs buffered then replays its row set into the wire sink, but it
/// must still advertise the projection's real per-column types — like a streamed SELECT — rather than
/// letting every column default to text. A strict-typed driver relies on `RETURNING id` being an
/// integer, not a string.
#[tokio::test]
async fn returning_row_description_is_typed() {
    use nusadb_core::ColumnType;
    use nusadb_wire::column_type_tag;

    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    start_session_minor(&mut conn, 1).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL, name TEXT)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    // The non-text `id` column must be typed `int`, and the computed `id + 1` too — not text.
    query(
        &mut conn,
        "INSERT INTO t VALUES (7, 'z') RETURNING id, name, id + 1",
    )
    .await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescriptionTyped {
            columns: vec![
                ("id".to_owned(), column_type_tag(ColumnType::Int)),
                ("name".to_owned(), column_type_tag(ColumnType::Text)),
                ("?column?".to_owned(), column_type_tag(ColumnType::Int)),
            ],
        }
    );
    // Drain the data row, command tag, and ready-for-query.
    while !matches!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    ) {}
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Protocol 1.2: an `ARRAY` column's type tag carries its element type for a `minor >= 2` connection
/// (so a client decodes the elements at their real type), while a `minor = 1` connection keeps the
/// plain `0x0F` ARRAY tag, so it stays backward compatible.
#[tokio::test]
async fn array_column_tag_carries_element_type_at_minor_2() {
    use nusadb_core::{ArrayElem, ColumnType};
    use nusadb_wire::{column_type_tag, column_type_tag_v2};

    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    // minor 2 → the array column's tag carries its INT element type (0x82).
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session_minor(&mut conn, 2).await;
    query(&mut conn, "SELECT ARRAY[1,2,3] AS a").await;
    match next(&mut conn).await {
        BackendMessage::RowDescriptionTyped { columns } => {
            assert_eq!(columns.len(), 1);
            assert_eq!(
                columns[0].1,
                column_type_tag_v2(ColumnType::Array(ArrayElem::Int))
            );
            assert_eq!(columns[0].1, 0x82);
        },
        other => panic!("expected RowDescriptionTyped, got {other:?}"),
    }
    while !matches!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    ) {}
    drop(conn);
    handle.await.unwrap().unwrap();

    // minor 1 → the array column keeps the plain ARRAY tag (0x0F), unchanged from 1.1.
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session_minor(&mut conn, 1).await;
    query(&mut conn, "SELECT ARRAY[1,2,3] AS a").await;
    match next(&mut conn).await {
        BackendMessage::RowDescriptionTyped { columns } => {
            assert_eq!(
                columns[0].1,
                column_type_tag(ColumnType::Array(ArrayElem::Int))
            );
            assert_eq!(columns[0].1, 0x0F);
        },
        other => panic!("expected RowDescriptionTyped, got {other:?}"),
    }
    while !matches!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    ) {}
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// One logical response leaves the server as **one** OS-level write (frame coalescing).
///
/// The pre-coalescing server wrote+flushed every backend frame individually, so a simple query
/// produced >=4 TCP segments (`RowDescription` / `DataRow` / `CommandComplete` / `ReadyForQuery`)
/// and the client's delayed-ACK put a ~40ms floor under every query. This pins the fix: the whole
/// startup burst is one write, and each simple-query response is one more.
#[tokio::test]
async fn query_response_is_coalesced_into_a_single_write() {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    /// Delegating stream wrapper that counts the `poll_write` calls that reach the transport.
    struct WriteCounting<S> {
        inner: S,
        writes: Arc<AtomicUsize>,
    }
    impl<S: AsyncRead + Unpin> AsyncRead for WriteCounting<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }
    impl<S: AsyncWrite + Unpin> AsyncWrite for WriteCounting<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
            if matches!(poll, Poll::Ready(Ok(_))) {
                self.writes.fetch_add(1, Ordering::SeqCst);
            }
            poll
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let writes = Arc::new(AtomicUsize::new(0));
    let counted = WriteCounting {
        inner: server,
        writes: Arc::clone(&writes),
    };
    let handle = tokio::spawn(handle_client(counted, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    // Startup: AuthOk + BackendKeyData + ParameterStatus* + ReadyForQuery arrive as ONE write.
    // (The bytes are only readable after the write was counted, so the assert cannot race.)
    start_session(&mut conn).await;
    assert_eq!(
        writes.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the whole startup burst must be coalesced into a single write"
    );

    // A simple query: RowDescription + DataRow + CommandComplete + ReadyForQuery — one more write.
    query(&mut conn, "SELECT 1").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::RowDescription { .. }
    ));
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::DataRow { .. }
    ));
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    assert_eq!(
        writes.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a simple-query response must be coalesced into a single write"
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    conn.flush_now().await.unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// the isolation level is honored over the wire, requested any of the three ways.
///
/// Observable behavior, not just a command tag: a REPEATABLE READ transaction keeps its snapshot
/// while a concurrent connection commits a row — under the old code every wire transaction ran
/// READ COMMITTED regardless, so the second read would have seen the new row.
#[tokio::test]
async fn transaction_isolation_is_settable_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client_a, server_a) = tokio::io::duplex(64 * 1024);
    let handle_a = tokio::spawn(handle_client(server_a, Arc::clone(&engine)));
    let mut a = Connection::new(client_a);
    start_session(&mut a).await;
    let (client_b, server_b) = tokio::io::duplex(64 * 1024);
    let handle_b = tokio::spawn(handle_client(server_b, Arc::clone(&engine)));
    let mut b = Connection::new(client_b);
    start_session(&mut b).await;

    /// Read a one-row/one-column SELECT result off `conn` and return the cell text.
    async fn one_cell<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>) -> String {
        let mut cell = None;
        loop {
            match next(conn).await {
                BackendMessage::DataRow { values } => {
                    cell = Some(String::from_utf8(values[0].clone().unwrap()).unwrap());
                },
                BackendMessage::ReadyForQuery(_) => return cell.expect("a data row"),
                BackendMessage::RowDescription { .. }
                | BackendMessage::RowDescriptionTyped { .. }
                | BackendMessage::CommandComplete { .. } => {},
                other => panic!("unexpected message: {other:?}"),
            }
        }
    }
    /// Run a statement expecting only a `CommandComplete` tag.
    async fn ok<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>, sql: &str) {
        query(conn, sql).await;
        assert!(
            matches!(next(conn).await, BackendMessage::CommandComplete { .. }),
            "expected success for {sql}"
        );
        loop {
            if matches!(next(conn).await, BackendMessage::ReadyForQuery(_)) {
                break;
            }
        }
    }

    ok(&mut a, "CREATE TABLE iso (id INT NOT NULL)").await;
    ok(&mut a, "INSERT INTO iso VALUES (1)").await;

    // Three ways to request REPEATABLE READ; each must hold its snapshot across B's commit.
    let setups: [&[&str]; 3] = [
        &["BEGIN ISOLATION LEVEL REPEATABLE READ"],
        &["BEGIN", "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"],
        &[
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "BEGIN",
        ],
    ];
    for (i, setup) in setups.iter().enumerate() {
        for stmt in *setup {
            ok(&mut a, stmt).await;
        }
        query(&mut a, "SELECT count(*) FROM iso").await;
        let before = one_cell(&mut a).await;
        ok(&mut b, "INSERT INTO iso VALUES (99)").await; // autocommit on the other connection
        query(&mut a, "SELECT count(*) FROM iso").await;
        let during = one_cell(&mut a).await;
        assert_eq!(
            before, during,
            "case {i}: a REPEATABLE READ snapshot must not see the concurrent commit"
        );
        ok(&mut a, "COMMIT").await;
        query(&mut a, "SELECT count(*) FROM iso").await;
        let after = one_cell(&mut a).await;
        assert_ne!(
            before, after,
            "case {i}: after COMMIT the new snapshot sees the committed row"
        );
        // Reset the session default so case 1/2 are not accidentally green via a leftover GUC.
        ok(&mut a, "RESET default_transaction_isolation").await;
    }

    // SHOW transaction_isolation reports the level actually enforced: the
    // active transaction's level inside a block, the session default outside one.
    ok(&mut a, "BEGIN ISOLATION LEVEL SERIALIZABLE").await;
    query(&mut a, "SHOW transaction_isolation").await;
    assert_eq!(one_cell(&mut a).await, "serializable");
    query(&mut a, "SELECT current_setting('transaction_isolation')").await;
    assert_eq!(one_cell(&mut a).await, "serializable");
    ok(&mut a, "COMMIT").await;
    query(&mut a, "SHOW transaction_isolation").await;
    assert_eq!(
        one_cell(&mut a).await,
        "read committed",
        "outside a block the session default is reported again"
    );
    ok(
        &mut a,
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .await;
    query(&mut a, "SHOW transaction_isolation").await;
    assert_eq!(
        one_cell(&mut a).await,
        "repeatable read",
        "in autocommit the session default is the effective level"
    );
    ok(&mut a, "RESET default_transaction_isolation").await;

    // SET TRANSACTION after a query in the block is refused (the reference engine: 25001) and aborts the block.
    ok(&mut a, "BEGIN").await;
    query(&mut a, "SELECT count(*) FROM iso").await;
    let _ = one_cell(&mut a).await;
    query(&mut a, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
    assert!(matches!(next(&mut a).await, BackendMessage::Error { .. }));
    assert_eq!(
        next(&mut a).await,
        BackendMessage::ReadyForQuery(TxnStatus::Failed)
    );
    ok(&mut a, "ROLLBACK").await;

    // Outside a transaction SET TRANSACTION has nothing to configure: refused, and the session's
    // default is left as it was (SET SESSION CHARACTERISTICS is the form that changes it).
    query(&mut a, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
    assert!(
        matches!(next(&mut a).await, BackendMessage::Error { ref code, .. } if code == "25P01")
    );
    assert_eq!(
        next(&mut a).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    query(&mut a, "SHOW transaction_isolation").await;
    assert_eq!(one_cell(&mut a).await, "read committed");

    // READ ONLY opens a read-only transaction.
    ok(&mut a, "BEGIN READ ONLY").await;
    query(&mut a, "SHOW transaction_read_only").await;
    assert_eq!(one_cell(&mut a).await, "on");
    ok(&mut a, "ROLLBACK").await;

    // An invalid default_transaction_isolation is rejected at SET (not silently at BEGIN).
    query(&mut a, "SET default_transaction_isolation = 'sirializable'").await;
    assert!(matches!(next(&mut a).await, BackendMessage::Error { .. }));
    assert_eq!(
        next(&mut a).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    for (mut conn, handle) in [(a, handle_a), (b, handle_b)] {
        conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
            .await
            .unwrap();
        conn.flush_now().await.unwrap();
        drop(conn);
        handle.await.unwrap().unwrap();
    }
}

/// `COPY FROM` into declared integer/float aliases: a BIGINT / SMALLINT / REAL
/// column bulk-loads exactly like its base type — the field is parsed by the column's *storage*
/// type, so an alias no longer falls to the Text path and dies at encode ("expected Int, found
/// Text") while the same INSERT worked.
#[tokio::test]
async fn copy_from_stdin_loads_bigint_and_alias_columns() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;
    query(
        &mut conn,
        "CREATE TABLE big (id BIGINT NOT NULL, small SMALLINT, r REAL)",
    )
    .await;
    let _ = next(&mut conn).await;
    let _ = next(&mut conn).await;

    query(&mut conn, "COPY big (id, small, r) FROM STDIN").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyInResponse {
            format: 0,
            columns: 3
        }
    );
    conn.write_frame(
        &FrontendMessage::CopyData {
            // An id beyond i32 proves the value really lands as a 64-bit integer.
            data: b"5000000000\t7\t1.5\n2\t\\N\t\\N\n".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::CopyDone.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(next(&mut conn).await, cc("COPY 2"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    query(&mut conn, "SELECT id, small, r FROM big ORDER BY id").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::RowDescription { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"2".to_vec()), None, None]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![
                Some(b"5000000000".to_vec()),
                Some(b"7".to_vec()),
                Some(b"1.5".to_vec())
            ]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 2"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    conn.flush_now().await.unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `SET statement_timeout` must actually arm the per-statement cancel timer — it used to be echoed
/// by `SHOW` but silently ignored (the timer read only the server's `--statement-timeout`):
/// an unparseable value is rejected at SET time (22023); an armed 1ms timeout cancels a deep
/// recursion with the standard `57014` (`query_canceled`); `0` opts the session back out.
#[tokio::test]
async fn session_statement_timeout_cancels_a_long_statement() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let _handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    // An unparseable value is rejected loudly at SET time, never stored-then-ignored.
    query(&mut conn, "SET statement_timeout = 'banana'").await;
    match next(&mut conn).await {
        BackendMessage::Error { code, message } => {
            assert_eq!(code, "22023", "expected invalid_parameter_value: {message}");
        },
        other => panic!("expected a 22023 error, got {other:?}"),
    }
    consume_until_ready(&mut conn).await;

    // Arm a 1ms session timeout, then run a recursion that takes far longer: the timer must trip
    // the cancel token and the statement must fail with query_canceled — not run to completion.
    query(&mut conn, "SET statement_timeout = '1ms'").await;
    assert_eq!(next(&mut conn).await, cc("SET"));
    consume_until_ready(&mut conn).await;
    query(
        &mut conn,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 2000000) \
         SELECT count(*) FROM r",
    )
    .await;
    loop {
        match next(&mut conn).await {
            BackendMessage::Error { code, message } => {
                assert_eq!(
                    code, "57014",
                    "expected query_canceled, got {code}: {message}"
                );
                break;
            },
            // The streaming path may announce the row shape before the cancellation lands.
            BackendMessage::RowDescription { .. } => {},
            BackendMessage::DataRow { .. } => {
                panic!("the statement completed despite the 1ms session statement_timeout")
            },
            other => panic!("unexpected message: {other:?}"),
        }
    }
    consume_until_ready(&mut conn).await;

    // `0` opts the session out of any timeout again: a small statement completes normally.
    query(&mut conn, "SET statement_timeout = '0'").await;
    assert_eq!(next(&mut conn).await, cc("SET"));
    consume_until_ready(&mut conn).await;
    query(
        &mut conn,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 100) \
         SELECT count(*) FROM r",
    )
    .await;
    let mut saw_row = false;
    loop {
        match next(&mut conn).await {
            BackendMessage::RowDescription { .. } => {},
            BackendMessage::DataRow { values } => {
                assert_eq!(values, vec![Some(b"100".to_vec())]);
                saw_row = true;
            },
            BackendMessage::CommandComplete { .. } => break,
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(saw_row, "the recursion result row never arrived");
    consume_until_ready(&mut conn).await;
}

// ---------------------------------------------------------------------------
// A fetch-all `Execute` (max_rows = 0) over a text-format portal streams its
// rows straight to the socket instead of materializing the whole result set first. These tests
// pin the observable protocol behaviour: rows arrive, `RowDescription` is NOT repeated on
// `Execute`, and every edge (empty result, re-`Execute`, parameters, binary fallback, error,
// transaction) matches the buffered path it replaces.
// ---------------------------------------------------------------------------

/// Start a server, finish startup, and seed `t(id INT)` with rows 1..=3. Returns the client
/// connection and the server task handle (await it after sending `Terminate`).
async fn seeded_three_rows() -> (
    Connection<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, engine));
    let mut conn = Connection::new(client);
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;
    query(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CommandComplete { .. }
    ));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    query(&mut conn, "INSERT INTO t VALUES (1), (2), (3)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 3"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    (conn, handle)
}

/// Send `Parse`/`Bind` for a text-result portal named `p` over statement `s`, expecting the
/// `ParseComplete`/`BindComplete` acknowledgements.
async fn parse_bind_text(
    conn: &mut Connection<tokio::io::DuplexStream>,
    sql: &str,
    params: Vec<Option<Vec<u8>>>,
) {
    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: sql.to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(conn).await, BackendMessage::ParseComplete);
    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params,
            result_formats: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(conn).await, BackendMessage::BindComplete);
}

/// Send `Execute(portal = "p", max_rows)` and `Sync`.
async fn execute_sync(conn: &mut Connection<tokio::io::DuplexStream>, max_rows: u32) {
    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
}

/// Core case: `Describe` sends `RowDescription`; a fetch-all `Execute` streams the `DataRow`s and
/// its `CommandComplete` — and must NOT repeat `RowDescription` (that is `Describe`'s job).
#[tokio::test]
async fn stream_portal_fetch_all_does_not_repeat_row_description() {
    let (mut conn, handle) = seeded_three_rows().await;
    parse_bind_text(&mut conn, "SELECT id FROM t ORDER BY id", vec![]).await;

    conn.write_frame(
        &FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: "p".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["id".to_owned()]
        }
    );

    execute_sync(&mut conn, 0).await;
    for expect in [b"1".to_vec(), b"2".to_vec(), b"3".to_vec()] {
        assert_eq!(
            next(&mut conn).await,
            BackendMessage::DataRow {
                values: vec![Some(expect)]
            }
        );
    }
    // No second `RowDescription` — the very next frame is `CommandComplete`, then `ReadyForQuery`.
    assert_eq!(next(&mut conn).await, cc("SELECT 3"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A fetch-all `Execute` with no preceding `Describe` still streams rows (and, per protocol,
/// still emits no `RowDescription` — the client chose not to ask for it).
#[tokio::test]
async fn stream_portal_fetch_all_without_describe_still_streams() {
    let (mut conn, handle) = seeded_three_rows().await;
    parse_bind_text(&mut conn, "SELECT id FROM t ORDER BY id", vec![]).await;
    execute_sync(&mut conn, 0).await;
    for expect in [b"1".to_vec(), b"2".to_vec(), b"3".to_vec()] {
        assert_eq!(
            next(&mut conn).await,
            BackendMessage::DataRow {
                values: vec![Some(expect)]
            }
        );
    }
    assert_eq!(next(&mut conn).await, cc("SELECT 3"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Empty result set: the stream emits `CommandComplete` (with a 0 count) and no `DataRow`s.
#[tokio::test]
async fn stream_portal_empty_result_sends_only_command_complete() {
    let (mut conn, handle) = seeded_three_rows().await;
    parse_bind_text(&mut conn, "SELECT id FROM t WHERE id > 100", vec![]).await;
    execute_sync(&mut conn, 0).await;
    assert_eq!(next(&mut conn).await, cc("SELECT 0"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Re-`Execute` a fully-streamed portal before `Sync`: it is a no-op (no rows, no second
/// `CommandComplete`) — matching the buffered path's drained-portal behaviour.
#[tokio::test]
async fn stream_portal_re_execute_after_drain_is_a_noop() {
    let (mut conn, handle) = seeded_three_rows().await;
    parse_bind_text(&mut conn, "SELECT id FROM t ORDER BY id", vec![]).await;

    // First `Execute` streams all three rows + `CommandComplete`.
    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    for expect in [b"1".to_vec(), b"2".to_vec(), b"3".to_vec()] {
        assert_eq!(
            next(&mut conn).await,
            BackendMessage::DataRow {
                values: vec![Some(expect)]
            }
        );
    }
    assert_eq!(next(&mut conn).await, cc("SELECT 3"));

    // Second `Execute` (no re-`Bind`) → drained portal → nothing emitted. `Sync` then replies.
    execute_sync(&mut conn, 0).await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A parameterised fetch-all stream applies the bound `$1` and returns the filtered rows.
#[tokio::test]
async fn stream_portal_with_parameter_filters_rows() {
    let (mut conn, handle) = seeded_three_rows().await;
    parse_bind_text(
        &mut conn,
        "SELECT id FROM t WHERE id > $1 ORDER BY id",
        vec![Some(b"1".to_vec())],
    )
    .await;
    execute_sync(&mut conn, 0).await;
    for expect in [b"2".to_vec(), b"3".to_vec()] {
        assert_eq!(
            next(&mut conn).await,
            BackendMessage::DataRow {
                values: vec![Some(expect)]
            }
        );
    }
    assert_eq!(next(&mut conn).await, cc("SELECT 2"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A binary result format cannot use the text stream: the portal falls back to the buffered
/// materialize-then-drain path and returns big-endian `int4` `DataRow`s.
#[tokio::test]
async fn stream_portal_binary_format_uses_buffered_path() {
    let (mut conn, handle) = seeded_three_rows().await;
    conn.write_frame(
        &FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: "SELECT id FROM t ORDER BY id".to_owned(),
            param_types: vec![],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::ParseComplete);
    conn.write_frame(
        &FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params: vec![],
            result_formats: vec![1], // binary
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::BindComplete);

    execute_sync(&mut conn, 0).await;
    for n in 1_i64..=3 {
        assert_eq!(
            next(&mut conn).await,
            BackendMessage::DataRow {
                values: vec![Some(n.to_be_bytes().to_vec())]
            }
        );
    }
    assert_eq!(next(&mut conn).await, cc("SELECT 3"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A fetch-all stream whose statement fails to plan reports `ErrorResponse`, skips frames until
/// `Sync`, and `Sync` then restores `ReadyForQuery` — matching the buffered error path.
#[tokio::test]
async fn stream_portal_error_recovers_at_sync() {
    let (mut conn, handle) = seeded_three_rows().await;
    parse_bind_text(&mut conn, "SELECT missing_col FROM t", vec![]).await;

    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::Error { .. }
    ));

    // A stray `Execute` before `Sync` is skipped (failed state); `Sync` clears it.
    conn.write_frame(
        &FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Inside an explicit transaction the fetch-all stream still works and `ReadyForQuery` reports the
/// in-transaction status, so the streamed path threads transaction state correctly.
#[tokio::test]
async fn stream_portal_fetch_all_inside_transaction() {
    let (mut conn, handle) = seeded_three_rows().await;
    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );

    parse_bind_text(&mut conn, "SELECT id FROM t ORDER BY id", vec![]).await;
    execute_sync(&mut conn, 0).await;
    for expect in [b"1".to_vec(), b"2".to_vec(), b"3".to_vec()] {
        assert_eq!(
            next(&mut conn).await,
            BackendMessage::DataRow {
                values: vec![Some(expect)]
            }
        );
    }
    assert_eq!(next(&mut conn).await, cc("SELECT 3"));
    // Still inside the transaction after the streamed `Execute`.
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );

    query(&mut conn, "COMMIT").await;
    assert_eq!(next(&mut conn).await, cc("COMMIT"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A name that exists and one that does not must draw the same reply to `client-first`. Matching
/// the wording is not enough on its own: SCRAM's `server-first` carries the user's salt, so a
/// server that refuses before sending it says "no such user" through the shape of the exchange, and
/// an attacker learns which names are real without ever guessing a password.
#[tokio::test]
async fn an_unknown_user_gets_the_same_reply_as_a_real_one() {
    use nusadb_wire::auth::scram;

    /// Drive client-first for `user` and report what the server replied with, plus the salt and
    /// iteration count it advertised.
    async fn probe(auth: &Arc<AuthStore>, user: &str) -> (String, Option<(String, u32)>) {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
        let auth = Arc::clone(auth);
        let (client, server) = tokio::io::duplex(64 * 1024);
        let _handle = tokio::spawn(handle_client_with(
            server,
            engine,
            None,
            None,
            None,
            Some(auth),
            None,
            None,
            None,
        ));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 1,
                user: user.to_owned(),
                database: "nusadb".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        let _offer = next(&mut conn).await;
        let nonce = scram::generate_nonce().unwrap();
        conn.write_frame(
            &FrontendMessage::SaslInitialResponse {
                mechanism: "SCRAM-SHA-256".to_owned(),
                data: format!("n,,n={user},r={nonce}").into_bytes(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        match next(&mut conn).await {
            BackendMessage::AuthSaslContinue { data } => {
                let msg = String::from_utf8(data).unwrap();
                let parsed = scram::ServerFirst::parse(&msg).unwrap();
                let mut salt = String::new();
                for b in &parsed.salt {
                    use std::fmt::Write as _;
                    write!(salt, "{b:02x}").unwrap();
                }
                (
                    "AuthSaslContinue".to_owned(),
                    Some((salt, parsed.iterations)),
                )
            },
            BackendMessage::Error { code, message } => (format!("Error {code}: {message}"), None),
            other => (format!("{other:?}"), None),
        }
    }

    // One store for every probe: an attacker hits one running server, so that is what must not
    // give the answer away.
    let auth = Arc::new(AuthStore::from_passwords([("alice", "s3cret")]).unwrap());
    let (known, known_params) = probe(&auth, "alice").await;
    let (unknown, unknown_params) = probe(&auth, "ghost").await;
    assert_eq!(
        known, unknown,
        "the reply to an unknown user must be indistinguishable from a real one"
    );
    let (known_salt, known_iters) = known_params.expect("a real user gets server-first");
    let (ghost_salt, ghost_iters) = unknown_params.expect("an unknown user gets server-first too");
    assert_eq!(
        known_iters, ghost_iters,
        "a differing iteration count would give the absence away"
    );
    assert_eq!(
        known_salt.len(),
        ghost_salt.len(),
        "a differing salt width classifies the name on its own"
    );

    // The stand-in salt is stable: one that changed between attempts would mark the name as absent
    // just as clearly as an early refusal.
    let (_, again) = probe(&auth, "ghost").await;
    let (ghost_salt_again, _) = again.expect("still server-first");
    assert_eq!(
        ghost_salt, ghost_salt_again,
        "the stand-in salt must be stable per name"
    );

    // And it is not the same salt another name would get.
    let (_, other) = probe(&auth, "phantom").await;
    let (other_salt, _) = other.expect("still server-first");
    assert_ne!(ghost_salt, other_salt, "two names must not share a salt");
}

/// Authenticating as an unknown user still fails — the stand-in credentials must not become a way
/// in. The proof cannot match, so the exchange ends in the same generic failure.
#[tokio::test]
async fn an_unknown_user_cannot_authenticate() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let auth = Arc::new(AuthStore::from_passwords([("alice", "s3cret")]).unwrap());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let _handle = tokio::spawn(handle_client_with(
        server,
        engine,
        None,
        None,
        None,
        Some(auth),
        None,
        None,
        None,
    ));
    let mut conn = Connection::new(client);

    scram_handshake(&mut conn, "ghost", "any-password").await;

    match next(&mut conn).await {
        BackendMessage::Error { code, message } => {
            assert_eq!(code, "XX000");
            assert!(
                message.contains("authentication failed"),
                "wanted the generic failure, got `{message}`"
            );
        },
        other => panic!("an unknown user must not authenticate; got {other:?}"),
    }
}

/// Answering an unknown name must not cost noticeably more than answering a real one. This is the
/// observable that replaced the frame-shape leak once before: deriving the stand-in through the
/// same PBKDF2 a real user was *created* with made the unknown path ~150x slower, because a real
/// user's authentication is only a map lookup. That gap classified a name from a single sample.
///
/// The bound is deliberately loose, because this measures a shared machine. That makes it a coarse
/// regression guard, not a proof of indistinguishability: it catches a key derivation put back at
/// its usual cost, and would miss one run at a heavily reduced iteration count, which would still
/// leak. What it defends is the mistake that was actually made here.
#[tokio::test]
async fn answering_an_unknown_user_costs_about_the_same_as_a_real_one() {
    use nusadb_wire::auth::scram;
    use std::time::Instant;

    async fn median_micros(auth: &Arc<AuthStore>, user: &str) -> u128 {
        let mut samples = Vec::new();
        for _ in 0..25 {
            let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
            let (client, server) = tokio::io::duplex(64 * 1024);
            let _handle = tokio::spawn(handle_client_with(
                server,
                engine,
                None,
                None,
                None,
                Some(Arc::clone(auth)),
                None,
                None,
                None,
            ));
            let mut conn = Connection::new(client);
            conn.write_frame(
                &FrontendMessage::Startup {
                    major: 1,
                    minor: 1,
                    user: user.to_owned(),
                    database: "nusadb".to_owned(),
                }
                .encode()
                .unwrap(),
            )
            .await
            .unwrap();
            let _offer = next(&mut conn).await;
            let nonce = scram::generate_nonce().unwrap();
            let started = Instant::now();
            conn.write_frame(
                &FrontendMessage::SaslInitialResponse {
                    mechanism: "SCRAM-SHA-256".to_owned(),
                    data: format!("n,,n={user},r={nonce}").into_bytes(),
                }
                .encode()
                .unwrap(),
            )
            .await
            .unwrap();
            let _server_first = next(&mut conn).await;
            samples.push(started.elapsed().as_micros());
        }
        samples.sort_unstable();
        samples[samples.len() / 2]
    }

    let auth = Arc::new(AuthStore::from_passwords([("alice", "s3cret")]).unwrap());
    // Warm up first, so cold-start cost does not land on whichever name is measured first — there
    // it would inflate the baseline a regression is compared against.
    let _warmup = median_micros(&auth, "alice").await;
    let known = median_micros(&auth, "alice").await.max(1);
    let unknown = median_micros(&auth, "ghost").await.max(1);
    assert!(
        unknown <= known * 20,
        "answering an unknown user took {unknown}us against {known}us for a real one; a gap this          size classifies a name by timing alone"
    );
    // The ratio alone is blind to a key derivation added to *both* paths: that leaks no name, but
    // it hands an unauthenticated caller several hundred microseconds of server work per
    // connection. So bound the absolute cost too. A PBKDF2 at the usual count is ~600us here;
    // answering from derived material is single-digit.
    for (label, measured) in [("a real user", known), ("an unknown user", unknown)] {
        assert!(
            measured < 200,
            "answering {label} took {measured}us; the pre-authentication path should not be              doing work an unauthenticated caller can conscript"
        );
    }
}

/// The classes a driver actually receives. `sqlstate()` is unit-tested next to its own definition,
/// but what a client acts on is the code carried in the error frame — so this checks the whole way
/// out, over a real session.
///
/// Before these were mapped, every one of them arrived as `XX000`: an ORM or migration tool asking
/// "is this my query's fault or the server's?" was told the server had faulted, on an ordinary
/// typo.
#[tokio::test]
async fn a_client_receives_the_class_of_its_own_mistake() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let _handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (id INT NOT NULL, s TEXT)").await;
    let _ = next(&mut conn).await; // CommandComplete
    let _ = next(&mut conn).await; // ReadyForQuery

    for (sql, want, what) in [
        ("SELECT FROM WHERE", "42601", "syntax_error"),
        ("SELECT * FROM ghost", "42P01", "undefined_table"),
        ("CREATE TABLE t (id INT)", "42P07", "duplicate_table"),
        ("SELECT ghost_col FROM t", "42703", "undefined_column"),
        // A qualified name whose schema is absent is an absent *relation* — the schema class is for
        // naming a schema that is not there, which is what dropping one does.
        ("SELECT * FROM ghost_schema.t", "42P01", "undefined_table"),
        // `3F000` is asserted at its production site instead: this session is not a superuser, so
        // `DROP SCHEMA` on an absent schema is answered by the ownership check before existence is
        // ever considered. An operator connecting with the rights to drop a schema does receive it.
        (
            "INSERT INTO t VALUES (1, 'a', 'extra')",
            "42601",
            "syntax_error",
        ),
        (
            "CREATE TABLE d (a INT, a TEXT)",
            "42701",
            "duplicate_column",
        ),
    ] {
        query(&mut conn, sql).await;
        match next(&mut conn).await {
            BackendMessage::Error { code, message } => assert_eq!(
                code, want,
                "`{sql}` should report {what} ({want}); got {code}: {message}"
            ),
            other => panic!("`{sql}` should have been refused; got {other:?}"),
        }
        let _ = next(&mut conn).await; // ReadyForQuery
    }

    // The session is unharmed by the refusals.
    query(&mut conn, "INSERT INTO t VALUES (1, 'ok')").await;
    match next(&mut conn).await {
        BackendMessage::CommandComplete { tag } => assert_eq!(tag, "INSERT 1"),
        other => panic!("the session should still work after the refusals; got {other:?}"),
    }
}

/// `Describe(Portal)` must authorize as the **assumed** role (after `SET ROLE`), not the login
/// role — otherwise it reports the columns of a table the acting role cannot read, a metadata
/// leak and a disagreement with what `Execute` would then refuse.
#[tokio::test]
async fn describe_portal_authorizes_as_the_assumed_role() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);

    // Log in as the bootstrap superuser.
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "nusadb-root".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    // Drain a simple query to its ReadyForQuery, asserting it did not error.
    async fn drain_ok(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) {
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => panic!("`{sql}` errored: {message}"),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
    }

    // A table only the superuser can read, and a weak role that holds nothing on it.
    query(&mut conn, "CREATE TABLE secret (id INT NOT NULL)").await;
    drain_ok(&mut conn, "CREATE TABLE secret").await;
    query(&mut conn, "CREATE ROLE weak LOGIN").await;
    drain_ok(&mut conn, "CREATE ROLE weak").await;

    // A helper: Parse + Bind a SELECT portal, ask to Describe it, and return whether the server
    // answered with row metadata (Ok) or an error (the acting role may not read it).
    async fn describe_select(conn: &mut Connection<tokio::io::DuplexStream>) -> Result<(), String> {
        conn.write_frame(
            &FrontendMessage::Parse {
                name: "s".to_owned(),
                sql: "SELECT id FROM secret".to_owned(),
                param_types: vec![],
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(conn).await, BackendMessage::ParseComplete);
        conn.write_frame(
            &FrontendMessage::Bind {
                portal: "p".to_owned(),
                statement: "s".to_owned(),
                params: vec![],
                result_formats: vec![],
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(conn).await, BackendMessage::BindComplete);
        conn.write_frame(
            &FrontendMessage::Describe {
                target: DescribeTarget::Portal,
                name: "p".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        let out = match next(conn).await {
            BackendMessage::RowDescription { .. } | BackendMessage::RowDescriptionTyped { .. } => {
                Ok(())
            },
            BackendMessage::Error { message, .. } => Err(message),
            other => panic!("unexpected Describe reply: {other:?}"),
        };
        // Drain the failed extended-query state (Sync → ReadyForQuery) so the next block is clean.
        conn.write_frame(&FrontendMessage::Sync.encode().unwrap())
            .await
            .unwrap();
        while !matches!(next(conn).await, BackendMessage::ReadyForQuery(_)) {}
        out
    }

    // As the login superuser, Describe succeeds.
    describe_select(&mut conn)
        .await
        .expect("superuser Describe should report the columns");

    // Switch to the weak role. Now Describe must be refused — the acting role cannot read `secret`.
    query(&mut conn, "SET ROLE weak").await;
    drain_ok(&mut conn, "SET ROLE weak").await;
    let denied = describe_select(&mut conn)
        .await
        .expect_err("Describe as the assumed weak role must be refused");
    assert!(
        denied.contains("permission denied"),
        "refusal should be a permission error, got: {denied}"
    );

    // Back to the superuser: Describe works again, proving the switch is what gated it.
    query(&mut conn, "RESET ROLE").await;
    drain_ok(&mut conn, "RESET ROLE").await;
    describe_select(&mut conn)
        .await
        .expect("Describe should report the columns again after RESET ROLE");

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Read a single-column result to completion: `RowDescription`, zero or more `DataRow`s,
/// `CommandComplete`, `ReadyForQuery`. Returns each row's first column (`None` for SQL NULL).
async fn select_first_col<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
) -> Vec<Option<Vec<u8>>> {
    let mut out = Vec::new();
    loop {
        match next(conn).await {
            BackendMessage::RowDescription { .. } | BackendMessage::CommandComplete { .. } => {},
            BackendMessage::DataRow { values } => out.push(values.into_iter().next().flatten()),
            BackendMessage::ReadyForQuery(_) => return out,
            other => panic!("unexpected message in result: {other:?}"),
        }
    }
}

/// Temporary tables over the wire: a temp table shadows a same-named durable `public` table for
/// unqualified reads on its own connection, is invisible to another connection, and is dropped when
/// its connection ends (step-10 end-to-end).
#[tokio::test]
async fn temp_table_shadows_isolated_and_dropped_on_disconnect() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    // Connection A: create a durable public.t, then a temp t shadowing it.
    let (client_a, server_a) = tokio::io::duplex(64 * 1024);
    let handle_a = tokio::spawn(handle_client(server_a, Arc::clone(&engine)));
    let mut a = Connection::new(client_a);
    start_session(&mut a).await;
    query(&mut a, "CREATE TABLE t (v INT)").await;
    select_first_col(&mut a).await;
    query(&mut a, "INSERT INTO t VALUES (100)").await;
    select_first_col(&mut a).await;
    query(&mut a, "CREATE TEMP TABLE t (v INT)").await;
    select_first_col(&mut a).await;
    query(&mut a, "INSERT INTO t VALUES (1)").await;
    select_first_col(&mut a).await;

    // Unqualified reads resolve to the temp table; the explicit `public.t` still reaches the durable
    // one. Run each twice so the plan-cache-bypass-while-temp-exists path is exercised on a reuse.
    for _ in 0..2 {
        query(&mut a, "SELECT v FROM t").await;
        assert_eq!(select_first_col(&mut a).await, vec![Some(b"1".to_vec())]);
        query(&mut a, "SELECT v FROM public.t").await;
        assert_eq!(select_first_col(&mut a).await, vec![Some(b"100".to_vec())]);
    }

    // A temp schema now exists for this connection.
    assert!(
        engine
            .list_schemas()
            .unwrap()
            .iter()
            .any(|(_, name)| name.starts_with("nusadb_temp_")),
        "connection A's temp schema should exist while it is connected"
    );

    // Connection B does not see A's temp table — an unqualified `t` resolves to the durable public
    // one (cross-session isolation).
    let (client_b, server_b) = tokio::io::duplex(64 * 1024);
    let handle_b = tokio::spawn(handle_client(server_b, Arc::clone(&engine)));
    let mut b = Connection::new(client_b);
    start_session(&mut b).await;
    query(&mut b, "SELECT v FROM t").await;
    assert_eq!(select_first_col(&mut b).await, vec![Some(b"100".to_vec())]);

    // Connection A disconnects: its temp schema (and temp table) is dropped by the disconnect handler.
    drop(a);
    handle_a.await.unwrap().unwrap();
    assert!(
        engine
            .list_schemas()
            .unwrap()
            .iter()
            .all(|(_, name)| !name.starts_with("nusadb_temp_")),
        "connection A's temp schema must be dropped on disconnect"
    );
    // The durable public.t is untouched by A's temp-schema teardown.
    query(&mut b, "SELECT v FROM t").await;
    assert_eq!(select_first_col(&mut b).await, vec![Some(b"100".to_vec())]);

    drop(b);
    handle_b.await.unwrap().unwrap();
}

// --- ON COMMIT temporary-table dispositions -------------------------------

/// Run a simple query and assert its command tag, consuming through `ReadyForQuery(Idle)`.
async fn run_tagged<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
    sql: &str,
    tag: &str,
) {
    query(conn, sql).await;
    assert_eq!(next(conn).await, cc(tag), "{sql}");
    consume_until_ready(conn).await;
}

/// Run a simple query expected to fail in autocommit: assert an `Error` frame, then the ready.
async fn run_error<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>, sql: &str) {
    query(conn, sql).await;
    assert!(
        matches!(next(conn).await, BackendMessage::Error { .. }),
        "expected an error for {sql}"
    );
    consume_until_ready(conn).await;
}

/// `ON COMMIT DELETE ROWS` empties the table at each autocommit statement's own commit, so an
/// autocommit INSERT's rows are gone by the following SELECT.
#[tokio::test]
async fn on_commit_delete_rows_empties_after_autocommit() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    run_tagged(
        &mut conn,
        "CREATE TEMP TABLE t (id INT) ON COMMIT DELETE ROWS",
        "CREATE TABLE",
    )
    .await;
    run_tagged(&mut conn, "INSERT INTO t VALUES (9)", "INSERT 1").await;
    query(&mut conn, "SELECT count(*) FROM t").await;
    assert_eq!(select_first_col(&mut conn).await, vec![Some(b"0".to_vec())]);

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `ON COMMIT DELETE ROWS` keeps rows visible within the explicit transaction that wrote them and
/// empties the table when that transaction commits.
#[tokio::test]
async fn on_commit_delete_rows_empties_after_explicit_commit() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    consume_until_ready_in_txn(&mut conn).await;
    query(
        &mut conn,
        "CREATE TEMP TABLE t (id INT) ON COMMIT DELETE ROWS",
    )
    .await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready_in_txn(&mut conn).await;
    query(&mut conn, "INSERT INTO t VALUES (1), (2)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 2"));
    consume_until_ready_in_txn(&mut conn).await;
    // Still inside the transaction: the rows are visible.
    query(&mut conn, "SELECT count(*) FROM t").await;
    assert_eq!(select_first_col(&mut conn).await, vec![Some(b"2".to_vec())]);
    // Committing empties the table.
    run_tagged(&mut conn, "COMMIT", "COMMIT").await;
    query(&mut conn, "SELECT count(*) FROM t").await;
    assert_eq!(select_first_col(&mut conn).await, vec![Some(b"0".to_vec())]);

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `ON COMMIT DROP` created as its own autocommit statement is dropped at that statement's commit —
/// the table is gone immediately.
#[tokio::test]
async fn on_commit_drop_removes_table_after_autocommit() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    run_tagged(
        &mut conn,
        "CREATE TEMP TABLE t (id INT) ON COMMIT DROP",
        "CREATE TABLE",
    )
    .await;
    // The table was dropped at its own commit, so referencing it now errors.
    run_error(&mut conn, "SELECT count(*) FROM t").await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `ON COMMIT DROP` in an explicit transaction drops the table when that transaction commits.
#[tokio::test]
async fn on_commit_drop_removes_table_after_explicit_commit() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    consume_until_ready_in_txn(&mut conn).await;
    query(&mut conn, "CREATE TEMP TABLE t (id INT) ON COMMIT DROP").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready_in_txn(&mut conn).await;
    query(&mut conn, "INSERT INTO t VALUES (1)").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready_in_txn(&mut conn).await;
    run_tagged(&mut conn, "COMMIT", "COMMIT").await;
    // Committed → the table has been dropped.
    run_error(&mut conn, "SELECT count(*) FROM t").await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// The default `ON COMMIT PRESERVE ROWS` is unchanged: the table and its rows persist across commits.
#[tokio::test]
async fn on_commit_preserve_rows_persists() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    run_tagged(
        &mut conn,
        "CREATE TEMP TABLE t (id INT) ON COMMIT PRESERVE ROWS",
        "CREATE TABLE",
    )
    .await;
    run_tagged(&mut conn, "INSERT INTO t VALUES (1)", "INSERT 1").await;
    // A later autocommit statement's commit does not empty a PRESERVE ROWS table.
    query(&mut conn, "SELECT count(*) FROM t").await;
    assert_eq!(select_first_col(&mut conn).await, vec![Some(b"1".to_vec())]);
    query(&mut conn, "SELECT count(*) FROM t").await;
    assert_eq!(select_first_col(&mut conn).await, vec![Some(b"1".to_vec())]);

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `ON COMMIT` on an ordinary (non-temporary) table is rejected — the clause is meaningless there.
#[tokio::test]
async fn on_commit_on_non_temp_table_is_rejected() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    run_error(&mut conn, "CREATE TABLE t (id INT) ON COMMIT DROP").await;
    run_error(&mut conn, "CREATE TABLE t2 (id INT) ON COMMIT DELETE ROWS").await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// An `ON COMMIT DROP` table whose creating transaction rolls back never existed — nothing is
/// dropped, and its registration is discarded so it cannot later fire against an unrelated table.
#[tokio::test]
async fn on_commit_drop_rollback_leaves_nothing_dangling() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "BEGIN").await;
    assert_eq!(next(&mut conn).await, cc("BEGIN"));
    consume_until_ready_in_txn(&mut conn).await;
    query(&mut conn, "CREATE TEMP TABLE t (id INT) ON COMMIT DROP").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready_in_txn(&mut conn).await;
    run_tagged(&mut conn, "ROLLBACK", "ROLLBACK").await;
    // The rolled-back table never existed.
    run_error(&mut conn, "SELECT count(*) FROM t").await;

    // A fresh PRESERVE ROWS temp table of the same name must survive later commits — proving the
    // discarded DROP registration is not dangling and does not fire against it.
    run_tagged(&mut conn, "CREATE TEMP TABLE t (id INT)", "CREATE TABLE").await;
    run_tagged(&mut conn, "INSERT INTO t VALUES (5)", "INSERT 1").await;
    // Another autocommit commit; a stale DROP would drop `t` here.
    query(&mut conn, "SELECT 1").await;
    assert_eq!(select_first_col(&mut conn).await, vec![Some(b"1".to_vec())]);
    query(&mut conn, "SELECT count(*) FROM t").await;
    assert_eq!(select_first_col(&mut conn).await, vec![Some(b"1".to_vec())]);

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A `POINT` and a `BOX` column render correctly over the real wire protocol — the SLT corpus
/// evaluates embedded, so this proves the wire value encoding (`value_to_field`) formats each
/// geometric value as its canonical text (`(x,y)` / normalized `(hx,hy),(lx,ly)`), not a debug or
/// byte dump.
#[tokio::test]
async fn geometry_renders_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (p point, b box)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;

    // The box corners are given lower-left first; the wire must show the normalized order.
    query(&mut conn, "INSERT INTO t VALUES ('(1,2)', '(1,1),(3,3)')").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, "SELECT p, b FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["p".to_owned(), "b".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"(1,2)".to_vec()), Some(b"(3,3),(1,1)".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready(&mut conn).await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A `CIRCLE` column renders correctly over the real wire protocol — this proves the wire value
/// encoding (`value_to_field`) formats a circle as its canonical text `<(cx,cy),r>`, not a debug or
/// byte dump. The paren input form also proves canonicalization happens before it reaches the wire.
#[tokio::test]
async fn circle_renders_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (c circle)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;

    // The paren input form must show up as the canonical <(cx,cy),r> on the wire.
    query(&mut conn, "INSERT INTO t VALUES ('((1.5,2.5),3.25)')").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, "SELECT c FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["c".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"<(1.5,2.5),3.25>".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready(&mut conn).await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `TSVECTOR` / `TSQUERY` columns render correctly over the real wire protocol — this proves the
/// wire value encoding (`value_to_field`) formats a full-text value as its canonical text, not a
/// debug or byte dump. The out-of-order literal input proves canonicalization happens before it
/// reaches the wire.
#[tokio::test]
async fn tsvector_and_tsquery_render_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (v tsvector, q tsquery)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;

    // The out-of-order tsvector lexemes must show up sorted+canonical on the wire; the tsquery keeps
    // its operand order.
    query(
        &mut conn,
        "INSERT INTO t VALUES ('dog:2 cat:1', 'dog & cat')",
    )
    .await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, "SELECT v, q FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["v".to_owned(), "q".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![
                Some(b"'cat':1 'dog':2".to_vec()),
                Some(b"'dog' & 'cat'".to_vec()),
            ]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready(&mut conn).await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// An `XML` column renders correctly over the real wire protocol — this proves the wire value
/// encoding (`value_to_field`) formats an `xml` value as its stored text, not a debug or byte dump.
/// The value is stored verbatim (attributes and whitespace preserved), so what comes back on the
/// wire is exactly what went in.
#[tokio::test]
async fn xml_renders_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (doc xml)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, r#"INSERT INTO t VALUES ('<a x="1">  t  </a>')"#).await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, "SELECT doc FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["doc".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(br#"<a x="1">  t  </a>"#.to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready(&mut conn).await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// An `LSEG` column renders correctly over the real wire protocol — this proves the wire value
/// encoding (`value_to_field`) formats a line segment as its canonical text `[(x1,y1),(x2,y2)]`, not
/// a debug or byte dump. The paren input form proves canonicalization happens before it reaches the
/// wire, and the reversed endpoints prove the segment order is preserved (no box-style
/// normalization).
#[tokio::test]
async fn lseg_renders_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (s lseg)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;

    // The paren input form with reversed endpoints must show up as the canonical, order-preserving
    // [(x1,y1),(x2,y2)] on the wire.
    query(&mut conn, "INSERT INTO t VALUES ('((3.5,4.5),(1.5,2.5))')").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, "SELECT s FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["s".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"[(3.5,4.5),(1.5,2.5)]".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready(&mut conn).await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A `LINE` column renders correctly over the real wire protocol — this proves the wire value
/// encoding (`value_to_field`) formats an infinite line as its canonical text `{A,B,C}`, not a debug
/// or byte dump. The two-point input form proves the parse-and-construct (`line_construct`) happens
/// before it reaches the wire.
#[tokio::test]
async fn line_renders_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (l line)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;

    // The two-point input form must show up as the constructed canonical coefficients {A,B,C} on the
    // wire: [(1,2),(3,4)] constructs to {1,-1,1}.
    query(&mut conn, "INSERT INTO t VALUES ('[(1,2),(3,4)]')").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, "SELECT l FROM t").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["l".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"{1,-1,1}".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 1"));
    consume_until_ready(&mut conn).await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A `PATH` column renders correctly over the real wire protocol — this proves the wire value
/// encoding (`value_to_field`) formats a path as its canonical text (open in brackets, closed in
/// parentheses), not a debug or byte dump, and that the variable-length vertex list survives the
/// encode intact.
#[tokio::test]
async fn path_renders_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (id int, p path)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;

    // An OPEN path keeps its brackets; a bare coordinate list becomes a CLOSED path in parentheses.
    query(&mut conn, "INSERT INTO t VALUES (1, '[(0,0),(1,1),(2,0)]')").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;
    query(&mut conn, "INSERT INTO t VALUES (2, '(0,0),(1,1),(2,0)')").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, "SELECT p FROM t ORDER BY id").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["p".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"[(0,0),(1,1),(2,0)]".to_vec())]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"((0,0),(1,1),(2,0))".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 2"));
    consume_until_ready(&mut conn).await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A `POLYGON` column renders correctly over the real wire protocol — this proves the wire value
/// encoding (`value_to_field`) formats a polygon as its canonical parenthesized text, not a debug or
/// byte dump, and that the variable-length vertex list survives the encode intact. A bare coordinate
/// list gains parentheses on render.
#[tokio::test]
async fn polygon_renders_over_the_wire() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    query(&mut conn, "CREATE TABLE t (id int, g polygon)").await;
    assert_eq!(next(&mut conn).await, cc("CREATE TABLE"));
    consume_until_ready(&mut conn).await;

    // A parenthesized polygon is unchanged; a bare coordinate list gains parentheses.
    query(
        &mut conn,
        "INSERT INTO t VALUES (1, '((0,0),(4,0),(4,4),(0,4))')",
    )
    .await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;
    query(&mut conn, "INSERT INTO t VALUES (2, '(0,0),(4,0),(4,4)')").await;
    assert_eq!(next(&mut conn).await, cc("INSERT 1"));
    consume_until_ready(&mut conn).await;

    query(&mut conn, "SELECT g FROM t ORDER BY id").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::RowDescription {
            columns: vec!["g".to_owned()]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"((0,0),(4,0),(4,4),(0,4))".to_vec())]
        }
    );
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::DataRow {
            values: vec![Some(b"((0,0),(4,0),(4,4))".to_vec())]
        }
    );
    assert_eq!(next(&mut conn).await, cc("SELECT 2"));
    consume_until_ready(&mut conn).await;

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Dropping a table you own must not switch off row-level security on someone else's.
///
/// The RLS marker used to record a bare table name, and `DROP TABLE` cleared it by that name. So a
/// user with no privileges beyond creating a table in the default schema could create one whose
/// name collided with a protected table in another schema, drop it, and the cascade would clear the
/// marker guarding the other one. Nothing was reported, and the protected rows became readable to
/// anyone holding SELECT.
///
/// Neither step is privileged: `CREATE TABLE` makes the creator the owner, and `DROP TABLE` is
/// gated on ownership rather than on superuser. The marker is keyed `(schema, table)` now, so the
/// drop can only clear its own.
#[tokio::test]
async fn dropping_a_same_named_table_does_not_clear_another_schemas_rls() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    async fn connect(
        engine: &Arc<dyn StorageEngine>,
        user: &str,
    ) -> (
        Connection<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        (conn, handle)
    }

    async fn outcome(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> Option<String> {
        query(conn, sql).await;
        let mut err = None;
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => err = Some(message),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        err
    }

    /// The rows a read returns, panicking on an error — a refusal here would be a different
    /// failure than the one under test and must not read as "no rows".
    async fn rows_of(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> Vec<Vec<u8>> {
        query(conn, sql).await;
        let mut ids = Vec::new();
        loop {
            match next(conn).await {
                BackendMessage::DataRow { values } => {
                    ids.push(values[0].clone().expect("non-null id"));
                },
                BackendMessage::Error { message, .. } => {
                    panic!("unexpected error for `{sql}`: {message}")
                },
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        ids
    }

    let (mut su, su_handle) = connect(&engine, "nusadb-root").await;
    for sql in [
        "CREATE SCHEMA vault",
        "CREATE TABLE vault.ledger (id INT NOT NULL, owner TEXT)",
        "INSERT INTO vault.ledger VALUES (91, 'alice'), (92, 'alice')",
        "ALTER TABLE vault.ledger ENABLE ROW LEVEL SECURITY",
        // Granted so the read below is refused by row-level security rather than by privileges —
        // otherwise the test would pass without RLS ever being consulted.
        "GRANT SELECT ON vault.ledger TO PUBLIC",
        "CREATE ROLE mallory LOGIN",
    ] {
        assert!(outcome(&mut su, sql).await.is_none(), "setup failed: {sql}");
    }

    let (mut mallory, mallory_handle) = connect(&engine, "mallory").await;
    assert!(
        rows_of(&mut mallory, "SELECT id FROM vault.ledger")
            .await
            .is_empty(),
        "the protected table must be unreadable before the attempt, or the test proves nothing"
    );

    // The whole attack, and every step of it is ordinary.
    assert!(
        outcome(&mut mallory, "CREATE TABLE ledger (id INT NOT NULL)")
            .await
            .is_none()
    );
    assert!(outcome(&mut mallory, "DROP TABLE ledger").await.is_none());

    assert!(
        rows_of(&mut mallory, "SELECT id FROM vault.ledger")
            .await
            .is_empty(),
        "dropping `public.ledger` cleared the marker protecting `vault.ledger`"
    );

    terminate_conn(mallory, mallory_handle).await;
    terminate_conn(su, su_handle).await;
}

/// A trigger declared on a temporary table must not fire on the durable table it shadows.
///
/// The trigger catalog recorded a bare table name, and the firing path matched on that name alone.
/// So an unprivileged user could create a temp table shadowing any durable one, declare a trigger
/// on their own temp table — which they own, so it is allowed — and the row would fire on every
/// write to the durable table by anyone.
///
/// The body runs as the *writer*, not the author: a nested statement is analysed under the invoking
/// user. So the author gets arbitrary SQL executed with the victim's privileges. This test pins the
/// author's body never running at all; the privilege context is what made it worth more than a
/// nuisance.
#[tokio::test]
async fn a_trigger_on_a_temp_table_does_not_fire_on_the_durable_one() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    async fn connect(
        engine: &Arc<dyn StorageEngine>,
        user: &str,
    ) -> (
        Connection<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        (conn, handle)
    }

    async fn outcome(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> Option<String> {
        query(conn, sql).await;
        let mut err = None;
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => err = Some(message),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        err
    }

    async fn count_of(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> Vec<Vec<u8>> {
        query(conn, sql).await;
        let mut out = Vec::new();
        loop {
            match next(conn).await {
                BackendMessage::DataRow { values } => {
                    out.push(values[0].clone().expect("non-null"));
                },
                BackendMessage::Error { message, .. } => {
                    panic!("unexpected error for `{sql}`: {message}")
                },
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        out
    }

    let (mut su, su_handle) = connect(&engine, "nusadb-root").await;
    for sql in [
        "CREATE TABLE victim (id INT NOT NULL)",
        "CREATE TABLE spy (id INT NOT NULL)",
        // Ordinary grants: alice may write the table, and may write `spy` herself. The second is
        // what makes the body's failure a question of *whose* trigger ran rather than of alice's
        // own rights.
        "GRANT INSERT ON victim TO PUBLIC",
        "GRANT INSERT ON spy TO PUBLIC",
        "GRANT SELECT ON spy TO PUBLIC",
        "CREATE ROLE mallory LOGIN",
        "CREATE ROLE alice LOGIN",
    ] {
        assert!(outcome(&mut su, sql).await.is_none(), "setup failed: {sql}");
    }

    {
        let (mut mallory, mallory_handle) = connect(&engine, "mallory").await;
        assert!(
            outcome(&mut mallory, "CREATE TEMP TABLE victim (id INT NOT NULL)")
                .await
                .is_none()
        );
        // Declared on her own temp table, which she owns — nothing here is illegitimate.
        assert!(
            outcome(
                &mut mallory,
                "CREATE TRIGGER tg AFTER INSERT ON victim FOR EACH ROW INSERT INTO spy VALUES (1)",
            )
            .await
            .is_none()
        );
        // And she can still drop it. The row is filed under her temp namespace, so a drop that
        // assumed the default one would miss it — leaving a trigger that can be created and never
        // removed, while the drop deleted a same-named trigger on someone else's table instead.
        assert!(
            outcome(&mut mallory, "DROP TRIGGER tg ON victim")
                .await
                .is_none(),
            "a trigger outside the default namespace must still be droppable by its author"
        );
        // Recreated, because the rest of the test is about it firing.
        assert!(
            outcome(
                &mut mallory,
                "CREATE TRIGGER tg AFTER INSERT ON victim FOR EACH ROW INSERT INTO spy VALUES (1)",
            )
            .await
            .is_none()
        );
        // Alice writes while mallory's session is still open. Closing it first tears down her
        // temp schema and purges the row, so the assertion below would hold because the row is
        // gone rather than because the firing path checks the namespace — the test would pass for
        // a second reason and stop detecting the defect it is about.
        let (mut alice, alice_handle) = connect(&engine, "alice").await;
        assert!(
            outcome(&mut alice, "INSERT INTO victim VALUES (5)")
                .await
                .is_none(),
            "the write itself is permitted"
        );
        terminate_conn(alice, alice_handle).await;

        terminate_conn(mallory, mallory_handle).await;
    }

    assert!(
        count_of(&mut su, "SELECT id FROM spy").await.is_empty(),
        "a trigger on mallory's temp table fired on the durable `public.victim`"
    );

    terminate_conn(su, su_handle).await;
}

/// A same-named recursive CTE must not disarm row-level security on a qualified table.
///
/// The recursive-CTE catalog shadows a real object of the same unqualified name, and its
/// row-security answer short-circuited on the name alone — so a qualified reference, which still
/// resolves to the real base table, was reported unprotected. The guard is narrowed to the two
/// probes it actually shadows, mirroring `lookup_table_in` beside it.
///
/// **The protected table has to appear in the RECURSIVE term.** The anchor is analysed against the
/// plain catalog, so a query naming it there never reaches the overlay and passes whether the
/// guard is right or wrong — the shape my first attempt at this test had.
///
/// The expected outcome is the anchor row alone: the guard delegating means the join reads the
/// table through its (default-deny) policies. Under the old guard it returned `false` and the scan
/// was left unfiltered, so the table's two rows came back as well.
///
/// Written against a connection because the in-process test catalog resolves only the default
/// namespace, so a qualified reference cannot be expressed there at all.
#[tokio::test]
async fn a_cte_cannot_disarm_row_security_on_a_qualified_table() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());

    async fn connect(
        engine: &Arc<dyn StorageEngine>,
        user: &str,
    ) -> (
        Connection<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        (conn, handle)
    }

    async fn outcome(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> Option<String> {
        query(conn, sql).await;
        let mut err = None;
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => err = Some(message),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        err
    }

    /// Rows returned, panicking on a refusal.
    ///
    /// Counting rows and ignoring an `Error` frame would read a failed statement as "no rows" and
    /// satisfy the assertion below for the wrong reason — the statement has to actually run for
    /// its emptiness to mean anything.
    async fn rows_returned(conn: &mut Connection<tokio::io::DuplexStream>, sql: &str) -> usize {
        query(conn, sql).await;
        let mut n = 0;
        loop {
            match next(conn).await {
                BackendMessage::DataRow { .. } => n += 1,
                BackendMessage::Error { message, .. } => {
                    panic!("`{sql}` was refused rather than returning rows: {message}")
                },
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        n
    }

    let (mut su, su_handle) = connect(&engine, "nusadb-root").await;
    for sql in [
        "CREATE SCHEMA vault",
        "CREATE TABLE vault.ledger (id INT NOT NULL)",
        "INSERT INTO vault.ledger VALUES (1), (2)",
        "ALTER TABLE vault.ledger ENABLE ROW LEVEL SECURITY",
        // Granted, so anything the reader sees is a row-security failure and not a privilege one.
        "GRANT SELECT ON vault.ledger TO PUBLIC",
        "CREATE ROLE mallory LOGIN",
    ] {
        assert!(outcome(&mut su, sql).await.is_none(), "setup failed: {sql}");
    }

    let (mut mallory, mallory_handle) = connect(&engine, "mallory").await;
    assert_eq!(
        rows_returned(&mut mallory, "SELECT id FROM vault.ledger").await,
        0,
        "the table must be unreadable plainly, or the CTE proves nothing"
    );
    // The qualified table sits in the recursive term, where the overlay is installed: joined
    // there, it is still filtered by its (default-deny) row-level security, so only the anchor
    // row comes back.
    assert_eq!(
        rows_returned(
            &mut mallory,
            "WITH RECURSIVE ledger(id) AS (SELECT 0 UNION ALL SELECT v.id FROM vault.ledger v JOIN ledger c ON c.id = 0) SELECT id FROM ledger",
        )
        .await,
        1,
        "row-level security must be consulted for `vault.ledger` in the recursive term"
    );

    terminate_conn(mallory, mallory_handle).await;
    terminate_conn(su, su_handle).await;
}

/// Send `msg` on `conn`.
async fn send<S: AsyncRead + AsyncWrite + Unpin>(conn: &mut Connection<S>, msg: FrontendMessage) {
    conn.write_frame(&msg.encode().unwrap()).await.unwrap();
}

/// Read up to and including the next `ReadyForQuery`, returning everything before it.
async fn until_ready<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
) -> Vec<BackendMessage> {
    let mut out = Vec::new();
    loop {
        match next(conn).await {
            BackendMessage::ReadyForQuery(_) => return out,
            other => out.push(other),
        }
    }
}

/// Parse `sql` with `types`, bind `values`, execute and sync; everything the server answered.
async fn run_typed<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
    sql: &str,
    types: Vec<u8>,
    values: &[&str],
) -> Vec<BackendMessage> {
    send(
        conn,
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: types,
        },
    )
    .await;
    send(
        conn,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: values.iter().map(|v| Some(v.as_bytes().to_vec())).collect(),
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
    send(conn, FrontendMessage::Sync).await;
    until_ready(conn).await
}

/// A parameter declared `TEXT` binds as text even when it looks like a number, and the other
/// declared types bind as exactly those types; an undeclared parameter's type is still inferred
/// from its text, and a value that is not of its declared type is refused.
#[tokio::test]
async fn declared_parameter_types_bind_as_declared() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;
    query(
        &mut conn,
        "CREATE TABLE t (s TEXT, n INT, d DATE, amount NUMERIC(10, 2), ok BOOL)",
    )
    .await;
    until_ready(&mut conn).await;

    // TEXT, INT, DATE, NUMERIC, BOOL.
    let answer = run_typed(
        &mut conn,
        "INSERT INTO t VALUES ($1, $2, $3, $4, $5)",
        vec![0x05, 0x02, 0x07, 0x04, 0x01],
        &["00123", "42", "2026-10-07", "12.5", "true"],
    )
    .await;
    assert!(answer.contains(&cc("INSERT 1")), "{answer:?}");
    // Compare against a declared TEXT parameter that looks like a float.
    let answer = run_typed(
        &mut conn,
        "INSERT INTO t (s) VALUES ($1)",
        vec![0x05],
        &["1e3"],
    )
    .await;
    assert!(answer.contains(&cc("INSERT 1")), "{answer:?}");

    query(
        &mut conn,
        "SELECT s, n, d, amount, ok FROM t WHERE s = '00123'",
    )
    .await;
    let rows = until_ready(&mut conn).await;
    let row = rows
        .iter()
        .find_map(|m| match m {
            BackendMessage::DataRow { values } => Some(values.clone()),
            _ => None,
        })
        .expect("the row with s = '00123'");
    let text: Vec<String> = row
        .into_iter()
        .map(|v| String::from_utf8(v.unwrap()).unwrap())
        .collect();
    assert_eq!(text, ["00123", "42", "2026-10-07", "12.50", "true"]);

    // A typed TEXT parameter compares as text.
    let answer = run_typed(
        &mut conn,
        "SELECT count(*) FROM t WHERE s = $1",
        vec![0x05],
        &["1e3"],
    )
    .await;
    assert!(
        answer.contains(&BackendMessage::DataRow {
            values: vec![Some(b"1".to_vec())]
        }),
        "{answer:?}"
    );

    // Undeclared: inferred from the text, as before (a number into TEXT is refused).
    let answer = run_typed(&mut conn, "INSERT INTO t (s) VALUES ($1)", vec![], &["007"]).await;
    assert!(
        answer
            .iter()
            .any(|m| matches!(m, BackendMessage::Error { .. })),
        "{answer:?}"
    );

    // A value that is not of its declared type, and an unknown tag, are refused.
    for (types, value) in [
        (vec![0x02], "abc"),
        (vec![0x01], "maybe"),
        (vec![0x7E], "x"),
    ] {
        let answer = run_typed(&mut conn, "SELECT $1", types, &[value]).await;
        let error = format!("{answer:?}");
        assert!(error.contains("parameter $1"), "{error}");
    }

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// The network, bit string, full-text, XML, range and geometric tags bind too: each value takes its
/// declared type, so it works where only that type fits (an operator, a function argument).
#[tokio::test]
async fn network_text_search_and_range_parameter_tags_bind() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    let cases: [(&str, Vec<u8>, &[&str], &str); 10] = [
        (
            "SELECT $1 >> $2",
            vec![0x13, 0x12],
            &["10.0.0.0/8", "10.1.2.3"],
            "true",
        ),
        (
            "SELECT $1 >> $2",
            vec![0x13, 0x12],
            &["10.0.0.0/8", "11.1.2.3"],
            "false",
        ),
        (
            "SELECT CAST($1 AS TEXT)",
            vec![0x11],
            &["08-00-2B-01-02-03"],
            "08:00:2b:01:02:03",
        ),
        (
            "SELECT CAST($1 AS TEXT)",
            vec![0x17],
            &["08:00:2b:01:02:03:04:05"],
            "08:00:2b:01:02:03:04:05",
        ),
        ("SELECT $1 || $2", vec![0x14, 0x15], &["101", "01"], "10101"),
        (
            "SELECT $1 @@ $2",
            vec![0x19, 0x1A],
            &["fat cat", "cat"],
            "true",
        ),
        (
            "SELECT CAST($1 AS TEXT)",
            vec![0x19],
            &["cat fat cat"],
            "'cat' 'fat'",
        ),
        (
            "SELECT CAST($1 AS TEXT)",
            vec![0x1B],
            &["<a>1</a>"],
            "<a>1</a>",
        ),
        ("SELECT $1::int4range @> 5", vec![0x16], &["[1,10)"], "true"),
        (
            "SELECT CAST($1::point AS TEXT)",
            vec![0x18],
            &["(1,2)"],
            "(1,2)",
        ),
    ];
    for (sql, types, values, want) in cases {
        let answer = run_typed(&mut conn, sql, types, values).await;
        assert!(
            answer.contains(&BackendMessage::DataRow {
                values: vec![Some(want.as_bytes().to_vec())]
            }),
            "{sql} with {values:?}: {answer:?}"
        );
    }

    // A value that is not of its declared type is refused.
    for (tag, value) in [(0x12, "not an address"), (0x11, "zz:zz"), (0x14, "102")] {
        let answer = run_typed(&mut conn, "SELECT $1", vec![tag], &[value]).await;
        assert!(
            answer
                .iter()
                .any(|m| matches!(m, BackendMessage::Error { .. })),
            "tag 0x{tag:02X} with {value:?}: {answer:?}"
        );
    }

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Statements the connection loop classifies by their first word (transaction control, `COPY`,
/// `LISTEN`/`NOTIFY`, a temporary table with `ON COMMIT`) behave the same with comments before them.
#[tokio::test]
async fn a_leading_comment_does_not_change_how_a_statement_runs() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    async fn run<S: AsyncRead + AsyncWrite + Unpin>(
        conn: &mut Connection<S>,
        sql: &str,
    ) -> (Vec<BackendMessage>, TxnStatus) {
        query(conn, sql).await;
        let mut got = Vec::new();
        loop {
            match next(conn).await {
                BackendMessage::ReadyForQuery(status) => return (got, status),
                other => got.push(other),
            }
        }
    }

    run(&mut conn, "CREATE TABLE t (id INT NOT NULL)").await;
    let (got, status) = run(&mut conn, "-- open a transaction\nBEGIN").await;
    assert_eq!((got, status), (vec![cc("BEGIN")], TxnStatus::InTransaction));
    run(&mut conn, "INSERT INTO t VALUES (1)").await;
    let (got, status) = run(&mut conn, "/* undo it */ ROLLBACK -- done").await;
    assert_eq!((got, status), (vec![cc("ROLLBACK")], TxnStatus::Idle));
    let (got, _) = run(
        &mut conn,
        "/* a /* nested */ note */ SELECT count(*) FROM t",
    )
    .await;
    assert!(got.contains(&cc("SELECT 1")), "{got:?}");
    assert!(
        got.iter().any(|m| matches!(m, BackendMessage::DataRow { values } if values == &vec![Some(b"0".to_vec())])),
        "the rolled-back row is gone: {got:?}"
    );

    query(&mut conn, "-- bulk load\nCOPY t FROM STDIN").await;
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::CopyInResponse {
            format: 0,
            columns: 1
        }
    );
    conn.write_frame(
        &FrontendMessage::CopyData {
            data: b"5\n6\n".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::CopyDone.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(next(&mut conn).await, cc("COPY 2"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );

    let (got, _) = run(&mut conn, "-- subscribe\nLISTEN ch").await;
    assert_eq!(got, vec![cc("LISTEN")]);
    let (got, _) = run(&mut conn, "/* ping */ NOTIFY ch, 'hi'").await;
    assert!(got.contains(&cc("NOTIFY")), "{got:?}");

    run(
        &mut conn,
        "-- scratch\nCREATE TEMPORARY TABLE scratch (v INT) ON /* each */ COMMIT DELETE ROWS",
    )
    .await;
    run(&mut conn, "BEGIN").await;
    run(&mut conn, "INSERT INTO scratch VALUES (1)").await;
    // The commit is recognized as one through its comment, so the ON COMMIT action fires.
    run(&mut conn, "/* done */ COMMIT").await;
    let (got, _) = run(&mut conn, "SELECT count(*) FROM scratch").await;
    assert!(
        got.iter().any(|m| matches!(m, BackendMessage::DataRow { values } if values == &vec![Some(b"0".to_vec())])),
        "ON COMMIT DELETE ROWS emptied the table: {got:?}"
    );

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// `COPY` into a partitioned table routes each row to its partition (refusing a row no partition
/// accepts, and the whole load with it), and `COPY` into a partition refuses a row outside its
/// bound. Nothing is ever stored in the partitioned table itself.
#[tokio::test]
async fn copy_into_a_partitioned_table_routes_rows_to_partitions() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    async fn run<S: AsyncRead + AsyncWrite + Unpin>(
        conn: &mut Connection<S>,
        sql: &str,
    ) -> Vec<BackendMessage> {
        query(conn, sql).await;
        let mut got = Vec::new();
        loop {
            match next(conn).await {
                BackendMessage::ReadyForQuery(_) => return got,
                other => got.push(other),
            }
        }
    }
    async fn copy<S: AsyncRead + AsyncWrite + Unpin>(
        conn: &mut Connection<S>,
        sql: &str,
        data: &[u8],
    ) -> Vec<BackendMessage> {
        query(conn, sql).await;
        assert!(matches!(
            next(conn).await,
            BackendMessage::CopyInResponse { .. }
        ));
        conn.write_frame(
            &FrontendMessage::CopyData {
                data: data.to_vec(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        conn.write_frame(&FrontendMessage::CopyDone.encode().unwrap())
            .await
            .unwrap();
        let mut got = Vec::new();
        loop {
            match next(conn).await {
                BackendMessage::ReadyForQuery(_) => return got,
                other => got.push(other),
            }
        }
    }
    fn count(messages: &[BackendMessage]) -> Option<Vec<u8>> {
        messages.iter().find_map(|m| match m {
            BackendMessage::DataRow { values } => values.first().cloned().flatten(),
            _ => None,
        })
    }
    fn failed(messages: &[BackendMessage]) -> bool {
        messages
            .iter()
            .any(|m| matches!(m, BackendMessage::Error { .. }))
    }

    run(
        &mut conn,
        "CREATE TABLE f (k INT NOT NULL, PRIMARY KEY (k)) PARTITION BY RANGE (k)",
    )
    .await;
    run(
        &mut conn,
        "CREATE TABLE f1 PARTITION OF f FOR VALUES FROM (0) TO (10)",
    )
    .await;
    run(
        &mut conn,
        "CREATE TABLE f2 PARTITION OF f FOR VALUES FROM (10) TO (20)",
    )
    .await;

    // 99 belongs to no partition: the whole load is refused.
    assert!(failed(
        &copy(&mut conn, "COPY f FROM STDIN", b"1\n15\n99\n").await
    ));
    assert_eq!(
        copy(&mut conn, "COPY f FROM STDIN", b"1\n15\n").await,
        vec![cc("COPY 2")]
    );
    assert!(failed(
        &copy(&mut conn, "COPY f1 FROM STDIN", b"16\n").await
    ));
    assert_eq!(
        copy(&mut conn, "COPY f1 FROM STDIN", b"5\n").await,
        vec![cc("COPY 1")]
    );
    assert_eq!(
        count(&run(&mut conn, "SELECT count(*) FROM f1").await),
        Some(b"2".to_vec())
    );
    assert_eq!(
        count(&run(&mut conn, "SELECT count(*) FROM f2").await),
        Some(b"1".to_vec())
    );
    assert_eq!(
        count(&run(&mut conn, "SELECT count(*) FROM ONLY f").await),
        Some(b"0".to_vec())
    );

    // A load of many batches is one statement: its statement triggers fire once each, on a
    // partitioned table and on a plain one alike.
    for sql in [
        "CREATE TABLE stmt_log (tbl TEXT, timing TEXT)",
        "CREATE TABLE g (k INT)",
        "CREATE FUNCTION log_stmt() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN \
         INSERT INTO stmt_log VALUES (TG_TABLE_NAME, TG_WHEN); END $$",
        "CREATE TRIGGER f_stmt BEFORE INSERT ON f FOR EACH STATEMENT EXECUTE FUNCTION log_stmt()",
        "CREATE TRIGGER f_stmt_after AFTER INSERT ON f FOR EACH STATEMENT EXECUTE FUNCTION log_stmt()",
        "CREATE TRIGGER g_stmt BEFORE INSERT ON g FOR EACH STATEMENT EXECUTE FUNCTION log_stmt()",
        "CREATE TRIGGER g_stmt_after AFTER INSERT ON g FOR EACH STATEMENT EXECUTE FUNCTION log_stmt()",
        "CREATE TABLE f3 PARTITION OF f FOR VALUES FROM (20) TO (5000)",
        "DELETE FROM f",
    ] {
        assert!(!failed(&run(&mut conn, sql).await), "{sql}");
    }
    let rows: String = (0..3000).map(|i| (i % 20).to_string() + "\n").collect();
    let keys: String = (0..3000).map(|i: u32| i.to_string() + "\n").collect();
    assert_eq!(
        copy(&mut conn, "COPY f FROM STDIN", keys.as_bytes()).await,
        vec![cc("COPY 3000")]
    );
    assert_eq!(
        copy(&mut conn, "COPY g FROM STDIN", rows.as_bytes()).await,
        vec![cc("COPY 3000")]
    );
    for (table, timing) in [
        ("f", "BEFORE"),
        ("f", "AFTER"),
        ("g", "BEFORE"),
        ("g", "AFTER"),
    ] {
        let sql =
            format!("SELECT count(*) FROM stmt_log WHERE tbl = '{table}' AND timing = '{timing}'");
        assert_eq!(
            count(&run(&mut conn, &sql).await),
            Some(b"1".to_vec()),
            "{table} {timing}"
        );
    }

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A statement a function runs is a statement of its own: called from an expression of a write
/// through a partitioned parent, its `INSERT` into a partition still fires that partition's
/// statement triggers (only the descendant parts of the outer write leave theirs out).
#[tokio::test]
async fn a_function_statement_inside_a_partitioned_write_fires_its_triggers() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;

    async fn run<S: AsyncRead + AsyncWrite + Unpin>(
        conn: &mut Connection<S>,
        sql: &str,
    ) -> Vec<BackendMessage> {
        query(conn, sql).await;
        let mut got = Vec::new();
        loop {
            match next(conn).await {
                BackendMessage::ReadyForQuery(_) => return got,
                other => got.push(other),
            }
        }
    }

    for sql in [
        "CREATE TABLE log (what TEXT)",
        "CREATE TABLE f (k INT NOT NULL, v INT, PRIMARY KEY (k)) PARTITION BY RANGE (k)",
        "CREATE TABLE f1 PARTITION OF f FOR VALUES FROM (0) TO (100)",
        "INSERT INTO f VALUES (1, 0)",
        "CREATE TRIGGER f1_ins AFTER INSERT ON f1 FOR EACH STATEMENT \
         INSERT INTO log VALUES ('f1-ins-stmt')",
        "CREATE TRIGGER f1_upd AFTER UPDATE ON f1 FOR EACH STATEMENT \
         INSERT INTO log VALUES ('f1-upd-stmt')",
        "CREATE FUNCTION side() RETURNS INT LANGUAGE nusascript AS $$ \
         BEGIN INSERT INTO f1 VALUES (50, 0); RETURN 7; END $$",
    ] {
        let got = run(&mut conn, sql).await;
        assert!(
            !got.iter()
                .any(|m| matches!(m, BackendMessage::Error { .. })),
            "{sql}: {got:?}"
        );
    }
    run(&mut conn, "UPDATE f SET v = side() WHERE k = 1").await;
    let got = run(&mut conn, "SELECT what FROM log ORDER BY what").await;
    let rows: Vec<Option<Vec<u8>>> = got
        .iter()
        .filter_map(|m| match m {
            BackendMessage::DataRow { values } => values.first().cloned(),
            _ => None,
        })
        .collect();
    // The function's INSERT names f1: its statement trigger fires. The UPDATE names the parent:
    // f1's UPDATE statement trigger does not.
    assert_eq!(rows, vec![Some(b"f1-ins-stmt".to_vec())]);

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// What one simple query produced: its data rows (first column, as text), then the command tag or
/// the SQLSTATE, then the transaction status `ReadyForQuery` reported.
async fn simple_outcome(
    conn: &mut Connection<tokio::io::DuplexStream>,
    sql: &str,
) -> (Vec<String>, Result<String, String>, TxnStatus) {
    query(conn, sql).await;
    let mut rows = Vec::new();
    let mut outcome = Err("no reply".to_owned());
    loop {
        match next(conn).await {
            BackendMessage::DataRow { values } => {
                let first = values.into_iter().next().flatten().unwrap_or_default();
                rows.push(String::from_utf8(first).unwrap());
            },
            BackendMessage::CommandComplete { tag } => outcome = Ok(tag),
            BackendMessage::Error { code, .. } => outcome = Err(code),
            BackendMessage::ReadyForQuery(status) => return (rows, outcome, status),
            _ => {},
        }
    }
}

/// A `DECLARE` sent through `Parse`/`Bind`/`Execute` takes its `$1` from `Bind`, and the value is
/// fixed when the cursor is declared: the rows it fetches later are the ones the bound value chose.
#[tokio::test]
async fn declare_cursor_takes_its_parameters_from_bind() {
    let (mut conn, handle) = seeded_three_rows().await;
    let (_, tag, status) = simple_outcome(&mut conn, "BEGIN").await;
    assert_eq!(
        (tag, status),
        (Ok("BEGIN".to_owned()), TxnStatus::InTransaction)
    );

    parse_bind_text(
        &mut conn,
        "DECLARE c CURSOR FOR SELECT id FROM t WHERE id > $1 ORDER BY id",
        vec![Some(b"1".to_vec())],
    )
    .await;
    execute_sync(&mut conn, 0).await;
    assert_eq!(next(&mut conn).await, cc("DECLARE CURSOR"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::InTransaction)
    );

    // Rows inserted after the DECLARE are not in the cursor: its query ran at declaration.
    let (_, tag, _) = simple_outcome(&mut conn, "INSERT INTO t VALUES (4)").await;
    assert_eq!(tag, Ok("INSERT 1".to_owned()));
    let (rows, tag, status) = simple_outcome(&mut conn, "FETCH ALL FROM c").await;
    assert_eq!(rows, ["2", "3"]);
    assert_eq!(tag, Ok("FETCH 2".to_owned()));
    assert_eq!(status, TxnStatus::InTransaction);

    let (_, tag, status) = simple_outcome(&mut conn, "COMMIT").await;
    assert_eq!((tag, status), (Ok("COMMIT".to_owned()), TxnStatus::Idle));
    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// Cursor lifetime and the refusals a driver branches on, over a real connection: `MOVE` reports
/// its count in the tag, a re-declared name is `42P03`, a cursor without `WITH HOLD` outside a
/// transaction is `25P01`, and a plain cursor is gone after `COMMIT` (`34000`) while a held one
/// survives it.
#[tokio::test]
async fn cursor_lifetime_and_refusals_over_the_wire() {
    let (mut conn, handle) = seeded_three_rows().await;

    let (_, tag, _) = simple_outcome(&mut conn, "DECLARE c CURSOR FOR SELECT id FROM t").await;
    assert_eq!(tag, Err("25P01".to_owned()));

    let (_, tag, _) = simple_outcome(&mut conn, "BEGIN").await;
    assert_eq!(tag, Ok("BEGIN".to_owned()));
    let (_, tag, _) = simple_outcome(
        &mut conn,
        "DECLARE plain CURSOR FOR SELECT id FROM t ORDER BY id",
    )
    .await;
    assert_eq!(tag, Ok("DECLARE CURSOR".to_owned()));
    let (_, tag, _) = simple_outcome(
        &mut conn,
        "DECLARE held CURSOR WITH HOLD FOR SELECT id FROM t ORDER BY id",
    )
    .await;
    assert_eq!(tag, Ok("DECLARE CURSOR".to_owned()));
    let (_, tag, _) = simple_outcome(&mut conn, "MOVE FORWARD 100 IN plain").await;
    assert_eq!(tag, Ok("MOVE 3".to_owned()));
    let (rows, tag, _) = simple_outcome(&mut conn, "FETCH ABSOLUTE -1 FROM held").await;
    assert_eq!(
        (rows, tag),
        (vec!["3".to_owned()], Ok("FETCH 1".to_owned()))
    );
    let (_, tag, _) = simple_outcome(&mut conn, "COMMIT").await;
    assert_eq!(tag, Ok("COMMIT".to_owned()));

    let (_, tag, status) = simple_outcome(&mut conn, "FETCH NEXT FROM plain").await;
    assert_eq!((tag, status), (Err("34000".to_owned()), TxnStatus::Idle));
    let (rows, tag, _) = simple_outcome(&mut conn, "FETCH RELATIVE -1 FROM held").await;
    assert_eq!(
        (rows, tag),
        (vec!["2".to_owned()], Ok("FETCH 1".to_owned()))
    );

    // A re-declared name is refused and the open cursor keeps its position.
    let (_, tag, _) = simple_outcome(
        &mut conn,
        "DECLARE held CURSOR WITH HOLD FOR SELECT id FROM t WHERE id > 100",
    )
    .await;
    assert_eq!(tag, Err("42P03".to_owned()));
    let (rows, _, _) = simple_outcome(&mut conn, "FETCH NEXT FROM held").await;
    assert_eq!(rows, ["3"]);

    // A held cursor declared in a transaction that rolls back is gone with it.
    let (_, tag, _) = simple_outcome(&mut conn, "BEGIN").await;
    assert_eq!(tag, Ok("BEGIN".to_owned()));
    let (_, tag, _) = simple_outcome(
        &mut conn,
        "DECLARE gone CURSOR WITH HOLD FOR SELECT id FROM t",
    )
    .await;
    assert_eq!(tag, Ok("DECLARE CURSOR".to_owned()));
    let (_, tag, _) = simple_outcome(&mut conn, "ROLLBACK").await;
    assert_eq!(tag, Ok("ROLLBACK".to_owned()));
    let (_, tag, _) = simple_outcome(&mut conn, "FETCH NEXT FROM gone").await;
    assert_eq!(tag, Err("34000".to_owned()));

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// An `INT`-tagged parameter binds as a 64-bit integer, so it meets a `BIGINT` column in every
/// operator (bitwise, shift, arithmetic, comparison) without a width mismatch, in either operand
/// position and at a magnitude past 32 bits. `DATE`-tagged bounds compare against a `TIMESTAMP`
/// column by reading each date at midnight.
#[tokio::test]
async fn int_and_date_tagged_parameters_meet_bigint_and_timestamp_columns() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    start_session(&mut conn).await;
    query(
        &mut conn,
        "CREATE TABLE big (id INT, b BIGINT, ts TIMESTAMP)",
    )
    .await;
    until_ready(&mut conn).await;
    query(
        &mut conn,
        "INSERT INTO big VALUES (1, 6000000005, TIMESTAMP '2024-03-05 10:00:00')",
    )
    .await;
    until_ready(&mut conn).await;

    let cases: [(&str, &str, &str); 16] = [
        ("SELECT b & $1 FROM big", "255", "5"),
        ("SELECT $1 & b FROM big", "255", "5"),
        ("SELECT b | $1 FROM big", "2", "6000000007"),
        ("SELECT b # $1 FROM big", "1", "6000000004"),
        ("SELECT b # $1 FROM big", "6000000005", "0"),
        ("SELECT b << $1 FROM big", "1", "12000000010"),
        ("SELECT b >> $1 FROM big", "1", "3000000002"),
        ("SELECT b + $1 FROM big", "5", "6000000010"),
        ("SELECT b - $1 FROM big", "5", "6000000000"),
        ("SELECT b * $1 FROM big", "2", "12000000010"),
        ("SELECT b / $1 FROM big", "5", "1200000001"),
        ("SELECT b % $1 FROM big", "4", "1"),
        ("SELECT b = $1 FROM big", "6000000005", "true"),
        ("SELECT b < $1 FROM big", "1", "false"),
        ("SELECT $1 | b FROM big", "8000000000", "8555789317"),
        ("SELECT ~b & $1 FROM big", "255", "250"),
    ];
    for (sql, value, want) in cases {
        let answer = run_typed(&mut conn, sql, vec![0x02], &[value]).await;
        assert!(
            answer.contains(&BackendMessage::DataRow {
                values: vec![Some(want.as_bytes().to_vec())]
            }),
            "{sql} with {value}: {answer:?}"
        );
    }

    for (low, high, want) in [
        ("2024-03-05", "2024-03-06", "1"),
        ("2024-03-04", "2024-03-05", "0"),
    ] {
        let answer = run_typed(
            &mut conn,
            "SELECT count(*) FROM big WHERE ts BETWEEN $1 AND $2",
            vec![0x07, 0x07],
            &[low, high],
        )
        .await;
        assert!(
            answer.contains(&BackendMessage::DataRow {
                values: vec![Some(want.as_bytes().to_vec())]
            }),
            "BETWEEN {low} AND {high}: {answer:?}"
        );
    }

    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A role granted privileges on a partitioned table reads and writes its partitions through it,
/// over the wire, and COPY follows the same rule: loading through the parent needs `INSERT` on the
/// parent only, reading a partition by name needs a grant on that partition, and a table-wise copy
/// of the partitioned table itself, which stores no rows, is refused in favour of the query form.
#[tokio::test]
async fn a_partitioned_table_is_accessed_through_the_grants_on_it() {
    /// Drain a simple query to its `ReadyForQuery`, returning its error message, if any, and the
    /// rows it sent as text.
    async fn run(
        conn: &mut Connection<tokio::io::DuplexStream>,
        sql: &str,
    ) -> Result<Vec<String>, String> {
        query(conn, sql).await;
        let mut rows = Vec::new();
        let mut error = None;
        loop {
            match next(conn).await {
                BackendMessage::Error { message, .. } => error = Some(message),
                BackendMessage::DataRow { values } => rows.push(
                    values
                        .iter()
                        .map(|v| {
                            v.as_deref()
                                .map_or_else(|| "NULL".into(), String::from_utf8_lossy)
                        })
                        .collect::<Vec<_>>()
                        .join(","),
                ),
                BackendMessage::CopyData { data } => {
                    rows.push(String::from_utf8_lossy(&data).into_owned());
                },
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        error.map_or(Ok(rows), Err)
    }

    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(&engine)));
    let mut conn = Connection::new(client);
    conn.write_frame(
        &FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "nusadb-root".to_owned(),
            database: "d".to_owned(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
    consume_until_ready(&mut conn).await;

    for sql in [
        "CREATE TABLE g (g_id BIGINT NOT NULL, d DATE NOT NULL, v BIGINT NOT NULL) PARTITION BY \
         RANGE (d)",
        "CREATE TABLE g_p202610 PARTITION OF g FOR VALUES FROM ('2026-10-01') TO ('2026-11-01')",
        "CREATE TABLE g_p202611 PARTITION OF g FOR VALUES FROM ('2026-11-01') TO ('2026-12-01')",
        "INSERT INTO g VALUES (1, '2026-10-05', 1)",
        "CREATE ROLE probe_app LOGIN",
        "GRANT SELECT, INSERT, UPDATE ON g TO probe_app",
        "SET ROLE probe_app",
    ] {
        run(&mut conn, sql)
            .await
            .unwrap_or_else(|e| panic!("`{sql}` failed: {e}"));
    }

    assert_eq!(
        run(&mut conn, "SELECT g_id FROM g ORDER BY g_id").await,
        Ok(vec!["1".to_owned()])
    );
    run(&mut conn, "UPDATE g SET v = 2 WHERE g_id = 1")
        .await
        .unwrap();

    // COPY FROM through the parent routes the rows to the partitions.
    query(&mut conn, "COPY g FROM STDIN").await;
    assert!(matches!(
        next(&mut conn).await,
        BackendMessage::CopyInResponse { .. }
    ));
    conn.write_frame(
        &FrontendMessage::CopyData {
            data: b"2\t2026-10-06\t3\n3\t2026-11-06\t4\n".to_vec(),
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    conn.write_frame(&FrontendMessage::CopyDone.encode().unwrap())
        .await
        .unwrap();
    assert_eq!(next(&mut conn).await, cc("COPY 2"));
    assert_eq!(
        next(&mut conn).await,
        BackendMessage::ReadyForQuery(TxnStatus::Idle)
    );
    assert_eq!(
        run(
            &mut conn,
            "COPY (SELECT g_id, v FROM g ORDER BY g_id) TO STDOUT"
        )
        .await,
        Ok(vec!["1\t2\n2\t3\n3\t4\n".to_owned()])
    );

    // A table-wise copy of the partitioned table would put out nothing: refused.
    let refused = run(&mut conn, "COPY g TO STDOUT").await.unwrap_err();
    assert!(
        refused.contains("cannot copy from partitioned table"),
        "{refused}"
    );

    // Naming a partition directly needs a grant on it.
    for sql in [
        "SELECT g_id FROM g_p202610",
        "UPDATE g_p202610 SET v = 0",
        "COPY g_p202610 TO STDOUT",
    ] {
        let denied = run(&mut conn, sql).await.unwrap_err();
        assert!(denied.contains("permission denied"), "{sql}: {denied}");
    }

    conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
        .await
        .unwrap();
    drop(conn);
    handle.await.unwrap().unwrap();
}

/// A plan one connection cached is not served after another connection changes what the plan's
/// checks decided: row-level security turned on or off, a policy created, altered or dropped, a
/// grant or a column grant given or taken back, a role membership given or taken back. `SET ROLE`
/// in the same connection does not reuse the plan made for the other role, and a `PREPARE`d
/// statement follows the same rules.
#[tokio::test]
async fn a_cached_plan_follows_security_changes_made_by_another_connection() {
    async fn connect(
        engine: &Arc<dyn StorageEngine>,
        user: &str,
    ) -> (
        Connection<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
        let mut conn = Connection::new(client);
        conn.write_frame(
            &FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: user.to_owned(),
                database: "d".to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(next(&mut conn).await, BackendMessage::AuthOk);
        consume_until_ready(&mut conn).await;
        (conn, handle)
    }

    /// Drain a simple query to its `ReadyForQuery`: the first column of each row as text, or the
    /// error's SQLSTATE.
    async fn run(
        conn: &mut Connection<tokio::io::DuplexStream>,
        sql: &str,
    ) -> Result<String, String> {
        query(conn, sql).await;
        let mut rows = Vec::new();
        let mut error = None;
        loop {
            match next(conn).await {
                BackendMessage::Error { code, .. } => error = Some(code),
                BackendMessage::DataRow { values } => rows.push(
                    values[0]
                        .as_deref()
                        .map_or_else(|| "NULL".into(), String::from_utf8_lossy)
                        .into_owned(),
                ),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        error.map_or_else(|| Ok(rows.join(",")), Err)
    }

    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut root, root_handle) = connect(&engine, "nusadb-root").await;
    for sql in [
        "CREATE TABLE t (id INT, owner TEXT)",
        "INSERT INTO t VALUES (1, 'alice'), (2, 'bob')",
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE readers",
        "CREATE ROLE limited",
        "GRANT limited TO alice",
        "GRANT SELECT ON t TO alice",
    ] {
        run(&mut root, sql)
            .await
            .unwrap_or_else(|e| panic!("`{sql}` failed: {e}"));
    }
    let (mut alice, alice_handle) = connect(&engine, "alice").await;
    let q = "SELECT id FROM t ORDER BY id";
    // Each step runs as root, then alice queries twice: the first run may plan afresh, the second
    // would be served from her connection's cache.
    let steps: [(&[&str], Result<&str, &str>); 11] = [
        (&[], Ok("1,2")),
        (
            &[
                "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY own ON t USING (owner = current_user)",
            ],
            Ok("1"),
        ),
        (
            &["ALTER POLICY own ON t USING (owner <> current_user)"],
            Ok("2"),
        ),
        (&["DROP POLICY own ON t"], Ok("")),
        (
            &["CREATE POLICY own ON t USING (owner = current_user)"],
            Ok("1"),
        ),
        (&["ALTER TABLE t DISABLE ROW LEVEL SECURITY"], Ok("1,2")),
        (&["REVOKE SELECT ON t FROM alice"], Err("42501")),
        (&["GRANT SELECT (id) ON t TO alice"], Ok("1,2")),
        (&["REVOKE SELECT (id) ON t FROM alice"], Err("42501")),
        (
            &["GRANT SELECT ON t TO readers", "GRANT readers TO alice"],
            Ok("1,2"),
        ),
        (&["REVOKE readers FROM alice"], Err("42501")),
    ];
    for (changes, expected) in steps {
        for sql in changes {
            run(&mut root, sql)
                .await
                .unwrap_or_else(|e| panic!("`{sql}` failed: {e}"));
        }
        for _ in 0..2 {
            assert_eq!(
                run(&mut alice, q).await,
                expected.map(str::to_owned).map_err(str::to_owned),
                "after {changes:?}"
            );
        }
    }

    // A role switch in the same connection is checked as the role switched to.
    run(&mut root, "GRANT readers TO alice").await.unwrap();
    assert_eq!(run(&mut alice, q).await, Ok("1,2".to_owned()));
    assert_eq!(run(&mut alice, q).await, Ok("1,2".to_owned()));
    run(&mut alice, "SET ROLE limited").await.unwrap();
    assert_eq!(run(&mut alice, q).await, Err("42501".to_owned()));
    run(&mut alice, "RESET ROLE").await.unwrap();
    assert_eq!(run(&mut alice, q).await, Ok("1,2".to_owned()));

    // A prepared statement is checked again on every EXECUTE.
    run(&mut alice, &format!("PREPARE p AS {q}")).await.unwrap();
    assert_eq!(run(&mut alice, "EXECUTE p").await, Ok("1,2".to_owned()));
    run(&mut root, "ALTER TABLE t ENABLE ROW LEVEL SECURITY")
        .await
        .unwrap();
    assert_eq!(run(&mut alice, "EXECUTE p").await, Ok("1".to_owned()));
    assert_eq!(run(&mut alice, q).await, Ok("1".to_owned()));

    for (mut conn, handle) in [(root, root_handle), (alice, alice_handle)] {
        conn.write_frame(&FrontendMessage::Terminate.encode().unwrap())
            .await
            .unwrap();
        drop(conn);
        handle.await.unwrap().unwrap();
    }
}
