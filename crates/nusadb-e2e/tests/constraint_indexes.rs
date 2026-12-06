//! The index a constraint holds, over the wire.
//!
//! A primary key, unique, foreign key or exclusion constraint's index goes only with the
//! constraint: `DROP INDEX` refuses it with `2BP01` in every spelling, and nothing a refused list
//! names is dropped. A data directory an earlier release wrote may hold a constraint whose index is
//! gone; such a table stays usable, and every statement that drops the constraint or the table
//! works.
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

/// A copy of the fixture as the log of a fresh data directory under `dir`.
fn legacy_log(dir: &Path) -> std::path::PathBuf {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/constraint_without_index.wal"),
        &wal,
    )
    .expect("copy the fixture");
    wal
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

/// A copy of the fixture `constraint_index_namesakes.wal` as the log of a fresh data directory
/// under `dir`.
fn namesakes_log(dir: &Path) -> std::path::PathBuf {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/constraint_index_namesakes.wal"),
        &wal,
    )
    .expect("copy the fixture");
    wal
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
