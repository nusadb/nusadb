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
        "CREATE MATERIALIZED VIEW public.mvt WITH (incremental = true) AS SELECT id, amount FROM t",
    )
    .await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW public.mvp AS SELECT id, amount FROM t",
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

/// The view holds up the drop of its base table. Dropped where nothing records the view as
/// reading it (a view an earlier release made, before the database recorded it), the base table
/// takes the maintenance with it: the view keeps its rows, and a new table of the same name does
/// not feed it.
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
    refused(root, "DROP TABLE b", "2BP01").await;
    ok(root, "DELETE FROM nusadb_matview_tables").await;
    ok(root, "DROP TABLE b").await;
    // The registration goes with the table: a table id is reused after a restart, and a table of
    // the same name taking the dropped one's id must not find the view waiting for it.
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM nusadb_ivm_bases WHERE name = 'mb'"
        )
        .await,
        "0"
    );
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

/// What `EXPLAIN` says serves a nearest-neighbour search over `table`.
async fn knn_plan(conn: &mut Conn, table: &str) -> String {
    let rows = ok(
        conn,
        &format!("EXPLAIN SELECT id FROM {table} ORDER BY emb <-> '[1,0,0]' LIMIT 1"),
    )
    .await;
    rows.iter()
        .filter_map(|row| row[0].clone())
        .find(|line| line.contains("VectorKnn"))
        .unwrap_or_default()
}

/// A vector index belongs to the table it was created on: a table of the same name in another
/// schema, or a session's temporary one, neither uses it nor takes it away when dropped.
#[tokio::test]
async fn a_vector_index_belongs_to_the_table_it_was_created_on() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE docs (id INT, emb VECTOR(3))").await;
    ok(
        root,
        "INSERT INTO docs VALUES (1, '[1,0,0]'), (2, '[0,1,0]')",
    )
    .await;
    ok(
        root,
        "CREATE INDEX docs_emb ON docs USING hnsw (emb vector_l2_ops)",
    )
    .await;
    ok(root, "CREATE TABLE app.docs (id INT, emb VECTOR(3))").await;
    ok(root, "INSERT INTO app.docs VALUES (10, '[1,0,0]')").await;
    ok(
        root,
        "CREATE INDEX app_docs_emb ON app.docs USING hnsw (emb vector_l2_ops)",
    )
    .await;
    assert!(knn_plan(root, "docs").await.contains("index docs_emb"));
    assert!(
        knn_plan(root, "app.docs")
            .await
            .contains("index app_docs_emb")
    );
    assert_eq!(
        one(
            root,
            "SELECT string_agg(table_schema || '.' || index_name, ',' ORDER BY index_name) \
             FROM information_schema.statistics WHERE index_name LIKE '%docs_emb'",
        )
        .await,
        "app.app_docs_emb,public.docs_emb"
    );

    let alice = &mut db.alice;
    ok(alice, "CREATE TEMP TABLE docs (id INT, emb VECTOR(3))").await;
    ok(alice, "INSERT INTO docs VALUES (5, '[0,0,1]')").await;
    assert!(knn_plan(alice, "docs").await.contains("exact scan"));
    ok(alice, "DROP TABLE docs").await;
    let root = &mut db.root;
    ok(root, "DROP TABLE app.docs").await;
    assert!(knn_plan(root, "docs").await.contains("index docs_emb"));
    assert_eq!(
        one(
            root,
            "SELECT string_agg(name, ',' ORDER BY name) FROM nusadb_vector_indexes"
        )
        .await,
        "docs_emb"
    );
}

/// The graph of a vector index on a temporary table holds that table's vectors, so it stays in
/// memory and never reaches the durable catalogs; the index still serves the session's searches.
#[tokio::test]
async fn a_temporary_tables_vector_graph_is_not_persisted() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE docs (id INT, emb VECTOR(3))").await;
    ok(root, "INSERT INTO docs VALUES (1, '[1,0,0]')").await;
    ok(
        root,
        "CREATE INDEX docs_emb ON docs USING hnsw (emb vector_l2_ops)",
    )
    .await;
    let alice = &mut db.alice;
    ok(alice, "CREATE TEMP TABLE docs (id INT, emb VECTOR(3))").await;
    ok(
        alice,
        "INSERT INTO docs VALUES (1, '[1,0,0]'), (2, '[0,1,0]')",
    )
    .await;
    ok(
        alice,
        "CREATE INDEX tmp_emb ON docs USING hnsw (emb vector_l2_ops)",
    )
    .await;
    ok(alice, "INSERT INTO docs VALUES (3, '[0,0,1]')").await;
    assert!(knn_plan(alice, "docs").await.contains("index tmp_emb"));
    assert_eq!(
        one(
            alice,
            "SELECT CAST(id AS TEXT) FROM docs ORDER BY emb <-> '[0,0,1]' LIMIT 1"
        )
        .await,
        "3"
    );
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_vector_index_graph_chunks WHERE name = 'tmp_emb'",
        )
        .await,
        "0"
    );
}

/// The ids of the two rows of `table` nearest to `[1,0.2,0]`, as a nearest-neighbour search returns
/// them.
async fn nearest(conn: &mut Conn, table: &str) -> String {
    ok(
        conn,
        &format!("SELECT id FROM {table} ORDER BY emb <-> '[1,0.2,0]' LIMIT 2"),
    )
    .await
    .into_iter()
    .map(|row| row[0].clone().unwrap_or_default())
    .collect::<Vec<_>>()
    .join(",")
}

/// A vector index on a table of another schema is not used for a table of the same name: the table
/// scans its own rows while it has no index, and searches its own index once it has one.
#[tokio::test]
async fn a_table_without_a_vector_index_does_not_use_its_namesakes() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE docs (id INT, emb VECTOR(3))").await;
    ok(root, "CREATE TABLE app.docs (id INT, emb VECTOR(3))").await;
    ok(
        root,
        "INSERT INTO docs VALUES (1, '[1,0,0]'), (2, '[0,1,0]'), (3, '[0,0,1]')",
    )
    .await;
    ok(
        root,
        "INSERT INTO app.docs VALUES (11, '[0,0,1]'), (12, '[0,1,0]'), (13, '[1,0,0]')",
    )
    .await;
    ok(
        root,
        "CREATE INDEX app_docs_emb ON app.docs USING hnsw (emb vector_l2_ops)",
    )
    .await;
    assert!(knn_plan(root, "docs").await.contains("exact scan"));
    assert!(
        knn_plan(root, "app.docs")
            .await
            .contains("index app_docs_emb")
    );
    assert_eq!(nearest(root, "docs").await, "1,2");
    // A row written to the table without an index is found, and the other table's index does
    // not take it.
    ok(root, "INSERT INTO docs VALUES (4, '[0.9,0.1,0]')").await;
    assert_eq!(nearest(root, "docs").await, "4,1");
    assert_eq!(nearest(root, "app.docs").await, "13,12");
    // Once each table has an index on the column, each search uses its own.
    ok(
        root,
        "CREATE INDEX docs_emb ON docs USING hnsw (emb vector_l2_ops)",
    )
    .await;
    ok(root, "INSERT INTO app.docs VALUES (14, '[0,0.9,0.1]')").await;
    assert!(knn_plan(root, "docs").await.contains("index docs_emb"));
    assert_eq!(nearest(root, "docs").await, "4,1");
    assert_eq!(nearest(root, "app.docs").await, "13,14");
}

/// Writing a session's temporary table does not touch the vector index of a table of the same
/// name, so it does not hold up another session writing that table.
#[tokio::test]
async fn writing_a_namesake_leaves_a_vector_index_alone() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE docs (id INT, emb VECTOR(3))").await;
    ok(root, "INSERT INTO docs VALUES (1, '[1,0,0]')").await;
    ok(
        root,
        "CREATE INDEX docs_emb ON docs USING hnsw (emb vector_l2_ops)",
    )
    .await;
    ok(root, "GRANT INSERT ON docs TO alice").await;
    let alice = &mut db.alice;
    ok(alice, "CREATE TEMP TABLE docs (id INT, emb VECTOR(3))").await;
    ok(alice, "BEGIN").await;
    ok(alice, "INSERT INTO docs VALUES (5, '[0,0,1]')").await;
    let root = &mut db.root;
    ok(root, "BEGIN").await;
    ok(root, "INSERT INTO docs VALUES (2, '[0,1,0]')").await;
    ok(root, "COMMIT").await;
    ok(&mut db.alice, "COMMIT").await;
    assert_eq!(
        one(&mut db.root, "SELECT count(*) FROM public.docs").await,
        "2"
    );
}

/// An unqualified sequence name finds the session's own temporary sequence first, quoted or not,
/// as an unqualified table name finds its temporary table.
#[tokio::test]
async fn a_quoted_sequence_name_finds_the_sessions_own_first() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        ok(root, "CREATE TABLE pub (id SERIAL, v INT)").await;
        ok(root, "INSERT INTO pub (v) VALUES (1), (2), (3)").await;
        let alice = &mut db.alice;
        ok(alice, "CREATE TEMP TABLE pub (id SERIAL, v INT)").await;
        let value = |rows: wire_session::Rows| rows[0][0].clone().unwrap();
        for (sql, expected) in [
            ("SELECT nextval('pub_id_seq')", "1"),
            ("SELECT nextval('\"pub_id_seq\"')", "2"),
            ("SELECT currval('\"pub_id_seq\"')", "2"),
            ("SELECT setval('\"pub_id_seq\"', 10)", "10"),
            ("SELECT nextval('pub_id_seq')", "11"),
        ] {
            let rows = run_as(alice, sql, extended)
                .await
                .unwrap_or_else(|code| panic!("`{sql}` (extended: {extended}) refused: {code}"));
            assert_eq!(value(rows), expected, "`{sql}` (extended: {extended})");
        }
        assert_eq!(
            one(&mut db.root, "SELECT nextval('\"pub_id_seq\"')").await,
            "4"
        );
    }
}

/// A stored definition holds up the rename of the table it can name: one it names with that
/// table's schema, or a permanent one it names without a schema. A table of the same name in
/// another schema, or a session's temporary one, can be renamed.
#[tokio::test]
async fn a_rename_is_held_up_only_by_definitions_that_can_name_the_table() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE ta (a INT)").await;
    ok(root, "CREATE TABLE app.ta (a INT)").await;
    ok(root, "CREATE TABLE tq (a INT)").await;
    ok(root, "CREATE VIEW v AS SELECT a FROM public.ta").await;
    ok(root, "GRANT SELECT ON v TO alice").await;
    refused(root, "ALTER TABLE ta RENAME TO tb", "2BP01").await;
    ok(root, "ALTER TABLE app.ta RENAME TO tb").await;
    ok(root, "ALTER TABLE app.tb RENAME TO ta").await;
    // A definition that names it without a schema may mean any permanent table of the name.
    ok(root, "CREATE VIEW w AS SELECT a FROM ta").await;
    refused(root, "ALTER TABLE app.ta RENAME TO tb", "2BP01").await;

    // A session's temporary table of the name is never what those definitions were written over.
    let alice = &mut db.alice;
    ok(alice, "CREATE TEMP TABLE ta (a INT)").await;
    ok(alice, "ALTER TABLE ta RENAME TO tz").await;
    ok(alice, "CREATE TEMP TABLE tq (a INT)").await;
    let schema = one(
        alice,
        "SELECT table_schema FROM information_schema.tables WHERE table_name = 'tq' \
         AND table_schema <> 'public'",
    )
    .await;
    // A definition that names the temporary table with its schema holds up its rename, and only
    // its rename.
    let root = &mut db.root;
    ok(
        root,
        &format!("CREATE VIEW sv AS SELECT a FROM {schema}.tq"),
    )
    .await;
    refused(&mut db.alice, "ALTER TABLE tq RENAME TO tr", "2BP01").await;
    let root = &mut db.root;
    ok(root, "DROP VIEW w").await;
    ok(root, "ALTER TABLE tq RENAME TO tr").await;
}

/// `CREATE`/`ALTER`/`DROP POLICY` and `ALTER TABLE ... OWNER TO` reach the table an unqualified
/// reference would: the session's temporary table of the name first, then the `search_path`.
#[tokio::test]
async fn policies_and_owner_changes_reach_the_table_a_reference_would() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE st (a INT)").await;
    ok(root, "CREATE TABLE app.st (a INT)").await;
    ok(root, "CREATE TEMP TABLE st (a INT)").await;
    let temp = one(
        root,
        "SELECT table_schema FROM information_schema.tables WHERE table_name = 'st' \
         AND table_schema NOT IN ('public', 'app')",
    )
    .await;
    let policies = "SELECT coalesce(string_agg(schema || '.' || name, ',' ORDER BY name), '') \
                    FROM nusadb_policies";
    let owners = "SELECT string_agg(object || '=' || owner, ',' ORDER BY object) \
                  FROM nusadb_owners WHERE object LIKE '%.st'";
    ok(root, "CREATE POLICY p ON st USING (a > 0)").await;
    assert_eq!(one(root, policies).await, format!("{temp}.p"));
    ok(root, "ALTER POLICY p ON st USING (a > 1)").await;
    ok(root, "ALTER TABLE st OWNER TO alice").await;
    assert_eq!(
        one(root, owners).await,
        format!("app.st=nusadb-root,{temp}.st=alice,public.st=nusadb-root")
    );
    ok(root, "DROP POLICY p ON st").await;
    assert_eq!(one(root, policies).await, "");

    ok(root, "DROP TABLE st").await;
    ok(root, "SET search_path = app, public").await;
    ok(root, "CREATE POLICY q ON st USING (a > 0)").await;
    assert_eq!(one(root, policies).await, "app.q");
    ok(root, "ALTER TABLE st OWNER TO alice").await;
    assert_eq!(
        one(root, owners).await,
        "app.st=alice,public.st=nusadb-root"
    );
    ok(root, "DROP POLICY q ON st").await;
    assert_eq!(one(root, policies).await, "");
}
