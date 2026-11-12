//! Tables that share a name, in different schemas or as a session's temporary table, are told
//! apart everywhere a statement or a structure derived from a table reaches one of them: a write
//! touches the table it names and only that table, and what is kept in step with a table follows
//! that table and no other of its name.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, run_as};

/// The rows of `table` as `id:v` pairs, in key order.
async fn pairs(conn: &mut Conn, table: &str) -> String {
    one(
        conn,
        &format!(
            "SELECT coalesce(string_agg(CAST(id AS TEXT) || ':' || CAST(v AS TEXT), ',' \
             ORDER BY id, v), '') FROM {table}"
        ),
    )
    .await
}

/// Run `sql` over the chosen protocol and expect it to succeed.
async fn ok_as(conn: &mut Conn, sql: &str, extended: bool) {
    run_as(conn, sql, extended)
        .await
        .unwrap_or_else(|code| panic!("`{sql}` (extended: {extended}) was refused with {code}"));
}

/// An `UPDATE` or `DELETE` by key finds its rows through the indexes of the table it names, not
/// through those of a table of the same name in the default schema.
#[tokio::test]
async fn a_key_lookup_reads_the_indexes_of_the_table_it_names() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        ok(root, "CREATE SCHEMA app").await;
        ok(root, "CREATE TABLE orders (id INT PRIMARY KEY, v INT)").await;
        ok(root, "INSERT INTO orders VALUES (1, 1), (7, 70)").await;
        ok(root, "CREATE TABLE app.orders (id INT, v INT)").await;
        ok(root, "INSERT INTO app.orders VALUES (7, 7), (8, 8)").await;
        ok_as(root, "UPDATE app.orders SET v = 77 WHERE id = 7", extended).await;
        ok_as(root, "DELETE FROM app.orders WHERE id = 8", extended).await;
        assert_eq!(
            pairs(root, "app.orders").await,
            "7:77",
            "extended: {extended}"
        );

        ok(root, "CREATE TEMP TABLE orders (id INT, v INT)").await;
        ok(root, "INSERT INTO orders VALUES (7, 700), (9, 900)").await;
        ok_as(root, "UPDATE orders SET v = 701 WHERE id = 7", extended).await;
        ok_as(root, "DELETE FROM orders WHERE id = 9", extended).await;
        assert_eq!(pairs(root, "orders").await, "7:701", "extended: {extended}");

        // The table the others were mistaken for keeps its rows.
        assert_eq!(
            pairs(root, "public.orders").await,
            "1:1,7:70",
            "extended: {extended}"
        );
    }
}
