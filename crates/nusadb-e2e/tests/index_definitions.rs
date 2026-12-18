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

use nusadb_core::IsolationLevel;
use nusadb_core::engine::{IndexDef, IndexKind};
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
        "SELECT \"schema\", name, definition FROM nusadb_indexes WHERE \"constraint\" IS NULL \
         AND \"table\" NOT IN ('pt1', 'pt2')",
    )
    .await;
    for row in made {
        let (schema, name, definition) = (
            row[0].clone().unwrap(),
            row[1].clone().unwrap(),
            row[2].clone().unwrap(),
        );
        ok(
            &mut db.root,
            &format!(
                "DROP INDEX \"{}\".\"{}\"",
                schema.replace('"', "\"\""),
                name.replace('"', "\"\"")
            ),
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

/// A row of `nusadb_index_options` for the index `name`, naming the index the engine now holds
/// under that name, or the id `999999` when it holds none, with the method `method` and the key
/// orders `orders`.
fn options_row(db: &Db, name: &str, method: &str, orders: &[&str]) -> String {
    let id = db
        .engine
        .lookup_index(name)
        .unwrap()
        .map_or(999_999, |id| id.0);
    let orders = orders
        .iter()
        .map(|o| format!("'{o}'"))
        .collect::<Vec<_>>()
        .join(" || chr(31) || ");
    let orders = if orders.is_empty() {
        "''".to_owned()
    } else {
        orders
    };
    format!("('{name}', '3' || chr(9) || '{id}' || chr(9) || '{method}' || chr(9) || {orders})")
}

/// The names `nusadb_index_options` holds a row for, sorted.
async fn recorded(conn: &mut Conn) -> Vec<String> {
    lines(conn, "SELECT name FROM nusadb_index_options ORDER BY 1").await
}

#[tokio::test]
async fn every_drop_takes_the_key_order_of_the_indexes_it_drops() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let all = [
        "ix_desc",
        "ix_expr",
        "ix_gin",
        "ix_pt",
        "pt1_k_idx",
        "pt2_k_idx",
    ];
    assert_eq!(recorded(root).await, all);
    // The partitioned table's index takes its partitions' indexes and their rows with it.
    ok(root, "DROP INDEX ix_pt").await;
    assert_eq!(recorded(root).await, ["ix_desc", "ix_expr", "ix_gin"]);
    ok(root, "CREATE INDEX ix_pt ON pt (k DESC)").await;
    assert_eq!(recorded(root).await, all);
    // A partition dropped on its own takes its index's row.
    ok(root, "DROP TABLE pt2").await;
    assert_eq!(
        recorded(root).await,
        ["ix_desc", "ix_expr", "ix_gin", "ix_pt", "pt1_k_idx"]
    );
    // A detached partition keeps its index and its order; dropping the partitioned table takes
    // the rest.
    ok(root, "ALTER TABLE pt DETACH PARTITION pt1").await;
    ok(root, "DROP TABLE pt").await;
    assert_eq!(
        recorded(root).await,
        ["ix_desc", "ix_expr", "ix_gin", "pt1_k_idx"]
    );
    assert_eq!(
        lines(
            root,
            "SELECT definition FROM nusadb_indexes WHERE \"table\" = 'pt1'"
        )
        .await,
        ["CREATE INDEX pt1_k_idx ON public.pt1 USING btree (k DESC)"]
    );
    ok(root, "DROP TABLE pt1").await;
    // A dropped column takes the indexes over it.
    ok(root, "ALTER TABLE app.orders DROP COLUMN amount").await;
    assert_eq!(recorded(root).await, ["ix_expr", "ix_gin"]);
    // A dropped schema takes its tables' indexes.
    ok(root, "DROP SCHEMA app CASCADE").await;
    assert!(recorded(root).await.is_empty());
    // So does a dropped materialized view.
    ok(root, "CREATE MATERIALIZED VIEW mv AS SELECT id FROM items").await;
    ok(root, "CREATE INDEX ix_mv ON mv (id DESC)").await;
    assert_eq!(recorded(root).await, ["ix_mv"]);
    ok(root, "DROP MATERIALIZED VIEW mv").await;
    assert!(recorded(root).await.is_empty());
}

#[tokio::test]
async fn a_rolled_back_drop_keeps_the_key_order() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let before = lines(root, ROWS).await;
    for drop in [
        "DROP INDEX ix_pt",
        "DROP TABLE pt",
        "DROP TABLE pt1",
        "DROP SCHEMA app CASCADE",
        "ALTER TABLE app.orders DROP COLUMN amount",
        "ALTER TABLE pt DETACH PARTITION pt1",
    ] {
        ok(root, "BEGIN").await;
        ok(root, drop).await;
        ok(root, "ROLLBACK").await;
        assert_eq!(
            lines(root, ROWS).await,
            before,
            "after a rolled back `{drop}`"
        );
    }
}

#[tokio::test]
async fn an_index_kept_through_a_rebuild_or_rename_keeps_its_key_order() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (a INT, b INT)").await;
    ok(root, "CREATE INDEX ix_a ON t (a DESC)").await;
    ok(root, "CREATE INDEX ix_b ON t (b NULLS FIRST)").await;
    ok(root, "TRUNCATE t").await;
    ok(root, "ALTER TABLE t ALTER COLUMN b TYPE BIGINT").await;
    ok(root, "ALTER TABLE t RENAME COLUMN a TO aa").await;
    ok(root, "ALTER TABLE t RENAME TO t2").await;
    ok(root, "REINDEX TABLE t2").await;
    assert_eq!(
        lines(root, "SELECT definition FROM nusadb_indexes ORDER BY name").await,
        [
            "CREATE INDEX ix_a ON public.t2 USING btree (aa DESC)",
            "CREATE INDEX ix_b ON public.t2 USING btree (b NULLS FIRST)",
        ]
    );
}

#[tokio::test]
async fn a_row_under_a_new_indexs_name_is_not_its_key_order() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE TABLE t (a INT, b INT)").await;
    ok(&mut db.root, "CREATE INDEX ix_seed ON t (b DESC)").await;
    // Rows under names no index holds, as no statement leaves them.
    for name in ["ix", "t_pkey", "t_b_key", "p_ix"] {
        let row = options_row(&db, name, "", &["DESC"]);
        ok(
            &mut db.root,
            &format!("INSERT INTO nusadb_index_options VALUES {row}"),
        )
        .await;
    }
    let root = &mut db.root;
    // An index made by CREATE INDEX replaces it, a constraint's index never reads it, and a
    // partition's index made from an index with no order replaces it too.
    ok(root, "CREATE INDEX ix ON t (a)").await;
    ok(root, "ALTER TABLE t ADD PRIMARY KEY (a)").await;
    ok(root, "ALTER TABLE t ADD CONSTRAINT t_b_key UNIQUE (b)").await;
    ok(root, "CREATE TABLE p (k INT) PARTITION BY LIST (k)").await;
    ok(root, "CREATE TABLE p_ix PARTITION OF p FOR VALUES IN (1)").await;
    ok(root, "CREATE INDEX ix_p ON p (k)").await;
    assert_eq!(
        lines(
            root,
            "SELECT name, definition FROM nusadb_indexes ORDER BY name"
        )
        .await,
        [
            "ix|CREATE INDEX ix ON public.t USING btree (a)",
            "ix_p|CREATE INDEX ix_p ON public.p USING btree (k)",
            "ix_seed|CREATE INDEX ix_seed ON public.t USING btree (b DESC)",
            "p_ix_k_idx|CREATE INDEX p_ix_k_idx ON public.p_ix USING btree (k)",
            "t_b_key|CREATE UNIQUE INDEX t_b_key ON public.t USING btree (b)",
            "t_pkey|CREATE UNIQUE INDEX t_pkey ON public.t USING btree (a)",
        ]
    );
}

#[tokio::test]
async fn a_row_that_does_not_fit_its_index_is_not_read() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE u (a INT, b INT)",
        "CREATE INDEX u_one ON u (a)",
        "CREATE INDEX u_hash ON u USING hash (a)",
        "CREATE INDEX u_seed ON u (b DESC)",
    ] {
        ok(&mut db.root, sql).await;
    }
    // Two orders for a one-key index, and a method for an index that is not a B-tree.
    let rows = [
        options_row(&db, "u_one", "", &["DESC", "DESC"]),
        options_row(&db, "u_hash", "gin", &[]),
    ];
    let root = &mut db.root;
    ok(
        root,
        &format!(
            "INSERT INTO nusadb_index_options VALUES {}",
            rows.join(", ")
        ),
    )
    .await;
    assert_eq!(
        lines(
            root,
            "SELECT name, definition FROM nusadb_indexes WHERE \"table\" = 'u' ORDER BY name"
        )
        .await,
        [
            "u_hash|CREATE INDEX u_hash ON public.u USING hash (a)",
            "u_one|CREATE INDEX u_one ON public.u USING btree (a)",
            "u_seed|CREATE INDEX u_seed ON public.u USING btree (b DESC)",
        ]
    );
}

/// Drop the index `name` and make `def` under its name, through the engine alone, as an earlier
/// release that keeps no key orders does: the row of the dropped index stays behind.
fn remake_as_earlier_release(db: &Db, name: &str, def: Option<IndexDef>) {
    let txn = db.engine.begin(IsolationLevel::default()).unwrap();
    let id = db.engine.lookup_index(name).unwrap().unwrap();
    db.engine.drop_index(txn, id).unwrap();
    if let Some(def) = def {
        db.engine.create_index(txn, &def).unwrap();
    }
    db.engine.commit(txn).unwrap();
}

/// An index of `table` named `name` over `columns`, ascending, as a B-tree.
fn plain_index(db: &Db, table: &str, name: &str, columns: &[&str], unique: bool) -> IndexDef {
    IndexDef {
        name: name.to_owned(),
        table: db.engine.lookup_table(table).unwrap().unwrap().id,
        columns: columns.iter().map(|c| (*c).to_owned()).collect(),
        key_exprs: Vec::new(),
        predicate: None,
        include: Vec::new(),
        kind: IndexKind::BTree,
        unique,
    }
}

#[tokio::test]
async fn an_index_an_earlier_release_made_again_under_a_name_is_listed_as_made() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE t (a INT, b INT, c TEXT)",
        "CREATE INDEX x ON t (b DESC)",
        "CREATE INDEX y ON t USING gin (c)",
        "CREATE INDEX z ON t (a DESC, c NULLS FIRST)",
        "CREATE INDEX k ON t (a DESC)",
        "CREATE TABLE p (v INT) PARTITION BY LIST (v)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
        "CREATE INDEX pi ON p (v DESC)",
    ] {
        ok(&mut db.root, sql).await;
    }
    remake_as_earlier_release(&db, "x", Some(plain_index(&db, "t", "x", &["a"], false)));
    remake_as_earlier_release(&db, "y", Some(plain_index(&db, "t", "y", &["c"], false)));
    remake_as_earlier_release(
        &db,
        "z",
        Some(plain_index(&db, "t", "z", &["c", "a"], false)),
    );
    remake_as_earlier_release(&db, "pi", Some(plain_index(&db, "p", "pi", &["v"], false)));
    remake_as_earlier_release(
        &db,
        "p1_v_idx",
        Some(plain_index(&db, "p1", "p1_v_idx", &["v"], false)),
    );
    // A constraint made under the name of a dropped index.
    remake_as_earlier_release(&db, "k", None);
    let txn = db.engine.begin(IsolationLevel::default()).unwrap();
    let t = db.engine.lookup_table("t").unwrap().unwrap().id;
    db.engine
        .add_unique_constraint(txn, t, "k", &["a".to_owned()], false, false)
        .unwrap();
    db.engine.commit(txn).unwrap();
    assert_eq!(
        lines(
            &mut db.root,
            "SELECT name, method, definition FROM nusadb_indexes ORDER BY name"
        )
        .await,
        [
            "k|btree|CREATE UNIQUE INDEX k ON public.t USING btree (a)",
            "p1_v_idx|btree|CREATE INDEX p1_v_idx ON public.p1 USING btree (v)",
            "pi|btree|CREATE INDEX pi ON public.p USING btree (v)",
            "x|btree|CREATE INDEX x ON public.t USING btree (a)",
            "y|btree|CREATE INDEX y ON public.t USING btree (c)",
            "z|btree|CREATE INDEX z ON public.t USING btree (c, a)",
        ]
    );
    // A partition attached later takes no order from the stale row of its parent's index.
    ok(
        &mut db.root,
        "CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2)",
    )
    .await;
    assert_eq!(
        lines(
            &mut db.root,
            "SELECT definition FROM nusadb_indexes WHERE \"table\" = 'p2'"
        )
        .await,
        ["CREATE INDEX p2_v_idx ON public.p2 USING btree (v)"]
    );
}

/// Close every session of `engine` and drop it, so its data directory can be opened again.
async fn close(engine: std::sync::Arc<dyn nusadb_core::StorageEngine>, conns: Vec<Conn>) {
    drop(conns);
    for _ in 0..500 {
        if std::sync::Arc::strong_count(&engine) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        std::sync::Arc::strong_count(&engine),
        1,
        "a session still holds the engine"
    );
    drop(engine);
}

#[tokio::test]
async fn key_orders_and_their_removal_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    let open_engine = || -> std::sync::Arc<dyn nusadb_core::StorageEngine> {
        std::sync::Arc::new(nusadb_btree::BtreeEngine::open(&path).unwrap())
    };
    let engine = open_engine();
    let mut root = wire_session::open(&engine, wire_session::ROOT).await;
    setup(&mut root).await;
    ok(&mut root, "DROP INDEX ix_pt").await;
    ok(&mut root, "ALTER TABLE app.orders DROP COLUMN amount").await;
    let before = lines(&mut root, ROWS).await;
    assert_eq!(recorded(&mut root).await, ["ix_expr", "ix_gin"]);
    close(engine, vec![root]).await;

    let engine = open_engine();
    let mut root = wire_session::open(&engine, wire_session::ROOT).await;
    assert_eq!(lines(&mut root, ROWS).await, before);
    assert_eq!(recorded(&mut root).await, ["ix_expr", "ix_gin"]);
    // Dropped after the restart, the rows go; an index made again under a dropped name keeps no
    // order it was not given, and one with an order keeps it through the next restart.
    ok(&mut root, "DROP SCHEMA app CASCADE").await;
    ok(&mut root, "CREATE INDEX ix_pt ON pt (k)").await;
    ok(
        &mut root,
        "CREATE TABLE pt3 PARTITION OF pt FOR VALUES FROM (20) TO (30)",
    )
    .await;
    ok(&mut root, "CREATE INDEX ix_k ON pt3 (k DESC)").await;
    assert_eq!(recorded(&mut root).await, ["ix_k"]);
    close(engine, vec![root]).await;

    let engine = open_engine();
    let mut root = wire_session::open(&engine, wire_session::ROOT).await;
    assert_eq!(recorded(&mut root).await, ["ix_k"]);
    assert_eq!(
        lines(
            &mut root,
            "SELECT name, definition FROM nusadb_indexes ORDER BY name"
        )
        .await,
        [
            "ix_hnsw|CREATE INDEX ix_hnsw ON public.items USING hnsw (emb vector_l2_ops)",
            "ix_k|CREATE INDEX ix_k ON public.pt3 USING btree (k DESC)",
            "ix_pt|CREATE INDEX ix_pt ON public.pt USING btree (k)",
            "pt1_k_idx|CREATE INDEX pt1_k_idx ON public.pt1 USING btree (k)",
            "pt2_k_idx|CREATE INDEX pt2_k_idx ON public.pt2 USING btree (k)",
            "pt3_k_idx|CREATE INDEX pt3_k_idx ON public.pt3 USING btree (k)",
        ]
    );
    close(engine, vec![root]).await;
}
