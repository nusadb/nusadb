//! How long an extended-query portal lives.
//!
//! A portal belongs to the transaction it was made in. Outside a transaction block that is the
//! implicit transaction a `Sync` ends; inside one it is the block, and a `ROLLBACK TO SAVEPOINT`
//! drops every portal made since that savepoint. An `Execute` of a dropped portal is refused with
//! `34000`. Prepared statements are not portals and outlive all of it.
//!
//! Each case is a script of protocol messages; the replies are written as a compact line of tokens
//! (`D:<row>` a data row, `s` suspended, `C:<tag>` complete, `E:<code>` error, `Z:<status>` ready,
//! `1`/`2`/`3`/`n` the parse, bind, close and no-data acknowledgements).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic; linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{
    BackendMessage, Connection, DescribeTarget, FrontendMessage, TxnStatus, handle_client,
};
use tokio::io::DuplexStream;

type Conn = Connection<DuplexStream>;

/// One protocol message of a script.
#[derive(Clone, Copy)]
enum Op<'a> {
    Query(&'a str),
    Parse(&'a str, &'a str),
    Bind(&'a str, &'a str),
    Describe(&'a str),
    Execute(&'a str, u32),
    Close(&'a str),
    Sync,
}

use Op::{Bind, Close, Describe, Execute, Parse, Query, Sync};

/// `Parse` into the unnamed statement, `Bind` it to `portal`, `Execute` it for `max_rows` rows,
/// then the messages of `then`.
fn portal<'a>(portal: &'a str, sql: &'a str, max_rows: u32, then: &[Op<'a>]) -> Vec<Op<'a>> {
    let mut ops = vec![Parse("", sql), Bind(portal, ""), Execute(portal, max_rows)];
    ops.extend_from_slice(then);
    ops
}

async fn send(conn: &mut Conn, msg: FrontendMessage) {
    conn.write_frame(&msg.encode().unwrap()).await.unwrap();
}

fn token(msg: &BackendMessage) -> Option<String> {
    Some(match msg {
        BackendMessage::DataRow { values } => format!(
            "D:{}",
            values
                .iter()
                .map(|v| v
                    .as_ref()
                    .map_or_else(String::new, |b| String::from_utf8_lossy(b).into_owned()))
                .collect::<Vec<_>>()
                .join("|")
        ),
        BackendMessage::CommandComplete { tag } => format!("C:{tag}"),
        BackendMessage::Error { code, .. } => format!("E:{code}"),
        BackendMessage::PortalSuspended => "s".to_owned(),
        BackendMessage::ParseComplete => "1".to_owned(),
        BackendMessage::BindComplete => "2".to_owned(),
        BackendMessage::CloseComplete => "3".to_owned(),
        BackendMessage::NoData => "n".to_owned(),
        BackendMessage::ReadyForQuery(status) => format!(
            "Z:{}",
            match status {
                TxnStatus::Idle => "I",
                TxnStatus::InTransaction => "T",
                TxnStatus::Failed => "E",
            }
        ),
        _ => return None,
    })
}

/// Send the script, then read up to one `ReadyForQuery` per `Query` or `Sync` in it.
async fn run(conn: &mut Conn, ops: &[Op<'_>]) -> String {
    let mut readies = 0;
    for op in ops {
        let msg = match *op {
            Query(sql) => {
                readies += 1;
                FrontendMessage::Query {
                    sql: sql.to_owned(),
                }
            },
            Parse(name, sql) => FrontendMessage::Parse {
                name: name.to_owned(),
                sql: sql.to_owned(),
                param_types: Vec::new(),
            },
            Bind(portal, statement) => FrontendMessage::Bind {
                portal: portal.to_owned(),
                statement: statement.to_owned(),
                params: Vec::new(),
                result_formats: Vec::new(),
            },
            Describe(name) => FrontendMessage::Describe {
                target: DescribeTarget::Portal,
                name: name.to_owned(),
            },
            Execute(portal, max_rows) => FrontendMessage::Execute {
                portal: portal.to_owned(),
                max_rows,
            },
            Close(name) => FrontendMessage::Close {
                target: DescribeTarget::Portal,
                name: name.to_owned(),
            },
            Sync => {
                readies += 1;
                FrontendMessage::Sync
            },
        };
        send(conn, msg).await;
    }
    let mut out = Vec::new();
    while readies > 0 {
        let frame = conn.read_frame().await.unwrap().unwrap();
        let msg = BackendMessage::decode(&frame).unwrap();
        if matches!(msg, BackendMessage::ReadyForQuery(_)) {
            readies -= 1;
        }
        out.extend(token(&msg));
    }
    out.join(" ")
}

async fn connect(engine: &Arc<dyn StorageEngine>) -> Conn {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_client(server, Arc::clone(engine)));
    let mut conn = Connection::new(client);
    send(
        &mut conn,
        FrontendMessage::Startup {
            major: 1,
            minor: 0,
            user: "u".to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    loop {
        let frame = conn.read_frame().await.unwrap().unwrap();
        if matches!(
            BackendMessage::decode(&frame).unwrap(),
            BackendMessage::ReadyForQuery(_)
        ) {
            return conn;
        }
    }
}

/// An engine with `acct(id, bal)` holding three rows of balance 100, and a connection to it.
async fn seeded() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut conn = connect(&engine).await;
    let setup = run(
        &mut conn,
        &[
            Query("CREATE TABLE acct (id INT PRIMARY KEY, bal INT)"),
            Query("INSERT INTO acct VALUES (1, 100), (2, 100), (3, 100)"),
        ],
    )
    .await;
    assert!(!setup.contains("E:"), "{setup}");
    (engine, conn)
}

const SEL: &str = "SELECT id, bal FROM acct ORDER BY id";
const SEL_FOR_UPDATE: &str = "SELECT id, bal FROM acct ORDER BY id FOR UPDATE";

/// A `FOR UPDATE` portal made inside a savepoint goes with it: after `ROLLBACK TO` its row locks
/// are released, so it must not hand out rows another session may since have changed. Another
/// session's update is kept.
#[tokio::test]
async fn a_locking_portal_made_in_a_savepoint_is_dropped_by_rollback_to() {
    let (engine, mut conn) = seeded().await;
    let mut other = connect(&engine).await;
    assert_eq!(
        run(&mut conn, &[Query("BEGIN"), Query("SAVEPOINT s")]).await,
        "C:BEGIN Z:T C:SAVEPOINT Z:T"
    );
    assert_eq!(
        run(&mut conn, &portal("p1", SEL_FOR_UPDATE, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Query("ROLLBACK TO SAVEPOINT s")]).await,
        "C:ROLLBACK Z:T"
    );
    assert_eq!(
        run(
            &mut other,
            &[Query("UPDATE acct SET bal = 50 WHERE id = 2")]
        )
        .await,
        "C:UPDATE 1 Z:I"
    );
    // The portal is gone, and asking for it fails the block like any failed statement.
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:E"
    );
    assert_eq!(run(&mut conn, &[Query("ROLLBACK")]).await, "C:ROLLBACK Z:I");
    assert_eq!(
        run(&mut other, &[Query("SELECT bal FROM acct WHERE id = 2")]).await,
        "D:50 C:SELECT 1 Z:I"
    );
}

/// `ROLLBACK TO` drops only the portals made since the savepoint, and with two savepoints of one
/// name it is the newer one that counts. Rolling back to the same savepoint again keeps the rest.
#[tokio::test]
async fn rollback_to_keeps_the_portals_made_before_the_savepoint() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN")]).await;
    assert_eq!(
        run(&mut conn, &portal("p0", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    run(&mut conn, &[Query("SAVEPOINT s")]).await;
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    run(&mut conn, &[Query("SAVEPOINT s")]).await;
    assert_eq!(
        run(&mut conn, &portal("p2", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Query("ROLLBACK TO SAVEPOINT s")]).await,
        "C:ROLLBACK Z:T"
    );
    // The newer `s` was taken after p1, so p1 stays and p2 goes.
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "D:2|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Query("ROLLBACK TO SAVEPOINT s")]).await,
        "C:ROLLBACK Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p0", 1), Sync]).await,
        "D:2|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p2", 1), Sync]).await,
        "E:34000 Z:E"
    );
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// A portal made under a savepoint that was released belongs to the enclosing level: a later
/// `ROLLBACK TO` an outer savepoint drops it, one to a newer savepoint does not.
#[tokio::test]
async fn a_portal_under_a_released_savepoint_follows_the_enclosing_level() {
    let (_engine, mut conn) = seeded().await;
    run(
        &mut conn,
        &[Query("BEGIN"), Query("SAVEPOINT o"), Query("SAVEPOINT s")],
    )
    .await;
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(
        run(
            &mut conn,
            &[
                Query("RELEASE SAVEPOINT s"),
                Query("SAVEPOINT t"),
                Query("ROLLBACK TO SAVEPOINT t"),
            ]
        )
        .await,
        "C:RELEASE Z:T C:SAVEPOINT Z:T C:ROLLBACK Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "D:2|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Query("ROLLBACK TO SAVEPOINT o")]).await,
        "C:ROLLBACK Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:E"
    );
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// Releasing the newer of two savepoints of one name leaves the older one, and a later
/// `ROLLBACK TO` that name goes back to the older one: a portal made between the two is dropped.
#[tokio::test]
async fn rollback_to_after_releasing_the_newer_of_two_savepoints_of_one_name() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN"), Query("SAVEPOINT s")]).await;
    assert_eq!(
        run(&mut conn, &portal("p0", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(
        run(
            &mut conn,
            &[
                Query("SAVEPOINT s"),
                Query("RELEASE SAVEPOINT s"),
                Query("ROLLBACK TO SAVEPOINT s"),
            ]
        )
        .await,
        "C:SAVEPOINT Z:T C:RELEASE Z:T C:ROLLBACK Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p0", 1), Sync]).await,
        "E:34000 Z:E"
    );
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// The savepoint statements count wherever they run: in a multi-statement simple query, or from a
/// portal inside the same pipeline as the `Execute` that follows.
#[tokio::test]
async fn savepoints_from_a_batch_or_a_portal_drop_portals_too() {
    let (_engine, mut conn) = seeded().await;
    assert_eq!(
        run(&mut conn, &[Query("BEGIN; SAVEPOINT s; SELECT 1")]).await,
        "C:BEGIN C:SAVEPOINT D:1 C:SELECT 1 Z:T"
    );
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Query("SELECT 2; ROLLBACK TO SAVEPOINT s")]).await,
        "D:2 C:SELECT 1 C:ROLLBACK Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:E"
    );
    assert_eq!(
        run(&mut conn, &[Query("ROLLBACK TO SAVEPOINT s")]).await,
        "C:ROLLBACK Z:T"
    );
    assert_eq!(
        run(
            &mut conn,
            &portal(
                "p2",
                SEL,
                1,
                &[
                    Parse("rb", "ROLLBACK TO SAVEPOINT s"),
                    Bind("pr", "rb"),
                    Execute("pr", 0),
                    Execute("p2", 1),
                    Sync
                ]
            )
        )
        .await,
        "1 2 D:1|100 s 1 2 C:ROLLBACK E:34000 Z:E"
    );
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// A portal ends with its transaction block: after `COMMIT` or `ROLLBACK`, including a `COMMIT`
/// run from a portal in the same pipeline.
#[tokio::test]
async fn a_portal_ends_with_its_transaction_block() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN")]).await;
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "D:2|100 s Z:T"
    );
    assert_eq!(run(&mut conn, &[Query("COMMIT")]).await, "C:COMMIT Z:I");
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:I"
    );

    run(&mut conn, &[Query("BEGIN")]).await;
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(run(&mut conn, &[Query("ROLLBACK")]).await, "C:ROLLBACK Z:I");
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:I"
    );

    run(&mut conn, &[Query("BEGIN")]).await;
    assert_eq!(
        run(
            &mut conn,
            &portal(
                "p1",
                SEL,
                1,
                &[
                    Parse("cm", "COMMIT"),
                    Bind("pc", "cm"),
                    Execute("pc", 0),
                    Execute("p1", 1),
                    Sync
                ]
            )
        )
        .await,
        "1 2 D:1|100 s 1 2 C:COMMIT E:34000 Z:I"
    );
}

/// Outside a transaction block a portal lives until the `Sync` that ends the implicit transaction:
/// it can be executed again within the pipeline, not after it. A `BEGIN` in the pipeline makes the
/// transaction a block, and the portal then lives on with it.
#[tokio::test]
async fn an_implicit_transaction_portal_ends_at_sync() {
    let (_engine, mut conn) = seeded().await;
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Execute("p1", 1), Sync])).await,
        "1 2 D:1|100 s D:2|100 s Z:I"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:I"
    );
    // The unnamed portal too, and after a failed pipeline.
    assert_eq!(
        run(&mut conn, &portal("", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:I"
    );
    assert_eq!(run(&mut conn, &[Execute("", 1), Sync]).await, "E:34000 Z:I");
    assert_eq!(
        run(
            &mut conn,
            &portal(
                "p1",
                SEL,
                1,
                &[
                    Parse("bad", "SELECT 1 / 0"),
                    Bind("pb", "bad"),
                    Execute("pb", 0),
                    Sync
                ]
            )
        )
        .await,
        "1 2 D:1|100 s 1 2 E:22012 Z:I"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:I"
    );

    assert_eq!(
        run(
            &mut conn,
            &portal(
                "p1",
                SEL,
                1,
                &[
                    Parse("bg", "BEGIN"),
                    Bind("pb", "bg"),
                    Execute("pb", 0),
                    Sync
                ]
            )
        )
        .await,
        "1 2 D:1|100 s 1 2 C:BEGIN Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "D:2|100 s Z:T"
    );
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// A simple query runs in the unnamed portal, so it replaces the client's unnamed portal; a named
/// portal of the block is untouched.
#[tokio::test]
async fn a_simple_query_drops_only_the_unnamed_portal() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN")]).await;
    assert_eq!(
        run(&mut conn, &portal("", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Query("SELECT 7")]).await,
        "D:7 C:SELECT 1 Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "D:2|100 s Z:T"
    );
    assert_eq!(run(&mut conn, &[Execute("", 1), Sync]).await, "E:34000 Z:E");
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// A prepared statement is not a portal: one prepared inside a savepoint and a transaction that
/// both roll back still binds afterwards.
#[tokio::test]
async fn prepared_statements_outlive_savepoints_and_transactions() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN"), Query("SAVEPOINT s")]).await;
    assert_eq!(run(&mut conn, &[Parse("st", SEL), Sync]).await, "1 Z:T");
    assert_eq!(
        run(
            &mut conn,
            &[Query("ROLLBACK TO SAVEPOINT s"), Query("ROLLBACK")]
        )
        .await,
        "C:ROLLBACK Z:T C:ROLLBACK Z:I"
    );
    assert_eq!(
        run(&mut conn, &[Bind("p9", "st"), Execute("p9", 1), Sync]).await,
        "2 D:1|100 s Z:I"
    );
}

/// A failed block hands out nothing from a portal, not even rows computed before it failed, and
/// the portal is gone once the block is rolled back.
#[tokio::test]
async fn a_failed_block_refuses_a_suspended_portal() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN")]).await;
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    let failed = run(&mut conn, &[Query("SELECT 1 / 0")]).await;
    assert!(failed.ends_with("E:22012 Z:E"), "{failed}");
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:25P02 Z:E"
    );
    assert_eq!(run(&mut conn, &[Query("ROLLBACK")]).await, "C:ROLLBACK Z:I");
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:I"
    );
}

/// `Close` of a portal, then an `Execute` of it, fails the block like any failed statement.
#[tokio::test]
async fn executing_a_closed_portal_fails_the_block() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN")]).await;
    assert_eq!(
        run(
            &mut conn,
            &portal("p1", SEL, 1, &[Close("p1"), Execute("p1", 1), Sync])
        )
        .await,
        "1 2 D:1|100 s 3 E:34000 Z:E"
    );
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// `Describe` of a portal that `ROLLBACK TO` dropped is refused with `34000`, too.
#[tokio::test]
async fn describing_a_dropped_portal_fails_the_block() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN"), Query("SAVEPOINT s")]).await;
    assert_eq!(
        run(&mut conn, &portal("p1", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    run(&mut conn, &[Query("ROLLBACK TO SAVEPOINT s")]).await;
    assert_eq!(run(&mut conn, &[Describe("p1"), Sync]).await, "E:34000 Z:E");
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// A portal computes its rows, and takes their locks, when it first runs. One bound before a
/// savepoint but first executed after it is therefore dropped by a `ROLLBACK TO` that savepoint,
/// while one that ran before the savepoint is kept.
#[tokio::test]
async fn a_portal_first_run_inside_a_savepoint_counts_as_made_there() {
    let (_engine, mut conn) = seeded().await;
    run(&mut conn, &[Query("BEGIN")]).await;
    assert_eq!(
        run(
            &mut conn,
            &[Parse("", SEL_FOR_UPDATE), Bind("p1", ""), Sync]
        )
        .await,
        "1 2 Z:T"
    );
    assert_eq!(
        run(&mut conn, &portal("p0", SEL, 1, &[Sync])).await,
        "1 2 D:1|100 s Z:T"
    );
    run(&mut conn, &[Query("SAVEPOINT s")]).await;
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "D:1|100 s Z:T"
    );
    run(&mut conn, &[Query("ROLLBACK TO SAVEPOINT s")]).await;
    assert_eq!(
        run(&mut conn, &[Execute("p0", 1), Sync]).await,
        "D:2|100 s Z:T"
    );
    assert_eq!(
        run(&mut conn, &[Execute("p1", 1), Sync]).await,
        "E:34000 Z:E"
    );
    run(&mut conn, &[Query("ROLLBACK")]).await;
}

/// A named statement keeps its name until it is closed: a second Parse of the name fails and the
/// first statement still runs, while the unnamed statement is replaced by each Parse.
#[tokio::test]
async fn a_parse_of_a_name_already_prepared_fails() {
    let (_engine, mut conn) = seeded().await;
    assert_eq!(run(&mut conn, &[Parse("st", SEL), Sync]).await, "1 Z:I");
    assert_eq!(
        run(&mut conn, &[Parse("st", "SELECT 2"), Sync]).await,
        "E:42P05 Z:I"
    );
    assert_eq!(
        run(&mut conn, &[Bind("p1", "st"), Execute("p1", 1), Sync]).await,
        "2 D:1|100 s Z:I"
    );
    assert_eq!(
        run(
            &mut conn,
            &[
                Parse("", SEL),
                Parse("", "SELECT 2"),
                Bind("", ""),
                Execute("", 0),
                Sync
            ]
        )
        .await,
        "1 1 2 D:2 C:SELECT 1 Z:I"
    );
}
