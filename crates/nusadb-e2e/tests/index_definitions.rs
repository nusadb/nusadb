//! `nusadb_indexes` lists every index with the `CREATE INDEX` statement that makes it again: run
//! after the index is dropped, it gives back the same catalog row and the same behaviour.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, refused};

const ROWS: &str = "SELECT \"table\", name, \"unique\", method, definition, \"constraint\" \
                    FROM nusadb_indexes ORDER BY 1, 2";

/// The rows of `sql` as text, each row's cells joined with `|` (`NULL` as `-`).
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.orders (id INT PRIMARY KEY, note TEXT, amount NUMERIC(10, 2), \
         email TEXT, ts TIMESTAMP, \"Mixed Case\" INT)",
        "CREATE INDEX ix_part ON app.orders (note, amount) WHERE note IS NOT NULL",
        "CREATE INDEX ix_desc ON app.orders (amount DESC NULLS LAST, note NULLS FIRST)",
        "CREATE INDEX ix_expr ON app.orders ((id + 1), lower(note) DESC)",
        "CREATE INDEX ix_incl ON app.orders (ts) INCLUDE (note, email)",
        "CREATE UNIQUE INDEX ix_nnd ON app.orders (email) NULLS NOT DISTINCT",
        "CREATE INDEX ix_hash ON app.orders USING hash (note)",
        "CREATE INDEX ix_brin ON app.orders USING brin (ts)",
        "CREATE INDEX ix_gin ON app.orders USING gin (note)",
        "CREATE INDEX \"Ix Quoted\" ON app.orders (\"Mixed Case\")",
        "CREATE TABLE items (id INT, emb VECTOR(3))",
        "CREATE INDEX ix_hnsw ON items USING hnsw (emb vector_l2_ops)",
        "CREATE TABLE pt (k INT) PARTITION BY RANGE (k)",
        "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10)",
        "CREATE INDEX ix_pt ON pt (k DESC)",
        "CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (10) TO (20)",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn every_index_is_listed_with_its_definition() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    assert_eq!(
        lines(&mut db.root, ROWS).await,
        [
            "items|ix_hnsw|false|hnsw|CREATE INDEX ix_hnsw ON public.items USING hnsw (emb vector_l2_ops)|-",
            "orders|Ix Quoted|false|btree|CREATE INDEX \"Ix Quoted\" ON app.orders USING btree (\"Mixed Case\")|-",
            "orders|app.orders_pkey|true|btree|CREATE UNIQUE INDEX \"app.orders_pkey\" ON app.orders USING btree (id)|app.orders_pkey",
            "orders|ix_brin|false|brin|CREATE INDEX ix_brin ON app.orders USING brin (ts)|-",
            "orders|ix_desc|false|btree|CREATE INDEX ix_desc ON app.orders USING btree (amount DESC NULLS LAST, note NULLS FIRST)|-",
            "orders|ix_expr|false|btree|CREATE INDEX ix_expr ON app.orders USING btree ((id + 1), lower(note) DESC)|-",
            "orders|ix_gin|false|gin|CREATE INDEX ix_gin ON app.orders USING gin (note)|-",
            "orders|ix_hash|false|hash|CREATE INDEX ix_hash ON app.orders USING hash (note)|-",
            "orders|ix_incl|false|btree|CREATE INDEX ix_incl ON app.orders USING btree (ts) INCLUDE (note, email)|-",
            "orders|ix_nnd|true|btree|CREATE UNIQUE INDEX ix_nnd ON app.orders USING btree (email) NULLS NOT DISTINCT|-",
            "orders|ix_part|false|btree|CREATE INDEX ix_part ON app.orders USING btree (note, amount) WHERE (note IS NOT NULL)|-",
            "pt|ix_pt|false|btree|CREATE INDEX ix_pt ON public.pt USING btree (k DESC)|-",
            "pt1|pt1_k_idx|false|btree|CREATE INDEX pt1_k_idx ON public.pt1 USING btree (k DESC)|-",
            "pt2|pt2_k_idx|false|btree|CREATE INDEX pt2_k_idx ON public.pt2 USING btree (k DESC)|-",
        ]
    );
}

#[tokio::test]
async fn a_definition_makes_its_index_again() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    let before = lines(&mut db.root, ROWS).await;
    let made = ok(
        &mut db.root,
        "SELECT name, definition FROM nusadb_indexes WHERE \"constraint\" IS NULL \
         AND \"table\" NOT IN ('pt1', 'pt2')",
    )
    .await;
    for row in made {
        let (name, definition) = (row[0].clone().unwrap(), row[1].clone().unwrap());
        ok(
            &mut db.root,
            &format!("DROP INDEX \"{}\"", name.replace('"', "\"\"")),
        )
        .await;
        ok(&mut db.root, &definition).await;
    }
    assert_eq!(lines(&mut db.root, ROWS).await, before);
    // The rebuilt indexes keep their behaviour: uniqueness with NULLS NOT DISTINCT.
    ok(
        &mut db.root,
        "INSERT INTO app.orders (id, email) VALUES (1, NULL)",
    )
    .await;
    refused(
        &mut db.root,
        "INSERT INTO app.orders (id, email) VALUES (2, NULL)",
        "23505",
    )
    .await;
}

#[tokio::test]
async fn a_dropped_index_takes_its_key_order_with_it() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (a INT, b INT)").await;
    ok(root, "CREATE INDEX ix ON t (a DESC)").await;
    ok(root, "DROP INDEX ix").await;
    ok(root, "CREATE INDEX ix ON t (a)").await;
    assert_eq!(
        lines(root, "SELECT definition FROM nusadb_indexes").await,
        ["CREATE INDEX ix ON public.t USING btree (a)"]
    );
    // An index under that name over another key does not take the order recorded before.
    ok(root, "DROP INDEX ix").await;
    ok(root, "CREATE INDEX ix ON t (b DESC)").await;
    ok(root, "DROP INDEX ix").await;
    ok(root, "CREATE INDEX ix ON t (a, b)").await;
    assert_eq!(
        lines(root, "SELECT definition FROM nusadb_indexes").await,
        ["CREATE INDEX ix ON public.t USING btree (a, b)"]
    );
}

#[tokio::test]
async fn only_a_superuser_reads_the_index_catalog() {
    let mut db = Db::new().await;
    ok(&mut db.owner, "CREATE TABLE mine (a INT)").await;
    ok(&mut db.owner, "CREATE INDEX mine_a ON mine (a DESC)").await;
    refused(&mut db.owner, "SELECT * FROM nusadb_indexes", "42501").await;
    refused(&mut db.alice, "SELECT * FROM nusadb_indexes", "42501").await;
    assert_eq!(
        lines(&mut db.root, "SELECT definition FROM nusadb_indexes").await,
        ["CREATE INDEX mine_a ON public.mine USING btree (a DESC)"]
    );
}
