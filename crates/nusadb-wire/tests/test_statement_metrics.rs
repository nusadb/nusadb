//! `nusadb_queries_total` counts every statement the server answers, once, over the simple and the
//! extended protocol, and `nusadb_query_errors_total` those it answers with an error.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/expect"
)]

use std::future::pending;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{
    BackendMessage, Connection, FrontendMessage, Metrics, PROTOCOL_VERSION, ServerConfig,
    serve_with_shutdown,
};
use tokio::net::{TcpListener, TcpStream};

type Client = Connection<TcpStream>;

async fn send(client: &mut Client, msg: FrontendMessage) {
    client.write_frame(&msg.encode().unwrap()).await.unwrap();
}

/// Read through to the next `ReadyForQuery`, returning how many errors came back.
async fn until_ready(client: &mut Client) -> usize {
    let mut errors = 0;
    loop {
        let frame = client.read_frame().await.unwrap().unwrap();
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::ReadyForQuery(_) => return errors,
            BackendMessage::Error { .. } => errors += 1,
            _ => {},
        }
    }
}

async fn simple(client: &mut Client, sql: &str) -> usize {
    send(
        client,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    until_ready(client).await
}

/// Parse, Bind, Describe the portal, then `executes` Executes of at most `max_rows` rows, and Sync.
async fn extended(client: &mut Client, sql: &str, max_rows: u32, executes: usize) -> usize {
    send(
        client,
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(
        client,
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: Vec::new(),
            result_formats: Vec::new(),
        },
    )
    .await;
    send(
        client,
        FrontendMessage::Describe {
            target: nusadb_wire::DescribeTarget::Portal,
            name: String::new(),
        },
    )
    .await;
    for _ in 0..executes {
        send(
            client,
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows,
            },
        )
        .await;
    }
    send(client, FrontendMessage::Sync).await;
    until_ready(client).await
}

#[tokio::test]
async fn every_statement_is_counted_once_over_either_protocol() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let metrics = Arc::new(Metrics::new());
    let config = ServerConfig {
        metrics: Some(Arc::clone(&metrics)),
        ..ServerConfig::default()
    };
    let server = tokio::spawn(serve_with_shutdown(
        listener,
        engine,
        config,
        pending::<()>(),
    ));
    let mut client = Connection::new(TcpStream::connect(addr).await.unwrap());
    send(
        &mut client,
        FrontendMessage::Startup {
            major: PROTOCOL_VERSION.0,
            minor: PROTOCOL_VERSION.1,
            user: "nusadb-root".to_owned(),
            database: "nusadb".to_owned(),
        },
    )
    .await;
    until_ready(&mut client).await;
    let counts = || (metrics.queries_total(), metrics.query_errors_total());
    let mut expect = (0, 0);
    // (what runs, statements it is, of which errors)
    let steps: Vec<(&str, u64, u64)> = vec![
        ("simple", 1, 0),
        ("simple error", 1, 1),
        ("simple two statements", 2, 0),
        ("simple LISTEN", 1, 0),
        ("simple NOTIFY", 1, 0),
        ("simple LISTEN and a SELECT", 2, 0),
        ("extended INSERT", 1, 0),
        ("extended SELECT fetched in two parts", 1, 0),
        ("extended error at Describe", 1, 1),
        ("extended error at Execute", 1, 1),
    ];
    for (step, statements, errors) in steps {
        let got = match step {
            "simple" => simple(&mut client, "CREATE TABLE t (a INT)").await,
            "simple error" => simple(&mut client, "SELECT * FROM ghost").await,
            "simple two statements" => simple(&mut client, "SELECT 1; SELECT 2").await,
            "simple LISTEN" => simple(&mut client, "LISTEN ch").await,
            "simple NOTIFY" => simple(&mut client, "NOTIFY ch").await,
            "simple LISTEN and a SELECT" => simple(&mut client, "LISTEN c2; SELECT 1").await,
            "extended INSERT" => extended(&mut client, "INSERT INTO t VALUES (1), (2)", 0, 1).await,
            "extended SELECT fetched in two parts" => {
                extended(&mut client, "SELECT a FROM t", 1, 2).await
            },
            "extended error at Describe" => {
                extended(&mut client, "SELECT * FROM ghost", 0, 1).await
            },
            "extended error at Execute" => {
                extended(&mut client, "SELECT 1 / (a - a) FROM t", 0, 1).await
            },
            other => panic!("unknown step {other}"),
        };
        assert_eq!(got as u64, errors, "{step}: errors the client saw");
        expect.0 += statements;
        expect.1 += errors;
        assert_eq!(counts(), expect, "{step}");
    }
    let text = metrics.render_prometheus();
    assert!(
        text.contains(
            "# HELP nusadb_queries_total Total statements executed, over the simple and the \
             extended protocol."
        ),
        "{text}"
    );
    server.abort();
}
