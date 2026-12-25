//! A temporary table belongs to the session that made it.
//!
//! Another session reaches nothing in a session's temporary schema unless it is a superuser: a role
//! that is not one is refused as for a schema it has no access to (`42501`), and passes over it in
//! its `search_path`. A superuser is refused (`0A000`) every statement that reads or writes the
//! rows there or changes how they are stored, but may drop, rename, grant, comment on, lock,
//! analyze or vacuum what is there, or define a view over it, as with any object. That holds over both
//! protocols, by a qualified name, through `search_path`, through a view, and through a permanent
//! table that a temporary table inherits from. The session's own use is unchanged, and it goes on
//! after a superuser dropped or renamed its tables.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::sync::Arc;

use nusadb_core::StorageEngine;
use wire_session::{Conn, DENIED, Db, ROOT, ok, one, open, refused, run, run_as};

/// The superuser's refusal.
const OTHER_SESSION: &str = "0A000";

/// The temporary schema of the session on `conn`, made by a temporary table `probe` if it has none.
async fn temp_schema(conn: &mut Conn) -> String {
    ok(conn, "CREATE TEMP TABLE IF NOT EXISTS probe (a INT)").await;
    one(
        conn,
        "SELECT table_schema FROM information_schema.tables WHERE table_name = 'probe'",
    )
    .await
}

/// What the session on `conn` sees of its table `ta`: its rows, then its columns.
async fn own_view(conn: &mut Conn) -> (String, String) {
    let rows = one(
        conn,
        "SELECT string_agg(CAST(a AS TEXT), ',' ORDER BY a) FROM ta",
    )
    .await;
    let columns = one(
        conn,
        "SELECT string_agg(column_name, ',' ORDER BY ordinal_position) FROM \
         information_schema.columns WHERE table_name = 'ta'",
    )
    .await;
    (rows, columns)
}

/// The statements another session tries on the temporary table `{t}` that read or write its rows
/// or change how they are stored: refused to every role.
const ROW_STATEMENTS: &[&str] = &[
    "SELECT a FROM {t}",
    "SELECT a FROM {t} FOR UPDATE",
    "EXPLAIN SELECT a FROM {t}",
    "SELECT count(*) FROM shared JOIN {t} USING (a)",
    "WITH c AS (SELECT a FROM {t}) SELECT count(*) FROM c",
    "INSERT INTO {t} VALUES (2)",
    "INSERT INTO shared SELECT a FROM {t}",
    "UPDATE {t} SET a = 3",
    "DELETE FROM {t}",
    "TRUNCATE {t}",
    "ALTER TABLE {t} ADD COLUMN b INT",
    "ALTER TABLE {t} ADD PRIMARY KEY (a)",
    "ALTER TABLE {t} ADD CONSTRAINT u UNIQUE (a)",
    "ALTER TABLE {t} ALTER COLUMN a TYPE BIGINT",
    "ALTER TABLE {t} OWNER TO alice",
    "CREATE INDEX i ON {t} (a)",
    "COPY {t} TO STDOUT",
    "COPY (SELECT a FROM {t}) TO STDOUT",
    "REINDEX TABLE {t}",
    "CREATE TABLE copied AS SELECT a FROM {t}",
    "ALTER TABLE {t} ENABLE ROW LEVEL SECURITY",
];

/// The statements another session tries on the temporary table `{t}` that touch only its catalog
/// entries: refused to a role that is not a superuser, which has no access to the schema at all.
const DEFINITION_STATEMENTS: &[&str] = &[
    "DROP TABLE {t}",
    "ALTER TABLE {t} RENAME COLUMN a TO c",
    "ALTER TABLE {t} RENAME TO tz",
    "COMMENT ON TABLE {t} IS 'x'",
    "COMMENT ON COLUMN {t}.a IS 'x'",
    "GRANT SELECT ON {t} TO alice",
    "REVOKE SELECT ON {t} FROM alice",
    "ANALYZE {t}",
    "VACUUM {t}",
    "VACUUM ANALYZE {t}",
    "CREATE VIEW v AS SELECT a FROM {t}",
    "CREATE TABLE refers (a INT REFERENCES {t} (a))",
];

/// Every statement of `statements`, run by `other` on the table `ta` of the session `own`, over
/// the simple and the extended protocol, is refused with `code`, and `own` still sees its table as
/// it was.
async fn refused_everywhere(own: &mut Conn, other: &mut Conn, statements: &[&str], code: &str) {
    let schema = temp_schema(own).await;
    let before = own_view(own).await;
    for extended in [false, true] {
        for statement in statements {
            // `COPY` takes the simple protocol only.
            if extended && statement.starts_with("COPY") {
                continue;
            }
            let sql = statement.replace("{t}", &format!("{schema}.ta"));
            match run_as(other, &sql, extended).await {
                Err(got) => assert_eq!(got, code, "`{sql}` (extended: {extended})"),
                Ok(rows) => panic!("`{sql}` (extended: {extended}) was let through: {rows:?}"),
            }
        }
    }
    assert_eq!(own_view(own).await, before);
}

/// A second session of the same role, another role holding every privilege on the table, and a
/// superuser are all kept out of the rows of a session's temporary table; only the superuser may
/// touch its catalog entries.
#[tokio::test]
async fn no_other_session_reaches_a_temporary_table() {
    let mut db = Db::new().await;
    ok(
        &mut db.root,
        "GRANT CREATE ON SCHEMA public TO owner, alice",
    )
    .await;
    ok(&mut db.root, "CREATE TABLE shared (a INT)").await;
    ok(&mut db.root, "GRANT ALL ON shared TO owner, alice").await;
    ok(&mut db.owner, "CREATE TEMP TABLE ta (a INT)").await;
    ok(&mut db.owner, "INSERT INTO ta VALUES (1)").await;
    let schema = temp_schema(&mut db.owner).await;
    ok(&mut db.owner, &format!("GRANT ALL ON {schema}.ta TO alice")).await;
    let mut second = open(&db.engine, "owner").await;
    let mut alice = open(&db.engine, "alice").await;
    let mut root = open(&db.engine, ROOT).await;
    for conn in [&mut second, &mut alice] {
        refused_everywhere(&mut db.owner, conn, ROW_STATEMENTS, DENIED).await;
        refused_everywhere(&mut db.owner, conn, DEFINITION_STATEMENTS, DENIED).await;
        refused(conn, &format!("BEGIN; LOCK TABLE {schema}.ta"), DENIED).await;
        let _ = run(conn, "ROLLBACK").await;
    }
    refused_everywhere(&mut db.owner, &mut root, ROW_STATEMENTS, OTHER_SESSION).await;
    // A sequence of the temporary schema, the schema itself, and the grants on its tables.
    ok(&mut db.owner, "CREATE TEMP TABLE ts (id SERIAL, a INT)").await;
    for sql in [
        format!("SELECT nextval('{schema}.ts_id_seq')"),
        format!("ALTER SEQUENCE {schema}.ts_id_seq RESTART WITH 50"),
        format!("DROP SEQUENCE {schema}.ts_id_seq"),
        format!("GRANT USAGE ON SEQUENCE {schema}.ts_id_seq TO alice"),
        format!("DROP SCHEMA {schema} CASCADE"),
        format!("GRANT USAGE ON SCHEMA {schema} TO alice"),
        format!("GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO alice"),
        format!("COMMENT ON SCHEMA {schema} IS 'x'"),
        format!("REINDEX SCHEMA {schema}"),
        format!("ALTER SCHEMA {schema} OWNER TO alice"),
    ] {
        refused(&mut second, &sql, DENIED).await;
    }
    // The sequence's values are the session's: a superuser may not draw or reset them.
    for sql in [
        format!("SELECT nextval('{schema}.ts_id_seq')"),
        format!("ALTER SEQUENCE {schema}.ts_id_seq RESTART WITH 50"),
    ] {
        refused(&mut root, &sql, OTHER_SESSION).await;
    }
    // A create there: the non-superuser is refused as for any use of the schema, the superuser
    // for creating in another session's temporary schema.
    for (conn, code) in [(&mut second, DENIED), (&mut root, "42P16")] {
        refused(
            conn,
            &format!("CREATE TABLE IF NOT EXISTS {schema}.made (a INT)"),
            code,
        )
        .await;
    }
    ok(&mut db.owner, "INSERT INTO ts (a) VALUES (1)").await;
    assert_eq!(one(&mut db.owner, "SELECT max(id) FROM ts").await, "1");
    // A rebuild of every table passes over the session's temporary table, so the lock its open
    // write holds does not refuse it.
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "INSERT INTO ts (a) VALUES (0)").await;
    ok(&mut root, "REINDEX DATABASE").await;
    ok(&mut db.owner, "ROLLBACK").await;
}

/// Through `search_path`, a role that is not a superuser passes over another session's temporary
/// schema and does not find the name; a superuser finds it, is refused its rows, and may drop it.
#[tokio::test]
async fn search_path_passes_over_another_sessions_temporary_schema() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TEMP TABLE ta (a INT)").await;
    let schema = temp_schema(&mut db.owner).await;
    let mut second = open(&db.engine, "owner").await;
    let mut root = open(&db.engine, ROOT).await;
    // `COPY` refuses a role that is not a superuser a table it does not find (`42501`), as for any
    // missing table.
    for (conn, code, copy) in [
        (&mut second, "42P01", DENIED),
        (&mut root, OTHER_SESSION, "42P01"),
    ] {
        ok(conn, &format!("SET search_path = {schema}, public")).await;
        for extended in [false, true] {
            for sql in ["SELECT a FROM ta", "INSERT INTO ta VALUES (1)"] {
                assert_eq!(
                    run_as(conn, sql, extended).await.unwrap_err(),
                    code,
                    "{sql}"
                );
            }
        }
        refused(conn, "COPY ta TO STDOUT", copy).await;
        refused(conn, "REINDEX TABLE ta", "42P01").await;
    }
    for extended in [false, true] {
        assert_eq!(
            run_as(&mut second, "DROP TABLE ta", extended)
                .await
                .unwrap_err(),
            "42P01"
        );
    }
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM ta").await, "0");
    ok(&mut root, "DROP TABLE ta").await;
    refused(&mut db.owner, "SELECT count(*) FROM ta", "42P01").await;
}

/// A permanent view another session made over its temporary table reads nothing for anyone else.
#[tokio::test]
async fn a_view_over_a_temporary_table_does_not_reach_it_from_another_session() {
    let mut db = Db::new().await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(&mut db.owner, "CREATE TEMP TABLE ta (a INT)").await;
    ok(&mut db.owner, "INSERT INTO ta VALUES (1)").await;
    let schema = temp_schema(&mut db.owner).await;
    ok(
        &mut db.owner,
        &format!("CREATE VIEW peek AS SELECT a FROM {schema}.ta"),
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT, INSERT ON peek TO alice").await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM peek").await, "1");
    let mut second = open(&db.engine, "owner").await;
    let mut root = open(&db.engine, ROOT).await;
    // The view reads as its owner, who reaches the table from its own session only.
    for conn in [&mut second, &mut db.alice] {
        refused(conn, "SELECT a FROM peek", DENIED).await;
        refused(conn, "INSERT INTO peek VALUES (2)", DENIED).await;
    }
    refused(&mut root, "SELECT a FROM peek", DENIED).await;
    refused(&mut root, "INSERT INTO peek VALUES (2)", OTHER_SESSION).await;
    // Read as the reader, the superuser is told the table is another session's.
    ok(
        &mut db.owner,
        "ALTER VIEW peek SET (security_invoker = true)",
    )
    .await;
    refused(&mut root, "SELECT a FROM peek", OTHER_SESSION).await;
    refused(&mut root, "INSERT INTO peek VALUES (2)", OTHER_SESSION).await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM ta").await, "1");
}

/// The information schema lists a session's own temporary tables and schema, and none of another
/// session's.
#[tokio::test]
async fn the_information_schema_lists_only_the_sessions_own_temporary_tables() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TEMP TABLE ta (a INT PRIMARY KEY)").await;
    let schema = temp_schema(&mut db.owner).await;
    let mut second = open(&db.engine, "owner").await;
    let mut root = open(&db.engine, ROOT).await;
    let queries = [
        format!("SELECT count(*) FROM information_schema.tables WHERE table_schema = '{schema}'"),
        format!("SELECT count(*) FROM information_schema.columns WHERE table_schema = '{schema}'"),
        format!(
            "SELECT count(*) FROM information_schema.table_constraints WHERE table_schema = \
             '{schema}'"
        ),
        format!("SELECT count(*) FROM information_schema.schemata WHERE schema_name = '{schema}'"),
    ];
    for sql in &queries {
        assert_ne!(one(&mut db.owner, sql).await, "0", "{sql}");
        assert_eq!(one(&mut second, sql).await, "0", "{sql}");
        assert_eq!(one(&mut root, sql).await, "0", "{sql}");
    }
}

/// A query or write on a permanent table passes over the temporary tables of other sessions that
/// inherit from it, as if they were not there, and leaves their rows alone. A change to the
/// permanent table that would change them too is refused.
#[tokio::test]
async fn a_parent_passes_over_another_sessions_temporary_child() {
    let mut db = Db::new().await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(&mut db.owner, "CREATE TABLE parent (a INT)").await;
    ok(&mut db.owner, "INSERT INTO parent VALUES (1)").await;
    ok(
        &mut db.owner,
        "CREATE TEMP TABLE child () INHERITS (parent)",
    )
    .await;
    ok(&mut db.owner, "INSERT INTO child VALUES (5)").await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM parent").await, "2");
    let mut second = open(&db.engine, "owner").await;
    let mut root = open(&db.engine, ROOT).await;
    for conn in [&mut second, &mut root] {
        for extended in [false, true] {
            let rows = run_as(conn, "SELECT a FROM parent ORDER BY a", extended)
                .await
                .unwrap();
            assert_eq!(rows, vec![vec![Some("1".to_owned())]]);
        }
        ok(conn, "UPDATE parent SET a = a").await;
        ok(conn, "DELETE FROM parent WHERE a = 5").await;
    }
    refused(&mut second, "ALTER TABLE parent ADD COLUMN b INT", DENIED).await;
    refused(
        &mut root,
        "ALTER TABLE parent ADD COLUMN b INT",
        OTHER_SESSION,
    )
    .await;
    ok(&mut second, "TRUNCATE parent").await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM child").await, "1");
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM parent").await, "1");
}

/// A temporary table is a partition only of a temporary table, and a foreign key joins two
/// temporary tables or two permanent ones.
#[tokio::test]
async fn temporary_and_permanent_tables_are_not_joined_by_partitions_or_keys() {
    let mut db = Db::new().await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(
        &mut db.owner,
        "CREATE TABLE p (a INT PRIMARY KEY) PARTITION BY RANGE (a)",
    )
    .await;
    ok(&mut db.owner, "CREATE TABLE k (a INT PRIMARY KEY)").await;
    refused(
        &mut db.owner,
        "CREATE TEMP TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "42809",
    )
    .await;
    refused(
        &mut db.owner,
        "CREATE TEMP TABLE r (a INT REFERENCES k (a))",
        "42P16",
    )
    .await;
    ok(&mut db.owner, "CREATE TEMP TABLE tk (a INT PRIMARY KEY)").await;
    let schema = temp_schema(&mut db.owner).await;
    refused(
        &mut db.owner,
        &format!("CREATE TABLE r (a INT REFERENCES {schema}.tk (a))"),
        "42P16",
    )
    .await;
    ok(&mut db.owner, "CREATE TEMP TABLE r (a INT)").await;
    refused(
        &mut db.owner,
        "ALTER TABLE r ADD FOREIGN KEY (a) REFERENCES k (a)",
        "42P16",
    )
    .await;
    // Temporary on both sides.
    ok(
        &mut db.owner,
        "CREATE TEMP TABLE tr (a INT REFERENCES tk (a))",
    )
    .await;
    ok(&mut db.owner, "INSERT INTO tk VALUES (1)").await;
    ok(&mut db.owner, "INSERT INTO tr VALUES (1)").await;
    refused(&mut db.owner, "INSERT INTO tr VALUES (2)", "23503").await;
    ok(
        &mut db.owner,
        "CREATE TEMP TABLE tp (a INT) PARTITION BY RANGE (a)",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE TEMP TABLE tp1 PARTITION OF tp FOR VALUES FROM (0) TO (10)",
    )
    .await;
    refused(
        &mut db.owner,
        "CREATE TABLE tp2 PARTITION OF tp FOR VALUES FROM (10) TO (20)",
        "42809",
    )
    .await;
    ok(&mut db.owner, "INSERT INTO tp VALUES (3)").await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM tp").await, "1");
}

/// A session keeps doing everything with its own temporary tables, by a bare or a qualified name,
/// over either protocol.
#[tokio::test]
async fn a_session_keeps_using_its_own_temporary_tables() {
    let mut db = Db::new().await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA public TO owner").await;
    let schema = temp_schema(&mut db.owner).await;
    for (round, prefix) in [String::new(), format!("{schema}.")].iter().enumerate() {
        for extended in [false, true] {
            let t = format!("{prefix}ta");
            for sql in [
                "CREATE TEMP TABLE ta (id SERIAL, a INT)".to_owned(),
                format!("INSERT INTO {t} (a) VALUES (1), (2)"),
                format!("UPDATE {t} SET a = a + 10"),
                format!("DELETE FROM {t} WHERE a = 12"),
                format!("SELECT a FROM {t} FOR UPDATE"),
                format!("ALTER TABLE {t} ADD COLUMN b INT"),
                format!("ALTER TABLE {t} RENAME COLUMN b TO c"),
                format!("ALTER TABLE {t} ADD PRIMARY KEY (id)"),
                format!("ALTER TABLE {t} ADD CONSTRAINT u{round}{extended} UNIQUE (a)"),
                format!("CREATE INDEX i{round}{extended} ON {t} (a)"),
                format!("COMMENT ON TABLE {t} IS 'mine'"),
                format!("GRANT SELECT ON {schema}.ta TO alice"),
                format!("REVOKE SELECT ON {schema}.ta FROM alice"),
                format!("ANALYZE {t}"),
                format!("REINDEX TABLE {t}"),
                format!("ALTER TABLE {t} RENAME TO tz"),
            ] {
                if let Err(code) = run_as(&mut db.owner, &sql, extended).await {
                    panic!("`{sql}` (extended: {extended}) was refused with {code}");
                }
            }
            assert_eq!(
                one(&mut db.owner, &format!("SELECT a FROM {prefix}tz")).await,
                "11"
            );
            ok(&mut db.owner, &format!("COPY {prefix}tz (a) TO STDOUT")).await;
            ok(&mut db.owner, &format!("TRUNCATE {prefix}tz")).await;
            ok(&mut db.owner, &format!("DROP TABLE {prefix}tz")).await;
        }
    }
    ok(&mut db.owner, "BEGIN").await;
    ok(
        &mut db.owner,
        "CREATE TEMP TABLE gone (a INT) ON COMMIT DROP",
    )
    .await;
    ok(&mut db.owner, "INSERT INTO gone VALUES (1)").await;
    ok(&mut db.owner, "COMMIT").await;
    refused(&mut db.owner, "SELECT * FROM gone", "42P01").await;
    ok(
        &mut db.owner,
        "CREATE TEMP TABLE emptied (a INT) ON COMMIT DELETE ROWS",
    )
    .await;
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "INSERT INTO emptied VALUES (1)").await;
    assert_eq!(
        one(&mut db.owner, "SELECT count(*) FROM emptied").await,
        "1"
    );
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(
        one(&mut db.owner, "SELECT count(*) FROM emptied").await,
        "0"
    );
}

/// A schema an earlier release let a user name like a temporary schema is no session's: every
/// session reads and writes its tables, and a session's end leaves it.
#[tokio::test]
async fn a_users_schema_named_like_a_temporary_schema_stays_reachable() {
    let engine: Arc<dyn StorageEngine> = Arc::new(nusadb_btree::BtreeEngine::new());
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    engine.create_schema(txn, "nusadb_temp_900000").unwrap();
    engine
        .create_table(
            txn,
            &nusadb_core::engine::TableDef {
                schema: "nusadb_temp_900000".to_owned(),
                name: "orders".to_owned(),
                columns: vec![nusadb_core::engine::ColumnDef {
                    name: "id".to_owned(),
                    ty: nusadb_core::engine::ColumnType::Int,
                    nullable: true,
                }],
            },
        )
        .unwrap();
    engine.commit(txn).unwrap();
    let mut a = open(&engine, ROOT).await;
    let mut b = open(&engine, ROOT).await;
    temp_schema(&mut a).await;
    temp_schema(&mut b).await;
    for (conn, id) in [(&mut a, 1), (&mut b, 2)] {
        ok(
            conn,
            &format!("INSERT INTO nusadb_temp_900000.orders VALUES ({id})"),
        )
        .await;
        ok(conn, "UPDATE nusadb_temp_900000.orders SET id = id").await;
    }
    drop(a);
    assert_eq!(
        one(&mut b, "SELECT count(*) FROM nusadb_temp_900000.orders").await,
        "2"
    );
    ok(&mut b, "DELETE FROM nusadb_temp_900000.orders WHERE id = 1").await;
    let mut c = open(&engine, ROOT).await;
    assert_eq!(
        one(&mut c, "SELECT count(*) FROM nusadb_temp_900000.orders").await,
        "1"
    );
}

/// The views, sequences and indexes of a session's temporary schema are its own too.
#[tokio::test]
async fn views_sequences_and_indexes_of_a_temporary_schema_stay_with_it() {
    let db = Db::new().await;
    // A superuser may make a view and a sequence in its own temporary schema by naming it.
    let mut own = open(&db.engine, ROOT).await;
    let schema = temp_schema(&mut own).await;
    ok(&mut own, "CREATE TEMP TABLE ta (a INT)").await;
    ok(&mut own, "INSERT INTO ta VALUES (1)").await;
    ok(&mut own, "CREATE INDEX tai ON ta (a)").await;
    ok(
        &mut own,
        &format!("CREATE VIEW {schema}.tv AS SELECT a FROM {schema}.ta"),
    )
    .await;
    ok(&mut own, &format!("CREATE SEQUENCE {schema}.tq")).await;
    let mut other = open(&db.engine, ROOT).await;
    for sql in [
        format!("SELECT a FROM {schema}.tv"),
        format!("SELECT nextval('{schema}.tq')"),
        format!("ALTER SEQUENCE {schema}.tq RESTART WITH 50"),
        format!("REINDEX INDEX {schema}.tai"),
    ] {
        refused(&mut other, &sql, OTHER_SESSION).await;
    }
    // An index name is looked up as through the search path: one of another session's temporary
    // tables is not found by its bare name unless the path names that schema.
    refused(&mut other, "DROP INDEX tai", "42704").await;
    refused(&mut other, "COMMENT ON INDEX tai IS 'x'", "42704").await;
    ok(&mut other, "DROP INDEX IF EXISTS tai").await;
    assert_eq!(
        one(&mut own, &format!("SELECT a FROM {schema}.tv")).await,
        "1"
    );
    assert_eq!(
        one(&mut own, &format!("SELECT nextval('{schema}.tq')")).await,
        "1"
    );
    // The superuser may drop them, as it may drop any object.
    ok(&mut other, &format!("SET search_path = {schema}, public")).await;
    ok(&mut other, "COMMENT ON INDEX tai IS 'x'").await;
    ok(&mut other, "DROP INDEX tai").await;
    ok(&mut other, &format!("DROP VIEW {schema}.tv")).await;
    ok(&mut other, &format!("DROP SEQUENCE {schema}.tq")).await;
    refused(&mut own, &format!("SELECT a FROM {schema}.tv"), "42P01").await;
    refused(&mut own, &format!("SELECT nextval('{schema}.tq')"), "42704").await;
    refused(&mut own, "DROP INDEX tai", "42704").await;
}

/// A routine body or a `DO` block another session runs reaches nothing in a session's temporary
/// schema either: the body is resolved as the session running it.
#[tokio::test]
async fn a_routine_body_does_not_reach_another_sessions_temporary_table() {
    let db = Db::new().await;
    let mut own = open(&db.engine, ROOT).await;
    ok(&mut own, "CREATE TEMP TABLE ta (a INT)").await;
    ok(&mut own, "INSERT INTO ta VALUES (1)").await;
    let schema = temp_schema(&mut own).await;
    ok(
        &mut own,
        &format!(
            "CREATE FUNCTION peek() RETURNS BIGINT AS $$ BEGIN RETURN (SELECT count(*) FROM \
             {schema}.ta); END $$ LANGUAGE nusascript"
        ),
    )
    .await;
    assert_eq!(one(&mut own, "SELECT peek()").await, "1");
    let mut other = open(&db.engine, ROOT).await;
    for extended in [false, true] {
        for sql in [
            "SELECT peek()".to_owned(),
            format!("DO $$ BEGIN DELETE FROM {schema}.ta; END $$"),
        ] {
            assert_eq!(
                run_as(&mut other, &sql, extended).await.unwrap_err(),
                OTHER_SESSION,
                "{sql}"
            );
        }
    }
    assert_eq!(one(&mut own, "SELECT count(*) FROM ta").await, "1");
}

/// What the session on `conn` reads from its table `ta`: its rows, or the code it is refused with.
async fn rows_of_ta(conn: &mut Conn) -> Result<Vec<Vec<Option<String>>>, String> {
    run(conn, "SELECT a FROM ta").await
}

/// Wait until the session that owned `schema` has ended and its schema is gone.
async fn schema_dropped(root: &mut Conn, schema: &str) {
    let sql =
        format!("SELECT count(*) FROM information_schema.schemata WHERE schema_name = '{schema}'");
    for _ in 0..200 {
        if one(root, &sql).await == "0" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the temporary schema {schema} outlived its session");
}

/// A superuser may drop, rename, grant, revoke, comment on, lock, analyze and vacuum another
/// session's temporary objects, and define a view over them, over either protocol; the owning
/// session sees the change, and the rows stay its own. A role that is not a superuser may do none
/// of it.
#[tokio::test]
async fn a_superuser_may_change_the_catalog_entries_of_another_sessions_temporary_objects() {
    let db = Db::new().await;
    // (statement, then what the owner reads from `ta`: its row, or the code it is refused with)
    let cases: &[(&str, Result<&str, &str>)] = &[
        ("DROP TABLE {t}", Err("42P01")),
        ("DROP TABLE IF EXISTS {t}", Err("42P01")),
        ("DROP TABLE {t} CASCADE", Err("42P01")),
        ("ALTER TABLE {t} RENAME TO tz", Err("42P01")),
        ("ALTER TABLE IF EXISTS {t} RENAME TO tz", Err("42P01")),
        ("ALTER TABLE {t} RENAME COLUMN a TO c", Err("42703")),
        ("DROP SCHEMA {s} CASCADE", Err("42P01")),
        ("COMMENT ON TABLE {t} IS 'x'", Ok("1")),
        ("COMMENT ON COLUMN {t}.a IS 'x'", Ok("1")),
        ("COMMENT ON SCHEMA {s} IS 'x'", Ok("1")),
        ("GRANT SELECT ON {t} TO alice", Ok("1")),
        ("REVOKE ALL ON {t} FROM alice", Ok("1")),
        ("GRANT USAGE ON SCHEMA {s} TO alice", Ok("1")),
        ("GRANT SELECT ON ALL TABLES IN SCHEMA {s} TO alice", Ok("1")),
        ("REVOKE ALL ON ALL TABLES IN SCHEMA {s} FROM alice", Ok("1")),
        ("ALTER SCHEMA {s} OWNER TO alice", Ok("1")),
        ("ANALYZE {t}", Ok("1")),
        ("ANALYZE {t} (a)", Ok("1")),
        ("VACUUM {t}", Ok("1")),
        ("VACUUM FULL {t}", Ok("1")),
        ("VACUUM ANALYZE {t}", Ok("1")),
        ("VACUUM (ANALYZE) {t} (a)", Ok("1")),
        ("REINDEX SCHEMA {s}", Ok("1")),
        ("CREATE VIEW peek AS SELECT a FROM {t}", Ok("1")),
    ];
    for extended in [false, true] {
        for (statement, after) in cases {
            let mut own = open(&db.engine, "owner").await;
            ok(&mut own, "CREATE TEMP TABLE ta (a INT)").await;
            ok(&mut own, "INSERT INTO ta VALUES (1)").await;
            let schema = temp_schema(&mut own).await;
            let sql = statement
                .replace("{t}", &format!("{schema}.ta"))
                .replace("{s}", &schema);
            for user in ["owner", "alice"] {
                let mut other = open(&db.engine, user).await;
                assert_eq!(
                    run_as(&mut other, &sql, extended).await.unwrap_err(),
                    DENIED,
                    "{sql} as {user}"
                );
            }
            let mut root = open(&db.engine, ROOT).await;
            if let Err(code) = run_as(&mut root, &sql, extended).await {
                panic!("`{sql}` (extended: {extended}) was refused with {code}");
            }
            let seen = rows_of_ta(&mut own).await;
            match after {
                Ok(row) => {
                    assert_eq!(seen, Ok(vec![vec![Some((*row).to_owned())]]), "{sql}");
                    // Whatever the superuser changed, the rows stay out of its reach, and out of
                    // the reach of a role it granted something there.
                    refused(
                        &mut root,
                        &format!("SELECT a FROM {schema}.ta"),
                        OTHER_SESSION,
                    )
                    .await;
                    let mut alice = open(&db.engine, "alice").await;
                    refused(&mut alice, &format!("SELECT a FROM {schema}.ta"), DENIED).await;
                },
                Err(code) => assert_eq!(seen, Err((*code).to_owned()), "{sql}"),
            }
            if statement.starts_with("CREATE VIEW") {
                refused(&mut root, "SELECT a FROM peek", OTHER_SESSION).await;
                ok(&mut root, "DROP VIEW peek").await;
            }
        }
    }
}

/// A superuser's lock on another session's temporary table holds until its transaction ends, and
/// the rows, the sequence values, a key into the table, a sequence a column draws from and a
/// relation made in that schema stay refused to it.
#[tokio::test]
async fn a_superusers_lock_holds_and_the_rows_stay_refused() {
    let db = Db::new().await;
    let mut own = open(&db.engine, "owner").await;
    ok(&mut own, "CREATE TEMP TABLE ta (a INT)").await;
    let schema = temp_schema(&mut own).await;
    let mut root = open(&db.engine, ROOT).await;
    ok(&mut root, "BEGIN").await;
    ok(
        &mut root,
        &format!("LOCK TABLE {schema}.ta IN ACCESS EXCLUSIVE MODE"),
    )
    .await;
    refused(&mut own, "INSERT INTO ta VALUES (2)", "40001").await;
    ok(&mut root, "COMMIT").await;
    ok(&mut own, "INSERT INTO ta VALUES (2)").await;
    // `ANALYZE` and `VACUUM ANALYZE` pass over the rows: they take no statistics of the table, its
    // owner does.
    ok(&mut root, &format!("ANALYZE {schema}.ta")).await;
    ok(&mut root, &format!("VACUUM ANALYZE {schema}.ta")).await;
    let id = db
        .engine
        .lookup_table_in(&schema, "ta")
        .unwrap()
        .unwrap()
        .id;
    assert!(db.engine.table_stats(id).unwrap().is_none());
    ok(&mut own, "ANALYZE ta").await;
    assert!(db.engine.table_stats(id).unwrap().is_some());
    ok(&mut own, "CREATE TEMP TABLE tk (id SERIAL PRIMARY KEY)").await;
    for (sql, code) in [
        (
            format!("ALTER TABLE {schema}.ta ADD COLUMN b INT"),
            OTHER_SESSION,
        ),
        (
            format!("ALTER TABLE {schema}.ta OWNER TO alice"),
            OTHER_SESSION,
        ),
        (
            format!("SELECT nextval('{schema}.tk_id_seq')"),
            OTHER_SESSION,
        ),
        (
            format!("ALTER SEQUENCE {schema}.tk_id_seq RESTART WITH 9"),
            OTHER_SESSION,
        ),
        (format!("REINDEX TABLE {schema}.ta"), OTHER_SESSION),
        (
            format!("CREATE TABLE refers (id INT REFERENCES {schema}.tk (id))"),
            "42P16",
        ),
        (
            format!("CREATE TEMP TABLE refers (id INT REFERENCES {schema}.tk (id))"),
            "42P16",
        ),
        (format!("DROP SEQUENCE {schema}.tk_id_seq"), "2BP01"),
        (format!("DROP SCHEMA {schema}"), "2BP01"),
        (format!("CREATE VIEW {schema}.v AS SELECT 1 AS a"), "42P16"),
    ] {
        refused(&mut root, &sql, code).await;
    }
    ok(&mut own, "INSERT INTO tk DEFAULT VALUES").await;
    assert_eq!(one(&mut own, "SELECT max(id) FROM tk").await, "1");
}

/// The session whose table a superuser dropped or renamed goes on: its next statements find the
/// table gone (`42P01`) or under its new name, whether planned before or not, and it may make a
/// table of the name again. After a superuser drops its whole temporary schema, its next
/// temporary table makes the schema again, and its end drops that schema and nothing else.
#[tokio::test]
async fn the_owning_session_goes_on_after_a_superuser_drops_or_renames_its_objects() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE TABLE kept (a INT)").await;
    ok(&mut db.root, "INSERT INTO kept VALUES (42)").await;
    let mut own = open(&db.engine, "owner").await;
    ok(&mut own, "CREATE TEMP TABLE ta (id SERIAL, a INT)").await;
    ok(&mut own, "INSERT INTO ta (a) VALUES (1)").await;
    let schema = temp_schema(&mut own).await;
    for extended in [false, true] {
        assert!(run_as(&mut own, "SELECT a FROM ta", extended).await.is_ok());
        assert!(run_as(&mut own, "SELECT a FROM ta", extended).await.is_ok());
    }
    ok(&mut db.root, &format!("DROP TABLE {schema}.ta")).await;
    for extended in [false, true] {
        for sql in [
            "SELECT a FROM ta",
            "INSERT INTO ta (a) VALUES (2)",
            "DELETE FROM ta",
        ] {
            assert_eq!(
                run_as(&mut own, sql, extended).await.unwrap_err(),
                "42P01",
                "{sql}"
            );
        }
    }
    refused(
        &mut own,
        &format!("SELECT nextval('{schema}.ta_id_seq')"),
        "42704",
    )
    .await;
    ok(&mut own, "CREATE TEMP TABLE ta (a INT)").await;
    ok(&mut own, "INSERT INTO ta VALUES (7)").await;
    assert_eq!(
        rows_of_ta(&mut own).await,
        Ok(vec![vec![Some("7".to_owned())]])
    );
    // Renamed: found under the new name only.
    ok(
        &mut db.root,
        &format!("ALTER TABLE {schema}.ta RENAME TO tz"),
    )
    .await;
    ok(
        &mut db.root,
        &format!("ALTER TABLE {schema}.tz RENAME COLUMN a TO b"),
    )
    .await;
    refused(&mut own, "SELECT a FROM ta", "42P01").await;
    ok(&mut own, "INSERT INTO tz VALUES (8)").await;
    assert_eq!(one(&mut own, "SELECT sum(b) FROM tz").await, "15");
    // The whole schema.
    ok(&mut db.root, &format!("DROP SCHEMA {schema} CASCADE")).await;
    refused(&mut own, "SELECT b FROM tz", "42P01").await;
    ok(&mut own, "CREATE TEMP TABLE tn (a INT)").await;
    ok(&mut own, "INSERT INTO tn VALUES (5)").await;
    assert_eq!(one(&mut own, "SELECT a FROM tn").await, "5");
    assert_eq!(temp_schema(&mut own).await, schema);
    refused(
        &mut db.root,
        &format!("SELECT a FROM {schema}.tn"),
        OTHER_SESSION,
    )
    .await;
    // Dropped again, and never made again: the end of the session leaves everything else.
    ok(&mut db.root, &format!("DROP SCHEMA {schema} CASCADE")).await;
    drop(own);
    schema_dropped(&mut db.root, &schema).await;
    assert_eq!(one(&mut db.root, "SELECT a FROM kept").await, "42");
}

/// `ON COMMIT DELETE ROWS` follows its table: under a new name a superuser gave it, through a
/// `TRUNCATE`, and not onto another table that takes its name after it was dropped.
#[tokio::test]
async fn an_on_commit_action_follows_its_table_and_only_it() {
    let mut db = Db::new().await;
    let mut own = open(&db.engine, "owner").await;
    ok(
        &mut own,
        "CREATE TEMP TABLE td (a INT) ON COMMIT DELETE ROWS",
    )
    .await;
    let schema = temp_schema(&mut own).await;
    ok(
        &mut db.root,
        &format!("ALTER TABLE {schema}.td RENAME TO te"),
    )
    .await;
    for sql in ["BEGIN", "INSERT INTO te VALUES (1)", "COMMIT"] {
        ok(&mut own, sql).await;
    }
    assert_eq!(one(&mut own, "SELECT count(*) FROM te").await, "0");
    // A table that takes the old name is not it.
    ok(&mut own, "CREATE TEMP TABLE td (a INT)").await;
    ok(&mut own, "INSERT INTO td VALUES (1)").await;
    assert_eq!(one(&mut own, "SELECT count(*) FROM td").await, "1");
    // Through a truncation, which gives the table a new id, and its rollback.
    for sql in [
        "BEGIN",
        "TRUNCATE te",
        "ROLLBACK",
        "TRUNCATE te",
        "BEGIN",
        "INSERT INTO te VALUES (1)",
        "COMMIT",
    ] {
        ok(&mut own, sql).await;
    }
    assert_eq!(one(&mut own, "SELECT count(*) FROM te").await, "0");
    // Dropped by a superuser; a new table of the name keeps its rows.
    ok(&mut db.root, &format!("DROP TABLE {schema}.te")).await;
    ok(&mut own, "CREATE TEMP TABLE te (a INT)").await;
    for sql in [
        "BEGIN",
        "INSERT INTO te VALUES (1)",
        "COMMIT",
        "INSERT INTO te VALUES (2)",
    ] {
        ok(&mut own, sql).await;
    }
    assert_eq!(one(&mut own, "SELECT count(*) FROM te").await, "2");
    // The session's own drop and rename are followed the same way.
    for sql in [
        "CREATE TEMP TABLE tf (a INT) ON COMMIT DELETE ROWS",
        "DROP TABLE tf",
        "CREATE TEMP TABLE tf (a INT)",
        "INSERT INTO tf VALUES (1)",
        "CREATE TEMP TABLE tg (a INT) ON COMMIT DELETE ROWS",
        "ALTER TABLE tg RENAME TO th",
        "BEGIN",
        "INSERT INTO th VALUES (1)",
        "COMMIT",
    ] {
        ok(&mut own, sql).await;
    }
    assert_eq!(one(&mut own, "SELECT count(*) FROM tf").await, "1");
    assert_eq!(one(&mut own, "SELECT count(*) FROM th").await, "0");
}

/// A superuser's drop of a table another session is writing in an open transaction is refused
/// with `40001`, to be retried; the writer's transaction commits whole.
#[tokio::test]
async fn a_superusers_drop_waits_for_no_one_and_breaks_nothing() {
    let mut db = Db::new().await;
    let mut own = open(&db.engine, "owner").await;
    ok(&mut own, "CREATE TEMP TABLE ta (a INT)").await;
    ok(&mut own, "INSERT INTO ta VALUES (1)").await;
    let schema = temp_schema(&mut own).await;
    ok(&mut own, "BEGIN").await;
    ok(&mut own, "INSERT INTO ta VALUES (2)").await;
    for sql in [
        format!("DROP TABLE {schema}.ta"),
        format!("ALTER TABLE {schema}.ta RENAME TO tz"),
        format!("DROP SCHEMA {schema} CASCADE"),
    ] {
        refused(&mut db.root, &sql, "40001").await;
    }
    ok(&mut own, "COMMIT").await;
    assert_eq!(one(&mut own, "SELECT count(*) FROM ta").await, "2");
    ok(&mut db.root, &format!("DROP TABLE {schema}.ta")).await;
    refused(&mut own, "SELECT count(*) FROM ta", "42P01").await;
}

/// A role whose session holds temporary tables cannot be dropped while it owns them; once a
/// superuser has dropped them, or their schema, it can, and the session goes on.
#[tokio::test]
async fn a_role_with_a_live_session_can_be_dropped_once_its_temporary_objects_are_gone() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE gone LOGIN").await;
    ok(&mut db.root, "CREATE ROLE gone2 LOGIN").await;
    let mut gone = open(&db.engine, "gone").await;
    ok(&mut gone, "CREATE TEMP TABLE xa (a INT)").await;
    ok(&mut gone, "CREATE TEMP TABLE xb (id SERIAL)").await;
    let schema = temp_schema(&mut gone).await;
    refused(&mut db.root, "DROP ROLE gone", "2BP01").await;
    ok(
        &mut db.root,
        &format!("DROP TABLE {schema}.xa, {schema}.xb, {schema}.probe"),
    )
    .await;
    ok(&mut db.root, "DROP ROLE gone").await;
    assert_eq!(one(&mut gone, "SELECT 1").await, "1");
    let mut gone2 = open(&db.engine, "gone2").await;
    ok(&mut gone2, "CREATE TEMP TABLE xa (a INT)").await;
    let schema2 = temp_schema(&mut gone2).await;
    refused(&mut db.root, "DROP ROLE gone2", "2BP01").await;
    ok(&mut db.root, &format!("DROP SCHEMA {schema2} CASCADE")).await;
    ok(&mut db.root, "DROP ROLE gone2").await;
    assert_eq!(one(&mut gone2, "SELECT 1").await, "1");
    drop((gone, gone2));
    schema_dropped(&mut db.root, &schema).await;
    schema_dropped(&mut db.root, &schema2).await;
}

/// `information_schema.sequences` and `information_schema.views` report the schema each object
/// was made in, so another session's temporary sequences and views are hidden like its tables;
/// `SHOW TABLES` hides them too. `current_schema()` names the first schema of the path the session
/// may use, and is `NULL` when the path names none.
#[tokio::test]
async fn listings_and_current_schema_leave_out_another_sessions_temporary_schema() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "CREATE SEQUENCE app.counter").await;
    ok(&mut db.root, "CREATE VIEW app.shown AS SELECT 1 AS a").await;
    let mut own = open(&db.engine, ROOT).await;
    ok(&mut own, "CREATE TEMP TABLE tsr (id SERIAL, b INT)").await;
    let schema = temp_schema(&mut own).await;
    ok(
        &mut own,
        &format!("CREATE VIEW {schema}.tv AS SELECT 1 AS a"),
    )
    .await;
    let sequences = "SELECT sequence_schema || '.' || sequence_name FROM information_schema.sequences \
                     ORDER BY 1";
    let views = "SELECT table_schema || '.' || table_name FROM information_schema.views ORDER BY 1";
    let rows = |rows: Vec<Vec<Option<String>>>| -> Vec<String> {
        rows.into_iter()
            .map(|row| row[0].clone().unwrap())
            .collect()
    };
    assert_eq!(
        rows(ok(&mut own, sequences).await),
        vec!["app.counter".to_owned(), format!("{schema}.tsr_id_seq")]
    );
    assert_eq!(
        rows(ok(&mut own, views).await),
        vec!["app.shown".to_owned(), format!("{schema}.tv")]
    );
    let mut second = open(&db.engine, "owner").await;
    let mut root = open(&db.engine, ROOT).await;
    ok(&mut root, "GRANT USAGE ON SEQUENCE app.counter TO owner").await;
    for conn in [&mut second, &mut root] {
        assert_eq!(
            rows(ok(conn, sequences).await),
            vec!["app.counter".to_owned()]
        );
        assert!(!rows(ok(conn, views).await).contains(&format!("{schema}.tv")));
        for path in ["public", &format!("{schema}, public")] {
            ok(conn, &format!("SET search_path = {path}")).await;
            assert!(!rows(ok(conn, "SHOW TABLES").await).contains(&"tsr".to_owned()));
        }
    }
    assert!(rows(ok(&mut own, "SHOW TABLES").await).contains(&"tsr".to_owned()));
    // The path a role that is not a superuser may use passes over the other session's schema; a
    // superuser's does not.
    assert_eq!(one(&mut second, "SELECT current_schema()").await, "public");
    assert_eq!(one(&mut root, "SELECT current_schema()").await, schema);
    // With no other schema named on the path, it has no current schema; the default schema an
    // unqualified name falls back to is not one the path names.
    ok(&mut second, &format!("SET search_path = {schema}")).await;
    assert_eq!(
        ok(&mut second, "SELECT current_schema()").await,
        vec![vec![None]]
    );
    ok(&mut second, &format!("SET search_path = {schema}, app")).await;
    assert_eq!(one(&mut second, "SELECT current_schema()").await, "app");
    ok(&mut own, &format!("SET search_path = {schema}, app")).await;
    assert_eq!(one(&mut own, "SELECT current_schema()").await, schema);
}

/// A session's own temporary table and serial sequence are found by their bare names in `GRANT`
/// and `nextval`, and a table made in the session's own temporary schema by naming it is a
/// temporary table.
#[tokio::test]
async fn a_session_names_its_own_temporary_objects_without_their_schema() {
    let mut db = Db::new().await;
    let mut own = open(&db.engine, "owner").await;
    ok(&mut own, "CREATE TEMP TABLE tsr (id SERIAL, b INT)").await;
    let schema = temp_schema(&mut own).await;
    ok(&mut own, "GRANT SELECT ON tsr TO alice").await;
    ok(&mut own, "REVOKE SELECT ON tsr FROM alice").await;
    assert_eq!(one(&mut own, "SELECT nextval('tsr_id_seq')").await, "1");
    assert_eq!(one(&mut own, "SELECT currval('tsr_id_seq')").await, "1");
    ok(&mut own, "INSERT INTO tsr (b) VALUES (1)").await;
    assert_eq!(one(&mut own, "SELECT id FROM tsr").await, "2");
    ok(&mut own, &format!("CREATE TABLE {schema}.made (a INT)")).await;
    ok(&mut own, "INSERT INTO made VALUES (1)").await;
    assert_eq!(
        one(
            &mut own,
            "SELECT table_schema FROM information_schema.tables WHERE table_name = 'made'"
        )
        .await,
        schema
    );
    refused(
        &mut db.alice,
        &format!("SELECT a FROM {schema}.made"),
        DENIED,
    )
    .await;
    drop(own);
    schema_dropped(&mut db.root, &schema).await;
    refused(&mut db.root, "SELECT a FROM made", "42P01").await;
}
