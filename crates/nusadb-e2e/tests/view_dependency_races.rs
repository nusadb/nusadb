//! A view being created over a relation and a drop of that relation, in two sessions over the
//! wire: whichever comes second fails with `40001`, so a view never outlives what it reads.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic/indexing over linear protocol scripts"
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

/// Connect and consume the handshake up to the first `ReadyForQuery`.
async fn open(engine: &Arc<dyn StorageEngine>) -> Conn {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "nusadb-root".to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    while !matches!(next(&mut conn).await, BackendMessage::ReadyForQuery(_)) {}
    conn
}

/// Render one backend message: `C:<tag>`, `E:<sqlstate>:<message>`, `D:<fields>`, `Z:<I|T|E>`.
fn render(msg: &BackendMessage) -> String {
    match msg {
        BackendMessage::CommandComplete { tag } => format!("C:{tag}"),
        BackendMessage::Error { code, message } => format!("E:{code}:{message}"),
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
        BackendMessage::ReadyForQuery(status) => match status {
            TxnStatus::Idle => "Z:I".to_owned(),
            TxnStatus::InTransaction => "Z:T".to_owned(),
            TxnStatus::Failed => "Z:E".to_owned(),
        },
        other => format!("{other:?}"),
    }
}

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

/// The SQLSTATE of the first error in a response, if any.
fn error_code(out: &[String]) -> Option<String> {
    out.iter()
        .find_map(|m| m.strip_prefix("E:"))
        .map(|rest| rest.chars().take(5).collect())
}

/// Run `sql` and require it to succeed.
async fn ok(conn: &mut Conn, sql: &str) {
    let out = q(conn, sql).await;
    assert_eq!(error_code(&out), None, "{sql}: {out:?}");
}

async fn two_sessions() -> (Conn, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut a = open(&engine).await;
    let b = open(&engine).await;
    ok(&mut a, "CREATE TABLE t (a int)").await;
    ok(&mut a, "CREATE VIEW base_v AS SELECT a FROM t").await;
    (a, b)
}

#[tokio::test]
async fn a_drop_after_an_open_view_creation_fails() {
    for (reads, drop) in [
        ("t", "DROP TABLE t CASCADE"),
        ("base_v", "DROP VIEW base_v CASCADE"),
    ] {
        let (mut a, mut b) = two_sessions().await;
        ok(&mut a, "BEGIN").await;
        ok(&mut a, &format!("CREATE VIEW v AS SELECT a FROM {reads}")).await;
        let out = q(&mut b, drop).await;
        assert_eq!(
            error_code(&out).as_deref(),
            Some("40001"),
            "{drop}: {out:?}"
        );
        ok(&mut a, "COMMIT").await;
        // Committed, the new view refuses a plain drop and goes with CASCADE.
        let out = q(&mut b, &drop.replace(" CASCADE", "")).await;
        assert_eq!(error_code(&out).as_deref(), Some("2BP01"), "{out:?}");
        ok(&mut b, drop).await;
        let out = q(&mut b, "SELECT * FROM v").await;
        assert_eq!(error_code(&out).as_deref(), Some("42P01"), "{out:?}");
    }
}

#[tokio::test]
async fn a_view_creation_after_an_open_drop_fails() {
    for (reads, drop) in [
        ("t", "DROP TABLE t CASCADE"),
        ("base_v", "DROP VIEW base_v"),
    ] {
        let (mut a, mut b) = two_sessions().await;
        ok(&mut a, "BEGIN").await;
        ok(&mut a, drop).await;
        let out = q(&mut b, &format!("CREATE VIEW v AS SELECT a FROM {reads}")).await;
        assert_eq!(
            error_code(&out).as_deref(),
            Some("40001"),
            "{reads}: {out:?}"
        );
        ok(&mut a, "COMMIT").await;
        let out = q(&mut b, "SELECT * FROM v").await;
        assert_eq!(error_code(&out).as_deref(), Some("42P01"), "{out:?}");
    }
}
