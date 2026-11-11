//! Grants an earlier release recorded under the member who made them.
//!
//! A grant made through a role's grant option is recorded as given by that role. Earlier releases
//! recorded the member who made it instead. Revoking the role's option must still reach such a
//! grant: `CASCADE` removes it and `RESTRICT` refuses, as for a grant recorded under the role. A
//! grant whose grantor holds an option of its own is not touched.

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
use wire_session::{DENIED, Db, ok, open, refused};

/// Write a `SELECT` grant on `public.<table>` to `grantee`, recorded as given by `grantor`, the way
/// an earlier release wrote it.
fn legacy_grant(db: &Db, table: &str, grantee: &str, grantor: &str, grantable: bool) {
    legacy_grant_to(
        db,
        table,
        Grantee::Role(grantee.to_owned()),
        grantor,
        grantable,
    );
}

/// [`legacy_grant`] to any grantee, `PUBLIC` included: an earlier release let `PUBLIC` hold a
/// grant option.
fn legacy_grant_to(db: &Db, table: &str, grantee: Grantee, grantor: &str, grantable: bool) {
    let txn = db.engine.begin(IsolationLevel::default()).unwrap();
    nusadb_sql::rbac::insert_grant(
        &*db.engine,
        txn,
        &GrantRecord {
            grantee,
            kind: ObjectKind::Table,
            object: format!("public.{table}"),
            privilege: Privilege::Select,
            grantor: grantor.to_owned(),
            grantable,
        },
    )
    .unwrap();
    db.engine.commit(txn).unwrap();
}

#[tokio::test]
async fn revoking_a_roles_option_reaches_grants_recorded_under_its_member() {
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
    for table in ["gt", "gv", "gw"] {
        ok(&mut db.owner, &format!("CREATE TABLE {table} (a INT)")).await;
        ok(
            &mut db.owner,
            &format!("GRANT SELECT ON {table} TO team WITH GRANT OPTION"),
        )
        .await;
    }
    // erin passed SELECT on through team's option; the row names erin.
    legacy_grant(&db, "gt", "dave", "erin", false);
    // On gv dave got the option too and passed it on to alice.
    legacy_grant(&db, "gv", "dave", "erin", true);
    ok(&mut dave, "GRANT SELECT ON gv TO alice").await;
    // On gw erin holds an option of her own, so her grant does not hang on team's.
    ok(
        &mut db.owner,
        "GRANT SELECT ON gw TO erin WITH GRANT OPTION",
    )
    .await;
    legacy_grant(&db, "gw", "dave", "erin", false);

    ok(&mut dave, "SELECT * FROM gt").await;
    refused(&mut db.owner, "REVOKE SELECT ON gt FROM team", "2BP01").await;
    ok(&mut dave, "SELECT * FROM gt").await;
    ok(&mut db.owner, "REVOKE SELECT ON gt FROM team CASCADE").await;
    refused(&mut dave, "SELECT * FROM gt", DENIED).await;
    refused(&mut erin, "SELECT * FROM gt", DENIED).await;

    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON gv FROM team CASCADE",
    )
    .await;
    refused(&mut dave, "SELECT * FROM gv", DENIED).await;
    refused(&mut db.alice, "SELECT * FROM gv", DENIED).await;
    ok(&mut erin, "SELECT * FROM gv").await;

    ok(&mut db.owner, "REVOKE SELECT ON gw FROM team").await;
    ok(&mut dave, "SELECT * FROM gw").await;
    ok(&mut erin, "SELECT * FROM gw").await;
}

/// A grant recorded under the object's owner, or under a member of a role the revoke does not
/// name, is not a dependent of that role's option.
#[tokio::test]
async fn grants_of_the_owner_and_of_non_members_are_not_dependents() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE erin LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE team",
        "CREATE ROLE other",
        "GRANT other TO erin",
        "GRANT team TO owner",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut dave = open(&db.engine, "dave").await;
    ok(&mut db.owner, "CREATE TABLE g (a INT)").await;
    ok(&mut db.owner, "GRANT SELECT ON g TO team WITH GRANT OPTION").await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON g TO other WITH GRANT OPTION",
    )
    .await;
    // The owner belongs to team, but its right to grant comes with ownership.
    ok(&mut db.owner, "GRANT SELECT ON g TO alice").await;
    // erin is a member of other, not of team.
    legacy_grant(&db, "g", "dave", "erin", false);
    ok(&mut db.owner, "REVOKE SELECT ON g FROM team").await;
    ok(&mut db.alice, "SELECT * FROM g").await;
    ok(&mut dave, "SELECT * FROM g").await;

    // erin joins a role holding the privilege without its option: a grant of hers cannot hang on
    // an option that role never had.
    ok(&mut db.root, "CREATE ROLE plain").await;
    ok(&mut db.root, "GRANT plain TO erin").await;
    ok(&mut db.owner, "GRANT SELECT ON g TO plain").await;
    ok(&mut db.owner, "REVOKE SELECT ON g FROM plain").await;
    ok(&mut dave, "SELECT * FROM g").await;
}

/// A superuser that belongs to the role could grant without the role's option, so its grant is
/// not a dependent of that option: revoking the option from the role leaves it in place.
#[tokio::test]
async fn a_grant_of_a_superuser_member_is_not_a_dependent() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE sam SUPERUSER LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE team",
        "GRANT team TO sam",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut dave = open(&db.engine, "dave").await;
    ok(&mut db.owner, "CREATE TABLE gs (a INT)").await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON gs TO team WITH GRANT OPTION",
    )
    .await;
    legacy_grant(&db, "gs", "dave", "sam", false);
    ok(&mut db.owner, "REVOKE SELECT ON gs FROM team").await;
    ok(&mut dave, "SELECT * FROM gs").await;
}

/// Every role belongs to `PUBLIC`, so a grant an earlier release recorded under a role holding no
/// option of its own may have been made through an option `PUBLIC` held: revoking from `PUBLIC`
/// then needs `CASCADE`, which removes it.
#[tokio::test]
async fn a_grant_made_through_the_option_of_public_is_a_dependent() {
    let mut db = Db::new().await;
    for sql in ["CREATE ROLE gus LOGIN", "CREATE ROLE dave LOGIN"] {
        ok(&mut db.root, sql).await;
    }
    let mut dave = open(&db.engine, "dave").await;
    ok(&mut db.owner, "CREATE TABLE gp (a INT)").await;
    legacy_grant_to(&db, "gp", Grantee::Public, "owner", true);
    legacy_grant(&db, "gp", "dave", "gus", false);
    refused(&mut db.owner, "REVOKE SELECT ON gp FROM PUBLIC", "2BP01").await;
    ok(&mut dave, "SELECT * FROM gp").await;
    ok(&mut db.owner, "REVOKE SELECT ON gp FROM PUBLIC CASCADE").await;
    refused(&mut dave, "SELECT * FROM gp", DENIED).await;
}

/// An earlier release recorded a grant the bootstrap superuser made on another role's table under
/// the superuser. A superuser always holds the grant option, so naming it in a revoke leaves that
/// grant in place, with or without `CASCADE`.
#[tokio::test]
async fn a_grant_recorded_under_the_bootstrap_superuser_stays() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE dave LOGIN").await;
    let mut dave = open(&db.engine, "dave").await;
    ok(&mut db.owner, "CREATE TABLE gs (a INT)").await;
    legacy_grant(&db, "gs", "dave", "nusadb-root", false);
    ok(&mut db.owner, "REVOKE SELECT ON gs FROM \"nusadb-root\"").await;
    ok(
        &mut db.owner,
        "REVOKE SELECT ON gs FROM \"nusadb-root\" CASCADE",
    )
    .await;
    ok(&mut dave, "SELECT * FROM gs").await;
}

/// An earlier release let `PUBLIC` hold a grant option, and every role may grant through it. A role
/// whose own option is revoked still holds that one, so the grants it made stay.
#[tokio::test]
async fn an_option_held_by_public_keeps_a_grantors_grants() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE dave LOGIN").await;
    ok(&mut db.root, "CREATE ROLE xia LOGIN").await;
    let mut dave = open(&db.engine, "dave").await;
    let mut xia = open(&db.engine, "xia").await;
    ok(&mut db.owner, "CREATE TABLE gq (a INT)").await;
    legacy_grant_to(&db, "gq", Grantee::Public, "owner", true);
    ok(
        &mut db.owner,
        "GRANT SELECT ON gq TO dave WITH GRANT OPTION",
    )
    .await;
    ok(&mut dave, "GRANT SELECT ON gq TO xia").await;
    ok(&mut db.owner, "REVOKE SELECT ON gq FROM dave").await;
    ok(&mut db.owner, "REVOKE SELECT ON gq FROM dave CASCADE").await;
    assert_eq!(
        wire_session::one(
            &mut db.root,
            "SELECT grantor FROM nusadb_privileges WHERE grantee = 'xia'"
        )
        .await,
        "dave"
    );
    ok(&mut xia, "SELECT * FROM gq").await;
    // Taking the option from `PUBLIC` then reaches the grant (`PUBLIC` keeps the privilege).
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON gq FROM PUBLIC CASCADE",
    )
    .await;
    assert_eq!(
        wire_session::one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_privileges WHERE grantee = 'xia'"
        )
        .await,
        "0"
    );
}

/// An earlier release let a role holding a grant option pass the option on to `PUBLIC`. Every role
/// belongs to `PUBLIC`, the role that gave it included, but that option rests on the giver's own:
/// once the giver loses its option, the option of `PUBLIC` goes with it, and so does everything
/// granted through either. It makes no difference whether the giver is the role named in the revoke
/// or one it granted to, or in which order the grants were made.
#[tokio::test]
async fn a_public_option_given_by_a_grantee_goes_with_its_grant() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE a LOGIN",
        "CREATE ROLE b LOGIN",
        "CREATE ROLE x LOGIN",
        "CREATE ROLE y LOGIN",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut a = open(&db.engine, "a").await;
    let mut b = open(&db.engine, "b").await;
    let mut x = open(&db.engine, "x").await;
    let mut y = open(&db.engine, "y").await;
    for t in ["p1", "p2", "p3", "p4", "p5"] {
        ok(&mut db.owner, &format!("CREATE TABLE {t} (a INT)")).await;
        ok(
            &mut db.owner,
            &format!("GRANT SELECT ON {t} TO a WITH GRANT OPTION"),
        )
        .await;
    }
    // a passes the option on to b, then to PUBLIC; b grants x.
    ok(&mut a, "GRANT SELECT ON p1 TO b WITH GRANT OPTION").await;
    legacy_grant_to(&db, "p1", Grantee::Public, "a", true);
    ok(&mut b, "GRANT SELECT ON p1 TO x").await;
    // The same, PUBLIC first.
    legacy_grant_to(&db, "p2", Grantee::Public, "a", true);
    ok(&mut a, "GRANT SELECT ON p2 TO b WITH GRANT OPTION").await;
    ok(&mut b, "GRANT SELECT ON p2 TO x").await;
    // PUBLIC is all a passed the option on to.
    legacy_grant_to(&db, "p3", Grantee::Public, "a", true);
    // b, one step down from a, gave PUBLIC the option.
    ok(&mut a, "GRANT SELECT ON p4 TO b WITH GRANT OPTION").await;
    legacy_grant_to(&db, "p4", Grantee::Public, "b", true);
    ok(&mut b, "GRANT SELECT ON p4 TO x").await;
    for t in ["p1", "p2", "p3", "p4"] {
        ok(&mut y, &format!("SELECT * FROM {t}")).await;
        refused(
            &mut db.owner,
            &format!("REVOKE SELECT ON {t} FROM a"),
            "2BP01",
        )
        .await;
        ok(&mut y, &format!("SELECT * FROM {t}")).await;
        ok(
            &mut db.owner,
            &format!("REVOKE SELECT ON {t} FROM a CASCADE"),
        )
        .await;
        for conn in [&mut a, &mut b, &mut x, &mut y] {
            refused(conn, &format!("SELECT * FROM {t}"), DENIED).await;
        }
        assert_eq!(
            wire_session::one(
                &mut db.root,
                &format!("SELECT count(*) FROM nusadb_privileges WHERE object = 'public.{t}'")
            )
            .await,
            "0",
            "{t}"
        );
    }
    // Taking only the option from a leaves a its privilege and nothing it passed on.
    ok(&mut a, "GRANT SELECT ON p5 TO b WITH GRANT OPTION").await;
    legacy_grant_to(&db, "p5", Grantee::Public, "a", true);
    ok(&mut b, "GRANT SELECT ON p5 TO x").await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON p5 FROM a CASCADE",
    )
    .await;
    ok(&mut a, "SELECT * FROM p5").await;
    refused(&mut a, "GRANT SELECT ON p5 TO y", DENIED).await;
    for conn in [&mut b, &mut x, &mut y] {
        refused(conn, "SELECT * FROM p5", DENIED).await;
    }
}

/// A role's member reaches the role's grant option with `SET ROLE` even when it does not inherit
/// the role, so a grant an earlier release recorded under such a member may rest on that option
/// too: revoking the option with `CASCADE` removes it, and `RESTRICT` refuses.
#[tokio::test]
async fn a_grant_recorded_under_a_member_that_does_not_inherit_is_reached() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE ned LOGIN NOINHERIT",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE team",
        "GRANT team TO ned",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut dave = open(&db.engine, "dave").await;
    ok(&mut db.owner, "CREATE TABLE gn (a INT)").await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON gn TO team WITH GRANT OPTION",
    )
    .await;
    legacy_grant(&db, "gn", "dave", "ned", false);
    refused(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON gn FROM team",
        "2BP01",
    )
    .await;
    ok(&mut dave, "SELECT * FROM gn").await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON gn FROM team CASCADE",
    )
    .await;
    refused(&mut dave, "SELECT * FROM gn", DENIED).await;
}

/// A role can hold its grant option only through the revoked grantee, and a grant an earlier release
/// recorded under a member of that role rests on it too. The cascade takes the role's option with
/// the grantee's grant, and goes on to the grants recorded under the role's members, one level
/// below another as well.
#[tokio::test]
async fn a_grant_recorded_under_a_member_below_the_revoked_grantee_is_reached() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE ava LOGIN",
        "CREATE ROLE mia LOGIN",
        "CREATE ROLE xen LOGIN",
        "CREATE ROLE bo LOGIN",
        "CREATE ROLE crew",
        "CREATE ROLE deck",
        "GRANT crew TO mia",
        "GRANT deck TO bo",
    ] {
        ok(&mut db.root, sql).await;
    }
    let mut ava = open(&db.engine, "ava").await;
    let mut mia = open(&db.engine, "mia").await;
    let mut xen = open(&db.engine, "xen").await;
    let mut bo = open(&db.engine, "bo").await;
    for table in ["gm", "gd"] {
        ok(&mut db.owner, &format!("CREATE TABLE {table} (a INT)")).await;
        ok(
            &mut db.owner,
            &format!("GRANT SELECT ON {table} TO ava WITH GRANT OPTION"),
        )
        .await;
        ok(
            &mut ava,
            &format!("GRANT SELECT ON {table} TO crew WITH GRANT OPTION"),
        )
        .await;
    }
    // On gm mia passed SELECT on through crew's option; the rows name mia.
    legacy_grant(&db, "gm", "xen", "mia", false);
    legacy_grant(&db, "gm", "bo", "mia", true);
    // On gd mia gave deck the option, and bo used it through deck; the rows name mia and bo.
    legacy_grant(&db, "gd", "deck", "mia", true);
    legacy_grant(&db, "gd", "xen", "bo", false);
    for table in ["gm", "gd"] {
        for conn in [&mut mia, &mut xen, &mut bo] {
            ok(conn, &format!("SELECT * FROM {table}")).await;
        }
        refused(
            &mut db.owner,
            &format!("REVOKE SELECT ON {table} FROM ava"),
            "2BP01",
        )
        .await;
        ok(&mut xen, &format!("SELECT * FROM {table}")).await;
        ok(
            &mut db.owner,
            &format!("REVOKE SELECT ON {table} FROM ava CASCADE"),
        )
        .await;
        for conn in [&mut ava, &mut mia, &mut xen, &mut bo] {
            refused(conn, &format!("SELECT * FROM {table}"), DENIED).await;
        }
        let left = ok(
            &mut db.root,
            &format!(
                "SELECT grantee FROM nusadb_privileges WHERE object = 'public.{table}' AND \
                 grantee <> 'owner'"
            ),
        )
        .await;
        assert!(left.is_empty(), "{table}: {left:?}");
    }
}
