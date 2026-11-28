//! `VACUUM` names its tables as `ANALYZE` and `REINDEX` do (quoted, schema-qualified, of any case,
//! and as a list), with each of the option forms, and checks that each table it names exists. A
//! statement the engine does not run is refused with a message that names its kind.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_wire::{BackendMessage, FrontendMessage};
use wire_session::{Conn, Db, next, ok, run_as, send};

const NOT_FOUND: &str = "42P01";
const UNSUPPORTED: &str = "0A000";

async fn setup(root: &mut Conn) {
    ok(root, "CREATE TABLE orders (a INT, b INT)").await;
    ok(root, "CREATE TABLE \"MixedT\" (a INT)").await;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE app.o2 (a INT)").await;
    ok(root, "CREATE VIEW v AS SELECT a FROM orders").await;
    ok(root, "INSERT INTO orders VALUES (1, 2)").await;
    ok(root, "DELETE FROM orders").await;
}

#[tokio::test]
async fn vacuum_takes_quoted_qualified_and_listed_tables() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for sql in [
            "VACUUM",
            "VACUUM orders",
            "VACUUM public.orders",
            "VACUUM \"orders\"",
            "VACUUM \"MixedT\"",
            "VACUUM \"public\".\"orders\"",
            "VACUUM app.\"o2\"",
            "VACUUM orders, \"MixedT\", app.o2",
            "VACUUM FULL orders",
            "VACUUM FULL ANALYZE \"orders\"",
            "VACUUM ANALYZE \"orders\"",
            "VACUUM ANALYSE orders",
            "VACUUM (ANALYZE) \"orders\"",
            "VACUUM (FULL, ANALYZE) public.\"orders\", app.o2",
            "VACUUM (ANALYZE true, FULL off) orders",
            "VACUUM ANALYZE orders (a, b), \"MixedT\" (a)",
            "VACUUM v",
            "EXPLAIN VACUUM \"orders\"",
        ] {
            run_as(root, sql, extended)
                .await
                .unwrap_or_else(|code| panic!("`{sql}` (extended: {extended}) refused: {code}"));
        }
    }
}

#[tokio::test]
async fn vacuum_refuses_a_table_or_option_it_cannot_take() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for (sql, code) in [
            ("VACUUM nosuch", NOT_FOUND),
            ("VACUUM \"nosuch\"", NOT_FOUND),
            ("VACUUM app.nosuch", NOT_FOUND),
            ("VACUUM nosuch.orders", NOT_FOUND),
            ("VACUUM mixedt", NOT_FOUND),
            ("VACUUM orders, nosuch", NOT_FOUND),
            ("VACUUM ANALYZE orders (nosuch)", "42703"),
            ("VACUUM ANALYZE orders (a, a)", "42701"),
            ("VACUUM orders (a)", UNSUPPORTED),
            ("VACUUM VERBOSE orders", UNSUPPORTED),
            ("VACUUM (VERBOSE) orders", UNSUPPORTED),
            ("VACUUM (FREEZE) orders", UNSUPPORTED),
            ("VACUUM (FULL maybe) orders", "22023"),
            ("VACUUM orders,", "42601"),
        ] {
            assert_eq!(
                run_as(root, sql, extended).await.err().as_deref(),
                Some(code),
                "`{sql}` (extended: {extended})"
            );
        }
    }
}

/// The message of the error `sql` is refused with.
async fn refusal(conn: &mut Conn, sql: &str) -> (String, String) {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::Error { code, message } => refused = Some((code, message)),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.unwrap_or_else(|| panic!("`{sql}` was not refused"))
}

#[tokio::test]
async fn an_unsupported_statement_is_refused_by_its_kind() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for (sql, kind) in [
        ("DISCARD ALL", "DISCARD ALL"),
        ("CREATE COLLATION c1 (locale = 'C')", "CREATE COLLATION"),
        ("VACUUM (VERBOSE) t", "VACUUM option VERBOSE"),
    ] {
        let (code, message) = refusal(root, sql).await;
        assert_eq!(code, UNSUPPORTED, "`{sql}`");
        assert!(
            message.ends_with(kind),
            "`{sql}` was refused with {message:?}"
        );
        assert!(
            !message.contains("are supported"),
            "`{sql}` was refused with {message:?}"
        );
    }
}
