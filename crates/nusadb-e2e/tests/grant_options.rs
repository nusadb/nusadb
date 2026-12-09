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
            "owner:true",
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

/// Sessions for `names`, roles the caller created.
async fn sessions<const N: usize>(db: &Db, names: [&str; N]) -> [wire_session::Conn; N] {
    let mut conns = Vec::with_capacity(N);
    for name in names {
        conns.push(open(&db.engine, name).await);
    }
    conns
        .try_into()
        .unwrap_or_else(|_| panic!("one session per name"))
}

/// A cascade that reaches a grant made to the object's owner removes that grant and stops there:
/// the owner's own grants rest on ownership, not on the grant it received. It does so whether the
/// revoke takes the privilege or only its option, and when the owner is the role named.
#[tokio::test]
async fn a_cascade_stops_at_the_owner() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE erin LOGIN",
        "CREATE ROLE x LOGIN",
        "CREATE ROLE team",
        "GRANT team TO erin",
    ] {
        ok(&mut db.root, sql).await;
    }
    let [mut dave, mut erin, mut x] = sessions(&db, ["dave", "erin", "x"]).await;
    for t in ["t1", "t2", "t3", "t4"] {
        ok(&mut db.owner, &format!("CREATE TABLE {t} (a INT)")).await;
        ok(
            &mut db.owner,
            &format!("GRANT SELECT ON {t} TO dave WITH GRANT OPTION"),
        )
        .await;
        ok(&mut dave, &format!("GRANT SELECT ON {t} TO owner")).await;
        ok(&mut db.owner, &format!("GRANT SELECT ON {t} TO team")).await;
    }
    ok(&mut db.owner, "REVOKE SELECT ON t1 FROM dave CASCADE").await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON t2 FROM dave CASCADE",
    )
    .await;
    ok(&mut dave, "REVOKE SELECT ON t3 FROM owner CASCADE").await;
    ok(&mut db.root, "REVOKE SELECT ON t4 FROM dave CASCADE").await;
    for t in ["t1", "t2", "t3", "t4"] {
        ok(&mut erin, &format!("SELECT * FROM {t}")).await;
        ok(&mut db.owner, &format!("SELECT * FROM {t}")).await;
        assert_eq!(
            one(
                &mut db.root,
                &format!(
                    "SELECT count(*) FROM nusadb_privileges \
                     WHERE grantee = 'owner' AND object = 'public.{t}'"
                )
            )
            .await,
            "0",
            "{t}"
        );
    }
    refused(&mut dave, "SELECT * FROM t1", "42501").await;
    ok(&mut dave, "SELECT * FROM t2").await;
    ok(&mut dave, "SELECT * FROM t3").await;

    // The grant to the owner is a dependent of its grantor's option, so `RESTRICT` refuses; the
    // grant the owner then made with its own rights stays after `CASCADE`.
    ok(&mut db.owner, "CREATE TABLE t5 (a INT)").await;
    ok(
        &mut db.owner,
        "GRANT SELECT ON t5 TO dave WITH GRANT OPTION",
    )
    .await;
    ok(&mut dave, "GRANT SELECT ON t5 TO owner WITH GRANT OPTION").await;
    ok(&mut db.owner, "GRANT SELECT ON t5 TO x").await;
    refused(&mut db.owner, "REVOKE SELECT ON t5 FROM dave", "2BP01").await;
    ok(&mut db.owner, "REVOKE SELECT ON t5 FROM dave CASCADE").await;
    ok(&mut x, "SELECT * FROM t5").await;
    refused(&mut dave, "SELECT * FROM t5", "42501").await;
}

/// A role whose grant is revoked keeps the grants it made when it still holds the option some other
/// way: through a role it inherits (directly or further up), as a member of the owner, or as a
/// superuser. Nothing then depends on the revoked grant, so `RESTRICT` does not refuse. A role it
/// belongs to without inheriting, or a superuser role it belongs to, is no such source.
#[tokio::test]
async fn a_cascade_stops_at_a_role_that_still_holds_the_option() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE ann LOGIN",
        "CREATE ROLE ned LOGIN NOINHERIT",
        "CREATE ROLE max LOGIN",
        "CREATE ROLE sam LOGIN",
        "CREATE ROLE zoe LOGIN",
        "CREATE ROLE xia LOGIN",
        "CREATE ROLE r1",
        "CREATE ROLE r2",
        "CREATE ROLE sr SUPERUSER",
        "GRANT r1 TO ann",
        "GRANT r2 TO r1",
        "GRANT r1 TO ned",
    ] {
        ok(&mut db.root, sql).await;
    }
    let [mut ann, mut ned, mut max, mut sam, mut zoe, mut xia] =
        sessions(&db, ["ann", "ned", "max", "sam", "zoe", "xia"]).await;
    for t in ["v1", "v2", "v3", "v4", "v5", "v6", "v7"] {
        ok(&mut db.owner, &format!("CREATE TABLE {t} (a INT)")).await;
    }
    // Through a role the grantee inherits, and through a role of that role.
    for (t, role) in [("v1", "r1"), ("v2", "r2"), ("v3", "r1")] {
        ok(
            &mut db.owner,
            &format!("GRANT SELECT ON {t} TO ann WITH GRANT OPTION"),
        )
        .await;
        ok(
            &mut db.owner,
            &format!("GRANT SELECT ON {t} TO {role} WITH GRANT OPTION"),
        )
        .await;
        ok(&mut ann, &format!("GRANT SELECT ON {t} TO xia")).await;
    }
    ok(&mut db.owner, "REVOKE SELECT ON v1 FROM ann").await;
    ok(&mut db.owner, "REVOKE SELECT ON v2 FROM ann CASCADE").await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON v3 FROM ann",
    )
    .await;
    for t in ["v1", "v2", "v3"] {
        ok(&mut xia, &format!("SELECT * FROM {t}")).await;
        ok(&mut ann, &format!("SELECT * FROM {t}")).await;
    }

    // Through a role the grantee does not inherit: no source.
    ok(&mut db.owner, "GRANT SELECT ON v4 TO ned WITH GRANT OPTION").await;
    ok(&mut db.owner, "GRANT SELECT ON v4 TO r1 WITH GRANT OPTION").await;
    ok(&mut ned, "GRANT SELECT ON v4 TO xia").await;
    refused(&mut db.owner, "REVOKE SELECT ON v4 FROM ned", "2BP01").await;
    ok(&mut db.owner, "REVOKE SELECT ON v4 FROM ned CASCADE").await;
    refused(&mut xia, "SELECT * FROM v4", "42501").await;

    // A grantor that has since become a member of the owner, or a superuser.
    ok(&mut db.owner, "GRANT SELECT ON v5 TO max WITH GRANT OPTION").await;
    ok(&mut max, "GRANT SELECT ON v5 TO xia").await;
    ok(&mut db.root, "GRANT owner TO max").await;
    ok(&mut db.owner, "GRANT SELECT ON v6 TO sam WITH GRANT OPTION").await;
    ok(&mut sam, "GRANT SELECT ON v6 TO xia").await;
    ok(&mut db.root, "ALTER ROLE sam SUPERUSER").await;
    ok(&mut db.owner, "REVOKE SELECT ON v5 FROM max").await;
    ok(&mut db.owner, "REVOKE SELECT ON v6 FROM sam").await;
    ok(&mut xia, "SELECT * FROM v5").await;
    ok(&mut xia, "SELECT * FROM v6").await;

    // A grantor that has since joined a superuser role is not a superuser itself.
    ok(&mut db.owner, "GRANT SELECT ON v7 TO zoe WITH GRANT OPTION").await;
    ok(&mut zoe, "GRANT SELECT ON v7 TO xia").await;
    ok(&mut db.root, "GRANT sr TO zoe").await;
    refused(&mut db.owner, "REVOKE SELECT ON v7 FROM zoe", "2BP01").await;
    ok(&mut db.owner, "REVOKE SELECT ON v7 FROM zoe CASCADE").await;
    refused(&mut xia, "SELECT * FROM v7", "42501").await;
}

/// A chain of grants that runs back to the owner ends there: taking the option from the role that
/// granted to the owner removes the owner's grant and nothing the owner granted.
#[tokio::test]
async fn a_chain_back_to_the_owner_ends_at_the_owner() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE a LOGIN",
        "CREATE ROLE b LOGIN",
        "CREATE ROLE x LOGIN",
    ] {
        ok(&mut db.root, sql).await;
    }
    let [mut a, mut b, mut x] = sessions(&db, ["a", "b", "x"]).await;
    ok(&mut db.owner, "CREATE TABLE w (a INT)").await;
    ok(&mut db.owner, "GRANT SELECT ON w TO a WITH GRANT OPTION").await;
    ok(&mut a, "GRANT SELECT ON w TO b WITH GRANT OPTION").await;
    ok(&mut b, "GRANT SELECT ON w TO owner WITH GRANT OPTION").await;
    ok(&mut db.owner, "GRANT SELECT ON w TO x").await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON w FROM b CASCADE",
    )
    .await;
    for conn in [&mut a, &mut b, &mut x] {
        ok(conn, "SELECT * FROM w").await;
    }
    refused(&mut b, "GRANT SELECT ON w TO x", "42501").await;
    ok(&mut a, "GRANT SELECT ON w TO x").await;
}

/// Two roles that passed a grant option back and forth are each recorded as the other's grantor.
/// Taking the option from one of them removes what the other holds through it, and the cascade
/// reaches each role once: the first keeps its privilege, without the option.
#[tokio::test]
async fn a_cascade_reaches_each_role_of_a_cycle_once() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE a LOGIN",
        "CREATE ROLE b LOGIN",
        "CREATE ROLE x LOGIN",
    ] {
        ok(&mut db.root, sql).await;
    }
    let [mut a, mut b, mut x] = sessions(&db, ["a", "b", "x"]).await;
    ok(&mut db.owner, "CREATE TABLE c (a INT)").await;
    ok(&mut db.owner, "GRANT SELECT ON c TO a WITH GRANT OPTION").await;
    ok(&mut a, "GRANT SELECT ON c TO b WITH GRANT OPTION").await;
    ok(&mut b, "GRANT SELECT ON c TO a WITH GRANT OPTION").await;
    ok(&mut b, "GRANT SELECT ON c TO x").await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON c FROM a CASCADE",
    )
    .await;
    ok(&mut a, "SELECT * FROM c").await;
    refused(&mut a, "GRANT SELECT ON c TO x", "42501").await;
    refused(&mut b, "SELECT * FROM c", "42501").await;
    refused(&mut x, "SELECT * FROM c", "42501").await;
}

/// A role that gave its grant option to a role it belongs to, directly or through another role,
/// does not keep the option through that role once its own grant is revoked: the option it gave
/// rests on the one taken away. The loop goes as a whole, with what was granted from it, and
/// `RESTRICT` refuses since something depends on the grant.
#[tokio::test]
async fn an_option_that_comes_back_through_a_role_does_not_hold_it() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE a LOGIN",
        "CREATE ROLE b LOGIN",
        "CREATE ROLE x LOGIN",
        "CREATE ROLE r",
        "GRANT r TO a",
    ] {
        ok(&mut db.root, sql).await;
    }
    let [mut a, mut b, mut x] = sessions(&db, ["a", "b", "x"]).await;
    for t in ["c1", "c2", "c3"] {
        ok(&mut db.owner, &format!("CREATE TABLE {t} (a INT)")).await;
        ok(
            &mut db.owner,
            &format!("GRANT SELECT ON {t} TO a WITH GRANT OPTION"),
        )
        .await;
    }
    // a gives the option to r, which it belongs to.
    for t in ["c1", "c3"] {
        ok(
            &mut a,
            &format!("GRANT SELECT ON {t} TO r WITH GRANT OPTION"),
        )
        .await;
        ok(&mut a, &format!("GRANT SELECT ON {t} TO x")).await;
    }
    // a gives it to b, and b to r.
    ok(&mut a, "GRANT SELECT ON c2 TO b WITH GRANT OPTION").await;
    ok(&mut b, "GRANT SELECT ON c2 TO r WITH GRANT OPTION").await;
    ok(&mut a, "GRANT SELECT ON c2 TO x").await;
    for t in ["c1", "c2"] {
        refused(
            &mut db.owner,
            &format!("REVOKE SELECT ON {t} FROM a"),
            "2BP01",
        )
        .await;
        ok(&mut x, &format!("SELECT * FROM {t}")).await;
        ok(
            &mut db.owner,
            &format!("REVOKE SELECT ON {t} FROM a CASCADE"),
        )
        .await;
        for conn in [&mut a, &mut b, &mut x] {
            refused(conn, &format!("SELECT * FROM {t}"), "42501").await;
        }
        assert_eq!(
            one(
                &mut db.root,
                &format!("SELECT count(*) FROM nusadb_privileges WHERE object = 'public.{t}'")
            )
            .await,
            "0",
            "{t}"
        );
    }
    // Taking only the option: a keeps the privilege, r and x lose what came from a.
    refused(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON c3 FROM a",
        "2BP01",
    )
    .await;
    ok(
        &mut db.owner,
        "REVOKE GRANT OPTION FOR SELECT ON c3 FROM a CASCADE",
    )
    .await;
    ok(&mut a, "SELECT * FROM c3").await;
    refused(&mut a, "GRANT SELECT ON c3 TO b", "42501").await;
    refused(&mut x, "SELECT * FROM c3", "42501").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT grantee FROM nusadb_privileges WHERE object = 'public.c3'"
        )
        .await,
        "a"
    );
}
