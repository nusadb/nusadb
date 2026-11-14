//! A materialized view is refreshed on behalf of its owner and from the tables it was created over.
//! `CURRENT_USER` and the row-level security of a table it reads are the owner's, whoever runs the
//! statement; a table of the same name created later elsewhere, or made again after the original
//! was dropped, is never read in its place.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, refused};

/// The first column of every row `sql` returns, joined with `,` in the order returned.
async fn list(conn: &mut Conn, sql: &str) -> String {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",")
}

/// A refresh reads the tables the view's body named when it was created: not a table of the same
/// name created later in a schema earlier on the creator's `search_path`, and not one made again
/// under the name after the original was dropped.
#[tokio::test]
async fn a_refresh_reads_the_tables_the_view_was_created_over() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA early").await;
    ok(root, "GRANT USAGE, CREATE ON SCHEMA early TO alice").await;
    ok(root, "GRANT USAGE ON SCHEMA early TO owner").await;
    ok(root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(root, "CREATE TABLE acct (n TEXT)").await;
    ok(root, "INSERT INTO acct VALUES ('real')").await;
    ok(root, "GRANT SELECT ON acct TO owner").await;

    let owner = &mut db.owner;
    ok(owner, "SET search_path = early, public").await;
    ok(owner, "CREATE MATERIALIZED VIEW m AS SELECT n FROM acct").await;
    ok(
        owner,
        "CREATE MATERIALIZED VIEW mi WITH (incremental = true) AS SELECT n FROM acct",
    )
    .await;
    ok(owner, "RESET search_path").await;

    let alice = &mut db.alice;
    ok(alice, "CREATE TABLE early.acct (n TEXT)").await;
    ok(alice, "INSERT INTO early.acct VALUES ('other')").await;
    ok(alice, "GRANT SELECT ON early.acct TO owner").await;

    for view in ["m", "mi"] {
        ok(&mut db.owner, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(
            list(&mut db.owner, &format!("SELECT n FROM {view}")).await,
            "real"
        );
        ok(&mut db.root, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(
            list(&mut db.owner, &format!("SELECT n FROM {view}")).await,
            "real"
        );
    }

    // Dropped and made again under its name, the table is another table.
    let root = &mut db.root;
    ok(root, "DROP TABLE acct").await;
    ok(root, "CREATE TABLE acct (n TEXT)").await;
    ok(root, "INSERT INTO acct VALUES ('new')").await;
    ok(root, "GRANT SELECT ON acct TO owner").await;
    for view in ["m", "mi"] {
        refused(
            &mut db.owner,
            &format!("REFRESH MATERIALIZED VIEW {view}"),
            "42P01",
        )
        .await;
        assert_eq!(
            list(&mut db.owner, &format!("SELECT n FROM {view}")).await,
            "real"
        );
    }
    // Created again, a view reads the table there is now.
    ok(&mut db.owner, "DROP MATERIALIZED VIEW m").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW m AS SELECT n FROM acct",
    )
    .await;
    ok(&mut db.owner, "REFRESH MATERIALIZED VIEW m").await;
    assert_eq!(list(&mut db.owner, "SELECT n FROM m").await, "new");
}

/// Dropping a table a view reads is not held up, for a materialized view as for a plain one.
#[tokio::test]
async fn dropping_a_table_a_view_reads_is_not_held_up() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (x INT)").await;
    ok(root, "CREATE VIEW v AS SELECT x FROM t").await;
    ok(root, "CREATE MATERIALIZED VIEW m AS SELECT x FROM t").await;
    ok(root, "DROP TABLE t").await;
    refused(root, "SELECT * FROM v", "42P01").await;
    ok(root, "SELECT * FROM m").await;
}

/// A refresh runs on behalf of the view's owner: `CURRENT_USER` is the owner, and so are the
/// policies of a table the body reads, whoever refreshes.
#[tokio::test]
async fn a_refresh_acts_as_the_views_owner() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(root, "CREATE TABLE docs (who TEXT, body TEXT)").await;
    ok(
        root,
        "INSERT INTO docs VALUES ('owner', 'o1'), ('alice', 'a1'), ('nusadb-root', 'r1'), \
         ('public', 'p1')",
    )
    .await;
    ok(root, "GRANT SELECT ON docs TO owner").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW me AS SELECT current_user AS u, session_user AS s",
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON me TO PUBLIC").await;
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW me").await;
    assert_eq!(list(&mut db.alice, "SELECT u FROM me").await, "owner");
    assert_eq!(list(&mut db.alice, "SELECT s FROM me").await, "nusadb-root");

    let root = &mut db.root;
    ok(root, "ALTER TABLE docs ENABLE ROW LEVEL SECURITY").await;
    ok(
        root,
        "CREATE POLICY mine ON docs USING (who = current_user)",
    )
    .await;
    ok(root, "CREATE POLICY shared ON docs USING (who = 'public')").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
    )
    .await;
    assert_eq!(
        list(&mut db.owner, "SELECT body FROM mv ORDER BY body").await,
        "o1,p1"
    );
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW mv").await;
    assert_eq!(
        list(&mut db.owner, "SELECT body FROM mv ORDER BY body").await,
        "o1,p1"
    );
    // The view's rows are what its owner reads, whoever reads the view.
    ok(&mut db.owner, "GRANT SELECT ON mv TO alice").await;
    assert_eq!(
        list(&mut db.alice, "SELECT body FROM mv ORDER BY body").await,
        "o1,p1"
    );
}
