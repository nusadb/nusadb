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

use wire_session::{Conn, Db, ok, refused, run_as, session};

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
                      WHERE table_schema = 'public' AND table_type <> 'VIEW' ORDER BY 1";
/// The views `information_schema.tables` lists, as `information_schema.views` rows read.
const VIEW_TABLES: &str = "SELECT table_name, table_type FROM information_schema.tables \
                           WHERE table_type = 'VIEW' ORDER BY 1";
const VIEW_NAMES: &str = "SELECT table_name, 'VIEW' FROM information_schema.views ORDER BY 1";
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

/// `information_schema.tables` lists every view, `table_type` `VIEW`, to the roles
/// `information_schema.views` lists it to, and no view to any other role.
#[tokio::test]
async fn views_are_listed_in_tables_to_the_roles_that_see_them() {
    let mut db = Db::new().await;
    let (mut bob, mut carol, mut dave, mut mem) = setup(&mut db).await;
    assert_eq!(
        lines(&mut db.owner, VIEW_TABLES).await,
        ["v|VIEW", "vh|VIEW"]
    );
    assert_eq!(lines(&mut db.alice, VIEW_TABLES).await, ["v|VIEW"]);
    assert!(lines(&mut bob, VIEW_TABLES).await.is_empty());
    for conn in [
        &mut db.root,
        &mut db.owner,
        &mut db.alice,
        &mut bob,
        &mut carol,
        &mut dave,
        &mut mem,
    ] {
        assert_eq!(
            lines(conn, VIEW_TABLES).await,
            lines(conn, VIEW_NAMES).await
        );
    }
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
         WHERE table_schema = 'public' AND table_type <> 'VIEW'",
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

/// A member of the bootstrap superuser is not a superuser: it reads the definitions of what the
/// bootstrap superuser owns, as it may use those objects as their owner, and only the names of
/// another role's objects it holds a privilege on.
#[tokio::test]
async fn a_member_of_the_bootstrap_superuser_reads_no_other_roles_definitions() {
    let mut db = Db::new().await;
    for sql in [
        "GRANT \"nusadb-root\" TO alice",
        "CREATE TABLE rt (a INT CONSTRAINT rt_a CHECK (a <> 1))",
        "CREATE VIEW rv AS SELECT 'root view' AS s",
        "CREATE FUNCTION rf() RETURNS TEXT LANGUAGE SQL AS 'SELECT ''root body'''",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE ot (a INT CONSTRAINT ot_a CHECK (a <> 4242))",
        "CREATE VIEW ov AS SELECT 'owner view' AS s",
        "CREATE FUNCTION of() RETURNS TEXT LANGUAGE SQL AS 'SELECT ''owner body'''",
        "REVOKE EXECUTE ON FUNCTION of() FROM PUBLIC",
        "CREATE FUNCTION op() RETURNS TEXT LANGUAGE SQL AS 'SELECT ''public body'''",
        "CREATE TABLE og (a INT CONSTRAINT og_a CHECK (a > 0))",
        "GRANT INSERT ON og TO alice",
        "CREATE VIEW ogv AS SELECT 'granted view' AS s",
        "GRANT SELECT ON ogv TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    // The engine's own checks: the bootstrap superuser's objects are hers to use, the owner's are
    // not.
    ok(&mut db.alice, "SELECT * FROM rt").await;
    refused(&mut db.alice, "SELECT * FROM ot", "42501").await;
    refused(&mut db.alice, "SELECT of()", "42501").await;
    refused(&mut db.alice, "DROP TABLE ot", "42501").await;
    assert_eq!(
        lines(&mut db.alice, TABLES).await,
        ["og", "rt"],
        "tables listed to a member of the bootstrap superuser"
    );
    assert_eq!(lines(&mut db.alice, VIEWS).await, ["ogv|false", "rv|true"]);
    assert_eq!(
        lines(&mut db.alice, ROUTINES).await,
        ["op|false", "rf|true"]
    );
    assert_eq!(lines(&mut db.alice, CHECKS).await, ["rt_a"]);
    // The owner and a superuser read them all.
    assert_eq!(lines(&mut db.owner, VIEWS).await, ["ogv|true", "ov|true"]);
    assert_eq!(
        lines(&mut db.root, VIEWS).await,
        ["ogv|true", "ov|true", "rv|true"]
    );
    assert_eq!(
        lines(&mut db.root, CHECKS).await.len(),
        3,
        "a superuser reads every check clause"
    );
}

/// `statistics` lists an index's key column to a role that may see that column, as
/// `key_column_usage` does: a role holding a privilege on one column of a table reads no other
/// column of the table's indexes.
#[tokio::test]
async fn index_columns_are_listed_to_roles_that_may_see_the_column() {
    let mut db = Db::new().await;
    let (mut bob, mut carol, mut dave, mut mem) = setup(&mut db).await;
    ok(&mut db.owner, "CREATE INDEX t_ab_idx ON t (b, a)").await;
    let sql = "SELECT index_name, column_name, seq_in_index FROM information_schema.statistics \
               WHERE table_name = 't' ORDER BY 1, 3";
    let all = [
        "t_ab_idx|b|1",
        "t_ab_idx|a|2",
        "t_b_idx|b|1",
        "t_fk|pid|1",
        "t_pkey|a|1",
    ];
    assert_eq!(lines(&mut db.owner, sql).await, all);
    assert_eq!(lines(&mut mem, sql).await, all);
    assert_eq!(lines(&mut db.root, sql).await, all);
    assert_eq!(lines(&mut db.alice, sql).await, all);
    assert_eq!(lines(&mut carol, sql).await, all);
    // `dave` holds SELECT on `t.a` alone.
    assert_eq!(lines(&mut dave, sql).await, ["t_ab_idx|a|2", "t_pkey|a|1"]);
    assert!(lines(&mut bob, sql).await.is_empty());
    ok(&mut db.owner, "GRANT SELECT (b) ON t TO bob").await;
    assert_eq!(lines(&mut bob, sql).await, ["t_ab_idx|b|1", "t_b_idx|b|1"]);
}

/// In a `REPEATABLE READ` or `SERIALIZABLE` transaction the definitions are read at the
/// transaction's snapshot: one is shown only to a role that owned its object at that snapshot,
/// not to a role that has since made an object of the same name.
#[tokio::test]
async fn a_definition_is_shown_to_the_role_that_owned_it_at_the_snapshot_it_is_read_at() {
    for level in ["REPEATABLE READ", "SERIALIZABLE"] {
        let mut db = Db::new().await;
        for sql in [
            "CREATE VIEW v AS SELECT 'owner view' AS s",
            "CREATE FUNCTION f() RETURNS TEXT LANGUAGE SQL AS 'SELECT ''owner body'''",
            "CREATE TABLE c (a INT CONSTRAINT c_a CHECK (a <> 4242))",
            "CREATE MATERIALIZED VIEW mv AS SELECT 'owner query' AS s",
        ] {
            ok(&mut db.owner, sql).await;
        }
        for sql in [
            "CREATE VIEW av AS SELECT 'her view' AS s",
            "CREATE FUNCTION af() RETURNS TEXT LANGUAGE SQL AS 'SELECT ''her body'''",
            "CREATE TABLE ac (a INT CONSTRAINT ac_a CHECK (a > 0))",
        ] {
            ok(&mut db.alice, sql).await;
        }
        ok(&mut db.alice, &format!("BEGIN ISOLATION LEVEL {level}")).await;
        ok(
            &mut db.alice,
            "SELECT count(*) FROM information_schema.views",
        )
        .await;
        for sql in [
            "DROP VIEW v",
            "DROP FUNCTION f()",
            "DROP TABLE c",
            "DROP MATERIALIZED VIEW mv",
        ] {
            ok(&mut db.owner, sql).await;
        }
        let mut again = session(&db, "alice").await;
        for sql in [
            "CREATE VIEW v AS SELECT 'her new view' AS s",
            "CREATE FUNCTION f() RETURNS TEXT LANGUAGE SQL AS 'SELECT ''her new body'''",
            "CREATE TABLE c (a INT CONSTRAINT c_b CHECK (a > 1))",
            "CREATE MATERIALIZED VIEW mv AS SELECT 'her new query' AS s",
        ] {
            ok(&mut again, sql).await;
        }
        let views = "SELECT table_name, coalesce(view_definition, '-') \
                     FROM information_schema.views ORDER BY 1";
        let routines = "SELECT routine_name, coalesce(routine_definition, '-') \
                        FROM information_schema.routines ORDER BY 1";
        let checks = "SELECT constraint_name, check_clause \
                      FROM information_schema.check_constraints ORDER BY 1";
        let matviews = "SELECT table_name, coalesce(view_definition, '-') \
                        FROM information_schema.nusadb_matviews ORDER BY 1";
        let shown = [
            lines(&mut db.alice, views).await,
            lines(&mut db.alice, routines).await,
            lines(&mut db.alice, checks).await,
            lines(&mut db.alice, matviews).await,
        ]
        .concat();
        assert!(
            !shown.iter().any(|line| line.contains("owner")),
            "{level}: another role's definition shown: {shown:?}"
        );
        // Her own objects, owned at the snapshot and since, keep their definitions.
        assert_eq!(
            lines(&mut db.alice, views).await,
            ["av|SELECT 'her view' AS s", "v|-"],
            "{level}"
        );
        assert_eq!(
            lines(&mut db.alice, routines).await,
            ["af|SELECT 'her body'", "f|-"],
            "{level}"
        );
        assert_eq!(
            lines(&mut db.alice, checks).await,
            ["ac_a|a > 0"],
            "{level}"
        );
        ok(&mut db.alice, "ROLLBACK").await;
        // Read again after the transaction, her new objects show their definitions.
        assert_eq!(
            lines(&mut db.alice, views).await,
            ["av|SELECT 'her view' AS s", "v|SELECT 'her new view' AS s"],
            "{level}"
        );
        assert_eq!(
            lines(&mut db.alice, checks).await,
            ["ac_a|a > 0", "c_b|a > 1"],
            "{level}"
        );
        assert_eq!(
            lines(&mut db.alice, matviews).await,
            ["mv|SELECT 'her new query' AS s"],
            "{level}"
        );
    }
}
