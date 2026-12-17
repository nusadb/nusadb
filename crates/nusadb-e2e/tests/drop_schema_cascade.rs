//! `DROP SCHEMA ... CASCADE` across the schema boundary, over the wire: foreign keys in both
//! directions survive a restart in their dropped state, a concurrent writer on the referenced table
//! refuses the drop rather than racing it, a temporary table's foreign key goes with the session,
//! and a data directory an earlier build left with dangling entries is repaired at open.
//!
//! The fixture `dangling_schema_drop.wal` is the log of a data directory an earlier build wrote:
//!
//! - `par (id PK)` holding 1 and 2, and `s.ch (id PK, pid REFERENCES par ON DELETE CASCADE)`;
//! - `s.p2 (id PK)` and `oc (id, pid REFERENCES s.p2)` outside the schema;
//! - the view `s.v` and the sequence `s.sq`;
//! - then `DROP SCHEMA s CASCADE`, which left both foreign keys, the dropped tables' constraints
//!   and indexes, the view and the sequence behind.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic/indexing over linear protocol scripts"
)]

use std::path::Path;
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
async fn open(
    engine: &Arc<dyn StorageEngine>,
) -> (Conn, tokio::task::JoinHandle<std::io::Result<()>>) {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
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
    (conn, handle)
}

/// Render one backend message compactly: `C:<tag>`, `E:<sqlstate>`, `D:<fields>`, `Z:<I|T|E>`.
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
        BackendMessage::ReadyForQuery(status) => match status {
            TxnStatus::Idle => "Z:I".to_owned(),
            TxnStatus::InTransaction => "Z:T".to_owned(),
            TxnStatus::Failed => "Z:E".to_owned(),
        },
        other => format!("{other:?}"),
    }
}

/// Send a simple query; its data rows and error codes, without the framing.
async fn q(conn: &mut Conn, sql: &str) -> Vec<String> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut out = Vec::new();
    loop {
        let msg = next(conn).await;
        let done = matches!(msg, BackendMessage::ReadyForQuery(_));
        let rendered = render(&msg);
        if rendered.starts_with("D:") || rendered.starts_with("E:") {
            out.push(rendered);
        }
        if done {
            return out;
        }
    }
}

/// Run each statement, asserting it succeeds without rows.
async fn ok(conn: &mut Conn, statements: &[&str]) {
    for sql in statements {
        assert!(q(conn, sql).await.is_empty(), "{sql}");
    }
}

fn engine_at(wal: &Path) -> Arc<dyn StorageEngine> {
    Arc::new(BtreeEngine::open(wal).expect("open the engine"))
}

#[tokio::test]
async fn foreign_keys_across_the_boundary_stay_dropped_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    {
        let engine = engine_at(&wal);
        let (mut c, handle) = open(&engine).await;
        ok(
            &mut c,
            &[
                "CREATE TABLE par (id INT PRIMARY KEY)",
                "INSERT INTO par VALUES (1), (2)",
                "CREATE SCHEMA s",
                "CREATE TABLE s.ch (id INT PRIMARY KEY, pid INT REFERENCES par ON DELETE CASCADE)",
                "INSERT INTO s.ch VALUES (1, 1)",
                "CREATE TABLE s.p (id INT PRIMARY KEY)",
                "INSERT INTO s.p VALUES (1)",
                "CREATE TABLE oc (id INT, pid INT REFERENCES s.p)",
                "INSERT INTO oc VALUES (1, 1)",
                "CREATE VIEW s.v AS SELECT id FROM s.ch",
                "CREATE SEQUENCE s.q",
            ],
        )
        .await;
        assert_eq!(q(&mut c, "DROP SCHEMA s").await, ["E:2BP01"]);
        ok(&mut c, &["DROP SCHEMA s CASCADE"]).await;
        drop(c);
        handle.await.unwrap().unwrap();
    }
    let engine = engine_at(&wal);
    let (mut c, _) = open(&engine).await;
    ok(
        &mut c,
        &[
            "DELETE FROM par WHERE id = 1",
            "INSERT INTO oc VALUES (2, 99)",
            "CREATE SCHEMA s",
            "CREATE TABLE s.ch (id INT PRIMARY KEY, pid INT REFERENCES par ON DELETE CASCADE)",
            "CREATE TABLE s.p (id INT PRIMARY KEY)",
            "CREATE VIEW s.v AS SELECT 7 AS id",
            "CREATE SEQUENCE s.q",
            "INSERT INTO s.ch VALUES (2, 2)",
            "DELETE FROM par WHERE id = 2",
        ],
    )
    .await;
    assert_eq!(q(&mut c, "SELECT COUNT(*) FROM s.ch").await, ["D:0"]);
    assert_eq!(q(&mut c, "SELECT id FROM s.v").await, ["D:7"]);
    assert_eq!(q(&mut c, "SELECT nextval('s.q')").await, ["D:1"]);
}

#[tokio::test]
async fn a_writer_on_the_referenced_table_refuses_the_drop_and_rollback_restores_it() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    let (mut b, _) = open(&engine).await;
    ok(
        &mut a,
        &[
            "CREATE TABLE par (id INT PRIMARY KEY)",
            "INSERT INTO par VALUES (1), (2)",
            "CREATE SCHEMA s",
            "CREATE TABLE s.ch (id INT PRIMARY KEY, pid INT REFERENCES par ON DELETE CASCADE)",
            "INSERT INTO s.ch VALUES (1, 1)",
        ],
    )
    .await;
    // A running writer holds the referenced table: the drop of the foreign key into it does not
    // wait, it refuses with a serialization failure, and nothing is dropped.
    ok(&mut a, &["BEGIN", "INSERT INTO par VALUES (3)"]).await;
    assert_eq!(q(&mut b, "DROP SCHEMA s CASCADE").await, ["E:40001"]);
    ok(&mut a, &["COMMIT"]).await;
    assert_eq!(q(&mut b, "SELECT COUNT(*) FROM s.ch").await, ["D:1"]);

    // A rolled-back drop restores the tables and the foreign key, which still cascades.
    ok(&mut b, &["BEGIN", "DROP SCHEMA s CASCADE", "ROLLBACK"]).await;
    ok(&mut a, &["DELETE FROM par WHERE id = 1"]).await;
    assert_eq!(q(&mut a, "SELECT COUNT(*) FROM s.ch").await, ["D:0"]);

    // Until it commits, the other session does not see the tables as gone: reading one, or
    // deleting from the table its foreign key references, is refused rather than racing the drop.
    ok(&mut b, &["BEGIN", "DROP SCHEMA s CASCADE"]).await;
    assert_eq!(q(&mut a, "SELECT COUNT(*) FROM s.ch").await, ["E:40001"]);
    assert_eq!(q(&mut a, "DELETE FROM par WHERE id = 2").await, ["E:40001"]);
    ok(&mut b, &["COMMIT"]).await;
    ok(&mut a, &["DELETE FROM par WHERE id = 2"]).await;
    assert_eq!(q(&mut a, "SELECT COUNT(*) FROM par").await, ["D:1"]);
}

/// A temporary table's rows never hold another session's permanent table: a foreign key from a
/// temporary table to a permanent one is refused, so a session's end leaves nothing behind and
/// another session's delete is never refused for a row it cannot see.
#[tokio::test]
async fn a_temporary_table_takes_no_foreign_key_to_a_permanent_table() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    ok(
        &mut a,
        &[
            "CREATE TABLE par (id INT PRIMARY KEY)",
            "INSERT INTO par VALUES (1), (2)",
        ],
    )
    .await;
    let (mut t, handle) = open(&engine).await;
    assert_eq!(
        q(
            &mut t,
            "CREATE TEMP TABLE tch (id INT, pid INT REFERENCES par ON DELETE CASCADE)"
        )
        .await,
        ["E:42P16"]
    );
    ok(&mut t, &["CREATE TEMP TABLE tch (id INT, pid INT)"]).await;
    assert_eq!(
        q(
            &mut t,
            "ALTER TABLE tch ADD FOREIGN KEY (pid) REFERENCES par (id)"
        )
        .await,
        ["E:42P16"]
    );
    drop(t);
    handle.await.unwrap().unwrap();
    ok(&mut a, &["DELETE FROM par WHERE id = 1"]).await;
    assert_eq!(q(&mut a, "SELECT id FROM par").await, ["D:2"]);
}

/// A copy of the fixture as the log of a fresh data directory under `dir`.
fn legacy_log(dir: &Path) -> std::path::PathBuf {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dangling_schema_drop.wal"),
        &wal,
    )
    .expect("copy the fixture");
    wal
}

#[tokio::test]
async fn a_directory_with_dangling_entries_is_repaired_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let wal = legacy_log(dir.path());
    let engine = engine_at(&wal);
    // The view and sequence of the dropped schema are reported, never dropped behind the user's
    // back (a view of the default schema may be named "s.v" on purpose).
    let orphans: Vec<(&str, String)> = nusadb_sql::orphaned_schema_objects(&*engine)
        .unwrap()
        .into_iter()
        .map(|o| (o.kind, o.name))
        .collect();
    assert_eq!(
        orphans,
        [("VIEW", "s.v".to_owned()), ("SEQUENCE", "s.sq".to_owned())]
    );
    let (mut c, handle) = open(&engine).await;
    ok(
        &mut c,
        &[
            // The foreign key into the dropped s.p2 no longer constrains oc ...
            "INSERT INTO oc VALUES (2, 99)",
            // ... and the one from the dropped s.ch no longer blocks deletes from par.
            "DELETE FROM par WHERE id = 1",
            // The reported objects drop with the statement the report names ...
            "DROP VIEW s.v",
            "DROP SEQUENCE s.sq",
            // ... and every name the dropped schema held is free again.
            "CREATE SCHEMA s",
            "CREATE TABLE s.ch (id INT PRIMARY KEY, pid INT REFERENCES par ON DELETE CASCADE)",
            "CREATE TABLE s.p2 (id INT PRIMARY KEY)",
            "CREATE VIEW s.v AS SELECT 1 AS x",
            "CREATE SEQUENCE s.sq",
            "INSERT INTO s.ch VALUES (2, 2)",
            "DELETE FROM par WHERE id = 2",
        ],
    )
    .await;
    assert_eq!(q(&mut c, "SELECT COUNT(*) FROM s.ch").await, ["D:0"]);
    assert_eq!(
        q(&mut c, "SELECT id, pid FROM oc ORDER BY id").await,
        ["D:1,1", "D:2,99"]
    );
    assert!(
        nusadb_sql::orphaned_schema_objects(&*engine)
            .unwrap()
            .is_empty()
    );
    drop(c);
    handle.await.unwrap().unwrap();
    drop(engine);
    // The engine's removal of the dangling keys, constraints and indexes was logged: it holds
    // after a further restart, with nothing left to remove.
    let engine = engine_at(&wal);
    let (mut c, _) = open(&engine).await;
    ok(
        &mut c,
        &["INSERT INTO oc VALUES (3, 1000)", "DELETE FROM par"],
    )
    .await;
    assert_eq!(q(&mut c, "SELECT COUNT(*) FROM s.ch").await, ["D:0"]);
}

/// A dangling foreign key a running server still holds (one it has not reopened since) does not
/// refuse the statements on its live end: the engine below is built in that state directly.
#[tokio::test]
async fn a_dangling_foreign_key_is_tolerated_until_the_next_open() {
    use nusadb_core::{FkAction, ForeignKeyDef, IsolationLevel};
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _) = open(&engine).await;
    ok(
        &mut c,
        &[
            "CREATE TABLE par (id INT PRIMARY KEY)",
            "INSERT INTO par VALUES (1), (2)",
            "CREATE TABLE gone (id INT, pid INT)",
            "CREATE TABLE oc (id INT, pid INT)",
            "CREATE TABLE gp (id INT PRIMARY KEY)",
        ],
    )
    .await;
    let par = engine.lookup_table("par").unwrap().unwrap().id;
    let gone = engine.lookup_table("gone").unwrap().unwrap().id;
    let oc = engine.lookup_table("oc").unwrap().unwrap().id;
    let gp = engine.lookup_table("gp").unwrap().unwrap().id;
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for (name, child, parent) in [("gone_fk", gone, par), ("oc_fk", oc, gp)] {
        engine
            .add_foreign_key(
                txn,
                &ForeignKeyDef {
                    name: name.to_owned(),
                    child_table: child,
                    child_columns: vec!["pid".to_owned()],
                    parent_table: parent,
                    parent_columns: Vec::new(),
                    on_delete: FkAction::Cascade,
                    on_update: FkAction::NoAction,
                },
            )
            .unwrap();
    }
    // Dropped behind the SQL layer's back, the way an earlier build's DROP SCHEMA did.
    engine.drop_table(txn, gone).unwrap();
    engine.drop_table(txn, gp).unwrap();
    engine.commit(txn).unwrap();
    ok(
        &mut c,
        &[
            "DELETE FROM par WHERE id = 1",
            "UPDATE par SET id = 3 WHERE id = 2",
            "INSERT INTO oc VALUES (1, 42)",
        ],
    )
    .await;
}

/// Every foreign key the engine holds names two tables that exist.
fn assert_no_dangling_foreign_key(engine: &Arc<dyn StorageEngine>) {
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    for (schema, name) in engine.list_tables_qualified_as_of(txn).unwrap() {
        let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name).unwrap() else {
            continue;
        };
        for fk in engine.list_foreign_keys_as_of(txn, table.id).unwrap() {
            for end in [fk.child_table, fk.parent_table] {
                assert!(
                    engine.lookup_table_by_id_as_of(txn, end).unwrap().is_some(),
                    "foreign key {} names a dropped table",
                    fk.name
                );
            }
        }
    }
    engine.rollback(txn).unwrap();
}

/// A table another transaction creates in the schema and has not committed refuses the drop with
/// a serialization failure instead of being dropped without its foreign keys; once it commits, a
/// retry drops it with everything else.
#[tokio::test]
async fn an_uncommitted_table_in_the_schema_refuses_the_drop() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    let (mut b, _) = open(&engine).await;
    ok(
        &mut a,
        &[
            "CREATE TABLE par (id INT PRIMARY KEY)",
            "CREATE SCHEMA s",
            "CREATE TABLE s.t1 (id INT, pid INT REFERENCES par)",
        ],
    )
    .await;
    ok(&mut b, &["BEGIN", "CREATE TABLE s.late (id INT)"]).await;
    assert_eq!(q(&mut a, "DROP SCHEMA s CASCADE").await, ["E:40001"]);
    assert_eq!(
        q(
            &mut a,
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 's'"
        )
        .await,
        ["D:1"]
    );
    ok(&mut b, &["COMMIT"]).await;
    ok(
        &mut a,
        &[
            "DROP SCHEMA s CASCADE",
            "INSERT INTO par VALUES (1)",
            "DELETE FROM par",
        ],
    )
    .await;
    assert_no_dangling_foreign_key(&engine);
}

/// A view, sequence, index, replaced view or renamed table another transaction is making in the
/// schema refuses the drop with a serialization failure, as an uncommitted table does, so nothing is left filed
/// under a schema that is gone once that transaction commits.
#[tokio::test]
async fn an_uncommitted_view_or_sequence_in_the_schema_refuses_the_drop() {
    for create in [
        "CREATE VIEW s.v AS SELECT 1 AS x",
        "CREATE TABLE s.c AS SELECT 1 AS x",
        "CREATE SEQUENCE s.q",
        "CREATE INDEX ti ON s.t (id)",
        "ALTER TABLE s.t RENAME TO u",
        "CREATE OR REPLACE VIEW s.w AS SELECT 2 AS x",
    ] {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
        let (mut a, _) = open(&engine).await;
        let (mut b, _) = open(&engine).await;
        ok(
            &mut a,
            &[
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id INT)",
                "CREATE VIEW s.w AS SELECT 1 AS x",
            ],
        )
        .await;
        ok(&mut b, &["BEGIN", create]).await;
        assert_eq!(
            q(&mut a, "DROP SCHEMA s CASCADE").await,
            ["E:40001"],
            "{create}"
        );
        ok(&mut b, &["COMMIT"]).await;
        ok(&mut a, &["DROP SCHEMA s CASCADE"]).await;
        assert!(
            nusadb_sql::orphaned_schema_objects(&*engine)
                .unwrap()
                .is_empty(),
            "{create}"
        );
        for catalog in ["tables", "views", "sequences"] {
            let schema = if catalog == "sequences" {
                "sequence_schema"
            } else {
                "table_schema"
            };
            assert_eq!(
                q(
                    &mut a,
                    &format!(
                        "SELECT COUNT(*) FROM information_schema.{catalog} WHERE {schema} = 's'"
                    )
                )
                .await,
                ["D:0"],
                "{create}: {catalog}"
            );
        }
    }
}

/// A transaction whose snapshot predates a committed `DROP SCHEMA` cannot create in the schema
/// afterwards: the schema is read as last committed, whatever its name.
#[tokio::test]
async fn a_create_after_the_drop_finds_the_schema_gone() {
    for schema in ["s", "Ab"] {
        for create in [
            "CREATE TABLE {s}.t2 (id INT)",
            "CREATE VIEW {s}.v AS SELECT 1 AS x",
            "CREATE OR REPLACE VIEW {s}.w AS SELECT 2 AS x",
            "CREATE SEQUENCE {s}.q",
        ] {
            let create = create.replace("{s}", &format!("\"{schema}\""));
            let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
            let (mut a, _) = open(&engine).await;
            let (mut b, _) = open(&engine).await;
            ok(
                &mut a,
                &[
                    &format!("CREATE SCHEMA \"{schema}\""),
                    &format!("CREATE TABLE \"{schema}\".t (id INT)"),
                    &format!("CREATE VIEW \"{schema}\".w AS SELECT 1 AS x"),
                ],
            )
            .await;
            ok(
                &mut b,
                &[
                    "BEGIN ISOLATION LEVEL REPEATABLE READ",
                    &format!("SELECT 1 FROM \"{schema}\".t"),
                ],
            )
            .await;
            ok(&mut a, &[&format!("DROP SCHEMA \"{schema}\" CASCADE")]).await;
            assert_eq!(q(&mut b, &create).await, ["E:3F000"], "{create}");
            ok(&mut b, &["ROLLBACK"]).await;
            assert!(
                nusadb_sql::orphaned_schema_objects(&*engine)
                    .unwrap()
                    .is_empty(),
                "{create}"
            );
        }
    }
}

/// A session's temporary schema is made by its first temporary table. Once it is dropped (by the
/// session itself, or by a superuser in another session), nothing is created there by naming it,
/// and the next temporary table makes it again.
#[tokio::test]
async fn a_dropped_temporary_schema_is_made_again_before_use() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    let (mut b, _) = open(&engine).await;
    ok(&mut a, &["CREATE TEMP TABLE t (id INT)"]).await;
    let found = q(
        &mut a,
        "SELECT table_schema FROM information_schema.tables WHERE table_name = 't'",
    )
    .await;
    let temp = found[0].strip_prefix("D:").unwrap().to_owned();
    ok(&mut b, &[&format!("DROP SCHEMA {temp} CASCADE")]).await;
    for create in [
        format!("CREATE TABLE {temp}.x (id INT)"),
        format!("CREATE VIEW {temp}.v AS SELECT 1 AS x"),
        format!("CREATE SEQUENCE {temp}.q"),
    ] {
        assert_eq!(q(&mut a, &create).await, ["E:3F000"], "{create}");
    }
    assert!(
        nusadb_sql::orphaned_schema_objects(&*engine)
            .unwrap()
            .is_empty()
    );
    ok(
        &mut a,
        &["CREATE TEMP TABLE t2 (id INT)", "INSERT INTO t2 VALUES (1)"],
    )
    .await;
    assert_eq!(q(&mut a, "SELECT id FROM t2").await, ["D:1"]);
    // Made again, it is the session's own once more, and it drops it itself this time.
    assert_eq!(
        q(&mut b, &format!("SELECT id FROM {temp}.t2")).await,
        ["E:0A000"]
    );
    ok(&mut a, &[&format!("DROP SCHEMA {temp} CASCADE")]).await;
    assert_eq!(
        q(&mut a, &format!("CREATE TABLE {temp}.x (id INT)")).await,
        ["E:3F000"]
    );
}

/// A drop whose snapshot predates a view or sequence another transaction committed into the
/// schema fails with a serialization failure rather than leave it behind, and a retry drops it.
#[tokio::test]
async fn a_drop_older_than_a_committed_view_is_retried() {
    for create in ["CREATE VIEW s.v AS SELECT 1 AS x", "CREATE SEQUENCE s.q"] {
        for drop in ["DROP SCHEMA s", "DROP SCHEMA s CASCADE"] {
            let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
            let (mut a, _) = open(&engine).await;
            let (mut b, _) = open(&engine).await;
            ok(
                &mut a,
                &["CREATE SCHEMA s", "BEGIN ISOLATION LEVEL REPEATABLE READ"],
            )
            .await;
            // The transaction's snapshot is taken here, before the create.
            assert_eq!(q(&mut a, "SELECT 1").await, ["D:1"]);
            ok(&mut b, &[create]).await;
            assert_eq!(q(&mut a, drop).await, ["E:40001"], "{create}; {drop}");
            ok(&mut a, &["ROLLBACK", "DROP SCHEMA s CASCADE"]).await;
            assert!(
                nusadb_sql::orphaned_schema_objects(&*engine)
                    .unwrap()
                    .is_empty(),
                "{create}; {drop}"
            );
        }
    }
}

/// Transactions creating objects in one schema at once do not refuse one another; the drop waits
/// for neither, and is refused while either is open.
#[tokio::test]
async fn creators_in_one_schema_do_not_refuse_one_another() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    let (mut b, _) = open(&engine).await;
    let (mut c, _) = open(&engine).await;
    ok(
        &mut a,
        &["CREATE SCHEMA s", "CREATE VIEW s.v AS SELECT 1 AS x"],
    )
    .await;
    ok(&mut b, &["BEGIN", "CREATE TABLE s.x (id INT)"]).await;
    ok(
        &mut c,
        &[
            "BEGIN",
            "CREATE SEQUENCE s.q",
            "CREATE OR REPLACE VIEW s.v AS SELECT 2 AS x",
        ],
    )
    .await;
    assert_eq!(q(&mut a, "DROP SCHEMA s CASCADE").await, ["E:40001"]);
    ok(&mut b, &["COMMIT"]).await;
    assert_eq!(q(&mut a, "DROP SCHEMA s CASCADE").await, ["E:40001"]);
    ok(&mut c, &["COMMIT"]).await;
    ok(&mut a, &["DROP SCHEMA s CASCADE"]).await;
    assert!(
        nusadb_sql::orphaned_schema_objects(&*engine)
            .unwrap()
            .is_empty()
    );
}

/// Nothing is created in a schema another transaction is still creating: it may yet roll back.
/// The database has had a schema before, as one in use has, so the uncommitted `CREATE SCHEMA`
/// writes nothing else a create would trip over; and it runs on an engine over a data directory,
/// as the server's does, as well as on one in memory.
#[tokio::test]
async fn nothing_is_created_in_an_uncommitted_schema() {
    for durable in [false, true] {
        for create in [
            "CREATE TABLE n.t (id INT)",
            "CREATE TABLE n.c AS SELECT 1 AS x",
            "CREATE VIEW n.v AS SELECT 1 AS x",
            "CREATE SEQUENCE n.q",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let engine: Arc<dyn StorageEngine> = if durable {
                engine_at(&dir.path().join("btree.wal"))
            } else {
                Arc::new(BtreeEngine::new())
            };
            let (mut a, _) = open(&engine).await;
            let (mut b, _) = open(&engine).await;
            ok(&mut a, &["CREATE SCHEMA o", "DROP SCHEMA o"]).await;
            ok(&mut a, &["BEGIN", "CREATE SCHEMA n"]).await;
            assert_eq!(q(&mut b, create).await, ["E:40001"], "{create}");
            ok(&mut a, &["ROLLBACK"]).await;
            assert!(
                nusadb_sql::orphaned_schema_objects(&*engine)
                    .unwrap()
                    .is_empty(),
                "{create}"
            );
            assert_eq!(q(&mut b, create).await, ["E:3F000"], "{create}");
        }
    }
}

/// Tables created in the schema while `DROP SCHEMA ... CASCADE` is retried are either dropped with
/// their foreign keys, or not created at all: a create and the drop refuse each other with a
/// serialization failure, and a create after the drop finds no schema. None is dropped bare, so no
/// foreign key is left naming a dropped table, and none is left in the dropped schema.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tables_created_during_the_drop_are_never_dropped_bare() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    ok(
        &mut a,
        &[
            "CREATE TABLE par (id INT PRIMARY KEY)",
            "INSERT INTO par VALUES (1), (2)",
            "CREATE SCHEMA s",
        ],
    )
    .await;
    for i in 0..400 {
        let sql = format!("CREATE TABLE s.t{i} (id INT PRIMARY KEY, pid INT REFERENCES par)");
        ok(&mut a, &[sql.as_str()]).await;
    }
    let (mut creator, _) = open(&engine).await;
    let created = Arc::new(AtomicUsize::new(0));
    let creating = tokio::spawn({
        let created = Arc::clone(&created);
        async move {
            for k in 0..300 {
                let sql = format!("CREATE TABLE s.late{k} (id INT, pid INT REFERENCES par)");
                match q(&mut creator, &sql).await.as_slice() {
                    [] => {
                        created.fetch_add(1, Ordering::SeqCst);
                    },
                    [e] if e == "E:40001" || e == "E:3F000" => {},
                    other => panic!("{other:?}"),
                }
            }
        }
    });
    // The drop starts once the creates are under way, so the two race.
    while created.load(Ordering::SeqCst) < 3 && !creating.is_finished() {
        tokio::task::yield_now().await;
    }
    let (mut dropper, _) = open(&engine).await;
    let dropped = loop {
        match q(&mut dropper, "DROP SCHEMA s CASCADE").await.as_slice() {
            [] => break true,
            [e] if e == "E:40001" => {},
            other => panic!("{other:?}"),
        }
        if creating.is_finished() {
            break false;
        }
    };
    creating.await.unwrap();
    assert!(
        created.load(Ordering::SeqCst) > 0,
        "no table was created while the drop ran"
    );
    if !dropped {
        ok(&mut a, &["DROP SCHEMA s CASCADE"]).await;
    }
    assert_no_dangling_foreign_key(&engine);
    // The referenced table carries no foreign key of a dropped table.
    let par = engine.lookup_table("par").unwrap().unwrap();
    assert!(engine.list_foreign_keys(par.id).unwrap().is_empty());
    assert_eq!(
        q(
            &mut a,
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 's'"
        )
        .await,
        ["D:0"]
    );
    ok(&mut a, &["DELETE FROM par WHERE id = 1"]).await;
}

/// A default-schema sequence named with a dot is recorded as the default schema's, so the check at
/// open never reports it as left behind by a dropped schema, while one of a real schema that is
/// gone still would be. (A default-schema view may not have such a name.)
#[tokio::test]
async fn a_dotted_default_schema_name_is_not_reported_at_open() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _) = open(&engine).await;
    assert_eq!(
        q(&mut c, "CREATE VIEW public.\"gone.v\" AS SELECT 1 AS x").await,
        ["E:42602"]
    );
    ok(
        &mut c,
        &[
            "CREATE SEQUENCE public.\"gone.q\"",
            "CREATE SCHEMA z",
            "CREATE VIEW z.v AS SELECT 2 AS x",
            "DROP SCHEMA z CASCADE",
        ],
    )
    .await;
    assert!(
        nusadb_sql::orphaned_schema_objects(&*engine)
            .unwrap()
            .is_empty()
    );
    assert_eq!(q(&mut c, "SELECT nextval('\"gone.q\"')").await, ["D:1"]);
}

/// The schema of the table `table` as `conn` sees it.
async fn schema_of(conn: &mut Conn, table: &str) -> String {
    let found = q(
        conn,
        &format!("SELECT table_schema FROM information_schema.tables WHERE table_name = '{table}'"),
    )
    .await;
    found[0].strip_prefix("D:").unwrap().to_owned()
}

/// Schema names starting with `nusadb_` are kept for the system, the names of sessions' temporary
/// schemas among them: `CREATE SCHEMA` refuses one with `42939`, for a superuser too and with `IF
/// NOT EXISTS` as well. A create naming a temporary schema that does not exist finds no schema.
#[tokio::test]
async fn a_schema_name_with_the_reserved_prefix_is_refused() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    for sql in [
        "CREATE SCHEMA nusadb_temp_9",
        "CREATE SCHEMA IF NOT EXISTS nusadb_temp_9",
        "CREATE SCHEMA nusadb_x",
        "CREATE SCHEMA \"nusadb_\"",
    ] {
        assert_eq!(q(&mut a, sql).await, ["E:42939"], "{sql}");
    }
    ok(
        &mut a,
        &["CREATE SCHEMA nusadbx", "CREATE SCHEMA \"NUSADB_x\""],
    )
    .await;
    assert_eq!(
        q(&mut a, "CREATE TABLE nusadb_temp_zz.t (id INT)").await,
        ["E:3F000"]
    );
    assert!(
        nusadb_sql::reserved_prefix_schemas(&*engine)
            .unwrap()
            .is_empty()
    );
}

/// Creating a schema that exists, the default schema included, is refused with `42P06`; with `IF
/// NOT EXISTS` it does nothing.
#[tokio::test]
async fn creating_a_schema_that_exists_is_refused() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    ok(&mut a, &["CREATE SCHEMA app"]).await;
    for name in ["app", "public"] {
        assert_eq!(
            q(&mut a, &format!("CREATE SCHEMA {name}")).await,
            ["E:42P06"],
            "{name}"
        );
        ok(&mut a, &[&format!("CREATE SCHEMA IF NOT EXISTS {name}")]).await;
    }
}

/// A superuser creates nothing in another session's temporary schema (`42P16`), even while that
/// schema is still being made, and builds no index on a table there (`0A000`). The session that
/// owns it creates there as before.
#[tokio::test]
async fn another_sessions_temporary_schema_takes_no_create() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    let (mut b, _) = open(&engine).await;
    ok(&mut a, &["BEGIN", "CREATE TEMP TABLE t (id INT)"]).await;
    let temp = schema_of(&mut a, "t").await;
    assert_eq!(
        q(&mut b, &format!("CREATE TABLE {temp}.x (id INT)")).await,
        ["E:42P16"]
    );
    ok(&mut a, &["COMMIT"]).await;
    for create in [
        format!("CREATE TABLE {temp}.x (id INT)"),
        format!("CREATE TABLE {temp}.c AS SELECT 1 AS x"),
        format!("CREATE VIEW {temp}.v AS SELECT 1 AS x"),
        format!("CREATE SEQUENCE {temp}.q"),
    ] {
        assert_eq!(q(&mut b, &create).await, ["E:42P16"], "{create}");
    }
    assert_eq!(
        q(&mut b, &format!("CREATE INDEX ti ON {temp}.t (id)")).await,
        ["E:0A000"]
    );
    ok(
        &mut a,
        &[
            &format!("CREATE TABLE {temp}.own (id INT)"),
            "INSERT INTO own VALUES (1)",
        ],
    )
    .await;
    assert_eq!(
        q(
            &mut a,
            &format!(
                "SELECT table_name FROM information_schema.tables WHERE table_schema = '{temp}' \
                 ORDER BY 1"
            )
        )
        .await,
        ["D:own", "D:t"]
    );
}

/// An earlier release let a user create a schema named like a session's temporary schema. A
/// session whose temporary schema would take that name uses another, so its unqualified names do
/// not resolve into the user's schema, its temporary tables do not land there, and its end does not
/// drop it.
#[tokio::test]
async fn a_users_schema_named_like_a_temporary_schema_is_left_alone() {
    const AHEAD: u64 = 200;
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _) = open(&engine).await;
    ok(
        &mut a,
        &[
            "CREATE TABLE orders (id INT)",
            "CREATE TEMP TABLE probe (id INT)",
        ],
    )
    .await;
    let first: u64 = schema_of(&mut a, "probe")
        .await
        .strip_prefix("nusadb_temp_")
        .unwrap()
        .parse()
        .unwrap();
    // Schemas under the names the next sessions are given, each with a table of its own.
    let names: Vec<String> = (first + 1..=first + AHEAD)
        .map(|k| format!("nusadb_temp_{k}"))
        .collect();
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    for name in &names {
        engine.create_schema(txn, name).unwrap();
        engine
            .create_table(
                txn,
                &nusadb_core::engine::TableDef {
                    schema: name.clone(),
                    name: "orders".to_owned(),
                    columns: vec![nusadb_core::engine::ColumnDef {
                        name: "id".to_owned(),
                        ty: nusadb_core::engine::ColumnType::Int,
                        nullable: true,
                    }],
                },
            )
            .unwrap();
    }
    engine.commit(txn).unwrap();
    for name in &names {
        ok(&mut a, &[&format!("INSERT INTO {name}.orders VALUES (0)")]).await;
    }
    let (mut b, b_task) = open(&engine).await;
    ok(
        &mut b,
        &[
            "INSERT INTO orders VALUES (1)",
            "CREATE TEMP TABLE scratch (id INT)",
            "INSERT INTO orders VALUES (2)",
            "INSERT INTO scratch VALUES (3)",
        ],
    )
    .await;
    let scratch = schema_of(&mut b, "scratch").await;
    assert!(!names.contains(&scratch), "{scratch}");
    drop(b);
    b_task.await.unwrap().unwrap();
    assert_eq!(
        q(&mut a, "SELECT id FROM public.orders ORDER BY id").await,
        ["D:1", "D:2"]
    );
    for name in &names {
        assert_eq!(
            q(&mut a, &format!("SELECT id FROM {name}.orders")).await,
            ["D:0"],
            "{name}"
        );
    }
    let reserved = nusadb_sql::reserved_prefix_schemas(&*engine).unwrap();
    assert!(names.iter().all(|name| reserved.contains(name)));
}

/// A `CREATE SCHEMA` while another transaction is still creating the schema is a conflict to retry
/// (`40001`), not a schema that exists: the first may yet roll back, and then the name is free.
#[tokio::test]
async fn create_schema_while_another_creates_it_is_a_conflict() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut a, _ha) = open(&engine).await;
    let (mut b, _hb) = open(&engine).await;
    ok(&mut a, &["BEGIN", "CREATE SCHEMA s"]).await;
    assert_eq!(q(&mut b, "CREATE SCHEMA s").await, ["E:40001"]);
    assert_eq!(
        q(&mut b, "CREATE SCHEMA IF NOT EXISTS s").await,
        ["E:40001"]
    );
    ok(&mut a, &["ROLLBACK"]).await;
    ok(&mut b, &["CREATE SCHEMA s"]).await;
    ok(&mut a, &["BEGIN", "CREATE SCHEMA t"]).await;
    assert_eq!(q(&mut b, "CREATE SCHEMA t").await, ["E:40001"]);
    ok(&mut a, &["COMMIT"]).await;
    assert_eq!(q(&mut b, "CREATE SCHEMA t").await, ["E:42P06"]);
    ok(&mut b, &["CREATE SCHEMA IF NOT EXISTS t"]).await;
}
