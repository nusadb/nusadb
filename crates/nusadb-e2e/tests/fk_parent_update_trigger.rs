//! A parent row update that leaves the referenced key alone against a concurrent child insert,
//! with and without a BEFORE UPDATE trigger on the parent, over the wire. The update and the
//! insert both commit; an update that changes the key, by its SET or by the trigger, still
//! conflicts.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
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

/// Run `sql` and return its single value.
async fn scalar(conn: &mut Conn, sql: &str) -> String {
    let out = q(conn, sql).await;
    out.iter()
        .find_map(|m| m.strip_prefix("D:"))
        .unwrap_or_else(|| panic!("{sql}: no row in {out:?}"))
        .to_owned()
}

/// The parent and child tables, one parent row, and the parent's BEFORE UPDATE trigger, whose
/// body is `body` (none when `body` is empty).
async fn setup(c: &mut Conn, body: &str) {
    ok(
        c,
        "CREATE TABLE par (id int PRIMARY KEY, email text UNIQUE, v int)",
    )
    .await;
    ok(
        c,
        "CREATE TABLE chi (id int PRIMARY KEY, par_id int NOT NULL REFERENCES par (id))",
    )
    .await;
    ok(c, "INSERT INTO par VALUES (1, 'a@x', 0)").await;
    if !body.is_empty() {
        ok(
            c,
            &format!(
                "CREATE FUNCTION par_fn() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN {body} \
                 END $$"
            ),
        )
        .await;
        ok(
            c,
            "CREATE TRIGGER par_trg BEFORE UPDATE ON par FOR EACH ROW EXECUTE FUNCTION par_fn()",
        )
        .await;
    }
}

/// Session one opens a child insert, session two updates the parent with `update`, then both
/// commit: the SQLSTATE of the update (None when it succeeds).
async fn child_first(body: &str, update: &str) -> (Option<String>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut a = open(&engine).await;
    let mut b = open(&engine).await;
    setup(&mut a, body).await;
    ok(&mut a, "BEGIN").await;
    ok(&mut a, "INSERT INTO chi VALUES (1, 1)").await;
    ok(&mut b, "BEGIN").await;
    let code = error_code(&q(&mut b, update).await);
    ok(&mut a, "COMMIT").await;
    let end = if code.is_some() { "ROLLBACK" } else { "COMMIT" };
    ok(&mut b, end).await;
    (code, b)
}

#[tokio::test]
async fn a_non_key_update_commits_beside_a_child_insert() {
    for body in ["", "RETURN NEW;", "NEW.v := NEW.v + 10; RETURN NEW;"] {
        let (code, mut b) = child_first(body, "UPDATE par SET v = 1 WHERE id = 1").await;
        assert_eq!(code, None, "trigger body {body:?}");
        let want = if body.contains("+ 10") { "11" } else { "1" };
        assert_eq!(scalar(&mut b, "SELECT v FROM par").await, want, "{body:?}");
        assert_eq!(scalar(&mut b, "SELECT count(*) FROM chi").await, "1");
    }
}

#[tokio::test]
async fn a_unique_column_left_alone_does_not_conflict_either() {
    let (code, _) = child_first(
        "RETURN NEW;",
        "UPDATE par SET email = email, v = 2 WHERE id = 1",
    )
    .await;
    assert_eq!(code, None);
}

#[tokio::test]
async fn a_key_change_still_conflicts_with_the_child_insert() {
    // The statement moves the referenced key.
    let (code, _) = child_first("RETURN NEW;", "UPDATE par SET id = 2 WHERE id = 1").await;
    assert_eq!(code.as_deref(), Some("40001"));
    // The trigger moves it.
    let (code, mut b) = child_first(
        "NEW.id := NEW.id + 100; RETURN NEW;",
        "UPDATE par SET v = 1 WHERE id = 1",
    )
    .await;
    assert_eq!(code.as_deref(), Some("40001"));
    assert_eq!(
        scalar(&mut b, "SELECT id || ',' || v FROM par").await,
        "1,0"
    );
    // Without a trigger, too.
    let (code, _) = child_first("", "UPDATE par SET id = 2 WHERE id = 1").await;
    assert_eq!(code.as_deref(), Some("40001"));
}

#[tokio::test]
async fn a_child_insert_commits_beside_an_open_non_key_update() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut a = open(&engine).await;
    let mut b = open(&engine).await;
    setup(&mut a, "RETURN NEW;").await;
    ok(&mut b, "BEGIN").await;
    ok(&mut b, "UPDATE par SET v = 5 WHERE id = 1").await;
    ok(&mut a, "BEGIN").await;
    ok(&mut a, "INSERT INTO chi VALUES (1, 1)").await;
    ok(&mut b, "COMMIT").await;
    ok(&mut a, "COMMIT").await;
    assert_eq!(scalar(&mut a, "SELECT v FROM par").await, "5");
    assert_eq!(scalar(&mut a, "SELECT count(*) FROM chi").await, "1");
}
