//! A column whose `DEFAULT` calls `nextval` on a sequence the user made, over the wire.
//!
//! Such a default once made every row that took it fail with `0A000`, because the per-row
//! evaluator refuses sequence functions. It now draws from the sequence the way a `SERIAL` column
//! does: concurrent inserters never get the same value, `COPY` takes one value per row, the
//! inserting role needs the privilege a `nextval` call needs, and the default keeps working after
//! a restart and after a checkpoint.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::collections::HashSet;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, FrontendMessage};
use wire_session::{Conn, DENIED, Db, ROOT, next, ok, one, open, refused, run_as, send};

/// Run a `COPY ... FROM STDIN`, sending `data`, and return its command tag or the SQLSTATE of its
/// error.
async fn copy_in(conn: &mut Conn, sql: &str, data: &str) -> Result<String, String> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut tag = String::new();
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::CopyInResponse { .. } => {
                let data = data.as_bytes().to_vec();
                send(conn, FrontendMessage::CopyData { data }).await;
                send(conn, FrontendMessage::CopyDone).await;
            },
            BackendMessage::CommandComplete { tag: done } => tag = done,
            BackendMessage::Error { code, .. } => refused = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.map_or(Ok(tag), Err)
}

/// Every value of the first column of `sql`, as integers.
async fn ints(conn: &mut Conn, sql: &str) -> Vec<i64> {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| row[0].as_deref().unwrap().parse().unwrap())
        .collect()
}

/// `COPY` fills an omitted column from its `nextval` default, one value per row, in the text and
/// the CSV format, and an explicit column list that names the column takes the given values.
#[tokio::test]
async fn copy_takes_one_value_per_row_from_a_nextval_default() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "CREATE SEQUENCE s START 10").await;
    ok(
        &mut root,
        "CREATE TABLE t (id BIGINT DEFAULT nextval('s'::regclass), v TEXT)",
    )
    .await;
    assert_eq!(
        copy_in(&mut root, "COPY t (v) FROM STDIN", "a\nb\nc\n").await,
        Ok("COPY 3".to_owned())
    );
    assert_eq!(
        copy_in(
            &mut root,
            "COPY t (v) FROM STDIN WITH (FORMAT csv)",
            "d\ne\n"
        )
        .await,
        Ok("COPY 2".to_owned())
    );
    assert_eq!(
        copy_in(&mut root, "COPY t (id, v) FROM STDIN", "500\tgiven\n").await,
        Ok("COPY 1".to_owned())
    );
    assert_eq!(
        ints(&mut root, "SELECT id FROM t ORDER BY id").await,
        [10, 11, 12, 13, 14, 500]
    );
    // The explicit value left the sequence where it was.
    assert_eq!(one(&mut root, "SELECT nextval('s')").await, "15");
}

/// Several sessions inserting at once, through every insert path, never take the same value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_inserters_never_share_a_value() {
    const SESSIONS: i64 = 4;
    const ROUNDS: i64 = 25;
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "CREATE SEQUENCE ids").await;
    ok(
        &mut root,
        "CREATE TABLE t (id BIGINT NOT NULL DEFAULT nextval('ids'), who INT, n INT)",
    )
    .await;
    let mut workers = Vec::new();
    for who in 0..SESSIONS {
        let engine = Arc::clone(&engine);
        workers.push(tokio::spawn(async move {
            let mut conn = open(&engine, ROOT).await;
            for n in 0..ROUNDS {
                // One row, three rows in one statement, a row from a SELECT and a COPY row.
                ok(
                    &mut conn,
                    &format!("INSERT INTO t (who, n) VALUES ({who}, {n})"),
                )
                .await;
                ok(
                    &mut conn,
                    &format!(
                        "INSERT INTO t (who, n) VALUES ({who}, {n}), ({who}, {n}), ({who}, {n})"
                    ),
                )
                .await;
                ok(
                    &mut conn,
                    &format!("INSERT INTO t (who, n) SELECT {who}, {n}"),
                )
                .await;
                assert_eq!(
                    copy_in(
                        &mut conn,
                        "COPY t (who, n) FROM STDIN",
                        &format!("{who}\t{n}\n")
                    )
                    .await,
                    Ok("COPY 1".to_owned())
                );
            }
        }));
    }
    for worker in workers {
        worker.await.unwrap();
    }
    let expected = SESSIONS * ROUNDS * 6;
    let ids = ints(&mut root, "SELECT id FROM t").await;
    assert_eq!(ids.len(), usize::try_from(expected).unwrap());
    let distinct: HashSet<i64> = ids.iter().copied().collect();
    assert_eq!(distinct.len(), ids.len(), "a value was handed out twice");
    assert!(ids.iter().all(|&id| id >= 1));
}

/// Taking the default needs `USAGE` or `UPDATE` on the sequence, as calling `nextval` does and as
/// a `SERIAL` column's draw does; an explicit value needs nothing. Over the simple and the
/// extended protocol, for `INSERT`, `INSERT ... SELECT`, `UPDATE ... SET col = DEFAULT`, `COPY`
/// and a default that does more than call `nextval`.
#[tokio::test]
async fn taking_a_nextval_default_needs_the_privilege_nextval_needs() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SEQUENCE s",
        "CREATE TABLE t (id BIGINT DEFAULT nextval('s'), v TEXT)",
        "CREATE TABLE codes (code TEXT DEFAULT 'C-' || nextval('s'), v TEXT)",
        "GRANT SELECT, INSERT, UPDATE ON t TO alice",
        "GRANT SELECT, INSERT ON codes TO alice",
        "INSERT INTO t (v) VALUES ('owner')",
    ] {
        ok(&mut db.owner, sql).await;
    }
    let draws = [
        "INSERT INTO t (v) VALUES ('a')",
        "INSERT INTO t VALUES (DEFAULT, 'b')",
        "INSERT INTO t (v) SELECT 'c'",
        "UPDATE t SET id = DEFAULT WHERE v = 'owner'",
        "INSERT INTO codes (v) VALUES ('d')",
    ];
    for extended in [false, true] {
        for sql in draws {
            match run_as(&mut db.alice, sql, extended).await {
                Err(code) => assert_eq!(code, DENIED, "`{sql}` (extended: {extended})"),
                Ok(rows) => panic!("`{sql}` should be refused, got {rows:?}"),
            }
        }
    }
    assert_eq!(
        copy_in(&mut db.alice, "COPY t (v) FROM STDIN", "e\n").await,
        Err(DENIED.to_owned())
    );
    // An explicit value draws nothing, so it needs nothing.
    ok(&mut db.alice, "INSERT INTO t (id, v) VALUES (100, 'mine')").await;
    // SELECT on the sequence is not enough; USAGE is, and so is UPDATE.
    ok(&mut db.owner, "GRANT SELECT ON SEQUENCE s TO alice").await;
    refused(&mut db.alice, draws[0], DENIED).await;
    for privilege in ["USAGE", "UPDATE"] {
        ok(
            &mut db.owner,
            &format!("GRANT {privilege} ON SEQUENCE s TO alice"),
        )
        .await;
        for extended in [false, true] {
            for sql in draws {
                run_as(&mut db.alice, sql, extended)
                    .await
                    .unwrap_or_else(|code| panic!("`{sql}` refused with {code}"));
            }
        }
        assert_eq!(
            copy_in(&mut db.alice, "COPY t (v) FROM STDIN", "f\n").await,
            Ok("COPY 1".to_owned())
        );
        ok(
            &mut db.owner,
            &format!("REVOKE {privilege} ON SEQUENCE s FROM alice"),
        )
        .await;
    }
    refused(&mut db.alice, draws[0], DENIED).await;
    let ids = ints(&mut db.owner, "SELECT id FROM t WHERE id <> 100").await;
    let distinct: HashSet<i64> = ids.iter().copied().collect();
    assert_eq!(distinct.len(), ids.len());
}

/// Run `body` against a durable engine over `path` on a runtime of its own, then drop the engine
/// without a checkpoint or a clean shutdown, as a crash would.
fn with_engine<F>(path: &std::path::Path, body: impl FnOnce(Arc<dyn StorageEngine>) -> F)
where
    F: std::future::Future<Output = ()>,
{
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(path).unwrap());
    runtime.block_on(body(Arc::clone(&engine)));
    // Dropping the runtime ends every connection task and releases their handles on the engine.
    drop(runtime);
    assert_eq!(
        Arc::strong_count(&engine),
        1,
        "a connection still holds the engine"
    );
}

/// The default keeps drawing from its sequence after the server restarts from the log and after
/// it restarts from a checkpoint image, and never hands out a value it handed out before.
#[test]
fn a_nextval_default_survives_restart_and_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    with_engine(&path, |engine| async move {
        let mut root = open(&engine, ROOT).await;
        for sql in [
            "CREATE SCHEMA app",
            "CREATE SEQUENCE app.ids",
            "CREATE SEQUENCE plain",
            "CREATE TABLE app.t (id BIGINT DEFAULT nextval('app.ids'::regclass), v TEXT)",
            "CREATE TABLE p (id BIGINT, code TEXT DEFAULT 'P' || nextval('plain'))",
            "ALTER TABLE p ALTER COLUMN id SET DEFAULT nextval('plain')",
            "INSERT INTO app.t (v) VALUES ('a'), ('b')",
            "INSERT INTO p DEFAULT VALUES",
        ] {
            ok(&mut root, sql).await;
        }
    }); // crash: no checkpoint
    let check = |round: &'static str| {
        move |engine: Arc<dyn StorageEngine>| async move {
            let mut root = open(&engine, ROOT).await;
            ok(
                &mut root,
                &format!("INSERT INTO app.t (v) VALUES ('{round}'), ('{round}')"),
            )
            .await;
            ok(&mut root, "INSERT INTO p DEFAULT VALUES").await;
            let ids = ints(&mut root, "SELECT id FROM app.t").await;
            let distinct: HashSet<i64> = ids.iter().copied().collect();
            assert_eq!(distinct.len(), ids.len(), "{round}: {ids:?}");
            let newest = ints(
                &mut root,
                &format!("SELECT id FROM app.t WHERE v = '{round}'"),
            )
            .await;
            assert!(
                newest.iter().all(|&id| id > 2),
                "{round}: the sequence went back: {ids:?}"
            );
            let p = ok(&mut root, "SELECT id, code FROM p").await;
            let p_ids: HashSet<&str> = p.iter().map(|row| row[0].as_deref().unwrap()).collect();
            assert_eq!(p_ids.len(), p.len(), "{round}: {p:?}");
            assert!(
                p.iter()
                    .all(|row| row[1].as_deref().unwrap().starts_with('P'))
            );
            assert_eq!(
                one(
                    &mut root,
                    "SELECT column_default FROM information_schema.columns \
                     WHERE table_schema = 'app' AND table_name = 't' AND column_name = 'id'"
                )
                .await,
                "nextval('app.ids'::REGCLASS)"
            );
        }
    };
    with_engine(&path, check("after restart"));
    with_engine(&path, |engine| async move {
        let mut root = open(&engine, ROOT).await;
        ok(&mut root, "CHECKPOINT").await;
    });
    with_engine(&path, check("after checkpoint"));
}
