//! Where statements and routine bodies find the objects they name through the session's search
//! path.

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

/// What a statement answered: each row's cells joined by `|`, or the SQLSTATE of its error.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Ok(Vec<String>),
    Err(String),
}

fn ok(rows: &[&str]) -> Answer {
    Answer::Ok(rows.iter().map(|c| (*c).to_owned()).collect())
}

fn err(code: &str) -> Answer {
    Answer::Err(code.to_owned())
}

async fn reply(conn: &mut Conn) -> Answer {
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
            BackendMessage::Error { code, .. } => failure = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    failure.map_or(Answer::Ok(rows), Answer::Err)
}

async fn run(conn: &mut Conn, sql: &str) -> Answer {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    reply(conn).await
}

/// Run each statement, which must succeed.
async fn all(conn: &mut Conn, statements: &[&str]) {
    for sql in statements {
        let got = run(conn, sql).await;
        assert!(matches!(got, Answer::Ok(_)), "{sql}: {got:?}");
    }
}

/// Assert `sql` answers the rows `want`.
async fn rows(conn: &mut Conn, sql: &str, want: &[&str]) {
    assert_eq!(run(conn, sql).await, ok(want), "{sql}");
}

async fn setup() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let conn = connect(&engine, "nusadb-root").await;
    (engine, conn)
}

/// An unqualified sequence name in `nextval`, `currval` and `setval` is the sequence of the first
/// schema of the session's search path that has one, in a statement and in a body alike.
#[tokio::test]
async fn an_unqualified_sequence_name_resolves_through_the_search_path() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE SCHEMA app",
            "CREATE SEQUENCE public.sq START 900",
            "CREATE TABLE public.log (v INT)",
            "SET search_path = app, public",
            "CREATE SEQUENCE app.sq START 300",
            "CREATE PROCEDURE ps() AS $$ BEGIN INSERT INTO log VALUES (nextval('sq')); END $$",
        ],
    )
    .await;
    rows(&mut su, "SELECT nextval('sq')", &["300"]).await;
    rows(&mut su, "SELECT currval('sq')", &["300"]).await;
    rows(&mut su, "SELECT nextval('\"sq\"')", &["301"]).await;
    rows(&mut su, "SELECT setval('sq', 400)", &["400"]).await;
    all(&mut su, &["CALL ps()"]).await;
    rows(&mut su, "SELECT v FROM public.log", &["401"]).await;
    all(&mut su, &["SET search_path = public"]).await;
    rows(&mut su, "SELECT nextval('sq')", &["900"]).await;
    all(&mut su, &["CALL app.ps()", "SET search_path = app"]).await;
    rows(
        &mut su,
        "SELECT v FROM public.log ORDER BY v",
        &["401", "901"],
    )
    .await;
    all(&mut su, &["DROP SEQUENCE app.sq"]).await;
    rows(&mut su, "SELECT nextval('sq')", &["902"]).await;
    all(&mut su, &["DROP SEQUENCE public.sq"]).await;
    assert_eq!(run(&mut su, "SELECT nextval('sq')").await, err("42704"));
}
