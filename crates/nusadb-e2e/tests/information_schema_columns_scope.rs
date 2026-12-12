//! A read of `information_schema.columns` that names its schema or table returns exactly the rows
//! of the full read that match, to a role that may use some columns and not others, for tables and
//! for views, whatever the case or quoting of the names. A role is listed only the columns it may
//! use.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok};

const SELECT: &str = "SELECT table_schema, table_name, column_name, ordinal_position, data_type, \
                      is_nullable, column_default, udt_name, is_identity \
                      FROM information_schema.columns";

/// The rows of `sql`, each row's cells joined with `|` (`NULL` as `-`), sorted.
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    let mut rows: Vec<String> = ok(conn, sql)
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    rows.sort();
    rows
}

async fn setup(db: &mut Db) {
    for sql in [
        "CREATE SCHEMA app",
        "GRANT USAGE, CREATE ON SCHEMA app TO owner",
        "GRANT USAGE ON SCHEMA app TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE t (a INT DEFAULT 1, b TEXT, c NUMERIC(6, 2))",
        "CREATE TABLE app.t (a INT, secret TEXT)",
        "CREATE TABLE \"Mixed\" (x INT, y INT)",
        "CREATE TABLE u (k INT)",
        "CREATE VIEW v AS SELECT a, b FROM t",
        "CREATE VIEW app.w AS SELECT a FROM app.t",
        "GRANT SELECT (a, c) ON t TO alice",
        "GRANT SELECT (secret) ON app.t TO alice",
        "GRANT SELECT ON \"Mixed\" TO alice",
        "GRANT SELECT ON v TO alice",
        "GRANT SELECT ON app.w TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
}

#[tokio::test]
async fn a_filtered_read_returns_the_matching_rows_of_the_full_read() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    for conn in [&mut db.alice, &mut db.owner, &mut db.root] {
        let full = lines(conn, SELECT).await;
        for (filter, schema, table) in [
            ("table_name = 't'", None, Some("t")),
            (
                "table_schema = 'app' AND table_name = 't'",
                Some("app"),
                Some("t"),
            ),
            (
                "'t' = table_name AND table_schema = 'public'",
                Some("public"),
                Some("t"),
            ),
            ("table_schema = 'app'", Some("app"), None),
            ("table_name = 'Mixed'", None, Some("Mixed")),
            ("table_name = 'mixed'", None, Some("mixed")),
            ("table_name = 'v'", None, Some("v")),
            (
                "table_schema = 'app' AND table_name = 'w'",
                Some("app"),
                Some("w"),
            ),
            ("table_name = 'nosuch'", None, Some("nosuch")),
        ] {
            let expected: Vec<String> = full
                .iter()
                .filter(|row| {
                    let mut cells = row.split('|');
                    let (s, t) = (cells.next().unwrap(), cells.next().unwrap());
                    schema.is_none_or(|want| want == s) && table.is_none_or(|want| want == t)
                })
                .cloned()
                .collect();
            assert_eq!(
                lines(conn, &format!("{SELECT} WHERE {filter}")).await,
                expected,
                "{filter}"
            );
        }
        // A filter the scan cannot narrow by still filters the rows.
        let either: Vec<String> = full
            .iter()
            .filter(|row| row.contains("|t|") || row.contains("|u|"))
            .cloned()
            .collect();
        assert_eq!(
            lines(
                conn,
                &format!("{SELECT} WHERE table_name = 't' OR table_name = 'u'")
            )
            .await,
            either
        );
    }
    // A role is listed the columns it may use: those of a table it holds a privilege on, and those
    // a column grant names.
    assert_eq!(
        lines(
            &mut db.alice,
            "SELECT table_schema, column_name, udt_name FROM information_schema.columns \
             WHERE table_name = 't'"
        )
        .await,
        ["app|secret|text", "public|a|int4", "public|c|numeric"]
    );
    // A table it holds nothing on is not listed at all.
    assert!(
        lines(
            &mut db.alice,
            "SELECT column_name FROM information_schema.columns WHERE table_name = 'u'"
        )
        .await
        .is_empty()
    );
}
