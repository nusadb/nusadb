//! The functions stored definitions call: a call in a definition needs `EXECUTE` only.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, Connection, FrontendMessage, handle_client};
use tokio::io::DuplexStream;

type Conn = Connection<DuplexStream>;

async fn next(conn: &mut Conn) -> BackendMessage {
    let frame = conn.read_frame().await.unwrap().unwrap();
    BackendMessage::decode(&frame).unwrap()
}

async fn send(conn: &mut Conn, msg: FrontendMessage) {
    conn.write_frame(&msg.encode().unwrap()).await.unwrap();
}

async fn connect(engine: &Arc<dyn StorageEngine>, user: &str) -> Conn {
    let (client, server) = tokio::io::duplex(256 * 1024);
    tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor: 3,
            user: user.to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    loop {
        if let BackendMessage::ReadyForQuery(_) = next(&mut conn).await {
            return conn;
        }
    }
}

/// What a query answered: each row's cells joined by `|`, or the SQLSTATE and message of its error.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Ok(Vec<String>),
    Err(String, String),
}

impl Answer {
    fn code(&self) -> Option<&str> {
        match self {
            Self::Ok(_) => None,
            Self::Err(code, _) => Some(code),
        }
    }
}

async fn run(conn: &mut Conn, sql: &str) -> Answer {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut rows = Vec::new();
    let mut failure = None;
    loop {
        match next(conn).await {
            BackendMessage::DataRow { values } => {
                let cells: Vec<String> = values
                    .into_iter()
                    .map(|v| v.map_or_else(|| "NULL".to_owned(), |b| String::from_utf8(b).unwrap()))
                    .collect();
                rows.push(cells.join("|"));
            },
            BackendMessage::Error { code, message, .. } => {
                failure = Some(Answer::Err(code, message));
            },
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    failure.unwrap_or(Answer::Ok(rows))
}

/// Run each statement, which must succeed.
async fn all(conn: &mut Conn, statements: &[&str]) {
    for sql in statements {
        let got = run(conn, sql).await;
        assert!(matches!(got, Answer::Ok(_)), "{sql}: {got:?}");
    }
}

/// Assert `sql` answers the rows `rows`.
async fn rows(conn: &mut Conn, sql: &str, rows: &[&str]) {
    let want = Answer::Ok(rows.iter().map(|r| (*r).to_owned()).collect());
    assert_eq!(run(conn, sql).await, want, "{sql}");
}

/// Assert `sql` fails with `code`.
async fn refused(conn: &mut Conn, sql: &str, code: &str) -> String {
    let got = run(conn, sql).await;
    assert_eq!(got.code(), Some(code), "{sql}: {got:?}");
    match got {
        Answer::Err(_, message) => message,
        Answer::Ok(_) => String::new(),
    }
}

async fn setup() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let conn = connect(&engine, "nusadb-root").await;
    (engine, conn)
}

#[tokio::test]
async fn a_call_in_a_definition_needs_execute_only() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE ROLE rd LOGIN",
            "CREATE ROLE vo LOGIN",
            "CREATE SCHEMA sq",
            "CREATE FUNCTION sq.f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 100'",
            "CREATE TABLE t2 (v INT)",
            "INSERT INTO t2 VALUES (1), (-2)",
            "GRANT SELECT ON t2 TO rd",
            "ALTER TABLE t2 ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p2 ON t2 USING (sq.f(v) > 99)",
            "CREATE VIEW vs AS SELECT sq.f(1) AS x",
            "GRANT SELECT ON vs TO rd",
        ],
    )
    .await;
    let mut rd = connect(&engine, "rd").await;
    rows(&mut rd, "SELECT v FROM t2", &["1"]).await;
    rows(&mut rd, "SELECT x FROM vs", &["101"]).await;
    // A call the reader writes looks the name up, which needs USAGE on the schema.
    refused(&mut rd, "SELECT sq.f(1)", "42501").await;
    // EXECUTE is checked for the reader, in a view and a policy alike.
    all(
        &mut su,
        &["REVOKE EXECUTE ON FUNCTION sq.f(int) FROM PUBLIC"],
    )
    .await;
    refused(&mut rd, "SELECT v FROM t2", "42501").await;
    refused(&mut rd, "SELECT x FROM vs", "42501").await;
    all(&mut su, &["GRANT EXECUTE ON FUNCTION sq.f(int) TO rd"]).await;
    rows(&mut rd, "SELECT v FROM t2", &["1"]).await;
    rows(&mut rd, "SELECT x FROM vs", &["101"]).await;
    // A view's owner holding EXECUTE does not lend it to the reader.
    all(
        &mut su,
        &[
            "REVOKE EXECUTE ON FUNCTION sq.f(int) FROM rd",
            "GRANT USAGE ON SCHEMA sq TO vo",
            "GRANT EXECUTE ON FUNCTION sq.f(int) TO vo",
            "GRANT CREATE ON SCHEMA public TO vo",
        ],
    )
    .await;
    let mut vo = connect(&engine, "vo").await;
    all(
        &mut vo,
        &[
            "CREATE VIEW vo_v AS SELECT sq.f(2) AS x",
            "GRANT SELECT ON vo_v TO rd",
        ],
    )
    .await;
    rows(&mut vo, "SELECT x FROM vo_v", &["102"]).await;
    refused(&mut rd, "SELECT x FROM vo_v", "42501").await;
}
