//! `REFRESH MATERIALIZED VIEW` and `DROP MATERIALIZED VIEW` name a view the way `SELECT` and
//! `DROP VIEW` name a relation: schema-qualified or not, either part quoted, an unqualified name
//! through the session's search path. `DROP MATERIALIZED VIEW` takes a list.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, DENIED, Db, WRONG_KIND, ok, one, refused, run_as};

const NOT_FOUND: &str = "42P01";
const UNSUPPORTED: &str = "0A000";

/// A base table `sales` and a materialized view `mv` over it holding its row count.
async fn setup(root: &mut Conn) {
    ok(root, "CREATE TABLE sales (amt INT)").await;
    ok(root, "INSERT INTO sales VALUES (1)").await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW mv AS SELECT count(*) AS n FROM sales",
    )
    .await;
}

/// Add a row to `sales`, run `refresh`, and check the view counts it.
async fn refreshes(root: &mut Conn, refresh: &str, extended: bool) {
    let before: i64 = one(root, "SELECT n FROM public.mv").await.parse().unwrap();
    ok(root, "INSERT INTO sales VALUES (1)").await;
    run_as(root, refresh, extended)
        .await
        .unwrap_or_else(|code| panic!("`{refresh}` (extended: {extended}) refused with {code}"));
    let after: i64 = one(root, "SELECT n FROM public.mv").await.parse().unwrap();
    assert_eq!(after, before + 1, "`{refresh}` did not refresh the view");
}

#[tokio::test]
async fn refresh_takes_a_qualified_or_quoted_name() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for sql in [
            "REFRESH MATERIALIZED VIEW mv",
            "REFRESH MATERIALIZED VIEW public.mv",
            "REFRESH MATERIALIZED VIEW \"public\".\"mv\"",
            "REFRESH MATERIALIZED VIEW public.\"mv\"",
            "REFRESH MATERIALIZED VIEW PUBLIC.MV",
            "REFRESH MATERIALIZED VIEW public.mv WITH DATA",
        ] {
            refreshes(root, sql, extended).await;
        }
    }
}

#[tokio::test]
async fn refresh_resolves_a_bare_name_as_a_select_does() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(root, "CREATE SCHEMA app").await;
    // The default schema ends every search path, so the view is found from another schema.
    ok(root, "SET search_path TO app").await;
    refreshes(root, "REFRESH MATERIALIZED VIEW mv", false).await;
    // A table of the same name earlier on the path is what `mv` names now, as for a `SELECT`.
    ok(root, "CREATE TABLE app.mv (n INT)").await;
    assert_eq!(one(root, "SELECT count(*) FROM mv").await, "0");
    refused(root, "REFRESH MATERIALIZED VIEW mv", WRONG_KIND).await;
    refreshes(root, "REFRESH MATERIALIZED VIEW public.mv", false).await;
    ok(root, "RESET search_path").await;
    refreshes(root, "REFRESH MATERIALIZED VIEW mv", false).await;
    // A session's temporary table shadows the path.
    ok(root, "CREATE TEMP TABLE mv (n INT)").await;
    refused(root, "REFRESH MATERIALIZED VIEW mv", WRONG_KIND).await;
    refreshes(root, "REFRESH MATERIALIZED VIEW public.mv", false).await;
}

#[tokio::test]
async fn refresh_tells_a_missing_name_from_one_of_another_kind() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE TABLE app.t (a INT)").await;
    ok(root, "CREATE VIEW pv AS SELECT 1 AS a").await;
    ok(root, "CREATE VIEW app.av AS SELECT 1 AS a").await;
    for (sql, code) in [
        ("REFRESH MATERIALIZED VIEW nosuch.mv", NOT_FOUND),
        ("REFRESH MATERIALIZED VIEW app.mv", NOT_FOUND),
        ("REFRESH MATERIALIZED VIEW public.nosuch", NOT_FOUND),
        ("REFRESH MATERIALIZED VIEW public.sales", WRONG_KIND),
        ("REFRESH MATERIALIZED VIEW app.t", WRONG_KIND),
        ("REFRESH MATERIALIZED VIEW public.pv", WRONG_KIND),
        ("REFRESH MATERIALIZED VIEW pv", WRONG_KIND),
        ("REFRESH MATERIALIZED VIEW app.av", WRONG_KIND),
        ("REFRESH MATERIALIZED VIEW CONCURRENTLY mv", UNSUPPORTED),
        ("REFRESH MATERIALIZED VIEW mv WITH NO DATA", UNSUPPORTED),
        (
            "REFRESH MATERIALIZED VIEW public.nusadb_matviews",
            WRONG_KIND,
        ),
    ] {
        refused(root, sql, code).await;
    }
}

#[tokio::test]
async fn drop_takes_a_list_of_qualified_names() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        for name in ["m1", "m2", "m3"] {
            ok(
                root,
                &format!("CREATE MATERIALIZED VIEW {name} AS SELECT 1 AS a"),
            )
            .await;
        }
        run_as(root, "DROP MATERIALIZED VIEW m1, public.\"m2\"", extended)
            .await
            .unwrap();
        refused(root, "SELECT a FROM m1", NOT_FOUND).await;
        refused(root, "SELECT a FROM m2", NOT_FOUND).await;
        // A name that is missing refuses the whole statement, and drops nothing.
        assert_eq!(
            run_as(root, "DROP MATERIALIZED VIEW m3, nosuch", extended).await,
            Err(NOT_FOUND.to_owned())
        );
        assert_eq!(one(root, "SELECT a FROM m3").await, "1");
        // Unless IF EXISTS lets it pass over the missing names.
        run_as(
            root,
            "DROP MATERIALIZED VIEW IF EXISTS nosuch, public.m3, app.m4",
            extended,
        )
        .await
        .unwrap();
        refused(root, "SELECT a FROM m3", NOT_FOUND).await;
    }
}

#[tokio::test]
async fn drop_keeps_restrict_and_cascade_over_a_list() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(root, "CREATE MATERIALIZED VIEW other AS SELECT 2 AS a").await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW reads_mv AS SELECT n FROM mv",
    )
    .await;
    refused(
        root,
        "DROP MATERIALIZED VIEW other, public.mv RESTRICT",
        "2BP01",
    )
    .await;
    refused(root, "DROP MATERIALIZED VIEW other, public.mv", "2BP01").await;
    assert_eq!(one(root, "SELECT a FROM other").await, "2");
    ok(root, "DROP MATERIALIZED VIEW other, public.mv CASCADE").await;
    for view in ["other", "mv", "reads_mv"] {
        refused(root, &format!("SELECT * FROM {view}"), NOT_FOUND).await;
    }
    // A plain table or view is not dropped as a materialized view, qualified or not.
    ok(root, "CREATE VIEW pv AS SELECT 1 AS a").await;
    refused(root, "DROP MATERIALIZED VIEW public.sales", WRONG_KIND).await;
    refused(root, "DROP MATERIALIZED VIEW public.pv", WRONG_KIND).await;
}

/// Only the view's owner, or a superuser, refreshes or drops it, by any spelling of its name.
#[tokio::test]
async fn only_the_owner_refreshes_or_drops_by_a_qualified_name() {
    let mut db = Db::new().await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(&mut db.owner, "CREATE TABLE sales (amt INT)").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mv AS SELECT count(*) AS n FROM sales",
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON mv TO alice").await;
    refused(&mut db.alice, "REFRESH MATERIALIZED VIEW public.mv", DENIED).await;
    refused(&mut db.alice, "DROP MATERIALIZED VIEW public.mv", DENIED).await;
    ok(&mut db.owner, "REFRESH MATERIALIZED VIEW public.mv").await;
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW public.mv").await;
    ok(&mut db.owner, "DROP MATERIALIZED VIEW public.mv").await;
}
