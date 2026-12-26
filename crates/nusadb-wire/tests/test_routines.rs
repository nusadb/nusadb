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
async fn a_signature_names_a_routine_without_its_type_modifiers_and_by_any_alias() {
    let (_engine, mut c) = setup().await;
    // Each routine is made and then named by a list that leaves out the declared length,
    // precision or scale, or spells the type another way.
    for (declared, listed) in [
        ("VARCHAR(10)", "varchar"),
        ("VARCHAR(10)", "character varying"),
        ("VARCHAR(10)", "varchar(3)"),
        ("VARCHAR(20)", "CHARACTER VARYING(99)"),
        ("NUMERIC(10,2)", "numeric"),
        ("NUMERIC(5)", "decimal"),
        ("NUMERIC", "numeric(5,1)"),
        ("DECIMAL(5,2)", "numeric"),
        ("CHAR(3)", "char"),
        ("CHAR(3)", "bpchar"),
        ("CHAR(3)", "character(7)"),
        ("CHAR(3)", "BPCHAR(1)"),
        ("CHAR", "bpchar"),
        ("VARCHAR", "varchar"),
        ("INT", "integer"),
        ("INT", "int4"),
        ("BIGINT", "int8"),
        ("FLOAT8", "double precision"),
        ("BOOLEAN", "bool"),
        ("TIMESTAMP(3)", "timestamp"),
        ("BIT(4)", "bit"),
        ("VECTOR(3)", "vector"),
        ("VECTOR(3)", "vector(8)"),
    ] {
        for stmt in ["DROP FUNCTION g({l})", "DROP FUNCTION IF EXISTS g({l})"] {
            let make =
                format!("CREATE FUNCTION g(a {declared}) RETURNS INT LANGUAGE SQL AS 'SELECT 1'");
            assert_eq!(run(&mut c, &make).await, ok(&[]), "{make}");
            let drop = stmt.replace("{l}", listed);
            assert_eq!(run(&mut c, &drop).await, ok(&[]), "{declared}: {drop}");
            assert_eq!(run(&mut c, "SELECT g(NULL)").await, err("42883"), "{drop}");
        }
        let make = format!("CREATE PROCEDURE pv(a {declared}) LANGUAGE SQL AS 'SELECT 1'");
        assert_eq!(run(&mut c, &make).await, ok(&[]), "{make}");
        for sql in [
            format!("ALTER PROCEDURE pv({listed}) OWNER TO CURRENT_USER"),
            format!("COMMENT ON PROCEDURE pv({listed}) IS 'x'"),
            format!("GRANT EXECUTE ON PROCEDURE pv({listed}) TO PUBLIC"),
            format!("DROP PROCEDURE pv({listed})"),
        ] {
            assert_eq!(run(&mut c, &sql).await, ok(&[]), "{declared}: {sql}");
        }
    }
    // A different type is a different signature: TEXT is not VARCHAR(n) or CHAR(n), INT is not
    // BIGINT.
    for (declared, listed) in [
        ("VARCHAR(10)", "text"),
        ("CHAR(3)", "text"),
        ("CHAR(3)", "varchar"),
        ("INT", "bigint"),
        ("NUMERIC(10,2)", "float8"),
    ] {
        let make =
            format!("CREATE FUNCTION h(a {declared}) RETURNS INT LANGUAGE SQL AS 'SELECT 1'");
        assert_eq!(run(&mut c, &make).await, ok(&[]), "{make}");
        for sql in [
            format!("DROP FUNCTION h({listed})"),
            format!("ALTER FUNCTION h({listed}) OWNER TO CURRENT_USER"),
            format!("COMMENT ON FUNCTION h({listed}) IS 'x'"),
            format!("GRANT EXECUTE ON FUNCTION h({listed}) TO PUBLIC"),
            format!("REVOKE EXECUTE ON FUNCTION h({listed}) FROM PUBLIC"),
        ] {
            assert_eq!(run(&mut c, &sql).await, err("42883"), "{declared}: {sql}");
        }
        assert_eq!(
            run(&mut c, "DROP FUNCTION IF EXISTS h(text, int)").await,
            ok(&[])
        );
        assert_eq!(run(&mut c, "SELECT h(NULL)").await, ok(&["1"]));
        assert_eq!(run(&mut c, "DROP FUNCTION h").await, ok(&[]));
    }
    // `bpchar` is a type wherever a type is written.
    for sql in [
        "CREATE TABLE bx (c bpchar(3), d BPCHAR)",
        "INSERT INTO bx VALUES ('ab', 'long text')",
    ] {
        assert_eq!(run(&mut c, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(
        run(&mut c, "INSERT INTO bx VALUES ('abcd', 'x')").await,
        err("22001")
    );
    assert_eq!(
        run(
            &mut c,
            "SELECT CAST('a' AS bpchar), CAST('xyz' AS bpchar(2)), 'ab '::bpchar(5) = 'ab'::char(5)"
        )
        .await,
        ok(&["a|xy|true"])
    );
}

#[tokio::test]
async fn drop_procedure_names_it_by_its_input_parameters_or_by_all_of_them() {
    let (_engine, mut c) = setup().await;
    // Each case: the parameters, the list, and whether the list names the procedure.
    for (i, (params, listed, names)) in [
        ("a INT, OUT b INT, OUT c TEXT", "int", true),
        ("a INT, OUT b INT, OUT c TEXT", "int, int, text", true),
        ("a INT, OUT b INT, OUT c TEXT", "a int, b int, c text", true),
        (
            "a INT, OUT b INT, OUT c TEXT",
            "IN int, OUT int, OUT text",
            true,
        ),
        ("a INT, OUT b INT, OUT c TEXT", "int, int", false),
        ("a INT, OUT b INT, OUT c TEXT", "int, text", false),
        ("a INT, INOUT b INT, OUT c TEXT", "int, int", true),
        ("a INT, INOUT b INT, OUT c TEXT", "int, int, text", true),
        ("a INT, INOUT b INT, OUT c TEXT", "int", false),
        ("a INT, OUT b INT", "int, text", false),
        ("OUT b INT, a INT", "int", true),
        ("OUT b INT, a TEXT", "int, text", true),
        ("OUT b INT, a TEXT", "text", true),
        ("OUT b INT, a TEXT", "OUT int", false),
        (
            "a NUMERIC(10,2), OUT b VARCHAR(5)",
            "numeric, varchar",
            true,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let make = format!("CREATE PROCEDURE p{i}({params}) LANGUAGE SQL AS 'SELECT 1'");
        assert_eq!(run(&mut c, &make).await, ok(&[]), "{make}");
        for verb in ["ALTER", "COMMENT", "DROP"] {
            let sql = match verb {
                "ALTER" => format!("ALTER PROCEDURE p{i}({listed}) OWNER TO CURRENT_USER"),
                "COMMENT" => format!("COMMENT ON PROCEDURE p{i}({listed}) IS 'x'"),
                _ => format!("DROP PROCEDURE p{i}({listed})"),
            };
            let want = if names { ok(&[]) } else { err("42883") };
            assert_eq!(run(&mut c, &sql).await, want, "({params}): {sql}");
        }
        if !names {
            assert_eq!(run(&mut c, &format!("DROP PROCEDURE p{i}")).await, ok(&[]));
        }
    }
}

#[tokio::test]
async fn alter_owner_and_comment_name_a_routine_in_any_schema() {
    let (engine, mut su) = setup().await;
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE SCHEMA sx",
        "GRANT CREATE ON SCHEMA sx TO bob",
        "CREATE FUNCTION sx.f(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE PROCEDURE sx.p(a INT, OUT b INT) LANGUAGE SQL AS 'SELECT a'",
        "ALTER FUNCTION sx.f(int) OWNER TO bob",
        "ALTER PROCEDURE sx.p(int) OWNER TO bob",
        "ALTER FUNCTION IF EXISTS sx.nosuch(int) OWNER TO bob",
        "COMMENT ON FUNCTION sx.f(integer) IS 'the f'",
        "COMMENT ON PROCEDURE sx.p IS 'the p'",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(
        run(&mut su, "ALTER FUNCTION sx.f(text) OWNER TO bob").await,
        err("42883")
    );
    assert_eq!(
        run(&mut su, "ALTER FUNCTION sx.nosuch OWNER TO bob").await,
        err("42883")
    );
    // Unqualified, the routine is the first of the name on the search path.
    assert_eq!(run(&mut su, "SET search_path = sx, public").await, ok(&[]));
    assert_eq!(
        run(&mut su, "ALTER FUNCTION f OWNER TO CURRENT_USER").await,
        ok(&[])
    );
    assert_eq!(run(&mut su, "ALTER FUNCTION f OWNER TO bob").await, ok(&[]));
    assert_eq!(run(&mut su, "RESET search_path").await, ok(&[]));
    assert_eq!(
        run(&mut su, "ALTER FUNCTION f OWNER TO bob").await,
        err("42883")
    );
    // The new owner may drop and replace them.
    let mut bob = connect(&engine, "bob").await;
    assert_eq!(
        run(
            &mut bob,
            "CREATE OR REPLACE FUNCTION sx.f(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a + 1'"
        )
        .await,
        ok(&[])
    );
    assert_eq!(
        run(&mut bob, "DROP PROCEDURE sx.p(int, int)").await,
        ok(&[])
    );
    assert_eq!(run(&mut bob, "DROP FUNCTION sx.f(int)").await, ok(&[]));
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
async fn a_policy_and_a_trigger_call_the_functions_they_were_made_with_whatever_the_search_path() {
    let (engine, mut su) = setup().await;
    for sql in [
        "CREATE ROLE alt LOGIN",
        "CREATE SCHEMA alt",
        "GRANT USAGE, CREATE ON SCHEMA alt TO alt",
        "CREATE TABLE owned (id INT, owner_name TEXT)",
        "INSERT INTO owned VALUES (1, 'alt'), (2, 'other')",
        "CREATE FUNCTION allowed(o TEXT) RETURNS BOOL LANGUAGE SQL AS 'SELECT o = current_user'",
        "ALTER TABLE owned ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON owned USING (allowed(owner_name))",
        "GRANT SELECT ON owned TO alt",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    let mut alt = connect(&engine, "alt").await;
    assert_eq!(
        run(
            &mut alt,
            "CREATE FUNCTION alt.allowed(o TEXT) RETURNS BOOL LANGUAGE SQL AS 'SELECT true'"
        )
        .await,
        ok(&[])
    );
    assert_eq!(
        run(&mut alt, "SET search_path = alt, public").await,
        ok(&[])
    );
    // The policy reads the function it was made with, whatever the reader's search path.
    assert_eq!(run(&mut alt, "SELECT id FROM owned").await, ok(&["1"]));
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
    // How the function is named at CREATE, and how the definition calls it, with `{a}` its
    // argument: `<n>` is a lowercase name, `<N>` the same name in upper case, `<m>` a mixed-case
    // name made in quotes. Some spellings put a literal or a comment the reader must skip in front
    // of the call.
    let spellings = [
        ("<n>", "<n>({a})"),
        ("<n>", "\"<n>\"({a})"),
        ("<n>", "public.<n>({a})"),
        ("<n>", "\"public\".\"<n>\"({a})"),
        ("<n>", "<N>({a})"),
        ("\"<m>\"", "\"<m>\"({a})"),
        ("<n>", "\"<n>\"  ({a})"),
        ("<n>", "public . \"<n>\" ({a})"),
        ("<n>", "\"<n>\"\t\n ({a})"),
        ("<n>", "<n>/* a ( comment */({a})"),
        ("<n>", "<n> -- a ( comment\n({a})"),
        ("<n>", "(CASE WHEN E'\\'' = '\"' THEN 0 ELSE <n>({a}) END)"),
        ("<n>", "(CASE WHEN E'\\'' = '--' THEN 0 ELSE <n>({a}) END)"),
        ("<n>", "(CASE WHEN E'\\'' = '/*' THEN 0 ELSE <n>({a}) END)"),
        ("<n>", "(CASE WHEN e'\\\\\\'' <> '\"' THEN <n>({a}) END)"),
        ("<n>", "(CASE WHEN $q$'$q$ = '\"' THEN 0 ELSE <n>({a}) END)"),
        (
            "<n>",
            "(CASE WHEN 'it''s' = '\"' THEN 0 ELSE \"<n>\"({a}) END)",
        ),
    ];
    // Each definition that keeps SQL text the engine reads where it is used: `<c:x>` is the call
    // with argument `x`.
    let held: [(&str, &[&str]); 10] = [
        (
            "policy using",
            &[
                "CREATE TABLE <t> (v INT)",
                "ALTER TABLE <t> ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY p_<t> ON <t> USING (<c:v> > 0)",
            ],
        ),
        (
            "policy check",
            &[
                "CREATE TABLE <t> (v INT)",
                "ALTER TABLE <t> ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY p_<t> ON <t> FOR INSERT WITH CHECK (<c:v> > 0)",
            ],
        ),
        ("view", &["CREATE VIEW w_<t> AS SELECT <c:1> AS x"]),
        (
            "view in a subquery and a join",
            &[
                "CREATE TABLE <t> (v INT)",
                "CREATE VIEW w_<t> AS SELECT a.v FROM <t> a JOIN <t> b ON a.v = b.v \
                 WHERE a.v IN (SELECT <c:v> FROM <t>)",
            ],
        ),
        (
            "materialized view",
            &["CREATE MATERIALIZED VIEW w_<t> AS SELECT <c:1> AS x"],
        ),
        (
            "default",
            &["CREATE TABLE <t> (id INT, d INT DEFAULT <c:5>)"],
        ),
        ("check", &["CREATE TABLE <t> (v INT CHECK (<c:v> > 0))"]),
        (
            "check added later",
            &[
                "CREATE TABLE <t> (v INT)",
                "ALTER TABLE <t> ADD CONSTRAINT ck_<t> CHECK (<c:v> > 0)",
            ],
        ),
        (
            "domain check",
            &["CREATE DOMAIN d_<t> AS INT CHECK (<c:VALUE> > 0)"],
        ),
        (
            "trigger when",
            &[
                "CREATE TABLE <t> (v INT)",
                "CREATE FUNCTION tf_<t>() RETURNS trigger LANGUAGE nusascript AS \
                 $$ BEGIN RETURN NEW; END $$",
                "CREATE TRIGGER tg_<t> BEFORE INSERT ON <t> FOR EACH ROW \
                 WHEN (<c:NEW.v> > 0) EXECUTE FUNCTION tf_<t>()",
            ],
        ),
    ];
    // A routine body holds the function too: a function of the name made after it is dropped
    // would otherwise be what the body calls.
    let bodies: [(&str, &[&str]); 3] = [
        (
            "sql function",
            &["CREATE FUNCTION b_<t>(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT 1+<cq:v>'"],
        ),
        (
            "script function",
            &[
                "CREATE FUNCTION b_<t>(v INT) RETURNS INT LANGUAGE nusascript AS \
               $$ BEGIN RETURN <c:v>; END $$",
            ],
        ),
        (
            "procedure",
            &[
                "CREATE TABLE <t> (v INT)",
                "CREATE PROCEDURE b_<t>(v INT) LANGUAGE SQL AS \
                 'INSERT INTO <t> VALUES (<cq:v>)'",
            ],
        ),
    ];
    let cases = held
        .iter()
        .map(|kind| (kind, true))
        .chain(bodies.iter().map(|kind| (kind, true)));
    for (k, ((kind, stmts), holds)) in cases.enumerate() {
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
                let mut sql = stmt.replace("<t>", &t);
                for arg in ["v", "1", "5", "NEW.v", "VALUE"] {
                    let with = call.replace("{a}", arg);
                    sql = sql
                        .replace(&format!("<cq:{arg}>"), &with.replace('\'', "''"))
                        .replace(&format!("<c:{arg}>"), &with);
                }
                assert_eq!(run(&mut su, &sql).await, ok(&[]), "{kind}: {sql}");
            }
            let drop = format!("DROP FUNCTION {created}(INT)");
            let want = if holds { err("2BP01") } else { ok(&[]) };
            assert_eq!(run(&mut su, &drop).await, want, "{kind}: {drop}");
            // Dropping it together with CASCADE is refused all the same.
            if holds {
                let cascade = format!("DROP FUNCTION {created}(INT) CASCADE");
                assert_eq!(run(&mut su, &cascade).await, err("2BP01"), "{cascade}");
            }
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
    // A function a policy calls by a quoted name is held, and one of its name and schema is
    // refused while it exists.
    for sql in [
        "CREATE ROLE maker LOGIN",
        "CREATE ROLE reader LOGIN",
        "GRANT CREATE ON SCHEMA public TO maker",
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
    let mut maker = connect(&engine, "maker").await;
    assert_eq!(
        run(
            &mut maker,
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
}

/// `"$user"` in the search path, which the default path starts with, names the schema named after
/// the current role when one exists and is passed over otherwise, for relations and routines alike
/// and for where an unqualified name is created; `SET ROLE` changes the role it names.
#[tokio::test]
async fn the_user_entry_of_the_search_path_names_the_roles_own_schema() {
    let (engine, mut su) = setup().await;
    for sql in [
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE bob LOGIN",
        "GRANT alice TO bob",
        "CREATE SCHEMA alice",
        "GRANT USAGE, CREATE ON SCHEMA alice TO alice",
        "GRANT USAGE ON SCHEMA alice TO bob",
        "CREATE TABLE alice.tu (v INT)",
        "INSERT INTO alice.tu VALUES (1)",
        "CREATE TABLE public.tu (v INT)",
        "INSERT INTO public.tu VALUES (2)",
        "GRANT SELECT ON alice.tu TO alice, bob",
        "GRANT SELECT ON public.tu TO alice, bob",
        "CREATE FUNCTION alice.ua() RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
        "CREATE FUNCTION public.ua() RETURNS INT LANGUAGE SQL AS 'SELECT 2'",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    let mut alice = connect(&engine, "alice").await;
    assert_eq!(
        run(&mut alice, "SHOW search_path").await,
        ok(&["\"$user\", public"])
    );
    for path in ["RESET search_path", "SET search_path = \"$user\", public"] {
        assert_eq!(run(&mut alice, path).await, ok(&[]));
        assert_eq!(
            run(&mut alice, "SELECT current_schema()").await,
            ok(&["alice"])
        );
        assert_eq!(run(&mut alice, "SELECT v FROM tu").await, ok(&["1"]));
        assert_eq!(run(&mut alice, "SELECT ua()").await, ok(&["1"]));
    }
    assert_eq!(
        run(&mut alice, "SHOW search_path").await,
        ok(&["\"$user\", public"])
    );
    assert_eq!(
        run(&mut alice, "SET search_path = public, \"$user\"").await,
        ok(&[])
    );
    assert_eq!(run(&mut alice, "SELECT v FROM tu").await, ok(&["2"]));
    assert_eq!(run(&mut alice, "RESET search_path").await, ok(&[]));
    // An unqualified name is created in the role's own schema, and a view made under the path
    // keeps what it read there for every reader.
    for sql in [
        "CREATE TABLE made (v INT)",
        "CREATE VIEW public.av AS SELECT v, ua() AS u FROM tu",
        "GRANT SELECT ON public.av TO bob",
    ] {
        assert_eq!(run(&mut alice, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(
        run(&mut su, "SELECT count(*) FROM alice.made").await,
        ok(&["0"])
    );
    // A role with no schema of its name passes the entry over.
    let mut bob = connect(&engine, "bob").await;
    assert_eq!(
        run(&mut bob, "SELECT current_schema()").await,
        ok(&["public"])
    );
    assert_eq!(run(&mut bob, "SELECT v FROM tu").await, ok(&["2"]));
    assert_eq!(run(&mut bob, "SELECT ua()").await, ok(&["2"]));
    assert_eq!(run(&mut bob, "SELECT * FROM public.av").await, ok(&["1|1"]));
    // `SET ROLE` makes the entry name the role taken on.
    assert_eq!(run(&mut bob, "SET ROLE alice").await, ok(&[]));
    assert_eq!(
        run(&mut bob, "SELECT current_schema()").await,
        ok(&["alice"])
    );
    assert_eq!(run(&mut bob, "SELECT v FROM tu").await, ok(&["1"]));
    assert_eq!(run(&mut bob, "SELECT ua()").await, ok(&["1"]));
    assert_eq!(run(&mut bob, "RESET ROLE").await, ok(&[]));
    assert_eq!(run(&mut bob, "SELECT v FROM tu").await, ok(&["2"]));
    // The superuser has no schema of its name.
    assert_eq!(
        run(&mut su, "SET search_path = \"$user\", public").await,
        ok(&[])
    );
    assert_eq!(
        run(&mut su, "SELECT current_schema()").await,
        ok(&["public"])
    );
    // A prepared statement resolves through the entry too. The body of a function resolves
    // through the path it was made under, with the entry read for the role making it: one the
    // superuser made under the default path reads the default schema's function, whoever calls it.
    for sql in [
        "RESET search_path",
        "CREATE FUNCTION public.via_ua() RETURNS INT LANGUAGE SQL AS 'SELECT ua()'",
    ] {
        assert_eq!(run(&mut su, sql).await, ok(&[]), "{sql}");
    }
    for sql in [
        "CREATE MATERIALIZED VIEW public.am AS SELECT via_ua() AS x",
        "REFRESH MATERIALIZED VIEW public.am",
        "PREPARE pv AS SELECT v FROM tu",
    ] {
        assert_eq!(run(&mut alice, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(run(&mut alice, "SELECT x FROM public.am").await, ok(&["2"]));
    assert_eq!(run(&mut alice, "SELECT via_ua()").await, ok(&["2"]));
    assert_eq!(run(&mut alice, "EXECUTE pv").await, ok(&["1"]));
    assert_eq!(
        run(&mut su, "REFRESH MATERIALIZED VIEW public.am").await,
        ok(&[])
    );
    assert_eq!(run(&mut su, "SELECT x FROM public.am").await, ok(&["2"]));
}
