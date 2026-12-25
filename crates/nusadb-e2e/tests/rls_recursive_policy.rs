//! A row-level security policy that reads the table it guards, directly, through a view or
//! through the policies of another table that read it back, is refused with `42P17` when a role
//! the policies apply to reads the table. The session and the server go on working.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused, run_as};

/// `t` and `u` under row-level security, both readable by `alice`.
async fn setup(db: &mut Db) {
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, who TEXT)",
        "INSERT INTO t VALUES (1, 'alice'), (2, 'bob')",
        "CREATE TABLE u (id INT PRIMARY KEY)",
        "INSERT INTO u VALUES (1)",
        "GRANT SELECT ON t, u TO alice",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE u ENABLE ROW LEVEL SECURITY",
    ] {
        ok(&mut db.root, sql).await;
    }
}

#[tokio::test]
async fn a_policy_that_reads_its_own_table_is_refused_with_42p17() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    ok(
        &mut db.root,
        "CREATE POLICY self_read ON t USING (id IN (SELECT id FROM t WHERE who = current_user))",
    )
    .await;
    for extended in [false, true] {
        assert_eq!(
            run_as(&mut db.alice, "SELECT id FROM t", extended).await,
            Err("42P17".to_owned())
        );
    }
    // The session goes on, and the superuser and the server are unaffected.
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM u").await, "0");
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM t").await, "2");
    ok(&mut db.root, "DROP POLICY self_read ON t").await;
    ok(
        &mut db.root,
        "CREATE POLICY mine ON t USING (who = current_user)",
    )
    .await;
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM t").await, "1");
}

#[tokio::test]
async fn a_cycle_through_a_view_or_another_tables_policy_is_refused_with_42p17() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE VIEW tv AS SELECT id FROM t",
        "GRANT SELECT ON tv TO alice",
        "CREATE POLICY via_view ON t USING (id IN (SELECT id FROM tv))",
    ] {
        ok(&mut db.root, sql).await;
    }
    // A view a superuser owns reads `t` without its policies, so there is no cycle.
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM t").await, "2");
    // Read with the reader's policies, the view expands `via_view` again.
    ok(&mut db.root, "ALTER VIEW tv SET (security_invoker = true)").await;
    refused(&mut db.alice, "SELECT id FROM t", "42P17").await;
    ok(&mut db.root, "DROP POLICY via_view ON t").await;
    for sql in [
        "CREATE POLICY t_reads_u ON t USING (id IN (SELECT id FROM u))",
        "CREATE POLICY u_reads_t ON u USING (id IN (SELECT id FROM t))",
    ] {
        ok(&mut db.root, sql).await;
    }
    refused(&mut db.alice, "SELECT id FROM t", "42P17").await;
    refused(&mut db.alice, "SELECT id FROM u", "42P17").await;
    // The owner is not subject to the policies, so nothing is expanded for it.
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM u").await, "1");
}

/// A routine body is analyzed only as it runs, row by row, so a cycle through one is not seen
/// before the query starts: it ends at the stack depth limit (`54001`), as in the reference, and
/// the session goes on.
#[tokio::test]
async fn a_cycle_through_a_function_ends_at_the_stack_depth_limit() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for sql in [
        "CREATE FUNCTION t_rows() RETURNS BIGINT LANGUAGE nusascript AS \
         $$ BEGIN RETURN (SELECT count(*) FROM t); END $$",
        "CREATE POLICY via_fn ON t USING (t_rows() >= 0)",
    ] {
        ok(&mut db.root, sql).await;
    }
    for extended in [false, true] {
        assert_eq!(
            run_as(&mut db.alice, "SELECT id FROM t", extended).await,
            Err("54001".to_owned())
        );
    }
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM u").await, "0");
}
