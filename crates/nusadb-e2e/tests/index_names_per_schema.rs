//! Index names per schema, over the wire.
//!
//! An index takes its name in the schema of its table: two schemas may each hold an index of one
//! name, a second index of a name in the same schema is refused with `42P07`, and `DROP INDEX`
//! finds a qualified name in that schema only and a bare one through the session's `search_path`.
//! Each index keeps its own rows, key order, comment and partition links, before and after a
//! restart.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Conn, ROOT, ok, open, refused, run};

fn engine_at(wal: &Path) -> Arc<dyn StorageEngine> {
    Arc::new(BtreeEngine::open(wal).expect("open the engine"))
}

/// Close `engine` once the sessions that served the dropped connections have let it go.
async fn close(engine: Arc<dyn StorageEngine>) {
    while Arc::strong_count(&engine) > 1 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    drop(engine);
}

/// The rows of `sql`, each as its values joined by commas.
async fn rows(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(Option::unwrap_or_default)
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect()
}

/// The indexes of the tables named `table` in every schema, as `schema.name: definition`.
async fn indexes(conn: &mut Conn, table: &str) -> Vec<String> {
    rows(
        conn,
        &format!(
            "SELECT \"schema\" || '.' || name || ': ' || definition FROM nusadb_indexes \
             WHERE \"table\" = '{table}' ORDER BY 1"
        ),
    )
    .await
}

/// Two tables `t (a, b)`, in `app` and in `public`, each with rows of its own, and an index `ix`
/// over `a` on each.
async fn two_schemas(c: &mut Conn) {
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (a INT, b TEXT)",
        "CREATE TABLE public.t (a INT, b TEXT)",
        "INSERT INTO app.t SELECT g, 'app' || g FROM generate_series(1, 200) g",
        "INSERT INTO public.t SELECT g, 'pub' || g FROM generate_series(1, 300) g",
        "CREATE INDEX ix ON app.t (a DESC)",
        "CREATE INDEX ix ON public.t (a)",
    ] {
        ok(c, sql).await;
    }
}

/// Each table reads its own rows through its own index.
async fn reads_its_own_rows(c: &mut Conn) {
    assert_eq!(rows(c, "SELECT b FROM app.t WHERE a = 7").await, ["app7"]);
    assert_eq!(
        rows(c, "SELECT b FROM public.t WHERE a = 7").await,
        ["pub7"]
    );
    assert_eq!(rows(c, "SELECT b FROM t WHERE a = 250").await, ["pub250"]);
    assert!(
        rows(c, "SELECT b FROM app.t WHERE a = 250")
            .await
            .is_empty()
    );
    assert_eq!(
        rows(c, "SELECT a FROM app.t ORDER BY a DESC LIMIT 2").await,
        ["200", "199"]
    );
    assert_eq!(
        rows(c, "SELECT a FROM public.t ORDER BY a DESC LIMIT 2").await,
        ["300", "299"]
    );
}

#[tokio::test]
async fn an_index_name_is_taken_in_its_tables_schema() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut c = open(&engine, ROOT).await;
    two_schemas(&mut c).await;
    assert_eq!(
        indexes(&mut c, "t").await,
        [
            "app.ix: CREATE INDEX ix ON app.t USING btree (a DESC)",
            "public.ix: CREATE INDEX ix ON public.t USING btree (a)",
        ]
    );
    reads_its_own_rows(&mut c).await;
    // The same name again in one schema is refused, whichever table it is for.
    refused(&mut c, "CREATE INDEX ix ON public.t (b)", "42P07").await;
    ok(&mut c, "CREATE TABLE app.u (a INT)").await;
    refused(&mut c, "CREATE INDEX ix ON app.u (a)", "42P07").await;
    // A qualified name is found in that schema only.
    ok(&mut c, "CREATE INDEX iy ON app.t (b)").await;
    refused(&mut c, "DROP INDEX public.iy", "42704").await;
    ok(&mut c, "DROP INDEX IF EXISTS public.iy").await;
    // IF NOT EXISTS looks in the schema of the table it names.
    ok(&mut c, "CREATE INDEX iz ON app.t (b)").await;
    ok(&mut c, "CREATE INDEX IF NOT EXISTS iz ON t (b)").await;
    ok(&mut c, "CREATE INDEX IF NOT EXISTS iz ON t (a)").await;
    assert_eq!(
        rows(
            &mut c,
            "SELECT \"schema\", definition FROM nusadb_indexes WHERE name = 'iz' ORDER BY 1"
        )
        .await,
        [
            "app,CREATE INDEX iz ON app.t USING btree (b)",
            "public,CREATE INDEX iz ON public.t USING btree (b)",
        ]
    );
    // A bare name goes through the search path; a qualified one names its schema.
    ok(&mut c, "SET search_path = app").await;
    ok(&mut c, "DROP INDEX iz").await;
    ok(&mut c, "SET search_path = public").await;
    ok(&mut c, "DROP INDEX iz").await;
    refused(&mut c, "DROP INDEX iz", "42704").await;
    ok(&mut c, "DROP INDEX app.ix").await;
    assert_eq!(
        indexes(&mut c, "t").await,
        [
            "app.iy: CREATE INDEX iy ON app.t USING btree (b)",
            "public.ix: CREATE INDEX ix ON public.t USING btree (a)",
        ]
    );
    // The bare name does not reach an index of a schema off the search path.
    refused(&mut c, "DROP INDEX iy", "42704").await;
    ok(&mut c, "DROP INDEX ix").await;
    assert_eq!(
        indexes(&mut c, "t").await,
        ["app.iy: CREATE INDEX iy ON app.t USING btree (b)"]
    );
}

#[tokio::test]
async fn indexes_of_one_name_stay_apart_through_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    two_schemas(&mut c).await;
    ok(&mut c, "COMMENT ON INDEX app.ix IS 'of app'").await;
    ok(&mut c, "COMMENT ON INDEX public.ix IS 'of public'").await;
    drop(c);
    close(engine).await;
    // Once from the log alone, then from a checkpoint image.
    for checkpoint in [false, true] {
        let engine = engine_at(&wal);
        let mut c = open(&engine, ROOT).await;
        reads_its_own_rows(&mut c).await;
        assert_eq!(
            indexes(&mut c, "t").await,
            [
                "app.ix: CREATE INDEX ix ON app.t USING btree (a DESC)",
                "public.ix: CREATE INDEX ix ON public.t USING btree (a)",
            ]
        );
        refused(&mut c, "CREATE INDEX ix ON app.t (b)", "42P07").await;
        if checkpoint {
            ok(&mut c, "CHECKPOINT").await;
        }
        drop(c);
        close(engine).await;
    }
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    reads_its_own_rows(&mut c).await;
    ok(&mut c, "DROP INDEX app.ix").await;
    assert_eq!(
        indexes(&mut c, "t").await,
        ["public.ix: CREATE INDEX ix ON public.t USING btree (a)"]
    );
    ok(&mut c, "INSERT INTO public.t VALUES (1000, 'late')").await;
    assert_eq!(
        rows(&mut c, "SELECT b FROM t WHERE a = 1000").await,
        ["late"]
    );
}

#[tokio::test]
async fn a_rolled_back_index_leaves_the_other_schemas_index() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut c = open(&engine, ROOT).await;
    two_schemas(&mut c).await;
    ok(&mut c, "CREATE INDEX iw ON public.t (b)").await;
    for sql in ["BEGIN", "CREATE INDEX iw ON app.t (b)", "ROLLBACK"] {
        ok(&mut c, sql).await;
    }
    for sql in ["BEGIN", "DROP INDEX public.iw", "ROLLBACK"] {
        ok(&mut c, sql).await;
    }
    ok(&mut c, "CREATE INDEX iw ON app.t (b)").await;
    for sql in ["BEGIN", "DROP INDEX app.iw", "ROLLBACK"] {
        ok(&mut c, sql).await;
    }
    assert_eq!(
        rows(
            &mut c,
            "SELECT \"schema\" FROM nusadb_indexes WHERE name = 'iw' ORDER BY 1"
        )
        .await,
        ["app", "public"]
    );
    ok(&mut c, "DROP SCHEMA app CASCADE").await;
    assert_eq!(
        rows(
            &mut c,
            "SELECT \"schema\" || '.' || name FROM nusadb_indexes ORDER BY 1"
        )
        .await,
        ["public.iw", "public.ix"]
    );
    assert_eq!(rows(&mut c, "SELECT b FROM t WHERE a = 7").await, ["pub7"]);
}

#[tokio::test]
async fn partition_indexes_of_one_name_keep_their_own_links() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut c = open(&engine, ROOT).await;
    for sql in [
        "CREATE SCHEMA ps",
        "CREATE TABLE ps.p (k INT, v INT) PARTITION BY LIST (k)",
        "CREATE TABLE ps.p1 PARTITION OF ps.p FOR VALUES IN (1)",
        "CREATE TABLE p (k INT, v INT) PARTITION BY LIST (k)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
        "CREATE INDEX pix ON ps.p (v DESC)",
        "CREATE INDEX pix ON p (v)",
    ] {
        ok(&mut c, sql).await;
    }
    for sql in ["DROP INDEX p1_v_idx", "DROP INDEX ps.p1_v_idx"] {
        refused(&mut c, sql, "2BP01").await;
    }
    // Detaching one schema's partition unlinks its index only.
    ok(&mut c, "ALTER TABLE ps.p DETACH PARTITION ps.p1").await;
    ok(&mut c, "DROP INDEX ps.p1_v_idx").await;
    refused(&mut c, "DROP INDEX p1_v_idx", "2BP01").await;
    // So does dropping one schema's partitioned index.
    ok(
        &mut c,
        "CREATE TABLE ps.q (k INT, v INT) PARTITION BY LIST (k)",
    )
    .await;
    ok(
        &mut c,
        "CREATE TABLE ps.p1q PARTITION OF ps.q FOR VALUES IN (1)",
    )
    .await;
    ok(
        &mut c,
        "CREATE TABLE q (k INT, v INT) PARTITION BY LIST (k)",
    )
    .await;
    ok(&mut c, "CREATE TABLE p1q PARTITION OF q FOR VALUES IN (1)").await;
    ok(&mut c, "CREATE INDEX qix ON ps.q (v)").await;
    ok(&mut c, "CREATE INDEX qix ON q (v)").await;
    ok(&mut c, "DROP INDEX ps.qix").await;
    refused(&mut c, "DROP INDEX p1q_v_idx", "2BP01").await;
    assert!(indexes(&mut c, "p1q").await.len() == 1);
    // A partition created now in either schema gets its index, linked in its own tree.
    ok(
        &mut c,
        "CREATE TABLE ps.p2 PARTITION OF ps.p FOR VALUES IN (2)",
    )
    .await;
    ok(&mut c, "CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2)").await;
    for sql in ["DROP INDEX p2_v_idx", "DROP INDEX ps.p2_v_idx"] {
        refused(&mut c, sql, "2BP01").await;
    }
    ok(&mut c, "DROP INDEX pix").await;
    assert!(indexes(&mut c, "p1").await.is_empty());
    assert!(indexes(&mut c, "p2").await.len() == 1);
    refused(&mut c, "DROP INDEX ps.p2_v_idx", "2BP01").await;
    ok(&mut c, "DROP INDEX ps.pix").await;
    assert!(indexes(&mut c, "p2").await.is_empty());
    assert!(
        run(
            &mut c,
            "SELECT 1 FROM nusadb_indexes WHERE name LIKE '%pix%'"
        )
        .await
        .unwrap()
        .is_empty()
    );
}

/// The data format a directory records: a release that keeps one index per name reads format 3
/// and older, so a directory whose index names repeat across schemas must record a newer one.
fn format_of(wal: &Path) -> u32 {
    nusadb_btree::format::read_format(wal)
        .unwrap()
        .expect("a format")
}

#[tokio::test]
async fn a_name_repeated_across_schemas_raises_the_data_format_first() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (a INT)",
        "CREATE TABLE t (a INT)",
        "CREATE INDEX ia ON app.t (a)",
        "CREATE INDEX ib ON t (a)",
    ] {
        ok(&mut c, sql).await;
    }
    // Names that do not repeat leave the format older releases read.
    assert_eq!(format_of(&wal), nusadb_btree::format::PLAIN_FORMAT_VERSION);
    // The format is raised before the index is made, and stays when its transaction rolls back.
    for sql in ["BEGIN", "CREATE INDEX ia ON t (a)"] {
        ok(&mut c, sql).await;
    }
    assert_eq!(
        format_of(&wal),
        nusadb_btree::format::PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION
    );
    ok(&mut c, "ROLLBACK").await;
    ok(&mut c, "CREATE INDEX ia ON t (a)").await;
    drop(c);
    close(engine).await;
    // A reopen keeps it, and a release reading format 3 and older refuses the directory.
    let engine = engine_at(&wal);
    let found = format_of(&wal);
    assert_eq!(
        found,
        nusadb_btree::format::PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION
    );
    assert!(found > nusadb_btree::format::ENCRYPTED_FORMAT_VERSION);
    let mut c = open(&engine, ROOT).await;
    assert_eq!(
        rows(
            &mut c,
            "SELECT schema FROM nusadb_indexes WHERE name = 'ia' ORDER BY 1"
        )
        .await,
        ["app", "public"]
    );
    drop(c);
    close(engine).await;
}

/// An index on a temporary table never reaches the log, the checkpoint image, a backup or a
/// standby, so its name repeating a permanent index's name does not raise the data format, in
/// either order, and the directory keeps opening with older releases.
#[tokio::test]
async fn an_index_on_a_temporary_table_keeps_the_data_format() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
        "CREATE INDEX ix ON t (v)",
        "CREATE TEMP TABLE tt (id INT PRIMARY KEY, v INT)",
        "CREATE INDEX ix ON tt (v)",
        "CREATE INDEX iy ON tt (v)",
        "CREATE TABLE u (id INT PRIMARY KEY, v INT)",
        "CREATE INDEX iy ON u (v)",
        "INSERT INTO tt VALUES (1, 7)",
        "INSERT INTO t VALUES (1, 7)",
    ] {
        ok(&mut c, sql).await;
    }
    assert_eq!(format_of(&wal), nusadb_btree::format::PLAIN_FORMAT_VERSION);
    assert_eq!(
        rows(&mut c, "SELECT count(*) FROM tt WHERE v = 7").await,
        ["1"]
    );
    drop(c);
    close(engine).await;
    let engine = engine_at(&wal);
    assert_eq!(format_of(&wal), nusadb_btree::format::PLAIN_FORMAT_VERSION);
    let mut c = open(&engine, ROOT).await;
    assert_eq!(
        rows(
            &mut c,
            "SELECT name FROM nusadb_indexes WHERE name IN ('ix', 'iy') ORDER BY 1"
        )
        .await,
        ["ix", "iy"]
    );
    // Two permanent indexes of one name still raise it.
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (id INT PRIMARY KEY, v INT)",
        "CREATE INDEX ix ON app.t (v)",
    ] {
        ok(&mut c, sql).await;
    }
    assert_eq!(
        format_of(&wal),
        nusadb_btree::format::PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION
    );
    drop(c);
    close(engine).await;
}

/// `REINDEX INDEX` finds an index the way `DROP INDEX` does: a qualified name in that schema only,
/// a bare one through the session's `search_path`, then the default schema.
#[tokio::test]
async fn reindex_index_finds_the_index_of_the_named_or_searched_schema() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut c = open(&engine, ROOT).await;
    for sql in [
        "CREATE ROLE alice LOGIN",
        "CREATE SCHEMA aaa",
        "CREATE TABLE aaa.a (x INT)",
        "CREATE INDEX q ON aaa.a (x)",
        "CREATE TABLE a (x INT)",
        "ALTER TABLE a OWNER TO alice",
        "GRANT USAGE ON SCHEMA aaa TO alice",
        "CREATE SCHEMA rx",
        "CREATE TABLE rx.t (x INT)",
        "CREATE INDEX rq ON rx.t (x)",
        "REINDEX INDEX aaa.q",
        "REINDEX INDEX rx.rq",
    ] {
        ok(&mut c, sql).await;
    }
    // A bare name outside the path is not found; on the path it is.
    refused(&mut c, "REINDEX INDEX rq", "42704").await;
    ok(&mut c, "SET search_path TO rx, public").await;
    ok(&mut c, "REINDEX INDEX rq").await;
    // alice owns public.a and its index q; root owns aaa.q. A bare name reaches public's index.
    let mut alice = open(&engine, "alice").await;
    ok(&mut alice, "CREATE INDEX q ON a (x)").await;
    ok(&mut alice, "REINDEX INDEX q").await;
    ok(&mut alice, "REINDEX INDEX public.q").await;
    refused(&mut alice, "REINDEX INDEX aaa.q", "42501").await;
}

/// A `USING hnsw` index whose name another index already holds is refused as a relation name
/// already taken (`42P07`), in either order, and `IF NOT EXISTS` passes over it.
#[tokio::test]
async fn a_vector_index_name_already_held_is_a_duplicate_relation() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut c = open(&engine, ROOT).await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.v (id INT PRIMARY KEY, e VECTOR(3))",
        "CREATE TABLE v (id INT PRIMARY KEY, e VECTOR(3))",
        "CREATE TABLE t (a INT)",
        "CREATE INDEX hv ON app.v USING hnsw (e vector_l2_ops)",
        "CREATE INDEX bx ON t (a)",
    ] {
        ok(&mut c, sql).await;
    }
    refused(
        &mut c,
        "CREATE INDEX hv ON v USING hnsw (e vector_l2_ops)",
        "42P07",
    )
    .await;
    refused(&mut c, "CREATE INDEX hv ON t (a)", "42P07").await;
    refused(
        &mut c,
        "CREATE INDEX bx ON v USING hnsw (e vector_l2_ops)",
        "42P07",
    )
    .await;
    ok(
        &mut c,
        "CREATE INDEX IF NOT EXISTS hv ON v USING hnsw (e vector_l2_ops)",
    )
    .await;
    ok(&mut c, "CREATE INDEX IF NOT EXISTS hv ON t (a)").await;
}

/// `CREATE INDEX IF NOT EXISTS` looks for the name in the schema of the table it names only: an
/// index of that name in another schema does not stop it, and one in the same schema does.
#[tokio::test]
async fn create_index_if_not_exists_looks_in_the_tables_schema() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut c = open(&engine, ROOT).await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.a (x INT)",
        "CREATE TABLE a (x INT)",
        "CREATE INDEX ix ON a (x)",
        "CREATE INDEX IF NOT EXISTS ix ON app.a (x)",
        "CREATE INDEX jx ON app.a (x)",
        "CREATE INDEX IF NOT EXISTS jx ON a (x)",
        "CREATE INDEX IF NOT EXISTS ix ON a (x)",
        "CREATE INDEX IF NOT EXISTS jx ON app.a (x)",
    ] {
        ok(&mut c, sql).await;
    }
    let held = ok(
        &mut c,
        "SELECT schema, name FROM nusadb_indexes WHERE name IN ('ix', 'jx') ORDER BY 1, 2",
    )
    .await;
    let held: Vec<(String, String)> = held
        .into_iter()
        .map(|r| (r[0].clone().unwrap(), r[1].clone().unwrap()))
        .collect();
    let want: Vec<(String, String)> = [
        ("app", "ix"),
        ("app", "jx"),
        ("public", "ix"),
        ("public", "jx"),
    ]
    .iter()
    .map(|(s, n)| ((*s).to_owned(), (*n).to_owned()))
    .collect();
    assert_eq!(held, want);
}

/// A directory whose indexes repeat a name across schemas records the newer format when it is
/// opened, whatever its format file said: here one restored without that file, which an open
/// stamps with the oldest format this release writes before it finds the repeated name.
#[tokio::test]
async fn an_open_records_the_format_of_names_already_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = engine_at(&wal);
    let mut c = open(&engine, ROOT).await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (a INT)",
        "CREATE TABLE t (a INT)",
        "CREATE INDEX ia ON app.t (a)",
        "CREATE INDEX ia ON t (a)",
        "CHECKPOINT",
    ] {
        ok(&mut c, sql).await;
    }
    drop(c);
    close(engine).await;
    let mut format_file = wal.as_os_str().to_owned();
    format_file.push(".format");
    std::fs::remove_file(&format_file).unwrap();
    let engine = engine_at(&wal);
    assert_eq!(
        format_of(&wal),
        nusadb_btree::format::PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION
    );
    close(engine).await;
}
