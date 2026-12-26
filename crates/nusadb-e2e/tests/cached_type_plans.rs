//! A session's cached plan of a read that names a type by name alone is never served once another
//! session has dropped that type and made one of the name again with another definition, or of
//! another kind: the read sees the type as it now is.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic/indexing over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ROOT, ok, one, open, run};

/// Run `sql` twice in `reader`, so the second run can be served from its plan cache, and return
/// the single value both runs gave.
async fn twice(reader: &mut wire_session::Conn, sql: &str) -> String {
    let first = one(reader, sql).await;
    assert_eq!(
        one(reader, sql).await,
        first,
        "`{sql}` changed between runs"
    );
    first
}

#[tokio::test]
async fn an_enum_made_again_in_another_session_is_read_as_it_now_is() {
    let mut db = Db::new().await;
    let mut reader = open(&db.engine, ROOT).await;
    for sql in [
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE TYPE lvl AS ENUM ('low', 'high')",
    ] {
        ok(&mut db.root, sql).await;
    }
    let read = "SELECT count(*) FROM t WHERE 'high'::lvl < 'low'::lvl";
    assert_eq!(twice(&mut reader, read).await, "0");
    // The same labels in the other order.
    for sql in ["DROP TYPE lvl", "CREATE TYPE lvl AS ENUM ('high', 'low')"] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(twice(&mut reader, read).await, "1");
    // Other labels: the read's labels are no longer the type's.
    for sql in ["DROP TYPE lvl", "CREATE TYPE lvl AS ENUM ('x', 'y')"] {
        ok(&mut db.root, sql).await;
    }
    assert!(
        run(&mut reader, read).await.is_err(),
        "a label the type no longer has is refused"
    );
    // A domain of the name: no longer an enum at all.
    for sql in [
        "DROP TYPE lvl",
        "CREATE DOMAIN lvl AS INT CHECK (VALUE > 0)",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert!(
        run(&mut reader, read).await.is_err(),
        "a domain is not read as the enum it replaced"
    );
    // The enum again, as first made.
    for sql in ["DROP DOMAIN lvl", "CREATE TYPE lvl AS ENUM ('low', 'high')"] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(twice(&mut reader, read).await, "0");
}

#[tokio::test]
async fn a_composite_made_again_in_another_session_is_read_as_it_now_is() {
    let mut db = Db::new().await;
    let mut reader = open(&db.engine, ROOT).await;
    for sql in [
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE TYPE pair AS (a INT, b INT)",
    ] {
        ok(&mut db.root, sql).await;
    }
    let read = "SELECT (ROW(1, 2)::pair).a FROM t";
    assert_eq!(twice(&mut reader, read).await, "1");
    // The same fields in the other order.
    for sql in ["DROP TYPE pair", "CREATE TYPE pair AS (b INT, a INT)"] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(twice(&mut reader, read).await, "2");
    // Other fields: the read's field is no longer the type's.
    for sql in ["DROP TYPE pair", "CREATE TYPE pair AS (x INT, y INT)"] {
        ok(&mut db.root, sql).await;
    }
    assert!(
        run(&mut reader, read).await.is_err(),
        "a field the type no longer has is refused"
    );
}
