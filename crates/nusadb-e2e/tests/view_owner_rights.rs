//! A plain view reads its body with its owner's privileges and row-level security, unless it is
//! made `WITH (security_invoker = true)`, when it reads with the reader's. Reading or writing a view
//! needs the privilege on the view itself, whichever way it runs. A view made by an earlier release
//! keeps reading with the reader's rights.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused};

/// The first column of every row `sql` returns, joined with `,` in the order returned.
async fn list(conn: &mut Conn, sql: &str) -> String {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",")
}

/// `sql` run as `role` on the root connection, which is reset to itself after.
async fn as_role(root: &mut Conn, role: &str, sql: &str) -> String {
    ok(root, &format!("SET ROLE {role}")).await;
    let out = list(root, sql).await;
    ok(root, "RESET ROLE").await;
    out
}

/// `sql` run as `role` is refused with `code`.
async fn refused_as(root: &mut Conn, role: &str, sql: &str, code: &str) {
    ok(root, &format!("SET ROLE {role}")).await;
    refused(root, sql, code).await;
    ok(root, "RESET ROLE").await;
}

/// A table `t` owned by `tow` that `vo` may read and write and `rd` may not, a table `r` under
/// row-level security, and views over them owned by `vo`.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE ROLE vo",
        "CREATE ROLE rd",
        "CREATE ROLE tow",
        "CREATE TABLE t (id INT PRIMARY KEY, body TEXT)",
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        "ALTER TABLE t OWNER TO tow",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO vo",
        "CREATE TABLE r (id INT PRIMARY KEY, owner TEXT)",
        "INSERT INTO r VALUES (1, 'vo'), (2, 'rd'), (3, 'tow')",
        "ALTER TABLE r OWNER TO tow",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON r TO vo, rd",
        "ALTER TABLE r ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY mine ON r USING (owner = current_user)",
        "CREATE POLICY first ON r TO vo USING (id < 3) WITH CHECK (id < 10)",
        "CREATE VIEW vd AS SELECT id, body FROM t",
        "ALTER VIEW vd OWNER TO vo",
        "CREATE VIEW vi WITH (security_invoker = true) AS SELECT id, body FROM t",
        "ALTER VIEW vi OWNER TO vo",
        "CREATE VIEW rv AS SELECT id, owner FROM r",
        "ALTER VIEW rv OWNER TO vo",
        "CREATE VIEW rs AS SELECT id, owner FROM r",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON vd, vi, rv, rs TO rd",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_view_reads_with_its_owners_privileges() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    // `rd` holds nothing on `t`, only SELECT on the view.
    refused_as(root, "rd", "SELECT id FROM t", "42501").await;
    assert_eq!(
        as_role(root, "rd", "SELECT id FROM vd ORDER BY 1").await,
        "1,2,3"
    );
    // With `security_invoker` the reader's privileges decide.
    refused_as(root, "rd", "SELECT id FROM vi", "42501").await;
    // The view itself needs SELECT, whichever way it runs: `tow` owns the table but not the view.
    refused_as(root, "tow", "SELECT id FROM vd", "42501").await;
    refused_as(
        root,
        "tow",
        "SELECT a.id FROM t a JOIN vd b ON a.id = b.id",
        "42501",
    )
    .await;
    // A view joined in runs as it does alone.
    assert_eq!(
        as_role(
            root,
            "rd",
            "SELECT a.id FROM vd a JOIN vd b ON a.id = b.id ORDER BY 1"
        )
        .await,
        "1,2,3"
    );
    refused_as(
        root,
        "rd",
        "SELECT a.id FROM vd a JOIN vi b ON a.id = b.id",
        "42501",
    )
    .await;
}

#[tokio::test]
async fn a_view_reads_with_its_owners_policies() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    // The owner's policies: `first` grants `vo` the rows below 3, `mine` compares with the reader.
    assert_eq!(
        as_role(root, "rd", "SELECT id FROM rv ORDER BY 1").await,
        "1,2"
    );
    assert_eq!(
        as_role(root, "rd", "SELECT id FROM r ORDER BY 1").await,
        "2"
    );
    // A view the superuser owns is not filtered; nor is one the table's owner owns, until FORCE.
    assert_eq!(
        as_role(root, "rd", "SELECT id FROM rs ORDER BY 1").await,
        "1,2,3"
    );
    ok(root, "ALTER VIEW rs OWNER TO tow").await;
    assert_eq!(
        as_role(root, "rd", "SELECT id FROM rs ORDER BY 1").await,
        "1,2,3"
    );
    ok(root, "ALTER TABLE r FORCE ROW LEVEL SECURITY").await;
    assert_eq!(
        as_role(root, "rd", "SELECT id FROM rs ORDER BY 1").await,
        "2"
    );
    // `CURRENT_USER` in the body is the reader.
    ok(root, "CREATE VIEW who AS SELECT current_user AS u").await;
    ok(root, "ALTER VIEW who OWNER TO vo").await;
    ok(root, "GRANT SELECT ON who TO rd").await;
    assert_eq!(as_role(root, "rd", "SELECT u FROM who").await, "rd");
}

#[tokio::test]
async fn a_view_fails_once_its_owner_loses_a_privilege() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(root, "REVOKE SELECT ON t FROM vo").await;
    refused_as(root, "rd", "SELECT id FROM vd", "42501").await;
    ok(root, "GRANT SELECT ON t TO vo").await;
    assert_eq!(as_role(root, "rd", "SELECT count(*) FROM vd").await, "3");
}

#[tokio::test]
async fn security_invoker_is_switched_and_reset() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(root, "ALTER VIEW vd SET (security_invoker = true)").await;
    refused_as(root, "rd", "SELECT id FROM vd", "42501").await;
    ok(root, "ALTER VIEW vd RESET (security_invoker)").await;
    assert_eq!(as_role(root, "rd", "SELECT count(*) FROM vd").await, "3");
    ok(root, "ALTER VIEW vi SET (security_invoker = off)").await;
    assert_eq!(as_role(root, "rd", "SELECT count(*) FROM vi").await, "3");
    // A replacement takes the option from its own WITH clause.
    ok(
        root,
        "CREATE OR REPLACE VIEW vi WITH (security_invoker = on) AS SELECT id, body FROM t",
    )
    .await;
    refused_as(root, "rd", "SELECT id FROM vi", "42501").await;
    ok(root, "CREATE OR REPLACE VIEW vi AS SELECT id, body FROM t").await;
    assert_eq!(as_role(root, "rd", "SELECT count(*) FROM vi").await, "3");
    // Only the owner (or a superuser) switches it, and only a view takes it.
    refused_as(
        root,
        "rd",
        "ALTER VIEW vd SET (security_invoker = true)",
        "42501",
    )
    .await;
    refused(root, "ALTER VIEW t SET (security_invoker = true)", "42809").await;
    refused(
        root,
        "ALTER VIEW vd SET (security_invoker = maybe)",
        "22023",
    )
    .await;
    refused(root, "ALTER VIEW nosuch RESET (security_invoker)", "42P01").await;
    ok(root, "ALTER VIEW IF EXISTS nosuch RESET (security_invoker)").await;
    // The setting follows a renamed view and goes with a dropped one.
    ok(root, "ALTER VIEW vd SET (security_invoker = true)").await;
    ok(root, "ALTER VIEW vd RENAME TO vd2").await;
    refused_as(root, "rd", "SELECT id FROM vd2", "42501").await;
    ok(root, "DROP VIEW vd2").await;
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM nusadb_view_security WHERE name = 'vd2'"
        )
        .await,
        "0"
    );
}

#[tokio::test]
async fn a_view_read_by_a_view_is_checked_as_that_views_owner() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(root, "CREATE ROLE o2").await;
    // v2 (o2) over vd (vo, owner's rights) over t: o2 needs SELECT on vd only.
    ok(root, "CREATE VIEW v2 AS SELECT id FROM vd").await;
    ok(root, "ALTER VIEW v2 OWNER TO o2").await;
    ok(root, "GRANT SELECT ON v2 TO rd").await;
    refused_as(root, "rd", "SELECT id FROM v2", "42501").await;
    ok(root, "GRANT SELECT ON vd TO o2").await;
    assert_eq!(as_role(root, "rd", "SELECT count(*) FROM v2").await, "3");
    // v3 (o2) over vi (reader's rights) over t: vi reads t as the session, not as o2.
    ok(root, "CREATE VIEW v3 AS SELECT id FROM vi").await;
    ok(root, "ALTER VIEW v3 OWNER TO o2").await;
    ok(root, "GRANT SELECT ON v3 TO rd").await;
    ok(root, "GRANT SELECT ON vi TO o2").await;
    refused_as(root, "rd", "SELECT id FROM v3", "42501").await;
    assert_eq!(list(root, "SELECT count(*) FROM v3").await, "3");
}

#[tokio::test]
async fn a_write_through_a_view_writes_with_its_owners_rights() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    // `rd` writes `t` through vd with vo's privileges.
    for sql in [
        "INSERT INTO vd VALUES (4, 'd')",
        "UPDATE vd SET body = 'x' WHERE id = 1",
        "DELETE FROM vd WHERE id = 2",
    ] {
        ok(root, "SET ROLE rd").await;
        ok(root, sql).await;
        ok(root, "RESET ROLE").await;
    }
    assert_eq!(
        list(root, "SELECT id || body FROM t ORDER BY id").await,
        "1x,3c,4d"
    );
    // Through the invoker view the reader's privileges decide.
    refused_as(root, "rd", "INSERT INTO vi VALUES (5, 'e')", "42501").await;
    // The statement's own subquery reads as the reader.
    refused_as(
        root,
        "rd",
        "UPDATE vd SET body = 'y' WHERE id IN (SELECT id FROM t)",
        "42501",
    )
    .await;
    // The view needs the privilege itself: UPDATE alone does not let a WHERE read.
    ok(root, "CREATE ROLE wr").await;
    ok(root, "GRANT UPDATE ON vd TO wr").await;
    refused_as(root, "wr", "UPDATE vd SET body = 'y' WHERE id = 1", "42501").await;
    ok(root, "SET ROLE wr").await;
    ok(root, "UPDATE vd SET body = 'y'").await;
    ok(root, "RESET ROLE").await;
    // The owner's policies on the base: vo may see ids below 3 and write ids below 10.
    ok(root, "SET ROLE rd").await;
    ok(root, "UPDATE rv SET owner = 'z'").await;
    refused(root, "INSERT INTO rv VALUES (15, 'n')", "42501").await;
    ok(root, "RESET ROLE").await;
    assert_eq!(
        list(root, "SELECT id || owner FROM r ORDER BY id").await,
        "1z,2z,3tow"
    );
}

#[tokio::test]
async fn a_view_made_by_an_earlier_release_reads_as_its_reader() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    // An earlier release recorded nothing about whose rights a view runs with.
    ok(root, "DELETE FROM nusadb_view_security WHERE name = 'vd'").await;
    refused_as(root, "rd", "SELECT id FROM vd", "42501").await;
    ok(root, "GRANT SELECT ON t TO rd").await;
    assert_eq!(as_role(root, "rd", "SELECT count(*) FROM vd").await, "3");
    // It needs SELECT on the view all the same.
    ok(root, "REVOKE SELECT ON vd FROM rd").await;
    refused_as(root, "rd", "SELECT id FROM vd", "42501").await;
    ok(root, "GRANT SELECT ON vd TO rd").await;
    ok(root, "REVOKE SELECT ON t FROM rd").await;
    ok(root, "ALTER VIEW vd RESET (security_invoker)").await;
    assert_eq!(as_role(root, "rd", "SELECT count(*) FROM vd").await, "3");
}

#[tokio::test]
async fn functions_and_sequences_in_a_view_are_the_readers() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for sql in [
        "CREATE FUNCTION twice(x INT) RETURNS INT LANGUAGE sql AS 'SELECT x * 2'",
        "REVOKE EXECUTE ON FUNCTION twice(INT) FROM PUBLIC",
        "GRANT EXECUTE ON FUNCTION twice(INT) TO vo",
        "CREATE VIEW vf AS SELECT twice(id) AS d FROM t",
        "ALTER VIEW vf OWNER TO vo",
        "GRANT SELECT ON vf TO rd",
        "CREATE SEQUENCE s",
        "GRANT USAGE ON SEQUENCE s TO vo",
        "CREATE VIEW vs AS SELECT nextval('s') AS n",
        "ALTER VIEW vs OWNER TO vo",
        "GRANT SELECT ON vs TO rd",
    ] {
        ok(root, sql).await;
    }
    refused_as(root, "rd", "SELECT d FROM vf", "42501").await;
    refused_as(root, "rd", "SELECT n FROM vs", "42501").await;
    ok(root, "GRANT EXECUTE ON FUNCTION twice(INT) TO rd").await;
    assert_eq!(
        as_role(root, "rd", "SELECT d FROM vf ORDER BY 1").await,
        "2,4,6"
    );
}
