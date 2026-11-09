//! The grants on an object go with it.
//!
//! A grant made while its object is dropped or renamed in another transaction must not survive
//! under the old name, where a later object of that name would inherit it. Dropping or renaming an
//! object holds its grants the way `GRANT` and `REVOKE` do, so the later of the two is refused
//! (`40001`), and the grants are removed as last committed. An object created under a name never
//! takes a grant left behind under it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_core::IsolationLevel;
use nusadb_sql::ast::{Grantee, ObjectKind, Privilege};
use nusadb_sql::rbac::GrantRecord;
use wire_session::{Conn, DENIED, Db, ok, one, open, refused, run};

const CONFLICT: &str = "40001";

/// Each kind of relation a grant can name: how to create and drop `x`, and the grant target.
const RELATIONS: [(&str, &str, &str); 4] = [
    ("CREATE TABLE x (a INT)", "DROP TABLE x", "x"),
    ("CREATE VIEW x AS SELECT 1 AS a", "DROP VIEW x", "x"),
    (
        "CREATE MATERIALIZED VIEW x AS SELECT 1 AS a",
        "DROP MATERIALIZED VIEW x",
        "x",
    ),
    ("CREATE SEQUENCE x", "DROP SEQUENCE x", "SEQUENCE x"),
];

/// How many grants the privilege catalog holds on an object named `x`.
async fn grants_on_x(root: &mut Conn) -> String {
    one(
        root,
        "SELECT count(*) FROM nusadb_privileges WHERE object IN ('x', 'public.x')",
    )
    .await
}

/// A drop is refused while another transaction holds an uncommitted grant on the object, and a
/// grant is refused while another transaction holds an uncommitted drop. Whichever lands, no grant
/// outlives the object, and the object created next under its name has none.
#[tokio::test]
async fn a_grant_and_a_drop_of_one_object_take_turns() {
    for (create, drop, target) in RELATIONS {
        let mut db = Db::new().await;
        ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
        let mut owner2 = open(&db.engine, "owner").await;

        ok(&mut db.owner, create).await;
        ok(&mut db.owner, "BEGIN").await;
        ok(&mut db.owner, &format!("GRANT SELECT ON {target} TO bob")).await;
        refused(&mut owner2, drop, CONFLICT).await;
        ok(&mut db.owner, "COMMIT").await;
        assert_eq!(grants_on_x(&mut db.root).await, "1", "{create}");
        ok(&mut owner2, drop).await;
        assert_eq!(grants_on_x(&mut db.root).await, "0", "{create}");

        ok(&mut db.owner, create).await;
        ok(&mut owner2, "BEGIN").await;
        ok(&mut owner2, drop).await;
        refused(
            &mut db.owner,
            &format!("GRANT SELECT ON {target} TO bob"),
            CONFLICT,
        )
        .await;
        ok(&mut owner2, "COMMIT").await;
        assert_eq!(grants_on_x(&mut db.root).await, "0", "{create}");

        ok(&mut db.root, create).await;
        assert_eq!(grants_on_x(&mut db.root).await, "0", "{create}");
    }
}

/// A drop whose snapshot predates a grant that has since committed still removes it, or is
/// refused; it never leaves the grant behind.
#[tokio::test]
async fn a_drop_removes_a_grant_committed_after_its_snapshot() {
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        for (create, drop, target) in RELATIONS {
            let mut db = Db::new().await;
            ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
            let mut owner2 = open(&db.engine, "owner").await;
            ok(&mut db.owner, create).await;
            ok(&mut owner2, &format!("BEGIN ISOLATION LEVEL {level}")).await;
            ok(&mut owner2, "SELECT 1").await;
            ok(&mut db.owner, &format!("GRANT SELECT ON {target} TO bob")).await;
            let dropped = run(&mut owner2, drop).await;
            let committed = run(&mut owner2, "COMMIT").await;
            match (dropped, committed) {
                (Ok(_), Ok(_)) => {
                    assert_eq!(grants_on_x(&mut db.root).await, "0", "{level} {create}");
                },
                (Err(code), _) | (Ok(_), Err(code)) => {
                    assert_eq!(code, CONFLICT, "{level} {create}");
                    assert_eq!(grants_on_x(&mut db.root).await, "1", "{level} {create}");
                    ok(&mut db.owner, drop).await;
                    assert_eq!(grants_on_x(&mut db.root).await, "0", "{level} {create}");
                },
            }
        }
    }
}

/// `DROP SCHEMA ... CASCADE` holds the grants of the schema and of every member it drops.
#[tokio::test]
async fn a_schema_drop_holds_the_grants_of_its_members() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
    let mut bob = open(&db.engine, "bob").await;
    let mut root2 = open(&db.engine, wire_session::ROOT).await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "CREATE TABLE app.t (a INT)").await;

    ok(&mut db.root, "BEGIN").await;
    ok(&mut db.root, "GRANT SELECT ON app.t TO bob").await;
    refused(&mut root2, "DROP SCHEMA app CASCADE", CONFLICT).await;
    ok(&mut db.root, "COMMIT").await;

    ok(&mut db.root, "BEGIN").await;
    ok(&mut db.root, "GRANT USAGE ON SCHEMA app TO bob").await;
    refused(&mut root2, "DROP SCHEMA app CASCADE", CONFLICT).await;
    ok(&mut db.root, "COMMIT").await;

    ok(&mut root2, "DROP SCHEMA app CASCADE").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE object IN ('app', 'app.t')"
        )
        .await,
        "0"
    );
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "CREATE TABLE app.t (a INT)").await;
    refused(&mut bob, "SELECT * FROM app.t", DENIED).await;
}

/// A rename moves the grants that are last committed on the old name, and holds them meanwhile:
/// a grant on the old name in another transaction and the rename take turns, and the object
/// created next under the old name has no grant.
#[tokio::test]
async fn a_rename_and_a_grant_on_the_old_name_take_turns() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
    let mut owner2 = open(&db.engine, "owner").await;
    ok(&mut db.owner, "CREATE TABLE x (a INT)").await;

    ok(&mut db.owner, "BEGIN").await;
    ok(&mut db.owner, "GRANT SELECT ON x TO bob").await;
    refused(&mut owner2, "ALTER TABLE x RENAME TO y", CONFLICT).await;
    ok(&mut db.owner, "COMMIT").await;

    ok(&mut owner2, "BEGIN").await;
    ok(&mut owner2, "ALTER TABLE x RENAME TO y").await;
    refused(&mut db.owner, "GRANT UPDATE ON x TO bob", CONFLICT).await;
    ok(&mut owner2, "COMMIT").await;

    assert_eq!(grants_on_x(&mut db.root).await, "0");
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE object = 'public.y'"
        )
        .await,
        "1"
    );
    ok(&mut db.owner, "CREATE TABLE x (a INT)").await;
    assert_eq!(grants_on_x(&mut db.root).await, "0");
}

/// A rename in a transaction whose snapshot predates a grant that has since committed moves that
/// grant too, or is refused; the grant is never lost.
#[tokio::test]
async fn a_rename_moves_a_grant_committed_after_its_snapshot() {
    for level in ["REPEATABLE READ", "SERIALIZABLE"] {
        let mut db = Db::new().await;
        ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
        let mut owner2 = open(&db.engine, "owner").await;
        let mut bob = open(&db.engine, "bob").await;
        ok(&mut db.owner, "CREATE TABLE x (a INT)").await;
        ok(&mut owner2, &format!("BEGIN ISOLATION LEVEL {level}")).await;
        ok(&mut owner2, "SELECT 1").await;
        ok(&mut db.owner, "GRANT SELECT ON x TO bob").await;
        let renamed = run(&mut owner2, "ALTER TABLE x RENAME TO y").await;
        let committed = run(&mut owner2, "COMMIT").await;
        match (renamed, committed) {
            (Ok(_), Ok(_)) => {
                ok(&mut bob, "SELECT * FROM y").await;
                assert_eq!(grants_on_x(&mut db.root).await, "0", "{level}");
            },
            (Err(code), _) | (Ok(_), Err(code)) => {
                assert_eq!(code, CONFLICT, "{level}");
                ok(&mut bob, "SELECT * FROM x").await;
            },
        }
    }
}

/// A grant row left under a name by an earlier release, whose object is gone, applies to nothing
/// created under that name later, whether by `CREATE` or by a rename, even with an owner row left
/// under the name as well.
#[tokio::test]
async fn an_object_never_takes_a_grant_left_under_its_name() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE bob LOGIN").await;
    let mut bob = open(&db.engine, "bob").await;
    let txn = db.engine.begin(IsolationLevel::default()).unwrap();
    for (object, kind) in [
        ("public.payroll", ObjectKind::Table),
        ("public.renamed", ObjectKind::Table),
        ("s", ObjectKind::Sequence),
        ("app", ObjectKind::Schema),
    ] {
        nusadb_sql::rbac::insert_grant(
            &*db.engine,
            txn,
            &GrantRecord {
                grantee: Grantee::Role("bob".to_owned()),
                kind,
                object: object.to_owned(),
                privilege: if kind == ObjectKind::Table {
                    Privilege::Select
                } else {
                    Privilege::Usage
                },
                grantor: "owner".to_owned(),
                grantable: true,
            },
        )
        .unwrap();
    }
    // A release that did not remove owner rows on drop left one under the name too.
    nusadb_sql::rbac::set_owner(
        &*db.engine,
        txn,
        ObjectKind::Table,
        "public.payroll",
        "owner",
    )
    .unwrap();
    db.engine.commit(txn).unwrap();

    ok(&mut db.root, "CREATE TABLE payroll (salary INT)").await;
    ok(&mut db.root, "INSERT INTO payroll VALUES (250000)").await;
    refused(&mut bob, "SELECT * FROM payroll", DENIED).await;
    ok(&mut db.root, "CREATE TABLE t (a INT)").await;
    ok(&mut db.root, "ALTER TABLE t RENAME TO renamed").await;
    refused(&mut bob, "SELECT * FROM renamed", DENIED).await;
    ok(&mut db.root, "CREATE SEQUENCE s").await;
    refused(&mut bob, "SELECT nextval('s')", DENIED).await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    let left = ok(
        &mut db.root,
        "SELECT grantee, object, privilege FROM nusadb_privileges",
    )
    .await;
    assert!(left.is_empty(), "{left:?}");
    // The grant was not passed on either: bob holds no option to grant with.
    refused(&mut bob, "GRANT SELECT ON payroll TO owner", DENIED).await;
}
