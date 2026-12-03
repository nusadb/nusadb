//! Read-only transactions over a connection: how they begin, what they refuse (`25006`) on every
//! path a write can take, and how the access mode moves with `SET TRANSACTION`, the session default
//! and savepoints.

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

async fn connect(engine: &Arc<dyn StorageEngine>) -> Conn {
    let (client, server) = tokio::io::duplex(256 * 1024);
    tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor: 3,
            user: "nusadb-root".to_owned(),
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

/// What one simple query answered: its rows' first cells, or the SQLSTATE of its error.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Ok(Vec<String>),
    Err(String),
}

fn ok(cells: &[&str]) -> Answer {
    Answer::Ok(cells.iter().map(|c| (*c).to_owned()).collect())
}

fn err(code: &str) -> Answer {
    Answer::Err(code.to_owned())
}

/// Drain a reply up to `ReadyForQuery`.
async fn reply(conn: &mut Conn) -> Answer {
    let mut cells = Vec::new();
    let mut failure = None;
    loop {
        match next(conn).await {
            BackendMessage::DataRow { values } => {
                let cell = values.into_iter().next().flatten().unwrap_or_default();
                cells.push(String::from_utf8(cell).unwrap());
            },
            BackendMessage::Error { code, .. } => failure = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    failure.map_or(Answer::Ok(cells), Answer::Err)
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

/// Parse, bind and execute `sql` over the extended protocol, then `Sync`.
async fn extended(conn: &mut Conn, sql: &str) -> Answer {
    send(
        conn,
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(
        conn,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: Vec::new(),
            result_formats: Vec::new(),
        },
    )
    .await;
    send(
        conn,
        FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name: String::new(),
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
    let mut conn = connect(&engine).await;
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT)",
        "INSERT INTO t VALUES (1, 'a')",
        "CREATE SEQUENCE s",
        "CREATE TABLE log (x INT)",
        "CREATE FUNCTION fw() RETURNS INT LANGUAGE nusascript AS \
         'BEGIN INSERT INTO log VALUES (1); RETURN 1; END'",
        "CREATE PROCEDURE pw() LANGUAGE SQL AS 'INSERT INTO log VALUES (2)'",
        "CREATE PROCEDURE pr() LANGUAGE SQL AS 'SELECT 1'",
        "CREATE TEMP TABLE tt (x INT)",
    ] {
        assert_eq!(run(&mut conn, sql).await, ok(&[]), "{sql}");
    }
    (engine, conn)
}

#[tokio::test]
async fn a_read_only_transaction_refuses_every_write_and_allows_reads() {
    let (_engine, mut c) = setup().await;
    let refused = [
        "INSERT INTO t VALUES (2, 'b')",
        "UPDATE t SET v = 'z'",
        "DELETE FROM t",
        "MERGE INTO t USING (SELECT 1 AS id) AS s ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET v = 'm'",
        "SELECT * FROM t FOR UPDATE",
        "SELECT * FROM t FOR SHARE",
        "CREATE TABLE x (a INT)",
        "CREATE TEMP TABLE x (a INT)",
        "DROP TABLE t",
        "ALTER TABLE t ADD COLUMN q INT",
        "TRUNCATE t",
        "TRUNCATE tt",
        "CREATE INDEX ti ON t (v)",
        "COMMENT ON TABLE t IS 'c'",
        "GRANT SELECT ON t TO PUBLIC",
        "CREATE ROLE rr",
        "SELECT nextval('s')",
        "SELECT setval('s', 5)",
        "SELECT fw()",
        "CALL pw()",
        "DO 'INSERT INTO log VALUES (3)'",
        "CREATE SCHEMA zz",
        "CREATE SEQUENCE s2",
        "ALTER SEQUENCE s RESTART",
        "CREATE TABLE ctas AS SELECT 1 AS a",
        "WITH w AS (INSERT INTO t VALUES (13, 'm') RETURNING id) SELECT id FROM w",
        "CREATE DATABASE other",
    ];
    for sql in refused {
        assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
        assert_eq!(run(&mut c, sql).await, err("25006"), "{sql}");
        assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    }
    let allowed = [
        "SELECT v FROM t",
        "INSERT INTO tt VALUES (1)",
        "UPDATE tt SET x = 2",
        "DELETE FROM tt",
        "SELECT * FROM tt FOR UPDATE",
        "CALL pr()",
        "LOCK TABLE t IN ACCESS EXCLUSIVE MODE",
        "ANALYZE t",
        "EXPLAIN INSERT INTO t VALUES (6, 'f')",
        "SET work_mem = '8MB'",
        "SHOW transaction_read_only",
        "LISTEN ch",
        "NOTIFY ch",
    ];
    for sql in allowed {
        assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
        assert!(matches!(run(&mut c, sql).await, Answer::Ok(_)), "{sql}");
        assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    }
    // Nothing a refused statement tried reached storage.
    assert_eq!(run(&mut c, "SELECT count(*) FROM t").await, ok(&["1"]));
    assert_eq!(run(&mut c, "SELECT count(*) FROM log").await, ok(&["0"]));
}

#[tokio::test]
async fn every_spelling_begins_a_read_only_transaction() {
    let (_engine, mut c) = setup().await;
    for begin in [
        "BEGIN READ ONLY",
        "START TRANSACTION READ ONLY",
        "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY",
        "START TRANSACTION READ ONLY, ISOLATION LEVEL REPEATABLE READ",
    ] {
        assert_eq!(run(&mut c, begin).await, ok(&[]), "{begin}");
        assert_eq!(run(&mut c, "SHOW transaction_read_only").await, ok(&["on"]));
        assert_eq!(
            run(&mut c, "INSERT INTO t VALUES (5, 'e')").await,
            err("25006")
        );
        assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    }
    assert_eq!(run(&mut c, "BEGIN READ WRITE").await, ok(&[]));
    assert_eq!(
        run(&mut c, "SHOW transaction_read_only").await,
        ok(&["off"])
    );
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    // `BEGIN; SET TRANSACTION READ ONLY` and the parameter spelling of it.
    for set in [
        "SET TRANSACTION READ ONLY",
        "SET transaction_read_only = on",
    ] {
        assert_eq!(run(&mut c, "BEGIN").await, ok(&[]));
        assert_eq!(run(&mut c, set).await, ok(&[]), "{set}");
        assert_eq!(run(&mut c, "UPDATE t SET v = 'q'").await, err("25006"));
        assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    }
    // Outside a transaction the parameter has nothing to set.
    assert_eq!(run(&mut c, "SET transaction_read_only = on").await, ok(&[]));
    assert_eq!(
        run(&mut c, "SHOW transaction_read_only").await,
        ok(&["off"])
    );
    assert_eq!(
        run(&mut c, "RESET transaction_read_only").await,
        err("0A000")
    );
    assert_eq!(
        run(&mut c, "SET transaction_read_only = maybe").await,
        err("22023")
    );
}

#[tokio::test]
async fn the_session_default_makes_every_transaction_read_only() {
    let (_engine, mut c) = setup().await;
    assert_eq!(
        run(&mut c, "SHOW default_transaction_read_only").await,
        ok(&["off"])
    );
    assert_eq!(
        run(&mut c, "SET default_transaction_read_only = 'yes'").await,
        ok(&[])
    );
    assert_eq!(
        run(&mut c, "SHOW default_transaction_read_only").await,
        ok(&["on"])
    );
    assert_eq!(
        run(&mut c, "SELECT current_setting('transaction_read_only')").await,
        ok(&["on"])
    );
    // An auto-committed statement, over either protocol, and a block.
    assert_eq!(
        run(&mut c, "INSERT INTO t VALUES (7, 'g')").await,
        err("25006")
    );
    assert_eq!(
        extended(&mut c, "INSERT INTO t VALUES (7, 'g')").await,
        err("25006")
    );
    assert_eq!(run(&mut c, "SELECT count(*) FROM t").await, ok(&["1"]));
    assert_eq!(run(&mut c, "BEGIN").await, ok(&[]));
    assert_eq!(run(&mut c, "DELETE FROM t").await, err("25006"));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    // `BEGIN READ WRITE` and `SET TRANSACTION READ WRITE` before a query override the default.
    assert_eq!(run(&mut c, "BEGIN READ WRITE").await, ok(&[]));
    assert_eq!(run(&mut c, "INSERT INTO t VALUES (8, 'h')").await, ok(&[]));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    assert_eq!(run(&mut c, "BEGIN").await, ok(&[]));
    assert_eq!(run(&mut c, "SET TRANSACTION READ WRITE").await, ok(&[]));
    assert_eq!(run(&mut c, "INSERT INTO t VALUES (8, 'h')").await, ok(&[]));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    assert_eq!(
        run(&mut c, "RESET default_transaction_read_only").await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "INSERT INTO t VALUES (9, 'i')").await, ok(&[]));
    // SET SESSION CHARACTERISTICS is the statement form of the same default.
    assert_eq!(
        run(
            &mut c,
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"
        )
        .await,
        ok(&[])
    );
    assert_eq!(
        run(&mut c, "SHOW default_transaction_read_only").await,
        ok(&["on"])
    );
    assert_eq!(
        run(&mut c, "INSERT INTO t VALUES (10, 'j')").await,
        err("25006")
    );
    assert_eq!(
        run(
            &mut c,
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE"
        )
        .await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "INSERT INTO t VALUES (10, 'j')").await, ok(&[]));
    // A default set inside a block that rolls back is undone with it.
    assert_eq!(run(&mut c, "BEGIN").await, ok(&[]));
    assert_eq!(
        run(&mut c, "SET default_transaction_read_only = on").await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "INSERT INTO t VALUES (11, 'k')").await, ok(&[]));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    assert_eq!(
        run(&mut c, "SHOW default_transaction_read_only").await,
        ok(&["off"])
    );
}

#[tokio::test]
async fn read_write_comes_back_only_before_the_first_query_and_outside_a_savepoint() {
    let (_engine, mut c) = setup().await;
    // After a query, READ WRITE is too late (`25001`) and the block fails.
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(run(&mut c, "SELECT 1").await, ok(&["1"]));
    assert_eq!(
        run(&mut c, "SET TRANSACTION READ WRITE").await,
        err("25001")
    );
    assert_eq!(run(&mut c, "SELECT 1").await, err("25P02"));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    // READ ONLY can follow a query; READ WRITE before one works.
    assert_eq!(run(&mut c, "BEGIN").await, ok(&[]));
    assert_eq!(run(&mut c, "SELECT 1").await, ok(&["1"]));
    assert_eq!(run(&mut c, "SET TRANSACTION READ ONLY").await, ok(&[]));
    assert_eq!(
        run(&mut c, "INSERT INTO t VALUES (2, 'b')").await,
        err("25006")
    );
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(run(&mut c, "SET TRANSACTION READ WRITE").await, ok(&[]));
    assert_eq!(run(&mut c, "INSERT INTO t VALUES (2, 'b')").await, ok(&[]));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    // Inside a savepoint taken read-only, READ WRITE is refused.
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(run(&mut c, "SAVEPOINT a").await, ok(&[]));
    assert_eq!(
        run(&mut c, "SET TRANSACTION READ WRITE").await,
        err("25001")
    );
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    // A failed write inside a savepoint is undone by ROLLBACK TO, and the block reads on.
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(run(&mut c, "SAVEPOINT a").await, ok(&[]));
    assert_eq!(
        run(&mut c, "INSERT INTO t VALUES (2, 'b')").await,
        err("25006")
    );
    assert_eq!(run(&mut c, "ROLLBACK TO a").await, ok(&[]));
    assert_eq!(run(&mut c, "SELECT count(*) FROM t").await, ok(&["1"]));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    // The mode set inside a savepoint goes with it, on ROLLBACK TO and on RELEASE.
    for end in ["ROLLBACK TO a", "RELEASE a"] {
        assert_eq!(run(&mut c, "BEGIN").await, ok(&[]));
        assert_eq!(run(&mut c, "SAVEPOINT a").await, ok(&[]));
        assert_eq!(run(&mut c, "SET TRANSACTION READ ONLY").await, ok(&[]));
        assert_eq!(run(&mut c, "SHOW transaction_read_only").await, ok(&["on"]));
        assert_eq!(run(&mut c, end).await, ok(&[]), "{end}");
        assert_eq!(
            run(&mut c, "SHOW transaction_read_only").await,
            ok(&["off"]),
            "{end}"
        );
        assert_eq!(run(&mut c, "INSERT INTO t VALUES (3, 'c')").await, ok(&[]));
        assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    }
    // A savepoint taken read-only keeps the transaction read-only after it ends.
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(run(&mut c, "SAVEPOINT a").await, ok(&[]));
    assert_eq!(run(&mut c, "RELEASE a").await, ok(&[]));
    assert_eq!(
        run(&mut c, "INSERT INTO t VALUES (3, 'c')").await,
        err("25006")
    );
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
}

#[tokio::test]
async fn prepared_statements_and_cursors_meet_the_mode_they_run_in() {
    let (_engine, mut c) = setup().await;
    // A statement prepared (and planned) while writable is refused when it runs read-only.
    assert_eq!(
        run(&mut c, "PREPARE ins AS INSERT INTO t VALUES (20, 'p')").await,
        ok(&[])
    );
    assert_eq!(
        run(&mut c, "SELECT v FROM t WHERE id = 1").await,
        ok(&["a"])
    );
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(run(&mut c, "EXECUTE ins").await, err("25006"));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(
        run(&mut c, "SELECT v FROM t WHERE id = 1").await,
        ok(&["a"])
    );
    assert_eq!(
        extended(&mut c, "UPDATE t SET v = 'x' WHERE id = 1").await,
        err("25006")
    );
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(
        run(&mut c, "DECLARE k CURSOR FOR SELECT id FROM t").await,
        ok(&[])
    );
    assert_eq!(run(&mut c, "FETCH 1 FROM k").await, ok(&["1"]));
    assert_eq!(
        run(&mut c, "DECLARE l CURSOR FOR SELECT id FROM t FOR UPDATE").await,
        err("25006")
    );
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(
        extended(&mut c, "SELECT v FROM t WHERE id = 1").await,
        ok(&["a"])
    );
    assert_eq!(run(&mut c, "COMMIT").await, ok(&[]));
    // COPY FROM is refused before any data is asked for.
    assert_eq!(run(&mut c, "BEGIN READ ONLY").await, ok(&[]));
    assert_eq!(run(&mut c, "COPY t FROM STDIN").await, err("25006"));
    assert_eq!(run(&mut c, "ROLLBACK").await, ok(&[]));
}

#[tokio::test]
async fn a_setting_made_in_a_savepoint_goes_with_it() {
    let (_engine, mut c) = setup().await;
    assert_eq!(run(&mut c, "CREATE TABLE sp (v INT)").await, ok(&[]));
    // Rolled back with the savepoint, whichever way it was set.
    for set in [
        "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
        "SET default_transaction_read_only = on",
        "SET LOCAL default_transaction_read_only = on",
    ] {
        for sql in [
            "BEGIN",
            "SAVEPOINT a",
            set,
            "ROLLBACK TO SAVEPOINT a",
            "COMMIT",
        ] {
            assert_eq!(run(&mut c, sql).await, ok(&[]), "{set}: {sql}");
        }
        assert_eq!(
            run(&mut c, "SHOW default_transaction_read_only").await,
            ok(&["off"]),
            "{set}"
        );
        assert_eq!(run(&mut c, "INSERT INTO sp VALUES (1)").await, ok(&[]));
    }
    // Kept by RELEASE and by the transaction's COMMIT.
    for sql in [
        "BEGIN",
        "SAVEPOINT a",
        "SET default_transaction_read_only = on",
        "RELEASE SAVEPOINT a",
        "COMMIT",
    ] {
        assert_eq!(run(&mut c, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(
        run(&mut c, "SHOW default_transaction_read_only").await,
        ok(&["on"])
    );
    assert_eq!(
        run(&mut c, "SET default_transaction_read_only = off").await,
        ok(&[])
    );
    // A setting made before the savepoint keeps that value; nested savepoints unwind in order.
    for sql in [
        "BEGIN",
        "SET search_path = a1",
        "SAVEPOINT a",
        "SET search_path = a2",
        "SAVEPOINT b",
        "SET search_path = a3",
        "SET default_transaction_read_only = on",
        "ROLLBACK TO SAVEPOINT b",
    ] {
        assert_eq!(run(&mut c, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(run(&mut c, "SHOW search_path").await, ok(&["a2"]));
    assert_eq!(
        run(&mut c, "SHOW default_transaction_read_only").await,
        ok(&["off"])
    );
    assert_eq!(run(&mut c, "ROLLBACK TO SAVEPOINT a").await, ok(&[]));
    assert_eq!(run(&mut c, "SHOW search_path").await, ok(&["a1"]));
    // After an error, rolling back to the savepoint puts its settings back too.
    for sql in ["SAVEPOINT c", "SET search_path = a4"] {
        assert_eq!(run(&mut c, sql).await, ok(&[]), "{sql}");
    }
    assert_eq!(run(&mut c, "SELECT * FROM nosuch").await, err("42P01"));
    assert_eq!(run(&mut c, "ROLLBACK TO SAVEPOINT c").await, ok(&[]));
    assert_eq!(run(&mut c, "SHOW search_path").await, ok(&["a1"]));
    assert_eq!(run(&mut c, "COMMIT").await, ok(&[]));
    assert_eq!(run(&mut c, "SHOW search_path").await, ok(&["a1"]));
}
