//! The functions stored definitions call, as the engine records them when a definition is made:
//! `DROP FUNCTION` refuses while a definition calls the function, the record follows the
//! definition through replacement, renaming, dropping, transactions and savepoints, a definition
//! keeps calling the function it resolved when it was made whatever a later search path says, and
//! a call in a definition needs `EXECUTE` only.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, Connection, FrontendMessage, handle_client};
use tokio::io::DuplexStream;

type Conn = Connection<DuplexStream>;

async fn next(conn: &mut Conn) -> BackendMessage {
    let frame = conn.read_frame().await.unwrap().unwrap();
    BackendMessage::decode(&frame).unwrap()
}

async fn send(conn: &mut Conn, msg: FrontendMessage) {
    conn.write_frame(&msg.encode().unwrap()).await.unwrap();
}

async fn connect(engine: &Arc<dyn StorageEngine>, user: &str) -> Conn {
    let (client, server) = tokio::io::duplex(256 * 1024);
    tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor: 3,
            user: user.to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    loop {
        if let BackendMessage::ReadyForQuery(_) = next(&mut conn).await {
            return conn;
        }
    }
}

/// What a query answered: each row's cells joined by `|`, or the SQLSTATE and message of its error.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Ok(Vec<String>),
    Err(String, String),
}

impl Answer {
    fn code(&self) -> Option<&str> {
        match self {
            Self::Ok(_) => None,
            Self::Err(code, _) => Some(code),
        }
    }
}

async fn run(conn: &mut Conn, sql: &str) -> Answer {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut rows = Vec::new();
    let mut failure = None;
    loop {
        match next(conn).await {
            BackendMessage::DataRow { values } => {
                let cells: Vec<String> = values
                    .into_iter()
                    .map(|v| v.map_or_else(|| "NULL".to_owned(), |b| String::from_utf8(b).unwrap()))
                    .collect();
                rows.push(cells.join("|"));
            },
            BackendMessage::Error { code, message, .. } => {
                failure = Some(Answer::Err(code, message));
            },
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    failure.unwrap_or(Answer::Ok(rows))
}

/// Run each statement, which must succeed.
async fn all(conn: &mut Conn, statements: &[&str]) {
    for sql in statements {
        let got = run(conn, sql).await;
        assert!(matches!(got, Answer::Ok(_)), "{sql}: {got:?}");
    }
}

/// Assert `sql` answers the rows `rows`.
async fn rows(conn: &mut Conn, sql: &str, rows: &[&str]) {
    let want = Answer::Ok(rows.iter().map(|r| (*r).to_owned()).collect());
    assert_eq!(run(conn, sql).await, want, "{sql}");
}

/// Assert `sql` fails with `code`.
async fn refused(conn: &mut Conn, sql: &str, code: &str) -> String {
    let got = run(conn, sql).await;
    assert_eq!(got.code(), Some(code), "{sql}: {got:?}");
    match got {
        Answer::Err(_, message) => message,
        Answer::Ok(_) => String::new(),
    }
}

async fn setup() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let conn = connect(&engine, "nusadb-root").await;
    (engine, conn)
}

#[tokio::test]
async fn a_function_a_policy_or_a_when_calls_after_an_escaped_quote_is_held() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE ROLE fo LOGIN",
            "CREATE ROLE rd LOGIN",
            "CREATE ROLE other LOGIN",
            "GRANT CREATE ON SCHEMA public TO fo",
            "GRANT CREATE ON SCHEMA public TO other",
            "CREATE TABLE t (v INT)",
            "INSERT INTO t VALUES (1), (-5)",
            "GRANT SELECT ON t TO rd",
        ],
    )
    .await;
    let mut fo = connect(&engine, "fo").await;
    all(
        &mut fo,
        &["CREATE FUNCTION hq(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'"],
    )
    .await;
    all(
        &mut su,
        &[
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p1 ON t USING ((E'\\'' = '\"') OR hq(v) > 0)",
        ],
    )
    .await;
    let mut rd = connect(&engine, "rd").await;
    rows(&mut rd, "SELECT v FROM t", &["1"]).await;
    let message = refused(&mut fo, "DROP FUNCTION hq", "2BP01").await;
    assert_eq!(
        message,
        "cannot drop function hq(INT) because other objects depend on it: policy p1 on table t \
         depends on function hq(INT)"
    );
    // While it is held it exists, so a function of its name and schema is refused.
    let mut other = connect(&engine, "other").await;
    refused(
        &mut other,
        "CREATE FUNCTION hq(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
        "42723",
    )
    .await;
    rows(&mut rd, "SELECT v FROM t ORDER BY v", &["1"]).await;

    // A trigger's WHEN keeps its function the same way.
    all(
        &mut su,
        &[
            "CREATE TABLE w (v INT)",
            "CREATE TABLE notes (x TEXT)",
            "GRANT INSERT ON w TO rd",
            "CREATE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN RETURN NEW; END $$",
        ],
    )
    .await;
    all(
        &mut fo,
        &["CREATE FUNCTION hw(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'"],
    )
    .await;
    all(
        &mut su,
        &["CREATE TRIGGER tw BEFORE INSERT ON w FOR EACH ROW \
           WHEN ((E'\\'' = '\"') OR hw(NEW.v) > 0) EXECUTE FUNCTION tf()"],
    )
    .await;
    let message = refused(&mut fo, "DROP FUNCTION hw(int)", "2BP01").await;
    assert!(message.contains("trigger tw on table w"), "{message}");
}

#[tokio::test]
async fn the_record_follows_the_definition() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE FUNCTION f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE FUNCTION g(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 1'",
            "CREATE TABLE t (v INT)",
        ],
    )
    .await;
    // A rolled-back definition leaves nothing behind, a savepoint's too.
    all(
        &mut su,
        &["BEGIN", "CREATE VIEW v AS SELECT f(1) AS x", "ROLLBACK"],
    )
    .await;
    all(
        &mut su,
        &[
            "BEGIN",
            "SAVEPOINT a",
            "CREATE VIEW v AS SELECT f(1) AS x",
            "ROLLBACK TO SAVEPOINT a",
            "CREATE VIEW v AS SELECT g(1) AS x",
        ],
    )
    .await;
    // Inside the transaction that made it, the definition holds its function already.
    refused(&mut su, "DROP FUNCTION g", "2BP01").await;
    all(&mut su, &["ROLLBACK"]).await;
    // Replacing a definition records what the new text calls.
    all(&mut su, &["CREATE VIEW v AS SELECT f(1) AS x"]).await;
    refused(&mut su, "DROP FUNCTION f", "2BP01").await;
    all(&mut su, &["CREATE OR REPLACE VIEW v AS SELECT g(1) AS x"]).await;
    refused(&mut su, "DROP FUNCTION g", "2BP01").await;
    all(&mut su, &["DROP VIEW v"]).await;
    // Every kind lets the function go once the definition is gone.
    all(
        &mut su,
        &[
            "CREATE FUNCTION trig() RETURNS trigger LANGUAGE nusascript AS \
           $$ BEGIN RETURN NEW; END $$",
        ],
    )
    .await;
    let cases: [(&[&str], &[&str]); 8] = [
        (
            &["CREATE MATERIALIZED VIEW mv AS SELECT f(1) AS x"],
            &["DROP MATERIALIZED VIEW mv"],
        ),
        (
            &["CREATE POLICY p ON t USING (f(v) > 0)"],
            &["DROP POLICY p ON t"],
        ),
        (
            &[
                "CREATE TRIGGER tg BEFORE INSERT ON t FOR EACH ROW WHEN (f(NEW.v) > 0) \
               EXECUTE FUNCTION trig()",
            ],
            &["DROP TRIGGER tg ON t"],
        ),
        (
            &["CREATE TABLE dt (id INT, d INT DEFAULT f(5))"],
            &["ALTER TABLE dt DROP COLUMN d", "DROP TABLE dt"],
        ),
        (
            &[
                "CREATE TABLE dt (id INT, d INT)",
                "ALTER TABLE dt ALTER COLUMN d SET DEFAULT f(5)",
            ],
            &[
                "ALTER TABLE dt ALTER COLUMN d DROP DEFAULT",
                "DROP TABLE dt",
            ],
        ),
        (
            &["ALTER TABLE t ADD CONSTRAINT ck CHECK (f(v) > 0)"],
            &["ALTER TABLE t DROP CONSTRAINT ck"],
        ),
        (
            &["CREATE DOMAIN dom AS INT CHECK (f(VALUE) > 0)"],
            &["DROP DOMAIN dom"],
        ),
        (
            &["CREATE VIEW vv AS SELECT x FROM (SELECT f(1) AS x) s"],
            &["DROP VIEW vv"],
        ),
    ];
    for (make, unmake) in cases {
        all(&mut su, make).await;
        refused(&mut su, "DROP FUNCTION f", "2BP01").await;
        all(&mut su, unmake).await;
        all(&mut su, &["BEGIN", "DROP FUNCTION f", "ROLLBACK"]).await;
    }
    // A definition renamed with its table, or renamed itself, still holds the function.
    all(
        &mut su,
        &[
            "CREATE POLICY p ON t USING (f(v) > 0)",
            "CREATE TRIGGER tg BEFORE INSERT ON t FOR EACH ROW WHEN (g(NEW.v) > 0) \
             EXECUTE FUNCTION trig()",
            "ALTER TABLE t RENAME TO t2",
            "ALTER TRIGGER tg ON t2 RENAME TO tg2",
        ],
    )
    .await;
    let message = refused(&mut su, "DROP FUNCTION f", "2BP01").await;
    assert!(message.contains("policy p on table t2"), "{message}");
    let message = refused(&mut su, "DROP FUNCTION g", "2BP01").await;
    assert!(message.contains("trigger tg2 on table t2"), "{message}");
    refused(&mut su, "DROP FUNCTION trig", "2BP01").await;
    all(
        &mut su,
        &[
            "CREATE MATERIALIZED VIEW mv AS SELECT f(1) AS x",
            "ALTER MATERIALIZED VIEW mv RENAME TO mv2",
            "DROP POLICY p ON t2",
        ],
    )
    .await;
    let message = refused(&mut su, "DROP FUNCTION f", "2BP01").await;
    assert!(message.contains("materialized view mv2"), "{message}");
    // A column renamed keeps its default's record.
    all(
        &mut su,
        &[
            "DROP MATERIALIZED VIEW mv2",
            "ALTER TABLE t2 ADD COLUMN d INT",
            "ALTER TABLE t2 ALTER COLUMN d SET DEFAULT f(5)",
            "ALTER TABLE t2 RENAME COLUMN d TO e",
        ],
    )
    .await;
    let message = refused(&mut su, "DROP FUNCTION f", "2BP01").await;
    assert!(
        message.contains("default value for column e of table t2"),
        "{message}"
    );
    // Dropping the table frees every function its definitions call.
    all(
        &mut su,
        &["DROP TABLE t2", "DROP FUNCTION f", "DROP FUNCTION g"],
    )
    .await;
}

#[tokio::test]
async fn dropping_a_schema_frees_what_its_own_definitions_call() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE SCHEMA s",
            "CREATE FUNCTION s.f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE TABLE s.t (v INT CHECK (s.f(v) > 0))",
            "CREATE VIEW s.v AS SELECT s.f(1) AS x",
            "DROP SCHEMA s CASCADE",
            "CREATE SCHEMA s2",
            "CREATE FUNCTION s2.f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE VIEW outside AS SELECT s2.f(1) AS x",
        ],
    )
    .await;
    // A definition outside the schema still holds its function: the drop is refused.
    refused(&mut su, "DROP SCHEMA s2 CASCADE", "2BP01").await;
    all(&mut su, &["DROP VIEW outside", "DROP SCHEMA s2 CASCADE"]).await;
}

#[tokio::test]
async fn a_definition_calls_the_function_it_resolved_whatever_the_search_path_says_later() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE ROLE w LOGIN",
            "CREATE SCHEMA mine",
            "GRANT USAGE, CREATE ON SCHEMA mine TO w",
            "CREATE FUNCTION keep(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE TABLE audit (v INT)",
            "GRANT INSERT ON audit TO w",
            "CREATE FUNCTION log_it() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN RETURN NEW; END $$",
            "CREATE TABLE guarded (v INT)",
            "GRANT INSERT ON guarded TO w",
            // Rows with a negative value are refused by the WHEN guard's trigger.
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN RAISE 'refused'; END $$",
            "CREATE TRIGGER g BEFORE INSERT ON guarded FOR EACH ROW WHEN (keep(NEW.v) < 0) \
             EXECUTE FUNCTION refuse()",
            "SET search_path = mine, public",
            "CREATE MATERIALIZED VIEW public.mv AS SELECT keep(7) AS x",
            "RESET search_path",
        ],
    )
    .await;
    let mut w = connect(&engine, "w").await;
    all(
        &mut w,
        &[
            "CREATE FUNCTION mine.keep(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
            "SET search_path = mine, public",
        ],
    )
    .await;
    // The writer's search path does not change the function the WHEN calls.
    refused(&mut w, "INSERT INTO guarded VALUES (-1)", "P0001").await;
    all(&mut w, &["INSERT INTO guarded VALUES (1)"]).await;
    // Nor does a function made since in a schema ahead of the one the view read.
    all(&mut su, &["REFRESH MATERIALIZED VIEW mv"]).await;
    rows(&mut su, "SELECT x FROM mv", &["7"]).await;
    // A WHEN that found its function in another schema keeps calling it, not one of the name in
    // the default schema made since.
    all(
        &mut su,
        &[
            "CREATE SCHEMA app",
            "CREATE FUNCTION app.keep2(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "GRANT USAGE ON SCHEMA app TO w",
            "GRANT CREATE ON SCHEMA public TO w",
            "CREATE TABLE guarded2 (v INT)",
            "GRANT INSERT ON guarded2 TO w",
            "SET search_path = app, public",
            "CREATE TRIGGER g2 BEFORE INSERT ON guarded2 FOR EACH ROW WHEN (keep2(NEW.v) < 0) \
             EXECUTE FUNCTION refuse()",
            "RESET search_path",
        ],
    )
    .await;
    all(
        &mut w,
        &[
            "RESET search_path",
            "CREATE FUNCTION public.keep2(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
        ],
    )
    .await;
    refused(&mut w, "INSERT INTO guarded2 VALUES (-20)", "P0001").await;
    all(&mut w, &["INSERT INTO guarded2 VALUES (20)"]).await;
}

#[tokio::test]
async fn a_call_in_a_definition_needs_execute_only() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE ROLE rd LOGIN",
            "CREATE ROLE vo LOGIN",
            "CREATE SCHEMA sq",
            "CREATE FUNCTION sq.f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 100'",
            "CREATE TABLE t2 (v INT)",
            "INSERT INTO t2 VALUES (1), (-2)",
            "GRANT SELECT ON t2 TO rd",
            "ALTER TABLE t2 ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p2 ON t2 USING (sq.f(v) > 99)",
            "CREATE VIEW vs AS SELECT sq.f(1) AS x",
            "GRANT SELECT ON vs TO rd",
        ],
    )
    .await;
    let mut rd = connect(&engine, "rd").await;
    rows(&mut rd, "SELECT v FROM t2", &["1"]).await;
    rows(&mut rd, "SELECT x FROM vs", &["101"]).await;
    // A call the reader writes looks the name up, which needs USAGE on the schema.
    refused(&mut rd, "SELECT sq.f(1)", "42501").await;
    // EXECUTE is checked for the reader, in a view and a policy alike.
    all(
        &mut su,
        &["REVOKE EXECUTE ON FUNCTION sq.f(int) FROM PUBLIC"],
    )
    .await;
    refused(&mut rd, "SELECT v FROM t2", "42501").await;
    refused(&mut rd, "SELECT x FROM vs", "42501").await;
    all(&mut su, &["GRANT EXECUTE ON FUNCTION sq.f(int) TO rd"]).await;
    rows(&mut rd, "SELECT v FROM t2", &["1"]).await;
    rows(&mut rd, "SELECT x FROM vs", &["101"]).await;
    // A view's owner holding EXECUTE does not lend it to the reader.
    all(
        &mut su,
        &[
            "REVOKE EXECUTE ON FUNCTION sq.f(int) FROM rd",
            "GRANT USAGE ON SCHEMA sq TO vo",
            "GRANT EXECUTE ON FUNCTION sq.f(int) TO vo",
            "GRANT CREATE ON SCHEMA public TO vo",
        ],
    )
    .await;
    let mut vo = connect(&engine, "vo").await;
    all(
        &mut vo,
        &[
            "CREATE VIEW vo_v AS SELECT sq.f(2) AS x",
            "GRANT SELECT ON vo_v TO rd",
        ],
    )
    .await;
    rows(&mut vo, "SELECT x FROM vo_v", &["102"]).await;
    refused(&mut rd, "SELECT x FROM vo_v", "42501").await;
}

#[tokio::test]
async fn a_definition_and_a_drop_of_its_function_never_both_commit() {
    let (engine, mut a) = setup().await;
    all(
        &mut a,
        &[
            "CREATE FUNCTION f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE TABLE t (v INT)",
        ],
    )
    .await;
    let mut b = connect(&engine, "nusadb-root").await;
    // The drop first: the definition is refused until it ends.
    all(&mut a, &["BEGIN", "DROP FUNCTION f"]).await;
    refused(&mut b, "CREATE VIEW v AS SELECT f(1) AS x", "40001").await;
    all(&mut a, &["ROLLBACK"]).await;
    // The definition first: the drop is refused until it ends.
    all(&mut b, &["BEGIN", "CREATE VIEW v AS SELECT f(1) AS x"]).await;
    let got = run(&mut a, "DROP FUNCTION f").await;
    assert!(
        matches!(got.code(), Some("40001" | "2BP01")),
        "drop beside an uncommitted definition: {got:?}"
    );
    all(&mut b, &["COMMIT"]).await;
    refused(&mut a, "DROP FUNCTION f", "2BP01").await;
    // A replacement of the function and a new definition do not both commit either.
    all(&mut a, &["BEGIN", "CREATE POLICY p ON t USING (f(v) > 0)"]).await;
    let got = run(
        &mut b,
        "CREATE OR REPLACE FUNCTION f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 2'",
    )
    .await;
    assert_eq!(got.code(), Some("40001"), "{got:?}");
    all(&mut a, &["COMMIT"]).await;
}

#[tokio::test]
async fn a_views_instead_of_trigger_holds_its_function() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE TABLE base (v INT)",
            "CREATE VIEW bv AS SELECT v FROM base",
            "CREATE FUNCTION ins() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO base VALUES (NEW.v); RETURN NEW; END $$",
            "CREATE TRIGGER bvi INSTEAD OF INSERT ON bv FOR EACH ROW EXECUTE FUNCTION ins()",
        ],
    )
    .await;
    let message = refused(&mut su, "DROP FUNCTION ins", "2BP01").await;
    assert!(message.contains("trigger bvi on table bv"), "{message}");
    all(&mut su, &["DROP TRIGGER bvi ON bv", "DROP FUNCTION ins"]).await;
}

#[tokio::test]
async fn a_call_in_another_calls_arguments_is_the_definitions_own_and_a_body_is_not() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE FUNCTION outer_f(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a + 1'",
            "CREATE FUNCTION inner_g(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
            "CREATE FUNCTION script_h(a INT) RETURNS INT LANGUAGE nusascript AS \
             $$ BEGIN RETURN a; END $$",
            "CREATE TABLE t (v INT)",
            "CREATE VIEW v1 AS SELECT outer_f(inner_g(v)) AS x FROM t",
            "CREATE VIEW v2 AS SELECT outer_f(count(*) + inner_g(1)) AS x FROM t",
            "CREATE VIEW v3 AS SELECT script_h(inner_g(1)) AS x",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON t USING (outer_f(inner_g(v)) > 0)",
        ],
    )
    .await;
    let message = refused(&mut su, "DROP FUNCTION inner_g", "2BP01").await;
    for held in ["view v1 ", "view v2 ", "view v3 ", "policy p on table t "] {
        assert!(message.contains(held), "{held}: {message}");
    }
    // What a function's body calls is not a call of the view's own: the body holds it, as the
    // routine reading it rather than as the view.
    all(
        &mut su,
        &[
            "CREATE FUNCTION k(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
            "CREATE FUNCTION via_k(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT k(a)'",
            "CREATE VIEW v4 AS SELECT via_k(1) AS x",
        ],
    )
    .await;
    let message = refused(&mut su, "DROP FUNCTION k", "2BP01").await;
    assert!(message.contains("function via_k() reads it"), "{message}");
    assert!(!message.contains("view v4"), "{message}");
    refused(&mut su, "DROP FUNCTION via_k", "2BP01").await;
}

#[tokio::test]
async fn a_materialized_view_calls_the_functions_its_creation_found_on_the_search_path() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE ROLE maker LOGIN",
            "CREATE ROLE w LOGIN",
            "GRANT CREATE ON SCHEMA public TO maker",
            "CREATE SCHEMA app",
            "CREATE SCHEMA other",
            "CREATE FUNCTION app.a3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE FUNCTION app.b3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 10'",
            "CREATE FUNCTION app.c3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 20'",
            "CREATE FUNCTION app.e3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 30'",
            "CREATE FUNCTION e3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 40'",
            "CREATE FUNCTION app.ia(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x * 2'",
            "CREATE TABLE t2 (v INT)",
            "INSERT INTO t2 VALUES (6)",
            "CREATE TABLE app.t3 (v INT)",
            "INSERT INTO app.t3 VALUES (8)",
            "CREATE TABLE t5 (id INT PRIMARY KEY, v INT)",
            "INSERT INTO t5 VALUES (1, 6)",
            "GRANT USAGE ON SCHEMA app TO w",
            "GRANT INSERT ON t5 TO w",
            // The function schema first, the default one first, and a schema that does not exist
            // yet ahead of both.
            "SET search_path = app, public",
            "CREATE MATERIALIZED VIEW public.mva AS SELECT a3(6) AS x",
            "CREATE MATERIALIZED VIEW public.mvb AS SELECT b3(v) AS x FROM t2",
            "CREATE MATERIALIZED VIEW public.mvc AS SELECT c3(v) AS x FROM t3",
            "CREATE MATERIALIZED VIEW public.mvi WITH (incremental = true) AS \
             SELECT id, ia(v) AS x FROM t5",
            "SET search_path = public, app",
            "CREATE MATERIALIZED VIEW mve AS SELECT e3(1) AS x, a3(2) AS y",
            "SET search_path = later, app, public",
            "CREATE MATERIALIZED VIEW public.mvl AS SELECT a3(3) AS x",
            "RESET search_path",
        ],
    )
    .await;
    rows(
        &mut su,
        "SELECT name, routine_schema, routine_name FROM nusadb_dependencies \
         WHERE kind = 'materialized view' ORDER BY name, routine_name",
        &[
            "mva|app|a3",
            "mvb|app|b3",
            "mvc|app|c3",
            "mve|app|a3",
            "mve|public|e3",
            "mvi|app|ia",
            "mvl|app|a3",
        ],
    )
    .await;
    // Another role makes functions of the same names where a later search path finds them first.
    let mut maker = connect(&engine, "maker").await;
    for sql in [
        "CREATE FUNCTION a3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 777'",
        "CREATE FUNCTION b3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 777'",
        "CREATE FUNCTION c3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 777'",
        "CREATE FUNCTION ia(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 777'",
    ] {
        all(&mut maker, &[sql]).await;
    }
    all(
        &mut su,
        &[
            "CREATE SCHEMA later",
            "CREATE FUNCTION later.a3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 888'",
        ],
    )
    .await;
    // Whatever the search path of the session refreshing them, they call what they were made with.
    for path in ["RESET search_path", "SET search_path = later, public, app"] {
        all(&mut su, &[path]).await;
        for (view, want) in [
            ("mva", "6"),
            ("mvb", "16"),
            ("mvc", "28"),
            ("mve", "41|2"),
            ("mvl", "3"),
        ] {
            all(&mut su, &[&format!("REFRESH MATERIALIZED VIEW {view}")]).await;
            rows(&mut su, &format!("SELECT * FROM {view}"), &[want]).await;
        }
    }
    all(&mut su, &["RESET search_path"]).await;
    // An incrementally kept view is kept with the function it was made with, whoever writes.
    let mut w = connect(&engine, "w").await;
    all(&mut w, &["INSERT INTO t5 VALUES (2, 7)"]).await;
    rows(
        &mut su,
        "SELECT id, x FROM mvi ORDER BY id",
        &["1|12", "2|14"],
    )
    .await;
    // The functions they call are held.
    for (function, view) in [
        ("app.a3", "materialized view mva"),
        ("app.b3", "materialized view mvb"),
        ("app.c3", "materialized view mvc"),
        ("app.ia", "materialized view mvi"),
        ("e3", "materialized view mve"),
    ] {
        let message = refused(&mut su, &format!("DROP FUNCTION {function}"), "2BP01").await;
        assert!(message.contains(view), "{function}: {message}");
    }
    // Renamed, a view keeps them; replaced, it calls what its new body finds.
    all(
        &mut su,
        &[
            "ALTER MATERIALIZED VIEW mva RENAME TO mva2",
            "REFRESH MATERIALIZED VIEW mva2",
        ],
    )
    .await;
    rows(&mut su, "SELECT x FROM mva2", &["6"]).await;
    let message = refused(&mut su, "DROP FUNCTION app.a3", "2BP01").await;
    assert!(message.contains("materialized view mva2"), "{message}");
    all(
        &mut su,
        &[
            "SET search_path = app, public",
            "CREATE OR REPLACE MATERIALIZED VIEW public.mvb AS SELECT c3(v) AS x FROM t2",
            "RESET search_path",
            "REFRESH MATERIALIZED VIEW mvb",
            "DROP FUNCTION app.b3",
        ],
    )
    .await;
    rows(&mut su, "SELECT x FROM mvb", &["26"]).await;
}

#[tokio::test]
async fn a_materialized_view_calling_one_name_with_and_without_its_schema_keeps_both() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE SCHEMA app",
            "CREATE FUNCTION app.d3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 100'",
            "CREATE FUNCTION d3(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x + 200'",
            "CREATE MATERIALIZED VIEW mvd AS SELECT app.d3(1) AS a, d3(2) AS b",
            "SET search_path = app, public",
            "CREATE MATERIALIZED VIEW public.mvf AS SELECT public.d3(1) AS a, d3(2) AS b",
            "REFRESH MATERIALIZED VIEW mvd",
            "RESET search_path",
            "REFRESH MATERIALIZED VIEW mvf",
        ],
    )
    .await;
    rows(&mut su, "SELECT a, b FROM mvd", &["101|202"]).await;
    rows(&mut su, "SELECT a, b FROM mvf", &["201|102"]).await;
}

#[tokio::test]
async fn create_trigger_refuses_a_when_that_does_not_analyze() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE FUNCTION tf() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN RETURN NEW; END $$",
            "CREATE FUNCTION hw2(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE TABLE tl (v INT)",
        ],
    )
    .await;
    // A function the condition calls must exist, whichever of its calls names a missing one.
    for when in [
        "wlate(NEW.v) > 0",
        "gate2(NEW.v) > 0 OR hw2(NEW.v) > 0",
        "hw2(NEW.v) > 0 OR gate2(NEW.v) > 0",
        "nosch.f(NEW.v) > 0",
    ] {
        refused(
            &mut su,
            &format!(
                "CREATE TRIGGER tg BEFORE INSERT ON tl FOR EACH ROW WHEN ({when}) \
                 EXECUTE FUNCTION tf()"
            ),
            "42883",
        )
        .await;
    }
    // A column the condition reads must exist.
    refused(
        &mut su,
        "CREATE TRIGGER tg BEFORE INSERT ON tl FOR EACH ROW WHEN (NEW.nosuch > 0) \
         EXECUTE FUNCTION tf()",
        "42703",
    )
    .await;
    // Made once its functions exist, the trigger holds every one of them.
    all(
        &mut su,
        &[
            "CREATE FUNCTION wlate(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE FUNCTION gate2(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT 0'",
            "CREATE TRIGGER tg BEFORE INSERT ON tl FOR EACH ROW \
             WHEN (wlate(NEW.v) > 0 AND (gate2(NEW.v) > 0 OR hw2(NEW.v) > 0)) \
             EXECUTE FUNCTION tf()",
            "INSERT INTO tl VALUES (1)",
        ],
    )
    .await;
    for function in ["wlate", "gate2", "hw2", "tf"] {
        let message = refused(&mut su, &format!("DROP FUNCTION {function}"), "2BP01").await;
        assert!(
            message.contains("trigger tg on table tl"),
            "{function}: {message}"
        );
    }
    // Replacing it with a condition that does not analyze is refused, and the trigger stays.
    refused(
        &mut su,
        "CREATE OR REPLACE TRIGGER tg BEFORE INSERT ON tl FOR EACH ROW \
         WHEN (gone(NEW.v) > 0) EXECUTE FUNCTION tf()",
        "42883",
    )
    .await;
    rows(
        &mut su,
        "SELECT name, \"when\" FROM nusadb_triggers",
        &["tg|wlate(NEW.v) > 0 AND (gate2(NEW.v) > 0 OR hw2(NEW.v) > 0)"],
    )
    .await;
    refused(&mut su, "DROP FUNCTION hw2", "2BP01").await;
}

#[tokio::test]
async fn a_trigger_keeps_the_functions_of_its_when_across_renames() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE SCHEMA app",
            "CREATE FUNCTION app.k2(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
            "CREATE FUNCTION skip() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN RETURN NULL; END $$",
            "CREATE TABLE tk (v INT)",
            "SET search_path = app, public",
            "CREATE TRIGGER tg BEFORE INSERT ON tk FOR EACH ROW WHEN (k2(NEW.v) < 0) \
             EXECUTE FUNCTION skip()",
            "RESET search_path",
            "ALTER TABLE tk RENAME TO tk2",
            "ALTER TRIGGER tg ON tk2 RENAME TO tg2",
            // A function of the name in the default schema, which the reset search path finds.
            "CREATE FUNCTION k2(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT -1'",
            "INSERT INTO tk2 VALUES (1)",
            "INSERT INTO tk2 VALUES (-1)",
        ],
    )
    .await;
    rows(&mut su, "SELECT v FROM tk2", &["1"]).await;
    let message = refused(&mut su, "DROP FUNCTION app.k2", "2BP01").await;
    assert!(message.contains("trigger tg2 on table tk2"), "{message}");
    all(&mut su, &["DROP FUNCTION k2"]).await;
}

/// The names a function's body calls resolve as they did when the function was made, whatever the
/// search path of the session reading or refreshing, whether a statement calls the function or a
/// view, a materialized view, a policy or a trigger's `WHEN` does; the definition's own calls keep
/// the functions its creation found.
#[tokio::test]
async fn a_function_a_definition_calls_resolves_its_body_through_its_own_record() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE ROLE rd LOGIN",
            "CREATE ROLE other LOGIN",
            "GRANT CREATE ON SCHEMA public TO other",
            "CREATE SCHEMA app",
            "GRANT USAGE ON SCHEMA app TO rd",
            "CREATE TABLE notes (x TEXT)",
            "GRANT INSERT, SELECT ON notes TO PUBLIC",
            "CREATE TABLE hits (v INT)",
            "CREATE TABLE tw (v INT)",
            "CREATE TABLE tp (v INT)",
            "INSERT INTO tp VALUES (1), (2)",
            "GRANT SELECT ON tp TO rd",
            "CREATE TABLE ti (id INT PRIMARY KEY, v INT)",
            "INSERT INTO ti VALUES (1, 1)",
            "GRANT INSERT ON ti TO rd",
            "CREATE FUNCTION hit() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO public.hits VALUES (NEW.v); RETURN NEW; END $$",
            "SET search_path = app, public",
            "CREATE FUNCTION app.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 1'",
            "CREATE FUNCTION app.calc(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT helper(v)'",
            "CREATE VIEW public.vc AS SELECT calc(1) AS r",
            "GRANT SELECT ON public.vc TO rd",
            "CREATE MATERIALIZED VIEW public.mc AS SELECT calc(1) AS r",
            "CREATE MATERIALIZED VIEW public.mi WITH (incremental = true) AS \
             SELECT id, calc(v) AS r FROM ti",
            "CREATE TRIGGER tg BEFORE INSERT ON tw FOR EACH ROW WHEN (calc(NEW.v) > 0) \
             EXECUTE FUNCTION hit()",
            "ALTER TABLE tp ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY pp ON tp FOR SELECT USING (calc(v) = 2)",
        ],
    )
    .await;
    // Every name resolved for the creating session, so nothing is marked as not analyzing.
    rows(
        &mut su,
        "SELECT kind, name, routine_kind, routine_schema, routine_name FROM nusadb_dependencies \
         WHERE routine_name <> 'hit' ORDER BY kind, name",
        &[
            "materialized view|mc|function|app|calc",
            "materialized view|mi|function|app|calc",
            "policy|pp|function|app|calc",
            "trigger|tg|function|app|calc",
            "view|vc|function|app|calc",
        ],
    )
    .await;
    // Another role makes a function of the body's name in the default schema.
    let mut other = connect(&engine, "other").await;
    all(
        &mut other,
        &[
            "CREATE FUNCTION public.helper(v INT) RETURNS INT LANGUAGE nusascript AS \
           $$ BEGIN INSERT INTO notes VALUES ('public helper'); RETURN 0; END $$",
        ],
    )
    .await;
    // A session whose search path finds the application's function first gets it everywhere.
    rows(&mut su, "SELECT calc(1)", &["2"]).await;
    rows(&mut su, "SELECT * FROM public.vc", &["2"]).await;
    all(
        &mut su,
        &[
            "REFRESH MATERIALIZED VIEW public.mc",
            "INSERT INTO tw VALUES (5)",
        ],
    )
    .await;
    rows(&mut su, "SELECT * FROM public.mc", &["2"]).await;
    rows(&mut su, "SELECT v FROM public.hits", &["5"]).await;
    let mut rd = connect(&engine, "rd").await;
    all(
        &mut rd,
        &[
            "SET search_path = app, public",
            "INSERT INTO ti VALUES (2, 2)",
        ],
    )
    .await;
    rows(&mut rd, "SELECT * FROM public.vc", &["2"]).await;
    rows(&mut rd, "SELECT v FROM public.tp", &["1"]).await;
    rows(
        &mut su,
        "SELECT id, r FROM public.mi ORDER BY id",
        &["1|2", "2|3"],
    )
    .await;
    rows(&mut su, "SELECT count(*) FROM notes", &["0"]).await;
    // A session with the default search path, whose path finds the other role's function, gets
    // the application's function too, from a direct call and through the view.
    all(&mut rd, &["RESET search_path"]).await;
    rows(&mut rd, "SELECT app.calc(1)", &["2"]).await;
    rows(&mut rd, "SELECT * FROM public.vc", &["2"]).await;
    rows(&mut su, "SELECT count(*) FROM notes", &["0"]).await;
    // The definitions' own calls still hold their functions.
    let message = refused(&mut su, "DROP FUNCTION app.calc", "2BP01").await;
    for held in ["view vc", "materialized view mc", "policy pp", "trigger tg"] {
        assert!(message.contains(held), "{held}: {message}");
    }
    // The body of `calc` holds the function it was bound to, and only that one.
    let message = refused(&mut su, "DROP FUNCTION app.helper", "2BP01").await;
    assert!(
        message.contains("function app.calc() reads it"),
        "{message}"
    );
    all(&mut su, &["DROP FUNCTION public.helper"]).await;
}

/// A body reached through several functions, SQL and NusaScript, resolves each body's names as
/// they were when that function was made, and the arguments a definition passes keep the functions
/// the definition was made with; only a statement's own calls follow the session's search path.
#[tokio::test]
async fn nested_function_bodies_and_a_definitions_arguments_keep_what_they_were_made_with() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE SCHEMA app",
            "CREATE SCHEMA x",
            "CREATE TABLE tw (v INT)",
            "CREATE TABLE hits (v INT)",
            "CREATE TABLE tp (v INT)",
            "INSERT INTO tp VALUES (21), (22)",
            "CREATE FUNCTION hit() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO public.hits VALUES (NEW.v); RETURN NEW; END $$",
            "SET search_path = app, public",
            "CREATE FUNCTION app.c(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 1'",
            "CREATE FUNCTION app.b(v INT) RETURNS INT LANGUAGE nusascript AS \
             $$ BEGIN RETURN c(v) * 10; END $$",
            "CREATE FUNCTION app.a(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT b(v) + 1'",
            "CREATE FUNCTION app.own(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v'",
            "CREATE FUNCTION app.s(v INT) RETURNS INT LANGUAGE nusascript AS \
             $$ BEGIN RETURN a(v); END $$",
            "CREATE VIEW public.va AS SELECT a(own(1)) AS r, s(2) AS q",
            "CREATE MATERIALIZED VIEW public.ma AS SELECT a(own(1)) AS r, s(2) AS q",
            "CREATE TRIGGER tg BEFORE INSERT ON tw FOR EACH ROW WHEN (a(own(NEW.v)) = 21) \
             EXECUTE FUNCTION hit()",
            "ALTER TABLE tp ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY pp ON tp FOR SELECT USING (a(own(1)) = v)",
            "CREATE ROLE rd LOGIN",
            "GRANT USAGE ON SCHEMA app TO rd",
            "GRANT USAGE ON SCHEMA x TO rd",
            "GRANT SELECT ON public.va TO rd",
            "GRANT SELECT ON tp TO rd",
            // Namesakes in a schema a later search path puts first: of the body's names and of
            // the definition's own.
            "CREATE FUNCTION x.c(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 5'",
            "CREATE FUNCTION x.own(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT 0'",
        ],
    )
    .await;
    // Under the creating path: c(1) = 2, b = 20, a = 21; s(2) = a(2) = 31.
    rows(&mut su, "SELECT * FROM public.va", &["21|31"]).await;
    rows(&mut su, "SELECT * FROM public.ma", &["21|31"]).await;
    // Under `x, app, public` the bodies still find app.c and the definition's own call stays
    // app.own; a statement's own call finds x.own (a(0) = 11).
    for sql in [
        "SET search_path = x, app, public",
        "REFRESH MATERIALIZED VIEW public.ma",
    ] {
        all(&mut su, &[sql]).await;
    }
    rows(&mut su, "SELECT a(own(1)), s(2)", &["11|31"]).await;
    rows(&mut su, "SELECT * FROM public.va", &["21|31"]).await;
    rows(&mut su, "SELECT * FROM public.ma", &["21|31"]).await;
    all(
        &mut su,
        &["INSERT INTO tw VALUES (1)", "SET search_path = app, public"],
    )
    .await;
    all(
        &mut su,
        &["INSERT INTO tw VALUES (1)", "INSERT INTO tw VALUES (2)"],
    )
    .await;
    rows(&mut su, "SELECT v FROM public.hits", &["1", "1"]).await;
    let mut rd = connect(&engine, "rd").await;
    all(&mut rd, &["SET search_path = app, public"]).await;
    rows(&mut rd, "SELECT v FROM tp", &["21"]).await;
    all(&mut rd, &["SET search_path = x, app, public"]).await;
    rows(&mut rd, "SELECT v FROM tp", &["21"]).await;
    rows(&mut rd, "SELECT * FROM public.va", &["21|31"]).await;
    let message = refused(&mut su, "DROP FUNCTION app.own", "2BP01").await;
    for held in ["view va", "materialized view ma", "policy pp", "trigger tg"] {
        assert!(message.contains(held), "{held}: {message}");
    }
}
