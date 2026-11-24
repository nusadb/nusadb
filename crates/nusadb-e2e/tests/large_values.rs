//! What one statement may hold in large values at once, over the wire. With the counting allocator
//! installed, as the server installs it, the values a routine's variables hold and the rows a
//! cursor reads back count against the statement that holds them, and a statement past its share is
//! refused with `53200`; the session goes on.
//!
//! The shares are process-wide, so this lives in its own test binary and runs its cases in one
//! test.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_sql::memory::{self, Counted};
use wire_session::{Db, ok, one, refused};

#[global_allocator]
static ALLOCATOR: Counted<std::alloc::System> = Counted(std::alloc::System);

#[tokio::test]
async fn routines_and_cursors_hold_their_share_of_large_values_at_most() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    // A statement, and every statement together, may hold 64 MiB of large values.
    nusadb_sql::set_max_value_bytes(40 << 20);
    memory::set_large_block_shares(64 << 20, 64 << 20);
    // A routine whose variables hold three values of 30 MB, and one holding one: a variable a
    // statement of the routine reads is copied into it, and the copy counts too.
    for (name, count) in [("held3", 3), ("held1", 1)] {
        let assignments = ["a", "b", "c"][..count]
            .iter()
            .map(|v| format!("{v} := repeat('{v}', 30000000); "))
            .collect::<Vec<_>>()
            .concat();
        let total: Vec<String> = ["a", "b", "c"][..count]
            .iter()
            .map(|v| format!("length({v})"))
            .collect();
        ok(
            root,
            &format!(
                "CREATE FUNCTION {name}() RETURNS INT LANGUAGE nusascript AS $$ BEGIN \
                 DECLARE a TEXT; DECLARE b TEXT; DECLARE c TEXT; {assignments}RETURN {}; END $$",
                total.join(" + ")
            ),
        )
        .await;
    }
    refused(root, "SELECT held3()", "53200").await;
    assert_eq!(memory::held_by_statements(), 0);
    assert_eq!(one(root, "SELECT held1()").await, "30000000");
    // A value a routine doubles until the next one would not fit beside it.
    ok(
        root,
        "CREATE FUNCTION doubled() RETURNS INT LANGUAGE nusascript AS $$ BEGIN DECLARE a TEXT \
         DEFAULT 'abcd'; FOR i IN 1 TO 30 LOOP a := a || a; END LOOP; RETURN length(a); END $$",
    )
    .await;
    let mut conn = db.root;
    match wire_session::run(&mut conn, "SELECT doubled()").await {
        Err(code) => assert!(code == "53200" || code == "54000", "{code}"),
        Ok(rows) => panic!("a doubling past the share was answered: {rows:?}"),
    }
    // A cursor's rows, which its query spills one at a time and FETCH reads back, are the fetching
    // statement's.
    let dir = std::env::temp_dir().join(format!("nusadb-large-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    nusadb_sql::set_spill_config(Some(nusadb_sql::SpillConfig {
        dir: dir.clone(),
        threshold_bytes: 1 << 20,
    }));
    ok(&mut conn, "BEGIN").await;
    ok(
        &mut conn,
        "DECLARE cur CURSOR FOR SELECT repeat(v.c, 30000000) FROM (VALUES ('a'), ('b'), ('c')) \
         v(c)",
    )
    .await;
    refused(&mut conn, "FETCH ALL FROM cur", "53200").await;
    ok(&mut conn, "ROLLBACK").await;
    nusadb_sql::set_spill_config(None);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(memory::held_by_statements(), 0);
    // The session goes on.
    assert_eq!(one(&mut conn, "SELECT 1").await, "1");
    memory::set_large_block_shares(0, 0);
    nusadb_sql::set_max_value_bytes(0);
}
