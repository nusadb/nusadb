//! Protocol 1.4 over a connection: `RowDescriptionMeta` (each result column's source, nullability,
//! type modifier and identity flag), the parameter types of a described statement, and the row a
//! described statement returns; and that a connection at minor 3 keeps the 1.3 messages.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{
    BackendMessage, ColumnMeta, Connection, DescribeTarget, FrontendMessage, handle_client,
};
use tokio::io::DuplexStream;

type Conn = Connection<DuplexStream>;

async fn next(conn: &mut Conn) -> BackendMessage {
    let frame = conn.read_frame().await.unwrap().unwrap();
    BackendMessage::decode(&frame).unwrap()
}

async fn send(conn: &mut Conn, msg: FrontendMessage) {
    conn.write_frame(&msg.encode().unwrap()).await.unwrap();
}

async fn connect(engine: &Arc<dyn StorageEngine>, minor: u16) -> Conn {
    let (client, server) = tokio::io::duplex(256 * 1024);
    tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor,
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

/// Every message of one reply, up to and including `ReadyForQuery`.
async fn reply(conn: &mut Conn) -> Vec<BackendMessage> {
    let mut out = Vec::new();
    loop {
        let msg = next(conn).await;
        let done = matches!(msg, BackendMessage::ReadyForQuery(_));
        out.push(msg);
        if done {
            return out;
        }
    }
}

async fn run(conn: &mut Conn, sql: &str) -> Vec<BackendMessage> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    reply(conn).await
}

fn meta_of(messages: &[BackendMessage]) -> Vec<ColumnMeta> {
    messages
        .iter()
        .find_map(|m| match m {
            BackendMessage::RowDescriptionMeta { columns } => Some(columns.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no RowDescriptionMeta in {messages:?}"))
}

const fn source(c: &ColumnMeta) -> (&str, &str, &str, i32, u8) {
    (
        c.table.as_str(),
        c.column.as_str(),
        c.schema.as_str(),
        c.type_modifier,
        c.flags,
    )
}

const NOT_NULL: u8 = 1;
const NULLABLE: u8 = 2;
const IDENTITY: u8 = 4;

async fn setup(minor: u16) -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut conn = connect(&engine, minor).await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (id INT PRIMARY KEY, v VARCHAR(10), n NUMERIC(20,4), s SERIAL, \
         g INT GENERATED ALWAYS AS IDENTITY, req TEXT NOT NULL, vec VECTOR(3))",
        "INSERT INTO app.t (id, v, n, req, vec) VALUES (1, 'a', 1.5, 'r', '[1,2,3]')",
        "CREATE TABLE u (id INT PRIMARY KEY, t_id INT)",
        "CREATE VIEW vt AS SELECT id, v FROM app.t",
        "CREATE FUNCTION f(a INT, b INT) RETURNS INT LANGUAGE SQL AS 'SELECT a + b'",
    ] {
        let out = run(&mut conn, sql).await;
        assert!(
            !out.iter()
                .any(|m| matches!(m, BackendMessage::Error { .. })),
            "{sql}: {out:?}"
        );
    }
    (engine, conn)
}

#[tokio::test]
async fn a_query_describes_where_each_column_comes_from() {
    let (_engine, mut c) = setup(4).await;
    let cols = meta_of(
        &run(
            &mut c,
            "SELECT id, v, n, s, g, req, vec, id + 1 AS e FROM app.t",
        )
        .await,
    );
    assert_eq!(cols.len(), 8);
    assert_eq!(source(&cols[0]), ("t", "id", "app", -1, NOT_NULL));
    assert_eq!(source(&cols[1]), ("t", "v", "app", 10, NULLABLE));
    assert_eq!(
        source(&cols[2]),
        ("t", "n", "app", (20 << 16) | 4, NULLABLE)
    );
    assert_eq!(cols[3].flags & IDENTITY, IDENTITY, "SERIAL: {:?}", cols[3]);
    assert_eq!(
        cols[4].flags & IDENTITY,
        IDENTITY,
        "identity: {:?}",
        cols[4]
    );
    assert_eq!(source(&cols[5]), ("t", "req", "app", -1, NOT_NULL));
    assert_eq!(source(&cols[6]).3, 3, "a vector's dimension");
    // An expression has no source and an unknown nullability.
    assert_eq!(source(&cols[7]), ("", "", "", -1, 0));
    assert_eq!(cols[7].type_tag, 0x02);
    // The null-padded side of an outer join is nullable.
    let cols = meta_of(
        &run(
            &mut c,
            "SELECT t.id, u.id FROM app.t AS t LEFT JOIN u ON u.t_id = t.id",
        )
        .await,
    );
    assert_eq!(source(&cols[0]), ("t", "id", "app", -1, NOT_NULL));
    assert_eq!(source(&cols[1]), ("u", "id", "public", -1, NULLABLE));
    // A view's column reports the table column it reads; an aggregate has no source.
    let cols = meta_of(&run(&mut c, "SELECT id, v FROM vt").await);
    assert_eq!(source(&cols[0]).0, "t");
    let cols = meta_of(&run(&mut c, "SELECT count(*) FROM app.t").await);
    assert_eq!(source(&cols[0]), ("", "", "", -1, 0));
    // RETURNING, SHOW and a CTE.
    let cols = meta_of(&run(&mut c, "INSERT INTO u VALUES (5, 1) RETURNING id, t_id").await);
    assert_eq!(source(&cols[0]), ("u", "id", "public", -1, NOT_NULL));
    let cols = meta_of(&run(&mut c, "SHOW search_path").await);
    assert_eq!((cols[0].type_tag, cols[0].table.as_str()), (0x05, ""));
    // A common table expression's column reads through to the table it reads.
    let cols = meta_of(&run(&mut c, "WITH w AS (SELECT id FROM u) SELECT id FROM w").await);
    assert_eq!(source(&cols[0]).0, "u");
    // A column a USING join merges: the left table's in an inner or left join, the right table's
    // in a right join, none in a full join, which fills it from either side.
    let tables = "app.t AS t";
    for (join, want) in [
        ("JOIN", ("t", "id", "app", -1, NOT_NULL)),
        ("LEFT JOIN", ("t", "id", "app", -1, NOT_NULL)),
        ("RIGHT JOIN", ("u", "id", "public", -1, NOT_NULL)),
        ("FULL JOIN", ("", "", "", -1, 0)),
    ] {
        let sql = format!("SELECT id, t_id FROM {tables} {join} u USING (id)");
        let cols = meta_of(&run(&mut c, &sql).await);
        assert_eq!(source(&cols[0]), want, "{sql}");
        assert_eq!(source(&cols[1]).1, "t_id", "{sql}");
    }
}

#[tokio::test]
async fn a_statement_is_described_with_its_parameter_types_and_row() {
    let (engine, _c) = setup(4).await;
    for (minor, typed) in [(4, true), (3, false)] {
        let mut x = connect(&engine, minor).await;
        send(
            &mut x,
            FrontendMessage::Parse {
                name: "s".to_owned(),
                sql: "SELECT id, v FROM app.t WHERE id = $1 AND v = $2".to_owned(),
                param_types: Vec::new(),
            },
        )
        .await;
        send(
            &mut x,
            FrontendMessage::Describe {
                target: DescribeTarget::Statement,
                name: "s".to_owned(),
            },
        )
        .await;
        send(&mut x, FrontendMessage::Sync).await;
        let out = reply(&mut x).await;
        if typed {
            assert_eq!(
                out.get(1),
                Some(&BackendMessage::ParameterDescriptionTyped {
                    types: vec![0x02, 0x05]
                })
            );
            assert_eq!(source(&meta_of(&out)[1]).0, "t");
        } else {
            assert_eq!(
                out.get(1..3),
                Some(
                    [
                        BackendMessage::ParameterDescription { count: 2 },
                        BackendMessage::NoData
                    ]
                    .as_slice()
                )
            );
        }
    }
    // A parameter passed to a routine takes the routine parameter's type.
    let mut x = connect(&engine, 4).await;
    send(
        &mut x,
        FrontendMessage::Parse {
            name: "f".to_owned(),
            sql: "SELECT f($1, $2)".to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(
        &mut x,
        FrontendMessage::Describe {
            target: DescribeTarget::Statement,
            name: "f".to_owned(),
        },
    )
    .await;
    // Bound to NULLs, the portal describes and runs.
    send(
        &mut x,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: "f".to_owned(),
            params: vec![None, None],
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
    let out = reply(&mut x).await;
    assert_eq!(
        out.get(1),
        Some(&BackendMessage::ParameterDescriptionTyped {
            types: vec![0x02, 0x02]
        })
    );
    assert_eq!(meta_of(&out)[0].type_tag, 0x02);
    assert!(
        !out.iter()
            .any(|m| matches!(m, BackendMessage::Error { .. })),
        "{out:?}"
    );
    assert!(out.contains(&BackendMessage::DataRow { values: vec![None] }));
    // The row description comes from the two Describes, never again from Execute.
    let described = out
        .iter()
        .filter(|m| matches!(m, BackendMessage::RowDescriptionMeta { .. }))
        .count();
    assert_eq!(described, 2, "{out:?}");
    // A statement whose shape analysis cannot settle describes as no rows.
    send(
        &mut x,
        FrontendMessage::Parse {
            name: "bad".to_owned(),
            sql: "SELECT * FROM no_such_table WHERE a = $1".to_owned(),
            param_types: vec![0x02],
        },
    )
    .await;
    send(
        &mut x,
        FrontendMessage::Describe {
            target: DescribeTarget::Statement,
            name: "bad".to_owned(),
        },
    )
    .await;
    send(&mut x, FrontendMessage::Sync).await;
    let out = reply(&mut x).await;
    assert_eq!(
        out.get(1..3),
        Some(
            [
                BackendMessage::ParameterDescriptionTyped { types: vec![0x02] },
                BackendMessage::NoData
            ]
            .as_slice()
        )
    );
    // A CALL describes its parameters by the procedure's and its row by the output parameters.
    let made = run(
        &mut x,
        "CREATE PROCEDURE pio(IN a INT, INOUT x NUMERIC(10,2), OUT y TEXT) AS \
         $$ BEGIN x := x + a; y := 'z'; END $$",
    )
    .await;
    assert!(
        !made
            .iter()
            .any(|m| matches!(m, BackendMessage::Error { .. })),
        "{made:?}"
    );
    send(
        &mut x,
        FrontendMessage::Parse {
            name: "c".to_owned(),
            sql: "CALL pio($1, $2, NULL)".to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(
        &mut x,
        FrontendMessage::Describe {
            target: DescribeTarget::Statement,
            name: "c".to_owned(),
        },
    )
    .await;
    send(&mut x, FrontendMessage::Sync).await;
    let out = reply(&mut x).await;
    assert_eq!(
        out.get(1),
        Some(&BackendMessage::ParameterDescriptionTyped {
            types: vec![0x02, 0x04]
        }),
        "{out:?}"
    );
    let row: Vec<(String, u8)> = meta_of(&out)
        .into_iter()
        .map(|c| (c.name, c.type_tag))
        .collect();
    assert_eq!(row, [("x".to_owned(), 0x04), ("y".to_owned(), 0x05)]);
}

#[tokio::test]
async fn a_connection_below_minor_four_keeps_the_earlier_messages() {
    let (engine, _c) = setup(4).await;
    for (minor, expect) in [(0, 'T'), (1, 'y'), (3, 'y'), (4, 'm')] {
        let mut x = connect(&engine, minor).await;
        let out = run(&mut x, "SELECT id FROM app.t").await;
        let letter = out.iter().find_map(|m| match m {
            BackendMessage::RowDescription { .. } => Some('T'),
            BackendMessage::RowDescriptionTyped { .. } => Some('y'),
            BackendMessage::RowDescriptionMeta { .. } => Some('m'),
            _ => None,
        });
        assert_eq!(letter, Some(expect), "minor {minor}");
    }
}
