//! `DROP ROLE` refuses (`2BP01`) while a privilege names the role, as the role that holds it or the
//! role that granted it, on a table, a column, a schema, a sequence, a routine or the database, or
//! while a row-level security policy names it. The refusal lists what depends on the role. Its
//! memberships go with it. A role created under a name no role has starts with no privilege left
//! under that name.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_sql::ast::{Grantee, ObjectKind, Privilege};
use nusadb_sql::rbac::{self, ColumnGrantRecord, GrantRecord};
use nusadb_wire::{BackendMessage, FrontendMessage};
use wire_session::{Conn, DENIED, Db, ok, one, refused, send, session};

/// The SQLSTATE and the message `sql` is refused with.
async fn refusal(conn: &mut Conn, sql: &str) -> (String, String) {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut refused = None;
    loop {
        match wire_session::next(conn).await {
            BackendMessage::Error { code, message } => refused = Some((code, message)),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.unwrap_or_else(|| panic!("`{sql}` should be refused"))
}

/// How many rows of the privilege, column privilege and policy catalogs name `name`.
fn rows_naming(name: &str) -> String {
    format!(
        "SELECT count(*) FROM (SELECT grantee AS n FROM nusadb_privileges \
         UNION ALL SELECT grantor FROM nusadb_privileges \
         UNION ALL SELECT grantee FROM nusadb_column_privileges \
         UNION ALL SELECT grantor FROM nusadb_column_privileges \
         UNION ALL SELECT role FROM nusadb_role_members \
         UNION ALL SELECT member FROM nusadb_role_members \
         UNION ALL SELECT owner FROM nusadb_owners \
         UNION ALL SELECT unnest(string_to_array(roles, ',')) FROM nusadb_policies) AS named \
         WHERE n = '{name}'"
    )
}

/// The objects every case below grants on.
async fn objects(db: &mut Db) {
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
        "INSERT INTO t VALUES (1, 1), (2, 20)",
        "CREATE SCHEMA s",
        "CREATE SEQUENCE q",
        "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
        "CREATE PROCEDURE p() LANGUAGE SQL AS $$ SELECT 1 $$",
        "CREATE ROLE team",
        "CREATE ROLE bob LOGIN",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
    ] {
        ok(&mut db.root, sql).await;
    }
}

#[tokio::test]
async fn each_kind_of_privilege_or_policy_keeps_the_role_until_it_is_revoked() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    // (grants that name the role `k`, what the refusal names, how it is cleared)
    let cases = [
        (
            &["GRANT SELECT ON t TO k"][..],
            "privileges for table `public.t`",
            &["REVOKE SELECT ON t FROM k"][..],
        ),
        (
            &["GRANT SELECT (v) ON t TO k"],
            "privileges for column `v` of table `public.t`",
            &["REVOKE SELECT (v) ON t FROM k"],
        ),
        (
            &["GRANT USAGE ON SCHEMA s TO k"],
            "privileges for schema `s`",
            &["REVOKE USAGE ON SCHEMA s FROM k"],
        ),
        (
            &["GRANT USAGE ON SEQUENCE q TO k"],
            "privileges for sequence `q`",
            &["REVOKE USAGE ON SEQUENCE q FROM k"],
        ),
        (
            &["GRANT EXECUTE ON FUNCTION f() TO k"],
            "privileges for function `f`",
            &["REVOKE EXECUTE ON FUNCTION f() FROM k"],
        ),
        (
            &["GRANT EXECUTE ON PROCEDURE p() TO k"],
            "privileges for procedure `p`",
            &["REVOKE EXECUTE ON PROCEDURE p() FROM k"],
        ),
        (
            &["GRANT CONNECT ON DATABASE d TO k"],
            "privileges for database `d`",
            &["REVOKE CONNECT ON DATABASE d FROM k"],
        ),
        (
            &["CREATE POLICY pk ON t FOR SELECT TO bob, k USING (v > 10)"],
            "target of policy `pk` on table `public.t`",
            &["ALTER POLICY pk ON t TO bob"],
        ),
    ];
    for (grants, named, clear) in cases {
        ok(&mut db.root, "CREATE ROLE k").await;
        ok(&mut db.root, "GRANT team TO k").await;
        ok(&mut db.root, "GRANT k TO bob").await;
        for sql in grants {
            ok(&mut db.root, sql).await;
        }
        let (code, message) = refusal(&mut db.root, "DROP ROLE k").await;
        assert_eq!(code, "2BP01", "{named}: {message}");
        assert!(message.contains(named), "{named}: {message}");
        // Refused in a list, and with IF EXISTS, too; nothing is dropped.
        for sql in ["DROP ROLE team, k", "DROP ROLE IF EXISTS k"] {
            refused(&mut db.root, sql, "2BP01").await;
        }
        assert_eq!(
            one(
                &mut db.root,
                "SELECT count(*) FROM nusadb_roles WHERE name IN ('k', 'team')"
            )
            .await,
            "2"
        );
        for sql in clear {
            ok(&mut db.root, sql).await;
        }
        // The memberships, on either side, go with the role.
        ok(&mut db.root, "DROP ROLE k").await;
        assert_eq!(one(&mut db.root, &rows_naming("k")).await, "0", "{named}");
    }
}

#[tokio::test]
async fn a_role_that_granted_a_privilege_is_kept_until_the_grant_is_revoked() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    for sql in [
        "CREATE ROLE g LOGIN",
        "GRANT SELECT ON t TO g WITH GRANT OPTION",
        "GRANT SELECT (v) ON t TO g WITH GRANT OPTION",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut g = session(&db, "g").await;
    ok(&mut g, "GRANT SELECT ON t TO bob").await;
    ok(&mut g, "GRANT SELECT (v) ON t TO alice").await;
    // Its own grants revoked, the ones it made still keep it.
    let (code, message) = refusal(&mut db.root, "DROP ROLE g").await;
    assert_eq!(code, "2BP01");
    assert!(
        message.contains("privileges for table `public.t`")
            && message.contains("privileges for column `v` of table `public.t`")
            && message.ends_with("revoke these privileges first"),
        "{message}"
    );
    ok(&mut db.root, "REVOKE SELECT ON t FROM g CASCADE").await;
    let (_, message) = refusal(&mut db.root, "DROP ROLE g").await;
    assert!(
        !message.contains("privileges for table")
            && message.contains("privileges for column `v` of table `public.t`"),
        "{message}"
    );
    ok(&mut db.root, "REVOKE SELECT (v) ON t FROM g CASCADE").await;
    // A column grant it made is revoked from the role it was made to.
    refused(&mut db.root, "DROP ROLE g", "2BP01").await;
    ok(&mut db.root, "REVOKE SELECT (v) ON t FROM alice").await;
    ok(&mut db.root, "DROP ROLE g").await;
    assert_eq!(one(&mut db.root, &rows_naming("g")).await, "0");
    let mut bob = session(&db, "bob").await;
    refused(&mut bob, "SELECT id FROM t", DENIED).await;
    // Owning still refuses as before.
    ok(&mut db.root, "CREATE ROLE o LOGIN").await;
    ok(&mut db.root, "CREATE TABLE ot (id INT)").await;
    ok(&mut db.root, "ALTER TABLE ot OWNER TO o").await;
    let (code, message) = refusal(&mut db.root, "DROP ROLE o").await;
    assert_eq!(code, "2BP01");
    assert!(message.contains("still owns `public.ot`"), "{message}");
}

#[tokio::test]
async fn a_refusal_names_a_hundred_objects_and_counts_the_rest() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    ok(&mut db.root, "CREATE ROLE many").await;
    for i in 0..103 {
        ok(&mut db.root, &format!("CREATE TABLE m{i:03} (id INT)")).await;
        ok(&mut db.root, &format!("GRANT SELECT ON m{i:03} TO many")).await;
    }
    ok(&mut db.root, "GRANT SELECT (v) ON t TO many").await;
    ok(
        &mut db.root,
        "CREATE POLICY pm ON t FOR SELECT TO many USING (true)",
    )
    .await;
    let (code, message) = refusal(&mut db.root, "DROP ROLE many").await;
    assert_eq!(code, "2BP01");
    assert_eq!(
        message.matches("privileges for table").count(),
        100,
        "{message}"
    );
    assert!(
        message.contains(
            "`public.m099`, and 5 other objects; revoke these privileges and take \
                          the role out of these policies with ALTER POLICY ... TO first"
        ),
        "{message}"
    );
}

#[tokio::test]
async fn a_role_created_again_under_a_dropped_name_holds_nothing() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    for sql in [
        "CREATE ROLE r LOGIN",
        "GRANT team TO r",
        "GRANT SELECT ON t TO r",
        "GRANT UPDATE (v) ON t TO r",
        "GRANT USAGE ON SEQUENCE q TO r",
        "CREATE POLICY pr ON t FOR SELECT TO r USING (true)",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "REVOKE SELECT ON t FROM r",
        "REVOKE UPDATE (v) ON t FROM r",
        "REVOKE USAGE ON SEQUENCE q FROM r",
        "DROP POLICY pr ON t",
        "DROP ROLE r",
        "CREATE ROLE r LOGIN",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, &rows_naming("r")).await, "0");
    let mut r = session(&db, "r").await;
    refused(&mut r, "SELECT id FROM t", DENIED).await;
    refused(&mut r, "UPDATE t SET v = 0", DENIED).await;
    refused(&mut r, "SET ROLE team", DENIED).await;
}

/// Grants held under a name no role has, as an earlier release could leave them behind, are gone
/// once a role takes the name, by `CREATE ROLE` or by a rename. Grants made under the name of a
/// login that has no role of its own stay with the objects they are on.
#[tokio::test]
async fn a_new_role_takes_no_grant_left_under_its_name() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    let plant = |grantee: &str, grantor: &str| {
        let engine = &*db.engine;
        let txn = engine
            .begin(nusadb_core::engine::IsolationLevel::default())
            .unwrap();
        rbac::insert_grant(
            engine,
            txn,
            &GrantRecord {
                grantee: Grantee::Role(grantee.to_owned()),
                kind: ObjectKind::Table,
                object: "public.t".to_owned(),
                privilege: Privilege::Select,
                grantor: grantor.to_owned(),
                grantable: false,
            },
        )
        .unwrap();
        rbac::insert_column_grant(
            engine,
            txn,
            &ColumnGrantRecord {
                grantee: Grantee::Role(grantee.to_owned()),
                object: "public.t".to_owned(),
                column: "v".to_owned(),
                privilege: Privilege::Update,
                grantor: grantor.to_owned(),
                grantable: false,
            },
        )
        .unwrap();
        engine.commit(txn).unwrap();
    };
    plant("ghost", "nusadb-root");
    plant("ghost2", "nusadb-root");
    assert_eq!(one(&mut db.root, &rows_naming("ghost")).await, "2");
    ok(&mut db.root, "CREATE ROLE ghost LOGIN").await;
    assert_eq!(one(&mut db.root, &rows_naming("ghost")).await, "0");
    let mut ghost = session(&db, "ghost").await;
    refused(&mut ghost, "SELECT id FROM t", DENIED).await;
    refused(&mut ghost, "UPDATE t SET v = 0", DENIED).await;
    ok(&mut db.root, "CREATE ROLE spare").await;
    ok(&mut db.root, "ALTER ROLE spare RENAME TO ghost2").await;
    assert_eq!(one(&mut db.root, &rows_naming("ghost2")).await, "0");

    // A login with no role makes a grant on its own table; giving it a role keeps the grant.
    ok(&mut db.root, "GRANT CREATE ON SCHEMA public TO PUBLIC").await;
    let mut nobody = wire_session::open(&db.engine, "nobody").await;
    ok(&mut nobody, "CREATE TABLE nt (id INT)").await;
    ok(&mut nobody, "GRANT SELECT ON nt TO bob").await;
    ok(&mut db.root, "CREATE ROLE nobody LOGIN").await;
    let mut bob = session(&db, "bob").await;
    ok(&mut bob, "SELECT id FROM nt").await;
}

/// A grant left on an object that is gone cannot be revoked, so it does not keep a role: the drop
/// removes it.
#[tokio::test]
async fn a_grant_on_an_object_that_is_gone_does_not_keep_a_role() {
    let mut db = Db::new().await;
    objects(&mut db).await;
    ok(&mut db.root, "CREATE ROLE r").await;
    let engine = &*db.engine;
    let txn = engine
        .begin(nusadb_core::engine::IsolationLevel::default())
        .unwrap();
    for (grantee, grantor) in [("r", "nusadb-root"), ("bob", "r")] {
        rbac::insert_grant(
            engine,
            txn,
            &GrantRecord {
                grantee: Grantee::Role(grantee.to_owned()),
                kind: ObjectKind::Table,
                object: "public.gone".to_owned(),
                privilege: Privilege::Select,
                grantor: grantor.to_owned(),
                grantable: false,
            },
        )
        .unwrap();
    }
    rbac::insert_column_grant(
        engine,
        txn,
        &ColumnGrantRecord {
            grantee: Grantee::Role("r".to_owned()),
            object: "public.t".to_owned(),
            column: "gone".to_owned(),
            privilege: Privilege::Select,
            grantor: "nusadb-root".to_owned(),
            grantable: false,
        },
    )
    .unwrap();
    engine.commit(txn).unwrap();
    assert_eq!(one(&mut db.root, &rows_naming("r")).await, "3");
    ok(&mut db.root, "DROP ROLE r").await;
    assert_eq!(one(&mut db.root, &rows_naming("r")).await, "0");
}
