//! Privileges on sequences.
//!
//! `nextval` needs `USAGE` or `UPDATE`, `currval` needs `SELECT` or `USAGE`, `setval` needs `UPDATE`.
//! A `SERIAL` column draws with the inserting role's privileges, an identity column does not need
//! any. A sequence created before sequences recorded owners stays open until `PUBLIC` loses it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{DENIED, Db, ok, one, open, refused, run};

async fn sequence(db: &mut Db) {
    ok(&mut db.owner, "CREATE SEQUENCE s").await;
    ok(&mut db.owner, "SELECT nextval('s')").await;
}

#[tokio::test]
async fn a_role_with_nothing_may_do_nothing_with_a_sequence() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    for sql in [
        "SELECT nextval('s')",
        "SELECT currval('s')",
        "SELECT setval('s', 10)",
    ] {
        refused(&mut db.alice, sql, DENIED).await;
    }
    assert_eq!(one(&mut db.owner, "SELECT nextval('s')").await, "2");
}

#[tokio::test]
async fn each_function_takes_its_own_privileges() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    // (privilege, nextval, currval, setval), as the reference answers.
    for (privilege, draw, read, set) in [
        ("USAGE", true, true, false),
        ("SELECT", false, true, false),
        ("UPDATE", true, false, true),
    ] {
        ok(
            &mut db.owner,
            &format!("GRANT {privilege} ON SEQUENCE s TO alice"),
        )
        .await;
        for (allowed, sql) in [
            (draw, "SELECT nextval('s')"),
            (read, "SELECT currval('s')"),
            (set, "SELECT setval('s', 100)"),
        ] {
            if allowed {
                ok(&mut db.alice, sql).await;
            } else {
                refused(&mut db.alice, sql, DENIED).await;
            }
        }
        ok(
            &mut db.owner,
            &format!("REVOKE {privilege} ON SEQUENCE s FROM alice"),
        )
        .await;
    }
    refused(&mut db.alice, "SELECT nextval('s')", DENIED).await;
}

#[tokio::test]
async fn a_grant_reaches_a_member_and_public() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    ok(&mut db.root, "CREATE ROLE staff").await;
    ok(&mut db.root, "GRANT staff TO alice").await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO staff").await;
    let mut alice = open(&db.engine, "alice").await;
    ok(&mut alice, "SELECT nextval('s')").await;
    ok(&mut db.owner, "REVOKE USAGE ON SEQUENCE s FROM staff").await;
    refused(&mut alice, "SELECT nextval('s')", DENIED).await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO PUBLIC").await;
    ok(&mut alice, "SELECT nextval('s')").await;
    ok(&mut db.owner, "REVOKE USAGE ON SEQUENCE s FROM PUBLIC").await;
    refused(&mut alice, "SELECT nextval('s')", DENIED).await;
}

#[tokio::test]
async fn a_revoke_bites_the_next_statement_of_a_session() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO alice").await;
    ok(&mut db.alice, "SELECT nextval('s')").await;
    ok(&mut db.owner, "REVOKE USAGE ON SEQUENCE s FROM alice").await;
    refused(&mut db.alice, "SELECT nextval('s')", DENIED).await;
    ok(&mut db.alice, "BEGIN").await;
    refused(&mut db.alice, "SELECT nextval('s')", DENIED).await;
    ok(&mut db.alice, "ROLLBACK").await;
}

#[tokio::test]
async fn a_revoke_bites_the_next_statement_of_a_transaction_block() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO alice").await;
    ok(&mut db.alice, "BEGIN").await;
    ok(&mut db.alice, "SELECT nextval('s')").await;
    ok(&mut db.owner, "REVOKE USAGE ON SEQUENCE s FROM alice").await;
    refused(&mut db.alice, "SELECT nextval('s')", DENIED).await;
    ok(&mut db.alice, "ROLLBACK").await;
}

#[tokio::test]
async fn one_statement_checks_each_use_of_a_sequence_on_its_own() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO alice").await;
    refused(&mut db.alice, "SELECT nextval('s'), setval('s', 5)", DENIED).await;
    ok(&mut db.owner, "REVOKE USAGE ON SEQUENCE s FROM alice").await;
    ok(&mut db.owner, "GRANT UPDATE ON SEQUENCE s TO alice").await;
    refused(&mut db.alice, "SELECT nextval('s'), currval('s')", DENIED).await;
    assert_eq!(
        one(&mut db.alice, "SELECT setval('s', 40) + nextval('s')").await,
        "81"
    );
}

#[tokio::test]
async fn a_statement_drawing_per_row_is_checked_like_one_drawing_once() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    ok(&mut db.owner, "CREATE TABLE t (id INT)").await;
    ok(&mut db.owner, "GRANT INSERT ON t TO alice").await;
    let per_row = "INSERT INTO t VALUES (nextval('s')), (nextval('s')), (nextval('s'))";
    refused(&mut db.alice, per_row, DENIED).await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO alice").await;
    ok(&mut db.alice, per_row).await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM t").await, "3");
}

#[tokio::test]
async fn a_serial_column_draws_with_the_inserting_roles_privileges() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id SERIAL, v TEXT)").await;
    ok(&mut db.owner, "GRANT SELECT, INSERT ON t TO alice").await;
    ok(&mut db.owner, "INSERT INTO t (v) VALUES ('owner')").await;
    refused(&mut db.alice, "INSERT INTO t (v) VALUES ('a')", DENIED).await;
    // An explicit value draws nothing.
    ok(&mut db.alice, "INSERT INTO t (id, v) VALUES (100, 'b')").await;
    // Neither SELECT on the sequence.
    ok(&mut db.owner, "GRANT SELECT ON SEQUENCE t_id_seq TO alice").await;
    refused(&mut db.alice, "INSERT INTO t (v) VALUES ('c')", DENIED).await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE t_id_seq TO alice").await;
    ok(&mut db.alice, "INSERT INTO t (v) VALUES ('d')").await;
    ok(
        &mut db.owner,
        "REVOKE USAGE ON SEQUENCE t_id_seq FROM alice",
    )
    .await;
    ok(&mut db.owner, "GRANT UPDATE ON SEQUENCE t_id_seq TO alice").await;
    ok(&mut db.alice, "INSERT INTO t (v) VALUES ('e')").await;
}

#[tokio::test]
async fn an_identity_column_needs_no_privilege_on_its_sequence() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE d (id INT GENERATED BY DEFAULT AS IDENTITY, v TEXT)",
        "CREATE TABLE a (id INT GENERATED ALWAYS AS IDENTITY, v TEXT)",
        "GRANT SELECT, INSERT ON d TO alice",
        "GRANT SELECT, INSERT ON a TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    assert_eq!(
        one(&mut db.alice, "INSERT INTO d (v) VALUES ('x') RETURNING id").await,
        "1"
    );
    assert_eq!(
        one(&mut db.alice, "INSERT INTO a (v) VALUES ('x') RETURNING id").await,
        "1"
    );
    // The sequence itself stays closed.
    refused(&mut db.alice, "SELECT nextval('d_id_seq')", DENIED).await;
    refused(&mut db.alice, "SELECT setval('a_id_seq', 5)", DENIED).await;
}

#[tokio::test]
async fn a_copy_of_an_identity_column_takes_a_sequence_of_its_own() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE src (id INT GENERATED BY DEFAULT AS IDENTITY, v TEXT)",
        "INSERT INTO src (v) VALUES ('a')",
        "GRANT SELECT ON src TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    // An identity is not a default: INCLUDING DEFAULTS leaves the copy with none.
    ok(
        &mut db.alice,
        "CREATE TABLE plain (LIKE src INCLUDING DEFAULTS)",
    )
    .await;
    refused(&mut db.alice, "INSERT INTO plain (v) VALUES ('x')", "23502").await;
    for like in ["INCLUDING ALL", "INCLUDING IDENTITY"] {
        ok(
            &mut db.alice,
            &format!("CREATE TABLE mine (LIKE src {like})"),
        )
        .await;
        for expected in ["1", "2"] {
            assert_eq!(
                one(
                    &mut db.alice,
                    "INSERT INTO mine (v) VALUES ('x') RETURNING id"
                )
                .await,
                expected
            );
        }
        ok(&mut db.alice, "DROP TABLE mine").await;
    }
    assert_eq!(
        one(
            &mut db.owner,
            "INSERT INTO src (v) VALUES ('b') RETURNING id"
        )
        .await,
        "2"
    );
}

#[tokio::test]
async fn a_by_default_identity_column_is_stored_as_every_release_reads_it() {
    let mut db = Db::new().await;
    ok(
        &mut db.owner,
        "CREATE TABLE d (id INT GENERATED BY DEFAULT AS IDENTITY, v TEXT)",
    )
    .await;
    ok(&mut db.owner, "CREATE TABLE s (id SERIAL, v TEXT)").await;
    let stored = ok(
        &mut db.root,
        "SELECT default_sql FROM nusadb_column_defaults WHERE \"table\" IN ('d', 's') ORDER BY \"table\"",
    )
    .await;
    assert_eq!(
        stored,
        vec![
            vec![Some("\u{0}serial:d_id_seq".to_owned())],
            vec![Some("\u{0}serial:s_id_seq".to_owned())],
        ]
    );
}

#[tokio::test]
async fn truncate_restart_identity_needs_the_sequences_owner() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id SERIAL, v TEXT)").await;
    ok(&mut db.owner, "INSERT INTO t (v) VALUES ('x')").await;
    ok(&mut db.owner, "GRANT TRUNCATE ON t TO alice").await;
    refused(&mut db.alice, "TRUNCATE t RESTART IDENTITY", DENIED).await;
    ok(&mut db.alice, "TRUNCATE t").await;
    ok(&mut db.owner, "TRUNCATE t RESTART IDENTITY").await;
}

#[tokio::test]
async fn altering_a_sequence_stays_with_its_owner_whatever_is_granted() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    ok(
        &mut db.owner,
        "GRANT USAGE, SELECT, UPDATE ON SEQUENCE s TO alice",
    )
    .await;
    refused(&mut db.alice, "ALTER SEQUENCE s RESTART", DENIED).await;
    refused(&mut db.alice, "DROP SEQUENCE s", DENIED).await;
    ok(&mut db.owner, "ALTER SEQUENCE s RESTART").await;
}

#[tokio::test]
async fn a_holder_cannot_pass_a_grant_on() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO alice").await;
    refused(&mut db.alice, "GRANT USAGE ON SEQUENCE s TO alice", DENIED).await;
    ok(
        &mut db.owner,
        "GRANT USAGE ON SEQUENCE s TO alice WITH GRANT OPTION",
    )
    .await;
    ok(&mut db.alice, "GRANT USAGE ON SEQUENCE s TO alice").await;
}

#[tokio::test]
async fn a_grant_names_the_sequence_the_session_reaches() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA app TO owner").await;
    ok(&mut db.owner, "CREATE SEQUENCE app.s").await;
    ok(&mut db.owner, "SET search_path = app").await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO alice").await;
    ok(&mut db.alice, "SELECT nextval('app.s')").await;
    ok(&mut db.owner, "RESET search_path").await;
    ok(&mut db.owner, "GRANT SELECT ON SEQUENCE app.s TO alice").await;
    ok(&mut db.alice, "SELECT currval('app.s')").await;
    refused(
        &mut db.root,
        "GRANT USAGE ON SEQUENCE nothing TO alice",
        "42P01",
    )
    .await;
}

#[tokio::test]
async fn all_sequences_in_a_schema_reaches_each_of_them() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA app TO owner").await;
    for sql in [
        "CREATE SEQUENCE s",
        "CREATE SEQUENCE app.s",
        "CREATE TABLE app.t (id SERIAL)",
    ] {
        ok(&mut db.owner, sql).await;
    }
    ok(
        &mut db.owner,
        "GRANT USAGE ON ALL SEQUENCES IN SCHEMA app TO alice",
    )
    .await;
    ok(&mut db.alice, "SELECT nextval('app.s')").await;
    ok(&mut db.alice, "SELECT nextval('app.t_id_seq')").await;
    refused(&mut db.alice, "SELECT nextval('s')", DENIED).await;
    ok(
        &mut db.owner,
        "REVOKE USAGE ON ALL SEQUENCES IN SCHEMA app FROM alice",
    )
    .await;
    refused(&mut db.alice, "SELECT nextval('app.s')", DENIED).await;
}

#[tokio::test]
async fn information_schema_lists_a_sequence_to_who_holds_a_privilege_on_it() {
    let mut db = Db::new().await;
    sequence(&mut db).await;
    let listed = "SELECT count(*) FROM information_schema.sequences";
    assert_eq!(one(&mut db.alice, listed).await, "0");
    assert_eq!(one(&mut db.owner, listed).await, "1");
    ok(&mut db.owner, "GRANT SELECT ON SEQUENCE s TO alice").await;
    assert_eq!(one(&mut db.alice, listed).await, "1");
}

/// Take the owner row off sequence `name`, the state a sequence of an earlier release is in.
async fn as_if_from_an_earlier_release(db: &mut Db, name: &str) {
    ok(
        &mut db.root,
        &format!("DELETE FROM nusadb_owners WHERE object = '{name}'"),
    )
    .await;
    ok(
        &mut db.root,
        &format!("INSERT INTO nusadb_legacy_sequences VALUES ('{name}')"),
    )
    .await;
}

#[tokio::test]
async fn a_sequence_from_an_earlier_release_stays_open_until_public_loses_it() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id SERIAL, v TEXT)").await;
    ok(&mut db.owner, "GRANT INSERT ON t TO alice").await;
    as_if_from_an_earlier_release(&mut db, "t_id_seq").await;
    ok(&mut db.alice, "INSERT INTO t (v) VALUES ('a')").await;
    ok(&mut db.alice, "SELECT nextval('t_id_seq')").await;
    ok(&mut db.alice, "SELECT setval('t_id_seq', 50)").await;
    // It reads as the superuser's: nobody else may change it.
    refused(&mut db.alice, "ALTER SEQUENCE t_id_seq RESTART", DENIED).await;
    refused(&mut db.owner, "ALTER SEQUENCE t_id_seq RESTART", DENIED).await;
    refused(
        &mut db.owner,
        "REVOKE USAGE ON SEQUENCE t_id_seq FROM PUBLIC",
        DENIED,
    )
    .await;
    // TRUNCATE ... RESTART IDENTITY by the table's owner keeps working on it.
    ok(&mut db.owner, "TRUNCATE t RESTART IDENTITY").await;
    for privilege in ["USAGE", "SELECT", "UPDATE"] {
        ok(
            &mut db.root,
            &format!("REVOKE {privilege} ON SEQUENCE t_id_seq FROM PUBLIC"),
        )
        .await;
    }
    refused(&mut db.alice, "SELECT nextval('t_id_seq')", DENIED).await;
    refused(&mut db.alice, "INSERT INTO t (v) VALUES ('b')", DENIED).await;
    ok(&mut db.root, "GRANT USAGE ON SEQUENCE t_id_seq TO PUBLIC").await;
    ok(&mut db.alice, "SELECT nextval('t_id_seq')").await;
    assert!(
        run(&mut db.alice, "SELECT setval('t_id_seq', 5)")
            .await
            .is_err()
    );
}

/// An engine as an earlier release leaves it: a sequence with no owner, and a user index holding the
/// name the record of such sequences gives its own index.
fn earlier_release_engine() -> std::sync::Arc<dyn nusadb_core::StorageEngine> {
    use nusadb_core::StorageEngine as _;
    use nusadb_core::engine::{ColumnDef, ColumnType, IndexDef, IndexKind, TableDef};

    let engine = nusadb_btree::BtreeEngine::new();
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    let table = engine
        .create_table(
            txn,
            &TableDef {
                schema: "public".to_owned(),
                name: "bt".to_owned(),
                columns: vec![ColumnDef {
                    name: "a".to_owned(),
                    ty: ColumnType::Int,
                    nullable: true,
                }],
            },
        )
        .unwrap();
    engine
        .create_index(
            txn,
            &IndexDef {
                name: "nusadb_legacy_sequences_name".to_owned(),
                table,
                columns: vec!["a".to_owned()],
                key_exprs: Vec::new(),
                predicate: None,
                include: Vec::new(),
                kind: IndexKind::BTree,
                unique: false,
            },
        )
        .unwrap();
    engine.create_sequence(txn, &unowned("old")).unwrap();
    engine.commit(txn).unwrap();
    // What the server does when it opens the database, before any session: a failure is logged,
    // and the database opens all the same.
    let existing = engine.sequence_names().unwrap();
    let _ = nusadb_sql::note_legacy_sequences_among(&engine, &existing);
    std::sync::Arc::new(engine)
}

/// A sequence created through the engine alone, with no owner row.
fn unowned(name: &str) -> nusadb_core::engine::SequenceDef {
    nusadb_core::engine::SequenceDef {
        name: name.to_owned(),
        start: 1,
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        cycle: false,
    }
}

/// The record of an earlier release's sequences is taken even when an index of that release holds
/// the name its index would take, and a sequence with no owner that the record does not hold stays
/// with superusers.
#[tokio::test]
async fn the_record_of_earlier_sequences_is_taken_when_its_index_name_is_held() {
    let engine = earlier_release_engine();
    let mut root = open(&engine, wire_session::ROOT).await;
    ok(&mut root, "CREATE ROLE alice LOGIN").await;
    let mut alice = open(&engine, "alice").await;
    assert_eq!(one(&mut alice, "SELECT nextval('old')").await, "1");
    // A sequence left with no owner after the record (as a crash during its create leaves it).
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    engine.create_sequence(txn, &unowned("orphan")).unwrap();
    engine.commit(txn).unwrap();
    for sql in [
        "SELECT nextval('orphan')",
        "SELECT setval('orphan', 9)",
        "SELECT currval('orphan')",
    ] {
        refused(&mut alice, sql, DENIED).await;
    }
    assert_eq!(one(&mut root, "SELECT nextval('orphan')").await, "1");
    assert_eq!(one(&mut alice, "SELECT nextval('old')").await, "2");
    assert_eq!(
        one(
            &mut root,
            "SELECT count(*) FROM nusadb_legacy_sequences WHERE name = 'old'"
        )
        .await,
        "1"
    );
}

/// Index names of the system catalogs' namespace are a superuser's, like relation names.
#[tokio::test]
async fn a_system_catalog_index_name_is_reserved() {
    let mut db = Db::new().await;
    ok(&mut db.alice, "CREATE TABLE mine (a INT, b INT)").await;
    for sql in [
        "CREATE INDEX nusadb_legacy_sequences_name ON mine (a)",
        "CREATE UNIQUE INDEX IF NOT EXISTS nusadb_x ON mine (a)",
        "CREATE TABLE t2 (a INT, CONSTRAINT nusadb_k UNIQUE (a))",
        "CREATE TABLE t3 (a INT, CONSTRAINT nusadb_k PRIMARY KEY (a))",
        "ALTER TABLE mine ADD CONSTRAINT nusadb_k UNIQUE (a)",
        "ALTER TABLE mine ADD CONSTRAINT nusadb_k PRIMARY KEY (a)",
        "ALTER TABLE mine ADD COLUMN c INT CONSTRAINT nusadb_k UNIQUE",
    ] {
        refused(&mut db.alice, sql, DENIED).await;
    }
    // A constraint without an index may take any name, and so may a superuser's index.
    ok(
        &mut db.alice,
        "ALTER TABLE mine ADD CONSTRAINT nusadb_c CHECK (a > 0)",
    )
    .await;
    ok(&mut db.alice, "CREATE INDEX mine_a ON mine (a)").await;
    ok(&mut db.root, "CREATE INDEX nusadb_root_ix ON mine (b)").await;
}

#[tokio::test]
async fn a_sequence_another_transaction_is_creating_is_closed_to_others() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "CREATE SEQUENCE unc").await;
    ok(&mut db.owner, "CREATE TABLE st (id SERIAL, a INT)").await;
    ok(
        &mut db.owner,
        "CREATE TABLE si (id INT GENERATED BY DEFAULT AS IDENTITY, a INT)",
    )
    .await;
    for sql in [
        "SELECT nextval('unc')",
        "SELECT setval('unc', 5)",
        "SELECT nextval('st_id_seq')",
        "SELECT setval('st_id_seq', 1000)",
        "SELECT nextval('si_id_seq')",
    ] {
        refused(&mut db.alice, sql, DENIED).await;
    }
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(
        one(&mut db.owner, "INSERT INTO st (a) VALUES (1) RETURNING id").await,
        "1"
    );
    assert_eq!(one(&mut db.owner, "SELECT nextval('unc')").await, "1");
    refused(&mut db.alice, "SELECT nextval('unc')", DENIED).await;
}

#[tokio::test]
async fn a_sequence_newer_than_the_snapshot_is_still_closed() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE TABLE t (a INT)").await;
    ok(&mut db.root, "GRANT SELECT ON t TO alice").await;
    ok(&mut db.alice, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    ok(&mut db.alice, "SELECT count(*) FROM t").await;
    ok(&mut db.owner, "CREATE SEQUENCE newq").await;
    ok(&mut db.owner, "SELECT nextval('newq')").await;
    refused(&mut db.alice, "SELECT setval('newq', 1000)", DENIED).await;
    ok(&mut db.alice, "ROLLBACK").await;
    // Its owner reaches it from a snapshot older than it, as from any other.
    ok(&mut db.owner, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    ok(&mut db.owner, "SELECT 1").await;
    assert_eq!(one(&mut db.owner, "SELECT nextval('newq')").await, "2");
    ok(&mut db.owner, "COMMIT").await;
}

#[tokio::test]
async fn a_grant_names_objects_that_exist() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    for conn in [&mut db.root, &mut db.alice] {
        for sql in [
            "GRANT ALL ON SEQUENCE nosuch TO owner",
            "GRANT USAGE ON SEQUENCE app.nosuch TO owner",
            "REVOKE USAGE ON SEQUENCE nosuch FROM owner",
            "GRANT SELECT ON TABLE nosuch TO owner",
            "REVOKE SELECT ON TABLE nosuch FROM owner",
        ] {
            refused(conn, sql, "42P01").await;
        }
        for sql in [
            "GRANT USAGE ON SEQUENCE nosuch.q TO owner",
            "GRANT USAGE ON ALL SEQUENCES IN SCHEMA nosuch TO owner",
            "REVOKE USAGE ON ALL SEQUENCES IN SCHEMA nosuch FROM owner",
            "GRANT SELECT ON ALL TABLES IN SCHEMA nosuch TO owner",
        ] {
            refused(conn, sql, "3F000").await;
        }
    }
}

#[tokio::test]
async fn all_sequences_in_a_schema_reaches_a_column_sequence_an_earlier_release_filed() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "CREATE TABLE app.t (id SERIAL)").await;
    // An earlier release recorded no schema for the sequence of a column.
    ok(
        &mut db.root,
        "DELETE FROM nusadb_object_schemas WHERE name = 'app.t_id_seq'",
    )
    .await;
    ok(
        &mut db.root,
        "GRANT USAGE ON ALL SEQUENCES IN SCHEMA app TO alice",
    )
    .await;
    ok(&mut db.alice, "SELECT nextval('app.t_id_seq')").await;
}

#[tokio::test]
async fn an_owner_reaches_a_sequence_created_after_its_snapshot() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE TABLE t (a INT)").await;
    ok(&mut db.root, "GRANT SELECT ON t TO owner").await;
    let mut other = open(&db.engine, "owner").await;
    ok(&mut db.owner, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    ok(&mut db.owner, "SELECT count(*) FROM t").await;
    // Another session of the same role creates it after the snapshot was taken.
    ok(&mut other, "CREATE SEQUENCE later").await;
    assert_eq!(one(&mut db.owner, "SELECT nextval('later')").await, "1");
    ok(&mut db.owner, "SELECT setval('later', 10)").await;
    ok(&mut db.owner, "COMMIT").await;
}

#[tokio::test]
async fn a_dropped_sequence_leaves_the_record_of_earlier_releases() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE SEQUENCE old").await;
    as_if_from_an_earlier_release(&mut db, "old").await;
    ok(&mut db.alice, "SELECT nextval('old')").await;
    ok(&mut db.root, "DROP SEQUENCE old").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_legacy_sequences WHERE name = 'old'"
        )
        .await,
        "0"
    );
    // A sequence created under the name later is its creator's alone, whatever the snapshot.
    ok(&mut db.root, "CREATE TABLE t (a INT)").await;
    ok(&mut db.root, "GRANT SELECT ON t TO alice").await;
    ok(&mut db.alice, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    ok(&mut db.alice, "SELECT count(*) FROM t").await;
    ok(&mut db.owner, "CREATE SEQUENCE old").await;
    refused(&mut db.alice, "SELECT nextval('old')", DENIED).await;
    ok(&mut db.alice, "ROLLBACK").await;
    refused(&mut db.alice, "SELECT nextval('old')", DENIED).await;
}

#[tokio::test]
async fn a_schema_wide_grant_replaces_the_grants_it_repeats() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE a (id SERIAL)",
        "CREATE TABLE b (id SERIAL)",
        "CREATE SEQUENCE c",
    ] {
        ok(&mut db.root, sql).await;
    }
    let count = "SELECT count(*) FROM nusadb_privileges WHERE grantee = 'alice' AND object NOT LIKE 'public.nusadb%'";
    for _ in 0..2 {
        ok(
            &mut db.root,
            "GRANT SELECT ON ALL TABLES IN SCHEMA public TO alice",
        )
        .await;
        ok(
            &mut db.root,
            "GRANT USAGE ON ALL SEQUENCES IN SCHEMA public TO alice",
        )
        .await;
        ok(&mut db.root, "GRANT SELECT ON a, a, b TO alice").await;
    }
    assert_eq!(one(&mut db.root, count).await, "5");
    // A repeat with the grant option upgrades the row in place.
    ok(
        &mut db.root,
        "GRANT USAGE ON ALL SEQUENCES IN SCHEMA public TO alice WITH GRANT OPTION",
    )
    .await;
    assert_eq!(one(&mut db.root, count).await, "5");
    ok(&mut db.alice, "GRANT USAGE ON SEQUENCE c TO owner").await;
    ok(&mut db.owner, "SELECT nextval('c')").await;
    refused(&mut db.alice, "GRANT SELECT ON a TO owner", DENIED).await;
}

/// The sequence a `SERIAL` or identity column draws from cannot be dropped on its own (`2BP01`):
/// the column would have nothing to draw from. It goes with its table.
#[tokio::test]
async fn a_sequence_a_column_draws_from_is_dropped_only_with_its_table() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    for (table, sequence) in [("p", "p_id_seq"), ("app.q", "app.q_id_seq")] {
        ok(
            &mut db.root,
            &format!("CREATE TABLE {table} (id SERIAL, a INT)"),
        )
        .await;
        refused(&mut db.root, &format!("DROP SEQUENCE {sequence}"), "2BP01").await;
        ok(&mut db.root, &format!("INSERT INTO {table} (a) VALUES (1)")).await;
        assert_eq!(
            one(&mut db.root, &format!("SELECT max(id) FROM {table}")).await,
            "1"
        );
        ok(&mut db.root, &format!("DROP TABLE {table}")).await;
        refused(&mut db.root, &format!("DROP SEQUENCE {sequence}"), "42704").await;
    }
    ok(&mut db.root, "CREATE SEQUENCE free").await;
    ok(&mut db.root, "DROP SEQUENCE free").await;
}

/// Names starting with `nusadb_` are kept for the system: only a superuser may create a sequence so
/// named, as with a table. One that exists stays usable by the roles granted it, and a create of
/// its name answers as for any other existing name.
#[tokio::test]
async fn only_a_superuser_creates_a_sequence_under_the_reserved_prefix() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SEQUENCE nusadb_s",
        "CREATE SEQUENCE \"nusadb_temp_5.s\"",
        "CREATE SEQUENCE IF NOT EXISTS nusadb_s",
    ] {
        refused(&mut db.owner, sql, DENIED).await;
    }
    ok(&mut db.owner, "CREATE SEQUENCE plain_s").await;
    ok(&mut db.root, "CREATE SEQUENCE \"nusadb_temp_5.s\"").await;
    ok(
        &mut db.root,
        "GRANT USAGE ON SEQUENCE \"nusadb_temp_5.s\" TO owner",
    )
    .await;
    assert_eq!(
        one(&mut db.owner, "SELECT nextval('\"nusadb_temp_5.s\"')").await,
        "1"
    );
    // A name that is taken answers as any other name does: `IF NOT EXISTS` skips it, a plain
    // create is told it exists. The right to create in the schema is checked first.
    ok(
        &mut db.owner,
        "CREATE SEQUENCE IF NOT EXISTS \"nusadb_temp_5.s\"",
    )
    .await;
    refused(
        &mut db.owner,
        "CREATE SEQUENCE \"nusadb_temp_5.s\"",
        "42P07",
    )
    .await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "CREATE SEQUENCE app.nusadb_q").await;
    ok(&mut db.root, "GRANT USAGE ON SCHEMA app TO owner, alice").await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA app TO owner").await;
    refused(
        &mut db.alice,
        "CREATE SEQUENCE IF NOT EXISTS app.nusadb_q",
        DENIED,
    )
    .await;
    ok(&mut db.owner, "CREATE SEQUENCE IF NOT EXISTS app.nusadb_q").await;
    refused(
        &mut db.owner,
        "CREATE SEQUENCE IF NOT EXISTS app.nusadb_r",
        DENIED,
    )
    .await;
    assert_eq!(
        one(&mut db.root, "SELECT nextval('app.nusadb_q')").await,
        "1"
    );
}

/// `currval` of a sequence that has handed out no value yet is refused as an object not in the
/// state the call needs (`55000`), not as an internal error; once `nextval` has run, it reads.
#[tokio::test]
async fn currval_before_any_nextval_is_refused_as_not_yet_defined() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SEQUENCE fresh").await;
    refused(&mut db.root, "SELECT currval('fresh')", "55000").await;
    ok(&mut db.root, "SELECT nextval('fresh')").await;
    assert_eq!(one(&mut db.root, "SELECT currval('fresh')").await, "1");
}
