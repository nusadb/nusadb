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

/// The value of `column_default` for `table`.`column` of `schema`.
async fn column_default(
    conn: &mut Conn,
    schema: &str,
    table: &str,
    column: &str,
) -> Option<String> {
    let rows = ok(
        conn,
        &format!(
            "SELECT column_default FROM information_schema.columns WHERE table_schema = \
             '{schema}' AND table_name = '{table}' AND column_name = '{column}'"
        ),
    )
    .await;
    rows[0][0].clone()
}

/// The sequence a default names is the one the declaring statement found. A writer who may not
/// set the column cannot point the default at a sequence of its own, by a temporary sequence of
/// the same name or by a schema of its own first on its search path: the row draws from the
/// owner's sequence, which the writer needs the privilege for, or is refused.
#[tokio::test]
async fn a_writer_cannot_point_a_default_at_a_sequence_of_its_own() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SEQUENCE orders_id_seq",
        "CREATE TABLE orders (id BIGINT PRIMARY KEY DEFAULT nextval('orders_id_seq'), v TEXT)",
        "GRANT INSERT (v), SELECT ON orders TO alice",
        "CREATE SCHEMA asch",
        "GRANT CREATE, USAGE ON SCHEMA asch TO alice",
        "INSERT INTO orders (v) VALUES ('root')",
    ] {
        ok(&mut db.root, sql).await;
    }
    refused(
        &mut db.alice,
        "INSERT INTO orders (id, v) VALUES (42, 'x')",
        DENIED,
    )
    .await;
    // A temporary sequence of the same name, moved far ahead.
    ok(&mut db.alice, "CREATE TEMP TABLE orders (id SERIAL)").await;
    ok(&mut db.alice, "SELECT setval('orders_id_seq', 4999)").await;
    let planted = "INSERT INTO public.orders (v) VALUES ('temp') RETURNING id";
    refused(&mut db.alice, planted, DENIED).await;
    // A sequence of the same name in a schema of its own, first on its search path.
    ok(
        &mut db.alice,
        "CREATE SEQUENCE asch.orders_id_seq START 7000",
    )
    .await;
    ok(&mut db.alice, "SET search_path = asch, public").await;
    let shadowed = "INSERT INTO public.orders (v) VALUES ('schema') RETURNING id";
    refused(&mut db.alice, shadowed, DENIED).await;
    // With the privilege the rows come from the owner's sequence, whatever the writer has set up.
    ok(
        &mut db.root,
        "GRANT USAGE ON SEQUENCE orders_id_seq TO alice",
    )
    .await;
    assert_eq!(one(&mut db.alice, planted).await, "2");
    assert_eq!(one(&mut db.alice, shadowed).await, "3");
    assert_eq!(
        one(
            &mut db.root,
            "INSERT INTO orders (v) VALUES ('root again') RETURNING id"
        )
        .await,
        "4"
    );
    assert_eq!(
        one(&mut db.alice, "SELECT nextval('orders_id_seq')").await,
        "5000"
    );
    assert_eq!(
        one(&mut db.alice, "SELECT nextval('asch.orders_id_seq')").await,
        "7000"
    );
    assert_eq!(
        column_default(&mut db.root, "public", "orders", "id")
            .await
            .as_deref(),
        Some("nextval('public.orders_id_seq')")
    );
}

/// Sessions whose search paths find different sequences of the same name all draw from the one
/// the default was declared with, so they never hand out the same value twice.
#[tokio::test]
async fn writers_with_different_search_paths_draw_from_one_sequence() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE SEQUENCE a.s",
        "CREATE SEQUENCE b.s START 1000",
        "SET search_path = a",
        "CREATE TABLE public.t (id BIGINT DEFAULT nextval('s'), code TEXT DEFAULT 'C' || nextval('s'))",
        "SET search_path = public",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut on_a = open(&db.engine, ROOT).await;
    let mut on_b = open(&db.engine, ROOT).await;
    ok(&mut on_a, "SET search_path = a, public").await;
    ok(&mut on_b, "SET search_path = b, public").await;
    ok(&mut on_a, "INSERT INTO t DEFAULT VALUES").await;
    ok(&mut on_b, "INSERT INTO t DEFAULT VALUES").await;
    ok(&mut db.root, "INSERT INTO t DEFAULT VALUES").await;
    assert_eq!(
        ok(&mut db.root, "SELECT id, code FROM t ORDER BY id").await,
        [["1", "C2"], ["3", "C4"], ["5", "C6"]]
            .map(|row| row.map(|v| Some(v.to_owned())).to_vec())
            .to_vec()
    );
    assert_eq!(one(&mut db.root, "SELECT nextval('b.s')").await, "1000");
    assert_eq!(
        column_default(&mut db.root, "public", "t", "id")
            .await
            .as_deref(),
        Some("nextval('a.s')")
    );
    assert_eq!(
        column_default(&mut db.root, "public", "t", "code")
            .await
            .as_deref(),
        Some("'C' || nextval('a.s')")
    );
}

/// Dropping a sequence takes, or with no `CASCADE` refuses over, only the defaults bound to that
/// sequence. A role that drops a sequence of its own of the same name, with its search path set
/// to find it, leaves another owner's default alone, and dropping one tenant's schema leaves
/// another tenant's defaults alone.
#[tokio::test]
async fn dropping_a_sequence_touches_only_the_defaults_bound_to_it() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SEQUENCE orders_id_seq",
        "CREATE TABLE orders (id BIGINT DEFAULT nextval('orders_id_seq'), v TEXT)",
        "CREATE SCHEMA asch",
        "GRANT CREATE, USAGE ON SCHEMA asch TO alice",
        "CREATE SCHEMA tenant1",
        "CREATE SCHEMA tenant2",
        "CREATE SEQUENCE tenant1.s",
        "CREATE SEQUENCE tenant2.s START 100",
        "SET search_path = tenant1",
        "CREATE TABLE tenant1.t (id BIGINT DEFAULT nextval('s'))",
        "SET search_path = tenant2",
        "CREATE TABLE tenant2.t (id BIGINT DEFAULT nextval('s'))",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "CREATE SEQUENCE asch.orders_id_seq").await;
    ok(&mut db.alice, "SET search_path = asch, public").await;
    ok(&mut db.alice, "DROP SEQUENCE asch.orders_id_seq").await;
    ok(&mut db.alice, "CREATE SEQUENCE asch.orders_id_seq").await;
    ok(&mut db.alice, "DROP SEQUENCE asch.orders_id_seq CASCADE").await;
    assert_eq!(
        column_default(&mut db.root, "public", "orders", "id")
            .await
            .as_deref(),
        Some("nextval('public.orders_id_seq')")
    );
    ok(&mut db.root, "SET search_path = tenant1, public").await;
    ok(&mut db.root, "DROP SCHEMA tenant1 CASCADE").await;
    assert_eq!(
        column_default(&mut db.root, "tenant2", "t", "id")
            .await
            .as_deref(),
        Some("nextval('tenant2.s')")
    );
    assert_eq!(
        one(
            &mut db.root,
            "INSERT INTO tenant2.t DEFAULT VALUES RETURNING id"
        )
        .await,
        "100"
    );
    // The owner's own drop still finds its dependent.
    refused(&mut db.root, "DROP SEQUENCE public.orders_id_seq", "2BP01").await;
}

/// A default stored unqualified by an earlier release names the sequence of its table's own
/// schema, else of the default schema; never one the writer's search path or temporary schema
/// finds. A drop finds it by the same rule.
#[tokio::test]
async fn an_unqualified_stored_default_reads_its_tables_schema_then_the_default_one() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE SCHEMA other",
        "CREATE SEQUENCE app.s",
        "CREATE SEQUENCE s START 100",
        "CREATE SEQUENCE other.s START 500",
        "CREATE SEQUENCE other.only START 900",
        "CREATE SEQUENCE tmp_id_seq START 300",
        "CREATE TABLE app.t (id BIGINT DEFAULT nextval('app.s'), n INT)",
        "CREATE TABLE p (id BIGINT DEFAULT nextval('s'), n INT)",
        "CREATE TABLE q (id BIGINT DEFAULT nextval('other.only'), n INT)",
        "CREATE TABLE r (id BIGINT DEFAULT nextval('tmp_id_seq'), n INT)",
        // What an earlier release stored: the name as written.
        "UPDATE nusadb_column_defaults SET default_sql = 'nextval(''s'')' \
         WHERE \"table\" IN ('app.t', 'p') AND \"column\" = 'id'",
        "UPDATE nusadb_column_defaults SET default_sql = 'nextval(''only'')' \
         WHERE \"table\" = 'q' AND \"column\" = 'id'",
        "UPDATE nusadb_column_defaults SET default_sql = 'nextval(''tmp_id_seq'')' \
         WHERE \"table\" = 'r' AND \"column\" = 'id'",
        // The writer's path finds `other.s` and `other.only`, its temporary schema `tmp_id_seq`.
        "SET search_path = other, public",
        "CREATE TEMP TABLE tmp (id SERIAL)",
        "SELECT setval('tmp_id_seq', 800)",
        "INSERT INTO app.t (n) VALUES (1)",
        "INSERT INTO p (n) VALUES (1)",
        "INSERT INTO r (n) VALUES (1)",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, "SELECT id FROM app.t").await, "1");
    assert_eq!(one(&mut db.root, "SELECT id FROM p").await, "100");
    assert_eq!(one(&mut db.root, "SELECT id FROM r").await, "300");
    refused(&mut db.root, "INSERT INTO q (n) VALUES (1)", "42704").await;
    ok(&mut db.root, "INSERT INTO q (id, n) VALUES (1, 1)").await;
    refused(&mut db.root, "DROP SEQUENCE app.s", "2BP01").await;
    ok(&mut db.root, "DROP SEQUENCE other.s").await;
    ok(&mut db.root, "DROP SEQUENCE other.only").await;
}

/// An advisory-lock function in a default is refused when a row takes the default, as before:
/// only the sequence functions of a default are called for each row.
#[tokio::test]
async fn an_advisory_lock_default_is_refused() {
    let mut db = Db::new().await;
    ok(
        &mut db.root,
        "CREATE TABLE adv (id INT, held BOOL DEFAULT nusadb_try_advisory_lock(42))",
    )
    .await;
    refused(&mut db.root, "INSERT INTO adv (id) VALUES (1)", "0A000").await;
    refused(&mut db.root, "INSERT INTO adv DEFAULT VALUES", "0A000").await;
    ok(&mut db.root, "INSERT INTO adv VALUES (1, false)").await;
    refused(&mut db.root, "UPDATE adv SET held = DEFAULT", "0A000").await;
    assert_eq!(one(&mut db.root, "SELECT held FROM adv").await, "false");
}

/// A `SERIAL` column's sequence that another table's default is bound to outlives the column: a
/// `DROP TABLE`, `DROP COLUMN` or `DROP DEFAULT` that removes the `SERIAL` column keeps the
/// sequence, also when its name or its schema's needs quotes, and the other default keeps
/// drawing from it, after a restart too.
#[test]
fn a_serial_sequence_another_default_is_bound_to_outlives_its_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    with_engine(&path, |engine| async move {
        let mut root = open(&engine, ROOT).await;
        for sql in [
            "CREATE TABLE \"Orders\" (id SERIAL, v TEXT)",
            "CREATE SCHEMA \"Sales\"",
            "CREATE TABLE \"Sales\".items (id SERIAL, v TEXT)",
            "CREATE TABLE \"Cols\" (id SERIAL, v TEXT)",
            "CREATE TABLE \"Defs\" (id SERIAL, v TEXT)",
            "CREATE TABLE u (a BIGINT DEFAULT nextval('\"Orders_id_seq\"'), \
             b BIGINT DEFAULT nextval('\"Sales\".items_id_seq'), \
             c BIGINT DEFAULT nextval('\"Cols_id_seq\"'), \
             d TEXT DEFAULT 'D' || nextval('\"Defs_id_seq\"'))",
            "INSERT INTO u DEFAULT VALUES",
            "DROP TABLE \"Orders\"",
            "DROP TABLE \"Sales\".items",
            "ALTER TABLE \"Cols\" DROP COLUMN id",
            "ALTER TABLE \"Defs\" ALTER COLUMN id DROP DEFAULT",
        ] {
            ok(&mut root, sql).await;
        }
        assert_eq!(
            ok(
                &mut root,
                "INSERT INTO u DEFAULT VALUES RETURNING a, b, c, d"
            )
            .await,
            [[Some("2"), Some("2"), Some("2"), Some("D2")]
                .map(|v| v.map(str::to_owned))
                .to_vec()]
        );
    }); // crash: no checkpoint
    with_engine(&path, |engine| async move {
        let mut root = open(&engine, ROOT).await;
        let rows = ok(
            &mut root,
            "INSERT INTO u DEFAULT VALUES RETURNING a, b, c, d",
        )
        .await;
        let row: Vec<&str> = rows[0].iter().map(|v| v.as_deref().unwrap()).collect();
        for value in &row[..3] {
            assert!(value.parse::<i64>().unwrap() > 2, "{row:?}");
        }
        assert!(
            row[3].strip_prefix('D').unwrap().parse::<i64>().unwrap() > 2,
            "{row:?}"
        );
        // The sequences are still there to drop, and each is still held by its default.
        refused(&mut root, "DROP SEQUENCE \"Orders_id_seq\"", "2BP01").await;
        refused(&mut root, "DROP SEQUENCE \"Sales\".items_id_seq", "2BP01").await;
        ok(&mut root, "DROP SEQUENCE \"Cols_id_seq\" CASCADE").await;
        assert_eq!(
            one(
                &mut root,
                "INSERT INTO u (a) VALUES (0) RETURNING c IS NULL"
            )
            .await,
            "true"
        );
    });
}
