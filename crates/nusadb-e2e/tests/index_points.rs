//! `col IN (...)` and `col = a OR col = b` on an indexed column look each value up through the
//! index, also after equalities on the leading columns of a composite index and with the values
//! bound as parameters. The rows are the ones a full read returns.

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

/// The first column of every row `sql` returns.
async fn plan(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, &format!("EXPLAIN {sql}"))
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default())
        .collect()
}

/// `items` indexed on `k`, on `(k, v)` and on its key; `plain` holds the same rows with no index.
async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE items (id INT PRIMARY KEY, k INT, v INT, name TEXT, big BIGINT)",
        "INSERT INTO items SELECT g, g % 500, g % 7, 'n' || (g % 50), g FROM generate_series(1, 5000) g",
        "INSERT INTO items VALUES (5001, NULL, NULL, NULL, NULL)",
        "CREATE INDEX items_k ON items (k)",
        "CREATE INDEX items_k_v ON items (k, v)",
        "CREATE INDEX items_name ON items (name)",
        "CREATE INDEX items_big ON items (big)",
        "CREATE TABLE plain AS SELECT * FROM items",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_list_of_values_is_looked_up_through_the_index() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (filter, scan) in [
        ("k IN (5, 7)", "IndexScan: items using items_k (2 keys)"),
        (
            "k = ANY (ARRAY[5, 7])",
            "IndexScan: items using items_k (2 keys)",
        ),
        (
            "k = ANY ('{5,7,5}'::int[])",
            "IndexScan: items using items_k (2 keys)",
        ),
        (
            "k = 5 OR k = 7 OR 9 = k",
            "IndexScan: items using items_k (3 keys)",
        ),
        (
            "k IN (5, NULL, 5)",
            "IndexScan: items using items_k (1 keys)",
        ),
        (
            "k = 5 AND v IN (1, 2)",
            "IndexScan: items using items_k_v (2 keys)",
        ),
        (
            "k IN (5, 6) AND v IN (1, 2, 3)",
            "IndexScan: items using items_k_v (6 keys)",
        ),
        (
            "id IN (1, 2, 3)",
            "IndexScan: items using items_pkey (3 keys)",
        ),
        (
            "name IN ('n1', 'n2')",
            "IndexScan: items using items_name (2 keys)",
        ),
    ] {
        let lines = plan(root, &format!("SELECT * FROM items WHERE {filter}")).await;
        assert!(
            lines.iter().any(|l| l.trim_start().starts_with(scan)),
            "{filter}: {lines:?}"
        );
    }
    // Not a list of one column's values: read in full.
    for filter in [
        "k NOT IN (5, 7)",
        "k = 5 OR v = 1",
        "k IN (5, v)",
        "k <> ALL (ARRAY[5, 7])",
    ] {
        let lines = plan(root, &format!("SELECT * FROM items WHERE {filter}")).await;
        assert!(
            lines.iter().all(|l| !l.contains("keys)")),
            "{filter}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn the_lookups_return_what_a_full_read_returns() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let filters = [
        "k IN (5, 7)",
        "k IN (7, 5, 7, NULL)",
        "k = 5 OR k = 7 OR 9 = k",
        "k = ANY (ARRAY[5, 7, NULL])",
        "id = ANY (ARRAY[1, 2, 2])",
        "k = ANY ('{5,7}'::int[])",
        "k = ANY ('{}'::int[])",
        "name = ANY ('{n1,n2}'::text[]) AND v = 3",
        "k IN (5, 6) AND v IN (1, 2, 3)",
        "k = 5 AND v IN (0, 5)",
        "(k = 5 OR k = 6) AND v = 5 AND id > 100",
        "id IN (1, 2, 3, 99999)",
        "name IN ('n1', 'n2') AND v = 3",
        "big IN (1, 2, 4999)",
        "k IN (1.0, 2)",
        "k IN (NULL)",
    ];
    for filter in filters {
        let sql = |table: &str| format!("SELECT id FROM {table} WHERE {filter} ORDER BY id");
        for extended in [false, true] {
            let indexed = run_as(root, &sql("items"), extended).await.unwrap();
            let full = run_as(root, &sql("plain"), extended).await.unwrap();
            assert_eq!(indexed, full, "{filter}");
        }
    }
    // The values bound as parameters of a prepared statement.
    for (sql, params) in [
        (
            "SELECT id FROM T WHERE k IN ($1, $2) ORDER BY id",
            vec!["5", "7"],
        ),
        (
            "SELECT id FROM T WHERE k = $1 AND v IN ($2, $3) ORDER BY id",
            vec!["5", "0", "5"],
        ),
        (
            "SELECT id FROM T WHERE id = $1 OR id = $2 ORDER BY id",
            vec!["3", "4"],
        ),
        (
            "SELECT id FROM T WHERE k = ANY ($1) ORDER BY id",
            vec!["{5,7,7,NULL}"],
        ),
        (
            "SELECT id FROM T WHERE name = ANY ($1) AND v = $2 ORDER BY id",
            vec!["{n1,n2,n3}", "3"],
        ),
    ] {
        let indexed = bound(root, &sql.replace(" T ", " items "), &params).await;
        let full = bound(root, &sql.replace(" T ", " plain "), &params).await;
        assert!(!indexed.is_empty(), "{sql}");
        assert_eq!(indexed, full, "{sql}");
        let lines = bound(
            root,
            &format!("EXPLAIN {}", sql.replace(" T ", " items ")),
            &params,
        )
        .await;
        assert!(
            lines.iter().any(|l| l.contains("keys)")),
            "{sql}: {lines:?}"
        );
    }
}

/// The first column of each row `sql` returns with `params` bound as text parameters.
async fn bound(conn: &mut Conn, sql: &str, params: &[&str]) -> Vec<String> {
    send(
        conn,
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(
        conn,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: params.iter().map(|p| Some(p.as_bytes().to_vec())).collect(),
            result_formats: Vec::new(),
        },
    )
    .await;
    send(
        conn,
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
    )
    .await;
    send(conn, FrontendMessage::Sync).await;
    let mut rows = Vec::new();
    loop {
        match next(conn).await {
            BackendMessage::DataRow { values } => {
                rows.push(String::from_utf8(values[0].clone().unwrap_or_default()).unwrap());
            },
            BackendMessage::Error { code, message } => panic!("{sql}: {code} {message}"),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    rows
}
