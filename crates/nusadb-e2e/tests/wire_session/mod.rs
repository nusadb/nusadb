//! A role-per-connection harness over the wire protocol, for the access tests.
#![allow(
    dead_code,
    unreachable_pub,
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "each test crate includes this module and uses a part of it; a harness asserts by \
              panicking"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, Connection, FrontendMessage, handle_client};
use tokio::io::DuplexStream;

pub type Conn = Connection<DuplexStream>;
pub type Rows = Vec<Vec<Option<String>>>;

pub const ROOT: &str = "nusadb-root";
pub const DENIED: &str = "42501";
pub const WRONG_KIND: &str = "42809";

pub async fn send(conn: &mut Conn, msg: FrontendMessage) {
    conn.write_frame(&msg.encode().unwrap()).await.unwrap();
}

pub async fn next(conn: &mut Conn) -> BackendMessage {
    let frame = conn.read_frame().await.unwrap().unwrap();
    BackendMessage::decode(&frame).unwrap()
}

/// Connect as `user` and consume the handshake up to the first `ReadyForQuery`.
pub async fn open(engine: &Arc<dyn StorageEngine>, user: &str) -> Conn {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_client(server, Arc::clone(engine)));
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
    conn
}

/// What a statement came back with: the SQLSTATE of its error, or its rows.
pub async fn run(conn: &mut Conn, sql: &str) -> Result<Rows, String> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut rows = Vec::new();
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::DataRow { values } => rows.push(
                values
                    .into_iter()
                    .map(|v| v.map(|bytes| String::from_utf8(bytes).unwrap()))
                    .collect(),
            ),
            BackendMessage::Error { code, .. } => refused = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.map_or(Ok(rows), Err)
}

/// One session per role over a shared engine.
pub struct Db {
    pub engine: Arc<dyn StorageEngine>,
    pub root: Conn,
    pub owner: Conn,
    pub alice: Conn,
}

impl Db {
    /// An engine with the roles `owner` and `alice`, neither a superuser.
    pub async fn new() -> Self {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
        let mut root = open(&engine, ROOT).await;
        ok(&mut root, "CREATE ROLE owner LOGIN").await;
        ok(&mut root, "CREATE ROLE alice LOGIN").await;
        let owner = open(&engine, "owner").await;
        let alice = open(&engine, "alice").await;
        Self {
            engine,
            root,
            owner,
            alice,
        }
    }
}

/// Run `sql` and expect it not to be refused.
pub async fn ok(conn: &mut Conn, sql: &str) -> Rows {
    run(conn, sql)
        .await
        .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"))
}

/// Run `sql` and expect exactly the SQLSTATE `code`.
pub async fn refused(conn: &mut Conn, sql: &str, code: &str) {
    match run(conn, sql).await {
        Err(got) => assert_eq!(got, code, "`{sql}` was refused with the wrong code"),
        Ok(rows) => panic!("`{sql}` should be refused with {code}, got {rows:?}"),
    }
}

/// The single value of a one-row, one-column result.
pub async fn one(conn: &mut Conn, sql: &str) -> String {
    let rows = ok(conn, sql).await;
    rows[0][0].clone().unwrap()
}

/// [`run`] over the extended protocol (Parse, Bind, Execute, Sync) when `extended`, else [`run`].
pub async fn run_as(conn: &mut Conn, sql: &str, extended: bool) -> Result<Rows, String> {
    if !extended {
        return run(conn, sql).await;
    }
    send(
        conn,
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(
        conn,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: Vec::new(),
            result_formats: Vec::new(),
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
    let mut rows = Vec::new();
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::DataRow { values } => rows.push(
                values
                    .into_iter()
                    .map(|v| v.map(|bytes| String::from_utf8(bytes).unwrap()))
                    .collect(),
            ),
            BackendMessage::Error { code, .. } => refused = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.map_or(Ok(rows), Err)
}

/// Connect a new session as `user`, a role created by the caller.
pub async fn session(db: &Db, user: &str) -> Conn {
    open(&db.engine, user).await
}

/// Run `sql`, expect exactly the SQLSTATE `code`, and return the error's message.
pub async fn refusal(conn: &mut Conn, sql: &str, code: &str) -> String {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::Error { code, message } => refused = Some((code, message)),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    let (got, message) = refused.unwrap_or_else(|| panic!("`{sql}` should be refused with {code}"));
    assert_eq!(
        got, code,
        "`{sql}` was refused with the wrong code: {message}"
    );
    message
}

/// What the server does as it opens a database an earlier release wrote, before any session: give
/// its routines and trigger actions their records, then freeze the policies that read dropped
/// objects. Returns the lines it logs for what it left frozen.
pub fn open_as_the_server_does(engine: &dyn StorageEngine) -> Vec<String> {
    let mut lines = nusadb_sql::record_legacy_routines(engine).expect("record the routines");
    lines.extend(nusadb_sql::freeze_dangling_policies(engine).expect("freeze the policies"));
    lines
}
