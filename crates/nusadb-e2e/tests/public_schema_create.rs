//! A database a server creates starts without `CREATE` on `public` for `PUBLIC` when the server
//! authenticates its users: only the owner of `public`, a superuser and the roles granted it create
//! there. A database that already holds anything keeps its grants.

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
use nusadb_sql::rbac::settle_new_database;
use wire_session::{Conn, DENIED, ROOT, ok, one, open, refused};

/// Every kind of object a statement creates in `public`, one statement each, under fresh names
/// made from `tag`.
fn creations(tag: &str) -> Vec<String> {
    vec![
        format!("CREATE TABLE {tag}_t (id INT)"),
        format!("CREATE TABLE {tag}_ctas AS SELECT 1 AS x"),
        format!("SELECT 1 AS x INTO {tag}_into"),
        format!("CREATE VIEW {tag}_v AS SELECT 1 AS x"),
        format!("CREATE MATERIALIZED VIEW {tag}_mv AS SELECT 1 AS x"),
        format!("CREATE SEQUENCE {tag}_s"),
        format!("CREATE FUNCTION {tag}_f() RETURNS INT LANGUAGE SQL AS 'SELECT 1'"),
        format!("CREATE PROCEDURE {tag}_p() LANGUAGE SQL AS $$ SELECT 1 $$"),
        format!("CREATE TYPE {tag}_ty AS ENUM ('a')"),
        format!("CREATE DOMAIN {tag}_dm AS INT CHECK (VALUE > 0)"),
        format!("CREATE TABLE public.{tag}_q (id INT)"),
    ]
}

const OWNER: &str = "SELECT schema_owner FROM information_schema.schemata \
                     WHERE schema_name = 'public'";
const PUBLIC_CREATE: &str = "SELECT count(*) FROM information_schema.schema_privileges \
                             WHERE schema_name = 'public' AND grantee = 'public' \
                             AND privilege_type = 'CREATE'";

/// A database as an authenticating server creates it, with `app` owning `public`, and roles `bob`
/// (no grant) and `carol` (a member of `grp`, which holds `CREATE` on `public`).
async fn new_database() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    assert!(settle_new_database(&*engine, true, Some("app")).unwrap());
    let mut root = open(&engine, ROOT).await;
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE grp",
        "GRANT grp TO carol",
    ] {
        ok(&mut root, sql).await;
    }
    (engine, root)
}

#[tokio::test]
async fn a_role_without_a_grant_creates_nothing_in_public_of_a_new_database() {
    let (engine, mut root) = new_database().await;
    let mut bob = open(&engine, "bob").await;
    for sql in creations("b") {
        refused(&mut bob, &sql, DENIED).await;
    }
    // A temporary table needs no grant.
    ok(&mut bob, "CREATE TEMP TABLE scratch (id INT)").await;
    // The superuser and the owner of `public` create every kind of object there.
    for sql in creations("r") {
        ok(&mut root, &sql).await;
    }
    let mut app = open(&engine, "app").await;
    for sql in creations("a") {
        ok(&mut app, &sql).await;
    }
    assert_eq!(one(&mut bob, OWNER).await, "app");
    assert_eq!(one(&mut root, PUBLIC_CREATE).await, "0");
}

#[tokio::test]
async fn the_owner_of_public_grants_create_and_revokes_it() {
    let (engine, mut root) = new_database().await;
    let mut app = open(&engine, "app").await;
    let mut bob = open(&engine, "bob").await;
    let mut carol = open(&engine, "carol").await;
    ok(&mut app, "GRANT CREATE ON SCHEMA public TO bob").await;
    ok(&mut bob, "CREATE TABLE bt (id INT)").await;
    ok(&mut app, "REVOKE CREATE ON SCHEMA public FROM bob").await;
    refused(&mut bob, "CREATE TABLE bt2 (id INT)", DENIED).await;
    // A member of a granted role creates through it.
    refused(&mut carol, "CREATE TABLE ct (id INT)", DENIED).await;
    ok(&mut app, "GRANT CREATE ON SCHEMA public TO grp").await;
    ok(&mut carol, "CREATE TABLE ct (id INT)").await;
    // A grant WITH GRANT OPTION lets its holder pass it on.
    ok(
        &mut app,
        "GRANT CREATE ON SCHEMA public TO bob WITH GRANT OPTION",
    )
    .await;
    ok(&mut root, "CREATE ROLE dan LOGIN").await;
    ok(&mut bob, "GRANT CREATE ON SCHEMA public TO dan").await;
    let mut dan = open(&engine, "dan").await;
    ok(&mut dan, "CREATE TABLE dt (id INT)").await;
    // A role without the right to grant it is refused.
    refused(&mut carol, "GRANT CREATE ON SCHEMA public TO bob", DENIED).await;
    // Granting it to PUBLIC gives every role the old rule back.
    ok(&mut app, "GRANT CREATE ON SCHEMA public TO PUBLIC").await;
    ok(&mut root, "CREATE ROLE eve LOGIN").await;
    let mut eve = open(&engine, "eve").await;
    ok(&mut eve, "CREATE TABLE et (id INT)").await;
    assert_eq!(one(&mut eve, PUBLIC_CREATE).await, "1");
    ok(&mut app, "REVOKE CREATE ON SCHEMA public FROM PUBLIC").await;
    refused(&mut eve, "CREATE TABLE et2 (id INT)", DENIED).await;
}

#[tokio::test]
async fn the_rule_holds_inside_a_transaction_and_after_a_rollback() {
    let (engine, _root) = new_database().await;
    let mut app = open(&engine, "app").await;
    let mut bob = open(&engine, "bob").await;
    ok(&mut app, "BEGIN").await;
    ok(&mut app, "GRANT CREATE ON SCHEMA public TO bob").await;
    ok(&mut app, "SAVEPOINT s").await;
    ok(&mut app, "REVOKE CREATE ON SCHEMA public FROM bob").await;
    ok(&mut app, "ROLLBACK TO SAVEPOINT s").await;
    ok(&mut app, "ROLLBACK").await;
    refused(&mut bob, "CREATE TABLE t (id INT)", DENIED).await;
    ok(&mut app, "BEGIN").await;
    ok(&mut app, "GRANT CREATE ON SCHEMA public TO bob").await;
    ok(&mut app, "COMMIT").await;
    ok(&mut bob, "CREATE TABLE t (id INT)").await;
}

#[tokio::test]
async fn a_database_that_holds_anything_keeps_create_for_every_role() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "CREATE TABLE kept (id INT)").await;
    assert!(!settle_new_database(&*engine, true, Some("app")).unwrap());
    ok(&mut root, "CREATE ROLE bob LOGIN").await;
    let mut bob = open(&engine, "bob").await;
    for sql in creations("b") {
        ok(&mut bob, &sql).await;
    }
    assert_eq!(one(&mut bob, OWNER).await, ROOT);
    assert_eq!(one(&mut bob, PUBLIC_CREATE).await, "1");
    // The statement that applies the rule to it, and the one that undoes that.
    ok(&mut root, "REVOKE CREATE ON SCHEMA public FROM PUBLIC").await;
    refused(&mut bob, "CREATE TABLE b2 (id INT)", DENIED).await;
    ok(&mut root, "GRANT CREATE ON SCHEMA public TO PUBLIC").await;
    ok(&mut bob, "CREATE TABLE b2 (id INT)").await;
}

#[tokio::test]
async fn a_database_holding_only_a_schema_is_not_new() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    engine.create_schema(txn, "app").unwrap();
    engine.commit(txn).unwrap();
    assert!(!settle_new_database(&*engine, true, None).unwrap());
    let mut root = open(&engine, ROOT).await;
    assert_eq!(one(&mut root, PUBLIC_CREATE).await, "1");
}

#[tokio::test]
async fn a_new_database_is_set_up_once() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    assert!(settle_new_database(&*engine, true, Some("app")).unwrap());
    assert!(!settle_new_database(&*engine, false, Some("other")).unwrap());
    let mut root = open(&engine, ROOT).await;
    assert_eq!(one(&mut root, OWNER).await, "app");
    assert_eq!(one(&mut root, PUBLIC_CREATE).await, "0");
}

#[tokio::test]
async fn a_trusting_server_keeps_create_for_every_role_and_may_still_record_an_owner() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    assert!(settle_new_database(&*engine, false, Some("dave")).unwrap());
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, "CREATE ROLE bob LOGIN").await;
    let mut bob = open(&engine, "bob").await;
    ok(&mut bob, "CREATE TABLE bt (id INT)").await;
    assert_eq!(one(&mut bob, OWNER).await, "dave");
    assert_eq!(one(&mut bob, PUBLIC_CREATE).await, "1");
    // As owner, `dave` may take the right away from every role.
    let mut dave = open(&engine, "dave").await;
    ok(&mut dave, "REVOKE CREATE ON SCHEMA public FROM PUBLIC").await;
    refused(&mut bob, "CREATE TABLE bt2 (id INT)", DENIED).await;
    ok(&mut dave, "CREATE TABLE dt (id INT)").await;
}

#[tokio::test]
async fn the_bootstrap_superuser_is_never_recorded_as_the_owner() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    assert!(settle_new_database(&*engine, true, Some(ROOT)).unwrap());
    let mut root = open(&engine, ROOT).await;
    assert_eq!(one(&mut root, OWNER).await, ROOT);
    let owners = ok(
        &mut root,
        "SELECT count(*) FROM nusadb_owners WHERE kind = 'SCHEMA'",
    )
    .await;
    assert_eq!(owners[0][0].as_deref(), Some("0"));
    ok(&mut root, "CREATE ROLE bob LOGIN").await;
    let mut bob = open(&engine, "bob").await;
    refused(&mut bob, "CREATE TABLE bt (id INT)", DENIED).await;
}
