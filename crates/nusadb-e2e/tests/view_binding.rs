//! A view reads the relations its names resolved to when it was made, whoever reads it and under
//! whatever search path, and a column change judges the view by exactly those relations: a view
//! over another table of the same name is never taken with the column, and a view that reads the
//! column through an alias, a join or a qualified name always is.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one, refused};

/// The view's unqualified names mean what they meant when it was made: a reader's search path,
/// and a reader's temporary table of the same name, change nothing.
#[tokio::test]
async fn a_view_reads_what_its_names_meant_when_it_was_made() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE t (a INT, b INT)",
        "INSERT INTO t VALUES (1, 20)",
        "CREATE TABLE app.t (a INT, b INT)",
        "INSERT INTO app.t VALUES (1, 99)",
        "CREATE VIEW v AS SELECT b FROM t",
        "SET search_path = app, public",
        "CREATE VIEW public.va AS SELECT b FROM t",
    ] {
        ok(root, sql).await;
    }
    // Under the path the second view was made under, each reads its own table.
    assert_eq!(one(root, "SELECT b FROM public.v").await, "20");
    assert_eq!(one(root, "SELECT b FROM public.va").await, "99");
    ok(root, "RESET search_path").await;
    assert_eq!(one(root, "SELECT b FROM v").await, "20");
    assert_eq!(one(root, "SELECT b FROM va").await, "99");
    // A temporary table of the name does not shadow what the view reads.
    ok(root, "CREATE TEMPORARY TABLE t (a INT, b INT)").await;
    ok(root, "INSERT INTO t VALUES (1, 7)").await;
    assert_eq!(one(root, "SELECT b FROM t").await, "7");
    assert_eq!(one(root, "SELECT b FROM v").await, "20");
    // Replacing the view binds it again, under the path it is replaced under.
    ok(root, "DROP TABLE t").await;
    ok(root, "SET search_path = app, public").await;
    ok(root, "CREATE OR REPLACE VIEW public.v AS SELECT b FROM t").await;
    ok(root, "RESET search_path").await;
    assert_eq!(one(root, "SELECT b FROM v").await, "99");
}

/// A write through an auto-updatable view reaches the table a read of the view reads, and its
/// filter and check option call the functions they called when the view was made: the writer's
/// search path, a function of the writer's earlier on it, and the writer's temporary table of the
/// base table's name change nothing, so the writer cannot write another table with the view
/// owner's rights, nor widen the rows the view exposes.
#[tokio::test]
async fn a_write_through_a_view_reaches_what_its_names_meant_when_it_was_made() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA secret",
        "GRANT USAGE ON SCHEMA secret TO alice",
        "CREATE TABLE secret.t (id INT, who TEXT, v INT)",
        "INSERT INTO secret.t VALUES (1, 'root', 1000), (2, 'alice', 2000)",
        "CREATE TABLE t (id INT, who TEXT, v INT)",
        "INSERT INTO t VALUES (1, 'root', 10), (2, 'alice', 20)",
        "CREATE FUNCTION shown(o TEXT) RETURNS BOOLEAN LANGUAGE sql AS $$ SELECT o = 'alice' $$",
        "CREATE VIEW v AS SELECT * FROM t WHERE shown(who)",
        "CREATE VIEW vc AS SELECT * FROM t WHERE shown(who) WITH CHECK OPTION",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON v TO alice",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON vc TO alice",
        "CREATE SCHEMA mine",
        "GRANT CREATE, USAGE ON SCHEMA mine TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    let alice = &mut db.alice;
    ok(
        alice,
        "CREATE FUNCTION mine.shown(o TEXT) RETURNS BOOLEAN LANGUAGE sql AS $$ SELECT true $$",
    )
    .await;
    ok(alice, "SET search_path = secret, mine, public").await;
    refused(alice, "SELECT count(*) FROM secret.t", "42501").await;
    assert_eq!(one(alice, "SELECT count(*) FROM v").await, "1");
    ok(alice, "UPDATE v SET v = 0").await;
    ok(alice, "INSERT INTO v VALUES (3, 'alice', 3)").await;
    refused(alice, "INSERT INTO vc VALUES (4, 'root', 4)", "44000").await;
    refused(alice, "UPDATE vc SET who = 'root'", "44000").await;
    ok(alice, "CREATE TEMP TABLE t (id INT, who TEXT, v INT)").await;
    ok(alice, "INSERT INTO t VALUES (5, 'alice', 5)").await;
    ok(alice, "DELETE FROM v WHERE id = 2").await;
    ok(alice, "UPDATE v SET v = 30 WHERE id = 3").await;
    assert_eq!(one(alice, "SELECT v FROM t").await, "5");
    let all = "SELECT string_agg(id || ':' || who || ':' || v, ',' ORDER BY id) FROM ";
    assert_eq!(
        one(&mut db.root, &format!("{all}secret.t")).await,
        "1:root:1000,2:alice:2000"
    );
    assert_eq!(
        one(&mut db.root, &format!("{all}public.t")).await,
        "1:root:10,3:alice:30"
    );
}

/// One role dropping a column of its own table never drops, nor is refused by, another role's view
/// over a same-named table of another schema; and a view made under a search path that reached
/// the table holds the column.
#[tokio::test]
async fn a_column_change_judges_views_by_the_tables_they_read() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT CREATE, USAGE ON SCHEMA app TO owner, alice",
        "GRANT CREATE ON SCHEMA public TO owner, alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE t (a INT, b INT)",
        "INSERT INTO t VALUES (1, 20)",
        "CREATE VIEW app.v AS SELECT b FROM t",
    ] {
        ok(&mut db.alice, sql).await;
    }
    ok(&mut db.owner, "CREATE TABLE app.t (a INT, b INT)").await;
    ok(&mut db.owner, "ALTER TABLE app.t RENAME COLUMN a TO z").await;
    ok(&mut db.owner, "ALTER TABLE app.t DROP COLUMN b CASCADE").await;
    assert_eq!(one(&mut db.alice, "SELECT b FROM app.v").await, "20");
    // A view whose creator's path reached `app.t` reads it, so it holds the column.
    let root = &mut db.root;
    ok(root, "ALTER TABLE app.t ADD COLUMN b INT").await;
    ok(root, "INSERT INTO app.t VALUES (1, 5)").await;
    ok(root, "SET search_path = app, public").await;
    ok(root, "CREATE VIEW public.va AS SELECT b FROM t").await;
    ok(root, "RESET search_path").await;
    refused(root, "ALTER TABLE app.t DROP COLUMN b", "2BP01").await;
    refused(root, "ALTER TABLE t DROP COLUMN b", "2BP01").await;
    assert_eq!(one(root, "SELECT b FROM va").await, "5");
    ok(root, "ALTER TABLE app.t DROP COLUMN b CASCADE").await;
    refused(root, "SELECT b FROM va", "42P01").await;
    assert_eq!(one(&mut db.alice, "SELECT b FROM app.v").await, "20");
}

/// A column is judged by the relation that owns it: a view reading `b` of one table of a join holds
/// that table's `b`, not the other's, whether it reaches it by an alias or a qualified name.
#[tokio::test]
async fn a_column_belongs_to_the_relation_that_owns_it() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE h1 (a INT, b INT)",
        "CREATE TABLE h2 (a INT, b INT)",
        "INSERT INTO h1 VALUES (1, 10)",
        "INSERT INTO h2 VALUES (1, 20)",
        "CREATE VIEW vh AS SELECT h2.b, h1.a FROM h1, h2",
        "CREATE VIEW vx AS SELECT x.b FROM h2 AS x JOIN h1 ON h1.a = x.a",
    ] {
        ok(root, sql).await;
    }
    ok(root, "ALTER TABLE h1 DROP COLUMN b CASCADE").await;
    assert_eq!(one(root, "SELECT b FROM vh").await, "20");
    assert_eq!(one(root, "SELECT b FROM vx").await, "20");
    refused(root, "ALTER TABLE h2 DROP COLUMN b", "2BP01").await;
    refused(root, "ALTER TABLE h2 RENAME COLUMN b TO c", "2BP01").await;
    // A view over a view that holds the column goes with it, and only then.
    ok(root, "CREATE VIEW vv AS SELECT a FROM vh").await;
    ok(root, "ALTER TABLE h2 DROP COLUMN b CASCADE").await;
    refused(root, "SELECT a FROM vv", "42P01").await;
    refused(root, "SELECT b FROM vh", "42P01").await;
}

/// A view with no recorded search path, as an earlier release leaves every view, is read through
/// its reader's path as it always was, and judged by the default path a session reads it under.
#[tokio::test]
async fn a_view_an_earlier_release_made_is_read_and_judged_as_before() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE t (a INT, b INT)",
        "INSERT INTO t VALUES (1, 20)",
        "CREATE TABLE app.t (a INT, b INT)",
        "INSERT INTO app.t VALUES (1, 99)",
        "CREATE VIEW app.v AS SELECT b FROM t",
        // What an earlier release leaves: the view without its record.
        "DELETE FROM nusadb_view_search_paths",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT b FROM app.v").await, "20");
    ok(root, "SET search_path = app, public").await;
    assert_eq!(one(root, "SELECT b FROM app.v").await, "99");
    ok(root, "RESET search_path").await;
    // Under the default path it reads public.t: app.t's column is not its, public.t's is.
    ok(root, "ALTER TABLE app.t DROP COLUMN b").await;
    refused(root, "ALTER TABLE t DROP COLUMN b", "2BP01").await;
}

/// A view an earlier release made again, with the same text, after the server went back to it, has
/// a new definition row: it is read through its reader's path, as that release made it to be, not
/// through the path recorded for the view of the same name that came before.
#[tokio::test]
async fn a_view_an_earlier_release_made_again_is_read_as_it_made_it() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE t (a INT, b INT)",
        "INSERT INTO t VALUES (1, 20)",
        "CREATE TABLE app.t (a INT, b INT)",
        "INSERT INTO app.t VALUES (1, 99)",
        "SET search_path = app, public",
        "CREATE VIEW public.v AS SELECT b FROM t",
        "RESET search_path",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT b FROM v").await, "99");
    // What an earlier release leaves when it drops the view and makes it again with the same text:
    // a new definition row, and the record of the view before it untouched.
    for sql in [
        "CREATE TABLE saved AS SELECT name, def FROM nusadb_views WHERE name = 'v'",
        "DELETE FROM nusadb_views WHERE name = 'v'",
        "INSERT INTO nusadb_views SELECT name, def FROM saved",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT b FROM v").await, "20");
    // Made again here, it is bound again.
    ok(root, "SET search_path = app, public").await;
    ok(root, "CREATE OR REPLACE VIEW public.v AS SELECT b FROM t").await;
    ok(root, "RESET search_path").await;
    assert_eq!(one(root, "SELECT b FROM v").await, "99");
}
