//! The owner of a table administers its row-level security and is not subject to its policies,
//! unless the table is `FORCE ROW LEVEL SECURITY`. Ownership counts through a role whose
//! privileges the session inherits. A superuser is never subject to the policies, and a role that
//! does not own the table can neither change its row-level security nor escape its policies.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused, run_as, session};

/// The ids of `t` the session reads, over the simple or the extended protocol.
async fn ids_as(conn: &mut Conn, extended: bool) -> String {
    let sql = "SELECT coalesce(string_agg(CAST(id AS TEXT), ',' ORDER BY id), '') FROM t";
    let rows = run_as(conn, sql, extended)
        .await
        .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"));
    rows[0][0].clone().unwrap()
}

async fn ids(conn: &mut Conn) -> String {
    ids_as(conn, false).await
}

/// `owner` makes `t` (rows 1 to 3, tagged with who may read them) and grants `alice` all of it;
/// `mem` inherits `owner`, `noinh` is a member that does not inherit.
async fn setup(db: &mut Db) -> (Conn, Conn) {
    for sql in [
        "CREATE ROLE mem LOGIN",
        "CREATE ROLE noinh LOGIN NOINHERIT",
        "GRANT owner TO mem",
        "GRANT owner TO noinh",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, who TEXT)",
        "INSERT INTO t VALUES (1, 'alice'), (2, 'bob'), (3, 'owner')",
        "GRANT ALL ON t TO alice",
        "GRANT SELECT ON t TO noinh",
    ] {
        ok(&mut db.owner, sql).await;
    }
    (session(db, "mem").await, session(db, "noinh").await)
}

#[tokio::test]
async fn the_owner_enables_row_level_security_and_writes_policies_on_its_own_table() {
    let mut db = Db::new().await;
    let (mut mem, _noinh) = setup(&mut db).await;
    ok(&mut db.owner, "ALTER TABLE t ENABLE ROW LEVEL SECURITY").await;
    ok(
        &mut db.owner,
        "CREATE POLICY own ON t USING (who = current_user)",
    )
    .await;
    ok(
        &mut db.owner,
        "ALTER POLICY own ON t USING (who = current_user)",
    )
    .await;
    ok(&mut db.owner, "ALTER POLICY own ON t RENAME TO mine").await;
    // A member of the owning role holds the owner's rights.
    ok(
        &mut mem,
        "CREATE POLICY extra ON t AS RESTRICTIVE USING (id > 0)",
    )
    .await;
    ok(&mut mem, "DROP POLICY extra ON t").await;
    assert_eq!(ids(&mut db.alice).await, "1");
    // A role that does not own the table changes none of it.
    for sql in [
        "ALTER TABLE t DISABLE ROW LEVEL SECURITY",
        "ALTER TABLE t NO FORCE ROW LEVEL SECURITY",
        "CREATE POLICY all_rows ON t USING (true)",
        "ALTER POLICY mine ON t USING (true)",
        "ALTER POLICY mine ON t RENAME TO gone",
        "DROP POLICY mine ON t",
    ] {
        refused(&mut db.alice, sql, "42501").await;
    }
    assert_eq!(ids(&mut db.alice).await, "1");
    ok(&mut db.owner, "DROP POLICY mine ON t").await;
    ok(&mut db.owner, "ALTER TABLE t DISABLE ROW LEVEL SECURITY").await;
    assert_eq!(ids(&mut db.alice).await, "1,2,3");
}

#[tokio::test]
async fn the_owner_reads_and_writes_past_the_policies_until_the_table_is_forced() {
    let mut db = Db::new().await;
    let (mut mem, mut noinh) = setup(&mut db).await;
    for sql in [
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON t USING (who = current_user)",
    ] {
        ok(&mut db.root, sql).await;
    }
    for extended in [false, true] {
        assert_eq!(ids_as(&mut db.owner, extended).await, "1,2,3");
        assert_eq!(ids_as(&mut mem, extended).await, "1,2,3");
        assert_eq!(ids_as(&mut noinh, extended).await, "");
        assert_eq!(ids_as(&mut db.alice, extended).await, "1");
        assert_eq!(ids_as(&mut db.root, extended).await, "1,2,3");
    }
    // The owner writes rows its policies would refuse, and joins its table freely.
    ok(&mut db.owner, "UPDATE t SET who = who || '!' WHERE id = 2").await;
    ok(&mut db.owner, "INSERT INTO t VALUES (4, 'nobody')").await;
    assert_eq!(
        one(
            &mut db.owner,
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.id"
        )
        .await,
        "4"
    );
    // A non-owner who sets a role it is not a member of gains nothing.
    refused(&mut db.alice, "SET ROLE owner", "42501").await;

    ok(&mut db.owner, "ALTER TABLE t FORCE ROW LEVEL SECURITY").await;
    for extended in [false, true] {
        assert_eq!(ids_as(&mut db.owner, extended).await, "3");
        assert_eq!(ids_as(&mut mem, extended).await, "");
        assert_eq!(ids_as(&mut db.alice, extended).await, "1");
        assert_eq!(ids_as(&mut db.root, extended).await, "1,2,3,4");
    }
    // Forced, the owner's writes pass the policies' checks like anyone's.
    refused(&mut db.owner, "INSERT INTO t VALUES (5, 'alice')", "42501").await;
    assert!(
        ok(
            &mut db.owner,
            "UPDATE t SET who = 'owner' WHERE id = 1 RETURNING id"
        )
        .await
        .is_empty()
    );
    ok(&mut db.owner, "ALTER TABLE t NO FORCE ROW LEVEL SECURITY").await;
    assert_eq!(ids(&mut db.owner).await, "1,2,3,4");
}

#[tokio::test]
async fn force_is_kept_listed_moved_by_rename_and_dropped_with_the_table() {
    const FORCED: &str = "SELECT coalesce(string_agg(schema || '.' || \"table\", ',' ORDER BY \"table\"), '') \
                          FROM nusadb_rls_force";
    let mut db = Db::new().await;
    let (_mem, _noinh) = setup(&mut db).await;
    // Set while row-level security is off, it takes effect once it is on.
    ok(&mut db.owner, "ALTER TABLE t FORCE ROW LEVEL SECURITY").await;
    assert_eq!(one(&mut db.root, FORCED).await, "public.t");
    assert_eq!(ids(&mut db.owner).await, "1,2,3");
    ok(&mut db.owner, "ALTER TABLE t ENABLE ROW LEVEL SECURITY").await;
    assert_eq!(ids(&mut db.owner).await, "");
    ok(&mut db.owner, "ALTER TABLE t FORCE ROW LEVEL SECURITY").await;
    assert_eq!(one(&mut db.root, FORCED).await, "public.t");
    ok(&mut db.owner, "ALTER TABLE t RENAME TO u").await;
    assert_eq!(one(&mut db.root, FORCED).await, "public.u");
    assert_eq!(
        one(&mut db.owner, "SELECT count(*) FROM u").await,
        "0",
        "the renamed table stays forced"
    );
    ok(&mut db.owner, "DROP TABLE u").await;
    assert_eq!(one(&mut db.root, FORCED).await, "");
    // A new table of the name starts unforced.
    ok(&mut db.owner, "CREATE TABLE u (id INT, who TEXT)").await;
    ok(&mut db.owner, "INSERT INTO u VALUES (1, 'x')").await;
    ok(&mut db.owner, "ALTER TABLE u ENABLE ROW LEVEL SECURITY").await;
    assert_eq!(one(&mut db.owner, "SELECT count(*) FROM u").await, "1");
}

#[tokio::test]
async fn a_cached_plan_follows_force_and_ownership_changes() {
    let mut db = Db::new().await;
    let (_mem, _noinh) = setup(&mut db).await;
    for sql in [
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON t USING (who = current_user)",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for extended in [false, true] {
        assert_eq!(ids_as(&mut db.owner, extended).await, "1,2,3");
    }
    ok(&mut db.owner, "ALTER TABLE t FORCE ROW LEVEL SECURITY").await;
    for extended in [false, true] {
        assert_eq!(ids_as(&mut db.owner, extended).await, "3");
    }
    ok(&mut db.owner, "ALTER TABLE t NO FORCE ROW LEVEL SECURITY").await;
    ok(&mut db.root, "ALTER TABLE t OWNER TO alice").await;
    ok(&mut db.root, "GRANT SELECT ON t TO owner").await;
    for extended in [false, true] {
        assert_eq!(ids_as(&mut db.owner, extended).await, "3");
        assert_eq!(ids_as(&mut db.alice, extended).await, "1,2,3");
    }
}
