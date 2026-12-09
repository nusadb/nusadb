//! The index a constraint holds, over the wire.
//!
//! A primary key, unique, foreign key or exclusion constraint's index goes only with the
//! constraint: `DROP INDEX` refuses it with `2BP01` in every spelling, and nothing a refused list
//! names is dropped. A data directory an earlier release wrote may hold a constraint whose index is
//! gone; such a table stays usable, every statement that drops the constraint or the table works,
//! and `REINDEX` builds the index again.
//!
//! The fixture `constraint_without_index.wal` is the log of a data directory an earlier release
//! wrote, holding:
//!
//! - `d1 (id PK, v)` with ids 1 to 3, and `d1c (p REFERENCES d1)` holding 1, with `d1_pkey`'s
//!   index gone;
//! - `d2 (id, w, CONSTRAINT d2_u UNIQUE (w))` holding w 10, 20 and two NULLs, `d2_u`'s index gone;
//! - `d3 (a, b, PRIMARY KEY (a, b))` holding (1, 1) and (1, 2), `d3_pkey`'s index gone;
//! - `d4 (id PK)`, empty, `d4_pkey`'s index gone, then `d4c (p REFERENCES d4)`;
//! - `app.d5 (id PK)` holding 1, `app.d5_pkey`'s index gone;
//! - `d6 (id PK)` and `d6c (p REFERENCES d6)` holding 1 each, the foreign key `d6c_fkey1`'s index
//!   gone;
//! - `d7 (k, r, CONSTRAINT d7_excl EXCLUDE (k WITH =, r WITH &&))`, the index `d7_excl` gone;
//! - `d8 (id PK, u UNIQUE)` holding (1, 1) and (2, 2), both indexes gone.
//!
//! The fixture `constraint_index_namesakes.wal` is the log of another such directory. Each
//! constraint below lost its index, and an index created since holds that name and only the keys
//! above 100 (a unique one for `k2`); some tables hold a key twice:
//!
//! - `k1 (id PK, v)` holding (1, 'a'), (1, 'dup'), (2, 'b') and (200, 'c');
//! - `k2 (id, CONSTRAINT k2_u UNIQUE (id))` holding 1, 1 and 2;
//! - `k3 (id, CONSTRAINT k3_d UNIQUE (id) DEFERRABLE INITIALLY DEFERRED)` holding 1, 1 and 2;
//! - `k4 (id, k, u, CONSTRAINT k4_u UNIQUE (u)) PARTITION BY LIST (k)`, partition `k4a` (k 1)
//!   holding u 5 and 7 with its index `k4a_u` replaced, partition `k4b` (k 2) holding u 5 and 6,
//!   and the parent's index gone;
//! - `k5 (a, b, PRIMARY KEY (a, b))` and `k5c (a, b, CONSTRAINT k5c_a UNIQUE (a), FOREIGN KEY
//!   (a, b) REFERENCES k5 ON UPDATE CASCADE)`, each holding (1, 1) and (2, 2), `k5c_a` replaced.
//!
//! The fixture `constraint_index_ids.wal` is the log of a directory holding `other (id PK, u, v)`
//! with (1, 1, 1) and (2, 2, 2), `p (id PK)` with 1 and 2, `ch (id PK, p, CONSTRAINT ch_fk
//! FOREIGN KEY (p) REFERENCES p)` with (1, 1), `z (id PK)` with 1 and 2 and `y (id, CONSTRAINT y_u
//! UNIQUE (id))` with 1 and 2, where the indexes of `ch_fk`, `z_pkey` and `y_u`, the last three
//! created, are gone.
//!
//! The fixture `constraint_index_fk_namesake.wal` is the log of a directory holding `p (id PK)`
//! with 1 and 2 and `ch (id PK, r, CONSTRAINT ch_fk FOREIGN KEY (r) REFERENCES p)` with (1, 1),
//! where the indexes of `ch_fk` and `p_pkey` are gone.
//!
//! The directory `constraint_index_reused` holds `keep1 (id PK, u, w)` with (1, 1, 1) and
//! (2, 2, 2), `a (id PK, v)`, `b (id PK, v)` with (1, 'a') and (2, 'b') and `c (id PK)` with 1
//! and 2, whose key indexes are gone, then a checkpoint image; after a restart the same release
//! gave the ids of those indexes to `a_pkey`, created over `a (id) WHERE id > 100` (and `a` then
//! took (1, 'dup') next to (1, 'a'), (2, 'b') and (200, 'c')), to the unique index `keep1_u` over
//! `keep1 (u)` and to the key of a new table `newt (id PK)` holding 1.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Conn, Db, ROOT, ok, one, open, refused, run, run_as};

/// The SQLSTATE of the statement that refuses to drop an index a constraint holds.
const REQUIRED: &str = "2BP01";

/// How many indexes named `name` `information_schema.statistics` lists.
async fn indexes_named(conn: &mut Conn, name: &str) -> String {
    one(
        conn,
        &format!(
            "SELECT count(DISTINCT index_name) FROM information_schema.statistics \
             WHERE index_name = '{name}'"
        ),
    )
    .await
}

#[tokio::test]
async fn an_index_a_constraint_holds_is_dropped_only_with_the_constraint() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let c = &mut db.owner;
        for sql in [
            "CREATE TABLE tpk (id INT PRIMARY KEY, v INT)",
            "CREATE INDEX tpk_v ON tpk (v)",
            "INSERT INTO tpk VALUES (1, 1)",
            "CREATE TABLE tu (id INT, CONSTRAINT tu_u UNIQUE (id))",
            "CREATE TABLE \"Q\" (\"Id\" INT, CONSTRAINT \"Q_U\" UNIQUE (\"Id\"))",
            "CREATE TABLE tl (LIKE tpk INCLUDING ALL)",
            "CREATE TABLE tp (id INT, k INT, PRIMARY KEY (id, k)) PARTITION BY RANGE (id)",
            "CREATE TABLE tp1 PARTITION OF tp FOR VALUES FROM (0) TO (10)",
            "CREATE TABLE child (p INT REFERENCES tu (id))",
            "CREATE TABLE tx (k INT, r INT4RANGE, CONSTRAINT tx_excl EXCLUDE USING gist \
             (k WITH =, r WITH &&))",
        ] {
            ok(c, sql).await;
        }
        ok(&mut db.root, "CREATE SCHEMA app").await;
        ok(&mut db.root, "CREATE TABLE app.t (id INT PRIMARY KEY)").await;
        assert_eq!(
            run_as(&mut db.root, "DROP INDEX \"app.t_pkey\"", extended).await,
            Err(REQUIRED.to_owned())
        );
        ok(&mut db.root, "DROP SCHEMA app CASCADE").await;
        let c = &mut db.owner;
        let fk = one(
            c,
            "SELECT constraint_name FROM information_schema.table_constraints \
             WHERE table_name = 'child' AND constraint_type = 'FOREIGN KEY'",
        )
        .await;
        let drops = [
            "DROP INDEX tpk_pkey".to_owned(),
            "DROP INDEX public.tpk_pkey".to_owned(),
            "DROP INDEX \"tpk_pkey\"".to_owned(),
            "DROP INDEX IF EXISTS tpk_pkey".to_owned(),
            "DROP INDEX tpk_pkey RESTRICT".to_owned(),
            "DROP INDEX tpk_v, tpk_pkey".to_owned(),
            "DROP INDEX tpk_pkey, tpk_v".to_owned(),
            "DROP INDEX IF EXISTS no_such_index, tpk_pkey".to_owned(),
            "DROP INDEX tu_u".to_owned(),
            "DROP INDEX \"Q_U\"".to_owned(),
            "DROP INDEX tl_pkey".to_owned(),
            "DROP INDEX tp_pkey".to_owned(),
            "DROP INDEX tp1_pkey".to_owned(),
            format!("DROP INDEX {fk}"),
            "DROP INDEX tx_excl".to_owned(),
        ];
        for sql in &drops {
            assert_eq!(
                run_as(c, sql, extended).await,
                Err(REQUIRED.to_owned()),
                "{sql}"
            );
        }
        // CASCADE is refused for every index.
        refused(c, "DROP INDEX tpk_pkey CASCADE", "0A000").await;
        // In a transaction block, and after it rolls back.
        ok(c, "BEGIN").await;
        refused(c, "DROP INDEX tpk_pkey", REQUIRED).await;
        ok(c, "ROLLBACK").await;
        ok(c, "BEGIN").await;
        ok(c, "SAVEPOINT s").await;
        refused(c, "DROP INDEX tpk_pkey", REQUIRED).await;
        ok(c, "ROLLBACK TO SAVEPOINT s").await;
        ok(c, "COMMIT").await;
        // Every index is still there, the refused lists dropped nothing, and the keys hold.
        for name in [
            "tpk_pkey", "tpk_v", "tu_u", "Q_U", "tl_pkey", "tp_pkey", "tp1_pkey", &fk, "tx_excl",
        ] {
            assert_eq!(indexes_named(c, name).await, "1", "{name}");
        }
        refused(c, "INSERT INTO tpk VALUES (1, 2)", "23505").await;
        refused(c, "INSERT INTO child VALUES (5)", "23503").await;
        // A constraint's drop takes its index, after which the name is free.
        ok(c, &format!("ALTER TABLE child DROP CONSTRAINT {fk}")).await;
        ok(c, "ALTER TABLE tu DROP CONSTRAINT tu_u").await;
        assert_eq!(indexes_named(c, "tu_u").await, "0");
        assert_eq!(indexes_named(c, &fk).await, "0");
        refused(c, "DROP INDEX tu_u", "42704").await;
        // A plain index of the table still drops alone.
        ok(c, "DROP INDEX tpk_v").await;
        for sql in [
            "DROP TABLE tpk",
            "DROP TABLE tu",
            "DROP TABLE \"Q\"",
            "DROP TABLE tl",
            "DROP TABLE tp",
            "DROP TABLE child",
            "DROP TABLE tx",
        ] {
            ok(c, sql).await;
        }
    }
}

/// Only the table's owner reaches the refusal; anyone else is refused for the privilege first.
#[tokio::test]
async fn a_role_that_does_not_own_the_table_is_refused_for_the_privilege() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE tpk (id INT PRIMARY KEY)").await;
    refused(&mut db.alice, "DROP INDEX tpk_pkey", wire_session::DENIED).await;
    refused(&mut db.owner, "DROP INDEX tpk_pkey", REQUIRED).await;
}

/// A copy of the fixture `name` as the log of a fresh data directory under `dir`.
fn fixture_log(dir: &Path, name: &str) -> std::path::PathBuf {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
        &wal,
    )
    .expect("copy the fixture");
    wal
}

/// A copy of the fixture `constraint_without_index.wal`.
fn legacy_log(dir: &Path) -> std::path::PathBuf {
    fixture_log(dir, "constraint_without_index.wal")
}

fn engine_at(wal: &Path) -> Arc<dyn StorageEngine> {
    Arc::new(BtreeEngine::open(wal).expect("open the engine"))
}

/// Close `engine` once the sessions that served the dropped connections have let it go.
async fn close(engine: Arc<dyn StorageEngine>) {
    while Arc::strong_count(&engine) > 1 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(engine);
}

/// A table whose constraint lost its index is dropped, emptied and has the constraint dropped,
/// each without `REINDEX` first.
#[tokio::test]
async fn a_table_whose_constraint_lost_its_index_is_dropped_and_emptied() {
    let dir = tempfile::tempdir().unwrap();
    let wal = legacy_log(dir.path());
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    // Emptying rebuilds the table with its constraints, each over a new index.
    ok(&mut c, "TRUNCATE d2").await;
    assert_eq!(indexes_named(&mut c, "d2_u").await, "1");
    ok(&mut c, "INSERT INTO d2 VALUES (1, 1)").await;
    refused(&mut c, "INSERT INTO d2 VALUES (2, 1)", "23505").await;
    for sql in [
        "ALTER TABLE d8 DROP CONSTRAINT d8_pkey",
        "ALTER TABLE d3 RENAME COLUMN a TO aa",
        "DROP TABLE d1c",
        "DROP TABLE d1",
        "DROP TABLE d4c",
        "DROP TABLE d4",
        "DROP TABLE d6c",
        "DROP TABLE d6",
        "DROP TABLE d3",
        "DROP TABLE d8",
    ] {
        ok(&mut c, sql).await;
    }
    assert!(run(&mut c, "SELECT * FROM d1").await.is_err());
    drop(c);
    close(engine).await;
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    assert_eq!(
        one(
            &mut c,
            "SELECT count(*) FROM information_schema.table_constraints \
             WHERE table_name IN ('d1', 'd1c', 'd3', 'd4', 'd4c', 'd6', 'd6c', 'd8')"
        )
        .await,
        "0"
    );
    ok(&mut c, "CREATE TABLE d1 (id INT PRIMARY KEY)").await;
}

/// An index created since under the name of a constraint's lost index is not the constraint's: a
/// partial one that holds none of the rows does not let a duplicate key through.
#[tokio::test]
async fn an_index_under_a_lost_index_name_does_not_check_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let wal = legacy_log(dir.path());
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    ok(&mut c, "CREATE INDEX d1_pkey ON d1 (id) WHERE id > 100").await;
    ok(&mut c, "CREATE INDEX d2_u ON d2 (w) WHERE w > 100").await;
    for sql in [
        "INSERT INTO d1 VALUES (1, 'x')",
        "INSERT INTO d1 VALUES (7, 'x'), (7, 'y')",
        "UPDATE d1 SET id = 3 WHERE id = 2",
        "INSERT INTO d2 VALUES (9, 10)",
    ] {
        refused(&mut c, sql, "23505").await;
    }
    ok(
        &mut c,
        "INSERT INTO d1 VALUES (1, 'x') ON CONFLICT (id) DO NOTHING",
    )
    .await;
    ok(
        &mut c,
        "INSERT INTO d1 VALUES (2, 'x') ON CONFLICT (id) DO UPDATE SET v = 'up'",
    )
    .await;
    assert_eq!(one(&mut c, "SELECT count(*) FROM d1").await, "3");
    assert_eq!(one(&mut c, "SELECT v FROM d1 WHERE id = 2").await, "up");
}

#[tokio::test]
async fn a_constraint_whose_index_is_gone_stays_enforced_and_its_index_is_built_again() {
    let dir = tempfile::tempdir().unwrap();
    let wal = legacy_log(dir.path());
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    // Reads and writes work, and every key is still enforced.
    assert_eq!(one(&mut c, "SELECT v FROM d1 WHERE id = 2").await, "b");
    for (sql, code) in [
        ("INSERT INTO d1 VALUES (1, 'x')", "23505"),
        ("UPDATE d1 SET id = 3 WHERE id = 2", "23505"),
        ("INSERT INTO d1c VALUES (99)", "23503"),
        ("DELETE FROM d1 WHERE id = 1", "23503"),
        ("INSERT INTO d2 VALUES (5, 10)", "23505"),
        ("INSERT INTO d3 VALUES (1, 1)", "23505"),
        ("INSERT INTO app.d5 VALUES (1)", "23505"),
        ("INSERT INTO d6c VALUES (5)", "23503"),
        ("INSERT INTO d7 VALUES (1, '[1,5)'), (1, '[3,7)')", "23P01"),
        ("INSERT INTO d8 VALUES (3, 1)", "23505"),
    ] {
        refused(&mut c, sql, code).await;
    }
    for sql in [
        "INSERT INTO d1 VALUES (10, 'new')",
        "UPDATE d1 SET v = 'bb' WHERE id = 2",
        "DELETE FROM d1 WHERE id = 10",
        "INSERT INTO d2 VALUES (5, NULL)",
        "ANALYZE d1",
        "VACUUM d1",
    ] {
        ok(&mut c, sql).await;
    }
    // An index created since under a lost index's name is not the constraint's: a partial one
    // holding no row does not let a duplicate through, and it must go before REINDEX builds the
    // constraint's own.
    ok(&mut c, "CREATE INDEX d2_u ON d2 (w) WHERE w > 100").await;
    refused(&mut c, "INSERT INTO d2 VALUES (9, 10)", "23505").await;
    refused(&mut c, "REINDEX TABLE d2", "42P07").await;
    ok(&mut c, "DROP INDEX d2_u").await;
    // REINDEX builds each lost index again, named by its table, its constraint or the database.
    for sql in [
        "REINDEX TABLE d1",
        "REINDEX TABLE d2",
        "REINDEX INDEX d8_pkey",
        "REINDEX TABLE d4",
        "REINDEX TABLE d6c",
    ] {
        ok(&mut c, sql).await;
    }
    for name in ["d1_pkey", "d2_u", "d4_pkey", "d6c_fkey1", "d8_pkey"] {
        assert_eq!(indexes_named(&mut c, name).await, "1", "{name}");
    }
    assert_eq!(indexes_named(&mut c, "d8_u_key").await, "0");
    for (sql, code) in [
        ("INSERT INTO d1 VALUES (1, 'x')", "23505"),
        ("INSERT INTO d1c VALUES (99)", "23503"),
        ("INSERT INTO d2 VALUES (9, 10)", "23505"),
        ("INSERT INTO d4c VALUES (1)", "23503"),
        ("INSERT INTO d6c VALUES (5)", "23503"),
        ("INSERT INTO d8 VALUES (1, 3)", "23505"),
        ("INSERT INTO d8 VALUES (3, 1)", "23505"),
        // The rebuilt index is the constraint's own: it is refused alone too.
        ("DROP INDEX d1_pkey", REQUIRED),
    ] {
        refused(&mut c, sql, code).await;
    }
    // Every statement that drops a constraint without its index works.
    for sql in [
        "ALTER TABLE d8 DROP CONSTRAINT d8_u_key",
        "INSERT INTO d8 VALUES (3, 1)",
        "ALTER TABLE d3 DROP COLUMN b",
        "INSERT INTO d3 VALUES (1)",
        "ALTER TABLE d7 DROP CONSTRAINT d7_excl",
        "DROP SCHEMA app CASCADE",
    ] {
        ok(&mut c, sql).await;
    }
    drop(c);
    close(engine).await;
    holds_after_a_restart(&wal).await;
}

/// After a restart, the rebuilt indexes are there, the keys hold, and every damaged table drops.
async fn holds_after_a_restart(wal: &Path) {
    let engine = engine_at(wal);
    let mut c = open(&engine, ROOT).await;
    for name in ["d1_pkey", "d2_u", "d4_pkey", "d6c_fkey1", "d8_pkey"] {
        assert_eq!(indexes_named(&mut c, name).await, "1", "{name}");
    }
    refused(&mut c, "INSERT INTO d1 VALUES (1, 'x')", "23505").await;
    assert_eq!(
        one(&mut c, "SELECT count(*) FROM d3 WHERE a = 1").await,
        "3"
    );
    for sql in [
        "DROP TABLE d1c",
        "DROP TABLE d1",
        "DROP TABLE d2",
        "DROP TABLE d3",
        "DROP TABLE d4c",
        "DROP TABLE d4",
        "DROP TABLE d6c",
        "DROP TABLE d6",
        "DROP TABLE d7",
        "DROP TABLE d8",
        // The names are free again.
        "CREATE TABLE d1 (id INT PRIMARY KEY)",
        "CREATE SCHEMA app",
        "CREATE TABLE app.d5 (id INT PRIMARY KEY)",
    ] {
        ok(&mut c, sql).await;
    }
    assert_eq!(
        one(
            &mut c,
            "SELECT count(*) FROM information_schema.table_constraints \
             WHERE table_name LIKE 'd_%' AND table_name <> 'd1' AND table_name <> 'd5'"
        )
        .await,
        "0"
    );
}

/// A copy of the fixture `constraint_index_namesakes.wal`.
fn namesakes_log(dir: &Path) -> std::path::PathBuf {
    fixture_log(dir, "constraint_index_namesakes.wal")
}

/// A copy of the fixture directory `constraint_index_reused` (log, checkpoint image and its pages)
/// as a fresh data directory under `dir`; the path of its log.
fn reused_dir(dir: &Path) -> std::path::PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/constraint_index_reused");
    let pages = dir.join("btree.wal.pages");
    std::fs::create_dir_all(&pages).expect("pages directory");
    for name in ["btree.wal", "btree.wal.ckpt"] {
        std::fs::copy(from.join(name), dir.join(name)).expect("copy the fixture");
    }
    for entry in std::fs::read_dir(from.join("btree.wal.pages")).expect("fixture pages") {
        let entry = entry.expect("fixture page segment");
        std::fs::copy(entry.path(), pages.join(entry.file_name())).expect("copy a segment");
    }
    dir.join("btree.wal")
}

/// The SQLSTATE and message `sql` is refused with.
async fn refusal(conn: &mut Conn, sql: &str) -> (String, String) {
    wire_session::send(
        conn,
        nusadb_wire::FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut refused = None;
    loop {
        match wire_session::next(conn).await {
            nusadb_wire::BackendMessage::Error { code, message } => refused = Some((code, message)),
            nusadb_wire::BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.unwrap_or_else(|| panic!("`{sql}` should be refused"))
}

/// How many rows of `table` hold `key` in `column`.
async fn holders(conn: &mut Conn, table: &str, column: &str, key: i64) -> String {
    one(
        conn,
        &format!("SELECT count(*) FROM {table} WHERE {column} = {key}"),
    )
    .await
}

/// A key constraint without an index of its own whose table already holds a key twice: a write
/// checks only the keys it writes, so a new key goes in and a key some row holds is refused.
#[tokio::test]
async fn a_key_held_twice_does_not_stop_writes_of_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let wal = namesakes_log(dir.path());
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    assert_eq!(holders(&mut c, "k1", "id", 1).await, "2");
    assert_eq!(holders(&mut c, "k2", "id", 1).await, "2");
    // A write that rewrites a row whose key another row holds too writes a key another row holds.
    for sql in [
        "UPDATE k1 SET id = id WHERE id = 1 AND v = 'dup'",
        "INSERT INTO k1 VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET v = 'u'",
    ] {
        refused(&mut c, sql, "23505").await;
    }
    for sql in [
        "INSERT INTO k1 VALUES (500, 'n')",
        "INSERT INTO k1 VALUES (50, 'n'), (51, 'n')",
        "UPDATE k1 SET id = 3 WHERE id = 2",
        "UPDATE k1 SET id = 900 WHERE id = 9999",
        "UPDATE k1 SET v = 'z' WHERE id = 1",
        "INSERT INTO k1 VALUES (1, 'n') ON CONFLICT DO NOTHING",
        "INSERT INTO k1 VALUES (600, 'n') ON CONFLICT DO NOTHING",
        "INSERT INTO k1 VALUES (3, 'n') ON CONFLICT (id) DO UPDATE SET v = 'u'",
        "INSERT INTO k1 VALUES (601, 'n') ON CONFLICT (id) DO UPDATE SET v = 'u'",
        "INSERT INTO k1 SELECT g, 'g' FROM generate_series(1000, 1004) g",
        "MERGE INTO k1 USING (VALUES (3, 'm'), (700, 'm')) s(id, v) ON k1.id = s.id \
         WHEN MATCHED THEN UPDATE SET v = s.v WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.v)",
        "MERGE INTO k1 USING (VALUES (51)) s(id) ON k1.id = s.id \
         WHEN MATCHED THEN UPDATE SET id = 52",
        "INSERT INTO k1 VALUES (52, 'n') ON CONFLICT (id) DO UPDATE SET id = 53",
        "INSERT INTO k2 VALUES (8)",
        "INSERT INTO k2 VALUES (3)",
        "UPDATE k2 SET id = 4 WHERE id = 3",
    ] {
        ok(&mut c, sql).await;
    }
    for sql in [
        "INSERT INTO k1 VALUES (1, 'x')",
        "INSERT INTO k1 VALUES (200, 'x')",
        "INSERT INTO k1 VALUES (70, 'a'), (70, 'b')",
        "INSERT INTO k1 VALUES (71, 'a'), (1, 'b')",
        "UPDATE k1 SET id = 1 WHERE id = 3",
        "UPDATE k1 SET id = 72 WHERE id = 1",
        "INSERT INTO k1 SELECT 1, 'g'",
        "MERGE INTO k1 USING (VALUES (3)) s(id) ON k1.id = s.id \
         WHEN MATCHED THEN UPDATE SET id = 200",
        "INSERT INTO k2 VALUES (1)",
        "INSERT INTO k2 VALUES (2)",
        "INSERT INTO k2 VALUES (9), (9)",
    ] {
        refused(&mut c, sql, "23505").await;
    }
    assert_eq!(one(&mut c, "SELECT count(*) FROM k1").await, "15");
    assert_eq!(holders(&mut c, "k1", "id", 1).await, "2");
    assert_eq!(holders(&mut c, "k1", "id", 3).await, "1");
    assert_eq!(holders(&mut c, "k1", "id", 53).await, "1");
    assert_eq!(one(&mut c, "SELECT v FROM k1 WHERE id = 3").await, "m");
    assert_eq!(one(&mut c, "SELECT count(*) FROM k2").await, "5");
    // The commit of a deferred key, a key across the partitions of a table and a key a cascade
    // writes are each checked against the rows, not against the index under the constraint's name.
    ok(&mut c, "BEGIN").await;
    ok(&mut c, "INSERT INTO k3 VALUES (2)").await;
    refused(&mut c, "COMMIT", "23505").await;
    ok(&mut c, "BEGIN").await;
    ok(&mut c, "INSERT INTO k3 VALUES (3)").await;
    ok(&mut c, "COMMIT").await;
    assert_eq!(holders(&mut c, "k3", "id", 2).await, "1");
    assert_eq!(holders(&mut c, "k3", "id", 3).await, "1");
    refused(&mut c, "INSERT INTO k4 VALUES (9, 2, 7)", "23505").await;
    ok(&mut c, "INSERT INTO k4 VALUES (10, 2, 11)").await;
    assert_eq!(holders(&mut c, "k4", "u", 7).await, "1");
    refused(&mut c, "UPDATE k5 SET a = 2 WHERE a = 1", "23505").await;
    ok(&mut c, "UPDATE k5 SET a = 3 WHERE a = 1").await;
    assert_eq!(holders(&mut c, "k5c", "a", 2).await, "1");
    assert_eq!(holders(&mut c, "k5c", "a", 3).await, "1");
    // With the index under its name dropped, the key is checked the same way.
    ok(&mut c, "DROP INDEX k1_pkey").await;
    ok(&mut c, "INSERT INTO k1 VALUES (5000, 'n')").await;
    refused(&mut c, "INSERT INTO k1 VALUES (1, 'n')", "23505").await;
}

/// `REINDEX` builds a lost index only once the name is free and no key is held twice; the
/// duplicate is found with a query and removed, and the key is then checked through the index.
#[tokio::test]
async fn a_key_held_twice_is_rebuilt_once_the_duplicate_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let wal = namesakes_log(dir.path());
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    // Emptying the table and renaming a key column declare the key again too.
    for sql in [
        "REINDEX TABLE k1",
        "TRUNCATE k1",
        "ALTER TABLE k1 RENAME COLUMN id TO key",
    ] {
        refused(&mut c, sql, "42P07").await;
    }
    ok(&mut c, "DROP INDEX k1_pkey").await;
    for sql in ["REINDEX TABLE k1", "ALTER TABLE k1 RENAME COLUMN id TO key"] {
        refused(&mut c, sql, "23505").await;
    }
    assert_eq!(indexes_named(&mut c, "k1_pkey").await, "0");
    assert_eq!(
        one(&mut c, "SELECT id FROM k1 GROUP BY id HAVING count(*) > 1").await,
        "1"
    );
    ok(&mut c, "DELETE FROM k1 WHERE id = 1 AND v = 'dup'").await;
    ok(&mut c, "REINDEX TABLE k1").await;
    assert_eq!(indexes_named(&mut c, "k1_pkey").await, "1");
    refused(&mut c, "INSERT INTO k1 VALUES (1, 'x')", "23505").await;
    ok(&mut c, "INSERT INTO k1 VALUES (5, 'x')").await;
    refused(&mut c, "DROP INDEX k1_pkey", REQUIRED).await;
}

/// A key unique across the partitions of a table is built again only once no key is held in two
/// partitions: `REINDEX` refuses with `23505` naming the partitioned table's constraint and
/// changes nothing, and succeeds once the duplicate is gone.
#[tokio::test]
async fn a_key_held_in_two_partitions_is_rebuilt_once_the_duplicate_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let wal = namesakes_log(dir.path());
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    ok(&mut c, "DROP INDEX k4a_u").await;
    let (code, message) = refusal(&mut c, "REINDEX TABLE k4").await;
    assert_eq!(code, "23505", "{message}");
    assert!(
        message.contains("constraint \"k4_u\"") && message.contains("(u)=(5)"),
        "{message}"
    );
    for name in ["k4_u", "k4a_u"] {
        assert_eq!(indexes_named(&mut c, name).await, "0", "{name}");
    }
    assert_eq!(
        one(&mut c, "SELECT u FROM k4 GROUP BY u HAVING count(*) > 1").await,
        "5"
    );
    ok(&mut c, "DELETE FROM k4 WHERE k = 2 AND u = 5").await;
    ok(&mut c, "REINDEX TABLE k4").await;
    for name in ["k4_u", "k4a_u"] {
        assert_eq!(indexes_named(&mut c, name).await, "1", "{name}");
    }
    refused(&mut c, "INSERT INTO k4 VALUES (20, 2, 7)", "23505").await;
    refused(&mut c, "INSERT INTO k4 VALUES (21, 2, 5)", "23505").await;
    ok(&mut c, "INSERT INTO k4 VALUES (22, 2, 8)").await;
    refused(&mut c, "DROP INDEX k4a_u", REQUIRED).await;
}

/// Rebuilding a key rebuilds the foreign keys that reference it, each under its own name: while an
/// index created since holds the name of such a foreign key whose index is gone, `REINDEX` of the
/// key's table fails with `42P07` naming that foreign key and changes nothing; once the index is
/// dropped it succeeds and the foreign key is checked again.
#[tokio::test]
async fn a_key_is_not_rebuilt_while_another_index_holds_a_referencing_keys_name() {
    let dir = tempfile::tempdir().unwrap();
    let wal = fixture_log(dir.path(), "constraint_index_fk_namesake.wal");
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    ok(&mut c, "CREATE INDEX ch_fk ON ch (id)").await;
    let (code, message) = refusal(&mut c, "REINDEX TABLE p").await;
    assert_eq!(code, "42P07", "{message}");
    assert!(
        message.contains("constraint \"ch_fk\"") && message.contains("table \"ch\""),
        "{message}"
    );
    assert_eq!(indexes_named(&mut c, "p_pkey").await, "0");
    assert_eq!(indexes_named(&mut c, "ch_fk").await, "1");
    ok(&mut c, "DROP INDEX ch_fk").await;
    ok(&mut c, "REINDEX TABLE p").await;
    assert_eq!(indexes_named(&mut c, "p_pkey").await, "1");
    refused(&mut c, "INSERT INTO ch VALUES (2, 9)", "23503").await;
    refused(&mut c, "DROP INDEX ch_fk", REQUIRED).await;
}

/// After a checkpoint and a restart, the indexes created next take new ids, never the id of an
/// index a constraint lost: dropping or emptying a damaged table, dropping its constraint and
/// `REINDEX` leave them in place, they keep checking their keys, and each goes on its own.
#[tokio::test]
async fn indexes_created_after_a_restart_stay_with_their_own_tables() {
    let dir = tempfile::tempdir().unwrap();
    let wal = fixture_log(dir.path(), "constraint_index_ids.wal");
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    ok(&mut c, "CHECKPOINT").await;
    drop(c);
    close(engine).await;
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    for sql in [
        "CREATE INDEX o_v ON other (v)",
        "CREATE TABLE newt (id INT PRIMARY KEY)",
        "CREATE UNIQUE INDEX o_u ON other (u)",
        "INSERT INTO newt VALUES (1)",
        // The damaged tables: a constraint dropped, a table emptied and dropped, and the lost
        // foreign key index built again.
        "ALTER TABLE y DROP CONSTRAINT y_u",
        "TRUNCATE z",
        "REINDEX DATABASE d",
        "DROP TABLE z",
    ] {
        ok(&mut c, sql).await;
    }
    for name in ["o_v", "o_u", "newt_pkey", "ch_fk"] {
        assert_eq!(indexes_named(&mut c, name).await, "1", "{name}");
    }
    for (sql, code) in [
        ("INSERT INTO other VALUES (3, 1, 3)", "23505"),
        ("INSERT INTO newt VALUES (1)", "23505"),
        ("INSERT INTO ch VALUES (2, 9)", "23503"),
        ("DROP INDEX ch_fk", REQUIRED),
        ("DROP INDEX newt_pkey", REQUIRED),
    ] {
        refused(&mut c, sql, code).await;
    }
    for sql in [
        "DROP INDEX o_v",
        "DROP TABLE newt",
        "DROP TABLE ch",
        "DROP INDEX o_u",
        "DROP TABLE other",
        "DROP TABLE y",
        "DROP TABLE p",
    ] {
        ok(&mut c, sql).await;
    }
}

/// A directory where an earlier release gave the id of a lost key index to an index created since:
/// a partial index under the key's name is not the key's (the key is checked against the rows, the
/// index can be dropped and `REINDEX` then builds the key's own), and an index of another table
/// that took such an id stays with that table when the damaged table goes.
#[tokio::test]
async fn an_index_that_took_a_lost_id_before_the_upgrade_is_not_the_constraints() {
    let dir = tempfile::tempdir().unwrap();
    let wal = reused_dir(dir.path());
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    assert_eq!(holders(&mut c, "a", "id", 1).await, "2");
    for sql in [
        "INSERT INTO a VALUES (2, 'x')",
        "INSERT INTO a VALUES (1, 'x')",
    ] {
        refused(&mut c, sql, "23505").await;
    }
    ok(&mut c, "INSERT INTO a VALUES (500, 'n')").await;
    refused(&mut c, "REINDEX TABLE a", "42P07").await;
    ok(&mut c, "DROP INDEX a_pkey").await;
    refused(&mut c, "REINDEX TABLE a", "23505").await;
    ok(&mut c, "DELETE FROM a WHERE id = 1 AND v = 'dup'").await;
    ok(&mut c, "REINDEX TABLE a").await;
    assert_eq!(
        one(
            &mut c,
            "SELECT non_unique FROM information_schema.statistics WHERE index_name = 'a_pkey'"
        )
        .await,
        "0"
    );
    refused(&mut c, "INSERT INTO a VALUES (1, 'y')", "23505").await;
    refused(&mut c, "DROP INDEX a_pkey", REQUIRED).await;
    // `keep1_u` took the id of `b_pkey`'s index, and `newt_pkey` that of `c_pkey`'s.
    ok(&mut c, "DROP TABLE b").await;
    assert_eq!(indexes_named(&mut c, "keep1_u").await, "1");
    refused(&mut c, "INSERT INTO keep1 VALUES (3, 1, 3)", "23505").await;
    ok(&mut c, "REINDEX TABLE c").await;
    refused(&mut c, "INSERT INTO c VALUES (1)", "23505").await;
    refused(&mut c, "INSERT INTO newt VALUES (1)", "23505").await;
    for sql in ["DROP INDEX keep1_u", "DROP TABLE newt", "DROP TABLE c"] {
        ok(&mut c, sql).await;
    }
    drop(c);
    close(engine).await;
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    refused(&mut c, "INSERT INTO a VALUES (2, 'y')", "23505").await;
    refused(&mut c, "DROP INDEX a_pkey", REQUIRED).await;
    for sql in ["DROP TABLE a", "DROP TABLE keep1"] {
        ok(&mut c, sql).await;
    }
}
