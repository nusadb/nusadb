//! Who may replace, change or remove an object.
//!
//! Replacing or removing an object is its owner's right, or a superuser's: no grant confers it. An
//! index and a trigger belong to the owner of their table. Replacing an object keeps its owner and
//! its grants.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{DENIED, Db, ROOT, WRONG_KIND, ok, one, open, refused, run};

#[tokio::test]
async fn or_replace_view_needs_the_owner() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id INT, secret TEXT)").await;
    ok(&mut db.owner, "INSERT INTO t VALUES (1, 'kept')").await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT id FROM t").await;
    ok(&mut db.owner, "GRANT SELECT ON t TO alice").await;
    refused(
        &mut db.alice,
        "CREATE OR REPLACE VIEW v AS SELECT id, secret FROM t",
        DENIED,
    )
    .await;
    let rows = ok(&mut db.root, "SELECT * FROM v").await;
    assert_eq!(
        rows.first().map(Vec::len),
        Some(1),
        "the view must keep its definition"
    );
    ok(
        &mut db.owner,
        "CREATE OR REPLACE VIEW v AS SELECT id, secret FROM t",
    )
    .await;
    ok(
        &mut db.alice,
        "CREATE OR REPLACE VIEW mine AS SELECT 1 AS a",
    )
    .await;
    ok(
        &mut db.alice,
        "CREATE OR REPLACE VIEW mine AS SELECT 2 AS a",
    )
    .await;
}

#[tokio::test]
async fn or_replace_never_takes_a_relation_of_another_kind() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id INT)").await;
    ok(&mut db.owner, "INSERT INTO t VALUES (1), (2)").await;
    ok(&mut db.owner, "GRANT SELECT ON t TO alice").await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT id FROM t").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
    )
    .await;
    let attempts = [
        "CREATE OR REPLACE VIEW t AS SELECT 1 AS id",
        "CREATE OR REPLACE VIEW mv AS SELECT 1 AS id",
        "CREATE OR REPLACE MATERIALIZED VIEW t AS SELECT 1 AS id",
        "CREATE OR REPLACE MATERIALIZED VIEW v AS SELECT 1 AS id",
    ];
    for sql in attempts {
        refused(&mut db.alice, sql, DENIED).await;
        refused(&mut db.owner, sql, WRONG_KIND).await;
        refused(&mut db.root, sql, WRONG_KIND).await;
    }
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM t").await, "2");
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM v").await, "2");
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM mv").await, "2");
}

#[tokio::test]
async fn or_replace_materialized_view_needs_the_owner() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id INT)").await;
    ok(&mut db.owner, "INSERT INTO t VALUES (1), (2)").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON mv TO alice").await;
    refused(
        &mut db.alice,
        "CREATE OR REPLACE MATERIALIZED VIEW mv AS SELECT 9 AS id",
        DENIED,
    )
    .await;
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM mv").await, "2");
    ok(
        &mut db.owner,
        "CREATE OR REPLACE MATERIALIZED VIEW mv AS SELECT 9 AS id",
    )
    .await;
    assert_eq!(one(&mut db.alice, "SELECT id FROM mv").await, "9");
}

#[tokio::test]
async fn or_replace_routines_need_the_owner() {
    let mut db = Db::new().await;
    ok(
        &mut db.owner,
        "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE PROCEDURE p() LANGUAGE SQL AS $$ SELECT 1 $$",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN RETURN NEW; END $$",
    )
    .await;
    refused(
        &mut db.alice,
        "CREATE OR REPLACE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 2 $$",
        DENIED,
    )
    .await;
    refused(
        &mut db.alice,
        "CREATE OR REPLACE PROCEDURE p() LANGUAGE SQL AS $$ SELECT 2 $$",
        DENIED,
    )
    .await;
    refused(
        &mut db.alice,
        "CREATE OR REPLACE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN RETURN NULL; END $$",
        DENIED,
    )
    .await;
    assert_eq!(one(&mut db.alice, "SELECT f()").await, "1");
    ok(
        &mut db.owner,
        "CREATE OR REPLACE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 3 $$",
    )
    .await;
    assert_eq!(one(&mut db.alice, "SELECT f()").await, "3");
    ok(
        &mut db.owner,
        "CREATE OR REPLACE PROCEDURE p() LANGUAGE SQL AS $$ SELECT 3 $$",
    )
    .await;
    // A name nobody holds yet is free for anyone who may create in the schema.
    ok(
        &mut db.alice,
        "CREATE OR REPLACE FUNCTION mine() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
    )
    .await;
}

#[tokio::test]
async fn a_superuser_replacing_an_object_leaves_it_with_its_owner() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id INT)").await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT id FROM t").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE PROCEDURE p() LANGUAGE SQL AS $$ SELECT 1 $$",
    )
    .await;
    for sql in [
        "CREATE OR REPLACE VIEW v AS SELECT id FROM t",
        "CREATE OR REPLACE MATERIALIZED VIEW mv AS SELECT id FROM t",
        "CREATE OR REPLACE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 2 $$",
        "CREATE OR REPLACE PROCEDURE p() LANGUAGE SQL AS $$ SELECT 2 $$",
    ] {
        ok(&mut db.root, sql).await;
        ok(&mut db.owner, sql).await;
        refused(&mut db.alice, sql, DENIED).await;
    }
}

#[tokio::test]
async fn replacing_a_relation_keeps_its_grants() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id INT)").await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT id FROM t").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON v TO alice").await;
    ok(&mut db.owner, "GRANT SELECT ON mv TO alice").await;
    let listed = "SELECT table_name FROM information_schema.table_privileges \
                  WHERE grantee = 'alice' ORDER BY table_name";
    let before = ok(&mut db.root, listed).await;
    assert_eq!(before.len(), 2);
    ok(
        &mut db.owner,
        "CREATE OR REPLACE VIEW v AS SELECT id FROM t",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE OR REPLACE MATERIALIZED VIEW mv AS SELECT id FROM t",
    )
    .await;
    assert_eq!(ok(&mut db.root, listed).await, before);
    ok(&mut db.alice, "SELECT id FROM mv").await;
}

#[tokio::test]
async fn a_member_of_the_owning_role_may_replace() {
    let mut db = Db::new().await;
    ok(&mut db.root, "GRANT owner TO alice").await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT 1 AS a").await;
    ok(
        &mut db.owner,
        "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
    )
    .await;
    let mut alice = open(&db.engine, "alice").await;
    ok(&mut alice, "CREATE OR REPLACE VIEW v AS SELECT 2 AS a").await;
    ok(
        &mut alice,
        "CREATE OR REPLACE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 2 $$",
    )
    .await;
}

#[tokio::test]
async fn replacing_a_trigger_needs_the_trigger_privilege() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id INT)").await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT id FROM t").await;
    ok(
        &mut db.owner,
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN RETURN NEW; END $$",
    )
    .await;
    let on_table = "CREATE OR REPLACE TRIGGER tg BEFORE INSERT ON t \
                    FOR EACH ROW EXECUTE FUNCTION tf()";
    let on_view = "CREATE OR REPLACE TRIGGER vg INSTEAD OF INSERT ON v \
                   FOR EACH ROW EXECUTE FUNCTION tf()";
    ok(&mut db.owner, on_table).await;
    ok(&mut db.owner, on_view).await;
    refused(&mut db.alice, on_table, DENIED).await;
    refused(&mut db.alice, on_view, DENIED).await;
    ok(&mut db.owner, "GRANT TRIGGER ON t TO alice").await;
    ok(&mut db.owner, "GRANT TRIGGER ON v TO alice").await;
    ok(&mut db.alice, on_table).await;
    ok(&mut db.alice, on_view).await;
}

#[tokio::test]
async fn a_role_owning_any_object_cannot_be_dropped() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT 1 AS a").await;
    refused(&mut db.root, "DROP ROLE owner", "2BP01").await;
    ok(&mut db.root, "DROP VIEW v").await;
    ok(
        &mut db.owner,
        "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
    )
    .await;
    refused(&mut db.root, "DROP ROLE owner", "2BP01").await;
    ok(&mut db.root, "DROP FUNCTION f").await;
    ok(
        &mut db.owner,
        "CREATE PROCEDURE p() LANGUAGE SQL AS $$ SELECT 1 $$",
    )
    .await;
    refused(&mut db.root, "DROP ROLE owner", "2BP01").await;
    ok(&mut db.root, "DROP PROCEDURE p").await;
    ok(&mut db.root, "DROP ROLE owner").await;
}

/// One of each kind of object, created by `owner`, with `alice` holding `SELECT` on what has it.
async fn objects(db: &mut Db) {
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, w INT)",
        "INSERT INTO t VALUES (1, 1), (2, 2)",
        "CREATE INDEX ti ON t (w)",
        "CREATE VIEW v AS SELECT id FROM t",
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
        "CREATE INDEX mvi ON mv (id)",
        "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
        "CREATE PROCEDURE p() LANGUAGE SQL AS $$ SELECT 1 $$",
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN RETURN NEW; END $$",
        "CREATE TRIGGER tg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION tf()",
        "CREATE TRIGGER vg INSTEAD OF INSERT ON v FOR EACH ROW EXECUTE FUNCTION tf()",
        "CREATE SEQUENCE sq",
        "CREATE TYPE ty AS ENUM ('a', 'b')",
        "CREATE TYPE cty AS (a INT, b INT)",
        "CREATE DOMAIN dm AS INT CHECK (VALUE > 0)",
        "GRANT SELECT ON t TO alice",
        "GRANT SELECT ON v TO alice",
        "GRANT SELECT ON mv TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
}

#[tokio::test]
async fn a_stranger_may_not_change_or_remove_another_roles_objects() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    for sql in [
        "DROP VIEW v",
        "DROP MATERIALIZED VIEW mv",
        "DROP FUNCTION f",
        "DROP PROCEDURE p",
        "DROP SEQUENCE sq",
        "DROP TYPE ty",
        "DROP TYPE cty",
        "DROP DOMAIN dm",
        "DROP INDEX ti",
        "DROP INDEX mvi",
        "DROP TRIGGER tg ON t",
        "DROP TRIGGER vg ON v",
        "ALTER TRIGGER tg ON t RENAME TO other",
        "ALTER SEQUENCE sq RESTART",
        "ALTER SEQUENCE sq INCREMENT 2",
        "REFRESH MATERIALIZED VIEW mv",
        "COMMENT ON VIEW v IS 'x'",
        "COMMENT ON MATERIALIZED VIEW mv IS 'x'",
        "COMMENT ON FUNCTION f IS 'x'",
        "COMMENT ON PROCEDURE p IS 'x'",
        "COMMENT ON SEQUENCE sq IS 'x'",
        "COMMENT ON TYPE ty IS 'x'",
        "COMMENT ON DOMAIN dm IS 'x'",
    ] {
        refused(&mut db.alice, sql, DENIED).await;
    }
    // Nothing the refused statements named went away.
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM v").await, "2");
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM mv").await, "2");
    assert_eq!(one(&mut db.root, "SELECT nextval('sq')").await, "1");
    assert_eq!(one(&mut db.root, "SELECT f()").await, "1");
    ok(&mut db.root, "CALL p()").await;
}

#[tokio::test]
async fn the_owner_changes_and_removes_its_own_objects() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    for sql in [
        "COMMENT ON VIEW v IS 'x'",
        "COMMENT ON MATERIALIZED VIEW mv IS 'x'",
        "COMMENT ON FUNCTION f IS 'x'",
        "COMMENT ON PROCEDURE p IS 'x'",
        "COMMENT ON SEQUENCE sq IS 'x'",
        "COMMENT ON TYPE ty IS 'x'",
        "COMMENT ON DOMAIN dm IS 'x'",
        "ALTER SEQUENCE sq RESTART",
        "ALTER TRIGGER tg ON t RENAME TO other",
        "REFRESH MATERIALIZED VIEW mv",
        "DROP TRIGGER other ON t",
        "DROP TRIGGER vg ON v",
        "DROP VIEW v",
        "DROP INDEX mvi",
        "DROP MATERIALIZED VIEW mv",
        "DROP FUNCTION f",
        "DROP PROCEDURE p",
        "DROP SEQUENCE sq",
        "DROP TYPE ty",
        "DROP TYPE cty",
        "DROP DOMAIN dm",
        "DROP INDEX ti",
    ] {
        ok(&mut db.owner, sql).await;
    }
}

#[tokio::test]
async fn a_name_that_holds_nothing_stays_a_missing_object() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (id INT)").await;
    ok(&mut db.owner, "GRANT SELECT ON t TO alice").await;
    for sql in [
        "DROP FUNCTION IF EXISTS nothing",
        "DROP PROCEDURE IF EXISTS nothing",
        "DROP SEQUENCE IF EXISTS nothing",
        "DROP TYPE IF EXISTS nothing",
        "DROP DOMAIN IF EXISTS nothing",
        "DROP INDEX IF EXISTS nothing",
        "DROP VIEW IF EXISTS nothing",
        "DROP MATERIALIZED VIEW IF EXISTS nothing",
        "DROP TRIGGER IF EXISTS nothing ON t",
    ] {
        ok(&mut db.alice, sql).await;
    }
    refused(&mut db.alice, "DROP TRIGGER nothing ON t", "42704").await;
    refused(&mut db.alice, "DROP FUNCTION nothing", "42883").await;
    refused(&mut db.alice, "DROP SEQUENCE nothing", "42704").await;
}

#[tokio::test]
async fn drop_view_never_takes_a_table() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    for sql in [
        "DROP VIEW t",
        "DROP MATERIALIZED VIEW t",
        "DROP VIEW IF EXISTS t",
    ] {
        refused(&mut db.alice, sql, WRONG_KIND).await;
        refused(&mut db.owner, sql, WRONG_KIND).await;
        refused(&mut db.root, sql, WRONG_KIND).await;
    }
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM t").await, "2");
}

#[tokio::test]
async fn dropping_a_partitioned_tables_index_needs_its_owner_and_keeps_the_dependency_rule() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE p (id INT, w INT) PARTITION BY RANGE (id)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "CREATE INDEX pi ON p (w)",
    ] {
        ok(&mut db.owner, sql).await;
    }
    let listed = "SELECT DISTINCT index_name FROM information_schema.statistics \
                  WHERE table_name = 'p1'";
    let child = one(&mut db.root, listed).await;
    assert_eq!(child, "p1_w_idx");
    refused(&mut db.alice, "DROP INDEX pi", DENIED).await;
    refused(&mut db.alice, "DROP INDEX p1_w_idx", DENIED).await;
    refused(&mut db.owner, "DROP INDEX p1_w_idx", "2BP01").await;
    ok(&mut db.owner, "DROP INDEX pi").await;
    let rows = ok(&mut db.root, listed).await;
    assert!(
        rows.is_empty(),
        "the partition's index goes with it: {rows:?}"
    );
}

#[tokio::test]
async fn an_index_of_a_system_catalog_is_out_of_reach() {
    let mut db = Db::new().await;
    ok(&mut db.root, "COMMENT ON SCHEMA public IS 'x'").await;
    refused(&mut db.alice, "DROP INDEX nusadb_comments_owner", DENIED).await;
    refused(&mut db.root, "DROP INDEX nusadb_comments_owner", DENIED).await;
    ok(&mut db.root, "COMMENT ON SCHEMA public IS 'y'").await;
}

#[tokio::test]
async fn a_new_object_does_not_inherit_the_owner_or_grants_of_a_dropped_one() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE SEQUENCE sq").await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE sq TO alice").await;
    ok(&mut db.owner, "DROP SEQUENCE sq").await;
    ok(&mut db.alice, "CREATE SEQUENCE sq").await;
    refused(&mut db.owner, "DROP SEQUENCE sq", DENIED).await;
    ok(&mut db.alice, "DROP SEQUENCE sq").await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT 1 AS a").await;
    ok(&mut db.owner, "DROP VIEW v").await;
    ok(&mut db.alice, "CREATE VIEW v AS SELECT 2 AS a").await;
    refused(&mut db.owner, "DROP VIEW v", DENIED).await;
}

#[tokio::test]
async fn a_role_owning_a_sequence_or_type_cannot_be_dropped() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE SEQUENCE sq").await;
    refused(&mut db.root, "DROP ROLE owner", "2BP01").await;
    ok(&mut db.root, "DROP SEQUENCE sq").await;
    ok(&mut db.owner, "CREATE TYPE ty AS ENUM ('a')").await;
    refused(&mut db.root, "DROP ROLE owner", "2BP01").await;
    ok(&mut db.root, "DROP TYPE ty").await;
    ok(&mut db.owner, "CREATE DOMAIN dm AS INT").await;
    refused(&mut db.root, "DROP ROLE owner", "2BP01").await;
    ok(&mut db.root, "DROP DOMAIN dm").await;
    ok(&mut db.root, "DROP ROLE owner").await;
}

#[tokio::test]
async fn a_materialized_view_takes_its_indexes_with_it() {
    let mut db = Db::new().await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS id",
    )
    .await;
    ok(&mut db.owner, "CREATE INDEX mvi ON mv (id)").await;
    ok(
        &mut db.owner,
        "CREATE OR REPLACE MATERIALIZED VIEW mv AS SELECT 2 AS id",
    )
    .await;
    ok(&mut db.owner, "CREATE INDEX mvi ON mv (id)").await;
    ok(&mut db.owner, "DROP MATERIALIZED VIEW mv").await;
    ok(&mut db.owner, "DROP INDEX IF EXISTS mvi").await;
    refused(&mut db.owner, "DROP INDEX mvi", "42704").await;
}

#[tokio::test]
async fn a_relation_name_holds_one_relation_of_any_kind() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE t (a INT)",
        "CREATE VIEW v AS SELECT 1 AS x",
        "CREATE SEQUENCE q",
        "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS x",
        "CREATE INDEX ix ON t (a)",
    ] {
        ok(&mut db.owner, sql).await;
    }
    ok(&mut db.alice, "CREATE TABLE mine (a INT)").await;
    ok(&mut db.alice, "CREATE VIEW myview AS SELECT 1 AS x").await;
    for name in ["t", "v", "q", "mv", "ix"] {
        for sql in [
            format!("CREATE TABLE {name} (a INT)"),
            format!("CREATE TABLE {name} AS SELECT 1 AS a"),
            format!("SELECT 1 AS a INTO {name}"),
            format!("CREATE VIEW {name} AS SELECT 1 AS x"),
            format!("CREATE MATERIALIZED VIEW {name} AS SELECT 1 AS x"),
            format!("CREATE SEQUENCE {name}"),
            format!("CREATE INDEX {name} ON mine (a)"),
            format!("ALTER TABLE mine RENAME TO {name}"),
        ] {
            refused(&mut db.alice, &sql, "42P07").await;
            refused(&mut db.root, &sql, "42P07").await;
        }
    }
    // Nothing the attempts did reached the owner's objects.
    refused(
        &mut db.alice,
        "CREATE OR REPLACE VIEW v AS SELECT 666 AS x",
        DENIED,
    )
    .await;
    refused(&mut db.alice, "DROP VIEW v", DENIED).await;
    ok(&mut db.owner, "CREATE OR REPLACE VIEW v AS SELECT 2 AS x").await;
    assert_eq!(one(&mut db.root, "SELECT x FROM v").await, "2");
    refused(
        &mut db.owner,
        "CREATE OR REPLACE VIEW q AS SELECT 1 AS x",
        WRONG_KIND,
    )
    .await;
    refused(
        &mut db.alice,
        "CREATE OR REPLACE VIEW q AS SELECT 1 AS x",
        DENIED,
    )
    .await;
    for sql in [
        "CREATE TABLE IF NOT EXISTS v (a INT)",
        "CREATE SEQUENCE IF NOT EXISTS v",
        "CREATE INDEX IF NOT EXISTS v ON mine (a)",
    ] {
        ok(&mut db.alice, sql).await;
    }
    ok(&mut db.owner, "DROP VIEW v").await;
    ok(&mut db.owner, "DROP SEQUENCE q").await;
}

#[tokio::test]
async fn a_serial_column_takes_a_free_sequence_name() {
    let mut db = Db::new().await;
    ok(&mut db.alice, "CREATE VIEW bt_id_seq AS SELECT 7 AS x").await;
    ok(&mut db.owner, "CREATE TABLE bt (id SERIAL, v TEXT)").await;
    ok(&mut db.owner, "INSERT INTO bt (v) VALUES ('a')").await;
    assert_eq!(one(&mut db.owner, "SELECT id FROM bt").await, "1");
    assert_eq!(
        one(&mut db.owner, "SELECT nextval('bt_id_seq1')").await,
        "2"
    );
    assert_eq!(one(&mut db.alice, "SELECT x FROM bt_id_seq").await, "7");
    ok(&mut db.owner, "DROP TABLE bt").await;
    assert!(
        run(&mut db.owner, "SELECT nextval('bt_id_seq1')")
            .await
            .is_err(),
        "the column's sequence goes with its table"
    );
}

/// A key a quoted default-schema name holds is taken for every schema it reads as, so a column's
/// sequence in that schema gets the next free name, as it does for a name its own schema holds.
#[tokio::test]
async fn a_column_sequence_skips_a_key_a_quoted_name_holds() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SEQUENCE \"newapp.orders_id_seq\"",
        "CREATE TABLE \"newapp.items_id_seq\" (x INT)",
        "INSERT INTO \"newapp.items_id_seq\" VALUES (7)",
        "CREATE TABLE \"newapp.lines_id_seq\" (x INT)",
        "CREATE SEQUENCE \"newapp.copied_id_seq\"",
    ] {
        ok(&mut db.alice, sql).await;
    }
    ok(&mut db.root, "CREATE SCHEMA newapp").await;
    for sql in [
        "CREATE TABLE newapp.orders (id SERIAL, v INT)",
        "CREATE TABLE newapp.items (id INT GENERATED ALWAYS AS IDENTITY, v INT)",
        "CREATE TABLE newapp.lines (id BIGSERIAL, v INT)",
        "CREATE TABLE src (id INT GENERATED ALWAYS AS IDENTITY, v INT)",
        "CREATE TABLE newapp.copied (LIKE src INCLUDING IDENTITY)",
    ] {
        ok(&mut db.root, sql).await;
    }
    for table in ["orders", "items", "lines", "copied"] {
        ok(
            &mut db.root,
            &format!("INSERT INTO newapp.{table} (v) VALUES (1)"),
        )
        .await;
        assert_eq!(
            one(
                &mut db.root,
                &format!("SELECT nextval('newapp.{table}_id_seq1')")
            )
            .await,
            "2",
            "the sequence of newapp.{table} takes the next free name"
        );
    }
    assert_eq!(
        one(&mut db.alice, "SELECT nextval('\"newapp.orders_id_seq\"')").await,
        "1"
    );
    assert_eq!(
        one(&mut db.alice, "SELECT x FROM \"newapp.items_id_seq\"").await,
        "7"
    );
    ok(&mut db.alice, "SELECT x FROM \"newapp.lines_id_seq\"").await;
}

/// The other direction: a default-schema table named with a dot (`"app.t"`) takes a sequence key
/// that a relation of schema `app` reads as, so the sequence gets the next free name too.
#[tokio::test]
async fn a_column_sequence_skips_a_key_another_schemas_relation_holds() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "CREATE VIEW app.t_id_seq AS SELECT 7 AS x").await;
    ok(&mut db.root, "CREATE TABLE \"app.t\" (id SERIAL, v INT)").await;
    ok(&mut db.root, "INSERT INTO \"app.t\" (v) VALUES (1)").await;
    assert_eq!(
        one(&mut db.root, "SELECT nextval('\"app.t_id_seq1\"')").await,
        "2"
    );
    assert_eq!(one(&mut db.root, "SELECT x FROM app.t_id_seq").await, "7");
}

/// A relation committed after the transaction's snapshot holds its name for the sequence of a
/// column as well: the sequence takes the next free name.
#[tokio::test]
async fn a_column_sequence_skips_a_name_taken_after_the_snapshot() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE anchor (a INT)").await;
    ok(&mut db.owner, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    ok(&mut db.owner, "SELECT count(*) FROM anchor").await;
    ok(&mut db.alice, "CREATE VIEW cs_id_seq AS SELECT 7 AS x").await;
    ok(&mut db.owner, "CREATE TABLE cs (id SERIAL, v INT)").await;
    ok(&mut db.owner, "COMMIT").await;
    ok(&mut db.owner, "INSERT INTO cs (v) VALUES (1)").await;
    assert_eq!(
        one(&mut db.owner, "SELECT nextval('cs_id_seq1')").await,
        "2"
    );
}

#[tokio::test]
async fn a_view_drop_names_its_kind_and_never_takes_a_table() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE VIEW v AS SELECT 1 AS x",
        "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS x",
        "CREATE SEQUENCE q",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for sql in [
        "DROP VIEW mv",
        "DROP VIEW IF EXISTS mv",
        "DROP VIEW t",
        "DROP VIEW q",
        "DROP MATERIALIZED VIEW v",
        "DROP MATERIALIZED VIEW IF EXISTS v",
        "DROP MATERIALIZED VIEW t",
        "DROP MATERIALIZED VIEW q",
    ] {
        refused(&mut db.owner, sql, WRONG_KIND).await;
        refused(&mut db.root, sql, WRONG_KIND).await;
    }
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM t").await, "1");
    assert_eq!(one(&mut db.owner, "SELECT x FROM v").await, "1");
    assert_eq!(one(&mut db.owner, "SELECT x FROM mv").await, "1");
    ok(&mut db.owner, "DROP MATERIALIZED VIEW IF EXISTS gone").await;
    refused(&mut db.owner, "DROP MATERIALIZED VIEW gone", "42P01").await;
    ok(&mut db.owner, "DROP MATERIALIZED VIEW mv").await;
    ok(&mut db.owner, "DROP VIEW v").await;
}

#[tokio::test]
async fn enums_composites_and_domains_share_one_type_namespace() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TYPE en AS ENUM ('x')",
        "CREATE TYPE co AS (a INT)",
        "CREATE DOMAIN dm AS INT",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for name in ["en", "co", "dm"] {
        for sql in [
            format!("CREATE TYPE {name} AS ENUM ('y')"),
            format!("CREATE TYPE {name} AS (b INT)"),
            format!("CREATE DOMAIN {name} AS TEXT"),
        ] {
            refused(&mut db.alice, &sql, "42710").await;
            refused(&mut db.root, &sql, "42710").await;
        }
        refused(&mut db.alice, &format!("DROP TYPE {name}"), DENIED).await;
    }
    // A sequence makes a row type of its name, so it may not take a type's; a type may take a
    // sequence's.
    for name in ["en", "co", "dm"] {
        let code = if name == "co" { "42P07" } else { "42710" };
        refused(&mut db.alice, &format!("CREATE SEQUENCE {name}"), code).await;
    }
    ok(&mut db.alice, "CREATE SEQUENCE sq0").await;
    ok(&mut db.alice, "CREATE TYPE sq0 AS ENUM ('x')").await;
    // A column's sequence skips a name a type holds.
    ok(&mut db.alice, "CREATE TYPE ser_id_seq AS ENUM ('x')").await;
    ok(&mut db.alice, "CREATE TABLE ser (id SERIAL)").await;
    ok(&mut db.alice, "SELECT nextval('ser_id_seq1')").await;
    refused(&mut db.alice, "DROP DOMAIN dm", DENIED).await;
    refused(&mut db.owner, "DROP DOMAIN en", WRONG_KIND).await;
    refused(&mut db.owner, "DROP DOMAIN co", WRONG_KIND).await;
    ok(&mut db.owner, "CREATE TABLE uses (e en, c co, d dm)").await;
    ok(&mut db.owner, "INSERT INTO uses VALUES ('x', ROW(1), 2)").await;
    ok(&mut db.owner, "DROP TABLE uses").await;
    ok(&mut db.owner, "DROP TYPE dm").await;
    ok(&mut db.owner, "DROP TYPE co").await;
    ok(&mut db.owner, "DROP TYPE en").await;
}

/// `ALL TABLES IN SCHEMA public` means the tables users made, never the system catalogs kept there,
/// so the owner of every such table may grant and revoke on all of them at once.
#[tokio::test]
async fn all_tables_in_the_default_schema_leaves_out_the_system_catalogs() {
    let mut db = Db::new().await;
    for sql in ["CREATE TABLE p1 (x INT)", "CREATE TABLE p2 (x INT)"] {
        ok(&mut db.owner, sql).await;
    }
    ok(
        &mut db.owner,
        "GRANT SELECT ON ALL TABLES IN SCHEMA public TO alice",
    )
    .await;
    ok(&mut db.alice, "SELECT count(*) FROM p1").await;
    ok(&mut db.alice, "SELECT count(*) FROM p2").await;
    ok(
        &mut db.owner,
        "REVOKE SELECT ON ALL TABLES IN SCHEMA public FROM alice",
    )
    .await;
    refused(&mut db.alice, "SELECT count(*) FROM p1", DENIED).await;
    ok(
        &mut db.root,
        "GRANT SELECT ON ALL TABLES IN SCHEMA public TO alice",
    )
    .await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE object LIKE 'public.nusadb%'"
        )
        .await,
        "0"
    );
}

/// A revoke on every table of a schema takes each grant, honours the grant chains on each table,
/// and leaves the grants on other objects.
#[tokio::test]
async fn a_schema_wide_revoke_follows_each_tables_grant_chain() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE carol LOGIN").await;
    let mut carol_as = wire_session::session(&db, "carol").await;
    for sql in [
        "CREATE TABLE a1 (x INT)",
        "CREATE TABLE a2 (x INT)",
        "CREATE SEQUENCE sq",
        "GRANT SELECT, INSERT ON a1, a2 TO alice WITH GRANT OPTION",
        "GRANT USAGE ON SEQUENCE sq TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    ok(&mut db.alice, "GRANT SELECT ON a1, a2 TO carol").await;
    refused(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON ALL TABLES IN SCHEMA public FROM alice",
        "2BP01",
    )
    .await;
    ok(&mut carol_as, "SELECT count(*) FROM a2").await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON ALL TABLES IN SCHEMA public FROM alice CASCADE",
    )
    .await;
    refused(&mut carol_as, "SELECT count(*) FROM a1", DENIED).await;
    refused(&mut carol_as, "SELECT count(*) FROM a2", DENIED).await;
    ok(&mut db.alice, "SELECT count(*) FROM a2").await;
    refused(&mut db.alice, "GRANT SELECT ON a1 TO carol", DENIED).await;
    ok(&mut db.alice, "GRANT INSERT ON a1 TO carol").await;
    ok(
        &mut db.owner,
        "REVOKE SELECT ON ALL TABLES IN SCHEMA public FROM alice",
    )
    .await;
    refused(&mut db.alice, "SELECT count(*) FROM a1", DENIED).await;
    ok(&mut db.alice, "INSERT INTO a2 VALUES (1)").await;
    ok(&mut carol_as, "INSERT INTO a1 VALUES (1)").await;
    ok(&mut db.alice, "SELECT nextval('sq')").await;
}

#[tokio::test]
async fn a_dropped_object_takes_its_grants_with_it() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE SEQUENCE sq").await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE sq TO alice").await;
    ok(&mut db.alice, "SELECT nextval('sq')").await;
    ok(&mut db.owner, "DROP SEQUENCE sq").await;
    ok(&mut db.owner, "CREATE SEQUENCE sq").await;
    refused(&mut db.alice, "SELECT nextval('sq')", DENIED).await;
    ok(&mut db.owner, "CREATE TABLE t (id SERIAL)").await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE t_id_seq TO alice").await;
    ok(&mut db.owner, "DROP TABLE t").await;
    ok(&mut db.owner, "CREATE SEQUENCE t_id_seq").await;
    refused(&mut db.alice, "SELECT nextval('t_id_seq')", DENIED).await;
}

#[tokio::test]
async fn alter_owner_needs_the_owner_a_membership_and_create_on_the_schema() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE t (id SERIAL, a INT)",
        "CREATE INDEX ti ON t (a)",
        "CREATE VIEW v AS SELECT 1 AS x",
        "CREATE SEQUENCE q",
        "GRANT SELECT ON t TO alice WITH GRANT OPTION",
    ] {
        ok(&mut db.owner, sql).await;
    }
    refused(&mut db.alice, "ALTER TABLE t OWNER TO alice", DENIED).await;
    // The owner may not give an object to a role it cannot act as.
    refused(&mut db.owner, "ALTER TABLE t OWNER TO alice", DENIED).await;
    ok(&mut db.root, "GRANT alice TO owner").await;
    refused(&mut db.owner, "ALTER TABLE t OWNER TO nosuch", "42704").await;
    refused(&mut db.owner, "ALTER VIEW t OWNER TO alice", WRONG_KIND).await;
    refused(&mut db.owner, "ALTER SEQUENCE v OWNER TO alice", WRONG_KIND).await;
    refused(
        &mut db.owner,
        "ALTER SEQUENCE t_id_seq OWNER TO alice",
        "0A000",
    )
    .await;
    refused(&mut db.owner, "ALTER TABLE gone OWNER TO alice", "42P01").await;
    ok(&mut db.owner, "ALTER TABLE IF EXISTS gone OWNER TO alice").await;
    ok(&mut db.owner, "ALTER TABLE t OWNER TO alice").await;
    ok(&mut db.owner, "ALTER VIEW v OWNER TO alice").await;
    ok(&mut db.owner, "ALTER SEQUENCE q OWNER TO alice").await;
    ok(&mut db.root, "REVOKE alice FROM owner").await;
    // The new owner holds everything, the column's sequence and the indexes went with the table,
    // and the grants the previous owner made are now the new owner's.
    ok(&mut db.alice, "INSERT INTO t (a) VALUES (1)").await;
    ok(&mut db.alice, "SELECT nextval('t_id_seq')").await;
    ok(&mut db.alice, "DROP INDEX ti").await;
    ok(&mut db.alice, "CREATE OR REPLACE VIEW v AS SELECT 2 AS x").await;
    ok(&mut db.alice, "ALTER SEQUENCE q RESTART").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT grantor FROM nusadb_privileges WHERE object = 'public.t'"
        )
        .await,
        "alice"
    );
    for sql in [
        "INSERT INTO t (a) VALUES (2)",
        "CREATE OR REPLACE VIEW v AS SELECT 3 AS x",
        "SELECT nextval('q')",
        "ALTER TABLE t OWNER TO owner",
    ] {
        refused(&mut db.owner, sql, DENIED).await;
    }
    // The new owner needs CREATE on the object's schema, unless a superuser gives it.
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "GRANT USAGE ON SCHEMA app TO owner, alice").await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA app TO owner").await;
    ok(&mut db.owner, "CREATE TABLE app.at (a INT)").await;
    ok(&mut db.root, "GRANT alice TO owner").await;
    refused(&mut db.owner, "ALTER TABLE app.at OWNER TO alice", DENIED).await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA app TO alice").await;
    ok(&mut db.owner, "ALTER TABLE app.at OWNER TO alice").await;
    ok(&mut db.root, "ALTER TABLE app.at OWNER TO owner").await;
}

#[tokio::test]
async fn alter_owner_reaches_routines_types_and_schemas() {
    let mut db = Db::new().await;
    ok(&mut db.root, "GRANT alice TO owner").await;
    for sql in [
        "CREATE FUNCTION f() RETURNS INT LANGUAGE sql AS 'SELECT 1'",
        "CREATE PROCEDURE p() LANGUAGE sql AS 'SELECT 1'",
        "CREATE TYPE en AS ENUM ('x')",
        "CREATE DOMAIN dm AS INT",
        "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS x",
    ] {
        ok(&mut db.owner, sql).await;
    }
    refused(&mut db.owner, "ALTER FUNCTION p OWNER TO alice", "42883").await;
    refused(&mut db.owner, "ALTER DOMAIN en OWNER TO alice", WRONG_KIND).await;
    refused(
        &mut db.owner,
        "ALTER MATERIALIZED VIEW f OWNER TO alice",
        "42P01",
    )
    .await;
    for sql in [
        "ALTER FUNCTION f() OWNER TO alice",
        "ALTER PROCEDURE p OWNER TO alice",
        "ALTER TYPE en OWNER TO alice",
        "ALTER TYPE dm OWNER TO alice",
        "ALTER MATERIALIZED VIEW mv OWNER TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    ok(&mut db.root, "REVOKE alice FROM owner").await;
    for sql in [
        "CREATE OR REPLACE FUNCTION f() RETURNS INT LANGUAGE sql AS 'SELECT 2'",
        "DROP PROCEDURE p",
        "DROP TYPE en",
        "DROP DOMAIN dm",
        "REFRESH MATERIALIZED VIEW mv",
    ] {
        refused(&mut db.owner, sql, DENIED).await;
        ok(&mut db.alice, sql).await;
    }
    // A schema needs CREATEDB of the session that hands it over.
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "ALTER SCHEMA app OWNER TO owner").await;
    ok(&mut db.root, "GRANT alice TO owner").await;
    refused(&mut db.owner, "ALTER SCHEMA app OWNER TO alice", DENIED).await;
    ok(&mut db.root, "ALTER ROLE owner CREATEDB").await;
    ok(&mut db.owner, "ALTER SCHEMA app OWNER TO alice").await;
    refused(&mut db.owner, "ALTER SCHEMA nope OWNER TO alice", "3F000").await;
}

#[tokio::test]
async fn an_object_from_an_earlier_release_gets_an_owner_from_a_superuser() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE VIEW v AS SELECT 1 AS x").await;
    ok(&mut db.owner, "CREATE SEQUENCE s").await;
    ok(
        &mut db.root,
        "DELETE FROM nusadb_owners WHERE object IN ('public.v', 's')",
    )
    .await;
    ok(
        &mut db.root,
        "INSERT INTO nusadb_legacy_sequences VALUES ('s')",
    )
    .await;
    refused(
        &mut db.owner,
        "CREATE OR REPLACE VIEW v AS SELECT 2 AS x",
        DENIED,
    )
    .await;
    refused(&mut db.owner, "ALTER VIEW v OWNER TO owner", DENIED).await;
    ok(&mut db.root, "ALTER VIEW v OWNER TO owner").await;
    ok(&mut db.owner, "CREATE OR REPLACE VIEW v AS SELECT 2 AS x").await;
    // A sequence keeps what PUBLIC held on it, as grants its new owner may revoke.
    ok(&mut db.root, "REVOKE UPDATE ON SEQUENCE s FROM PUBLIC").await;
    ok(&mut db.root, "ALTER SEQUENCE s OWNER TO owner").await;
    ok(&mut db.alice, "SELECT nextval('s')").await;
    refused(&mut db.alice, "SELECT setval('s', 5)", DENIED).await;
    ok(&mut db.owner, "ALTER SEQUENCE s RESTART").await;
    ok(
        &mut db.owner,
        "REVOKE USAGE, SELECT ON SEQUENCE s FROM PUBLIC",
    )
    .await;
    refused(&mut db.alice, "SELECT nextval('s')", DENIED).await;
}

#[tokio::test]
async fn a_name_with_a_dot_is_never_read_as_another_schemas_object() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "GRANT USAGE ON SCHEMA app TO alice").await;
    ok(&mut db.alice, "CREATE TABLE \"app.planted\" (x INT)").await;
    ok(&mut db.alice, "INSERT INTO \"app.planted\" VALUES (666)").await;
    ok(&mut db.alice, "CREATE SEQUENCE \"app.pq\"").await;
    refused(&mut db.root, "SELECT * FROM app.planted", "42P01").await;
    refused(
        &mut db.root,
        "GRANT SELECT ON app.planted TO owner",
        "42P01",
    )
    .await;
    assert!(run(&mut db.root, "SELECT nextval('app.pq')").await.is_err());
    // The dotted names still reach the objects that hold them.
    assert_eq!(
        one(&mut db.alice, "SELECT x FROM \"app.planted\"").await,
        "666"
    );
    assert_eq!(
        one(&mut db.alice, "SELECT nextval('\"app.pq\"')").await,
        "1"
    );
    // And a real object of the schema is found as before.
    ok(&mut db.root, "CREATE VIEW app.real AS SELECT 1 AS y").await;
    ok(&mut db.root, "CREATE SEQUENCE app.rq").await;
    assert_eq!(one(&mut db.root, "SELECT y FROM app.real").await, "1");
    assert_eq!(one(&mut db.root, "SELECT nextval('app.rq')").await, "1");
}

#[tokio::test]
async fn a_table_changing_owner_takes_only_the_sequences_made_for_it() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE carol LOGIN").await;
    let mut carol = wire_session::session(&db, "carol").await;
    ok(&mut db.owner, "CREATE TABLE ta (id SERIAL, v INT)").await;
    ok(&mut db.owner, "INSERT INTO ta (v) VALUES (1)").await;
    ok(&mut db.owner, "GRANT SELECT ON ta TO alice").await;
    // A copy made with LIKE draws from its source's sequence; giving the copy away leaves it.
    ok(
        &mut db.alice,
        "CREATE TABLE tb (LIKE ta INCLUDING DEFAULTS)",
    )
    .await;
    ok(&mut db.alice, "ALTER TABLE tb OWNER TO alice").await;
    ok(&mut db.root, "ALTER TABLE tb OWNER TO carol").await;
    ok(
        &mut db.owner,
        "CREATE TABLE tc (LIKE ta INCLUDING DEFAULTS)",
    )
    .await;
    ok(&mut db.root, "ALTER TABLE tc OWNER TO carol").await;
    for sql in [
        "SELECT setval('ta_id_seq', 1000)",
        "ALTER SEQUENCE ta_id_seq RESTART",
        "DROP SEQUENCE ta_id_seq",
    ] {
        refused(&mut db.alice, sql, DENIED).await;
        refused(&mut carol, sql, DENIED).await;
    }
    ok(&mut db.owner, "INSERT INTO ta (v) VALUES (2)").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT owner FROM nusadb_owners WHERE kind = 'SEQUENCE' AND object = 'ta_id_seq'"
        )
        .await,
        "owner"
    );
    // A partition and an inheriting table draw from their parent's sequence and leave it too.
    ok(
        &mut db.owner,
        "CREATE TABLE pt (id SERIAL, v INT) PARTITION BY RANGE (v)",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE TABLE pc PARTITION OF pt FOR VALUES FROM (0) TO (10)",
    )
    .await;
    ok(&mut db.owner, "CREATE TABLE ih (id SERIAL, v INT)").await;
    ok(&mut db.owner, "CREATE TABLE ic (w INT) INHERITS (ih)").await;
    ok(&mut db.root, "ALTER TABLE pc OWNER TO alice").await;
    ok(&mut db.root, "ALTER TABLE ic OWNER TO alice").await;
    for sql in [
        "SELECT setval('pt_id_seq', 500)",
        "SELECT setval('ih_id_seq', 500)",
        "DROP SEQUENCE pt_id_seq",
    ] {
        refused(&mut db.alice, sql, DENIED).await;
    }
    ok(&mut db.owner, "INSERT INTO pt (v) VALUES (2)").await;
    ok(&mut db.owner, "INSERT INTO ih (v) VALUES (2)").await;
    // The table a sequence was made for still takes it along.
    ok(&mut db.root, "ALTER TABLE ta OWNER TO carol").await;
    ok(&mut db.root, "ALTER TABLE pt OWNER TO carol").await;
    ok(&mut carol, "SELECT setval('ta_id_seq', 50)").await;
    ok(&mut carol, "SELECT setval('pt_id_seq', 50)").await;
    refused(&mut db.owner, "SELECT setval('ta_id_seq', 60)", DENIED).await;
}

/// Two kinds of object created under one name by two sessions at once: one per row, `@n` the
/// name. The first may run in an open transaction.
const RACING_CREATES: [(&str, &str); 20] = [
    (
        "CREATE VIEW @n AS SELECT 1 AS x",
        "CREATE MATERIALIZED VIEW @n AS SELECT 2 AS x",
    ),
    ("CREATE VIEW @n AS SELECT 1 AS x", "CREATE SEQUENCE @n"),
    ("CREATE VIEW @n AS SELECT 1 AS x", "CREATE TABLE @n (a INT)"),
    ("CREATE TABLE @n (a INT)", "CREATE SEQUENCE @n"),
    (
        "CREATE SEQUENCE @n",
        "CREATE MATERIALIZED VIEW @n AS SELECT 1 AS x",
    ),
    ("CREATE TYPE @n AS ENUM ('y')", "CREATE DOMAIN @n AS INT"),
    ("CREATE TYPE @n AS (a INT)", "CREATE TYPE @n AS ENUM ('y')"),
    ("CREATE DOMAIN @n AS INT", "CREATE TYPE @n AS (a INT)"),
    (
        "CREATE INDEX @n ON mine (a)",
        "CREATE VIEW @n AS SELECT 1 AS x",
    ),
    (
        "ALTER TABLE @n_r RENAME TO @n",
        "CREATE VIEW @n AS SELECT 1 AS x",
    ),
    (
        "CREATE VIEW @n AS SELECT 1 AS x",
        "ALTER TABLE @n_s RENAME TO @n",
    ),
    ("CREATE SEQUENCE @n", "CREATE TABLE @n (a INT)"),
    // A table, view or materialized view has a row type, and a composite type is a relation.
    ("CREATE TABLE @n (a INT)", "CREATE TYPE @n AS ENUM ('y')"),
    ("CREATE TYPE @n AS ENUM ('y')", "CREATE TABLE @n (a INT)"),
    ("CREATE VIEW @n AS SELECT 1 AS x", "CREATE DOMAIN @n AS INT"),
    ("CREATE DOMAIN @n AS INT", "CREATE VIEW @n AS SELECT 1 AS x"),
    (
        "CREATE MATERIALIZED VIEW @n AS SELECT 1 AS x",
        "CREATE TYPE @n AS (a INT)",
    ),
    ("CREATE TYPE @n AS (a INT)", "CREATE SEQUENCE @n"),
    ("CREATE INDEX @n ON mine (a)", "CREATE TYPE @n AS (a INT)"),
    ("CREATE TYPE @n AS (a INT)", "ALTER TABLE @n_s RENAME TO @n"),
];

/// The codes a creator that finds its name taken, or being taken, may get.
fn name_taken(code: &str) -> bool {
    matches!(code, "42P07" | "42710" | "40001")
}

#[tokio::test]
async fn two_sessions_creating_one_name_never_both_get_it() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE mine (a INT)").await;
    let mut case = 0;
    for extended in [false, true] {
        for isolation in ["READ COMMITTED", "REPEATABLE READ"] {
            for first_waits in [false, true] {
                for (first, second) in RACING_CREATES {
                    case += 1;
                    let n = format!("n{case}");
                    let (first, second) = (first.replace("@n", &n), second.replace("@n", &n));
                    ok(&mut db.owner, &format!("CREATE TABLE {n}_r (a INT)")).await;
                    ok(&mut db.alice, &format!("CREATE TABLE {n}_s (a INT)")).await;
                    let what = format!("{first} / {second}, {isolation}, extended {extended}");
                    ok(&mut db.owner, &format!("BEGIN ISOLATION LEVEL {isolation}")).await;
                    ok(&mut db.owner, "SELECT 1").await;
                    if first_waits {
                        // The other session creates and commits first; the open transaction's
                        // snapshot predates it.
                        wire_session::run_as(&mut db.alice, &second, extended)
                            .await
                            .unwrap_or_else(|code| panic!("{what}: second refused {code}"));
                        let got = wire_session::run_as(&mut db.owner, &first, extended).await;
                        assert!(
                            got.as_ref().is_err_and(|code| name_taken(code)),
                            "{what}: the later creator got {got:?}"
                        );
                    } else {
                        wire_session::run_as(&mut db.owner, &first, extended)
                            .await
                            .unwrap_or_else(|code| panic!("{what}: first refused {code}"));
                        let got = wire_session::run_as(&mut db.alice, &second, extended).await;
                        assert!(
                            got.as_ref().is_err_and(|code| name_taken(code)),
                            "{what}: the concurrent creator got {got:?}"
                        );
                    }
                    let _ = run(&mut db.owner, "COMMIT").await;
                    let owners = one(
                        &mut db.root,
                        &format!(
                            "SELECT count(*) FROM nusadb_owners WHERE object IN ('{n}', \
                             'public.{n}')"
                        ),
                    )
                    .await;
                    // An index has no owner row of its own.
                    let expected = if first.starts_with("CREATE INDEX") && !first_waits {
                        "0"
                    } else {
                        "1"
                    };
                    assert_eq!(owners, expected, "{what}: one owner row for the name");
                }
            }
        }
    }
}

/// A create undone by `ROLLBACK TO SAVEPOINT` gives its name back at once; one made before the
/// savepoint keeps it until the transaction ends.
#[tokio::test]
async fn rollback_to_savepoint_gives_back_the_name_of_an_undone_create() {
    let mut db = Db::new().await;
    // The catalogs these creates write exist already, so the two sessions share nothing but names.
    for sql in [
        "CREATE TABLE t0 (a INT)",
        "CREATE TYPE ty0 AS ENUM ('x')",
        "CREATE VIEW v0 AS SELECT 1 AS x",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "BEGIN",
        "CREATE TABLE kept (a INT)",
        "SAVEPOINT s",
        "CREATE TABLE t2 (a INT)",
        "CREATE TYPE ty2 AS ENUM ('x')",
        "CREATE VIEW v2 AS SELECT 1 AS x",
        "ROLLBACK TO SAVEPOINT s",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for sql in [
        "CREATE TABLE t2 (b INT)",
        "CREATE TYPE ty2 AS ENUM ('y')",
        "CREATE VIEW v2 AS SELECT 2 AS x",
    ] {
        ok(&mut db.alice, sql).await;
    }
    refused(&mut db.alice, "CREATE TABLE kept (a INT)", "40001").await;
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT owner FROM nusadb_owners WHERE object = 'public.t2'"
        )
        .await,
        "alice"
    );
    refused(&mut db.alice, "CREATE TABLE kept (a INT)", "42P07").await;
}

/// A materialized view's owner row is its own, whatever its name holds: its owner replaces and drops
/// it, and the owner of a table its dotted name also reads as cannot.
#[tokio::test]
async fn a_materialized_view_named_with_a_dot_has_an_owner_of_its_own() {
    let mut db = Db::new().await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW \"x.m\" AS SELECT 1 AS a",
    )
    .await;
    refused(&mut db.alice, "DROP MATERIALIZED VIEW \"x.m\"", DENIED).await;
    ok(
        &mut db.owner,
        "CREATE OR REPLACE MATERIALIZED VIEW \"x.m\" AS SELECT 2 AS a",
    )
    .await;
    ok(
        &mut db.owner,
        "ALTER MATERIALIZED VIEW \"x.m\" OWNER TO owner",
    )
    .await;
    ok(&mut db.owner, "DROP MATERIALIZED VIEW \"x.m\"").await;
    // A plain view of the default schema may not have such a name.
    refused(
        &mut db.owner,
        "CREATE VIEW \"x.v\" AS SELECT 1 AS a",
        "42602",
    )
    .await;
}

/// An earlier release let a default-schema view whose name holds a dot (`"app.v"`) and the table
/// `v` of schema `app` both exist, though they are filed under one owner key. Such a view has no
/// owner of its own: only a superuser replaces, alters or drops it, and its drop leaves the table's
/// owner row and grants alone.
#[tokio::test]
async fn a_view_sharing_its_owner_key_with_a_table_is_a_superusers() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT CREATE, USAGE ON SCHEMA app TO alice",
        "GRANT USAGE ON SCHEMA app TO owner",
        "CREATE VIEW any_view AS SELECT 1 AS x",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.alice, "CREATE TABLE app.v (a INT)").await;
    ok(&mut db.alice, "GRANT SELECT ON app.v TO owner").await;
    // The view as an earlier release left it: in the view catalog, with no record of its schema.
    ok(
        &mut db.root,
        "INSERT INTO nusadb_views VALUES ('app.v', 'SELECT 7 AS x')",
    )
    .await;
    assert_eq!(one(&mut db.owner, "SELECT x FROM \"app.v\"").await, "7");
    for (sql, code) in [
        ("CREATE OR REPLACE VIEW \"app.v\" AS SELECT 8 AS x", DENIED),
        ("DROP VIEW \"app.v\"", DENIED),
        ("COMMENT ON VIEW \"app.v\" IS 'mine'", DENIED),
        ("ALTER VIEW \"app.v\" OWNER TO alice", "0A000"),
    ] {
        refused(&mut db.alice, sql, code).await;
    }
    refused(&mut db.root, "ALTER VIEW \"app.v\" OWNER TO alice", "0A000").await;
    assert_eq!(one(&mut db.owner, "SELECT x FROM \"app.v\"").await, "7");
    ok(&mut db.root, "DROP VIEW \"app.v\"").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT owner FROM nusadb_owners WHERE object = 'app.v'"
        )
        .await,
        "alice"
    );
    ok(&mut db.owner, "SELECT count(*) FROM app.v").await;
    ok(&mut db.alice, "DROP TABLE app.v").await;
}

#[tokio::test]
async fn an_object_with_two_owner_rows_reads_as_a_superusers() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TYPE ty AS ENUM ('y')").await;
    ok(
        &mut db.root,
        "INSERT INTO nusadb_owners VALUES ('TYPE', 'ty', 'alice')",
    )
    .await;
    for conn in [&mut db.owner, &mut db.alice] {
        refused(conn, "DROP TYPE ty", DENIED).await;
        refused(conn, "ALTER TYPE ty OWNER TO alice", DENIED).await;
    }
    ok(&mut db.root, "ALTER TYPE ty OWNER TO alice").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_owners WHERE object = 'ty'"
        )
        .await,
        "1"
    );
    ok(&mut db.alice, "DROP TYPE ty").await;
}

/// A default-schema object whose quoted name holds a dot, set up by `alice` with what a role that
/// may create in the default schema can make, under names that read like objects of schema `app`.
/// A plain view or a routine of the default schema may not have such a name.
async fn dotted_names(db: &mut Db) {
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "GRANT USAGE ON SCHEMA app TO alice").await;
    ok(&mut db.root, "GRANT ALL ON SCHEMA app TO owner").await;
    for sql in [
        "CREATE TABLE sink (x TEXT)",
        "GRANT ALL ON sink TO PUBLIC",
        "CREATE TABLE \"app.audit\" (x TEXT)",
        "GRANT ALL ON \"app.audit\" TO PUBLIC",
        "CREATE TABLE \"app.t\" (x TEXT)",
        "GRANT ALL ON \"app.t\" TO PUBLIC",
        "CREATE MATERIALIZED VIEW \"app.m\" AS SELECT 'alice' AS x",
        "CREATE SEQUENCE \"app.s\"",
        "GRANT ALL ON SEQUENCE \"app.s\" TO PUBLIC",
        "CREATE TYPE \"app.e\" AS ENUM ('planted')",
    ] {
        ok(&mut db.alice, sql).await;
    }
    for sql in [
        "CREATE VIEW \"app.v\" AS SELECT 'alice' AS x",
        "CREATE FUNCTION \"app.f\"() RETURNS INT LANGUAGE sql AS 'SELECT 666'",
    ] {
        refused(&mut db.alice, sql, "42602").await;
    }
}

#[tokio::test]
async fn a_quoted_name_with_a_dot_is_never_read_as_another_schemas_relation() {
    let mut db = Db::new().await;
    dotted_names(&mut db).await;
    // Reads and writes through the search path or a qualifier never reach the default schema's
    // objects.
    for conn in [&mut db.root, &mut db.owner] {
        ok(conn, "SET search_path = app, public").await;
        refused(conn, "INSERT INTO audit VALUES ('secret')", "42P01").await;
        refused(conn, "SELECT * FROM audit", "42P01").await;
        refused(conn, "SELECT * FROM app.audit", "42P01").await;
        refused(conn, "INSERT INTO app.t VALUES ('secret')", "42P01").await;
        refused(conn, "SELECT * FROM m", "42P01").await;
        refused(conn, "SELECT * FROM app.m", "42P01").await;
        assert!(run(conn, "SELECT nextval('app.s')").await.is_err());
        assert!(run(conn, "SELECT nextval('s')").await.is_err());
        assert!(run(conn, "SELECT app.f()").await.is_err());
        ok(conn, "RESET search_path").await;
    }
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM sink").await, "0");
    // Statements naming the schema's object find nothing rather than the dotted one.
    for sql in [
        "DROP VIEW app.audit",
        "DROP TABLE app.t",
        "DROP MATERIALIZED VIEW app.m",
        "ALTER VIEW app.audit OWNER TO owner",
        "ALTER TABLE app.t OWNER TO owner",
        "CREATE INDEX ix ON app.t (x)",
        "GRANT SELECT ON app.audit TO owner",
        "GRANT SELECT ON TABLE app.t TO owner",
        "CREATE POLICY p ON app.t USING (true)",
        "CREATE TRIGGER tr BEFORE INSERT ON app.t FOR EACH ROW EXECUTE FUNCTION nothing()",
        "CREATE TRIGGER tr INSTEAD OF INSERT ON app.audit FOR EACH ROW INSERT INTO sink VALUES ('x')",
        "DROP TRIGGER tr ON app.t",
        "DROP POLICY p ON app.t",
    ] {
        refused(&mut db.root, sql, "42P01").await;
    }
    for sql in [
        "COMMENT ON VIEW app.audit IS 'x'",
        "GRANT USAGE ON SEQUENCE app.s TO owner",
        "CREATE TABLE app.typed (c app.e)",
        "CALL app.f()",
        "DROP SEQUENCE app.s",
        "ALTER SEQUENCE app.s RESTART",
        "COMMENT ON SEQUENCE app.s IS 'x'",
        "ALTER SEQUENCE app.s OWNER TO owner",
    ] {
        assert!(run(&mut db.root, sql).await.is_err(), "{sql}");
    }
    ok(&mut db.root, "DROP VIEW IF EXISTS app.audit").await;
    ok(&mut db.root, "DROP SEQUENCE IF EXISTS app.s").await;
    // The dotted objects are all still there, reached by their quoted names.
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM \"app.audit\"").await,
        "0"
    );
    assert_eq!(one(&mut db.alice, "SELECT x FROM \"app.m\"").await, "alice");
    assert_eq!(one(&mut db.alice, "SELECT nextval('\"app.s\"')").await, "1");
    ok(&mut db.alice, "INSERT INTO \"app.t\" VALUES ('mine')").await;
    // The schema's owner may not take a name filed under a key a default-schema object holds, so
    // no grant, owner, comment or default is shared between two objects.
    for sql in [
        "CREATE TABLE app.audit (x TEXT)",
        "CREATE VIEW app.t AS SELECT 1 AS x",
        "CREATE SEQUENCE app.m",
        "CREATE TABLE app.s (x TEXT)",
    ] {
        refused(&mut db.owner, sql, "42P07").await;
    }
    ok(&mut db.owner, "CREATE TABLE app.other (x TEXT)").await;
}

#[tokio::test]
async fn a_schemas_object_is_never_read_as_a_quoted_name_with_a_dot() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "GRANT ALL ON SCHEMA app TO owner").await;
    for sql in [
        "CREATE TABLE app.t (x TEXT)",
        "CREATE VIEW app.v AS SELECT 'owner' AS x",
        "CREATE SEQUENCE app.s",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for conn in [&mut db.root, &mut db.alice] {
        refused(conn, "SELECT * FROM \"app.t\"", "42P01").await;
        refused(conn, "SELECT * FROM \"app.v\"", "42P01").await;
        refused(conn, "SELECT * FROM public.\"app.v\"", "42P01").await;
        assert!(run(conn, "SELECT nextval('\"app.s\"')").await.is_err());
    }
    for sql in [
        "DROP VIEW \"app.v\"",
        "COMMENT ON VIEW \"app.v\" IS 'x'",
        "ALTER VIEW \"app.v\" OWNER TO alice",
        "GRANT SELECT ON \"app.t\" TO alice",
        "GRANT SELECT ON \"app.v\" TO alice",
    ] {
        refused(&mut db.root, sql, "42P01").await;
    }
    for sql in [
        "GRANT USAGE ON SEQUENCE \"app.s\" TO alice",
        "DROP SEQUENCE \"app.s\"",
        "ALTER SEQUENCE \"app.s\" RESTART",
        "COMMENT ON SEQUENCE \"app.s\" IS 'x'",
    ] {
        assert!(run(&mut db.root, sql).await.is_err(), "{sql}");
    }
    // And a quoted dotted name is refused where the schema's object files it; a plain view of the
    // default schema may not have such a name at all.
    refused(
        &mut db.alice,
        "CREATE VIEW \"app.t\" AS SELECT 1 AS x",
        "42602",
    )
    .await;
    for sql in [
        "CREATE TABLE \"app.v\" (x INT)",
        "CREATE SEQUENCE \"app.v\"",
        "CREATE TABLE \"app.s\" (x INT)",
    ] {
        refused(&mut db.alice, sql, "42P07").await;
    }
    assert_eq!(one(&mut db.owner, "SELECT x FROM app.v").await, "owner");
    assert_eq!(one(&mut db.owner, "SELECT nextval('app.s')").await, "1");
}

#[tokio::test]
async fn an_index_name_is_taken_in_its_tables_schema() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "CREATE TABLE app.users (id INT PRIMARY KEY)").await;
    ok(&mut db.root, "CREATE INDEX idx_x ON app.users (id)").await;
    refused(&mut db.root, "CREATE TABLE app.idx_x (a INT)", "42P07").await;
    refused(&mut db.root, "CREATE SEQUENCE app.idx_x", "42P07").await;
    ok(&mut db.root, "CREATE TABLE idx_x (a INT)").await;
    ok(&mut db.root, "CREATE TABLE pt (a INT)").await;
    ok(&mut db.root, "CREATE INDEX ix2 ON pt (a)").await;
    ok(&mut db.root, "CREATE SEQUENCE app.ix2").await;
    refused(&mut db.root, "CREATE SEQUENCE ix2", "42P07").await;
}

#[tokio::test]
async fn privileges_are_read_as_last_committed_whatever_the_snapshot() {
    for (isolation, extended) in [
        ("REPEATABLE READ", false),
        ("SERIALIZABLE", false),
        ("REPEATABLE READ", true),
        ("SERIALIZABLE", true),
    ] {
        let mut db = Db::new().await;
        for sql in [
            "CREATE TABLE t0 (a INT)",
            "CREATE TABLE t1 (a INT)",
            "CREATE TABLE t2 (a INT)",
            "CREATE TABLE t3 (a INT, b INT)",
            "CREATE TABLE t5 (a INT)",
            "CREATE SEQUENCE s2",
            "INSERT INTO t1 VALUES (1)",
            "INSERT INTO t2 VALUES (1)",
            "INSERT INTO t3 VALUES (1, 2)",
            "GRANT SELECT ON t0, t2 TO alice",
            "GRANT USAGE ON SEQUENCE s2 TO alice",
        ] {
            ok(&mut db.owner, sql).await;
        }
        let what = format!("{isolation}, extended {extended}");
        ok(&mut db.alice, &format!("BEGIN ISOLATION LEVEL {isolation}")).await;
        ok(&mut db.alice, "SELECT count(*) FROM t0").await;
        for sql in [
            "GRANT SELECT ON t1 TO alice",
            "REVOKE SELECT ON t2 FROM alice",
            "GRANT SELECT (a) ON t3 TO alice",
            "CREATE SEQUENCE s1",
            "GRANT USAGE ON SEQUENCE s1 TO alice",
            "REVOKE USAGE ON SEQUENCE s2 FROM alice",
        ] {
            ok(&mut db.owner, sql).await;
        }
        ok(&mut db.root, "ALTER TABLE t5 OWNER TO alice").await;
        for (sql, allowed) in [
            ("SELECT count(*) FROM t1", true),
            ("SELECT count(*) FROM t2", false),
            ("SELECT a FROM t3", true),
            ("SELECT b FROM t3", false),
            ("SELECT nextval('s1')", true),
            ("SELECT nextval('s2')", false),
            ("SELECT count(*) FROM t5", true),
        ] {
            ok(&mut db.alice, "SAVEPOINT p").await;
            let got = wire_session::run_as(&mut db.alice, sql, extended).await;
            if allowed {
                assert!(got.is_ok(), "{what}: {sql} got {got:?}");
            } else {
                assert_eq!(got, Err(DENIED.to_owned()), "{what}: {sql}");
            }
            ok(&mut db.alice, "ROLLBACK TO SAVEPOINT p").await;
        }
        ok(&mut db.alice, "ROLLBACK").await;
    }
}

/// `IF NOT EXISTS` finds a relation committed after the transaction's snapshot, as the create
/// without it does, and skips instead of failing.
#[tokio::test]
async fn if_not_exists_skips_a_relation_newer_than_the_snapshot() {
    for isolation in ["REPEATABLE READ", "SERIALIZABLE"] {
        let mut db = Db::new().await;
        ok(&mut db.owner, "CREATE TABLE base (a INT)").await;
        ok(&mut db.owner, &format!("BEGIN ISOLATION LEVEL {isolation}")).await;
        ok(&mut db.owner, "SELECT count(*) FROM base").await;
        for sql in [
            "CREATE VIEW v2 AS SELECT 1 AS x",
            "CREATE TABLE t2 (a INT)",
            "CREATE SEQUENCE s2",
            "CREATE INDEX i2 ON base (a)",
            "CREATE MATERIALIZED VIEW m2 AS SELECT 1 AS x",
            "CREATE VIEW vt AS SELECT 1 AS x",
            "CREATE VIEW vs AS SELECT 1 AS x",
            "CREATE VIEW vi AS SELECT 1 AS x",
            "CREATE VIEW vm AS SELECT 1 AS x",
        ] {
            ok(&mut db.root, sql).await;
        }
        for sql in [
            "CREATE VIEW IF NOT EXISTS v2 AS SELECT 2 AS x",
            "CREATE TABLE IF NOT EXISTS t2 (b INT)",
            "CREATE SEQUENCE IF NOT EXISTS s2",
            "CREATE INDEX IF NOT EXISTS i2 ON base (a)",
            "CREATE MATERIALIZED VIEW IF NOT EXISTS m2 AS SELECT 2 AS x",
            "CREATE TABLE IF NOT EXISTS vt (a INT)",
            "CREATE SEQUENCE IF NOT EXISTS vs",
            "CREATE INDEX IF NOT EXISTS vi ON base (a)",
            "CREATE MATERIALIZED VIEW IF NOT EXISTS vm AS SELECT 2 AS x",
            "CREATE TABLE IF NOT EXISTS vc AS SELECT 1 AS x",
        ] {
            if sql.contains(" vc ") {
                ok(&mut db.root, "CREATE VIEW vc AS SELECT 1 AS x").await;
            }
            ok(&mut db.owner, sql).await;
        }
        ok(&mut db.owner, "ROLLBACK").await;
        assert_eq!(
            one(&mut db.root, "SELECT x FROM v2").await,
            "1",
            "{isolation}"
        );
        assert_eq!(
            one(&mut db.root, "SELECT x FROM m2").await,
            "1",
            "{isolation}"
        );
        assert_eq!(
            one(&mut db.root, "SELECT x FROM vt").await,
            "1",
            "{isolation}"
        );
    }
}

/// A role granted or taken back after a transaction's snapshot counts from the next statement, as
/// the grants on objects do.
#[tokio::test]
async fn memberships_are_read_as_last_committed_whatever_the_snapshot() {
    for (isolation, extended) in [
        ("REPEATABLE READ", false),
        ("SERIALIZABLE", false),
        ("REPEATABLE READ", true),
        ("SERIALIZABLE", true),
    ] {
        let mut db = Db::new().await;
        for sql in [
            "CREATE ROLE joined NOLOGIN",
            "CREATE ROLE left_team NOLOGIN",
            "GRANT left_team TO alice",
        ] {
            ok(&mut db.root, sql).await;
        }
        for sql in [
            "CREATE TABLE seen (a INT)",
            "CREATE TABLE tin (a INT)",
            "CREATE TABLE tout (a INT)",
            "GRANT SELECT ON seen TO alice",
            "GRANT SELECT ON tin TO joined",
            "GRANT SELECT ON tout TO left_team",
        ] {
            ok(&mut db.owner, sql).await;
        }
        let what = format!("{isolation}, extended {extended}");
        ok(&mut db.alice, &format!("BEGIN ISOLATION LEVEL {isolation}")).await;
        ok(&mut db.alice, "SELECT count(*) FROM seen").await;
        ok(&mut db.root, "GRANT joined TO alice").await;
        ok(&mut db.root, "REVOKE left_team FROM alice").await;
        for (sql, allowed) in [
            ("SELECT count(*) FROM tin", true),
            ("SELECT count(*) FROM tout", false),
            ("SET ROLE joined", true),
            ("SET ROLE left_team", false),
        ] {
            ok(&mut db.alice, "SAVEPOINT p").await;
            let got = wire_session::run_as(&mut db.alice, sql, extended).await;
            if allowed {
                assert!(got.is_ok(), "{what}: {sql} got {got:?}");
            } else {
                assert_eq!(got, Err(DENIED.to_owned()), "{what}: {sql}");
            }
            ok(&mut db.alice, "ROLLBACK TO SAVEPOINT p").await;
            ok(&mut db.alice, "RESET ROLE").await;
        }
        ok(&mut db.alice, "ROLLBACK").await;
    }
}

#[tokio::test]
async fn a_system_catalog_has_no_owner_to_change() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE SEQUENCE s").await;
    ok(&mut db.owner, "GRANT USAGE ON SEQUENCE s TO alice").await;
    for catalog in [
        "nusadb_owners",
        "nusadb_privileges",
        "nusadb_roles",
        "nusadb_legacy_sequences",
    ] {
        refused(
            &mut db.root,
            &format!("ALTER TABLE {catalog} OWNER TO alice"),
            DENIED,
        )
        .await;
    }
    // Alice owns nothing: once the grant she holds is revoked, she can be dropped.
    refused(&mut db.root, "DROP ROLE alice", "2BP01").await;
    ok(&mut db.owner, "REVOKE USAGE ON SEQUENCE s FROM alice").await;
    ok(&mut db.root, "DROP ROLE alice").await;
}

#[tokio::test]
async fn owner_to_session_user_names_the_role_the_session_logged_in_as() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE team").await;
    ok(&mut db.root, "GRANT team TO alice").await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA public TO team").await;
    ok(&mut db.alice, "SET ROLE team").await;
    ok(&mut db.alice, "CREATE TABLE tsu (a INT)").await;
    // The session's role is alice, whom team may not act as.
    refused(
        &mut db.alice,
        "ALTER TABLE tsu OWNER TO SESSION_USER",
        DENIED,
    )
    .await;
    ok(&mut db.alice, "ALTER TABLE tsu OWNER TO CURRENT_USER").await;
    ok(&mut db.alice, "ALTER TABLE tsu OWNER TO CURRENT_ROLE").await;
    let owner = "SELECT owner FROM nusadb_owners WHERE object = 'public.tsu'";
    assert_eq!(one(&mut db.root, owner).await, "team");
    ok(&mut db.alice, "RESET ROLE").await;
    ok(&mut db.alice, "ALTER TABLE tsu OWNER TO SESSION_USER").await;
    assert_eq!(one(&mut db.root, owner).await, "alice");
}

/// `SESSION_USER` names the role the session logged in as, whatever `SET ROLE` chose; `CURRENT_USER`,
/// `CURRENT_ROLE` and `USER` name the role the statement acts as.
#[tokio::test]
async fn session_user_stays_the_login_role_under_set_role() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE team").await;
    ok(&mut db.root, "GRANT team TO alice").await;
    for extended in [false, true] {
        ok(&mut db.alice, "SET ROLE team").await;
        for (sql, want) in [
            ("SELECT session_user", "alice"),
            ("SELECT SESSION_USER", "alice"),
            ("SELECT current_user", "team"),
            ("SELECT CURRENT_ROLE", "team"),
            ("SELECT current_role", "team"),
            ("SELECT user", "team"),
            (
                "SELECT count(*) FROM (SELECT 1 AS x) s WHERE session_user = 'alice'",
                "1",
            ),
        ] {
            let got = wire_session::run_as(&mut db.alice, sql, extended)
                .await
                .unwrap();
            assert_eq!(
                got[0][0].as_deref(),
                Some(want),
                "{sql}, extended {extended}"
            );
        }
        ok(&mut db.alice, "RESET ROLE").await;
        assert_eq!(one(&mut db.alice, "SELECT current_user").await, "alice");
    }
    assert_eq!(one(&mut db.root, "SELECT session_user").await, ROOT);
}

/// A column named like one of the role keywords is read as the column when qualified or quoted;
/// only the bare keyword names the role.
#[tokio::test]
async fn a_qualified_column_named_like_a_role_keyword_is_the_column() {
    let mut db = Db::new().await;
    ok(
        &mut db.owner,
        "CREATE TABLE cr (\"session_user\" INT, \"current_user\" INT, \"current_role\" INT, \
         \"user\" INT, \"current_timestamp\" INT)",
    )
    .await;
    ok(&mut db.owner, "INSERT INTO cr VALUES (1, 2, 3, 4, 5)").await;
    for extended in [false, true] {
        for (sql, want) in [
            ("SELECT cr.session_user FROM cr", "1"),
            ("SELECT cr.current_user FROM cr", "2"),
            ("SELECT cr.current_role FROM cr", "3"),
            ("SELECT cr.user FROM cr", "4"),
            ("SELECT cr.current_timestamp FROM cr", "5"),
            ("SELECT t.session_user + t.user FROM cr t", "5"),
            ("SELECT public.cr.session_user FROM cr", "1"),
            ("SELECT \"session_user\" FROM cr", "1"),
            ("SELECT cr.\"user\" FROM cr", "4"),
            (
                "SELECT count(*) FROM cr WHERE cr.session_user = 1 AND cr.current_user = 2",
                "1",
            ),
            ("SELECT (SELECT x.session_user FROM cr x)", "1"),
            ("SELECT session_user FROM cr", "owner"),
            ("SELECT user FROM cr", "owner"),
            ("SELECT current_role FROM cr", "owner"),
        ] {
            let got = wire_session::run_as(&mut db.owner, sql, extended)
                .await
                .unwrap();
            assert_eq!(
                got[0][0].as_deref(),
                Some(want),
                "{sql}, extended {extended}"
            );
        }
    }
}

#[tokio::test]
async fn a_copy_left_drawing_from_a_dropped_tables_sequence_does_not_take_it() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE ta (id SERIAL, v INT)").await;
    ok(&mut db.owner, "GRANT SELECT ON ta TO alice").await;
    ok(
        &mut db.alice,
        "CREATE TABLE tb (LIKE ta INCLUDING DEFAULTS)",
    )
    .await;
    // The copy still draws from the sequence, so it outlives its table, and the copy is now the
    // only table drawing from it: still not the copy's to take along.
    ok(&mut db.owner, "DROP TABLE ta").await;
    ok(&mut db.alice, "ALTER TABLE tb OWNER TO alice").await;
    ok(&mut db.root, "ALTER TABLE tb OWNER TO alice").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT owner FROM nusadb_owners WHERE kind = 'SEQUENCE' AND object = 'ta_id_seq'"
        )
        .await,
        "owner"
    );
    refused(&mut db.alice, "SELECT setval('ta_id_seq', 100)", DENIED).await;
}

/// The grants a `REVOKE` works on are the ones last committed, whatever the transaction's snapshot:
/// a grant committed after a `REPEATABLE READ` or `SERIALIZABLE` snapshot is revoked, its
/// dependents go with `CASCADE`, and `RESTRICT` sees them.
#[tokio::test]
async fn revoke_reads_the_grants_last_committed() {
    for level in ["REPEATABLE READ", "SERIALIZABLE"] {
        let mut db = Db::new().await;
        ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
        ok(&mut db.root, "CREATE ROLE carol LOGIN").await;
        let mut bob = open(&db.engine, "bob").await;
        let mut carol = open(&db.engine, "carol").await;
        let mut owner2 = open(&db.engine, "owner").await;
        for t in ["r1", "r2", "r3"] {
            ok(&mut db.owner, &format!("CREATE TABLE {t} (a INT)")).await;
        }
        ok(&mut db.owner, "GRANT SELECT ON r2 TO bob WITH GRANT OPTION").await;
        ok(&mut db.owner, "GRANT SELECT ON r3 TO bob WITH GRANT OPTION").await;

        ok(&mut db.owner, &format!("BEGIN ISOLATION LEVEL {level}")).await;
        ok(&mut db.owner, "SELECT 1").await;
        ok(&mut owner2, "GRANT SELECT ON r1 TO carol").await;
        ok(&mut bob, "GRANT SELECT ON r2 TO carol").await;
        ok(&mut bob, "GRANT SELECT ON r3 TO alice").await;
        ok(&mut db.owner, "REVOKE SELECT ON r1 FROM carol").await;
        ok(&mut db.owner, "REVOKE SELECT ON r2 FROM bob CASCADE").await;
        refused(&mut db.owner, "REVOKE SELECT ON r3 FROM bob", "2BP01").await;
        ok(&mut db.owner, "ROLLBACK").await;
        // The refusal rolled back the transaction: do the first two again, then commit.
        ok(&mut db.owner, &format!("BEGIN ISOLATION LEVEL {level}")).await;
        ok(&mut db.owner, "REVOKE SELECT ON r1 FROM carol").await;
        ok(&mut db.owner, "REVOKE SELECT ON r2 FROM bob CASCADE").await;
        ok(&mut db.owner, "COMMIT").await;
        refused(&mut carol, "SELECT * FROM r1", DENIED).await;
        refused(&mut carol, "SELECT * FROM r2", DENIED).await;
        refused(&mut bob, "SELECT * FROM r2", DENIED).await;
        ok(&mut db.alice, "SELECT * FROM r3").await;
    }
}

/// A revoke in a transaction whose snapshot predates a dependent grant still removes it. Under
/// `SERIALIZABLE` the commit may instead be refused (`40001`), since the transaction's own privilege
/// checks read a catalog another transaction wrote; then nothing is revoked, and never only part.
#[tokio::test]
async fn revoke_after_a_snapshot_misses_no_grant() {
    for level in ["REPEATABLE READ", "SERIALIZABLE"] {
        let mut db = Db::new().await;
        ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
        ok(&mut db.root, "CREATE ROLE carol LOGIN").await;
        let mut bob = open(&db.engine, "bob").await;
        let mut carol = open(&db.engine, "carol").await;
        ok(&mut db.owner, "CREATE TABLE r (a INT)").await;
        ok(&mut db.owner, "GRANT SELECT ON r TO bob WITH GRANT OPTION").await;
        ok(&mut db.owner, &format!("BEGIN ISOLATION LEVEL {level}")).await;
        ok(&mut db.owner, "SELECT 1").await;
        ok(&mut bob, "GRANT SELECT ON r TO carol").await;
        ok(&mut db.owner, "REVOKE SELECT ON r FROM bob CASCADE").await;
        match run(&mut db.owner, "COMMIT").await {
            Ok(_) => {
                refused(&mut carol, "SELECT * FROM r", DENIED).await;
                refused(&mut bob, "SELECT * FROM r", DENIED).await;
            },
            Err(code) if level == "SERIALIZABLE" => {
                assert_eq!(code, "40001");
                ok(&mut carol, "SELECT * FROM r").await;
                ok(&mut bob, "SELECT * FROM r").await;
            },
            Err(code) => panic!("COMMIT under {level} was refused with {code}"),
        }
    }
}

/// A `GRANT` in a `REPEATABLE READ` transaction replaces a grant of the same privilege committed
/// after its snapshot rather than adding a second row beside it.
#[tokio::test]
async fn grant_reads_the_grants_last_committed() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE carol LOGIN").await;
    let mut owner2 = open(&db.engine, "owner").await;
    let mut carol = open(&db.engine, "carol").await;
    ok(&mut db.owner, "CREATE TABLE r (a INT)").await;
    ok(&mut db.owner, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    ok(&mut db.owner, "SELECT 1").await;
    ok(&mut owner2, "GRANT SELECT ON r TO carol").await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON r TO carol WITH GRANT OPTION",
    )
    .await;
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE grantee = 'carol' AND object = 'public.r'"
        )
        .await,
        "1"
    );
    ok(&mut carol, "GRANT SELECT ON r TO alice").await;
}

/// A grant is recorded as given by the nearest role holding the grant option for the privilege
/// granted, never by a nearer role whose option is for another privilege; revoking that option
/// with `CASCADE` then takes the grant away.
#[tokio::test]
async fn the_grantor_holds_the_option_for_the_privilege_granted() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE erin LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE near",
        "CREATE ROLE mid",
        "CREATE ROLE far",
        "GRANT near TO erin",
        "GRANT mid TO erin",
        "GRANT far TO mid",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut erin = open(&db.engine, "erin").await;
    let mut dave = open(&db.engine, "dave").await;
    ok(&mut db.owner, "CREATE TABLE g (a INT)").await;
    ok(&mut db.owner, "GRANT UPDATE ON g TO near WITH GRANT OPTION").await;
    ok(&mut db.owner, "GRANT SELECT ON g TO far WITH GRANT OPTION").await;
    ok(&mut erin, "GRANT SELECT ON g TO dave").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT grantor FROM nusadb_privileges WHERE grantee = 'dave'"
        )
        .await,
        "far"
    );
    ok(&mut db.owner, "REVOKE SELECT ON g FROM far CASCADE").await;
    refused(&mut dave, "SELECT * FROM g", DENIED).await;
}

/// A `GRANT` naming several objects reads their owners and grants as last committed, as one naming
/// a single object does: in a `REPEATABLE READ` transaction it uses a grant option committed after
/// the snapshot, and records the grants as given by the role holding it.
#[tokio::test]
async fn a_grant_on_several_objects_reads_the_options_last_committed() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE erin LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE team",
        "GRANT team TO erin",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut erin = open(&db.engine, "erin").await;
    ok(&mut db.owner, "CREATE TABLE r1 (a INT)").await;
    ok(&mut db.owner, "CREATE TABLE r2 (a INT)").await;
    ok(&mut erin, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
    ok(&mut erin, "SELECT 1").await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON r1, r2 TO team WITH GRANT OPTION",
    )
    .await;
    ok(&mut erin, "GRANT SELECT ON r1, r2 TO dave").await;
    ok(&mut erin, "COMMIT").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(grantor, ',' ORDER BY object) FROM nusadb_privileges \
             WHERE grantee = 'dave'"
        )
        .await,
        "team,team"
    );
}

/// A grant and a revoke on one object never interleave: while one transaction has changed the
/// object's grants, another that grants or revokes on it is refused (`40001`, retryable), and the
/// first one's outcome stands.
#[tokio::test]
async fn grants_and_revokes_on_one_object_take_turns() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
    ok(&mut db.root, "CREATE ROLE carol LOGIN").await;
    let mut bob = open(&db.engine, "bob").await;
    let mut carol = open(&db.engine, "carol").await;
    ok(&mut db.owner, "CREATE TABLE r (a INT)").await;
    ok(&mut db.owner, "CREATE TABLE other (a INT)").await;
    ok(&mut db.owner, "GRANT SELECT ON r TO bob WITH GRANT OPTION").await;

    // An uncommitted dependent grant: the cascade cannot run past it.
    ok(&mut bob, "BEGIN").await;
    ok(&mut bob, "GRANT SELECT ON r TO carol").await;
    refused(
        &mut db.owner,
        "REVOKE SELECT ON r FROM bob CASCADE",
        "40001",
    )
    .await;
    // Another object's grants are not held.
    ok(&mut db.owner, "GRANT SELECT ON other TO carol").await;
    ok(&mut bob, "COMMIT").await;
    ok(&mut carol, "SELECT * FROM r").await;
    ok(&mut db.owner, "REVOKE SELECT ON r FROM bob CASCADE").await;
    refused(&mut carol, "SELECT * FROM r", DENIED).await;

    // An uncommitted revoke: a grant through the option it takes away cannot slip in.
    ok(&mut db.owner, "GRANT SELECT ON r TO bob WITH GRANT OPTION").await;
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "REVOKE SELECT ON r FROM bob CASCADE").await;
    refused(&mut bob, "GRANT SELECT ON r TO carol", "40001").await;
    ok(&mut db.owner, "COMMIT").await;
    refused(&mut bob, "GRANT SELECT ON r TO carol", DENIED).await;
    refused(&mut carol, "SELECT * FROM r", DENIED).await;

    // A rolled-back savepoint gives the object back.
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "SAVEPOINT s").await;
    ok(&mut db.owner, "GRANT SELECT ON r TO carol").await;
    ok(&mut db.owner, "ROLLBACK TO SAVEPOINT s").await;
    ok(&mut db.root, "GRANT SELECT ON r TO carol").await;
    ok(&mut db.owner, "COMMIT").await;
    ok(&mut carol, "SELECT * FROM r").await;
}

/// The grantor a grant is recorded with, read back.
async fn grantor_of(db: &mut Db, grantee: &str, object: &str) -> String {
    one(
        &mut db.root,
        &format!(
            "SELECT grantor FROM nusadb_privileges WHERE grantee = '{grantee}' AND object = \
             'public.{object}'"
        ),
    )
    .await
}

/// A grant made through a grant option is recorded as given by the role that holds the option: the
/// session's own role when it holds it, else the nearest role it inherits that does, and the
/// object's owner when the session holds the owner's rights or is a superuser. Revoking that role's
/// privilege or option then reaches the grant.
#[tokio::test]
async fn a_grant_is_recorded_as_given_by_the_role_holding_the_option() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE erin LOGIN",
        "CREATE ROLE team",
        "CREATE ROLE team2",
        "CREATE ROLE owners",
        "GRANT team TO erin",
        "GRANT team2 TO team",
        "GRANT owners TO erin",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut erin = open(&db.engine, "erin").await;
    for t in ["g1", "g2", "g3", "g4", "g5", "g6"] {
        ok(&mut db.owner, &format!("CREATE TABLE {t} (a INT)")).await;
    }

    // Through one role: the role is the grantor, and revoking from it reaches the grant.
    ok(
        &mut db.owner,
        "GRANT SELECT ON g1 TO team WITH GRANT OPTION",
    )
    .await;
    ok(&mut erin, "GRANT SELECT ON g1 TO dave").await;
    assert_eq!(grantor_of(&mut db, "dave", "g1").await, "team");
    refused(&mut db.owner, "REVOKE SELECT ON g1 FROM team", "2BP01").await;
    ok(&mut db.owner, "REVOKE SELECT ON g1 FROM team CASCADE").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE object = 'public.g1'"
        )
        .await,
        "0"
    );

    // Through a role of a role, and taking back only the option.
    ok(
        &mut db.owner,
        "GRANT SELECT ON g2 TO team2 WITH GRANT OPTION",
    )
    .await;
    ok(&mut erin, "GRANT SELECT ON g2 TO dave").await;
    assert_eq!(grantor_of(&mut db, "dave", "g2").await, "team2");
    refused(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON g2 FROM team2",
        "2BP01",
    )
    .await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON g2 FROM team2 CASCADE",
    )
    .await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE object = 'public.g2' AND grantee = 'dave'"
        )
        .await,
        "0"
    );

    // Held both directly and through a role: the session's own grant option counts first.
    ok(
        &mut db.owner,
        "GRANT SELECT ON g3 TO team WITH GRANT OPTION",
    )
    .await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON g3 TO erin WITH GRANT OPTION",
    )
    .await;
    ok(&mut erin, "GRANT SELECT ON g3 TO dave").await;
    assert_eq!(grantor_of(&mut db, "dave", "g3").await, "erin");

    // Held by two roles: the nearer one.
    ok(
        &mut db.owner,
        "GRANT SELECT ON g4 TO team2 WITH GRANT OPTION",
    )
    .await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON g4 TO team WITH GRANT OPTION",
    )
    .await;
    ok(&mut erin, "GRANT SELECT ON g4 TO dave").await;
    assert_eq!(grantor_of(&mut db, "dave", "g4").await, "team");

    // With the owner's rights through a membership: the owner.
    ok(&mut db.root, "ALTER TABLE g5 OWNER TO owners").await;
    ok(&mut erin, "GRANT SELECT ON g5 TO dave WITH GRANT OPTION").await;
    assert_eq!(grantor_of(&mut db, "dave", "g5").await, "owners");

    // A superuser grants as the owner.
    ok(&mut db.root, "GRANT SELECT ON g6 TO dave").await;
    assert_eq!(grantor_of(&mut db, "dave", "g6").await, "owner");
}

/// A grant on several objects at once finds the grantor of each on its own.
#[tokio::test]
async fn a_grant_on_many_objects_finds_each_grantor() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE erin LOGIN",
        "CREATE ROLE team",
        "CREATE ROLE owners",
        "GRANT team TO erin",
        "GRANT owners TO erin",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut erin = open(&db.engine, "erin").await;
    for t in ["wa", "wb", "wc"] {
        ok(&mut db.owner, &format!("CREATE TABLE {t} (a INT)")).await;
    }
    ok(&mut db.root, "ALTER TABLE wb OWNER TO owners").await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON wc TO team WITH GRANT OPTION",
    )
    .await;
    ok(&mut db.root, "GRANT SELECT ON wa, wb TO carol").await;
    assert_eq!(grantor_of(&mut db, "carol", "wa").await, "owner");
    assert_eq!(grantor_of(&mut db, "carol", "wb").await, "owners");
    ok(&mut erin, "GRANT SELECT ON wb, wc TO dave").await;
    assert_eq!(grantor_of(&mut db, "dave", "wb").await, "owners");
    assert_eq!(grantor_of(&mut db, "dave", "wc").await, "team");
    refused(&mut erin, "GRANT SELECT ON wa, wc TO dave", DENIED).await;
}
