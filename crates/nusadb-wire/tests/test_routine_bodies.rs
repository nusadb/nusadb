//! Where the statements of a routine body find the objects they name: the body of a trigger
//! function, a trigger's action, a procedure and a `DO` block resolves each unqualified table,
//! view, sequence, function and procedure name when it runs, through the search path and
//! temporary schema of the session whose statement fires the trigger, makes the call or runs the
//! block, as a function's body does.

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

/// What a statement answered: each row's cells joined by `|`, or the SQLSTATE of its error.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Ok(Vec<String>),
    Err(String),
}

fn ok(rows: &[&str]) -> Answer {
    Answer::Ok(rows.iter().map(|c| (*c).to_owned()).collect())
}

fn err(code: &str) -> Answer {
    Answer::Err(code.to_owned())
}

async fn reply(conn: &mut Conn) -> Answer {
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
            BackendMessage::Error { code, .. } => failure = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    failure.map_or(Answer::Ok(rows), Answer::Err)
}

async fn run(conn: &mut Conn, sql: &str) -> Answer {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    reply(conn).await
}

/// Run each statement, which must succeed.
async fn all(conn: &mut Conn, statements: &[&str]) {
    for sql in statements {
        let got = run(conn, sql).await;
        assert!(matches!(got, Answer::Ok(_)), "{sql}: {got:?}");
    }
}

/// Assert `sql` answers the rows `want`.
async fn rows(conn: &mut Conn, sql: &str, want: &[&str]) {
    assert_eq!(run(conn, sql).await, ok(want), "{sql}");
}

/// Prepare `sql` as the named statement `name` over the extended protocol.
async fn prepare(conn: &mut Conn, name: &str, sql: &str) {
    send(
        conn,
        FrontendMessage::Parse {
            name: name.to_owned(),
            sql: sql.to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(conn, FrontendMessage::Sync).await;
    assert_eq!(reply(conn).await, ok(&[]), "{sql}");
}

/// Bind and execute the named statement `name`, which takes no parameters.
async fn execute(conn: &mut Conn, name: &str) -> Answer {
    send(
        conn,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: name.to_owned(),
            params: Vec::new(),
            result_formats: Vec::new(),
        },
    )
    .await;
    send(
        conn,
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
    )
    .await;
    send(conn, FrontendMessage::Sync).await;
    reply(conn).await
}

async fn setup() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let conn = connect(&engine, "nusadb-root").await;
    (engine, conn)
}

/// Fire every kind of body once: row and statement triggers, cascaded triggers, a view's
/// `INSTEAD OF` trigger, a trigger's action, a procedure calling another, and `DO` blocks.
async fn fire_everything(su: &mut Conn) {
    all(
        su,
        &[
            "INSERT INTO tw VALUES (1)",
            "INSERT INTO tw2 VALUES (2)",
            "INSERT INTO public.vw VALUES (3)",
            "CALL p1(4)",
            "DO $$ BEGIN INSERT INTO auditlog VALUES (helper(5) + 5000); END $$",
            "DO $$ INSERT INTO auditlog VALUES (helper(6) + 6000) $$",
            "INSERT INTO ts VALUES (8)",
        ],
    )
    .await;
}

/// The bodies made under `app, public` write the application's tables, call its functions and
/// procedures and draw from its sequence, before and after another role makes objects of the same
/// names in the default schema, for every kind of body and for a role whose write a policy checks.
#[tokio::test]
async fn trigger_procedure_and_do_bodies_resolve_names_through_the_session_search_path() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE ROLE other LOGIN",
            "CREATE ROLE wr LOGIN",
            "GRANT CREATE ON SCHEMA public TO other",
            "CREATE SCHEMA app",
            "GRANT USAGE ON SCHEMA app TO wr",
            "SET search_path = app, public",
            "CREATE TABLE app.auditlog (v INT)",
            "CREATE SEQUENCE app.seq START 500",
            "CREATE FUNCTION app.helper2(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 1'",
            "CREATE FUNCTION app.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT helper2(v)'",
            "CREATE FUNCTION tfa() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO auditlog VALUES (helper(NEW.v)); RETURN NEW; END $$",
            "CREATE FUNCTION tfs() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO auditlog VALUES (nextval('seq')); RETURN NULL; END $$",
            "CREATE TABLE app.tw (v INT)",
            "CREATE TRIGGER tga BEFORE INSERT ON tw FOR EACH ROW EXECUTE FUNCTION tfa()",
            "CREATE TRIGGER tgs AFTER INSERT ON tw FOR EACH STATEMENT EXECUTE FUNCTION tfs()",
            // Cascaded: tw2's trigger writes tw3, whose trigger writes the log.
            "CREATE TABLE app.tw2 (v INT)",
            "CREATE TABLE app.tw3 (v INT)",
            "CREATE FUNCTION tf2() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO tw3 VALUES (NEW.v + 20); RETURN NEW; END $$",
            "CREATE FUNCTION tf3() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO auditlog VALUES (NEW.v + 300); RETURN NEW; END $$",
            "CREATE TRIGGER tg2 AFTER INSERT ON tw2 FOR EACH ROW EXECUTE FUNCTION tf2()",
            "CREATE TRIGGER tg3 AFTER INSERT ON tw3 FOR EACH ROW EXECUTE FUNCTION tf3()",
            // A view's INSTEAD OF trigger.
            "CREATE VIEW public.vw AS SELECT v FROM app.tw2",
            "CREATE FUNCTION tfi() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO auditlog VALUES (helper(NEW.v) * 10); RETURN NEW; END $$",
            "CREATE TRIGGER tgi INSTEAD OF INSERT ON vw FOR EACH ROW EXECUTE FUNCTION tfi()",
            // A trigger's action.
            "CREATE TABLE app.ts (v INT)",
            "CREATE TRIGGER tgt AFTER INSERT ON ts FOR EACH ROW \
             INSERT INTO auditlog VALUES (helper(NEW.v) + 50000)",
            // A NusaScript procedure calling a SQL one.
            "CREATE PROCEDURE p2(x INT) LANGUAGE SQL AS \
             $$ INSERT INTO auditlog VALUES (helper(x) + 1000) $$",
            "CREATE PROCEDURE p1(x INT) AS \
             $$ BEGIN INSERT INTO auditlog VALUES (helper(x)); CALL p2(x); END $$",
            // A write a policy checks, by a role that is not a superuser.
            "CREATE TABLE app.tp (v INT)",
            "ALTER TABLE app.tp ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY pp ON tp FOR ALL USING (v > 0) WITH CHECK (v > 0)",
            "CREATE TRIGGER tgp BEFORE INSERT ON tp FOR EACH ROW EXECUTE FUNCTION tfa()",
            "GRANT INSERT, SELECT ON app.tp TO wr",
            "GRANT INSERT ON app.auditlog TO wr",
        ],
    )
    .await;
    let mut wr = connect(&engine, "wr").await;
    all(&mut wr, &["SET search_path = app, public"]).await;
    let want = [
        "2", "5", "8", "10", "40", "322", "500", "1005", "1010", "5006", "6007", "50009",
    ];
    fire_everything(&mut su).await;
    all(&mut wr, &["INSERT INTO tp VALUES (7)", "CALL p1(9)"]).await;
    rows(&mut su, "SELECT v FROM app.auditlog ORDER BY v", &want).await;

    // Another role makes objects of the bodies' names in the default schema.
    let mut other = connect(&engine, "other").await;
    all(
        &mut other,
        &[
            "CREATE TABLE public.auditlog (v INT)",
            "GRANT INSERT, SELECT ON public.auditlog TO PUBLIC",
            "CREATE TABLE public.tw3 (v INT)",
            "GRANT INSERT, SELECT ON public.tw3 TO PUBLIC",
            "CREATE SEQUENCE public.seq START 900",
            "GRANT USAGE ON SEQUENCE public.seq TO PUBLIC",
            "CREATE FUNCTION public.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT 777'",
            "CREATE FUNCTION public.helper2(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT 778'",
            "CREATE PROCEDURE public.p2(x INT) LANGUAGE SQL AS \
             $$ INSERT INTO auditlog VALUES (-2) $$",
        ],
    )
    .await;
    all(&mut su, &["DELETE FROM app.auditlog"]).await;
    fire_everything(&mut su).await;
    all(&mut wr, &["INSERT INTO tp VALUES (7)", "CALL p1(9)"]).await;
    let mut want = want;
    want[6] = "501";
    rows(&mut su, "SELECT v FROM app.auditlog ORDER BY v", &want).await;
    rows(&mut other, "SELECT count(*) FROM public.auditlog", &["0"]).await;
    rows(&mut other, "SELECT count(*) FROM public.tw3", &["0"]).await;
    rows(&mut other, "SELECT nextval('public.seq')", &["900"]).await;
}

/// The same connection, the same trigger and the same prepared statements resolve the body's names
/// through the search path the body was made under, whatever path the session has at each run.
#[tokio::test]
async fn a_body_keeps_the_search_path_it_was_made_under() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE SCHEMA app",
            "CREATE TABLE public.auditlog (v INT)",
            "CREATE TABLE public.pubonly (v INT)",
            "CREATE FUNCTION public.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT 777'",
            "SET search_path = app, public",
            "CREATE TABLE app.auditlog (v INT)",
            "CREATE FUNCTION app.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 1'",
            "CREATE FUNCTION tfa() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO auditlog VALUES (helper(COALESCE(NEW.v, OLD.v))); RETURN NEW; END $$",
            "CREATE TABLE app.tw (v INT)",
            "CREATE TRIGGER tga AFTER INSERT OR UPDATE OR DELETE ON tw FOR EACH ROW \
             EXECUTE FUNCTION tfa()",
            "CREATE PROCEDURE pc(x INT) AS $$ BEGIN INSERT INTO auditlog VALUES (helper(x)); END $$",
            "CREATE PROCEDURE po() LANGUAGE SQL AS $$ INSERT INTO pubonly VALUES (1) $$",
        ],
    )
    .await;
    prepare(&mut su, "ins", "INSERT INTO app.tw VALUES (10)").await;
    prepare(&mut su, "call", "CALL app.pc(20)").await;
    all(
        &mut su,
        &["PREPARE sqlins AS INSERT INTO app.tw VALUES (30)"],
    )
    .await;
    for _ in 0..2 {
        // Under `public` the bodies write and call the application's objects ...
        all(&mut su, &["SET search_path = public"]).await;
        assert_eq!(execute(&mut su, "ins").await, ok(&[]));
        assert_eq!(execute(&mut su, "call").await, ok(&[]));
        all(
            &mut su,
            &[
                "EXECUTE sqlins",
                "UPDATE app.tw SET v = 40 WHERE v = 30",
                "DELETE FROM app.tw WHERE v = 40",
            ],
        )
        .await;
        // ... and under `app, public` too.
        all(&mut su, &["SET search_path = app, public"]).await;
        assert_eq!(execute(&mut su, "ins").await, ok(&[]));
        assert_eq!(execute(&mut su, "call").await, ok(&[]));
        all(
            &mut su,
            &[
                "EXECUTE sqlins",
                "UPDATE app.tw SET v = 50 WHERE v = 30",
                "DELETE FROM app.tw WHERE v = 50",
                "DELETE FROM app.tw",
            ],
        )
        .await;
    }
    rows(&mut su, "SELECT count(*) FROM public.auditlog", &["0"]).await;
    rows(
        &mut su,
        "SELECT v, count(*) FROM app.auditlog GROUP BY v ORDER BY v",
        &["11|8", "21|4", "31|4", "41|4", "51|4"],
    )
    .await;
    // A procedure's body binds the tables it reads when it is made, so a table of the name made
    // later in an earlier schema of its path does not take the name; a `DO` block resolves its
    // names through the session's path.
    all(
        &mut su,
        &[
            "CALL po()",
            "SET search_path = app",
            "CALL app.po()",
            "CREATE TABLE app.pubonly (v INT)",
            "CALL app.po()",
            "DO $$ BEGIN INSERT INTO pubonly VALUES (2); END $$",
        ],
    )
    .await;
    rows(&mut su, "SELECT v FROM public.pubonly", &["1", "1", "1"]).await;
    rows(&mut su, "SELECT v FROM app.pubonly ORDER BY v", &["2"]).await;
}

/// A function's body finds neither the session's temporary table of a name nor the calling role's
/// own schema, which the session's `"$user"` names: it writes what it was made over. The function a
/// trigger runs stays the one it was made with.
#[tokio::test]
async fn a_body_finds_neither_the_sessions_temporary_table_nor_the_roles_own_schema() {
    let (engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE ROLE wr LOGIN",
            "CREATE SCHEMA wr",
            "GRANT USAGE ON SCHEMA wr TO wr",
            "CREATE TABLE public.auditlog (v INT)",
            "CREATE TABLE wr.auditlog (v INT)",
            "GRANT INSERT, SELECT ON wr.auditlog TO wr",
            "GRANT INSERT ON public.auditlog TO wr",
            "CREATE FUNCTION public.tfu() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO auditlog VALUES (NEW.v); RETURN NEW; END $$",
            "CREATE TABLE public.tu (v INT)",
            "GRANT INSERT ON public.tu TO wr",
            "CREATE TRIGGER tgu BEFORE INSERT ON tu FOR EACH ROW EXECUTE FUNCTION tfu()",
        ],
    )
    .await;
    // `"$user", public`, the default path, puts wr's own schema first for wr's statements, not for
    // the body.
    let mut wr = connect(&engine, "wr").await;
    all(&mut wr, &["INSERT INTO public.tu VALUES (1)"]).await;
    rows(&mut wr, "SELECT count(*) FROM wr.auditlog", &["0"]).await;
    rows(&mut su, "SELECT v FROM public.auditlog", &["1"]).await;
    // Nor does a temporary table of the name stand in for the default schema's.
    all(&mut su, &["INSERT INTO public.tu VALUES (2)"]).await;
    rows(
        &mut su,
        "SELECT v FROM public.auditlog ORDER BY v",
        &["1", "2"],
    )
    .await;
    all(
        &mut su,
        &[
            "CREATE TEMP TABLE auditlog (v INT)",
            "INSERT INTO public.tu VALUES (3)",
        ],
    )
    .await;
    rows(&mut su, "SELECT count(*) FROM auditlog", &["0"]).await;
    rows(
        &mut su,
        "SELECT v FROM public.auditlog ORDER BY v",
        &["1", "2", "3"],
    )
    .await;
    // The function a trigger runs is the one it was made with, whatever the path says later.
    all(
        &mut su,
        &[
            "CREATE SCHEMA x",
            "CREATE TABLE x.marks (v INT)",
            "CREATE FUNCTION x.tfu() RETURNS trigger LANGUAGE nusascript AS \
             $$ BEGIN INSERT INTO x.marks VALUES (NEW.v); RETURN NEW; END $$",
            "SET search_path = x, public",
            "INSERT INTO public.tu VALUES (4)",
        ],
    )
    .await;
    rows(&mut su, "SELECT count(*) FROM x.marks", &["0"]).await;
    rows(
        &mut su,
        "SELECT v FROM public.auditlog ORDER BY v",
        &["1", "2", "3", "4"],
    )
    .await;
}

/// A column of a table a body reads wins over a variable of the same name, for the table the
/// session's search path finds, in a function's body and in a procedure's.
#[tokio::test]
async fn a_column_of_the_table_a_body_finds_wins_over_a_variable_of_its_name() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE SCHEMA app",
            "CREATE TABLE public.tx (y INT)",
            "INSERT INTO public.tx VALUES (1)",
            "SET search_path = app, public",
            "CREATE TABLE app.tx (x INT)",
            "INSERT INTO app.tx VALUES (5)",
            "CREATE TABLE app.out (v INT)",
            "CREATE FUNCTION fx() RETURNS INT LANGUAGE nusascript AS \
             $$ BEGIN DECLARE x INT DEFAULT 99; DECLARE r INT; SELECT x INTO r FROM tx; RETURN r; END $$",
            "CREATE PROCEDURE px() AS \
             $$ BEGIN DECLARE x INT DEFAULT 99; INSERT INTO out SELECT x + 1000 FROM tx; END $$",
            "CALL px()",
        ],
    )
    .await;
    rows(&mut su, "SELECT fx()", &["5"]).await;
    rows(&mut su, "SELECT v FROM app.out", &["1005"]).await;
}

/// An unqualified sequence name in `nextval`, `currval` and `setval` is the sequence of the first
/// schema that has one of the session's search path in a statement, and of the path a body was made
/// under in a body.
#[tokio::test]
async fn an_unqualified_sequence_name_resolves_through_the_search_path() {
    let (_engine, mut su) = setup().await;
    all(
        &mut su,
        &[
            "CREATE SCHEMA app",
            "CREATE SEQUENCE public.sq START 900",
            "CREATE TABLE public.log (v INT)",
            "SET search_path = app, public",
            "CREATE SEQUENCE app.sq START 300",
            "CREATE PROCEDURE ps() AS $$ BEGIN INSERT INTO log VALUES (nextval('sq')); END $$",
        ],
    )
    .await;
    rows(&mut su, "SELECT nextval('sq')", &["300"]).await;
    rows(&mut su, "SELECT currval('sq')", &["300"]).await;
    rows(&mut su, "SELECT nextval('\"sq\"')", &["301"]).await;
    rows(&mut su, "SELECT setval('sq', 400)", &["400"]).await;
    all(&mut su, &["CALL ps()"]).await;
    rows(&mut su, "SELECT v FROM public.log", &["401"]).await;
    all(&mut su, &["SET search_path = public"]).await;
    rows(&mut su, "SELECT nextval('sq')", &["900"]).await;
    all(&mut su, &["CALL app.ps()", "SET search_path = app"]).await;
    rows(
        &mut su,
        "SELECT v FROM public.log ORDER BY v",
        &["401", "402"],
    )
    .await;
    // The procedure's body holds the sequence it was bound to.
    assert_eq!(run(&mut su, "DROP SEQUENCE app.sq").await, err("2BP01"));
    all(&mut su, &["DROP PROCEDURE app.ps", "DROP SEQUENCE app.sq"]).await;
    rows(&mut su, "SELECT nextval('sq')", &["901"]).await;
    all(&mut su, &["DROP SEQUENCE public.sq"]).await;
    assert_eq!(run(&mut su, "SELECT nextval('sq')").await, err("42704"));
}
