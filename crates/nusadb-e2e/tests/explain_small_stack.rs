//! `EXPLAIN` of a plan as deep as a statement may make, on the smallest statement stack the server
//! accepts (`--statement-stack-size 2097152`): a FROM list or a join chain of thousands of
//! relations, directly and through a view, as text, `VERBOSE`, `FORMAT JSON` and `ANALYZE`. Each is
//! answered or refused with `54001`, over both protocols, and the session goes on.
//!
//! The server runs in the test's own process, so a statement that ran its thread out of stack
//! would end the test run. The statement stack is process-wide, so these cases live in a test
//! binary of their own.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, run_as};

/// `count(*)` over `n` one-row derived tables in one FROM list.
fn from_list(n: usize) -> String {
    let items: Vec<String> = (0..n).map(|i| format!("(SELECT 1) t{i}")).collect();
    format!("SELECT count(*) FROM {}", items.join(", "))
}

/// `count(*)` over a chain of `n` inner joins of `tt` with itself.
fn join_chain(n: usize) -> String {
    let joins: Vec<String> = (1..n)
        .map(|i| format!("JOIN tt t{i} ON t{i}.a = t{}.a", i - 1))
        .collect();
    format!("SELECT count(*) FROM tt t0 {}", joins.join(" "))
}

#[tokio::test]
async fn explain_of_a_deep_plan_is_answered_or_refused_on_a_small_stack() {
    nusadb_sql::stack::set_statement_stack_size(nusadb_sql::stack::MIN_STATEMENT_STACK_SIZE);
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE tt (a INT)").await;
    ok(root, &format!("CREATE VIEW wide AS {}", from_list(2000))).await;
    let mut statements = Vec::new();
    for body in [
        from_list(2000),
        from_list(4000),
        join_chain(2000),
        join_chain(4000),
        "SELECT * FROM wide".to_owned(),
    ] {
        for explain in [
            "EXPLAIN",
            "EXPLAIN VERBOSE",
            "EXPLAIN (FORMAT JSON)",
            "EXPLAIN ANALYZE",
        ] {
            statements.push(format!("{explain} {body}"));
        }
    }
    let mut answered = 0;
    for sql in &statements {
        let head: String = sql.chars().take(60).collect();
        for extended in [false, true] {
            match run_as(root, sql, extended).await {
                Ok(rows) => {
                    assert!(!rows.is_empty(), "{head}");
                    answered += 1;
                },
                Err(code) => assert_eq!(code, "54001", "{head} (extended: {extended})"),
            }
            assert_eq!(one(root, "SELECT 1").await, "1");
        }
    }
    // The plan of a 2000-relation FROM list is shown on a 2 MiB stack, not only refused.
    assert!(answered > 0, "every EXPLAIN was refused");
}
