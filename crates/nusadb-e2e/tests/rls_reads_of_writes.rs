//! An `UPDATE` or `DELETE` that reads its target (a `WHERE`, a `RETURNING`, or a `SET` value
//! reading a column) reads rows, so the SELECT policies apply to the rows it may match, besides its
//! own command's policies: it neither returns, matches nor changes a row the role cannot read, and
//! an `UPDATE` that reads may not write a row back out of the role's sight. An `UPDATE` that reads
//! nothing needs only the UPDATE policies.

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
