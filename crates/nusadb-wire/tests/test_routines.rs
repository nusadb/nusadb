//! Functions and procedures over a connection: routines in any schema, resolved through the search
//! path; `DROP FUNCTION` / `DROP PROCEDURE` with argument types, lists, `IF EXISTS`; who may create,
//! call, replace and drop them; and procedures with `OUT` / `INOUT` parameters.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, Connection, DescribeTarget, FrontendMessage, handle_client};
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

/// What a query answered: each row's cells joined by `|`, or the SQLSTATE of its error.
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

async fn reply(conn: &mut Conn) -> (Answer, Vec<String>) {
    let mut rows = Vec::new();
    let mut columns = Vec::new();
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
            BackendMessage::RowDescription { columns: names } => columns = names,
            BackendMessage::RowDescriptionTyped { columns: typed } => {
                columns = typed.into_iter().map(|(name, _)| name).collect();
            },
            BackendMessage::Error { code, .. } => failure = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    (failure.map_or(Answer::Ok(rows), Answer::Err), columns)
}

async fn run(conn: &mut Conn, sql: &str) -> Answer {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    reply(conn).await.0
}

async fn setup() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let conn = connect(&engine, "nusadb-root").await;
    (engine, conn)
}

#[tokio::test]
async fn a_routine_lives_in_a_schema_and_resolves_through_the_search_path() {
    let (_engine, mut c) = setup().await;
    for sql in [
        "CREATE SCHEMA sq",
        "CREATE FUNCTION sq.f() RETURNS INT LANGUAGE SQL AS 'SELECT 42'",
        "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
        "CREATE TABLE log (v INT)",
        "CREATE PROCEDURE sq.p(v INT) LANGUAGE SQL AS 'INSERT INTO log VALUES (v)'",
    ] {
        assert_eq!(run(&mut c, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(run(&mut c, "SELECT sq.f(), f()").await, ok(&["42|1"]));
    assert_eq!(run(&mut c, "SELECT public.f()").await, ok(&["1"]));
    // Unqualified: the first schema of the search path that holds one.
    assert_eq!(run(&mut c, "SET search_path = sq, public").await, ok(&[]));
    assert_eq!(run(&mut c, "SELECT f()").await, ok(&["42"]));
    assert_eq!(run(&mut c, "CALL p(7)").await, ok(&[]));
    assert_eq!(run(&mut c, "RESET search_path").await, ok(&[]));
    assert_eq!(run(&mut c, "CALL p(8)").await, err("42883"));
    assert_eq!(run(&mut c, "CALL sq.p(9)").await, ok(&[]));
    assert_eq!(
        run(&mut c, "SELECT v FROM log ORDER BY v").await,
        ok(&["7", "9"])
    );
    // A name is unique per schema; OR REPLACE replaces in that schema only.
    assert_eq!(
        run(
            &mut c,
            "CREATE FUNCTION sq.f() RETURNS INT LANGUAGE SQL AS 'SELECT 0'"
        )
        .await,
        err("42723")
    );
    assert_eq!(
        run(
            &mut c,
            "CREATE OR REPLACE FUNCTION sq.f() RETURNS INT LANGUAGE SQL AS 'SELECT 43'"
        )
        .await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "SELECT sq.f(), f()").await, ok(&["43|1"]));
    // A routine is created in the current schema when unqualified.
    assert_eq!(run(&mut c, "SET search_path = sq").await, ok(&[]));
    assert_eq!(
        run(
            &mut c,
            "CREATE FUNCTION g() RETURNS INT LANGUAGE SQL AS 'SELECT 5'"
        )
        .await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "RESET search_path").await, ok(&[]));
    assert_eq!(run(&mut c, "SELECT sq.g()").await, ok(&["5"]));
    assert_eq!(
        run(
            &mut c,
            "SELECT routine_schema, routine_name FROM information_schema.routines \
             WHERE routine_schema = 'sq' ORDER BY 2"
        )
        .await,
        ok(&["sq|f", "sq|g", "sq|p"])
    );
    // The catalogs record the schema.
    assert_eq!(
        run(
            &mut c,
            "SELECT schema, name FROM nusadb_functions WHERE name = 'g'"
        )
        .await,
        ok(&["sq|g"])
    );
    // A schema that does not exist.
    assert_eq!(
        run(
            &mut c,
            "CREATE FUNCTION nosuch.h() RETURNS INT LANGUAGE SQL AS 'SELECT 1'"
        )
        .await,
        err("3F000")
    );
    // DROP SCHEMA refuses a schema holding routines, and CASCADE drops them.
    assert_eq!(run(&mut c, "DROP SCHEMA sq").await, err("2BP01"));
    assert_eq!(run(&mut c, "DROP SCHEMA sq CASCADE").await, ok(&[]));
    assert_eq!(run(&mut c, "SELECT f()").await, ok(&["1"]));
    assert_eq!(run(&mut c, "CREATE SCHEMA sq").await, ok(&[]));
    assert_eq!(run(&mut c, "SELECT sq.f()").await, err("42883"));
}

#[tokio::test]
async fn drop_names_routines_with_or_without_schema_and_argument_types() {
    let (_engine, mut c) = setup().await;
    for sql in [
        "CREATE SCHEMA sq",
        "CREATE FUNCTION f(a INT, b INT) RETURNS INT LANGUAGE SQL AS 'SELECT a + b'",
        "CREATE FUNCTION sq.f(a TEXT) RETURNS TEXT LANGUAGE SQL AS 'SELECT a'",
        "CREATE PROCEDURE p3(a TEXT, b INT) LANGUAGE SQL AS 'SELECT 1'",
        "CREATE PROCEDURE p4(a INT, OUT b INT) LANGUAGE SQL AS 'SELECT a'",
        "CREATE PROCEDURE p5() LANGUAGE SQL AS 'SELECT 1'",
    ] {
        assert_eq!(run(&mut c, sql).await, ok(&[]), "{sql}");
    }
    // The types listed must be the routine's input parameters'.
    assert_eq!(
        run(&mut c, "DROP PROCEDURE p3(INT, TEXT)").await,
        err("42883")
    );
    assert_eq!(
        run(&mut c, "DROP PROCEDURE IF EXISTS p3(INT, TEXT)").await,
        ok(&[])
    );
    assert_eq!(
        run(&mut c, "DROP PROCEDURE IF EXISTS p3(TEXT, INT)").await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "CALL p3('a', 1)").await, err("42883"));
    // An OUT parameter does not identify a procedure; a name in the list is allowed.
    assert_eq!(run(&mut c, "DROP PROCEDURE p4(a INT)").await, ok(&[]));
    assert_eq!(run(&mut c, "DROP FUNCTION sq.f(INT)").await, err("42883"));
    assert_eq!(
        run(&mut c, "DROP FUNCTION f(INT, INT), sq.f(TEXT) RESTRICT").await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "DROP FUNCTION f").await, err("42883"));
    assert_eq!(
        run(&mut c, "DROP FUNCTION IF EXISTS f, nosuch.f()").await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "DROP FUNCTION nosuch.f()").await, err("3F000"));
    // A procedure is not a function.
    assert_eq!(run(&mut c, "DROP FUNCTION p5").await, err("42883"));
    assert_eq!(run(&mut c, "DROP PROCEDURE p5 CASCADE").await, ok(&[]));
}

#[tokio::test]
async fn creating_calling_replacing_and_dropping_routines_need_their_privileges() {
    let (engine, mut su) = setup().await;
    for sql in [
        "CREATE ROLE u LOGIN",
        "CREATE ROLE v LOGIN",
        "CREATE SCHEMA closed",
        "CREATE SCHEMA open",
        "GRANT USAGE, CREATE ON SCHEMA open TO u",
        "CREATE FUNCTION closed.f() RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
        "CREATE FUNCTION pubf() RETURNS INT LANGUAGE SQL AS 'SELECT 2'",
        "CREATE PROCEDURE pubp() LANGUAGE SQL AS 'SELECT 1'",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    let mut u = connect(&engine, "u").await;
    // CREATE on the schema is needed to make a routine there.
    assert_eq!(
        run(
            &mut u,
            "CREATE FUNCTION closed.g() RETURNS INT LANGUAGE SQL AS 'SELECT 1'"
        )
        .await,
        err("42501")
    );
    assert_eq!(
        run(
            &mut u,
            "CREATE FUNCTION open.g() RETURNS INT LANGUAGE SQL AS 'SELECT 3'"
        )
        .await,
        ok(&[])
    );
    // USAGE on the schema is needed to call a routine in it.
    assert_eq!(run(&mut u, "SELECT closed.f()").await, err("42501"));
    assert_eq!(run(&mut u, "SELECT open.g(), pubf()").await, ok(&["3|2"]));
    // EXECUTE is held by every role until revoked from PUBLIC.
    assert_eq!(
        run(&mut su, "REVOKE EXECUTE ON FUNCTION pubf() FROM PUBLIC").await,
        ok(&[])
    );
    assert_eq!(
        run(&mut su, "REVOKE EXECUTE ON PROCEDURE pubp FROM PUBLIC").await,
        ok(&[])
    );
    assert_eq!(run(&mut u, "SELECT pubf()").await, err("42501"));
    assert_eq!(run(&mut u, "CALL pubp()").await, err("42501"));
    assert_eq!(
        run(&mut su, "GRANT EXECUTE ON FUNCTION pubf TO u").await,
        ok(&[])
    );
    assert_eq!(run(&mut u, "SELECT pubf()").await, ok(&["2"]));
    // Only the owner replaces or drops a routine.
    let mut v = connect(&engine, "v").await;
    assert_eq!(
        run(&mut su, "GRANT USAGE, CREATE ON SCHEMA open TO v").await,
        ok(&[])
    );
    assert_eq!(
        run(
            &mut v,
            "CREATE OR REPLACE FUNCTION open.g() RETURNS INT LANGUAGE SQL AS 'SELECT 9'"
        )
        .await,
        err("42501")
    );
    assert_eq!(run(&mut v, "DROP FUNCTION open.g()").await, err("42501"));
    assert_eq!(run(&mut u, "DROP FUNCTION open.g()").await, ok(&[]));
    // A routine made again under the name starts callable by every role.
    assert_eq!(run(&mut su, "DROP FUNCTION pubf").await, ok(&[]));
    assert_eq!(
        run(
            &mut su,
            "CREATE FUNCTION pubf() RETURNS INT LANGUAGE SQL AS 'SELECT 4'"
        )
        .await,
        ok(&[])
    );
    assert_eq!(run(&mut v, "SELECT pubf()").await, ok(&["4"]));
}

#[tokio::test]
async fn another_role_cannot_put_its_function_in_front_of_a_policy_or_a_trigger() {
    let (engine, mut su) = setup().await;
    for sql in [
        "CREATE ROLE evil LOGIN",
        "CREATE SCHEMA evil",
        "GRANT USAGE, CREATE ON SCHEMA evil TO evil",
        "CREATE TABLE secret (id INT, owner_name TEXT)",
        "INSERT INTO secret VALUES (1, 'evil'), (2, 'other')",
        "CREATE FUNCTION allowed(o TEXT) RETURNS BOOL LANGUAGE SQL AS 'SELECT o = current_user'",
        "ALTER TABLE secret ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON secret USING (allowed(owner_name))",
        "GRANT SELECT ON secret TO evil",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    let mut evil = connect(&engine, "evil").await;
    assert_eq!(
        run(
            &mut evil,
            "CREATE FUNCTION evil.allowed(o TEXT) RETURNS BOOL LANGUAGE SQL AS 'SELECT true'"
        )
        .await,
        ok(&[])
    );
    assert_eq!(
        run(&mut evil, "SET search_path = evil, public").await,
        ok(&[])
    );
    // The policy reads the function it was made with, whatever the reader's search path.
    assert_eq!(run(&mut evil, "SELECT id FROM secret").await, ok(&["1"]));
    // A trigger keeps the function it named when it was made.
    for sql in [
        "CREATE TABLE audit (x TEXT)",
        "CREATE FUNCTION tf() RETURNS TRIGGER LANGUAGE nusascript AS \
         'BEGIN INSERT INTO audit VALUES (''public''); RETURN NEW; END'",
        "CREATE TABLE w (a INT)",
        "CREATE TRIGGER tw AFTER INSERT ON w FOR EACH ROW EXECUTE FUNCTION tf()",
        "CREATE SCHEMA other",
        "CREATE FUNCTION other.tf() RETURNS TRIGGER LANGUAGE nusascript AS \
         'BEGIN INSERT INTO audit VALUES (''other''); RETURN NEW; END'",
        "CREATE TRIGGER tw2 AFTER INSERT ON w FOR EACH ROW EXECUTE FUNCTION other.tf()",
        "SET search_path = other, public",
        "INSERT INTO w VALUES (1)",
        "RESET search_path",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(
        run(&mut su, "SELECT x FROM audit ORDER BY x").await,
        ok(&["other", "public"])
    );
}

#[tokio::test]
async fn call_takes_every_parameter_and_returns_the_output_ones_as_a_row() {
    let (engine, mut c) = setup().await;
    for sql in [
        "CREATE PROCEDURE p(INOUT x INT) LANGUAGE SQL AS 'SELECT x * 2'",
        "CREATE PROCEDURE p2(IN a INT, OUT b INT) LANGUAGE SQL AS 'SELECT a * 2'",
        "CREATE PROCEDURE p3(a INT, OUT b INT, c INT) LANGUAGE SQL AS 'SELECT $1 + $2'",
        "CREATE PROCEDURE p4(OUT b INT, OUT c TEXT) LANGUAGE SQL AS 'SELECT 7, ''x'''",
        "CREATE PROCEDURE p5(OUT b INT) LANGUAGE SQL AS 'SELECT 1 WHERE false'",
        "CREATE TABLE tq (a INT, x INT)",
        "INSERT INTO tq VALUES (10, 20)",
        "CREATE PROCEDURE p6(a INT, OUT b INT) LANGUAGE SQL AS \
         'INSERT INTO tq VALUES (a, a); SELECT count(*) FROM tq'",
        // A column of the name wins over the parameter.
        "CREATE PROCEDURE p7(x INT, OUT r INT) LANGUAGE SQL AS 'SELECT x FROM tq WHERE a = 10'",
        "CREATE PROCEDURE p8(INOUT n INT, OUT s TEXT) AS \
         'BEGIN SET n = n + 10; SET s = ''done''; END'",
    ] {
        assert_eq!(run(&mut c, sql).await, ok(&[]), "{sql}");
    }
    send(
        &mut c,
        FrontendMessage::Query {
            sql: "CALL p(3)".to_owned(),
        },
    )
    .await;
    assert_eq!(reply(&mut c).await, (ok(&["6"]), vec!["x".to_owned()]));
    assert_eq!(run(&mut c, "CALL p2(3, NULL)").await, ok(&["6"]));
    assert_eq!(run(&mut c, "CALL p2(3)").await, err("42883"));
    assert_eq!(run(&mut c, "CALL p3(1, NULL, 2)").await, ok(&["3"]));
    assert_eq!(run(&mut c, "CALL p4(NULL, NULL)").await, ok(&["7|x"]));
    assert_eq!(run(&mut c, "CALL p5(NULL)").await, err("XX000"));
    assert_eq!(run(&mut c, "CALL p6(1, NULL)").await, ok(&["2"]));
    assert_eq!(run(&mut c, "CALL p7(1, NULL)").await, ok(&["20"]));
    assert_eq!(run(&mut c, "CALL p8(1, NULL)").await, ok(&["11|done"]));
    // A SQL body whose last statement returns no row cannot fill the output parameters.
    assert_eq!(
        run(
            &mut c,
            "CREATE PROCEDURE p9(OUT b INT) LANGUAGE SQL AS 'INSERT INTO tq VALUES (1, 1)'"
        )
        .await,
        err("42P13")
    );
    // The catalog records every parameter's mode and type.
    assert_eq!(
        run(
            &mut c,
            "SELECT out_params, param_names, params FROM nusadb_procedures WHERE name = 'p3'"
        )
        .await,
        ok(&["b|a,c|i1:a3:INTo1:b3:INTi1:c3:INT"])
    );
    // Over the extended protocol, Describe of the portal reports the output row.
    let mut x = connect(&engine, "nusadb-root").await;
    send(
        &mut x,
        FrontendMessage::Parse {
            name: String::new(),
            sql: "CALL p4(NULL, NULL)".to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(
        &mut x,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: Vec::new(),
            result_formats: Vec::new(),
        },
    )
    .await;
    send(
        &mut x,
        FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: String::new(),
        },
    )
    .await;
    send(
        &mut x,
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
    )
    .await;
    send(&mut x, FrontendMessage::Sync).await;
    assert_eq!(
        reply(&mut x).await,
        (ok(&["7|x"]), vec!["b".to_owned(), "c".to_owned()])
    );
}

#[tokio::test]
async fn a_function_a_stored_definition_calls_is_not_dropped_from_under_it() {
    let (engine, mut su) = setup().await;
    for sql in [
        "CREATE ROLE w LOGIN",
        "CREATE SCHEMA hidden",
        "GRANT CREATE ON SCHEMA hidden TO w",
        "CREATE TABLE thj (id INT, v INT)",
        "INSERT INTO thj VALUES (1, 1), (2, -5)",
        "CREATE FUNCTION hj(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE FUNCTION vf(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "ALTER TABLE thj ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY phj ON thj USING (hj(v) > 0)",
        "CREATE VIEW vv AS SELECT vf(id) AS x FROM thj",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    // The policy and the view keep their functions: the drop is refused, CASCADE too.
    assert_eq!(run(&mut su, "DROP FUNCTION hj(INT)").await, err("2BP01"));
    assert_eq!(run(&mut su, "DROP FUNCTION vf CASCADE").await, err("2BP01"));
    assert_eq!(run(&mut su, "DROP VIEW vv").await, ok(&[]));
    assert_eq!(run(&mut su, "DROP FUNCTION vf").await, ok(&[]));
    assert_eq!(run(&mut su, "DROP POLICY phj ON thj").await, ok(&[]));
    assert_eq!(run(&mut su, "DROP FUNCTION hj").await, ok(&[]));
    // An unqualified name is not created in a schema the role cannot look up.
    let mut w = connect(&engine, "w").await;
    assert_eq!(run(&mut w, "SET search_path = hidden").await, ok(&[]));
    assert_eq!(
        run(
            &mut w,
            "CREATE FUNCTION g() RETURNS INT LANGUAGE SQL AS 'SELECT 1'"
        )
        .await,
        err("3F000")
    );
    assert_eq!(
        run(
            &mut w,
            "CREATE FUNCTION hidden.g() RETURNS INT LANGUAGE SQL AS 'SELECT 1'"
        )
        .await,
        ok(&[])
    );
}

#[tokio::test]
async fn a_function_is_held_however_a_definition_spells_its_name() {
    let (engine, mut su) = setup().await;
    // How the function is named at CREATE, and how the definition calls it: `<n>` is a lowercase
    // name, `<N>` the same name in upper case, `<m>` a mixed-case name made in quotes.
    let spellings = [
        ("<n>", "<n>"),
        ("<n>", "\"<n>\""),
        ("<n>", "public.<n>"),
        ("<n>", "\"public\".\"<n>\""),
        ("<n>", "<N>"),
        ("\"<m>\"", "\"<m>\""),
        ("<n>", "\"<n>\"  "),
        ("<n>", "public . \"<n>\" "),
    ];
    let kinds: [(&str, &[&str]); 12] = [
        (
            "policy using",
            &[
                "CREATE TABLE <t> (v INT)",
                "ALTER TABLE <t> ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY p_<t> ON <t> USING (<c>(v) > 0)",
            ],
        ),
        (
            "policy check",
            &[
                "CREATE TABLE <t> (v INT)",
                "ALTER TABLE <t> ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY p_<t> ON <t> FOR INSERT WITH CHECK (<c>(v) > 0)",
            ],
        ),
        ("view", &["CREATE VIEW w_<t> AS SELECT <c>(1) AS x"]),
        (
            "materialized view",
            &["CREATE MATERIALIZED VIEW w_<t> AS SELECT <c>(1) AS x"],
        ),
        (
            "default",
            &["CREATE TABLE <t> (id INT, d INT DEFAULT <c>(5))"],
        ),
        (
            "generated",
            &["CREATE TABLE <t> (v INT, g INT GENERATED ALWAYS AS (<c>(v)) STORED)"],
        ),
        ("check", &["CREATE TABLE <t> (v INT CHECK (<c>(v) > 0))"]),
        (
            "domain check",
            &["CREATE DOMAIN d_<t> AS INT CHECK (<c>(VALUE) > 0)"],
        ),
        (
            "trigger when",
            &[
                "CREATE TABLE <t> (v INT)",
                "CREATE FUNCTION tf_<t>() RETURNS trigger LANGUAGE nusascript AS \
                 $$ BEGIN RETURN NEW; END $$",
                "CREATE TRIGGER tg_<t> BEFORE INSERT ON <t> FOR EACH ROW \
                 WHEN (<c>(NEW.v) > 0) EXECUTE FUNCTION tf_<t>()",
            ],
        ),
        (
            "sql function",
            &["CREATE FUNCTION b_<t>(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT 1+<cq>(v)'"],
        ),
        (
            "script function",
            &[
                "CREATE FUNCTION b_<t>(v INT) RETURNS INT LANGUAGE nusascript AS \
               $$ BEGIN RETURN <c>/* a comment */(v); END $$",
            ],
        ),
        (
            "procedure",
            &[
                "CREATE TABLE <t> (v INT)",
                "CREATE PROCEDURE b_<t>(v INT) LANGUAGE SQL AS \
                 'INSERT INTO <t> VALUES (<cq>(v))'",
            ],
        ),
    ];
    for (k, (kind, stmts)) in kinds.iter().enumerate() {
        for (i, (created, call)) in spellings.iter().enumerate() {
            let n = format!("qf{k}_{i}");
            let fill = |text: &str| {
                text.replace("<n>", &n)
                    .replace("<N>", &n.to_uppercase())
                    .replace("<m>", &format!("Mq{k}_{i}"))
            };
            let (created, call) = (fill(created), fill(call));
            let t = format!("t{k}_{i}");
            let create = format!(
                "CREATE FUNCTION {created}(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 1'"
            );
            assert_eq!(run(&mut su, &create).await, ok(&[]), "{create}");
            for stmt in *stmts {
                let sql = stmt
                    .replace("<t>", &t)
                    .replace("<cq>", &call.replace('\'', "''"))
                    .replace("<c>", &call);
                assert_eq!(run(&mut su, &sql).await, ok(&[]), "{kind}: {sql}");
            }
            let drop = format!("DROP FUNCTION {created}(INT)");
            assert_eq!(run(&mut su, &drop).await, err("2BP01"), "{kind}: {drop}");
        }
    }
    // The function a trigger runs, spelled in quotes and in another case.
    for sql in [
        "CREATE TABLE trg (v INT)",
        "CREATE FUNCTION \"TrgQ\"() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN RETURN NEW; END $$",
        "CREATE TRIGGER trg_q BEFORE INSERT ON trg FOR EACH ROW EXECUTE FUNCTION \"TrgQ\"()",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(run(&mut su, "DROP FUNCTION \"TrgQ\"()").await, err("2BP01"));
    // A policy calling a quoted name keeps it, so no other role can plant one in its place.
    for sql in [
        "CREATE ROLE planter LOGIN",
        "CREATE ROLE reader LOGIN",
        "GRANT CREATE ON SCHEMA public TO planter",
        "CREATE FUNCTION gate(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE TABLE guarded (id INT, v INT)",
        "INSERT INTO guarded VALUES (1, 1), (2, -5)",
        "ALTER TABLE guarded ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY gp ON guarded USING (\"gate\"(v) > 0)",
        "GRANT SELECT ON guarded TO reader",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(run(&mut su, "DROP FUNCTION gate(INT)").await, err("2BP01"));
    let mut planter = connect(&engine, "planter").await;
    assert_eq!(
        run(
            &mut planter,
            "CREATE FUNCTION gate(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT 1'"
        )
        .await,
        err("42723")
    );
    let mut reader = connect(&engine, "reader").await;
    assert_eq!(
        run(&mut reader, "SELECT id, v FROM guarded ORDER BY id").await,
        ok(&["1|1"])
    );
    // Functions dropped together do not hold each other, and a body may call its own function.
    for sql in [
        "CREATE FUNCTION inner_f(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE FUNCTION outer_f(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT inner_f(a)'",
        "CREATE FUNCTION self_f(a INT) RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN IF a > 0 THEN RETURN self_f(a - 1); END IF; RETURN 0; END $$",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    // The checks a VARCHAR(n) column comes with call a built-in, never a function of the name.
    for sql in [
        "CREATE SCHEMA lib",
        "CREATE TABLE named (v VARCHAR(5), c CHAR(3))",
        "CREATE FUNCTION lib.length(a TEXT) RETURNS INT LANGUAGE SQL AS 'SELECT 0'",
        "CREATE FUNCTION lib.rtrim(a TEXT, b TEXT) RETURNS TEXT LANGUAGE SQL AS 'SELECT a'",
        "DROP FUNCTION lib.length",
        "DROP FUNCTION lib.rtrim",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(run(&mut su, "DROP FUNCTION inner_f").await, err("2BP01"));
    assert_eq!(
        run(&mut su, "DROP FUNCTION inner_f, outer_f").await,
        ok(&[])
    );
    assert_eq!(run(&mut su, "DROP FUNCTION self_f").await, ok(&[]));
}
