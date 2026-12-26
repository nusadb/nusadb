//! A column's dependents are the objects that read the column's table, not every object whose text
//! spells the table's bare name: a view or materialized view over a same-named table of another
//! schema is neither refused for nor dropped with a column of this one, and every object that does
//! read this table, by its qualified name, through the search path or through a view, still is.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused};

/// Two roles each own a table `t`, in `app` and in `public`; the second role's view and
/// materialized view over `public.t` are not dependents of `app.t`'s column, so the first role
/// can neither refuse them nor drop them, while they still hold up the column of `public.t`.
#[tokio::test]
async fn a_view_over_a_namesake_in_another_schema_is_no_dependent() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT CREATE, USAGE ON SCHEMA app TO owner",
        "GRANT CREATE ON SCHEMA public TO owner",
        "GRANT CREATE ON SCHEMA public TO alice",
    ] {
        ok(root, sql).await;
    }
    let owner = &mut db.owner;
    ok(owner, "CREATE TABLE app.t (a INT, b INT)").await;
    let alice = &mut db.alice;
    for sql in [
        "CREATE TABLE t (a INT, b INT)",
        "INSERT INTO t VALUES (1, 2)",
        "CREATE VIEW v1 AS SELECT b FROM t",
        "CREATE MATERIALIZED VIEW mv1 AS SELECT b FROM t",
    ] {
        ok(alice, sql).await;
    }
    // The owner of `app.t` drops its column: alice's objects read another table.
    ok(owner, "ALTER TABLE app.t DROP COLUMN b").await;
    assert_eq!(one(alice, "SELECT b FROM v1").await, "2");
    assert_eq!(one(alice, "SELECT b FROM mv1").await, "2");
    ok(owner, "ALTER TABLE app.t ADD COLUMN b INT").await;
    ok(owner, "ALTER TABLE app.t DROP COLUMN b CASCADE").await;
    assert_eq!(one(alice, "SELECT b FROM v1").await, "2");
    ok(alice, "REFRESH MATERIALIZED VIEW mv1").await;
    assert_eq!(one(alice, "SELECT b FROM mv1").await, "2");
    // Alice's own column is still held up by them, and CASCADE takes exactly them.
    refused(alice, "ALTER TABLE t DROP COLUMN b", "2BP01").await;
    ok(alice, "ALTER TABLE t DROP COLUMN b CASCADE").await;
    refused(alice, "SELECT * FROM v1", "42P01").await;
    refused(alice, "SELECT * FROM mv1", "42P01").await;
    assert_eq!(one(alice, "SELECT a FROM t").await, "1");
    // The same holds for a rename, which refuses only for a text that names this table's column.
    ok(owner, "ALTER TABLE app.t ADD COLUMN b INT").await;
    ok(alice, "ALTER TABLE t ADD COLUMN b INT").await;
    ok(alice, "CREATE VIEW v1 AS SELECT b FROM t").await;
    ok(owner, "ALTER TABLE app.t RENAME COLUMN b TO c").await;
    refused(alice, "ALTER TABLE t RENAME COLUMN b TO c", "2BP01").await;
    assert_eq!(one(alice, "SELECT count(*) FROM v1").await, "1");
}

/// Every way a definition reaches the table counts: a qualified name, an unqualified name resolved
/// through the schema the view is in, a view over a view, a materialized view's record, and a
/// policy or trigger on another table that reads it. Each is judged against the table it reaches,
/// not the one that shares its name.
#[tokio::test]
async fn dependents_are_found_through_every_way_of_reading_the_table() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (a INT, b INT)",
        "CREATE TABLE t (a INT, b INT)",
        "CREATE TABLE u (x INT)",
        "INSERT INTO app.t VALUES (1, 10)",
        "INSERT INTO t VALUES (1, 20)",
        // Qualified: reads app.t.
        "CREATE VIEW vq AS SELECT b FROM app.t",
        // In schema app, unqualified: resolves through the creator's search path, so public.t.
        "CREATE VIEW app.va AS SELECT b FROM t",
        // In public, unqualified: public.t.
        "CREATE VIEW vp AS SELECT b FROM t",
        // Over a view.
        "CREATE VIEW vv AS SELECT b FROM vq",
        "CREATE VIEW vpp AS SELECT b FROM vp",
        // Materialized views record what they read; this one is made in app, the current schema.
        "SET search_path = app, public",
        "CREATE MATERIALIZED VIEW ma AS SELECT b FROM t",
        "RESET search_path",
        "CREATE MATERIALIZED VIEW mp AS SELECT b FROM t",
        "CREATE MATERIALIZED VIEW mq AS SELECT b FROM app.t",
        // A policy and a trigger on another table reading one of the two.
        "CREATE POLICY pa ON u USING (EXISTS (SELECT 1 FROM app.t AS at WHERE at.b = u.x))",
        "CREATE POLICY pp ON u USING (EXISTS (SELECT 1 FROM t WHERE t.b = u.x))",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT b FROM app.ma").await, "10");
    assert_eq!(one(root, "SELECT b FROM mp").await, "20");
    // Without CASCADE each table's column is refused for, naming one of its own dependents.
    refused(root, "ALTER TABLE app.t DROP COLUMN b", "2BP01").await;
    refused(root, "ALTER TABLE t DROP COLUMN b", "2BP01").await;
    // With CASCADE, app.t's column takes vq, vv, app.ma, mq and the policy pa: nothing of
    // public.t's.
    ok(root, "ALTER TABLE app.t DROP COLUMN b CASCADE").await;
    for gone in ["vq", "vv", "app.ma", "mq"] {
        refused(root, &format!("SELECT * FROM {gone}"), "42P01").await;
    }
    for kept in ["vp", "vpp", "mp", "app.va"] {
        assert_eq!(
            one(root, &format!("SELECT b FROM {kept}")).await,
            "20",
            "{kept}"
        );
    }
    refused(root, "DROP POLICY pa ON u", "42704").await;
    // Then public.t's column takes the rest.
    ok(root, "ALTER TABLE t DROP COLUMN b CASCADE").await;
    for gone in ["vp", "vpp", "mp", "app.va"] {
        refused(root, &format!("SELECT * FROM {gone}"), "42P01").await;
    }
    refused(root, "DROP POLICY pp ON u", "42704").await;
}

/// The session's own `search_path` and temporary tables decide which table a statement names,
/// never which definitions depend on it: a view in `public` over `public.t` is a dependent of that
/// table whatever the session resolves `t` to, and no dependent of a table that merely shadows it.
#[tokio::test]
async fn the_sessions_resolution_does_not_change_whose_dependents_they_are() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (a INT, b INT)",
        "CREATE TABLE t (a INT, b INT)",
        "INSERT INTO t VALUES (1, 20)",
        "CREATE VIEW vp AS SELECT b FROM t",
        "CREATE MATERIALIZED VIEW mp AS SELECT b FROM t",
        // With app first on the path, `t` is app.t: its column has no dependents.
        "SET search_path = app, public",
        "ALTER TABLE t DROP COLUMN b",
    ] {
        ok(root, sql).await;
    }
    // Named outright, public.t's column still has them. (A plain view's body is read through
    // the reader's own search path, so vp is read with the default one.)
    refused(root, "ALTER TABLE public.t DROP COLUMN b", "2BP01").await;
    ok(root, "RESET search_path").await;
    assert_eq!(one(root, "SELECT b FROM vp").await, "20");
    // A temporary table shadowing public.t: its column has no dependents, and dropping it leaves
    // the views; public.t's column is still held up.
    ok(root, "CREATE TEMP TABLE t (a INT, b INT)").await;
    ok(root, "ALTER TABLE t DROP COLUMN b").await;
    refused(root, "ALTER TABLE public.t DROP COLUMN b", "2BP01").await;
    assert_eq!(one(root, "SELECT b FROM mp").await, "20");
    ok(root, "DROP TABLE t").await;
    assert_eq!(one(root, "SELECT b FROM vp").await, "20");
    ok(root, "ALTER TABLE t DROP COLUMN b CASCADE").await;
    refused(root, "SELECT * FROM vp", "42P01").await;
    refused(root, "SELECT * FROM mp", "42P01").await;
}
