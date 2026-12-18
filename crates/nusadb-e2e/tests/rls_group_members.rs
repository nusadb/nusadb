//! A row-level security policy written `TO` a role applies to every role that holds that role's
//! privileges through membership, not only to a session logged in as that role. A restrictive
//! policy for a group narrows what the group's members see, a permissive one grants them rows, and
//! a member that does not inherit (`NOINHERIT`) is held to its own policies until it `SET ROLE`s.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused, run_as, session};

/// The ids of `table` the session reads, in order, over the simple or the extended protocol.
async fn ids_as(conn: &mut Conn, table: &str, extended: bool) -> String {
    let sql =
        format!("SELECT coalesce(string_agg(CAST(id AS TEXT), ',' ORDER BY id), '') FROM {table}");
    let rows = run_as(conn, &sql, extended)
        .await
        .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"));
    rows[0][0].clone().unwrap()
}

async fn ids(conn: &mut Conn, table: &str) -> String {
    ids_as(conn, table, false).await
}

/// Table `t` with rows 1 (EU), 2 (US) and 3 (APAC) under row-level security, a permissive policy
/// for everyone, and a restrictive policy `TO alice` that keeps only EU rows. `mallory` is an
/// inheriting member of `alice`, `dave` a member that does not inherit and has its own grant.
async fn regions(db: &mut Db) {
    for sql in [
        "CREATE TABLE t (id INT, region TEXT)",
        "INSERT INTO t VALUES (1, 'EU'), (2, 'US'), (3, 'APAC')",
        "CREATE ROLE mallory LOGIN",
        "CREATE ROLE dave LOGIN NOINHERIT",
        "GRANT SELECT ON t TO alice",
        "GRANT SELECT ON t TO dave",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p_all ON t USING (true)",
        "CREATE POLICY eu ON t AS RESTRICTIVE TO alice USING (region = 'EU')",
        "GRANT alice TO mallory WITH ADMIN OPTION",
        "GRANT alice TO dave",
    ] {
        ok(&mut db.root, sql).await;
    }
}

#[tokio::test]
async fn a_restrictive_policy_for_a_role_narrows_what_its_members_read() {
    let mut db = Db::new().await;
    regions(&mut db).await;
    assert_eq!(ids(&mut db.alice, "t").await, "1");
    let mut mallory = session(&db, "mallory").await;
    for extended in [false, true] {
        assert_eq!(ids_as(&mut mallory, "t", extended).await, "1");
    }
    // A member that does not inherit reads with its own privileges, so alice's policy is not its.
    let mut dave = session(&db, "dave").await;
    assert_eq!(ids(&mut dave, "t").await, "1,2,3");
    // Acting as alice, it is held to alice's policy.
    ok(&mut dave, "SET ROLE alice").await;
    assert_eq!(ids(&mut dave, "t").await, "1");
    ok(&mut mallory, "SET ROLE alice").await;
    assert_eq!(ids(&mut mallory, "t").await, "1");
}

#[tokio::test]
async fn a_restrictive_policy_for_a_role_narrows_its_members_writes() {
    let mut db = Db::new().await;
    regions(&mut db).await;
    ok(&mut db.root, "GRANT UPDATE, DELETE ON t TO alice").await;
    let mut mallory = session(&db, "mallory").await;
    let rows = ok(
        &mut mallory,
        "UPDATE t SET region = region WHERE id IN (2, 3) RETURNING id",
    )
    .await;
    assert!(rows.is_empty(), "mallory updated {rows:?}");
    let rows = ok(&mut mallory, "DELETE FROM t WHERE id <> 1 RETURNING id").await;
    assert!(rows.is_empty(), "mallory deleted {rows:?}");
    assert_eq!(ids(&mut db.root, "t").await, "1,2,3");
}

#[tokio::test]
async fn a_permissive_policy_for_a_group_grants_its_members_rows() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE g (id INT, region TEXT)",
        "INSERT INTO g VALUES (1, 'EU'), (2, 'US')",
        "CREATE ROLE grp",
        "CREATE ROLE carol LOGIN",
        "GRANT SELECT, INSERT ON g TO grp",
        "GRANT grp TO carol",
        "ALTER TABLE g ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY g_us ON g TO grp USING (region = 'US')",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut carol = session(&db, "carol").await;
    assert_eq!(ids(&mut carol, "g").await, "2");
    // The group's policy is also the check its members' new rows must pass.
    ok(&mut carol, "INSERT INTO g VALUES (3, 'US')").await;
    refused(&mut carol, "INSERT INTO g VALUES (4, 'EU')", "42501").await;
    ok(&mut carol, "SET ROLE grp").await;
    assert_eq!(ids(&mut carol, "g").await, "2,3");
}

#[tokio::test]
async fn policies_for_a_group_reach_members_of_its_members() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE t (id INT, region TEXT)",
        "INSERT INTO t VALUES (1, 'EU'), (2, 'US'), (3, 'APAC')",
        "CREATE ROLE grp",
        "CREATE ROLE sub",
        "CREATE ROLE eve LOGIN",
        "GRANT SELECT ON t TO grp",
        "GRANT grp TO sub",
        "GRANT sub TO eve",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY t_all_grp ON t TO grp USING (true)",
        "CREATE POLICY t_r_grp ON t AS RESTRICTIVE TO grp USING (region <> 'APAC')",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut eve = session(&db, "eve").await;
    assert_eq!(ids(&mut eve, "t").await, "1,2");
}

#[tokio::test]
async fn a_membership_change_reaches_the_next_statement_and_a_prepared_one() {
    let mut db = Db::new().await;
    regions(&mut db).await;
    ok(&mut db.root, "CREATE ROLE zed LOGIN").await;
    ok(&mut db.root, "GRANT SELECT ON t TO zed").await;
    let mut zed = session(&db, "zed").await;
    ok(&mut zed, "PREPARE q AS SELECT count(*) FROM t").await;
    for _ in 0..2 {
        assert_eq!(ids(&mut zed, "t").await, "1,2,3");
        assert_eq!(one(&mut zed, "EXECUTE q").await, "3");
    }
    ok(&mut db.root, "GRANT alice TO zed").await;
    for _ in 0..2 {
        assert_eq!(ids(&mut zed, "t").await, "1");
        assert_eq!(one(&mut zed, "EXECUTE q").await, "1");
    }
    ok(&mut db.root, "REVOKE alice FROM zed").await;
    assert_eq!(ids(&mut zed, "t").await, "1,2,3");
    assert_eq!(one(&mut zed, "EXECUTE q").await, "3");
    ok(&mut db.root, "GRANT alice TO zed").await;
    ok(&mut db.root, "ALTER ROLE zed NOINHERIT").await;
    assert_eq!(ids(&mut zed, "t").await, "1,2,3");
    ok(&mut db.root, "ALTER ROLE zed INHERIT").await;
    assert_eq!(ids(&mut zed, "t").await, "1");
}
