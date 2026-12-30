//! `INSERT ... ON CONFLICT DO UPDATE` that changes a key other rows reference, over the wire.
//!
//! The update arm of an upsert must keep the foreign keys pointing at the table exactly as
//! `UPDATE` does: the same refusal for `NO ACTION`, `RESTRICT` and `SET DEFAULT`, the same rewrite
//! for `CASCADE` and `SET NULL`. Without that check the upsert reported success and left child rows
//! referencing a key that no longer existed. Under concurrency, an upsert that moves a referenced
//! key and a child insert of that key never both commit, while an upsert that leaves the key alone
//! commits beside the child insert.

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

/// The rows of `sql`, rendered.
async fn rows(conn: &mut Conn, sql: &str) -> Vec<String> {
    let out = q(conn, sql).await;
    assert_eq!(error_code(&out), None, "{sql}: {out:?}");
    out.into_iter().filter(|m| m.starts_with("D:")).collect()
}

/// Child rows whose reference names no parent row.
const ORPHANS: &str = "SELECT count(*) FROM child c WHERE c.pid IS NOT NULL AND NOT EXISTS \
                       (SELECT 1 FROM parent p WHERE p.id = c.pid AND p.lvl = c.plvl)";

/// A parent keyed by `id` with a second key `(id, lvl)`, and a child referencing that second key
/// with `on_update`. Parent 1 has one child; parent 2 has none.
async fn setup(c: &mut Conn, on_update: &str) {
    ok(
        c,
        "CREATE TABLE parent (id INT PRIMARY KEY, lvl INT NOT NULL, note TEXT, UNIQUE (id, lvl))",
    )
    .await;
    ok(
        c,
        &format!(
            "CREATE TABLE child (id INT PRIMARY KEY, pid INT DEFAULT 2, plvl INT DEFAULT 1, \
             FOREIGN KEY (pid, plvl) REFERENCES parent (id, lvl) {on_update})"
        ),
    )
    .await;
    ok(c, "INSERT INTO parent VALUES (1, 1, 'a'), (2, 1, 'b')").await;
    ok(c, "INSERT INTO child VALUES (10, 1, 1)").await;
}

/// What a statement did: its SQLSTATE (None on success) and both tables afterwards.
async fn outcome(on_update: &str, sql: &str) -> (Option<String>, Vec<String>, Vec<String>) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut c = open(&engine).await;
    setup(&mut c, on_update).await;
    let code = error_code(&q(&mut c, sql).await);
    let parent = rows(&mut c, "SELECT id, lvl, note FROM parent ORDER BY id").await;
    let child = rows(&mut c, "SELECT id, pid, plvl FROM child ORDER BY id").await;
    assert_eq!(rows(&mut c, ORPHANS).await, ["D:0"], "{on_update}: {sql}");
    (code, parent, child)
}

#[tokio::test]
async fn an_upsert_that_moves_a_referenced_key_does_what_update_does() {
    for on_update in [
        "",
        "ON UPDATE NO ACTION",
        "ON UPDATE RESTRICT",
        "ON UPDATE CASCADE",
        "ON UPDATE SET NULL",
        "ON UPDATE SET DEFAULT",
    ] {
        let update = outcome(on_update, "UPDATE parent SET lvl = 2 WHERE id = 1").await;
        let upsert = outcome(
            on_update,
            "INSERT INTO parent VALUES (1, 2, 'a') ON CONFLICT (id) DO UPDATE SET lvl = \
             EXCLUDED.lvl",
        )
        .await;
        assert_eq!(upsert, update, "{on_update:?}");
        let want = match on_update {
            "ON UPDATE CASCADE" | "ON UPDATE SET NULL" => None,
            "ON UPDATE SET DEFAULT" => Some("0A000"),
            _ => Some("23503"),
        };
        assert_eq!(upsert.0.as_deref(), want, "{on_update:?}");
    }
}

#[tokio::test]
async fn an_upsert_that_keeps_the_key_changes_no_child() {
    for on_update in ["", "ON UPDATE CASCADE", "ON UPDATE SET NULL"] {
        // The key columns are assigned, but to the values they already hold.
        let (code, parent, child) = outcome(
            on_update,
            "INSERT INTO parent VALUES (1, 1, 'z') ON CONFLICT (id) DO UPDATE SET lvl = \
             EXCLUDED.lvl, note = EXCLUDED.note",
        )
        .await;
        assert_eq!(code, None, "{on_update:?}");
        assert_eq!(parent, ["D:1,1,z", "D:2,1,b"], "{on_update:?}");
        assert_eq!(child, ["D:10,1,1"], "{on_update:?}");
    }
}

/// Session `a` inserts a child of parent 1 and session `b` runs `upsert`, in the order given,
/// each before the other commits; then both try to commit. Returns the SQLSTATE each statement or
/// commit failed with, and the orphans left.
async fn race(isolation: &str, upsert: &str, child_first: bool) -> (Option<String>, i64) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut a = open(&engine).await;
    let mut b = open(&engine).await;
    setup(&mut a, "").await;
    ok(&mut a, &format!("BEGIN ISOLATION LEVEL {isolation}")).await;
    ok(&mut b, &format!("BEGIN ISOLATION LEVEL {isolation}")).await;
    let child = "INSERT INTO child VALUES (11, 1, 1)";
    let (first, second, first_sql, second_sql) = if child_first {
        (&mut a, &mut b, child, upsert)
    } else {
        (&mut b, &mut a, upsert, child)
    };
    let first_code = error_code(&q(first, first_sql).await);
    let second_code = error_code(&q(second, second_sql).await);
    let mut failed = None;
    for (conn, code) in [(first, first_code), (second, second_code)] {
        let end = if code.is_some() { "ROLLBACK" } else { "COMMIT" };
        let commit = error_code(&q(conn, end).await);
        if let Some(c) = code.or(commit) {
            failed.get_or_insert(c);
        }
    }
    let orphans = rows(&mut a, ORPHANS).await;
    let n = orphans[0].trim_start_matches("D:").parse().unwrap();
    (failed, n)
}

#[tokio::test]
async fn an_upsert_moving_a_key_and_a_child_insert_never_both_commit() {
    let upsert = "INSERT INTO parent VALUES (1, 2, 'a') ON CONFLICT (id) DO UPDATE SET lvl = \
                  EXCLUDED.lvl";
    for isolation in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        for child_first in [true, false] {
            let (failed, orphans) = race(isolation, upsert, child_first).await;
            assert_eq!(orphans, 0, "{isolation}, child first: {child_first}");
            assert!(
                matches!(failed.as_deref(), Some("40001" | "23503")),
                "{isolation}, child first: {child_first}: {failed:?}"
            );
        }
    }
}

#[tokio::test]
async fn an_upsert_keeping_the_key_commits_beside_a_child_insert() {
    for upsert in [
        "INSERT INTO parent VALUES (1, 1, 'z') ON CONFLICT (id) DO UPDATE SET note = \
         EXCLUDED.note",
        "INSERT INTO parent VALUES (1, 1, 'z') ON CONFLICT (id) DO UPDATE SET lvl = \
         EXCLUDED.lvl, note = EXCLUDED.note",
    ] {
        for isolation in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
            for child_first in [true, false] {
                let (failed, orphans) = race(isolation, upsert, child_first).await;
                assert_eq!(
                    failed, None,
                    "{isolation}, child first: {child_first}: {upsert}"
                );
                assert_eq!(orphans, 0);
            }
        }
    }
}

/// In a table that references itself, a row the upsert inserts may not point at a key its update
/// arm moves away, whatever the `ON UPDATE` action: an action is carried only to rows that existed
/// before the statement, so the upsert is refused with `23503` and changes nothing.
#[tokio::test]
async fn an_inserted_row_pointing_at_a_key_the_upsert_moves_is_refused() {
    for on_update in ["", "ON UPDATE CASCADE", "ON UPDATE SET NULL"] {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
        let mut c = open(&engine).await;
        ok(
            &mut c,
            &format!(
                "CREATE TABLE node (id INT PRIMARY KEY, code INT UNIQUE, \
                 up INT REFERENCES node (code) {on_update})"
            ),
        )
        .await;
        ok(&mut c, "INSERT INTO node VALUES (1, 10, NULL), (2, 20, 10)").await;
        let out = q(
            &mut c,
            "INSERT INTO node VALUES (1, 11, NULL), (3, 30, 10) ON CONFLICT (id) DO UPDATE SET \
             code = EXCLUDED.code",
        )
        .await;
        assert_eq!(error_code(&out).as_deref(), Some("23503"), "{on_update:?}");
        assert_eq!(
            rows(&mut c, "SELECT id, code, up FROM node ORDER BY id").await,
            ["D:1,10,NULL", "D:2,20,10"],
            "{on_update:?}"
        );
    }
}
