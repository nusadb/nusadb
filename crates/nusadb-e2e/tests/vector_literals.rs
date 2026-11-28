//! A vector literal without a declared dimension takes the dimension it spells, and the distance
//! functions take a quoted literal argument as the distance operators do. A literal of another
//! dimension than the vector it meets, an empty one or a malformed one is refused with a message
//! that says why. A vector whose dimension only its value tells is checked when it runs, also by
//! the nearest-neighbour search, with or without an index.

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
            "a vector must have at least 1 dimension",
        ),
        // No vector has zero dimensions, so `'[]'` meets none.
        (
            "SELECT '[]'::vector",
            "22P02",
            "a vector must have at least 1 dimension",
        ),
        (
            "SELECT id FROM items ORDER BY emb <-> '[]'::vector LIMIT 1",
            "22P02",
            "a vector must have at least 1 dimension",
        ),
        (
            "SELECT vector_dims('[]')",
            "22P02",
            "a vector must have at least 1 dimension",
        ),
        (
            "SELECT emb <-> '[]' FROM items",
            "22P02",
            "a vector must have at least 1 dimension",
        ),
        // The literal is read as the statement is analyzed, so it is refused where no row is read
        // and where nothing runs.
        (
            "SELECT '[]'::vector FROM items WHERE false",
            "22P02",
            "a vector must have at least 1 dimension",
        ),
        (
            "EXPLAIN SELECT id FROM items ORDER BY emb <-> '[]'::vector LIMIT 1",
            "22P02",
            "a vector must have at least 1 dimension",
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

/// `items` with 300 rows of `VECTOR(4)`: row `i` holds `[i, i % 7, i % 3, 1]`, so the two nearest
/// to `[300,0,0,1]` by L2 distance are 297 and 298.
async fn setup_many(root: &mut Conn) {
    ok(
        root,
        "CREATE TABLE items (id INT PRIMARY KEY, emb VECTOR(4))",
    )
    .await;
    ok(
        root,
        "INSERT INTO items SELECT i, ('[' || i || ',' || (i % 7) || ',' || (i % 3) || ',1]') \
         FROM generate_series(1, 300) AS i",
    )
    .await;
}

/// The nearest-neighbour searches over `items`, by each distance operator, of a query vector given
/// as `query`: a plain one and one under a filter.
fn searches(query: &str) -> Vec<String> {
    ["<->", "<=>", "<#>", "<+>"]
        .iter()
        .flat_map(|op| {
            [
                format!("SELECT id FROM items ORDER BY emb {op} {query} LIMIT 2"),
                format!("SELECT id FROM items WHERE id > 10 ORDER BY emb {op} {query} LIMIT 2"),
            ]
        })
        .collect()
}

/// A query vector whose dimension only its value tells (a cast of a text value) is checked by the
/// nearest-neighbour search when it runs: one of another dimension than the column's is refused with
/// `22023`, as the distance it stands for is, by an exact search and by every index, and one of the
/// column's dimension is answered as the literal of it is.
#[tokio::test]
async fn the_nearest_neighbour_search_checks_a_vector_known_when_it_runs() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup_many(root).await;
        for indexed in [false, true] {
            if indexed {
                for (name, class) in [
                    ("items_l2", "vector_l2_ops"),
                    ("items_cos", "vector_cosine_ops"),
                    ("items_ip", "vector_ip_ops"),
                    ("items_l1", "vector_l1_ops"),
                ] {
                    ok(
                        root,
                        &format!("CREATE INDEX {name} ON items USING hnsw (emb {class})"),
                    )
                    .await;
                }
            }
            for (query, code) in [
                ("('[1,1' || ',1]')::vector", "22023"),
                ("('[300,0' || ',0,1,999999]')::vector", "22023"),
                ("('[1' || ']')::vector", "22023"),
                ("('[' || ']')::vector", "22P02"),
            ] {
                for sql in searches(query) {
                    let plan = ok(root, &format!("EXPLAIN {sql}")).await;
                    assert!(
                        format!("{plan:?}").contains("VectorKnn"),
                        "`{sql}` is not a nearest-neighbour search: {plan:?}"
                    );
                    assert_eq!(
                        answer(root, &sql, extended).await,
                        format!("ERR {code}"),
                        "`{sql}` (indexed: {indexed}, extended: {extended})"
                    );
                }
            }
            // The query vector is checked against the column before any row is: a search that
            // compares no row, as no row passes its filter, refuses it too.
            for op in ["<->", "<=>", "<#>", "<+>"] {
                let sql = format!(
                    "SELECT id FROM items WHERE id < 0 ORDER BY emb {op} ('[1,1' || ',1]')::vector \
                     LIMIT 2"
                );
                assert_eq!(
                    answer(root, &sql, extended).await,
                    "ERR 22023",
                    "`{sql}` (indexed: {indexed}, extended: {extended})"
                );
            }
            // The column's dimension, known only when it runs, answers as the literal does.
            let known = searches("('[300,0' || ',0,1]')::vector");
            let literal = searches("'[300,0,0,1]'::vector");
            for (sql, same) in known.iter().zip(&literal) {
                let got = answer(root, sql, extended).await;
                assert!(!got.starts_with("ERR"), "`{sql}`: {got}");
                assert_eq!(got, answer(root, same, extended).await, "`{sql}`");
            }
            assert_eq!(
                answer(
                    root,
                    "SELECT id FROM items ORDER BY emb <-> ('[300,0' || ',0,1]')::vector LIMIT 2",
                    extended
                )
                .await,
                "297|298"
            );
        }
    }
}

/// The distances, a function form and an assignment of a vector known only when it runs: of the
/// column's dimension they answer, of another they are refused.
#[tokio::test]
async fn a_vector_known_when_it_runs_meets_a_column_of_its_dimension() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, want) in [
        (
            "SELECT l2_distance(emb, ('[1,0' || ',0,0]')::vector) FROM items ORDER BY id",
            "0|1.4142135623730951",
        ),
        (
            "SELECT emb <-> ('[1,0' || ',0,0]')::vector FROM items ORDER BY id",
            "0|1.4142135623730951",
        ),
        (
            "SELECT id FROM items ORDER BY l2_distance(emb, ('[0,1' || ',0,0]')::vector) LIMIT 1",
            "2",
        ),
        (
            "INSERT INTO items VALUES (3, ('[0,0' || ',1,0]')::vector)",
            "",
        ),
        ("SELECT emb FROM items WHERE id = 3", "[0,0,1,0]"),
        (
            "SELECT l2_distance(emb, ('[1,0' || ',0]')::vector) FROM items",
            "ERR 22023",
        ),
        (
            "SELECT emb <=> ('[1,0' || ',0]')::vector FROM items",
            "ERR 22023",
        ),
        (
            "INSERT INTO items VALUES (4, ('[0,0' || ',1]')::vector)",
            "ERR 22P02",
        ),
    ] {
        assert_eq!(answer(root, sql, false).await, want, "`{sql}`");
    }
}
