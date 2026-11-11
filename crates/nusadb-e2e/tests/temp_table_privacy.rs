//! A temporary table belongs to the session that made it.
//!
//! Another session reaches nothing in a session's temporary schema, whatever its role: a role that
//! is not a superuser is refused as for a schema it has no access to (`42501`), and passes over it
//! in its `search_path`; a superuser is refused with `0A000`. That holds for every statement, over
//! both protocols, by a qualified name, through `search_path`, through a view, and through a
//! permanent table that a temporary table inherits from. The session's own use is unchanged.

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

/// The statements another session tries on the temporary table `{t}`.
const STATEMENTS: &[&str] = &[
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
    "DROP TABLE {t}",
    "ALTER TABLE {t} ADD COLUMN b INT",
    "ALTER TABLE {t} RENAME COLUMN a TO c",
    "ALTER TABLE {t} ADD PRIMARY KEY (a)",
    "ALTER TABLE {t} ADD CONSTRAINT u UNIQUE (a)",
    "ALTER TABLE {t} ALTER COLUMN a TYPE BIGINT",
    "ALTER TABLE {t} RENAME TO tz",
    "ALTER TABLE {t} OWNER TO alice",
    "CREATE INDEX i ON {t} (a)",
    "COPY {t} TO STDOUT",
    "COPY (SELECT a FROM {t}) TO STDOUT",
    "COMMENT ON TABLE {t} IS 'x'",
    "GRANT SELECT ON {t} TO alice",
    "REVOKE SELECT ON {t} FROM alice",
    "ANALYZE {t}",
    "REINDEX TABLE {t}",
    "CREATE VIEW v AS SELECT a FROM {t}",
    "CREATE TABLE copied AS SELECT a FROM {t}",
    "CREATE TABLE refers (a INT REFERENCES {t} (a))",
    "ALTER TABLE {t} ENABLE ROW LEVEL SECURITY",
    "COMMENT ON COLUMN {t}.a IS 'x'",
];

/// Every statement of [`STATEMENTS`], run by `other` on the table `ta` of the session `own`, over
/// the simple and the extended protocol, is refused with `code`, and `own` still sees its table as
/// it was.
async fn refused_everywhere(own: &mut Conn, other: &mut Conn, code: &str) {
    let schema = temp_schema(own).await;
    let before = own_view(own).await;
    for extended in [false, true] {
        for statement in STATEMENTS {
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
        refused(other, &format!("BEGIN; LOCK TABLE {schema}.ta"), code).await;
        let _ = run(other, "ROLLBACK").await;
    }
    assert_eq!(own_view(own).await, before);
}

/// A second session of the same role, another role holding every privilege on the table, and a
/// superuser are all kept out of a session's temporary table.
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
    refused_everywhere(&mut db.owner, &mut second, DENIED).await;
    let mut alice = open(&db.engine, "alice").await;
    refused_everywhere(&mut db.owner, &mut alice, DENIED).await;
    let mut root = open(&db.engine, ROOT).await;
    refused_everywhere(&mut db.owner, &mut root, OTHER_SESSION).await;
    // A sequence of the temporary schema, the schema itself, and the grants on its tables.
    ok(&mut db.owner, "CREATE TEMP TABLE ts (id SERIAL, a INT)").await;
    for (conn, code) in [(&mut second, DENIED), (&mut root, OTHER_SESSION)] {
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
            refused(conn, &sql, code).await;
        }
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
/// schema and does not find the name; a superuser finds it and is refused.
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
            for sql in [
                "SELECT a FROM ta",
                "INSERT INTO ta VALUES (1)",
                "DROP TABLE ta",
            ] {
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
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM ta").await, "0");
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
    for (conn, code) in [
        (&mut second, DENIED),
        (&mut db.alice, DENIED),
        (&mut root, OTHER_SESSION),
    ] {
        refused(conn, "SELECT a FROM peek", code).await;
        refused(conn, "INSERT INTO peek VALUES (2)", code).await;
    }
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
        format!("DROP VIEW {schema}.tv"),
        format!("SELECT nextval('{schema}.tq')"),
        format!("ALTER SEQUENCE {schema}.tq RESTART WITH 50"),
        format!("DROP SEQUENCE {schema}.tq"),
        "DROP INDEX tai".to_owned(),
        format!("REINDEX INDEX {schema}.tai"),
    ] {
        refused(&mut other, &sql, OTHER_SESSION).await;
    }
    assert_eq!(
        one(&mut own, &format!("SELECT a FROM {schema}.tv")).await,
        "1"
    );
    assert_eq!(
        one(&mut own, &format!("SELECT nextval('{schema}.tq')")).await,
        "1"
    );
    ok(&mut own, "DROP INDEX tai").await;
    ok(&mut own, &format!("DROP VIEW {schema}.tv")).await;
    ok(&mut own, &format!("DROP SEQUENCE {schema}.tq")).await;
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
