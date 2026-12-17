//! A row-level security policy keeps its role list as one text, the names joined by commas, so a
//! role name may not hold a comma (`42602`): not when a role is created or renamed, and not in a
//! policy's `TO` list. A role an earlier release created with a comma in its name is read on the
//! safe side: a restrictive policy applies to every name its list can be read as, a permissive one
//! whose list can be read two ways applies to none of them, and `DROP ROLE` and renames see every
//! reading.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_sql::rbac::{self, RoleRecord};
use wire_session::{Conn, DENIED, Db, ok, one, refused, session};

const INVALID_NAME: &str = "42602";

/// The ids `conn` reads from `table`, in order, joined by commas.
async fn ids(conn: &mut Conn, table: &str) -> String {
    one(
        conn,
        &format!("SELECT coalesce(string_agg(CAST(id AS TEXT), ',' ORDER BY id), '') FROM {table}"),
    )
    .await
}

/// Record the role `name` as an earlier release could, whatever its name holds.
fn plant_role(db: &Db, name: &str) {
    let engine = &*db.engine;
    let txn = engine
        .begin(nusadb_core::engine::IsolationLevel::default())
        .unwrap();
    rbac::insert_role(
        engine,
        txn,
        &RoleRecord {
            name: name.to_owned(),
            superuser: false,
            login: true,
            create_db: false,
            create_role: false,
            inherit: true,
        },
    )
    .unwrap();
    engine.commit(txn).unwrap();
}

#[tokio::test]
async fn a_role_name_may_not_hold_a_comma() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE maker LOGIN CREATEROLE",
        "CREATE ROLE r",
        "CREATE TABLE t (id INT)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t TO alice USING (true)",
        "GRANT r TO maker WITH ADMIN OPTION",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut maker = session(&db, "maker").await;
    for conn in [&mut db.root, &mut maker] {
        for sql in [
            "CREATE ROLE \"a,b\"",
            "CREATE ROLE IF NOT EXISTS \"a,b\" LOGIN",
            "CREATE USER \",\"",
            "ALTER ROLE r RENAME TO \"r,s\"",
            "ALTER USER r RENAME TO \"r,\"",
        ] {
            refused(conn, sql, INVALID_NAME).await;
        }
    }
    for sql in [
        "CREATE POLICY q ON t TO alice, \"a,b\" USING (true)",
        "ALTER POLICY p ON t TO \"alice,zz\"",
    ] {
        refused(&mut db.root, sql, INVALID_NAME).await;
    }
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(name, ' ' ORDER BY name) FROM nusadb_roles",
        )
        .await,
        "alice maker nusadb-root owner r"
    );
    assert_eq!(
        one(&mut db.root, "SELECT roles FROM nusadb_policies").await,
        "alice"
    );
    // Other names are as before.
    ok(&mut maker, "ALTER ROLE r RENAME TO \"r s\"").await;
    ok(&mut db.root, "ALTER POLICY p ON t TO alice, \"r s\"").await;
    ok(&mut db.root, "CREATE ROLE \"x;y\"").await;
}

/// `alice,zz` is a role an earlier release made. Policy lists `alice,zz` (written as `TO alice,
/// zz`) can be read as naming it or as naming `alice` and `zz`.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one fixture read by each kind of policy, then dropped and renamed out"
)]
async fn a_role_with_a_comma_from_an_earlier_release_is_read_on_the_safe_side() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE zz LOGIN",
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE TABLE t (id INT, region TEXT)",
        "INSERT INTO t VALUES (1, 'EU'), (2, 'US')",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY everyone ON t USING (true)",
        "CREATE POLICY eu ON t AS RESTRICTIVE TO alice, zz USING (region = 'EU')",
        "CREATE TABLE u (id INT)",
        "INSERT INTO u VALUES (1), (2)",
        "ALTER TABLE u ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pu ON u TO alice, zz USING (true)",
        "CREATE TABLE w (id INT)",
        "INSERT INTO w VALUES (1), (2)",
        "ALTER TABLE w ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pw ON w TO carol, dave USING (id = 2)",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(roles, ' ' ORDER BY name) FROM nusadb_policies WHERE name <> \
             'everyone'",
        )
        .await,
        "alice,zz alice,zz carol,dave"
    );
    plant_role(&db, "alice,zz");
    for role in ["alice", "zz", "\"alice,zz\"", "carol", "dave"] {
        ok(&mut db.root, &format!("GRANT SELECT ON t, u, w TO {role}")).await;
    }
    let mut alice = session(&db, "alice").await;
    let mut zz = session(&db, "zz").await;
    let mut both = session(&db, "alice,zz").await;
    let mut carol = session(&db, "carol").await;
    // The restrictive policy applies to each reading of its list.
    for conn in [&mut alice, &mut zz, &mut both] {
        assert_eq!(ids(conn, "t").await, "1");
    }
    assert_eq!(ids(&mut carol, "t").await, "1,2");
    // The permissive one, whose list can be read two ways, applies to none of them.
    for conn in [&mut alice, &mut zz, &mut both] {
        assert_eq!(ids(conn, "u").await, "");
    }
    // A list no role with a comma can be read in is read as it was written.
    assert_eq!(ids(&mut carol, "w").await, "2");
    let mut dave = session(&db, "dave").await;
    assert_eq!(ids(&mut dave, "w").await, "2");
    assert_eq!(ids(&mut alice, "w").await, "");

    // The policies keep each reading of their lists from being dropped.
    for role in ["alice", "zz", "\"alice,zz\""] {
        ok(
            &mut db.root,
            &format!("REVOKE SELECT ON t, u, w FROM {role}"),
        )
        .await;
    }
    for sql in ["DROP ROLE \"alice,zz\"", "DROP ROLE zz"] {
        refused(&mut db.root, sql, "2BP01").await;
    }
    // A rename would change how the other names of such a list read: refused, a superuser too.
    for sql in [
        "ALTER ROLE zz RENAME TO zz2",
        "ALTER ROLE \"alice,zz\" RENAME TO alice_zz",
    ] {
        refused(&mut db.root, sql, "2BP01").await;
    }
    // A list no role with a comma can be read in is renamed into as before.
    ok(&mut db.root, "ALTER ROLE carol RENAME TO carol2").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT roles FROM nusadb_policies WHERE name = 'pw'"
        )
        .await,
        "carol2,dave"
    );

    // Given their roles again without the comma, the policies let the role be renamed out.
    ok(&mut db.root, "ALTER POLICY eu ON t TO alice").await;
    ok(&mut db.root, "ALTER POLICY pu ON u TO alice").await;
    ok(&mut db.root, "ALTER ROLE \"alice,zz\" RENAME TO alice_zz").await;
    ok(&mut db.root, "ALTER POLICY eu ON t TO alice, zz, alice_zz").await;
    ok(&mut db.root, "ALTER POLICY pu ON u TO alice, zz").await;
    ok(&mut db.root, "GRANT SELECT ON t, u TO alice, zz, alice_zz").await;
    let mut renamed = session(&db, "alice_zz").await;
    assert_eq!(ids(&mut renamed, "t").await, "1");
    assert_eq!(ids(&mut renamed, "u").await, "");
    assert_eq!(ids(&mut alice, "u").await, "1,2");
    assert_eq!(ids(&mut zz, "u").await, "1,2");
    refused(&mut both, "SELECT id FROM t", DENIED).await;
    ok(&mut db.root, "REVOKE SELECT ON t, u FROM zz").await;
    ok(&mut db.root, "ALTER POLICY eu ON t TO alice, alice_zz").await;
    ok(&mut db.root, "ALTER POLICY pu ON u TO alice").await;
    ok(&mut db.root, "DROP ROLE zz").await;
}
