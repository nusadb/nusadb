//! `ALTER ROLE r RENAME TO s` (or `ALTER USER`) gives a role a new name. Roles are known by name, so
//! everything that names the role names the new one afterwards: the grants it holds and the ones it
//! made, its memberships on both sides, the objects it owns and the policies that apply to it. A
//! session keeps the name it logged in or switched to, so a session acting as the old name acts as
//! a role that no longer exists.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_sql::ast::{Grantee, ObjectKind, Privilege};
use nusadb_sql::rbac::{self, GrantRecord};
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

/// Record, as an earlier release or a login without a role of its own could leave it, a grant of
/// `SELECT` on `object` to `grantee` made by `grantor`.
fn plant_grant(db: &Db, object: &str, grantee: &str, grantor: &str) {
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
            object: object.to_owned(),
            privilege: Privilege::Select,
            grantor: grantor.to_owned(),
            grantable: false,
        },
    )
    .unwrap();
    engine.commit(txn).unwrap();
}

/// Record a policy `name` on `public.table` for `role`, without checking that the role exists, as
/// an earlier release stored one.
fn plant_policy(db: &Db, name: &str, table: &str, role: &str) {
    let mut session = nusadb_sql::Session::new(&*db.engine);
    session.set_current_user(wire_session::ROOT);
    session
        .execute(nusadb_sql::plan(
            nusadb_sql::planner::LogicalPlan::CreatePolicy(nusadb_sql::planner::CreatePolicyPlan {
                schema: "public".to_owned(),
                name: name.to_owned(),
                table: table.to_owned(),
                replace: false,
                permissive: true,
                command: nusadb_sql::ast::PolicyCommand::All,
                roles: vec![role.to_owned()],
                roles_named: false,
                using: Some("true".to_owned()),
                check: None,
                bindings: nusadb_sql::analyzer::NameBindings::default(),
            }),
        ))
        .unwrap();
}

/// Record `owner` as the owner of `object`, as a login without a role of its own could leave it.
fn plant_owner(db: &Db, kind: ObjectKind, object: &str, owner: &str) {
    let engine = &*db.engine;
    let txn = engine
        .begin(nusadb_core::engine::IsolationLevel::default())
        .unwrap();
    rbac::set_owner(engine, txn, kind, object, owner).unwrap();
    engine.commit(txn).unwrap();
}

/// Every role name the role, membership, privilege, column privilege, owner and policy catalogs
/// hold, sorted and without repeats.
async fn names(conn: &mut Conn) -> String {
    one(
        conn,
        "SELECT coalesce(string_agg(DISTINCT n, ',' ORDER BY n), '') FROM ( \
         SELECT name AS n FROM nusadb_roles \
         UNION ALL SELECT role FROM nusadb_role_members \
         UNION ALL SELECT member FROM nusadb_role_members \
         UNION ALL SELECT grantee FROM nusadb_privileges \
         UNION ALL SELECT grantor FROM nusadb_privileges \
         UNION ALL SELECT grantee FROM nusadb_column_privileges \
         UNION ALL SELECT grantor FROM nusadb_column_privileges \
         UNION ALL SELECT owner FROM nusadb_owners \
         UNION ALL SELECT roles FROM nusadb_policies) AS all_names",
    )
    .await
}

/// `alice` holds and makes grants of every kind, belongs to `team` and has `carol` as a member,
/// owns objects of every kind and is named by a policy.
async fn alice_everywhere(db: &mut Db) {
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE team",
        "CREATE ROLE maker LOGIN CREATEDB",
        "GRANT team TO alice",
        "GRANT alice TO carol",
        "GRANT CREATE ON SCHEMA public TO alice",
        "CREATE SCHEMA s",
        "GRANT USAGE, CREATE ON SCHEMA s TO alice",
        "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
        "INSERT INTO t VALUES (1, 1), (2, 20)",
        "GRANT SELECT ON t TO alice WITH GRANT OPTION",
        "GRANT UPDATE (v) ON t TO alice",
        "CREATE SEQUENCE sq",
        "GRANT USAGE ON SEQUENCE sq TO alice",
        "CREATE FUNCTION twice(x INT) RETURNS INT LANGUAGE SQL AS $$ SELECT x * 2 $$",
        "GRANT EXECUTE ON FUNCTION twice(INT) TO alice",
        "CREATE TABLE r (id INT PRIMARY KEY, v INT)",
        "INSERT INTO r VALUES (1, 1), (2, 20)",
        "GRANT SELECT ON r TO alice, bob",
        "ALTER TABLE r ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY mine ON r FOR SELECT TO bob, alice USING (v > 10)",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "GRANT SELECT ON t TO bob",
        "CREATE TABLE at (id INT)",
        "INSERT INTO at VALUES (7)",
        "GRANT SELECT ON at TO bob",
        "GRANT SELECT (id) ON at TO carol",
        "CREATE VIEW av AS SELECT id FROM at",
        "CREATE SEQUENCE s.asq",
        "CREATE FUNCTION s.af() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
        "CREATE TYPE mood AS ENUM ('ok')",
    ] {
        ok(&mut db.alice, sql).await;
    }
}

#[tokio::test]
async fn everything_naming_a_role_names_its_new_name() {
    let mut db = Db::new().await;
    alice_everywhere(&mut db).await;
    let before = names(&mut db.root).await;
    assert!(before.contains("alice"), "{before}");
    let owned = "SELECT string_agg(kind || ' ' || object, ',' ORDER BY kind, object) \
                 FROM nusadb_owners WHERE owner =";
    let owned_before = one(&mut db.root, &format!("{owned} 'alice'")).await;
    assert_eq!(
        owned_before,
        "FUNCTION s.af,SEQUENCE s.asq,TABLE public.at,TABLE public.av,TYPE mood"
    );
    ok(&mut db.root, "ALTER ROLE alice RENAME TO alice2").await;
    assert_eq!(
        names(&mut db.root).await,
        before.replace("alice", "alice2"),
        "every row names the new name"
    );
    assert_eq!(
        one(&mut db.root, &format!("{owned} 'alice2'")).await,
        owned_before
    );

    // A new session as the new name has all of it.
    let mut alice2 = session(&db, "alice2").await;
    assert_eq!(one(&mut alice2, "SELECT count(*) FROM t").await, "2");
    ok(&mut alice2, "UPDATE t SET v = v WHERE id = 1").await;
    assert_eq!(one(&mut alice2, "SELECT nextval('sq')").await, "1");
    assert_eq!(one(&mut alice2, "SELECT twice(2)").await, "4");
    assert_eq!(one(&mut alice2, "SELECT count(*) FROM r").await, "1");
    ok(&mut alice2, "CREATE TABLE s.more (id INT)").await;
    // It may pass on what it holds with the option, and take back what it gave.
    ok(&mut alice2, "REVOKE SELECT ON t FROM bob").await;
    ok(&mut alice2, "GRANT SELECT ON t TO bob").await;
    refused(&mut db.root, "REVOKE SELECT ON t FROM alice2", "2BP01").await;
    // Its memberships hold on both sides.
    ok(&mut alice2, "SET ROLE team").await;
    ok(&mut alice2, "RESET ROLE").await;
    let mut carol = session(&db, "carol").await;
    ok(&mut carol, "SET ROLE alice2").await;
    assert_eq!(one(&mut carol, "SELECT count(*) FROM at").await, "1");
    // And what it owns stays its own.
    ok(&mut alice2, "DROP VIEW av").await;
    ok(&mut alice2, "ALTER TABLE at RENAME TO at2").await;
    ok(&mut alice2, "DROP TYPE mood").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT grantor || ':' || grantee || ':' || privilege_type FROM information_schema.table_privileges \
             WHERE table_name = 't' AND grantee = 'alice2'",
        )
        .await,
        "nusadb-root:alice2:SELECT"
    );
    assert_eq!(
        one(
            &mut db.root,
            "SELECT array_to_string(roles, ',') FROM information_schema.nusadb_policies",
        )
        .await,
        "bob,alice2"
    );
}

/// After a rename, no row of any catalog names the old name: a role made later under it holds no
/// membership, grant of any kind (held or made), ownership or policy of the renamed role's.
#[tokio::test]
async fn a_role_made_later_under_the_old_name_holds_nothing() {
    let mut db = Db::new().await;
    alice_everywhere(&mut db).await;
    for sql in [
        "CREATE PROCEDURE note() LANGUAGE SQL AS $$ SELECT 1 $$",
        "GRANT EXECUTE ON PROCEDURE note() TO alice",
        "GRANT CONNECT, CREATE, TEMPORARY ON DATABASE nusadb TO alice",
        "GRANT USAGE ON SCHEMA s TO bob",
        "REVOKE EXECUTE ON FUNCTION twice(INT) FROM PUBLIC",
        "REVOKE EXECUTE ON PROCEDURE note() FROM PUBLIC",
    ] {
        ok(&mut db.root, sql).await;
    }
    // Grants alice made: on its own table to a column of it, and on what it holds with the option.
    ok(
        &mut db.alice,
        "GRANT UPDATE (id) ON at TO bob WITH GRANT OPTION",
    )
    .await;
    let naming = |name: &str| {
        format!(
            "SELECT (SELECT count(*) FROM nusadb_role_members WHERE role = '{name}' OR member = \
             '{name}') + (SELECT count(*) FROM nusadb_privileges WHERE grantee = '{name}' OR \
             grantor = '{name}') + (SELECT count(*) FROM nusadb_column_privileges WHERE grantee \
             = '{name}' OR grantor = '{name}') + (SELECT count(*) FROM nusadb_owners WHERE owner \
             = '{name}') + (SELECT count(*) FROM nusadb_policies WHERE ',' || roles || ',' LIKE \
             '%,{name},%')"
        )
    };
    let before = one(&mut db.root, &naming("alice")).await;
    assert_ne!(before, "0");
    ok(&mut db.root, "ALTER ROLE alice RENAME TO alice2").await;
    assert_eq!(one(&mut db.root, &naming("alice")).await, "0");
    assert_eq!(one(&mut db.root, &naming("alice2")).await, before);

    ok(&mut db.root, "CREATE ROLE alice LOGIN").await;
    assert_eq!(one(&mut db.root, &naming("alice")).await, "0");
    let mut fresh = session(&db, "alice").await;
    for sql in [
        "SELECT count(*) FROM t",
        "SELECT count(*) FROM r",
        "SELECT count(*) FROM at",
        "UPDATE t SET v = v",
        "SELECT nextval('sq')",
        "SELECT twice(1)",
        "CALL note()",
        "CREATE TABLE s.mine (id INT)",
        "SET ROLE team",
        "DROP VIEW av",
        "DROP TYPE mood",
        "GRANT SELECT ON t TO bob",
        "REVOKE UPDATE (id) ON at FROM bob",
    ] {
        refused(&mut fresh, sql, DENIED).await;
    }
    let mut carol = session(&db, "carol").await;
    refused(&mut carol, "SET ROLE alice", DENIED).await;
    // The renamed role still has them.
    let mut alice2 = session(&db, "alice2").await;
    assert_eq!(one(&mut alice2, "SELECT twice(1)").await, "2");
    ok(&mut alice2, "CALL note()").await;
    assert_eq!(
        one(
            &mut fresh,
            "SELECT count(*) FROM information_schema.applicable_roles",
        )
        .await,
        "0"
    );
}

/// A role that belongs to a superuser role, directly or through another role, is renamed only by
/// a superuser: `CREATEROLE` and the admin option on it are not enough.
#[tokio::test]
async fn a_role_that_belongs_to_a_superuser_role_is_renamed_only_by_a_superuser() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE boss SUPERUSER",
        "CREATE ROLE mid",
        "CREATE ROLE under LOGIN",
        "CREATE ROLE admin CREATEROLE LOGIN",
        // It holds the admin option without inheriting, so it is no superuser itself.
        "CREATE ROLE keeper LOGIN NOINHERIT",
        "GRANT boss TO mid",
        "GRANT mid TO under",
        "GRANT under TO keeper WITH ADMIN OPTION",
        "GRANT mid TO keeper WITH ADMIN OPTION",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut admin = session(&db, "admin").await;
    let mut keeper = session(&db, "keeper").await;
    for role in ["boss", "mid", "under"] {
        let sql = format!("ALTER ROLE {role} RENAME TO {role}2");
        refused(&mut admin, &sql, DENIED).await;
        refused(&mut keeper, &sql, DENIED).await;
    }
    // Once it no longer reaches one, CREATEROLE with the admin option on it renames it; the admin
    // option alone does not.
    ok(&mut db.root, "REVOKE mid FROM under").await;
    refused(&mut admin, "ALTER ROLE under RENAME TO under2", DENIED).await;
    ok(&mut db.root, "GRANT under TO admin WITH ADMIN OPTION").await;
    ok(&mut admin, "ALTER ROLE under RENAME TO under2").await;
    refused(&mut keeper, "ALTER ROLE under2 RENAME TO under3", DENIED).await;
    ok(&mut db.root, "ALTER ROLE keeper CREATEROLE").await;
    ok(&mut keeper, "ALTER ROLE under2 RENAME TO under3").await;
    ok(&mut db.root, "ALTER ROLE mid RENAME TO mid2").await;
    ok(&mut db.root, "ALTER ROLE boss RENAME TO boss2").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(role || '>' || member, ',' ORDER BY role, member) FROM \
             nusadb_role_members",
        )
        .await,
        "boss2>mid2,mid2>keeper,under3>admin,under3>keeper"
    );
}

#[tokio::test]
async fn a_session_acting_as_the_old_name_keeps_none_of_the_roles_rights() {
    let mut db = Db::new().await;
    alice_everywhere(&mut db).await;
    // `alice` is connected and switched to nothing else; `carol` acts as `alice`.
    let mut carol = session(&db, "carol").await;
    ok(&mut carol, "SET ROLE alice").await;
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM t").await, "2");
    ok(&mut db.root, "ALTER ROLE alice RENAME TO alice2").await;
    for conn in [&mut db.alice, &mut carol] {
        assert_eq!(one(conn, "SELECT current_user").await, "alice");
        refused(conn, "SELECT count(*) FROM t", DENIED).await;
        refused(conn, "SELECT count(*) FROM r", DENIED).await;
        refused(conn, "DROP TABLE at", DENIED).await;
        refused(conn, "GRANT SELECT ON t TO bob", DENIED).await;
    }
    // `carol` still belongs to the renamed role under its new name.
    ok(&mut carol, "SET ROLE alice2").await;
    assert_eq!(one(&mut carol, "SELECT count(*) FROM t").await, "2");
    // A new role under the old name starts with nothing of the renamed one's.
    ok(&mut db.root, "CREATE ROLE alice LOGIN").await;
    refused(&mut db.alice, "SELECT count(*) FROM t", DENIED).await;
    let mut fresh = session(&db, "alice").await;
    refused(&mut fresh, "SELECT count(*) FROM at", DENIED).await;
}

#[tokio::test]
async fn who_may_rename_which_role() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE boss SUPERUSER LOGIN",
        "CREATE ROLE admin CREATEROLE LOGIN",
        "CREATE ROLE keeper LOGIN",
        "CREATE ROLE kept LOGIN",
        "CREATE ROLE other LOGIN",
        "GRANT kept TO keeper WITH ADMIN OPTION",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut boss = session(&db, "boss").await;
    let mut admin = session(&db, "admin").await;
    let mut keeper = session(&db, "keeper").await;
    // The session's login and the role it acts as cannot be renamed, by anyone.
    refused(&mut db.alice, "ALTER ROLE alice RENAME TO a2", "0A000").await;
    refused(&mut boss, "ALTER ROLE boss RENAME TO b2", "0A000").await;
    ok(&mut boss, "SET ROLE alice").await;
    refused(&mut boss, "ALTER ROLE alice RENAME TO a2", "0A000").await;
    ok(&mut boss, "RESET ROLE").await;
    // A role without CREATEROLE or the admin option may not rename another.
    refused(&mut db.alice, "ALTER ROLE other RENAME TO o2", DENIED).await;
    refused(&mut db.alice, "ALTER ROLE nosuch RENAME TO o2", DENIED).await;
    // The admin option alone is not enough, and neither is CREATEROLE alone.
    refused(&mut keeper, "ALTER ROLE kept RENAME TO kept2", DENIED).await;
    refused(&mut admin, "ALTER USER other RENAME TO other2", DENIED).await;
    // CREATEROLE with the admin option on a role renames that role, and no other.
    ok(&mut db.root, "ALTER ROLE keeper CREATEROLE").await;
    ok(&mut keeper, "ALTER ROLE kept RENAME TO kept2").await;
    refused(&mut keeper, "ALTER ROLE other RENAME TO o2", DENIED).await;
    ok(&mut db.root, "GRANT other TO admin WITH ADMIN OPTION").await;
    ok(&mut admin, "ALTER USER other RENAME TO other2").await;
    // Never a superuser one.
    refused(&mut admin, "ALTER ROLE boss RENAME TO boss2", DENIED).await;
    refused(&mut admin, "ALTER ROLE nosuch RENAME TO x", DENIED).await;
    // A superuser renames any role, a superuser one included.
    ok(&mut db.root, "ALTER ROLE boss RENAME TO chief").await;
    refused(&mut db.root, "ALTER ROLE nosuch RENAME TO x", "42704").await;
    refused(&mut db.root, "ALTER ROLE kept2 RENAME TO keeper", "42710").await;
    refused(&mut db.root, "ALTER ROLE kept2 RENAME TO kept2", "42710").await;
    for sql in [
        "ALTER ROLE kept2 RENAME TO public",
        "ALTER ROLE kept2 RENAME TO \"nusadb-root\"",
        "ALTER ROLE public RENAME TO x",
        "ALTER ROLE \"nusadb-root\" RENAME TO x",
        "ALTER ROLE kept2 RENAME TO \"\"",
        "ALTER ROLE kept2 RENAME",
        "ALTER ROLE kept2 RENAME TO x LOGIN",
    ] {
        refused(&mut db.root, sql, "42601").await;
    }
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(name || ':' || superuser, ',' ORDER BY name) FROM nusadb_roles",
        )
        .await,
        "admin:false,alice:false,chief:true,keeper:false,kept2:false,nusadb-root:true,\
         other2:false,owner:false"
    );
    // The renamed superuser is one under its new name.
    let mut chief = session(&db, "chief").await;
    ok(&mut chief, "CREATE ROLE made LOGIN").await;
    // A read-only transaction refuses it.
    ok(&mut db.root, "BEGIN READ ONLY").await;
    refused(&mut db.root, "ALTER ROLE made RENAME TO m2", "25006").await;
    ok(&mut db.root, "ROLLBACK").await;
}

#[tokio::test]
async fn a_rename_rolls_back_with_its_transaction_or_savepoint() {
    let mut db = Db::new().await;
    alice_everywhere(&mut db).await;
    let before = names(&mut db.root).await;
    ok(&mut db.root, "BEGIN").await;
    ok(&mut db.root, "ALTER ROLE alice RENAME TO a1").await;
    ok(&mut db.root, "SAVEPOINT s").await;
    ok(&mut db.root, "ALTER ROLE a1 RENAME TO a2").await;
    ok(&mut db.root, "ROLLBACK TO SAVEPOINT s").await;
    assert_eq!(names(&mut db.root).await, before.replace("alice", "a1"));
    // Another session goes on as before until the commit.
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM t").await, "2");
    ok(&mut db.root, "ROLLBACK").await;
    assert_eq!(names(&mut db.root).await, before);
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM t").await, "2");
    ok(&mut db.root, "BEGIN").await;
    ok(&mut db.root, "ALTER ROLE alice RENAME TO a1").await;
    ok(&mut db.root, "COMMIT").await;
    assert_eq!(names(&mut db.root).await, before.replace("alice", "a1"));
}

#[tokio::test]
async fn a_role_with_prepared_transactions_is_not_renamed() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE TABLE p (id INT)").await;
    ok(&mut db.root, "GRANT INSERT ON p TO alice").await;
    ok(&mut db.alice, "BEGIN").await;
    ok(&mut db.alice, "INSERT INTO p VALUES (1)").await;
    ok(&mut db.alice, "PREPARE TRANSACTION 'pending'").await;
    refused(&mut db.root, "ALTER ROLE alice RENAME TO a2", "55006").await;
    ok(&mut db.alice, "COMMIT PREPARED 'pending'").await;
    ok(&mut db.root, "ALTER ROLE alice RENAME TO a2").await;
}

/// The owner of `public` recorded when the database was made is a role like any other owner.
#[tokio::test]
async fn the_owner_of_public_follows_the_rename() {
    let mut db = Db::new().await;
    ok(&mut db.root, "ALTER SCHEMA public OWNER TO owner").await;
    ok(&mut db.root, "ALTER ROLE owner RENAME TO keeper").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT schema_owner FROM information_schema.schemata WHERE schema_name = 'public'",
        )
        .await,
        "keeper"
    );
    let mut keeper = session(&db, "keeper").await;
    ok(&mut keeper, "GRANT CREATE ON SCHEMA public TO alice").await;
    ok(&mut db.alice, "CREATE TABLE made_here (id INT)").await;
}

/// A renamed role, and everything that names it, is what a reopened database has.
#[tokio::test]
async fn a_renamed_role_survives_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
        let mut root = wire_session::open(&engine, wire_session::ROOT).await;
        for sql in [
            "CREATE ROLE alice LOGIN",
            "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t VALUES (1, 1), (2, 20)",
            "GRANT SELECT ON t TO alice",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON t FOR SELECT TO alice USING (v > 10)",
            "ALTER ROLE alice RENAME TO alice2",
        ] {
            ok(&mut root, sql).await;
        }
        drop(root);
        for _ in 0..1000 {
            if Arc::strong_count(&engine) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(Arc::strong_count(&engine), 1, "the session did not end");
    }
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
    let mut root = wire_session::open(&engine, wire_session::ROOT).await;
    let mut alice2 = wire_session::open(&engine, "alice2").await;
    let mut alice = wire_session::open(&engine, "alice").await;
    assert_eq!(
        one(
            &mut alice2,
            "SELECT string_agg(CAST(id AS TEXT), ',') FROM t"
        )
        .await,
        "2"
    );
    refused(&mut alice, "SELECT id FROM t", DENIED).await;
    assert_eq!(names(&mut root).await, "alice2,nusadb-root");
}

/// A rename never takes over what is recorded under the new name: the objects a login without a
/// role of its own owns, the grants made under the name and the policies naming it each refuse
/// the rename (`2BP01`), for a superuser too, until they are given to another role, revoked or
/// changed. Grants still held under the name go, as for `CREATE ROLE`.
#[tokio::test]
async fn a_rename_takes_over_nothing_recorded_under_the_new_name() {
    let mut db = Db::new().await;
    for sql in [
        "GRANT CREATE ON SCHEMA public TO PUBLIC",
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE reporting",
        "CREATE ROLE mallory LOGIN CREATEROLE",
        "GRANT reporting TO mallory WITH ADMIN OPTION",
        "CREATE TABLE t (id INT)",
        "CREATE TABLE r (id INT)",
        "INSERT INTO r VALUES (1)",
        "ALTER TABLE r ENABLE ROW LEVEL SECURITY",
    ] {
        ok(&mut db.root, sql).await;
    }
    // A policy naming `px`, with no role of that name, as an earlier release could store it.
    plant_policy(&db, "pol", "r", "px");
    // `app` logs in with no role of its own: it owns what it creates under its login name.
    let mut app = wire_session::open(&db.engine, "app").await;
    ok(&mut app, "CREATE TABLE orders (id INT, secret TEXT)").await;
    ok(&mut app, "INSERT INTO orders VALUES (1, 'kept')").await;
    // A grant made under `gx`, and a grant held under `hx`, with no role of either name.
    plant_grant(&db, "public.t", "bob", "gx");
    plant_grant(&db, "public.t", "hx", "nusadb-root");
    // One left on a table that is gone keeps nothing and is removed by the rename into the name.
    plant_grant(&db, "public.gone", "bob", "lx");
    // The default schema owned under `sx`, as a database a login with no role of its own made
    // records it.
    plant_owner(&db, ObjectKind::Schema, "public", "sx");
    let mut mallory = session(&db, "mallory").await;
    for (name, entry) in [
        ("app", "owner of table `public.orders`"),
        ("sx", "owner of schema `public`"),
        ("gx", "privileges for table `public.t`"),
        ("px", "target of policy `pol` on table `public.r`"),
    ] {
        let sql = format!("ALTER ROLE reporting RENAME TO {name}");
        for conn in [&mut mallory, &mut db.root] {
            let (code, message) = refusal(conn, &sql).await;
            assert_eq!(code, "2BP01", "{sql}: {message}");
            assert!(message.contains(entry), "{sql}: {message}");
            assert!(message.contains("deployment guide"), "{sql}: {message}");
        }
    }
    // Also in a transaction block, which the refusal fails.
    ok(&mut db.root, "BEGIN").await;
    refused(&mut db.root, "ALTER ROLE reporting RENAME TO app", "2BP01").await;
    refused(&mut db.root, "SELECT 1", "25P02").await;
    ok(&mut db.root, "ROLLBACK").await;
    refused(&mut mallory, "SELECT id FROM orders", DENIED).await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_roles WHERE name = 'reporting'"
        )
        .await,
        "1"
    );

    // A grant held under a name goes with the rename into it, and so does a row left on a table
    // that is gone.
    ok(&mut mallory, "ALTER ROLE reporting RENAME TO hx").await;
    ok(&mut mallory, "ALTER ROLE hx RENAME TO lx").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE grantee IN ('hx', 'lx') OR grantor = \
             'lx'"
        )
        .await,
        "0"
    );
    let mut lx = session(&db, "lx").await;
    refused(&mut lx, "SELECT id FROM t", DENIED).await;

    // Once the rows are given to another role, revoked or changed, the name may be taken.
    ok(&mut db.root, "ALTER TABLE orders OWNER TO bob").await;
    ok(&mut mallory, "ALTER ROLE lx RENAME TO app").await;
    ok(&mut db.root, "REVOKE SELECT ON t FROM bob").await;
    ok(&mut mallory, "ALTER ROLE app RENAME TO gx").await;
    ok(&mut db.root, "ALTER POLICY pol ON r TO bob").await;
    ok(&mut mallory, "ALTER ROLE gx RENAME TO px").await;
    ok(&mut db.root, "CREATE ROLE pubo").await;
    ok(&mut db.root, "ALTER SCHEMA public OWNER TO pubo").await;
    ok(&mut mallory, "ALTER ROLE px RENAME TO sx").await;
    ok(&mut mallory, "ALTER ROLE sx RENAME TO px").await;
    // A role that owns the default schema is not dropped while it does.
    let (code, message) = refusal(&mut db.root, "DROP ROLE pubo").await;
    assert_eq!(code, "2BP01", "{message}");
    assert!(message.contains("public"), "{message}");
    let mut px = session(&db, "px").await;
    for sql in [
        "SELECT id FROM orders",
        "SELECT id FROM t",
        "SELECT id FROM r",
    ] {
        refused(&mut px, sql, DENIED).await;
    }
    let mut bob = session(&db, "bob").await;
    assert_eq!(one(&mut bob, "SELECT secret FROM orders").await, "kept");
}
