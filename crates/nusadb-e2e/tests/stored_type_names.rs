//! The type names of a stored definition mean the types they named when it was made.
//!
//! A view, a row-level security policy and a materialized view keep their text and analyze it
//! again where they are used. An unqualified type name in that text is bound, when the definition
//! is made, to the schema of the type it resolved to, as its relation names are: the search path of
//! the session reading, refreshing or writing never puts another type of the name in its place. A
//! definition an earlier release made, which has no record, means the default schema's types, the
//! only ones it could name. A column default, a generated column and a trigger's `WHEN` read a bare
//! type name as the default schema's, where they are declared and where they are used.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic/indexing over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused};

/// Another role's type of the name, first on its search path, does not change what a policy
/// lets it read.
#[tokio::test]
async fn a_policy_reads_the_type_it_was_made_with() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA alice",
        "GRANT USAGE, CREATE ON SCHEMA alice TO alice",
        "CREATE TYPE lvl AS ENUM ('low', 'high')",
        "CREATE TABLE secrets (id INT, body TEXT)",
        "INSERT INTO secrets VALUES (1, 'a'), (2, 'b')",
        "ALTER TABLE secrets ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY gate ON secrets FOR SELECT TO alice USING ('high'::lvl < 'low'::lvl)",
        "GRANT SELECT ON secrets TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    assert_eq!(one(alice, "SELECT count(*) FROM secrets").await, "0");
    ok(alice, "CREATE TYPE alice.lvl AS ENUM ('high', 'low')").await;
    // The default path starts with the role's own schema.
    assert_eq!(one(alice, "SELECT count(*) FROM secrets").await, "0");
    ok(alice, "SET search_path = alice, public").await;
    assert_eq!(one(alice, "SELECT count(*) FROM secrets").await, "0");
    assert_eq!(one(alice, "SELECT 'high'::lvl < 'low'::lvl").await, "true");
    // Under the default path the role's own schema is the current one, where an unqualified
    // type is made.
    ok(alice, "RESET search_path").await;
    ok(alice, "CREATE TYPE own AS ENUM ('x')").await;
    assert_eq!(one(alice, "SELECT 'x'::alice.own").await, "x");
}

/// A policy made under a search path that finds a type outside the default schema keeps reading
/// that type, whoever reads under whatever path.
#[tokio::test]
async fn a_policy_made_under_a_path_keeps_that_paths_type() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT USAGE ON SCHEMA app TO alice",
        "CREATE TYPE app.lvl AS ENUM ('low', 'high')",
        "CREATE TYPE lvl AS ENUM ('high', 'low')",
        "CREATE TABLE secrets (id INT, body TEXT)",
        "INSERT INTO secrets VALUES (1, 'a'), (2, 'b')",
        "ALTER TABLE secrets ENABLE ROW LEVEL SECURITY",
        "SET search_path = app, public",
        "CREATE POLICY gate ON secrets FOR SELECT TO alice USING ('low'::lvl < 'high'::lvl)",
        "RESET search_path",
        "GRANT SELECT ON secrets TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    assert_eq!(one(alice, "SELECT count(*) FROM secrets").await, "2");
    ok(alice, "SET search_path = public").await;
    assert_eq!(one(alice, "SELECT count(*) FROM secrets").await, "2");
}

/// A view reads the types it named when it was made, whatever the search path of the session
/// reading it finds first, and those of an earlier release's view are the default schema's.
#[tokio::test]
async fn a_view_reads_the_types_it_was_made_with() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TYPE mood AS ENUM ('sad', 'calm')",
        "CREATE TABLE t (m mood)",
        "INSERT INTO t VALUES ('calm')",
        "CREATE VIEW v AS SELECT 1 AS x WHERE 'calm'::mood > 'sad'::mood",
        "CREATE VIEW vc AS SELECT count(*) AS n FROM t WHERE m = 'calm'::mood",
        "CREATE SCHEMA app",
        "CREATE TYPE app.mood AS ENUM ('calm', 'busy', 'sad')",
        "SET search_path = app, public",
        // Made under this path: `mood` is app.mood.
        "CREATE VIEW app.va AS SELECT 'busy'::mood AS m",
        "CREATE VIEW app.vb AS SELECT 1 AS x WHERE 'calm'::mood < 'sad'::mood",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT count(*) FROM v").await, "1");
    assert_eq!(one(root, "SELECT n FROM vc").await, "1");
    assert_eq!(one(root, "SELECT count(*) FROM app.vb").await, "1");
    ok(root, "RESET search_path").await;
    assert_eq!(one(root, "SELECT m FROM app.va").await, "busy");
    assert_eq!(one(root, "SELECT count(*) FROM app.vb").await, "1");
    // An earlier release's view has no record: its type names are the default schema's.
    for sql in [
        "CREATE VIEW ve AS SELECT 1 AS x WHERE 'calm'::mood > 'sad'::mood",
        "DELETE FROM nusadb_view_search_paths",
        "SET search_path = app, public",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT count(*) FROM ve").await, "1");
    assert_eq!(one(root, "SELECT count(*) FROM v").await, "1");
}

/// A materialized view refreshes and is kept with the types its creation found, not with a type
/// of the name made later earlier on the search path it was made under, nor with the base table's
/// schema.
#[tokio::test]
async fn a_materialized_view_keeps_the_types_its_creation_found() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TYPE mood AS ENUM ('sad', 'calm')",
        "CREATE TYPE app.tone AS ENUM ('calm', 'busy')",
        "CREATE TABLE tb (id INT PRIMARY KEY)",
        "INSERT INTO tb VALUES (1)",
        "SET search_path = app, public",
        "CREATE MATERIALIZED VIEW public.mm AS SELECT 'calm'::mood > 'sad'::mood AS b",
        "CREATE MATERIALIZED VIEW public.mi WITH (incremental = true) AS \
         SELECT id, 'busy'::tone AS t FROM tb",
        "RESET search_path",
        // Made later, first on the path the views were made under.
        "CREATE TYPE app.mood AS ENUM ('calm', 'sad')",
        "REFRESH MATERIALIZED VIEW mm",
        "INSERT INTO tb VALUES (2)",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT b FROM mm").await, "true");
    assert_eq!(one(root, "SELECT count(*) FROM mi").await, "2");
    ok(root, "REFRESH MATERIALIZED VIEW mi").await;
    assert_eq!(
        one(root, "SELECT count(*) FROM mi WHERE t = 'busy'::app.tone").await,
        "2"
    );
    // Renamed, it keeps them.
    ok(root, "ALTER MATERIALIZED VIEW mi RENAME TO mi2").await;
    ok(root, "INSERT INTO tb VALUES (3)").await;
    ok(root, "REFRESH MATERIALIZED VIEW mi2").await;
    assert_eq!(one(root, "SELECT count(*) FROM mi2").await, "3");
}

/// A column default, a generated column and a trigger's `WHEN` read a bare type name as the
/// default schema's: one the declaring session's path finds elsewhere is refused there, and a
/// writer's path plays no part.
#[tokio::test]
async fn defaults_and_trigger_conditions_read_the_default_schemas_types() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TYPE mood AS ENUM ('sad', 'calm')",
        "CREATE TYPE app.tone AS ENUM ('calm', 'busy')",
        "CREATE TYPE app.mood AS ENUM ('calm', 'sad')",
        "CREATE TABLE tw (id INT, m mood DEFAULT 'calm'::mood, \
         up BOOLEAN GENERATED ALWAYS AS ('calm'::mood > 'sad'::mood) STORED)",
        "CREATE TABLE fired (id INT)",
        "CREATE FUNCTION note() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO fired VALUES (NEW.id); RETURN NEW; END $$",
        "CREATE TRIGGER tg BEFORE INSERT ON tw FOR EACH ROW \
         WHEN ('calm'::mood > 'sad'::mood) EXECUTE FUNCTION note()",
        "SET search_path = app, public",
        "INSERT INTO tw (id) VALUES (1)",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT CAST(up AS TEXT) FROM tw").await, "true");
    assert_eq!(one(root, "SELECT count(*) FROM fired").await, "1");
    // The declaring session's path finds app.tone, which a default does not read.
    refused(
        root,
        "CREATE TABLE app.d (t app.tone DEFAULT 'busy'::tone)",
        "42704",
    )
    .await;
    ok(
        root,
        "CREATE TABLE app.d (t app.tone DEFAULT 'busy'::app.tone)",
    )
    .await;
    ok(root, "INSERT INTO app.d DEFAULT VALUES").await;
    assert_eq!(one(root, "SELECT t FROM app.d").await, "busy");
    refused(
        root,
        "CREATE TRIGGER tg2 BEFORE INSERT ON tw FOR EACH ROW \
         WHEN ('busy'::tone IS NOT NULL) EXECUTE FUNCTION note()",
        "42704",
    )
    .await;
}
