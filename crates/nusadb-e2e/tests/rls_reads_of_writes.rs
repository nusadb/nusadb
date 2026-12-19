//! An `UPDATE` or `DELETE` that reads its target (a `WHERE`, a `RETURNING`, or a `SET` value
//! reading a column) reads rows, so the SELECT policies apply to the rows it may match, besides its
//! own command's policies: it neither returns, matches nor changes a row the role cannot read, and
//! an `UPDATE` that reads may not write a row back out of the role's sight. An `UPDATE` that reads
//! nothing needs only the UPDATE policies.
//!
//! An `INSERT` reads too when it returns rows or names a conflict target: each row it proposes must
//! be one the role may read, and an `ON CONFLICT DO UPDATE` refuses an existing row the role may
//! not read or update, and a new version it may not read. A `SELECT ... FOR UPDATE` locks only rows
//! the UPDATE policies let the role change.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, refused, session};

/// The first column of each row `sql` returns, joined by commas.
async fn col(conn: &mut Conn, sql: &str) -> String {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",")
}

/// Table `d` with row 1 owned by `a` and row 2 by `b`, a SELECT policy that shows `grantee` the
/// rows of `a`, and UPDATE and DELETE policies that let it change every row.
async fn table(db: &mut Db, grantee: &str) {
    for sql in [
        "CREATE TABLE d (id INT PRIMARY KEY, owner TEXT, secret TEXT)".to_owned(),
        "INSERT INTO d VALUES (1, 'a', 'mine'), (2, 'b', 'not yours')".to_owned(),
        format!("GRANT SELECT, UPDATE, DELETE ON d TO {grantee}"),
        "ALTER TABLE d ENABLE ROW LEVEL SECURITY".to_owned(),
        format!("CREATE POLICY ps ON d FOR SELECT TO {grantee} USING (owner = 'a')"),
        format!("CREATE POLICY pu ON d FOR UPDATE TO {grantee} USING (true)"),
        format!("CREATE POLICY pd ON d FOR DELETE TO {grantee} USING (true)"),
    ] {
        ok(&mut db.root, &sql).await;
    }
}

/// What a role under [`table`]'s policies may do to `d`.
async fn reads_of_writes(conn: &mut Conn, root: &mut Conn) {
    assert_eq!(col(conn, "SELECT id FROM d ORDER BY id").await, "1");
    // RETURNING reads the rows it returns: only the visible one.
    ok(conn, "BEGIN").await;
    assert_eq!(
        col(conn, "UPDATE d SET owner = owner RETURNING secret").await,
        "mine"
    );
    ok(conn, "ROLLBACK").await;
    ok(conn, "BEGIN").await;
    assert_eq!(col(conn, "DELETE FROM d RETURNING secret").await, "mine");
    ok(conn, "ROLLBACK").await;
    // A WHERE matches only rows the role can read, so it neither changes a hidden row nor counts it.
    assert_eq!(
        col(conn, "DELETE FROM d WHERE secret LIKE 'not%' RETURNING id").await,
        ""
    );
    assert_eq!(
        col(
            conn,
            "UPDATE d SET secret = 'x' WHERE secret = 'not yours' RETURNING id"
        )
        .await,
        ""
    );
    assert_eq!(
        col(root, "SELECT id || ':' || secret FROM d ORDER BY id").await,
        "1:mine,2:not yours"
    );
    // A SET that reads a column reads the row too.
    assert_eq!(
        col(conn, "UPDATE d SET secret = secret RETURNING id").await,
        "1"
    );
    // A write that reads may not move a row out of the role's sight.
    refused(conn, "UPDATE d SET owner = 'b' WHERE id = 1", "42501").await;
    // A write that reads nothing needs only its own command's policies.
    ok(conn, "UPDATE d SET secret = 'z'").await;
    assert_eq!(
        col(root, "SELECT id || ':' || secret FROM d ORDER BY id").await,
        "1:z,2:z"
    );
}

#[tokio::test]
async fn select_policies_govern_the_rows_a_write_reads() {
    let mut db = Db::new().await;
    table(&mut db, "alice").await;
    let Db { alice, root, .. } = &mut db;
    reads_of_writes(alice, root).await;
}

#[tokio::test]
async fn select_policies_govern_the_rows_a_members_write_reads() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE grp").await;
    ok(&mut db.root, "CREATE ROLE mallory LOGIN").await;
    ok(&mut db.root, "GRANT grp TO mallory").await;
    table(&mut db, "grp").await;
    let mut mallory = session(&db, "mallory").await;
    reads_of_writes(&mut mallory, &mut db.root).await;
}

/// Table `u` with rows 1 and 3 owned by `a` and row 2 by `b`, a SELECT policy that shows `grantee`
/// the rows of `a`, an UPDATE policy that lets it change every row but 3, and an INSERT policy that
/// lets it insert anything.
async fn upsert_table(db: &mut Db, grantee: &str) {
    for sql in [
        "CREATE TABLE u (id INT PRIMARY KEY, owner TEXT, secret TEXT)".to_owned(),
        "INSERT INTO u VALUES (1, 'a', 'mine'), (2, 'b', 'not yours'), (3, 'a', 'kept')".to_owned(),
        format!("GRANT SELECT, INSERT, UPDATE ON u TO {grantee}"),
        "ALTER TABLE u ENABLE ROW LEVEL SECURITY".to_owned(),
        format!("CREATE POLICY ps ON u FOR SELECT TO {grantee} USING (owner = 'a')"),
        format!("CREATE POLICY pu ON u FOR UPDATE TO {grantee} USING (id <> 3)"),
        format!("CREATE POLICY pi ON u FOR INSERT TO {grantee} WITH CHECK (true)"),
    ] {
        ok(&mut db.root, &sql).await;
    }
}

/// What a role under [`upsert_table`]'s policies may do to `u` through INSERT and row locks.
async fn reads_of_inserts(conn: &mut Conn, root: &mut Conn) {
    // An upsert reads the existing row: a hidden one is refused, with or without RETURNING, and
    // left as it was.
    refused(
        conn,
        "INSERT INTO u VALUES (2, 'a', 'x') ON CONFLICT (id) DO UPDATE SET owner = 'a' \
         RETURNING secret",
        "42501",
    )
    .await;
    refused(
        conn,
        "INSERT INTO u VALUES (2, 'a', 'x') ON CONFLICT (id) DO UPDATE SET owner = 'a'",
        "42501",
    )
    .await;
    // A visible row is updated, but not out of the role's sight.
    assert_eq!(
        col(
            conn,
            "INSERT INTO u VALUES (1, 'a', 'x') ON CONFLICT (id) DO UPDATE SET secret = 'n' \
             RETURNING secret"
        )
        .await,
        "n"
    );
    refused(
        conn,
        "INSERT INTO u VALUES (1, 'a', 'x') ON CONFLICT (id) DO UPDATE SET owner = 'b'",
        "42501",
    )
    .await;
    // A row the role may read but not update is refused, not skipped.
    refused(
        conn,
        "INSERT INTO u VALUES (3, 'a', 'x') ON CONFLICT (id) DO UPDATE SET secret = 'n'",
        "42501",
    )
    .await;
    // A proposed row the role could not read back is refused when the statement reads.
    refused(
        conn,
        "INSERT INTO u VALUES (5, 'b', 'x') RETURNING id",
        "42501",
    )
    .await;
    refused(
        conn,
        "INSERT INTO u VALUES (5, 'b', 'x') ON CONFLICT (id) DO NOTHING",
        "42501",
    )
    .await;
    // Without a RETURNING or a conflict target the insert reads nothing.
    ok(
        conn,
        "INSERT INTO u VALUES (5, 'b', 'x') ON CONFLICT DO NOTHING",
    )
    .await;
    ok(conn, "INSERT INTO u VALUES (6, 'b', 'x')").await;
    assert_eq!(
        col(
            root,
            "SELECT id || ':' || owner || ':' || secret FROM u ORDER BY id"
        )
        .await,
        "1:a:n,2:b:not yours,3:a:kept,5:b:x,6:b:x"
    );
    // A row lock is a claim to change the row: it takes only rows the UPDATE policies grant.
    assert_eq!(col(conn, "SELECT id FROM u ORDER BY id").await, "1,3");
    ok(conn, "BEGIN").await;
    assert_eq!(
        col(conn, "SELECT id FROM u ORDER BY id FOR UPDATE").await,
        "1"
    );
    assert_eq!(
        col(conn, "SELECT id FROM u ORDER BY id FOR SHARE").await,
        "1"
    );
    ok(conn, "ROLLBACK").await;
}

#[tokio::test]
async fn select_policies_govern_the_rows_an_insert_reads() {
    let mut db = Db::new().await;
    upsert_table(&mut db, "alice").await;
    let Db { alice, root, .. } = &mut db;
    reads_of_inserts(alice, root).await;
}

#[tokio::test]
async fn select_policies_govern_the_rows_a_members_insert_reads() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE ROLE grp").await;
    ok(&mut db.root, "CREATE ROLE mallory LOGIN").await;
    ok(&mut db.root, "GRANT grp TO mallory").await;
    upsert_table(&mut db, "grp").await;
    let mut mallory = session(&db, "mallory").await;
    reads_of_inserts(&mut mallory, &mut db.root).await;
}

#[tokio::test]
async fn inherited_rows_lock_only_under_the_update_policies() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE par (id INT PRIMARY KEY, owner TEXT)",
        "CREATE TABLE kid (extra INT) INHERITS (par)",
        "INSERT INTO par VALUES (1, 'a'), (2, 'b')",
        "INSERT INTO kid VALUES (3, 'a', 0), (4, 'b', 0)",
        "GRANT SELECT, UPDATE ON par TO alice",
        "ALTER TABLE par ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY s ON par FOR SELECT USING (owner = 'a')",
        "CREATE POLICY u ON par FOR UPDATE USING (id <> 3)",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    // The parent's policies cover the child's rows: the SELECT policy shows rows 1 and 3, and a
    // lock takes only those the UPDATE policy lets the role change as well.
    assert_eq!(col(alice, "SELECT id FROM par ORDER BY id").await, "1,3");
    ok(alice, "BEGIN").await;
    assert_eq!(
        col(alice, "SELECT id FROM par ORDER BY id FOR UPDATE").await,
        "1"
    );
    assert_eq!(
        col(alice, "SELECT id FROM par ORDER BY id FOR SHARE").await,
        "1"
    );
    ok(alice, "ROLLBACK").await;
}
