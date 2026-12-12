//! Each `information_schema` view lists an object only to a role that owns it (itself or through a
//! role it is a member of), holds a privilege on it, or is a superuser; a view's query, a routine's
//! body and a table's CHECK clauses only to the owner.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, run_as, session};

/// The rows of `sql`, each row's cells joined with `|` (`NULL` as `-`), in the order returned.
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

const TABLES: &str = "SELECT table_name FROM information_schema.tables \
                      WHERE table_schema = 'public' ORDER BY 1";
const COLUMNS: &str = "SELECT table_name, column_name FROM information_schema.columns \
                       WHERE table_schema = 'public' ORDER BY 1, 2";
const VIEWS: &str = "SELECT table_name, view_definition IS NOT NULL FROM information_schema.views \
                     ORDER BY 1";
const ROUTINES: &str = "SELECT routine_name, routine_definition IS NOT NULL \
                        FROM information_schema.routines ORDER BY 1";
const SEQUENCES: &str = "SELECT sequence_name FROM information_schema.sequences ORDER BY 1";
const CONSTRAINTS: &str = "SELECT table_name, constraint_name FROM information_schema.table_constraints \
                           ORDER BY 1, 2";
const KEYS: &str = "SELECT table_name, column_name FROM information_schema.key_column_usage \
                    ORDER BY 1, 2";
const FOREIGN: &str = "SELECT constraint_name FROM information_schema.referential_constraints";
const CHECKS: &str = "SELECT constraint_name FROM information_schema.check_constraints";
const INDEXES: &str = "SELECT DISTINCT table_name FROM information_schema.statistics ORDER BY 1";
const COMMENTS: &str = "SELECT object_type, object_name FROM information_schema.nusadb_comments \
                        ORDER BY 1, 2";

/// `owner` makes the objects; `alice` holds SELECT on `t`, `carol` INSERT on it, `dave` SELECT on
/// its column `a` only, `mem` is a member of `owner`, `bob` holds nothing. `pt` is granted to
/// `PUBLIC`; `hid` to nobody.
async fn setup(db: &mut Db) -> (Conn, Conn, Conn, Conn) {
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE mem LOGIN",
        "GRANT owner TO mem",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE t (a INT PRIMARY KEY, b INT CONSTRAINT t_b CHECK (b > 0), \
         pid INT CONSTRAINT t_fk REFERENCES p (id))",
        "CREATE TABLE hid (h INT PRIMARY KEY)",
        "CREATE TABLE pt (x INT)",
        "CREATE INDEX t_b_idx ON t (b)",
        "CREATE INDEX hid_idx ON hid (h)",
        "CREATE VIEW v AS SELECT a FROM t",
        "CREATE VIEW vh AS SELECT h FROM hid",
        "CREATE FUNCTION f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
        "CREATE FUNCTION fh(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
        "REVOKE EXECUTE ON FUNCTION fh(INT) FROM PUBLIC",
        "CREATE SEQUENCE s",
        "CREATE SEQUENCE sh",
        "GRANT SELECT ON t, v TO alice",
        "GRANT USAGE ON SEQUENCE s TO alice",
        "GRANT INSERT ON t TO carol",
        "GRANT SELECT (a) ON t TO dave",
        "GRANT SELECT ON pt TO PUBLIC",
        "COMMENT ON TABLE t IS 'kept'",
        "COMMENT ON TABLE hid IS 'hidden'",
        "COMMENT ON VIEW vh IS 'hidden view'",
        "COMMENT ON FUNCTION f(INT) IS 'callable'",
        "COMMENT ON FUNCTION fh(INT) IS 'not callable'",
        "COMMENT ON SEQUENCE sh IS 'hidden sequence'",
    ] {
        ok(&mut db.owner, sql).await;
    }
    (
        session(db, "bob").await,
        session(db, "carol").await,
        session(db, "dave").await,
        session(db, "mem").await,
    )
}

#[tokio::test]
async fn tables_columns_and_indexes_are_listed_to_roles_with_a_privilege() {
    let mut db = Db::new().await;
    let (mut bob, mut carol, mut dave, mut mem) = setup(&mut db).await;
    let all = ["hid", "p", "pt", "t"];
    assert_eq!(lines(&mut db.owner, TABLES).await, all);
    assert_eq!(lines(&mut mem, TABLES).await, all);
    assert_eq!(lines(&mut db.root, TABLES).await, all);
    assert_eq!(lines(&mut db.alice, TABLES).await, ["pt", "t"]);
    assert_eq!(lines(&mut carol, TABLES).await, ["pt", "t"]);
    assert_eq!(lines(&mut dave, TABLES).await, ["pt", "t"]);
    assert_eq!(lines(&mut bob, TABLES).await, ["pt"]);
    // A column grant lists that column alone; a view a role may read lists its columns.
    assert_eq!(
        lines(&mut db.alice, COLUMNS).await,
        ["pt|x", "t|a", "t|b", "t|pid", "v|a"]
    );
    assert_eq!(lines(&mut dave, COLUMNS).await, ["pt|x", "t|a"]);
    assert_eq!(lines(&mut bob, COLUMNS).await, ["pt|x"]);
    assert_eq!(lines(&mut mem, COLUMNS).await.len(), 8);
    assert_eq!(lines(&mut db.alice, INDEXES).await, ["t"]);
    assert_eq!(lines(&mut bob, INDEXES).await, Vec::<String>::new());
    assert_eq!(lines(&mut mem, INDEXES).await, ["hid", "p", "t"]);
}

#[tokio::test]
async fn definitions_and_bodies_are_shown_to_the_owner_only() {
    let mut db = Db::new().await;
    let (mut bob, _carol, _dave, mut mem) = setup(&mut db).await;
    assert_eq!(lines(&mut db.owner, VIEWS).await, ["v|true", "vh|true"]);
    assert_eq!(lines(&mut mem, VIEWS).await, ["v|true", "vh|true"]);
    assert_eq!(lines(&mut db.root, VIEWS).await, ["v|true", "vh|true"]);
    assert_eq!(lines(&mut db.alice, VIEWS).await, ["v|false"]);
    assert!(lines(&mut bob, VIEWS).await.is_empty());
    // Every role may call `f`; `fh` was revoked from PUBLIC.
    assert_eq!(lines(&mut db.owner, ROUTINES).await, ["f|true", "fh|true"]);
    assert_eq!(lines(&mut mem, ROUTINES).await, ["f|true", "fh|true"]);
    assert_eq!(lines(&mut bob, ROUTINES).await, ["f|false"]);
    ok(&mut db.owner, "GRANT EXECUTE ON FUNCTION fh(INT) TO bob").await;
    assert_eq!(lines(&mut bob, ROUTINES).await, ["f|false", "fh|false"]);
    assert_eq!(lines(&mut db.owner, SEQUENCES).await, ["s", "sh"]);
    assert_eq!(lines(&mut db.alice, SEQUENCES).await, ["s"]);
    assert!(lines(&mut bob, SEQUENCES).await.is_empty());
}

#[tokio::test]
async fn constraints_are_listed_for_more_than_select_and_checks_to_the_owner() {
    let mut db = Db::new().await;
    let (mut bob, mut carol, mut dave, mut mem) = setup(&mut db).await;
    let owned = ["hid|hid_pkey", "p|p_pkey", "t|t_b", "t|t_fk", "t|t_pkey"];
    assert_eq!(lines(&mut db.owner, CONSTRAINTS).await, owned);
    assert_eq!(lines(&mut mem, CONSTRAINTS).await, owned);
    // SELECT alone does not list a table's constraints; INSERT does.
    assert!(lines(&mut db.alice, CONSTRAINTS).await.is_empty());
    assert_eq!(
        lines(&mut carol, CONSTRAINTS).await,
        ["t|t_b", "t|t_fk", "t|t_pkey"]
    );
    assert!(lines(&mut db.alice, FOREIGN).await.is_empty());
    assert_eq!(lines(&mut carol, FOREIGN).await, ["t_fk"]);
    // A key column is listed to a role that may use the column.
    assert_eq!(lines(&mut db.alice, KEYS).await, ["t|a", "t|pid"]);
    assert_eq!(lines(&mut dave, KEYS).await, ["t|a"]);
    assert!(lines(&mut bob, KEYS).await.is_empty());
    // CHECK clauses are shown to the table's owner only.
    assert_eq!(lines(&mut db.owner, CHECKS).await, ["t_b"]);
    assert_eq!(lines(&mut mem, CHECKS).await, ["t_b"]);
    assert_eq!(lines(&mut db.root, CHECKS).await, ["t_b"]);
    assert!(lines(&mut carol, CHECKS).await.is_empty());
}

#[tokio::test]
async fn comments_are_listed_with_the_objects_they_describe() {
    let mut db = Db::new().await;
    let (mut bob, _carol, _dave, mut mem) = setup(&mut db).await;
    let all = [
        "FUNCTION|f",
        "FUNCTION|fh",
        "SEQUENCE|sh",
        "TABLE|hid",
        "TABLE|t",
        "VIEW|vh",
    ];
    assert_eq!(lines(&mut db.owner, COMMENTS).await, all);
    assert_eq!(lines(&mut mem, COMMENTS).await, all);
    assert_eq!(
        lines(&mut db.alice, COMMENTS).await,
        ["FUNCTION|f", "TABLE|t"]
    );
    assert_eq!(lines(&mut bob, COMMENTS).await, ["FUNCTION|f"]);
}

#[tokio::test]
async fn schemata_lists_the_schemas_a_role_owns_or_may_use_with_their_owner() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE SCHEMA app",
        "CREATE SCHEMA used",
        "CREATE SCHEMA closed",
        "ALTER SCHEMA app OWNER TO owner",
        "GRANT USAGE ON SCHEMA used TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    let sql = "SELECT schema_name, schema_owner FROM information_schema.schemata ORDER BY 1";
    assert_eq!(
        lines(&mut db.root, sql).await,
        [
            "app|owner",
            "closed|nusadb-root",
            "information_schema|nusadb-root",
            "public|nusadb-root",
            "used|nusadb-root",
        ]
    );
    assert_eq!(
        lines(&mut db.owner, sql).await,
        [
            "app|owner",
            "information_schema|nusadb-root",
            "public|nusadb-root"
        ]
    );
    assert_eq!(
        lines(&mut db.alice, sql).await,
        [
            "information_schema|nusadb-root",
            "public|nusadb-root",
            "used|nusadb-root"
        ]
    );
    let mut bob = session(&db, "bob").await;
    assert_eq!(
        lines(&mut bob, sql).await,
        ["information_schema|nusadb-root", "public|nusadb-root"]
    );
}

#[tokio::test]
async fn a_superuser_by_membership_sees_every_object_and_set_role_sees_as_the_role() {
    let mut db = Db::new().await;
    let (mut bob, _carol, _dave, _mem) = setup(&mut db).await;
    let all = ["hid", "p", "pt", "t"];
    ok(&mut db.root, "CREATE ROLE boss SUPERUSER").await;
    ok(&mut db.root, "GRANT boss TO bob").await;
    assert_eq!(lines(&mut bob, TABLES).await, all);
    assert_eq!(lines(&mut bob, CHECKS).await, ["t_b"]);
    ok(&mut db.root, "REVOKE boss FROM bob").await;
    assert_eq!(lines(&mut bob, TABLES).await, ["pt"]);
    // The same text as another role is answered for that role, cached or not.
    assert_eq!(lines(&mut db.root, TABLES).await, all);
    ok(&mut db.root, "SET ROLE alice").await;
    assert_eq!(lines(&mut db.root, TABLES).await, ["pt", "t"]);
    assert_eq!(lines(&mut db.root, VIEWS).await, ["v|false"]);
    ok(&mut db.root, "RESET ROLE").await;
    assert_eq!(lines(&mut db.root, TABLES).await, all);
    // Over the extended protocol too.
    for extended in [false, true] {
        let rows = run_as(&mut db.alice, TABLES, extended).await.unwrap();
        assert_eq!(rows.len(), 2);
        let rows = run_as(&mut bob, TABLES, extended).await.unwrap();
        assert_eq!(rows.len(), 1);
    }
}

#[tokio::test]
async fn a_view_over_information_schema_lists_the_objects_of_its_reader() {
    let mut db = Db::new().await;
    let (mut bob, _carol, _dave, _mem) = setup(&mut db).await;
    ok(
        &mut db.root,
        "CREATE VIEW listed AS SELECT table_name FROM information_schema.tables \
         WHERE table_schema = 'public'",
    )
    .await;
    ok(&mut db.root, "GRANT SELECT ON listed TO alice, bob").await;
    let sql = "SELECT table_name FROM listed ORDER BY 1";
    assert_eq!(lines(&mut db.root, sql).await, ["hid", "p", "pt", "t"]);
    assert_eq!(lines(&mut db.alice, sql).await, ["pt", "t"]);
    assert_eq!(lines(&mut bob, sql).await, ["pt"]);
}

#[tokio::test]
async fn a_grant_rolled_back_or_revoked_lists_nothing_more() {
    let mut db = Db::new().await;
    let (mut bob, _carol, _dave, _mem) = setup(&mut db).await;
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "GRANT SELECT ON hid TO bob").await;
    ok(&mut db.owner, "ROLLBACK").await;
    assert_eq!(lines(&mut bob, TABLES).await, ["pt"]);
    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "SAVEPOINT sp").await;
    ok(&mut db.owner, "GRANT SELECT ON hid TO bob").await;
    ok(&mut db.owner, "ROLLBACK TO SAVEPOINT sp").await;
    ok(&mut db.owner, "GRANT SELECT ON p TO bob").await;
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(lines(&mut bob, TABLES).await, ["p", "pt"]);
    ok(&mut db.owner, "REVOKE SELECT ON p FROM bob").await;
    ok(&mut db.owner, "REVOKE SELECT ON pt FROM PUBLIC").await;
    assert!(lines(&mut bob, TABLES).await.is_empty());
    // A grant with the grant option lists the table like any other grant.
    ok(
        &mut db.owner,
        "GRANT TRUNCATE ON hid TO bob WITH GRANT OPTION",
    )
    .await;
    assert_eq!(lines(&mut bob, TABLES).await, ["hid"]);
    assert_eq!(lines(&mut bob, CONSTRAINTS).await, ["hid|hid_pkey"]);
}
