//! Multi-statement simple queries, and statements of an open transaction block run through the
//! extended protocol and COPY, driven over an in-memory duplex stream against a real
//! `BtreeEngine`.

#![allow(
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{
    BackendMessage, Connection, DescribeTarget, FrontendMessage, TxnStatus, handle_client,
};
use tokio::io::DuplexStream;

type Conn = Connection<DuplexStream>;

async fn send(conn: &mut Conn, msg: FrontendMessage) {
    conn.write_frame(&msg.encode().unwrap()).await.unwrap();
}

async fn next(conn: &mut Conn) -> BackendMessage {
    let frame = conn.read_frame().await.unwrap().unwrap();
    BackendMessage::decode(&frame).unwrap()
}

/// Connect as `user` and consume the handshake up to the first `ReadyForQuery`.
async fn open(
    engine: &Arc<dyn StorageEngine>,
    user: &str,
) -> (Conn, tokio::task::JoinHandle<std::io::Result<()>>) {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: user.to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    while !matches!(next(&mut conn).await, BackendMessage::ReadyForQuery(_)) {}
    (conn, handle)
}

/// Render one backend message compactly: `C:<tag>`, `E:<sqlstate>`, `D:<fields>`, `T` for a row
/// description, `Z:<I|T|E>`, or the message's debug form.
fn render(msg: &BackendMessage) -> String {
    match msg {
        BackendMessage::CommandComplete { tag } => format!("C:{tag}"),
        BackendMessage::Error { code, .. } => format!("E:{code}"),
        BackendMessage::DataRow { values } => {
            let fields: Vec<String> = values
                .iter()
                .map(|v| {
                    v.as_ref().map_or_else(
                        || "NULL".to_owned(),
                        |b| String::from_utf8_lossy(b).into_owned(),
                    )
                })
                .collect();
            format!("D:{}", fields.join(","))
        },
        BackendMessage::RowDescription { .. } | BackendMessage::RowDescriptionTyped { .. } => {
            "T".to_owned()
        },
        BackendMessage::ReadyForQuery(status) => match status {
            TxnStatus::Idle => "Z:I".to_owned(),
            TxnStatus::InTransaction => "Z:T".to_owned(),
            TxnStatus::Failed => "Z:E".to_owned(),
        },
        other => format!("{other:?}"),
    }
}

/// Every message up to and including `ReadyForQuery`, rendered.
async fn until_ready(conn: &mut Conn) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let msg = next(conn).await;
        let done = matches!(msg, BackendMessage::ReadyForQuery(_));
        out.push(render(&msg));
        if done {
            return out;
        }
    }
}

/// Send a simple query and return its rendered response.
async fn q(conn: &mut Conn, sql: &str) -> Vec<String> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    until_ready(conn).await
}

/// Run `sql` through Parse / Bind / Describe(portal) / Execute / Sync with text parameters.
async fn ext(conn: &mut Conn, sql: &str, params: &[&str]) -> Vec<String> {
    for msg in [
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: vec![],
        },
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: params.iter().map(|p| Some(p.as_bytes().to_vec())).collect(),
            result_formats: vec![],
        },
        FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: String::new(),
        },
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
        FrontendMessage::Sync,
    ] {
        send(conn, msg).await;
    }
    until_ready(conn)
        .await
        .into_iter()
        .filter(|m| m != "ParseComplete" && m != "BindComplete" && m != "NoData")
        .collect()
}

/// `COPY ... FROM STDIN` with `data` as the whole payload.
async fn copy_in(conn: &mut Conn, sql: &str, data: &[u8]) -> Vec<String> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    match next(conn).await {
        BackendMessage::CopyInResponse { .. } => {},
        other => {
            let mut out = vec![render(&other)];
            if !matches!(other, BackendMessage::ReadyForQuery(_)) {
                out.extend(until_ready(conn).await);
            }
            return out;
        },
    }
    send(
        conn,
        FrontendMessage::CopyData {
            data: data.to_vec(),
        },
    )
    .await;
    send(conn, FrontendMessage::CopyDone).await;
    until_ready(conn).await
}

#[tokio::test]
async fn multi_statement_query_runs_each_statement_in_one_implicit_transaction() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, handle) = open(&engine, "nusadb-root").await;

    // Each statement sends its own result; one ReadyForQuery ends the message.
    assert_eq!(
        q(&mut c, "SELECT 1; SELECT 2").await,
        ["T", "D:1", "C:SELECT 1", "T", "D:2", "C:SELECT 1", "Z:I"]
    );
    assert_eq!(
        q(
            &mut c,
            "CREATE TABLE ms (id INT); INSERT INTO ms VALUES (1);"
        )
        .await,
        ["C:CREATE TABLE", "C:INSERT 1", "Z:I"]
    );
    // A `;` inside a string, a dollar-quoted body or a comment does not split.
    assert_eq!(
        q(&mut c, "SELECT 'a;b'; SELECT $$x;y$$ -- c; d\n").await,
        [
            "T",
            "D:a;b",
            "C:SELECT 1",
            "T",
            "D:x;y",
            "C:SELECT 1",
            "Z:I"
        ]
    );

    // An error stops the query and rolls back everything it ran.
    assert_eq!(
        q(
            &mut c,
            "INSERT INTO ms VALUES (2); SELECT 1/0; INSERT INTO ms VALUES (3)"
        )
        .await,
        ["C:INSERT 1", "T", "E:22012", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT id FROM ms ORDER BY id").await,
        ["T", "D:1", "C:SELECT 1", "Z:I"]
    );

    // COMMIT ends the implicit transaction early; what follows runs in a new one.
    assert_eq!(
        q(
            &mut c,
            "INSERT INTO ms VALUES (4); COMMIT; INSERT INTO ms VALUES (5); SELECT 1/0"
        )
        .await,
        [
            "C:INSERT 1",
            "C:COMMIT",
            "C:INSERT 1",
            "T",
            "E:22012",
            "Z:I"
        ]
    );
    assert_eq!(
        q(&mut c, "SELECT id FROM ms ORDER BY id").await,
        ["T", "D:1", "D:4", "C:SELECT 2", "Z:I"]
    );

    // BEGIN turns the implicit transaction into a block that keeps what already ran, and the
    // block stays open after the query.
    assert_eq!(
        q(
            &mut c,
            "INSERT INTO ms VALUES (6); BEGIN; INSERT INTO ms VALUES (7)"
        )
        .await,
        ["C:INSERT 1", "C:BEGIN", "C:INSERT 1", "Z:T"]
    );
    assert_eq!(q(&mut c, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM ms").await,
        ["T", "D:2", "C:SELECT 1", "Z:I"]
    );

    // Savepoints need a transaction block, and BEGIN options can only come first.
    assert_eq!(
        q(&mut c, "SELECT 1; SAVEPOINT a").await,
        ["T", "D:1", "C:SELECT 1", "E:25P01", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT 1; BEGIN ISOLATION LEVEL SERIALIZABLE").await,
        ["T", "D:1", "C:SELECT 1", "E:25001", "Z:I"]
    );
    assert_eq!(
        q(
            &mut c,
            "BEGIN; INSERT INTO ms VALUES (8); SAVEPOINT a; INSERT INTO ms VALUES (9); \
             ROLLBACK TO a; COMMIT"
        )
        .await,
        [
            "C:BEGIN",
            "C:INSERT 1",
            "C:SAVEPOINT",
            "C:INSERT 1",
            "C:ROLLBACK",
            "C:COMMIT",
            "Z:I"
        ]
    );

    // A statement refused before it reaches the engine still rolls back what ran before it.
    assert_eq!(
        q(&mut c, "INSERT INTO ms VALUES (13); SAVEPOINT a").await,
        ["C:INSERT 1", "E:25P01", "Z:I"]
    );

    // Inside an explicit block the statements run in it, and an error fails the block.
    assert_eq!(q(&mut c, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    assert_eq!(
        q(&mut c, "INSERT INTO ms VALUES (10); SELECT 1/0; SELECT 2").await,
        ["C:INSERT 1", "T", "E:22012", "Z:E"]
    );
    assert_eq!(q(&mut c, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);

    // Nothing runs when any statement fails to parse, and COPY must be sent on its own.
    assert_eq!(
        q(&mut c, "INSERT INTO ms VALUES (11); SELEC 2").await,
        ["E:42601", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "INSERT INTO ms VALUES (12); COPY ms FROM STDIN").await,
        ["E:0A000", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT id FROM ms ORDER BY id").await,
        ["T", "D:1", "D:4", "D:8", "C:SELECT 3", "Z:I"]
    );

    // A query with no statement at all is an error; a dollar-quoted string with a digit tag is
    // one string, not three statements.
    assert_eq!(q(&mut c, ";;").await, ["E:42601", "Z:I"]);
    assert_eq!(q(&mut c, "-- only a comment").await, ["E:42601", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT $1$; SELECT 2; SELECT $1$").await,
        ["T", "D:; SELECT 2; SELECT ", "C:SELECT 1", "Z:I"]
    );

    // The extended protocol still takes exactly one statement.
    assert_eq!(
        ext(&mut c, "SELECT 1; SELECT 2", &[]).await,
        ["E:42601", "Z:I"]
    );

    drop(c);
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn extended_protocol_and_copy_see_the_blocks_own_uncommitted_table() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut root, root_handle) = open(&engine, "nusadb-root").await;
    for sql in [
        "CREATE ROLE alice LOGIN",
        "GRANT CREATE ON SCHEMA public TO alice",
        "CREATE TABLE secret (id INT)",
        "CREATE TABLE shared (id INT)",
    ] {
        assert_eq!(q(&mut root, sql).await.last().unwrap(), "Z:I", "{sql}");
    }

    let (mut a, a_handle) = open(&engine, "alice").await;
    assert_eq!(q(&mut a, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    assert_eq!(
        q(&mut a, "CREATE TABLE own_t (id INT)").await,
        ["C:CREATE TABLE", "Z:T"]
    );
    // The owner of a table created in this block may use it through Parse/Bind/Execute, exactly as
    // through a simple query.
    assert_eq!(
        ext(&mut a, "INSERT INTO own_t VALUES ($1)", &["5"]).await,
        ["C:INSERT 1", "Z:T"]
    );
    assert_eq!(
        ext(&mut a, "UPDATE own_t SET id = $1 WHERE id = 5", &["6"]).await,
        ["C:UPDATE 1", "Z:T"]
    );
    assert_eq!(
        ext(&mut a, "SELECT id FROM own_t WHERE id = $1", &["6"]).await,
        ["T", "D:6", "C:SELECT 1", "Z:T"]
    );
    assert_eq!(
        ext(&mut a, "DELETE FROM own_t WHERE id = $1", &["6"]).await,
        ["C:DELETE 1", "Z:T"]
    );
    // COPY runs in the block too.
    assert_eq!(
        copy_in(&mut a, "COPY own_t FROM STDIN", b"7\n").await,
        ["C:COPY 1", "Z:T"]
    );
    assert_eq!(
        q(&mut a, "SELECT id FROM own_t").await,
        ["T", "D:7", "C:SELECT 1", "Z:T"]
    );
    // The block's transaction grants nothing the role lacks.
    assert_eq!(
        ext(&mut a, "SELECT id FROM secret WHERE id = $1", &["1"])
            .await
            .first()
            .map(String::as_str),
        Some("E:42501")
    );
    assert_eq!(q(&mut a, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    assert_eq!(q(&mut a, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    assert_eq!(
        copy_in(&mut a, "COPY secret FROM STDIN", b"1\n").await,
        ["E:42501", "Z:E"]
    );
    assert_eq!(q(&mut a, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    // The rolled-back table is gone.
    assert_eq!(q(&mut a, "SELECT 1 FROM own_t").await, ["E:42P01", "Z:I"]);

    // A COPY inside a block is undone by its ROLLBACK and kept by its COMMIT.
    assert_eq!(q(&mut root, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    assert_eq!(
        copy_in(&mut root, "COPY shared FROM STDIN", b"1\n").await,
        ["C:COPY 1", "Z:T"]
    );
    assert_eq!(q(&mut root, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    assert_eq!(q(&mut root, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    assert_eq!(
        copy_in(&mut root, "COPY shared FROM STDIN", b"2\n").await,
        ["C:COPY 1", "Z:T"]
    );
    assert_eq!(q(&mut root, "COMMIT").await, ["C:COMMIT", "Z:I"]);
    assert_eq!(
        q(&mut root, "SELECT id FROM shared").await,
        ["T", "D:2", "C:SELECT 1", "Z:I"]
    );
    // A failed COPY fails the block; in a failed block COPY is refused.
    assert_eq!(q(&mut root, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    assert_eq!(
        copy_in(&mut root, "COPY shared FROM STDIN", b"x\n").await,
        ["E:22P02", "Z:E"]
    );
    assert_eq!(
        copy_in(&mut root, "COPY shared FROM STDIN", b"3\n").await,
        ["E:25P02", "Z:E"]
    );
    assert_eq!(q(&mut root, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);

    drop(a);
    drop(root);
    a_handle.await.unwrap().unwrap();
    root_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn copy_into_a_composite_column_checks_each_value() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, handle) = open(&engine, "nusadb-root").await;
    for sql in [
        "CREATE TYPE inner_t AS (x INT, t TEXT)",
        "CREATE TYPE outer_t AS (y inner_t, z INT)",
        "CREATE TYPE cx AS (b BYTEA, i INTERVAL, a INT[])",
        "CREATE TABLE ot (id INT, v outer_t)",
        "CREATE TABLE cxt (id INT, v cx)",
    ] {
        assert_eq!(q(&mut c, sql).await.last().unwrap(), "Z:I", "{sql}");
    }
    // A value that does not fit the type is refused, at any nesting level.
    assert_eq!(
        copy_in(&mut c, "COPY ot FROM STDIN", b"1\t(\"(abc,x)\",3)\n").await,
        ["E:22023", "Z:I"]
    );
    assert_eq!(
        copy_in(
            &mut c,
            "COPY cxt FROM STDIN",
            b"1\t(,\"forever\",\"{1}\")\n"
        )
        .await,
        ["E:22023", "Z:I"]
    );
    // A valid one is stored in its canonical form and reads back field by field.
    assert_eq!(
        copy_in(&mut c, "COPY ot FROM STDIN", b"2\t(\"(7,\"\"w\"\")\",1)\n").await,
        ["C:COPY 1", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT v, (v).y.x FROM ot").await,
        ["T", "D:(\"(7,w)\",1),7", "C:SELECT 1", "Z:I"]
    );
    assert_eq!(
        copy_in(
            &mut c,
            "COPY cxt FROM STDIN",
            b"3\t(\"\\\\\\\\x03\",\"3 days\",\"{4,5}\")\n"
        )
        .await,
        ["C:COPY 1", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT (v).b, (v).i, (v).a FROM cxt").await,
        ["T", "D:\\x03,3 days,{4,5}", "C:SELECT 1", "Z:I"]
    );
    drop(c);
    handle.await.unwrap().unwrap();
}

/// Run `sql` through Parse / Bind / Execute / Sync, without a Describe.
async fn ext_bare(conn: &mut Conn, sql: &str) -> Vec<String> {
    for msg in [
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: vec![],
        },
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: vec![],
            result_formats: vec![],
        },
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
        FrontendMessage::Sync,
    ] {
        send(conn, msg).await;
    }
    until_ready(conn)
        .await
        .into_iter()
        .filter(|m| m != "ParseComplete" && m != "BindComplete")
        .collect()
}

#[tokio::test]
async fn a_statement_refused_before_it_runs_fails_the_open_block() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    q(&mut c, "CREATE TABLE t (k INT PRIMARY KEY)").await;
    q(&mut c, "CREATE TABLE ta (k INT PRIMARY KEY)").await;
    let hold = "DECLARE c CURSOR WITH HOLD FOR \
                WITH q AS (INSERT INTO ta VALUES (10) RETURNING k) SELECT k FROM q";
    // A syntax error, one in a query of several statements, a statement the parser refuses, and
    // the same three through the extended protocol: each fails the block, so what follows is
    // refused with 25P02 and COMMIT rolls the block back.
    for (refused, extended) in [
        ("SELEC 1", false),
        ("SELECT 1; SELEC 2", false),
        (hold, false),
        ("SELEC 1", true),
        (hold, true),
    ] {
        assert_eq!(q(&mut c, "BEGIN").await, ["C:BEGIN", "Z:T"]);
        assert_eq!(
            q(&mut c, "INSERT INTO t VALUES (1)").await,
            ["C:INSERT 1", "Z:T"]
        );
        let out = if extended {
            ext_bare(&mut c, refused).await
        } else {
            q(&mut c, refused).await
        };
        assert_eq!(out.last().map(String::as_str), Some("Z:E"), "{refused}");
        assert_eq!(out.len(), 2, "{refused}: {out:?}");
        if refused == hold {
            assert_eq!(q(&mut c, "FETCH c").await, ["E:25P02", "Z:E"]);
            assert_eq!(q(&mut c, "CLOSE c").await, ["E:25P02", "Z:E"]);
        }
        assert_eq!(q(&mut c, "SELECT 1").await, ["E:25P02", "Z:E"], "{refused}");
        assert_eq!(
            q(&mut c, "COMMIT").await,
            ["C:ROLLBACK", "Z:I"],
            "{refused}"
        );
    }
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM ta").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
    // Outside a block the refusal changes nothing else.
    assert_eq!(
        q(&mut c, "SELEC 1").await.last().map(String::as_str),
        Some("Z:I")
    );
    assert_eq!(
        q(&mut c, "SELECT 1").await,
        ["T", "D:1", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn an_error_the_server_answers_itself_fails_the_open_block() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    q(&mut c, "CREATE TABLE t (k INT PRIMARY KEY)").await;
    // Errors from SET, RESET and SHOW, which the server answers from the session's settings
    // rather than through the executor: an unknown name, a read-only parameter, a bad value.
    let refused = [
        ("SET nosuch_param_x = 1", "E:42704"),
        ("SET LOCAL nosuch_param_x = 1", "E:42704"),
        ("RESET nosuch_param_x", "E:42704"),
        ("SHOW nosuch_param_x", "E:42704"),
        ("SET server_version = '1'", "E:55P02"),
        ("SET statement_timeout = 'abc'", "E:22023"),
    ];
    for (sql, code) in refused {
        for extended in [false, true] {
            assert_eq!(q(&mut c, "BEGIN").await, ["C:BEGIN", "Z:T"]);
            assert_eq!(
                q(&mut c, "INSERT INTO t VALUES (1)").await,
                ["C:INSERT 1", "Z:T"]
            );
            let out = if extended {
                ext_bare(&mut c, sql).await
            } else {
                q(&mut c, sql).await
            };
            assert_eq!(out, [code, "Z:E"], "{sql} extended={extended}");
            assert_eq!(q(&mut c, "SELECT 1").await, ["E:25P02", "Z:E"], "{sql}");
            assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"], "{sql}");
        }
        // A savepoint taken before the error recovers the block.
        q(&mut c, "BEGIN").await;
        q(&mut c, "INSERT INTO t VALUES (1)").await;
        q(&mut c, "SAVEPOINT s").await;
        assert_eq!(q(&mut c, sql).await, [code, "Z:E"], "{sql}");
        assert_eq!(
            q(&mut c, "ROLLBACK TO SAVEPOINT s").await,
            ["C:ROLLBACK", "Z:T"]
        );
        q(&mut c, "INSERT INTO t VALUES (2)").await;
        assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"], "{sql}");
        assert_eq!(
            q(&mut c, "SELECT count(*) FROM t").await,
            ["T", "D:2", "C:SELECT 1", "Z:I"],
            "{sql}"
        );
        q(&mut c, "DELETE FROM t").await;
    }
    // In a query of several statements and in a pipeline the error ends the block's work too.
    q(&mut c, "BEGIN").await;
    assert_eq!(
        q(
            &mut c,
            "INSERT INTO t VALUES (3); SET nosuch_param_x = 1; INSERT INTO t VALUES (4)"
        )
        .await,
        ["C:INSERT 1", "E:42704", "Z:E"]
    );
    assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"]);
    q(&mut c, "BEGIN").await;
    for sql in [
        "INSERT INTO t VALUES (3)",
        "SHOW nosuch_param_x",
        "INSERT INTO t VALUES (4)",
    ] {
        for msg in [
            FrontendMessage::Parse {
                name: String::new(),
                sql: sql.to_owned(),
                param_types: vec![],
            },
            FrontendMessage::Bind {
                portal: String::new(),
                statement: String::new(),
                params: vec![],
                result_formats: vec![],
            },
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows: 0,
            },
        ] {
            send(&mut c, msg).await;
        }
    }
    send(&mut c, FrontendMessage::Sync).await;
    let out: Vec<String> = until_ready(&mut c)
        .await
        .into_iter()
        .filter(|m| m != "ParseComplete" && m != "BindComplete")
        .collect();
    assert_eq!(out, ["C:INSERT 1", "E:42704", "Z:E"]);
    assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"]);
    // A Bind that names no prepared statement, and a Describe of an unknown portal.
    for msg in [
        FrontendMessage::Bind {
            portal: String::new(),
            statement: "nosuch".to_owned(),
            params: vec![],
            result_formats: vec![],
        },
        FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: "nosuch".to_owned(),
        },
    ] {
        q(&mut c, "BEGIN").await;
        q(&mut c, "INSERT INTO t VALUES (5)").await;
        send(&mut c, msg).await;
        send(&mut c, FrontendMessage::Sync).await;
        let out = until_ready(&mut c).await;
        assert_eq!(out.last().map(String::as_str), Some("Z:E"), "{out:?}");
        assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"]);
    }
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn a_failed_block_refuses_the_statements_the_server_answers_itself() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    for sql in [
        "SET application_name = 'inside'",
        "SET LOCAL application_name = 'inside'",
        "RESET application_name",
        "RESET ALL",
        "SHOW application_name",
        "SHOW ALL",
        "SET TIME ZONE 'UTC'",
        "LISTEN chan",
        "UNLISTEN *",
        "BEGIN",
        "CHECKPOINT",
    ] {
        assert_eq!(q(&mut c, "BEGIN").await, ["C:BEGIN", "Z:T"]);
        assert_eq!(q(&mut c, "SELECT 1/0").await, ["T", "E:22012", "Z:E"]);
        assert_eq!(q(&mut c, sql).await, ["E:25P02", "Z:E"], "{sql}");
        assert_eq!(ext_bare(&mut c, sql).await, ["E:25P02", "Z:E"], "{sql}");
        assert_eq!(q(&mut c, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    }
    // Nothing set inside the failed block took effect.
    assert_eq!(
        q(&mut c, "SHOW application_name").await,
        ["T", "D:", "C:SHOW", "Z:I"]
    );
}

/// The value of `SHOW name`, which the session answers with one row.
async fn show(conn: &mut Conn, name: &str) -> String {
    let out = q(conn, &format!("SHOW {name}")).await;
    out.iter()
        .find_map(|m| m.strip_prefix("D:").map(str::to_owned))
        .unwrap_or_else(|| panic!("SHOW {name}: {out:?}"))
}

#[tokio::test]
async fn and_chain_begins_a_new_transaction_with_the_same_characteristics() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    q(&mut c, "CREATE TABLE t (k INT PRIMARY KEY)").await;
    let count = |rows: &str| ["T".to_owned(), format!("D:{rows}"), "C:SELECT 1".to_owned()];
    // The chained transaction is a block: its work is kept or dropped with it.
    q(&mut c, "BEGIN").await;
    q(&mut c, "INSERT INTO t VALUES (1)").await;
    assert_eq!(q(&mut c, "COMMIT AND CHAIN").await, ["C:COMMIT", "Z:T"]);
    assert_eq!(
        q(&mut c, "INSERT INTO t VALUES (2)").await,
        ["C:INSERT 1", "Z:T"]
    );
    assert_eq!(q(&mut c, "ROLLBACK AND CHAIN").await, ["C:ROLLBACK", "Z:T"]);
    assert_eq!(
        q(&mut c, "INSERT INTO t VALUES (3)").await,
        ["C:INSERT 1", "Z:T"]
    );
    assert_eq!(q(&mut c, "COMMIT AND NO CHAIN").await, ["C:COMMIT", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT string_agg(k::TEXT, ',' ORDER BY k) FROM t").await[..3],
        count("1,3")
    );
    // It keeps the isolation level and access mode of the transaction that ended, also those
    // SET TRANSACTION gave it, and not the session defaults changed meanwhile.
    q(&mut c, "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY").await;
    q(
        &mut c,
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .await;
    assert_eq!(q(&mut c, "COMMIT AND CHAIN").await, ["C:COMMIT", "Z:T"]);
    assert_eq!(show(&mut c, "transaction_isolation").await, "serializable");
    assert_eq!(show(&mut c, "transaction_read_only").await, "on");
    assert_eq!(
        q(&mut c, "INSERT INTO t VALUES (4)").await,
        ["E:25006", "Z:E"]
    );
    // A failed block chains too, after its rollback.
    assert_eq!(q(&mut c, "COMMIT AND CHAIN").await, ["C:ROLLBACK", "Z:T"]);
    assert_eq!(show(&mut c, "transaction_isolation").await, "serializable");
    assert_eq!(show(&mut c, "transaction_read_only").await, "on");
    assert_eq!(q(&mut c, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    assert_eq!(
        show(&mut c, "transaction_isolation").await,
        "repeatable read"
    );
    q(
        &mut c,
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
    )
    .await;
    q(&mut c, "BEGIN").await;
    q(&mut c, "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").await;
    q(&mut c, "SET TRANSACTION READ ONLY").await;
    assert_eq!(
        ext_bare(&mut c, "ROLLBACK AND CHAIN").await,
        ["C:ROLLBACK", "Z:T"]
    );
    assert_eq!(
        show(&mut c, "transaction_isolation").await,
        "repeatable read"
    );
    assert_eq!(show(&mut c, "transaction_read_only").await, "on");
    assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"]);
    assert_eq!(show(&mut c, "transaction_read_only").await, "off");
    // The old transaction's savepoints, SET LOCAL values and cursors without HOLD end with it.
    q(&mut c, "SET application_name = 'outer'").await;
    q(&mut c, "BEGIN").await;
    q(&mut c, "SAVEPOINT a").await;
    q(&mut c, "SET LOCAL application_name = 'inner'").await;
    q(&mut c, "DECLARE c1 CURSOR FOR SELECT k FROM t ORDER BY k").await;
    q(
        &mut c,
        "DECLARE c2 CURSOR WITH HOLD FOR SELECT k FROM t ORDER BY k",
    )
    .await;
    assert_eq!(q(&mut c, "COMMIT AND CHAIN").await, ["C:COMMIT", "Z:T"]);
    assert_eq!(show(&mut c, "application_name").await, "outer");
    assert_eq!(q(&mut c, "FETCH c1").await, ["E:34000", "Z:E"]);
    assert_eq!(q(&mut c, "ROLLBACK AND CHAIN").await, ["C:ROLLBACK", "Z:T"]);
    assert_eq!(q(&mut c, "FETCH c2").await[..2], ["T", "D:1"]);
    assert_eq!(
        q(&mut c, "ROLLBACK TO SAVEPOINT a").await,
        ["E:3B001", "Z:E"]
    );
    assert_eq!(q(&mut c, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    q(&mut c, "CLOSE c2").await;
}

#[tokio::test]
async fn and_chain_outside_a_transaction_block_is_refused() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    q(&mut c, "CREATE TABLE t (k INT PRIMARY KEY)").await;
    for sql in ["COMMIT AND CHAIN", "ROLLBACK AND CHAIN", "END AND CHAIN"] {
        assert_eq!(q(&mut c, sql).await, ["E:25P01", "Z:I"], "{sql}");
        assert_eq!(ext_bare(&mut c, sql).await, ["E:25P01", "Z:I"], "{sql}");
    }
    assert_eq!(q(&mut c, "COMMIT AND NO CHAIN").await, ["C:COMMIT", "Z:I"]);
    // The implicit transaction of a query of several statements, or of a pipeline, is not a
    // transaction block: the refusal ends it and nothing of it is kept.
    for sql in [
        "INSERT INTO t VALUES (1); COMMIT AND CHAIN; INSERT INTO t VALUES (2)",
        "INSERT INTO t VALUES (1); ROLLBACK AND CHAIN; INSERT INTO t VALUES (2)",
    ] {
        assert_eq!(
            q(&mut c, sql).await,
            ["C:INSERT 1", "E:25P01", "Z:I"],
            "{sql}"
        );
    }
    for sql in [
        "INSERT INTO t VALUES (1)",
        "COMMIT AND CHAIN",
        "INSERT INTO t VALUES (2)",
    ] {
        for msg in [
            FrontendMessage::Parse {
                name: String::new(),
                sql: sql.to_owned(),
                param_types: vec![],
            },
            FrontendMessage::Bind {
                portal: String::new(),
                statement: String::new(),
                params: vec![],
                result_formats: vec![],
            },
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows: 0,
            },
        ] {
            send(&mut c, msg).await;
        }
    }
    send(&mut c, FrontendMessage::Sync).await;
    let out: Vec<String> = until_ready(&mut c)
        .await
        .into_iter()
        .filter(|m| m != "ParseComplete" && m != "BindComplete")
        .collect();
    assert_eq!(out, ["C:INSERT 1", "E:25P01", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
    // Inside a block a query of several statements chains, and its later statements run in the
    // new transaction.
    assert_eq!(
        q(
            &mut c,
            "BEGIN; INSERT INTO t VALUES (5); COMMIT AND CHAIN; INSERT INTO t VALUES (6)"
        )
        .await,
        ["C:BEGIN", "C:INSERT 1", "C:COMMIT", "C:INSERT 1", "Z:T"]
    );
    assert_eq!(q(&mut c, "ROLLBACK").await, ["C:ROLLBACK", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT count(*) FROM t").await,
        ["T", "D:1", "C:SELECT 1", "Z:I"]
    );
}

/// Parse, Bind and Execute of `sql` in the unnamed statement and portal, with a row limit.
fn run_unnamed(sql: &str, max_rows: u32) -> [FrontendMessage; 3] {
    [
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: vec![],
        },
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: vec![],
            result_formats: vec![],
        },
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows,
        },
    ]
}

/// Send `msgs` and return the replies up to the next `ReadyForQuery`, without the Parse and
/// Bind acknowledgements.
async fn pipeline(conn: &mut Conn, msgs: Vec<FrontendMessage>) -> Vec<String> {
    for msg in msgs {
        send(conn, msg).await;
    }
    until_ready(conn)
        .await
        .into_iter()
        .filter(|m| m != "ParseComplete" && m != "BindComplete")
        .collect()
}

#[tokio::test]
async fn a_query_holding_no_statement_leaves_the_open_block_as_it_was() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    q(&mut c, "CREATE TABLE t (k INT PRIMARY KEY)").await;
    let rows = |list: &str| {
        [
            "T".to_owned(),
            format!("D:{list}"),
            "C:SELECT 1".to_owned(),
            "Z:I".to_owned(),
        ]
    };
    let sync = || vec![FrontendMessage::Sync];
    let empty = [
        "",
        ";",
        "   ",
        "-- c",
        "/* c */",
        ";;;",
        " ; -- a\n ; /* b /* nested */ */ ;",
    ];
    // The reply is still the error (the protocol has no message for an empty query), but inside
    // a healthy block the status stays T and COMMIT commits what the block did, over the simple
    // and the extended protocol, with or without a Describe and with a row limit.
    for sql in empty {
        for how in 0..4 {
            assert_eq!(q(&mut c, "BEGIN").await, ["C:BEGIN", "Z:T"]);
            q(&mut c, "DELETE FROM t").await;
            q(&mut c, "INSERT INTO t VALUES (1)").await;
            let out = match how {
                0 => q(&mut c, sql).await,
                1 => ext(&mut c, sql, &[]).await,
                2 => ext_bare(&mut c, sql).await,
                _ => pipeline(&mut c, [run_unnamed(sql, 1).to_vec(), sync()].concat()).await,
            };
            assert_eq!(out, ["E:42601", "Z:T"], "{sql:?} way {how}");
            assert_eq!(
                q(&mut c, "SELECT 1").await,
                ["T", "D:1", "C:SELECT 1", "Z:T"],
                "{sql:?} way {how}"
            );
            assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"], "{sql:?}");
            assert_eq!(
                q(&mut c, "SELECT string_agg(k::TEXT, ',') FROM t").await,
                rows("1")
            );
        }
        // Outside a block nothing changes, and inside a failed block it stays failed.
        assert_eq!(q(&mut c, sql).await, ["E:42601", "Z:I"], "{sql:?}");
        q(&mut c, "BEGIN").await;
        q(&mut c, "SELECT 1/0").await;
        assert_eq!(q(&mut c, sql).await, ["E:42601", "Z:E"], "{sql:?}");
        assert_eq!(ext(&mut c, sql, &[]).await, ["E:42601", "Z:E"], "{sql:?}");
        assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"]);
    }
    // In a pipeline inside a block, an empty statement right before Sync leaves the block with
    // what ran before it.
    q(&mut c, "DELETE FROM t").await;
    q(&mut c, "BEGIN").await;
    let out = pipeline(
        &mut c,
        [
            run_unnamed("INSERT INTO t VALUES (2)", 0).to_vec(),
            run_unnamed("-- c", 0).to_vec(),
            sync(),
        ]
        .concat(),
    )
    .await;
    assert_eq!(out, ["C:INSERT 1", "E:42601", "Z:T"]);
    // A simple empty query sent inside a pipeline that runs in a block.
    for msg in run_unnamed("INSERT INTO t VALUES (4)", 0) {
        send(&mut c, msg).await;
    }
    assert_eq!(
        pipeline(
            &mut c,
            vec![FrontendMessage::Query {
                sql: ";".to_owned()
            }]
        )
        .await,
        ["C:INSERT 1", "E:42601", "Z:T"]
    );
    assert_eq!(pipeline(&mut c, sync()).await, ["Z:T"]);
    assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT string_agg(k::TEXT, ',' ORDER BY k) FROM t").await,
        rows("2,4")
    );
    // Outside a block a pipeline keeps its documented behaviour: an empty simple query ends its
    // implicit transaction with a commit and gets only its ReadyForQuery, while the error of an
    // empty statement over the extended protocol rolls the group back like any error.
    for msg in run_unnamed("INSERT INTO t VALUES (5)", 0) {
        send(&mut c, msg).await;
    }
    assert_eq!(
        pipeline(&mut c, vec![FrontendMessage::Query { sql: String::new() }]).await,
        ["C:INSERT 1", "Z:I"]
    );
    assert_eq!(pipeline(&mut c, sync()).await, ["Z:I"]);
    let out = pipeline(
        &mut c,
        [
            run_unnamed("INSERT INTO t VALUES (6)", 0).to_vec(),
            run_unnamed("", 0).to_vec(),
            sync(),
        ]
        .concat(),
    )
    .await;
    assert_eq!(out, ["C:INSERT 1", "E:42601", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT string_agg(k::TEXT, ',' ORDER BY k) FROM t").await,
        rows("2,4,5")
    );
    // An unterminated comment is a syntax error, not an empty query: it fails the block.
    q(&mut c, "BEGIN").await;
    assert_eq!(q(&mut c, "/* c").await, ["E:42601", "Z:E"]);
    assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"]);
}

/// Parse, Bind, Describe (portal) and Execute of `sql`, in the named statement and portal.
fn run_named(statement: &str, portal: &str, sql: &str) -> [FrontendMessage; 4] {
    [
        FrontendMessage::Parse {
            name: statement.to_owned(),
            sql: sql.to_owned(),
            param_types: vec![],
        },
        FrontendMessage::Bind {
            portal: portal.to_owned(),
            statement: statement.to_owned(),
            params: vec![],
            result_formats: vec![],
        },
        FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: portal.to_owned(),
        },
        FrontendMessage::Execute {
            portal: portal.to_owned(),
            max_rows: 0,
        },
    ]
}

#[tokio::test]
async fn an_empty_statement_before_a_skipped_one_fails_the_block() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    q(&mut c, "CREATE TABLE t (k INT PRIMARY KEY)").await;
    let sync = || vec![FrontendMessage::Sync];
    let ids = |list: &str| {
        [
            "T".to_owned(),
            format!("D:{list}"),
            "C:SELECT 1".to_owned(),
            "Z:I".to_owned(),
        ]
    };
    let insert = |k: u32| run_unnamed(&format!("INSERT INTO t VALUES ({k})"), 0).to_vec();
    let close = |target: DescribeTarget, name: &str| FrontendMessage::Close {
        target,
        name: name.to_owned(),
    };
    let describe = |target: DescribeTarget, name: &str| FrontendMessage::Describe {
        target,
        name: name.to_owned(),
    };
    let execute = |portal: &str| FrontendMessage::Execute {
        portal: portal.to_owned(),
        max_rows: 0,
    };
    let bind = |portal: &str, statement: &str| FrontendMessage::Bind {
        portal: portal.to_owned(),
        statement: statement.to_owned(),
        params: vec![],
        result_formats: vec![],
    };
    // Parse, Bind and Execute of an empty statement, named as given.
    let empty_named = |statement: &str, portal: &str| {
        [
            run_named(statement, portal, "")[..2].to_vec(),
            vec![execute(portal)],
        ]
        .concat()
    };
    // Each case runs in a block that holds row 1; then the status after it, and what COMMIT
    // keeps. After the empty statement's error the server skips every message up to Sync. When it
    // skips only Sync and the Describe, Execute or Close of a statement or portal that exists and
    // holds nothing, it leaves out nothing that would have run, so the block stays as it was. For
    // a Describe or Execute, a statement or portal closed by a Close before it in the same
    // pipeline does not exist, though the server skipped that Close too. Any other message skipped
    // after it is part of what the client sent that did not run, so the block fails.
    let cases: Vec<(&str, Vec<FrontendMessage>, Vec<&str>, &str)> = vec![
        (
            "a statement after it",
            [insert(2), run_unnamed("", 0).to_vec(), insert(3), sync()].concat(),
            vec!["C:INSERT 1", "E:42601", "Z:E"],
            "",
        ),
        (
            "an error after it",
            [
                run_unnamed("", 0).to_vec(),
                run_unnamed("SELECT 1/0", 0).to_vec(),
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "a comment-only statement, then a statement",
            [run_unnamed("/* c */ ;", 0).to_vec(), insert(3), sync()].concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "a second empty statement",
            [
                run_unnamed("", 0).to_vec(),
                run_unnamed(";", 0).to_vec(),
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "a Bind after it",
            [
                run_unnamed("", 0).to_vec(),
                run_unnamed("", 0)[1..].to_vec(),
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "an Execute of a portal that does not exist",
            [
                run_unnamed("", 0).to_vec(),
                vec![FrontendMessage::Execute {
                    portal: "missing".to_owned(),
                    max_rows: 0,
                }],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "a Close of another statement",
            [
                run_named("s1", "p1", "INSERT INTO t VALUES (2)").to_vec(),
                run_named("s2", "p2", "").to_vec(),
                vec![close(DescribeTarget::Statement, "s1")],
                sync(),
            ]
            .concat(),
            vec!["NoData", "C:INSERT 1", "E:42601", "Z:E"],
            "",
        ),
        (
            "a Parse after it",
            [
                run_unnamed("", 0).to_vec(),
                run_unnamed("INSERT INTO t VALUES (3)", 0)[..1].to_vec(),
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "a simple query after it",
            [
                insert(2),
                run_unnamed("", 0).to_vec(),
                vec![FrontendMessage::Query {
                    sql: "INSERT INTO t VALUES (3)".to_owned(),
                }],
                sync(),
            ]
            .concat(),
            vec!["C:INSERT 1", "E:42601", "Z:E"],
            "",
        ),
        (
            "a Describe of a statement that does not exist",
            [
                run_unnamed("", 0).to_vec(),
                vec![describe(DescribeTarget::Statement, "missing")],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "a Close of a statement that does not exist",
            [
                run_unnamed("", 0).to_vec(),
                vec![close(DescribeTarget::Statement, "missing")],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "a Describe of its statement after a Close of it",
            [
                empty_named("s5", "p5"),
                vec![
                    close(DescribeTarget::Statement, "s5"),
                    describe(DescribeTarget::Statement, "s5"),
                ],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "an Execute of its portal after a Close of it",
            [
                empty_named("s5", "p5"),
                vec![close(DescribeTarget::Portal, "p5"), execute("p5")],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "a Bind of its statement after a Close of it",
            [
                empty_named("s5", "p5"),
                vec![close(DescribeTarget::Statement, "s5"), bind("p6", "s5")],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:E"],
            "",
        ),
        (
            "only Sync after it",
            [insert(2), run_unnamed("", 0).to_vec(), sync()].concat(),
            vec!["C:INSERT 1", "E:42601", "Z:T"],
            "1,2",
        ),
        (
            "a named statement and portal",
            [
                run_named("s3", "p3", "-- c")[..2].to_vec(),
                vec![FrontendMessage::Execute {
                    portal: "p3".to_owned(),
                    max_rows: 0,
                }],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:T"],
            "1",
        ),
        (
            "its own Describe, Execute and Close after it",
            [
                insert(2),
                run_named("s4", "p4", "").to_vec(),
                vec![
                    FrontendMessage::Describe {
                        target: DescribeTarget::Statement,
                        name: "s4".to_owned(),
                    },
                    close(DescribeTarget::Portal, "p4"),
                    close(DescribeTarget::Statement, "s4"),
                ],
                sync(),
            ]
            .concat(),
            vec!["C:INSERT 1", "E:42601", "Z:T"],
            "1,2",
        ),
        (
            "a Close of its statement, then Sync",
            [
                empty_named("s5", "p5"),
                vec![close(DescribeTarget::Statement, "s5")],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:T"],
            "1",
        ),
        (
            "a Close of its portal, then Sync",
            [
                empty_named("s5", "p5"),
                vec![close(DescribeTarget::Portal, "p5")],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:T"],
            "1",
        ),
        (
            "a second Close of its statement",
            [
                empty_named("s5", "p5"),
                vec![
                    close(DescribeTarget::Statement, "s5"),
                    close(DescribeTarget::Statement, "s5"),
                ],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:T"],
            "1",
        ),
        (
            "an Execute of its portal after a Close of its statement of the same name",
            [
                empty_named("e1", "e1"),
                vec![close(DescribeTarget::Statement, "e1"), execute("e1")],
                sync(),
            ]
            .concat(),
            vec!["E:42601", "Z:T"],
            "1",
        ),
        (
            "Parse, Bind, Describe and Execute of it, unnamed",
            [run_named("", "", "").to_vec(), sync()].concat(),
            vec!["E:42601", "Z:T"],
            "1",
        ),
    ];
    for (name, msgs, replies, kept) in cases {
        q(&mut c, "DELETE FROM t").await;
        q(&mut c, "BEGIN").await;
        q(&mut c, "INSERT INTO t VALUES (1)").await;
        assert_eq!(pipeline(&mut c, msgs).await, replies, "{name}");
        if kept.is_empty() {
            assert_eq!(q(&mut c, "SELECT 1").await, ["E:25P02", "Z:E"], "{name}");
            assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"], "{name}");
            assert_eq!(
                q(&mut c, "SELECT count(*) FROM t").await,
                ["T", "D:0", "C:SELECT 1", "Z:I"],
                "{name}"
            );
        } else {
            assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"], "{name}");
            assert_eq!(
                q(&mut c, "SELECT string_agg(k::TEXT, ',' ORDER BY k) FROM t").await,
                ids(kept),
                "{name}"
            );
        }
        q(&mut c, "DEALLOCATE ALL").await;
    }
    // A driver that describes the statement in a pipeline of its own, then binds and executes it
    // in the next, keeps the block.
    q(&mut c, "DELETE FROM t").await;
    q(&mut c, "BEGIN").await;
    q(&mut c, "INSERT INTO t VALUES (1)").await;
    let described = pipeline(
        &mut c,
        vec![
            run_unnamed("", 0)[0].clone(),
            describe(DescribeTarget::Statement, ""),
            FrontendMessage::Sync,
        ],
    )
    .await;
    assert_eq!(
        described,
        ["ParameterDescription { count: 0 }", "NoData", "Z:T"]
    );
    assert_eq!(
        pipeline(&mut c, [run_unnamed("", 0)[1..].to_vec(), sync()].concat()).await,
        ["E:42601", "Z:T"]
    );
    assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT string_agg(k::TEXT, ',' ORDER BY k) FROM t").await,
        ids("1")
    );
    // ROLLBACK TO a savepoint taken before it recovers the block.
    q(&mut c, "DELETE FROM t").await;
    q(&mut c, "BEGIN").await;
    q(&mut c, "INSERT INTO t VALUES (1)").await;
    q(&mut c, "SAVEPOINT a").await;
    assert_eq!(
        pipeline(
            &mut c,
            [insert(2), run_unnamed("", 0).to_vec(), insert(3), sync()].concat()
        )
        .await,
        ["C:INSERT 1", "E:42601", "Z:E"]
    );
    assert_eq!(
        q(&mut c, "ROLLBACK TO SAVEPOINT a").await,
        ["C:ROLLBACK", "Z:T"]
    );
    assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT string_agg(k::TEXT, ',' ORDER BY k) FROM t").await,
        ids("1")
    );
    // A failed block stays failed.
    q(&mut c, "BEGIN").await;
    q(&mut c, "SELECT 1/0").await;
    assert_eq!(
        pipeline(
            &mut c,
            [run_unnamed("", 0).to_vec(), insert(3), sync()].concat()
        )
        .await,
        ["E:42601", "Z:E"]
    );
    assert_eq!(q(&mut c, "COMMIT").await, ["C:ROLLBACK", "Z:I"]);
    // Outside a block nothing changes: the error rolls the pipeline's group back, and the
    // statements after it do not run.
    assert_eq!(
        pipeline(
            &mut c,
            [insert(2), run_unnamed("", 0).to_vec(), insert(3), sync()].concat()
        )
        .await,
        ["C:INSERT 1", "E:42601", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT string_agg(k::TEXT, ',' ORDER BY k) FROM t").await,
        ids("1")
    );
    // A simple query holds one request, so nothing is skipped after an empty one: the block
    // stays as it was.
    q(&mut c, "BEGIN").await;
    assert_eq!(q(&mut c, "").await, ["E:42601", "Z:T"]);
    assert_eq!(
        q(&mut c, "INSERT INTO t VALUES (2)").await,
        ["C:INSERT 1", "Z:T"]
    );
    assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"]);
    assert_eq!(
        q(&mut c, "SELECT string_agg(k::TEXT, ',' ORDER BY k) FROM t").await,
        ids("1,2")
    );
}

#[tokio::test]
async fn an_empty_simple_query_ends_the_portals_of_its_implicit_transaction() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    let bind = |portal: &str| {
        vec![
            FrontendMessage::Parse {
                name: "s1".to_owned(),
                sql: "SELECT 1".to_owned(),
                param_types: vec![],
            },
            FrontendMessage::Bind {
                portal: portal.to_owned(),
                statement: "s1".to_owned(),
                params: vec![],
                result_formats: vec![],
            },
        ]
    };
    let execute = |portal: &str| {
        vec![
            FrontendMessage::Execute {
                portal: portal.to_owned(),
                max_rows: 0,
            },
            FrontendMessage::Sync,
        ]
    };
    // Outside a block a query ends the implicit transaction, and with it the portals bound
    // before it, whether it holds statements or none.
    for sql in ["SELECT 2", "", "-- c"] {
        let mut msgs = bind("p1");
        msgs.push(FrontendMessage::Query {
            sql: sql.to_owned(),
        });
        let out = pipeline(&mut c, msgs).await;
        assert_eq!(out.last().map(String::as_str), Some("Z:I"), "{sql:?}");
        assert_eq!(
            pipeline(&mut c, execute("p1")).await,
            ["E:34000", "Z:I"],
            "{sql:?}"
        );
    }
    // Inside a block the portals live until the block ends, so an empty query leaves them.
    q(&mut c, "BEGIN").await;
    let mut msgs = bind("p2");
    msgs.push(FrontendMessage::Query { sql: String::new() });
    assert_eq!(pipeline(&mut c, msgs).await, ["E:42601", "Z:T"]);
    assert_eq!(
        pipeline(&mut c, execute("p2")).await,
        ["D:1", "C:SELECT 1", "Z:T"]
    );
    assert_eq!(q(&mut c, "COMMIT").await, ["C:COMMIT", "Z:I"]);
}

#[tokio::test]
async fn a_commit_and_chain_that_fails_begins_nothing() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    let (mut other, _o) = open(&engine, "nusadb-root").await;
    q(&mut c, "CREATE TABLE t (k INT PRIMARY KEY)").await;
    q(&mut c, "CREATE TABLE p (id INT PRIMARY KEY)").await;
    q(
        &mut c,
        "CREATE TABLE ch (pid INT REFERENCES p (id) DEFERRABLE INITIALLY DEFERRED)",
    )
    .await;
    q(&mut c, "CREATE TABLE dr (id INT PRIMARY KEY, on_call BOOL)").await;
    let count = |n: &str| {
        [
            "T".to_owned(),
            format!("D:{n}"),
            "C:SELECT 1".to_owned(),
            "Z:I".to_owned(),
        ]
    };
    // After the COMMIT AND CHAIN fails, no transaction is open: the status is I and the next
    // statement runs and commits on its own, so another session sees its row at once.
    let mut key = 0;
    let mut runs_on_its_own = async |c: &mut Conn, other: &mut Conn, how: &str| {
        key += 1;
        assert_eq!(
            q(c, &format!("INSERT INTO t VALUES ({key})")).await,
            ["C:INSERT 1", "Z:I"],
            "{how}"
        );
        assert_eq!(
            q(other, &format!("SELECT count(*) FROM t WHERE k = {key}")).await,
            count("1"),
            "{how}"
        );
        assert_eq!(show(c, "transaction_isolation").await, "read committed");
    };
    // A deferred foreign key violated at commit, over the simple and the extended protocol.
    for extended in [false, true] {
        q(&mut c, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
        assert_eq!(
            q(&mut c, "INSERT INTO ch VALUES (99)").await,
            ["C:INSERT 1", "Z:T"]
        );
        let out = if extended {
            ext_bare(&mut c, "COMMIT AND CHAIN").await
        } else {
            q(&mut c, "COMMIT AND CHAIN").await
        };
        assert_eq!(out, ["E:23503", "Z:I"], "extended={extended}");
        runs_on_its_own(&mut c, &mut other, "deferred").await;
    }
    assert_eq!(q(&mut c, "SELECT count(*) FROM ch").await, count("0"));
    // A serialization failure (40001) found at commit under SERIALIZABLE: the two sessions
    // each read both rows and then change a different one.
    for extended in [false, true] {
        q(&mut c, "DELETE FROM dr").await;
        q(&mut c, "INSERT INTO dr VALUES (1, true), (2, true)").await;
        for s in [&mut c, &mut other] {
            q(s, "BEGIN ISOLATION LEVEL SERIALIZABLE").await;
            assert_eq!(
                q(s, "SELECT count(*) FROM dr WHERE on_call").await[..2],
                ["T", "D:2"]
            );
        }
        q(&mut c, "UPDATE dr SET on_call = false WHERE id = 1").await;
        q(&mut other, "UPDATE dr SET on_call = false WHERE id = 2").await;
        assert_eq!(q(&mut other, "COMMIT").await, ["C:COMMIT", "Z:I"]);
        let out = if extended {
            ext_bare(&mut c, "COMMIT AND CHAIN").await
        } else {
            q(&mut c, "COMMIT AND CHAIN").await
        };
        assert_eq!(out, ["E:40001", "Z:I"], "extended={extended}");
        runs_on_its_own(&mut c, &mut other, "serializable").await;
        assert_eq!(
            q(&mut c, "SELECT count(*) FROM dr WHERE on_call").await,
            count("1")
        );
    }
}
