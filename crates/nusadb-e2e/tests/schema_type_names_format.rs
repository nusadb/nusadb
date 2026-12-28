//! A database whose catalogs file a type, a domain or a materialized view in a schema other than
//! the default one is in a data format earlier releases refuse: they would read those catalogs as
//! naming default-schema objects only, and would resolve the type names of views and policies
//! through the reader's search path. A database that never held such an object keeps the format
//! earlier releases open.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic/indexing over linear protocol scripts"
)]

mod wire_session;

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_btree::format::{
    PLAIN_FORMAT_VERSION, PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION, read_format,
};
use nusadb_core::StorageEngine;
use wire_session::{ROOT, ok, one, open};

/// Run `script` as the superuser on a durable database at `wal`, close it, and return its data
/// format.
async fn format_after(wal: &Path, script: &[&str]) -> u32 {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(wal).unwrap());
    let mut root = open(&engine, ROOT).await;
    for sql in script {
        ok(&mut root, sql).await;
    }
    close(root, engine).await;
    read_format(wal).unwrap().unwrap()
}

/// End the session and wait for its server task to let go of the engine, then close it.
async fn close(conn: wire_session::Conn, engine: Arc<dyn StorageEngine>) {
    drop(conn);
    for _ in 0..1000 {
        if Arc::strong_count(&engine) == 1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the session did not end");
}

#[tokio::test]
async fn default_schema_types_and_views_keep_the_format() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let format = format_after(
        &wal,
        &[
            "CREATE SCHEMA app",
            "CREATE TYPE mood AS ENUM ('calm', 'busy')",
            "CREATE TYPE pair AS (a INT, b INT)",
            "CREATE DOMAIN pos AS INT CHECK (VALUE > 0)",
            "CREATE TABLE app.t (m mood, p pos)",
            "INSERT INTO app.t VALUES ('busy', 3)",
            "CREATE VIEW app.v AS SELECT m FROM app.t WHERE m = 'busy'::mood",
            "CREATE MATERIALIZED VIEW public.mv AS SELECT m FROM app.t",
            "ALTER TABLE app.t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON app.t USING (m <> 'calm'::mood)",
        ],
    )
    .await;
    assert_eq!(format, PLAIN_FORMAT_VERSION);
}

#[tokio::test]
async fn a_type_domain_or_materialized_view_in_another_schema_raises_the_format() {
    for made in [
        "CREATE TYPE app.mood AS ENUM ('calm', 'busy')",
        "CREATE TYPE app.pair AS (a INT, b INT)",
        "CREATE DOMAIN app.pos AS INT CHECK (VALUE > 0)",
        "CREATE MATERIALIZED VIEW app.mv AS SELECT 1 AS x",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        let format = format_after(&wal, &["CREATE SCHEMA app", made]).await;
        assert_eq!(format, PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION, "{made}");
    }
}

#[tokio::test]
async fn a_raised_database_reopens_with_its_objects_and_keeps_its_format() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let format = format_after(
        &wal,
        &[
            "CREATE SCHEMA app",
            "CREATE TYPE app.mood AS ENUM ('calm', 'busy')",
            "CREATE TABLE public.t (m app.mood)",
            "INSERT INTO public.t VALUES ('busy'), ('calm')",
            "SET search_path = app, public",
            "CREATE VIEW public.v AS SELECT count(*) AS n FROM t WHERE m = 'busy'::mood",
        ],
    )
    .await;
    assert_eq!(format, PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION);
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&wal).unwrap());
    let mut root = open(&engine, ROOT).await;
    assert_eq!(one(&mut root, "SELECT n FROM public.v").await, "1");
    // The marker table is the engine's, not a table anyone sees.
    assert_eq!(
        one(
            &mut root,
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_name = 'nusadb_schema_type_names'"
        )
        .await,
        "0"
    );
    close(root, engine).await;
    assert_eq!(
        read_format(&wal).unwrap(),
        Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
    );
}
