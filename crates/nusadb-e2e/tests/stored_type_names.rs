//! The type names of a stored definition mean the types they named when it was made.
//!
//! A view, a row-level security policy and a materialized view keep their text and analyze it
//! again where they are used. An unqualified type name in that text is bound, when the definition
//! is made, to the schema of the type it resolved to, as its relation names are: the search path of
//! the session reading, refreshing or writing never puts another type of the name in its place. A
//! definition an earlier release made, which has no record, means the default schema's types, the
//! only ones it could name. A column default, a generated column and a trigger's `WHEN` are stored
//! with each type they name by name alone written with the schema their declaration found it in.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic/indexing over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one};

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

/// A column default, a generated column and a trigger's `WHEN` mean the types their declaration
/// found through its session's search path, whatever path the session writing the row has.
#[tokio::test]
async fn defaults_and_trigger_conditions_keep_the_types_their_declaration_found() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TYPE mood AS ENUM ('sad', 'calm')",
        "CREATE TYPE app.mood AS ENUM ('calm', 'sad')",
        "CREATE TABLE fired (id INT)",
        "CREATE FUNCTION note() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO fired VALUES (NEW.id); RETURN NEW; END $$",
        // Declared with the default schema first: its mood, where 'calm' > 'sad'.
        "CREATE TABLE tw (id INT, m mood DEFAULT 'calm'::mood, \
         up BOOLEAN GENERATED ALWAYS AS ('calm'::mood > 'sad'::mood) STORED)",
        "CREATE TRIGGER tg BEFORE INSERT ON tw FOR EACH ROW \
         WHEN ('calm'::mood > 'sad'::mood) EXECUTE FUNCTION note()",
        // Declared with app first: app's mood, where 'calm' < 'sad'.
        "SET search_path = app, public",
        "CREATE TABLE public.tx (id INT, m mood DEFAULT 'sad'::mood, \
         up BOOLEAN GENERATED ALWAYS AS ('calm'::mood > 'sad'::mood) STORED)",
        "CREATE TRIGGER tg2 BEFORE INSERT ON public.tx FOR EACH ROW \
         WHEN ('calm'::mood < 'sad'::mood) EXECUTE FUNCTION note()",
        "INSERT INTO tw (id) VALUES (1)",
        "INSERT INTO public.tx (id) VALUES (2)",
        "SET search_path = public",
        "INSERT INTO public.tx (id) VALUES (3)",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT CAST(up AS TEXT) FROM tw").await, "true");
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM tw WHERE m = 'calm'::public.mood"
        )
        .await,
        "1"
    );
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM public.tx WHERE NOT up AND m = 'sad'::app.mood"
        )
        .await,
        "2"
    );
    // Both triggers fired for every row.
    assert_eq!(one(root, "SELECT count(*) FROM fired").await, "3");
    // The stored default names the schema its type was found in.
    assert_eq!(
        one(
            root,
            "SELECT column_default FROM information_schema.columns \
             WHERE table_name = 'tx' AND column_name = 'm'"
        )
        .await,
        "'sad'::app.mood"
    );
    assert_eq!(
        one(
            root,
            "SELECT column_default FROM information_schema.columns \
             WHERE table_name = 'tw' AND column_name = 'm'"
        )
        .await,
        "'calm'::mood"
    );
}

/// A generated column declared with another schema's type of the name first on the path computes
/// what the declaring session computes, also for a column added or a default set later.
#[tokio::test]
async fn a_generated_column_computes_what_its_declaring_session_reads() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TYPE app.lvl AS ENUM ('high', 'low')",
        "CREATE TYPE public.lvl AS ENUM ('low', 'high')",
        "SET search_path = app, public",
        "CREATE TABLE public.gt (k INT, \
         c BOOLEAN GENERATED ALWAYS AS ('high'::lvl < 'low'::lvl) STORED)",
        "INSERT INTO public.gt (k) VALUES (1)",
        "ALTER TABLE public.gt ADD COLUMN g BOOLEAN \
         GENERATED ALWAYS AS ('high'::lvl < 'low'::lvl) STORED",
        "ALTER TABLE public.gt ADD COLUMN d lvl DEFAULT 'high'::lvl",
        "ALTER TABLE public.gt ALTER COLUMN d SET DEFAULT 'low'::lvl",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(
        one(root, "SELECT CAST('high'::lvl < 'low'::lvl AS TEXT)").await,
        "true"
    );
    ok(root, "SET search_path = public").await;
    ok(root, "INSERT INTO public.gt (k) VALUES (2)").await;
    assert_eq!(
        one(root, "SELECT count(*) FROM public.gt WHERE c AND g").await,
        "2"
    );
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM public.gt WHERE d = 'high'::app.lvl"
        )
        .await,
        "1"
    );
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM public.gt WHERE d = 'low'::app.lvl"
        )
        .await,
        "1"
    );
}

/// Under the default search path, a role with a schema of its own name makes an unqualified type
/// there, and a column default naming it by name alone is accepted and keeps it.
#[tokio::test]
async fn a_default_names_a_type_made_in_the_roles_own_schema() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA alice",
        "GRANT USAGE, CREATE ON SCHEMA alice TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    for sql in [
        "CREATE TYPE mood3 AS ENUM ('a', 'b')",
        "CREATE TABLE tq (m mood3 DEFAULT 'a'::mood3)",
        "INSERT INTO tq DEFAULT VALUES",
    ] {
        ok(alice, sql).await;
    }
    assert_eq!(
        one(alice, "SELECT count(*) FROM tq WHERE m = 'a'::mood3").await,
        "1"
    );
    assert_eq!(
        one(
            alice,
            "SELECT column_default FROM information_schema.columns \
             WHERE table_name = 'tq' AND column_name = 'm'"
        )
        .await,
        "'a'::alice.mood3"
    );
}
