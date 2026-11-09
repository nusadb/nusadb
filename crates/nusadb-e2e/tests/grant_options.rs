//! What a grant does to a grant option already held, and who may hold one.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, open, refused};

/// Granting a privilege again without `WITH GRANT OPTION` leaves the grantee's option in place,
/// whether the owner gave it or a member of the owner's role did. `REVOKE GRANT OPTION FOR` still
/// takes it away.
#[tokio::test]
async fn granting_again_without_the_option_keeps_it() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE ivy LOGIN",
        "GRANT owner TO ivy",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut carol = open(&db.engine, "carol").await;
    let mut ivy = open(&db.engine, "ivy").await;
    ok(&mut db.owner, "CREATE TABLE y1 (a INT)").await;
    ok(&mut db.owner, "CREATE TABLE y2 (a INT)").await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON y1 TO carol WITH GRANT OPTION",
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON y1 TO carol").await;
    ok(&mut ivy, "GRANT SELECT ON y2 TO carol WITH GRANT OPTION").await;
    ok(&mut db.owner, "GRANT SELECT ON y2 TO carol").await;
    for table in ["y1", "y2"] {
        assert_eq!(
            one(
                &mut db.root,
                &format!(
                    "SELECT grantor || ':' || grantable FROM nusadb_privileges \
                     WHERE grantee = 'carol' AND object = 'public.{table}'"
                )
            )
            .await,
            "owner:t",
            "{table}"
        );
        ok(&mut carol, &format!("GRANT SELECT ON {table} TO dave")).await;
    }
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON y1 FROM carol CASCADE",
    )
    .await;
    refused(&mut carol, "GRANT SELECT ON y1 TO ivy", "42501").await;
    ok(&mut carol, "SELECT * FROM y1").await;
}

/// A plain grant of a privilege the grantee holds without the option replaces that grant, so it is
/// recorded as given by the new grantor: revoking the earlier grantor's option no longer reaches it.
#[tokio::test]
async fn a_plain_grant_replaces_a_plain_one() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE erin LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE team",
        "GRANT team TO erin",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut erin = open(&db.engine, "erin").await;
    let mut dave = open(&db.engine, "dave").await;
    ok(&mut db.owner, "CREATE TABLE z (a INT)").await;
    ok(&mut db.owner, "GRANT SELECT ON z TO team WITH GRANT OPTION").await;
    ok(&mut erin, "GRANT SELECT ON z TO dave").await;
    ok(&mut db.owner, "GRANT SELECT ON z TO dave").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT grantor FROM nusadb_privileges WHERE grantee = 'dave'"
        )
        .await,
        "owner"
    );
    ok(&mut db.owner, "REVOKE SELECT ON z FROM team CASCADE").await;
    ok(&mut dave, "SELECT * FROM z").await;
}

/// `PUBLIC` is not a role a grant could be passed on from, so a grant option for it is refused.
#[tokio::test]
async fn a_grant_option_for_public_is_refused() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE t (a INT)").await;
    for sql in [
        "GRANT SELECT ON t TO PUBLIC WITH GRANT OPTION",
        "GRANT SELECT (a) ON t TO PUBLIC WITH GRANT OPTION",
        "GRANT SELECT ON t TO alice, PUBLIC WITH GRANT OPTION",
    ] {
        refused(&mut db.owner, sql, "0LP01").await;
    }
    // Nothing was granted, not even to the role named beside `PUBLIC`.
    refused(&mut db.alice, "SELECT * FROM t", "42501").await;
    ok(&mut db.owner, "GRANT SELECT ON t TO PUBLIC").await;
    ok(&mut db.alice, "SELECT * FROM t").await;
}
