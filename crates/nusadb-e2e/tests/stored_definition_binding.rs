//! A stored definition reads what its unqualified names resolved to when it was made: a view's
//! relations and the sequences it names, and the relations a row-level security policy reads. A
//! relation another role creates later, in a schema ahead of the one the definition read on some
//! search path, neither takes it over nor breaks it; a relation dropped since is not found, never
//! answered by another schema's relation of the name.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused, session};

/// `owner` makes a view over its table under a path with a shared schema first; `alice`, who may
/// create in that schema, puts a table of the name there, readable by everyone, then one of another
/// shape. Neither changes what the view reads, for its owner or for a third role it was granted to.
#[tokio::test]
async fn another_roles_relation_never_takes_a_view_over() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE reader LOGIN",
        "CREATE SCHEMA shared",
        "GRANT CREATE, USAGE ON SCHEMA shared TO owner, alice",
        "GRANT CREATE, USAGE ON SCHEMA public TO owner, alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE public.prices (item TEXT, price INT)",
        "INSERT INTO public.prices VALUES ('apple', 5)",
        "SET search_path = shared, public",
        "CREATE VIEW public.v_prices AS SELECT item, price FROM prices",
        "RESET search_path",
        "GRANT SELECT ON public.v_prices TO reader",
        "GRANT SELECT ON public.prices TO reader",
    ] {
        ok(&mut db.owner, sql).await;
    }
    let mut reader = session(&db, "reader").await;
    let read = "SELECT item || ',' || price FROM public.v_prices";
    assert_eq!(one(&mut reader, read).await, "apple,5");
    for sql in [
        "CREATE TABLE shared.prices (item TEXT, price INT)",
        "INSERT INTO shared.prices VALUES ('apple', 999)",
        "GRANT SELECT ON shared.prices TO PUBLIC",
    ] {
        ok(&mut db.alice, sql).await;
    }
    for search_path in ["public", "shared, public"] {
        ok(&mut reader, &format!("SET search_path = {search_path}")).await;
        assert_eq!(one(&mut reader, read).await, "apple,5", "{search_path}");
        ok(&mut db.owner, &format!("SET search_path = {search_path}")).await;
        assert_eq!(one(&mut db.owner, read).await, "apple,5", "{search_path}");
    }
    // Taking the grant away, or giving the name another shape, breaks nothing either.
    ok(&mut db.alice, "REVOKE SELECT ON shared.prices FROM PUBLIC").await;
    assert_eq!(one(&mut reader, read).await, "apple,5");
    for sql in [
        "DROP TABLE shared.prices",
        "CREATE TABLE shared.prices (x INT)",
        "GRANT SELECT ON shared.prices TO PUBLIC",
        "CREATE VIEW shared.v_inner AS SELECT 1 AS x",
    ] {
        ok(&mut db.alice, sql).await;
    }
    assert_eq!(one(&mut reader, read).await, "apple,5");
}

/// A relation dropped since the view was made is not found, though another schema on the path
/// holds one of the name.
#[tokio::test]
async fn a_relation_dropped_since_is_not_found_elsewhere() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE public.t (a INT, b INT)",
        "INSERT INTO public.t VALUES (20, 0)",
        "CREATE TABLE app.t (a INT)",
        "INSERT INTO app.t VALUES (99)",
        "SET search_path = app, public",
        "CREATE VIEW public.vt AS SELECT a FROM t",
        "CREATE VIEW app.vi AS SELECT a FROM t",
        "CREATE VIEW public.vo AS SELECT a FROM vi",
        "RESET search_path",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT a FROM vt").await, "99");
    assert_eq!(one(root, "SELECT a FROM vo").await, "99");
    // A column of the table of the same name elsewhere is not the views': dropping it leaves
    // them in place.
    ok(root, "ALTER TABLE public.t DROP COLUMN a CASCADE").await;
    assert_eq!(one(root, "SELECT a FROM vt").await, "99");
    // The schema's drop takes the views that read its relations, wherever they are, so none is
    // left reading a namesake made later.
    ok(root, "DROP SCHEMA app CASCADE").await;
    ok(root, "CREATE VIEW public.vi AS SELECT 7 AS a").await;
    refused(root, "SELECT a FROM vt", "42P01").await;
    refused(root, "SELECT a FROM vo", "42P01").await;
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM information_schema.views WHERE table_name IN ('vt', 'vo')"
        )
        .await,
        "0"
    );
}

/// A sequence a view's `nextval` names is the one the name resolved to when the view was made.
#[tokio::test]
async fn a_view_advances_the_sequence_it_was_made_over() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE SEQUENCE app.sq START 99",
        "CREATE SEQUENCE public.sq START 20",
        "SET search_path = app, public",
        "CREATE VIEW public.vsq AS SELECT nextval('sq') AS v",
        "RESET search_path",
        "CREATE VIEW public.vdef AS SELECT nextval('sq') AS v",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT v FROM vsq").await, "99");
    assert_eq!(one(root, "SELECT v FROM vdef").await, "20");
    ok(root, "SET search_path = app, public").await;
    assert_eq!(one(root, "SELECT v FROM vsq").await, "100");
    assert_eq!(one(root, "SELECT v FROM vdef").await, "21");
    // A temporary sequence of the name in the reading session does not stand in for it.
    ok(root, "CREATE TEMP TABLE tt (id SERIAL)").await;
    assert_eq!(one(root, "SELECT v FROM vdef").await, "22");
    // The default schema's sequence, named with its schema.
    assert_eq!(one(root, "SELECT currval('public.sq')").await, "22");
}

/// A sequence name in double quotes is bound like one without: the view keeps drawing from the
/// sequence the name meant when it was made, after another role creates one of that name in the
/// default schema. A quoted part of a qualified name is the name between its quotes.
#[tokio::test]
async fn a_quoted_sequence_name_in_a_view_is_bound_like_a_bare_one() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT CREATE, USAGE ON SCHEMA public TO alice",
        "GRANT USAGE ON SCHEMA app TO alice",
        "CREATE SEQUENCE app.\"Sq\" START 100",
        "CREATE SEQUENCE \"Pub\" START 10",
        "SET search_path = app, public",
        "CREATE VIEW public.vq AS SELECT nextval('\"Sq\"') AS v",
        "CREATE VIEW public.vp AS SELECT nextval('\"Pub\"') AS v",
        "RESET search_path",
        "GRANT SELECT ON public.vq, public.vp TO alice",
        "GRANT USAGE ON SEQUENCE app.\"Sq\", \"Pub\" TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.root, "SELECT v FROM vq").await, "100");
    assert_eq!(one(&mut db.root, "SELECT v FROM vp").await, "10");
    ok(&mut db.alice, "CREATE SEQUENCE public.\"Sq\" START 777").await;
    ok(
        &mut db.alice,
        "GRANT USAGE ON SEQUENCE public.\"Sq\" TO PUBLIC",
    )
    .await;
    assert_eq!(one(&mut db.alice, "SELECT v FROM vq").await, "101");
    assert_eq!(one(&mut db.root, "SELECT v FROM vq").await, "102");
    assert_eq!(one(&mut db.alice, "SELECT v FROM vp").await, "11");
    for (sql, want) in [
        ("SELECT nextval('app.\"Sq\"')", "103"),
        ("SELECT nextval('\"app\".\"Sq\"')", "104"),
        ("SELECT currval('\"app\".\"Sq\"')", "104"),
        ("SELECT nextval('\"Sq\"')", "777"),
        ("SELECT nextval('public.\"Sq\"')", "778"),
    ] {
        assert_eq!(one(&mut db.root, sql).await, want, "{sql}");
    }
    refused(&mut db.root, "SELECT nextval('app.\"Nope\"')", "42704").await;
}

/// The relations a row-level security policy reads are bound when the policy is made: a session
/// that puts a table of the name ahead on its own search path does not change who the policy
/// admits. A policy an earlier release made reads the default schema's relations.
#[tokio::test]
async fn a_policy_reads_what_its_names_meant_when_it_was_made() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA mine",
        "GRANT CREATE, USAGE ON SCHEMA mine TO alice",
        "CREATE TABLE acl (who TEXT)",
        "INSERT INTO acl VALUES ('owner')",
        "CREATE TABLE guarded (id INT, secret TEXT)",
        "INSERT INTO guarded VALUES (1, 's1')",
        "GRANT SELECT ON guarded TO alice",
        "GRANT SELECT ON acl TO alice",
        "ALTER TABLE guarded ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY g ON guarded FOR SELECT USING (current_user IN (SELECT who FROM acl))",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE mine.acl (who TEXT)",
        "INSERT INTO mine.acl VALUES ('alice')",
        "SET search_path = mine, public",
    ] {
        ok(&mut db.alice, sql).await;
    }
    assert!(
        ok(&mut db.alice, "SELECT id FROM public.guarded")
            .await
            .is_empty()
    );
    // ALTER POLICY that keeps the predicate keeps its binding, under any path.
    ok(&mut db.root, "SET search_path = mine, public").await;
    ok(&mut db.root, "ALTER POLICY g ON guarded TO PUBLIC").await;
    assert!(
        ok(&mut db.alice, "SELECT id FROM public.guarded")
            .await
            .is_empty()
    );
    // Without a record, as an earlier release left it, the policy reads the default schema.
    ok(&mut db.root, "RESET search_path").await;
    ok(&mut db.root, "DELETE FROM nusadb_policy_bindings").await;
    assert!(
        ok(&mut db.alice, "SELECT id FROM public.guarded")
            .await
            .is_empty()
    );
}

/// A policy without a binding record, as an earlier release left it, reads the relations of the
/// default schema, not the ones a reader's path puts first: each check is a statement the reading
/// session has not answered before, so the policy is evaluated for it.
#[tokio::test]
async fn a_policy_without_a_record_reads_the_default_schema() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA mine",
        "GRANT CREATE, USAGE ON SCHEMA mine TO alice",
        "CREATE TABLE acl (who TEXT)",
        "INSERT INTO acl VALUES ('owner')",
        "CREATE TABLE guarded (id INT, secret TEXT)",
        "INSERT INTO guarded VALUES (1, 's1')",
        "GRANT SELECT ON guarded, acl TO alice",
        "ALTER TABLE guarded ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY g ON guarded FOR SELECT USING (current_user IN (SELECT who FROM acl))",
        "DELETE FROM nusadb_policy_bindings",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE mine.acl (who TEXT)",
        "INSERT INTO mine.acl VALUES ('alice')",
        "SET search_path = mine, public",
    ] {
        ok(&mut db.alice, sql).await;
    }
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) FROM public.guarded").await,
        "0"
    );
    ok(&mut db.root, "INSERT INTO acl VALUES ('alice')").await;
    assert_eq!(
        one(&mut db.alice, "SELECT count(*) AS n FROM public.guarded").await,
        "1"
    );
}

/// A policy made under a path that puts another schema first reads that schema's table for every
/// reader, whatever the reader's own path holds.
#[tokio::test]
async fn a_policy_binds_the_schema_its_path_gave_it() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT USAGE ON SCHEMA app TO alice",
        "CREATE TABLE app.allow (who TEXT)",
        "INSERT INTO app.allow VALUES ('alice')",
        "CREATE TABLE allow (who TEXT)",
        "INSERT INTO allow VALUES ('nobody')",
        "CREATE TABLE app.doc (id INT)",
        "INSERT INTO app.doc VALUES (1)",
        "GRANT SELECT ON app.doc, app.allow, allow TO alice",
        "ALTER TABLE app.doc ENABLE ROW LEVEL SECURITY",
        "SET search_path = app, public",
        "CREATE POLICY d ON doc FOR SELECT USING (current_user IN (SELECT who FROM allow))",
        "RESET search_path",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.alice, "SELECT id FROM app.doc").await, "1");
    ok(&mut db.alice, "SET search_path = public, app").await;
    assert_eq!(one(&mut db.alice, "SELECT id FROM app.doc").await, "1");
}

/// A SQL function a view calls resolves its body's names as they were when the function was made,
/// wherever it is called; the arguments the view passes it are the view's own text, bound with it.
#[tokio::test]
async fn a_view_binds_what_it_passes_a_function_not_the_functions_body() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE public.t (a INT)",
        "INSERT INTO public.t VALUES (20)",
        "CREATE FUNCTION biggest() RETURNS INT LANGUAGE SQL AS $$ SELECT (SELECT max(a) FROM t) $$",
        "CREATE FUNCTION same(x INT) RETURNS INT LANGUAGE SQL AS $$ SELECT x $$",
        "CREATE VIEW vf AS SELECT biggest() AS m",
        "CREATE VIEW vg AS SELECT same((SELECT max(a) FROM t)) AS m",
        "CREATE TABLE app.t (a INT)",
        "INSERT INTO app.t VALUES (99)",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT m FROM public.vf").await, "20");
    ok(root, "SET search_path = app, public").await;
    assert_eq!(one(root, "SELECT m FROM public.vf").await, "20");
    assert_eq!(one(root, "SELECT biggest()").await, "20");
    assert_eq!(one(root, "SELECT m FROM public.vg").await, "20");
}
