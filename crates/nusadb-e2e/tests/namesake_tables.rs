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

use wire_session::{Conn, DENIED, Db, ok, one, refused, run_as};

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

/// The rows of a materialized view `mv(id, amount)`, as `id:amount` pairs in order.
async fn view_rows(conn: &mut Conn, view: &str) -> String {
    one(
        conn,
        &format!(
            "SELECT coalesce(string_agg(CAST(id AS TEXT) || ':' || CAST(amount AS TEXT), ',' \
             ORDER BY id, amount), '') FROM {view}"
        ),
    )
    .await
}

/// A session's temporary table that carries the name of an incrementally maintained view's base
/// table is not that table: writing it changes nothing in the view, whatever the role, and a
/// `REFRESH` from a session holding one reads the base table.
#[tokio::test]
async fn a_temporary_table_never_feeds_a_materialized_view() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        ok(root, "CREATE TABLE orders (id INT, amount INT)").await;
        ok(root, "INSERT INTO orders VALUES (1, 100), (2, 200)").await;
        ok(
            root,
            "CREATE MATERIALIZED VIEW mo WITH (incremental = true) AS SELECT id, amount FROM orders",
        )
        .await;
        ok(root, "GRANT SELECT ON mo TO PUBLIC").await;

        // A role with no privilege on the base table.
        let alice = &mut db.alice;
        refused(alice, "INSERT INTO orders VALUES (9, 9)", DENIED).await;
        ok(alice, "CREATE TEMP TABLE orders (id INT, amount INT)").await;
        ok_as(
            alice,
            "INSERT INTO orders VALUES (666, 666), (2, 200)",
            extended,
        )
        .await;
        ok_as(
            alice,
            "UPDATE orders SET amount = 999 WHERE id = 2",
            extended,
        )
        .await;
        ok_as(alice, "DELETE FROM orders WHERE id = 666", extended).await;
        assert_eq!(view_rows(alice, "mo").await, "1:100,2:200");
        ok(alice, "DROP TABLE orders").await;

        // The view's owner, with a temporary table of the name, writing both tables.
        let root = &mut db.root;
        ok(root, "CREATE TEMP TABLE orders (id INT, amount INT)").await;
        ok_as(root, "INSERT INTO orders VALUES (77, 77)", extended).await;
        ok_as(root, "INSERT INTO public.orders VALUES (3, 300)", extended).await;
        assert_eq!(view_rows(root, "mo").await, "1:100,2:200,3:300");
        ok_as(root, "REFRESH MATERIALIZED VIEW mo", extended).await;
        assert_eq!(view_rows(root, "mo").await, "1:100,2:200,3:300");
        assert_eq!(view_rows(&mut db.owner, "mo").await, "1:100,2:200,3:300");
    }
}

/// A materialized view created through a `search_path` keeps reading the tables it was created
/// over, whatever the path of the session that writes them or refreshes it.
#[tokio::test]
async fn a_materialized_view_keeps_the_tables_its_search_path_named() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE app.t (id INT, amount INT)").await;
    ok(root, "CREATE TABLE t (id INT, amount INT)").await;
    ok(root, "INSERT INTO app.t VALUES (1, 1)").await;
    ok(root, "INSERT INTO t VALUES (50, 50)").await;
    ok(root, "SET search_path = app, public").await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW mvt WITH (incremental = true) AS SELECT id, amount FROM t",
    )
    .await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW mvp AS SELECT id, amount FROM t",
    )
    .await;
    ok(root, "INSERT INTO t VALUES (2, 2)").await;

    let mut other = wire_session::open(&db.engine, wire_session::ROOT).await;
    ok(&mut other, "INSERT INTO app.t VALUES (3, 3)").await;
    ok(&mut other, "INSERT INTO public.t VALUES (51, 51)").await;
    assert_eq!(view_rows(&mut other, "mvt").await, "1:1,2:2,3:3");
    ok(&mut other, "REFRESH MATERIALIZED VIEW mvt").await;
    assert_eq!(view_rows(&mut other, "mvt").await, "1:1,2:2,3:3");
    ok(&mut other, "REFRESH MATERIALIZED VIEW mvp").await;
    assert_eq!(view_rows(&mut other, "mvp").await, "1:1,2:2,3:3");
    // The view's own session, after leaving the path, too.
    ok(root, "RESET search_path").await;
    ok(root, "REFRESH MATERIALIZED VIEW mvp").await;
    assert_eq!(view_rows(root, "mvp").await, "1:1,2:2,3:3");
}

/// Dropping the base table of an incrementally maintained view stops the maintenance: the view
/// keeps its rows, and a new table of the same name does not feed it.
#[tokio::test]
async fn a_new_table_of_a_dropped_base_name_does_not_feed_the_view() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE b (id INT, amount INT)").await;
    ok(root, "INSERT INTO b VALUES (1, 1)").await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW mb WITH (incremental = true) AS SELECT id, amount FROM b",
    )
    .await;
    ok(root, "DROP TABLE b").await;
    ok(root, "CREATE TABLE b (id INT, amount INT)").await;
    ok(root, "INSERT INTO b VALUES (2, 2)").await;
    assert_eq!(view_rows(root, "mb").await, "1:1");
    ok(root, "DELETE FROM b").await;
    assert_eq!(view_rows(root, "mb").await, "1:1");
}

/// A materialized view may not read a temporary table, directly or through a view, as the
/// rows it keeps would outlive the table and reach other sessions.
#[tokio::test]
async fn a_materialized_view_over_a_temporary_table_is_refused() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE p (id INT, amount INT)").await;
    ok(root, "CREATE TEMP TABLE tt (id INT, amount INT)").await;
    ok(root, "CREATE VIEW over_tt AS SELECT id, amount FROM tt").await;
    for body in [
        "SELECT id, amount FROM tt",
        "SELECT p.id, p.amount FROM p JOIN tt ON p.id = tt.id",
        "SELECT id, amount FROM p WHERE id IN (SELECT id FROM tt)",
        "SELECT id, amount FROM over_tt",
    ] {
        for incremental in ["", " WITH (incremental = true)"] {
            let sql = format!("CREATE MATERIALIZED VIEW m{incremental} AS {body}");
            match run_as(root, &sql, false).await {
                Err(code) => assert_eq!(code, "0A000", "`{sql}`"),
                Ok(rows) => panic!("`{sql}` was accepted: {rows:?}"),
            }
        }
    }
    ok(
        root,
        "CREATE MATERIALIZED VIEW m AS SELECT id, amount FROM p",
    )
    .await;
}
