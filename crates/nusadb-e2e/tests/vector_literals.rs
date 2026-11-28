//! A vector literal without a declared dimension takes the dimension it spells, and the distance
//! functions take a quoted literal argument as the distance operators do. A literal of another
//! dimension than the vector it meets, an empty one or a malformed one is refused with a message
//! that says why.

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

async fn setup(root: &mut Conn) {
    ok(root, "CREATE TABLE items (id INT, emb VECTOR(4))").await;
    ok(
        root,
        "INSERT INTO items VALUES (1, '[1,0,0,0]'), (2, '[0,1,0,0]')",
    )
    .await;
}

/// The rows of `sql` as `a,b|c,d`, or the SQLSTATE it is refused with.
async fn answer(conn: &mut Conn, sql: &str, extended: bool) -> String {
    match run_as(conn, sql, extended).await {
        Ok(rows) => rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| v.as_deref().unwrap_or("NULL"))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("|"),
        Err(code) => format!("ERR {code}"),
    }
}

/// The code and message `sql` is refused with.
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
async fn a_vector_cast_without_a_dimension_takes_the_literals() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for (sql, want) in [
            ("SELECT vector_dims('[1,2,3]'::vector)", "3"),
            (
                "SELECT cosine_distance(emb, '[1,0,0,0]'::vector) FROM items ORDER BY id",
                "0|1",
            ),
            (
                "SELECT id FROM items ORDER BY emb <-> '[0,1,0,0]'::vector LIMIT 1",
                "2",
            ),
            ("SELECT id FROM items WHERE emb = '[0,1,0,0]'::vector", "2"),
            ("INSERT INTO items VALUES (3, '[0,0,1,0]'::vector)", ""),
            ("SELECT count(*) FROM items", "3"),
            ("SELECT '[1,2,3]'::vector", "[1,2,3]"),
            ("SELECT '[]'::vector", "[]"),
        ] {
            assert_eq!(
                answer(root, sql, extended).await,
                want,
                "`{sql}` (extended: {extended})"
            );
        }
    }
}

#[tokio::test]
async fn the_distance_functions_take_a_quoted_literal() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for (sql, want) in [
            (
                "SELECT cosine_distance(emb, '[1,0,0,0]') FROM items ORDER BY id",
                "0|1",
            ),
            (
                "SELECT cosine_distance('[1,0,0,0]', emb) FROM items ORDER BY id",
                "0|1",
            ),
            (
                "SELECT l2_distance(emb, '[1,0,0,0]') FROM items ORDER BY id",
                "0|1.4142135623730951",
            ),
            (
                "SELECT inner_product(emb, '[1,0,0,0]') FROM items ORDER BY id",
                "1|0",
            ),
            (
                "SELECT l1_distance(emb, '[1,0,0,0]') FROM items ORDER BY id",
                "0|2",
            ),
            // The same answers as the operators give the literal.
            (
                "SELECT emb <=> '[1,0,0,0]', emb <-> '[1,0,0,0]', emb <+> '[1,0,0,0]' FROM items \
                 ORDER BY id",
                "0,0,0|1,1.4142135623730951,2",
            ),
            ("SELECT cosine_distance('[1,0]', '[0,1]')", "1"),
            ("SELECT l2_distance('[3,0]', '[0,4]'::vector)", "5"),
            ("SELECT vector_norm('[3,4]')", "5"),
            ("SELECT vector_dims('[1,2]')", "2"),
            (
                "SELECT cosine_distance(emb, NULL) FROM items ORDER BY id",
                "NULL|NULL",
            ),
            ("SELECT vector_dims(NULL)", "NULL"),
        ] {
            assert_eq!(
                answer(root, sql, extended).await,
                want,
                "`{sql}` (extended: {extended})"
            );
        }
    }
}

#[tokio::test]
async fn a_literal_that_does_not_fit_is_refused_saying_why() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, code, says) in [
        (
            "SELECT cosine_distance(emb, '[1,0,0]') FROM items",
            "22P02",
            "expected 4 dimensions, not 3",
        ),
        (
            "SELECT emb <=> '[1,0,0]' FROM items",
            "22P02",
            "expected 4 dimensions, not 3",
        ),
        (
            "SELECT cosine_distance(emb, '[]') FROM items",
            "22P02",
            "expected 4 dimensions, not 0",
        ),
        (
            "INSERT INTO items VALUES (9, '[1,2,3]')",
            "22P02",
            "expected 4 dimensions, not 3",
        ),
        (
            "SELECT '[1,2]'::vector(3)",
            "22P02",
            "expected 3 dimensions, not 2",
        ),
        (
            "SELECT cosine_distance(emb, '[1,a,0,0]') FROM items",
            "22P02",
            "invalid input syntax for type vector: \"[1,a,0,0]\"",
        ),
        (
            "SELECT '[1,a]'::vector",
            "22P02",
            "invalid input syntax for type vector: \"[1,a]\"",
        ),
        (
            "SELECT cosine_distance(emb, 'abc') FROM items",
            "22P02",
            "invalid input syntax for type vector: \"abc\"",
        ),
        // A literal of a dimension that differs from the vector it meets, in a cast.
        (
            "SELECT cosine_distance(emb, '[1,0,0]'::vector) FROM items",
            "42804",
            "Vector(4)",
        ),
        (
            "INSERT INTO items VALUES (9, '[1,2,3]'::vector)",
            "42804",
            "Vector(3)",
        ),
        (
            "SELECT cosine_distance('[1,0]', '[0,1,0]')",
            "42804",
            "Vector(3)",
        ),
        (
            "SELECT cosine_distance(NULL, NULL)",
            "42P18",
            "cosine_distance",
        ),
    ] {
        let (got, message) = refusal(root, sql).await;
        assert_eq!(got, code, "`{sql}`: {message}");
        assert!(message.contains(says), "`{sql}` said {message:?}");
    }
}
