//! The type names of a routine body and of a trigger's action resolve as they were when the
//! routine or the trigger was made: each unqualified type is bound to the schema it was found in
//! then, the default schema included, and never looked up through the search path of the role that
//! calls the routine or fires the trigger. A type a body was bound to and that is dropped since
//! fails the call, though another schema holds a type of the name.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_wire::{BackendMessage, FrontendMessage};
use wire_session::{Conn, Db, next, ok, one, refused, send, session};

/// The message of the error `sql` fails with.
async fn error_message(conn: &mut Conn, sql: &str) -> String {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::Error { message, .. } => refused = Some(message),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.unwrap_or_else(|| panic!("`{sql}` should be refused"))
}

/// The role `bob`, with a schema of his own name that he owns and so finds first on his default
/// path, a schema `app` he may create in, and the default schema's `lvl`, whose `low` sorts before
/// `high`. The routines and triggers of the tests are made by `root` under the path `app, public`
/// (see [`MADE_UNDER`]), which finds `lvl` in the default schema when they are made.
async fn setup(db: &mut Db) -> Conn {
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE SCHEMA bob",
        "ALTER SCHEMA bob OWNER TO bob",
        "CREATE SCHEMA app",
        "GRANT USAGE, CREATE ON SCHEMA app TO bob",
        "CREATE TYPE lvl AS ENUM ('low', 'high')",
        "CREATE TABLE secrets (id INT, body TEXT)",
        "INSERT INTO secrets VALUES (1, 's1'), (2, 's2')",
        "ALTER TABLE secrets ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT ON secrets TO bob",
        "CREATE TABLE marks (low_first BOOLEAN)",
        "GRANT SELECT, INSERT ON marks TO bob",
    ] {
        ok(&mut db.root, sql).await;
    }
    session(db, "bob").await
}

/// The search path the routines and triggers of the tests are made under.
const MADE_UNDER: &str = "SET search_path = app, public";

/// `bob` makes `bob.lvl`, ahead of the default schema's on his path, and `app.lvl`, ahead of it on
/// the path the routines were made under, both with the labels the other way round.
async fn shadow_lvl(bob: &mut Conn) {
    ok(bob, "CREATE TYPE bob.lvl AS ENUM ('high', 'low')").await;
    ok(bob, "CREATE TYPE app.lvl AS ENUM ('high', 'low')").await;
}

/// A policy calling a SQL or a NusaScript function that compares two labels of `lvl` keeps hiding
/// the rows after the reader makes a `lvl` of his own ahead of the default schema's, on his path
/// and on the path the functions were made under.
#[tokio::test]
async fn a_policy_function_reads_the_type_it_was_made_over() {
    let mut db = Db::new().await;
    let mut bob = setup(&mut db).await;
    for sql in [
        MADE_UNDER,
        "CREATE FUNCTION public.low_first() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT 'low'::lvl < 'high'::lvl $$",
        "CREATE FUNCTION public.low_first_ns() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN RETURN 'low'::lvl < 'high'::lvl; END $$",
        "RESET search_path",
        "CREATE POLICY gate ON secrets FOR SELECT TO bob \
         USING (NOT low_first() AND NOT low_first_ns())",
    ] {
        ok(&mut db.root, sql).await;
    }
    let count = "SELECT count(*) FROM secrets";
    assert_eq!(one(&mut bob, count).await, "0");
    shadow_lvl(&mut bob).await;
    assert_eq!(
        one(&mut bob, "SELECT 'low'::lvl < 'high'::lvl").await,
        "false"
    );
    assert_eq!(one(&mut bob, count).await, "0");
    ok(&mut bob, "SET search_path = bob, public").await;
    assert_eq!(one(&mut bob, count).await, "0");
    assert_eq!(one(&mut bob, "SELECT low_first()").await, "true");
    assert_eq!(one(&mut bob, "SELECT low_first_ns()").await, "true");
}

/// A function a view calls compares the labels of the type it was made over, for the view's reader
/// as for a direct call, and so does a function made under a path that finds the type in another
/// schema than the default one.
#[tokio::test]
async fn a_function_a_view_calls_reads_the_type_it_was_made_over() {
    let mut db = Db::new().await;
    let mut bob = setup(&mut db).await;
    for sql in [
        MADE_UNDER,
        "CREATE FUNCTION public.low_first() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT 'low'::lvl < 'high'::lvl $$",
        "CREATE VIEW public.ordering AS SELECT low_first() AS low_first",
        "RESET search_path",
        "GRANT SELECT ON ordering TO bob",
        "CREATE SCHEMA dept",
        "GRANT USAGE ON SCHEMA dept TO bob",
        "CREATE TYPE dept.lvl AS ENUM ('high', 'low')",
        "SET search_path = dept, public",
        "CREATE FUNCTION public.app_low_first() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT 'low'::lvl < 'high'::lvl $$",
        "RESET search_path",
    ] {
        ok(&mut db.root, sql).await;
    }
    shadow_lvl(&mut bob).await;
    assert_eq!(
        one(&mut bob, "SELECT low_first FROM ordering").await,
        "true"
    );
    assert_eq!(one(&mut bob, "SELECT low_first()").await, "true");
    assert_eq!(one(&mut bob, "SELECT app_low_first()").await, "false");
    ok(&mut bob, "SET search_path = public").await;
    assert_eq!(one(&mut bob, "SELECT app_low_first()").await, "false");
    assert_eq!(
        one(&mut bob, "SELECT low_first FROM ordering").await,
        "true"
    );
}

/// A trigger's action and a procedure's body write with the type they were made over, whoever's
/// write fires the trigger or whoever calls the procedure.
#[tokio::test]
async fn a_trigger_action_and_a_procedure_read_the_type_they_were_made_over() {
    let mut db = Db::new().await;
    let mut bob = setup(&mut db).await;
    for sql in [
        "CREATE TABLE events (v INT)",
        "GRANT INSERT ON events TO bob",
        MADE_UNDER,
        "CREATE TRIGGER note_order AFTER INSERT ON events FOR EACH ROW \
         INSERT INTO marks VALUES ('low'::lvl < 'high'::lvl)",
        "CREATE PROCEDURE public.mark_order() LANGUAGE sql AS \
         $$ INSERT INTO marks VALUES ('low'::lvl < 'high'::lvl) $$",
        "CREATE PROCEDURE public.mark_twice() LANGUAGE sql AS \
         $$BEGIN INSERT INTO marks VALUES ('low'::lvl < 'high'::lvl); \
         INSERT INTO marks VALUES ('high'::lvl > 'low'::lvl); END$$",
        "RESET search_path",
    ] {
        ok(&mut db.root, sql).await;
    }
    shadow_lvl(&mut bob).await;
    ok(&mut bob, "INSERT INTO events VALUES (1)").await;
    ok(&mut bob, "CALL mark_order()").await;
    ok(&mut bob, "CALL mark_twice()").await;
    ok(&mut bob, "SET search_path = bob, public").await;
    ok(&mut bob, "INSERT INTO events VALUES (2)").await;
    ok(&mut bob, "CALL mark_order()").await;
    assert_eq!(
        one(
            &mut bob,
            "SELECT count(*) FILTER (WHERE low_first) || '/' || count(*) FROM marks"
        )
        .await,
        "6/6"
    );
}

/// A type a body was bound to and that is dropped since fails the call and says what bound it,
/// though the caller's path and the routine's own path hold a type of the name; made again, the
/// body binds the type its path finds then.
#[tokio::test]
async fn a_dropped_type_fails_the_body_bound_to_it() {
    let mut db = Db::new().await;
    let mut bob = setup(&mut db).await;
    for sql in [
        "CREATE TABLE events (v INT)",
        "GRANT INSERT ON events TO bob",
        MADE_UNDER,
        "CREATE FUNCTION public.low_first() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT 'low'::lvl < 'high'::lvl $$",
        "CREATE TRIGGER note_order AFTER INSERT ON events FOR EACH ROW \
         INSERT INTO marks VALUES ('low'::lvl < 'high'::lvl)",
        "CREATE PROCEDURE public.mark_order() LANGUAGE sql AS \
         $$BEGIN INSERT INTO marks VALUES ('low'::lvl < 'high'::lvl); END$$",
        "RESET search_path",
        "CREATE TYPE app.pace AS ENUM ('slow', 'fast')",
        "CREATE TYPE pace AS ENUM ('fast', 'slow')",
        MADE_UNDER,
        "CREATE FUNCTION public.slow_first() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT 'slow'::pace < 'fast'::pace $$",
        "RESET search_path",
    ] {
        ok(&mut db.root, sql).await;
    }
    shadow_lvl(&mut bob).await;
    assert_eq!(one(&mut db.root, "SELECT slow_first()").await, "true");
    ok(&mut db.root, "DROP TYPE app.pace").await;
    refused(&mut db.root, "SELECT slow_first()", "42704").await;
    assert_eq!(
        error_message(&mut db.root, "SELECT slow_first()").await,
        "type app.pace bound by function slow_first() when it was created no longer exists"
    );
    ok(&mut db.root, "DROP TYPE public.lvl").await;
    for sql in [
        "SELECT low_first()",
        "INSERT INTO events VALUES (1)",
        "CALL mark_order()",
    ] {
        refused(&mut bob, sql, "42704").await;
    }
    assert_eq!(
        error_message(&mut bob, "SELECT low_first()").await,
        "type lvl bound by function low_first() when it was created no longer exists"
    );
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM marks").await, "0");
    ok(
        &mut db.root,
        "CREATE OR REPLACE FUNCTION public.slow_first() RETURNS BOOLEAN LANGUAGE sql AS \
         $$ SELECT 'slow'::pace < 'fast'::pace $$",
    )
    .await;
    assert_eq!(one(&mut bob, "SELECT slow_first()").await, "false");
}
