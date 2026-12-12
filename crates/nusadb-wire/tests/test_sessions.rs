//! The `nusadb_sessions` view and `nusadb_backend_pid()` over a real server: what each session
//! is listed doing, and which sessions each role may list.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test: unwrap/panic-on-failure is the assertion mechanism"
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{
    BackendMessage, ClusterError, Connection, DatabaseCluster, FrontendMessage, PROTOCOL_VERSION,
    Requester, ServerConfig, serve_cluster_with_shutdown,
};
use tokio::net::{TcpListener, TcpStream};

type Client = Connection<TcpStream>;
type Rows = Vec<Vec<Option<String>>>;

/// Two databases, `nusadb` and `other`, each its own engine.
struct TwoDatabases {
    engines: Mutex<HashMap<String, Arc<dyn StorageEngine>>>,
}

impl DatabaseCluster for TwoDatabases {
    fn open(&self, name: &str) -> Result<Option<Arc<dyn StorageEngine>>, ClusterError> {
        Ok(self.engines.lock().unwrap().get(name).cloned())
    }
    fn create(&self, name: &str, _if_not_exists: bool, _owner: &str) -> Result<bool, ClusterError> {
        Err(ClusterError::Unsupported(format!("cannot create {name}")))
    }
    fn drop_database(
        &self,
        name: &str,
        _: bool,
        _: &str,
        _: &Requester,
    ) -> Result<bool, ClusterError> {
        Err(ClusterError::Unsupported(format!("cannot drop {name}")))
    }
    fn list(&self) -> Vec<String> {
        let mut names: Vec<String> = self.engines.lock().unwrap().keys().cloned().collect();
        names.sort();
        names
    }
}

/// Start a server over two fresh databases and return its address.
async fn start() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut engines: HashMap<String, Arc<dyn StorageEngine>> = HashMap::new();
    engines.insert("nusadb".to_owned(), Arc::new(BtreeEngine::new()));
    engines.insert("other".to_owned(), Arc::new(BtreeEngine::new()));
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(TwoDatabases {
        engines: Mutex::new(engines),
    });
    tokio::spawn(serve_cluster_with_shutdown(
        listener,
        cluster,
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    addr
}

async fn send(client: &mut Client, message: FrontendMessage) {
    client
        .write_frame(&message.encode().unwrap())
        .await
        .unwrap();
}

async fn connect(addr: std::net::SocketAddr, user: &str, database: &str) -> Client {
    let mut client = Connection::new(TcpStream::connect(addr).await.unwrap());
    send(
        &mut client,
        FrontendMessage::Startup {
            major: PROTOCOL_VERSION.0,
            minor: PROTOCOL_VERSION.1,
            user: user.to_owned(),
            database: database.to_owned(),
        },
    )
    .await;
    collect(&mut client).await.unwrap();
    client
}

/// Read up to the next `ReadyForQuery`: the rows, or the SQLSTATE of the error.
async fn collect(client: &mut Client) -> Result<Rows, String> {
    let mut rows = Vec::new();
    let mut error = None;
    loop {
        let frame = client.read_frame().await.unwrap().expect("server closed");
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::DataRow { values } => rows.push(
                values
                    .into_iter()
                    .map(|v| v.map(|b| String::from_utf8(b).unwrap()))
                    .collect(),
            ),
            BackendMessage::Error { code, .. } => error = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    error.map_or(Ok(rows), Err)
}

async fn run(client: &mut Client, sql: &str) -> Result<Rows, String> {
    send(
        client,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    collect(client).await
}

async fn ok(client: &mut Client, sql: &str) -> Rows {
    run(client, sql)
        .await
        .unwrap_or_else(|code| panic!("`{sql}` failed with {code}"))
}

/// The session's own pid, as `nusadb_backend_pid()` reports it.
async fn pid(client: &mut Client) -> String {
    ok(client, "SELECT nusadb_backend_pid()").await[0][0]
        .clone()
        .unwrap()
}

/// `(pid, user_name, database)` of every session `client` may list, by pid.
async fn listed(client: &mut Client) -> Vec<(String, String, String)> {
    ok(
        client,
        "SELECT pid, user_name, database FROM nusadb_sessions ORDER BY pid",
    )
    .await
    .into_iter()
    .map(|row| {
        (
            row[0].clone().unwrap(),
            row[1].clone().unwrap(),
            row[2].clone().unwrap(),
        )
    })
    .collect()
}

/// The `state`, `query` and whether `xact_start` is set, of session `pid`, as `client` lists it.
async fn activity(client: &mut Client, pid: &str) -> (String, String, bool) {
    let rows = ok(
        client,
        &format!(
            "SELECT state, query, xact_start IS NOT NULL FROM nusadb_sessions WHERE pid = {pid}"
        ),
    )
    .await;
    assert_eq!(rows.len(), 1, "session {pid} listed once: {rows:?}");
    (
        rows[0][0].clone().unwrap(),
        rows[0][1].clone().unwrap(),
        rows[0][2].as_deref() == Some("true"),
    )
}

async fn setup_roles(addr: std::net::SocketAddr) {
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    for sql in [
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE boss LOGIN",
        "CREATE ROLE ned LOGIN NOINHERIT",
        "GRANT alice TO boss",
        "GRANT alice TO ned",
        "CREATE TABLE one (x INT)",
        "INSERT INTO one VALUES (1)",
        "GRANT SELECT ON one TO alice",
    ] {
        ok(&mut root, sql).await;
    }
    let mut other = connect(addr, "nusadb-root", "other").await;
    ok(&mut other, "CREATE ROLE alice LOGIN").await;
}

#[tokio::test]
async fn each_session_is_listed_with_what_it_runs_and_the_block_it_holds_open() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    let mut alice = connect(addr, "alice", "nusadb").await;
    let root_pid = pid(&mut root).await;
    let alice_pid = pid(&mut alice).await;
    assert_ne!(root_pid, alice_pid);

    // The reading session is running the statement that reads the view.
    let own = "SELECT state, query FROM nusadb_sessions WHERE pid = nusadb_backend_pid()";
    assert_eq!(
        ok(&mut root, own).await,
        vec![vec![Some("active".to_owned()), Some(own.to_owned())]]
    );

    // Idle after a statement in autocommit: the last statement, no transaction.
    ok(&mut alice, "SELECT 1").await;
    assert_eq!(
        activity(&mut root, &alice_pid).await,
        ("idle".to_owned(), "SELECT 1".to_owned(), false)
    );

    // A block left open, then failed, then rolled back.
    ok(&mut alice, "BEGIN").await;
    ok(&mut alice, "SELECT 2").await;
    let begun = ok(
        &mut root,
        &format!("SELECT xact_start, query_start FROM nusadb_sessions WHERE pid = {alice_pid}"),
    )
    .await;
    assert!(
        begun[0][0] <= begun[0][1],
        "the block began before its statement: {begun:?}"
    );
    assert_eq!(
        activity(&mut root, &alice_pid).await,
        (
            "idle in transaction".to_owned(),
            "SELECT 2".to_owned(),
            true
        )
    );
    assert!(run(&mut alice, "SELECT 1 / 0").await.is_err());
    assert_eq!(
        activity(&mut root, &alice_pid).await,
        (
            "idle in transaction (aborted)".to_owned(),
            "SELECT 1 / 0".to_owned(),
            true
        )
    );
    ok(&mut alice, "ROLLBACK").await;
    assert_eq!(
        activity(&mut root, &alice_pid).await,
        ("idle".to_owned(), "ROLLBACK".to_owned(), false)
    );

    // The connection's address and the session's start are listed.
    let rows = ok(
        &mut root,
        &format!(
            "SELECT client_addr LIKE '127.0.0.1:%', backend_start <= query_start \
             FROM nusadb_sessions WHERE pid = {alice_pid}"
        ),
    )
    .await;
    assert_eq!(
        rows,
        vec![vec![Some("true".to_owned()), Some("true".to_owned())]]
    );

    // A long statement is kept to its first 1024 bytes.
    let long = format!("SELECT '{}'", "x".repeat(2000));
    ok(&mut alice, &long).await;
    let rows = ok(
        &mut root,
        &format!("SELECT length(query) FROM nusadb_sessions WHERE pid = {alice_pid}"),
    )
    .await;
    assert_eq!(rows, vec![vec![Some("1024".to_owned())]]);

    // A closed connection is no longer listed.
    send(&mut alice, FrontendMessage::Terminate).await;
    drop(alice);
    for _ in 0..200 {
        if !listed(&mut root)
            .await
            .iter()
            .any(|(p, _, _)| *p == alice_pid)
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("a closed session stays listed");
}

#[tokio::test]
async fn a_role_lists_the_sessions_of_its_database_whose_role_it_holds() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    let mut alice = connect(addr, "alice", "nusadb").await;
    let mut alice2 = connect(addr, "alice", "nusadb").await;
    let mut bob = connect(addr, "bob", "nusadb").await;
    let mut boss = connect(addr, "boss", "nusadb").await;
    let mut ned = connect(addr, "ned", "nusadb").await;
    let mut elsewhere = connect(addr, "alice", "other").await;
    let mut root_other = connect(addr, "nusadb-root", "other").await;
    let (alice_pid, alice2_pid) = (pid(&mut alice).await, pid(&mut alice2).await);
    let elsewhere_pid = pid(&mut elsewhere).await;
    let root_pid = pid(&mut root).await;
    let pids = |rows: Vec<(String, String, String)>| -> Vec<String> {
        rows.into_iter().map(|(p, _, _)| p).collect()
    };
    let sorted = |mut v: Vec<String>| {
        v.sort_by_key(|p| p.parse::<u64>().unwrap());
        v
    };

    // A superuser lists every session of the server, in both databases.
    let all = listed(&mut root).await;
    assert_eq!(all.len(), 8, "{all:?}");
    assert!(all.contains(&(elsewhere_pid.clone(), "alice".into(), "other".into())));
    assert_eq!(listed(&mut root_other).await.len(), 8);

    // Alice lists her own sessions in her database, not those in the other database even under
    // the same name, nor anyone else's.
    let mine = sorted(vec![alice_pid.clone(), alice2_pid.clone()]);
    assert_eq!(pids(listed(&mut alice).await), mine);
    assert_eq!(
        pids(listed(&mut elsewhere).await),
        vec![elsewhere_pid.clone()]
    );
    // A superuser's session is not alice's to list.
    assert!(
        listed(&mut alice)
            .await
            .iter()
            .all(|(p, _, _)| *p != root_pid)
    );
    // Bob lists only his own.
    assert_eq!(listed(&mut bob).await.len(), 1);
    // A member that inherits alice lists hers and its own; one that does not inherit only its own.
    assert_eq!(listed(&mut boss).await.len(), 3);
    assert_eq!(listed(&mut ned).await.len(), 1);
    // `SET ROLE` lists as the role switched to: its own session logged in as ned is not alice's.
    ok(&mut ned, "SET ROLE alice").await;
    assert_eq!(pids(listed(&mut ned).await), mine);
    ok(&mut ned, "RESET ROLE").await;
    // A superuser that switches to alice lists what alice lists, its own session not included.
    ok(&mut root, "SET ROLE alice").await;
    assert_eq!(pids(listed(&mut root).await), mine);
    ok(&mut root, "RESET ROLE").await;
}

#[tokio::test]
async fn every_way_of_reading_the_view_lists_the_same_sessions() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    let mut alice = connect(addr, "alice", "nusadb").await;
    let mut alice2 = connect(addr, "alice", "nusadb").await;
    let mut bob = connect(addr, "bob", "nusadb").await;
    let alice_pid = pid(&mut alice).await;
    let root_pid = pid(&mut root).await;
    let _ = pid(&mut alice2).await;

    // A role lists the same sessions when the view is read in a derived table, through a join, by `COPY`, or
    // with the extended protocol; a reference elsewhere in a query is refused for the role.
    let count = ok(
        &mut bob,
        "SELECT count(*) FROM (SELECT * FROM nusadb_sessions) s",
    )
    .await;
    assert_eq!(count, vec![vec![Some("1".to_owned())]]);
    let count = ok(
        &mut alice,
        "SELECT count(*) FROM nusadb_sessions a JOIN nusadb_sessions b ON a.pid = b.pid",
    )
    .await;
    assert_eq!(count, vec![vec![Some("2".to_owned())]]);
    assert_eq!(
        run(
            &mut bob,
            "SELECT 1 WHERE EXISTS (SELECT 1 FROM nusadb_sessions)"
        )
        .await,
        Err("42501".to_owned())
    );
    send(
        &mut bob,
        FrontendMessage::Query {
            sql: "COPY (SELECT user_name FROM nusadb_sessions) TO STDOUT".to_owned(),
        },
    )
    .await;
    let mut copied = Vec::new();
    loop {
        let frame = bob.read_frame().await.unwrap().unwrap();
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::CopyData { data } => copied.push(String::from_utf8(data).unwrap()),
            BackendMessage::Error { code, .. } => panic!("COPY failed: {code}"),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    assert_eq!(copied, vec!["bob\n".to_owned()]);

    let sql = "SELECT pid, state, query FROM nusadb_sessions";
    for message in [
        FrontendMessage::Parse {
            name: "s".to_owned(),
            sql: sql.to_owned(),
            param_types: Vec::new(),
        },
        FrontendMessage::Bind {
            portal: "p".to_owned(),
            statement: "s".to_owned(),
            params: Vec::new(),
            result_formats: Vec::new(),
        },
        FrontendMessage::Execute {
            portal: "p".to_owned(),
            max_rows: 0,
        },
        FrontendMessage::Sync,
    ] {
        send(&mut alice, message).await;
    }
    let rows = collect(&mut alice).await.unwrap();
    assert_eq!(rows.len(), 2);
    let own = rows
        .iter()
        .find(|row| row[0].as_deref() == Some(alice_pid.as_str()))
        .unwrap();
    assert_eq!(own[1].as_deref(), Some("active"));
    assert_eq!(own[2].as_deref(), Some(sql));

    // A superuser's sessions and their statements are never listed to another role.
    let all = listed(&mut alice).await;
    assert!(all.iter().all(|(p, _, _)| *p != root_pid));
}

#[tokio::test]
async fn the_view_is_read_as_it_stands_on_every_reading() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut alice = connect(addr, "alice", "nusadb").await;
    let mut alice2 = connect(addr, "alice", "nusadb").await;
    let read = "SELECT query FROM nusadb_sessions WHERE pid <> nusadb_backend_pid()";

    // The same statement read again, by the simple and by the SQL-level prepared path, follows
    // what the other session does (never a cached plan or result).
    for step in ["SELECT 11", "SELECT 12", "SELECT 13"] {
        ok(&mut alice2, step).await;
        assert_eq!(
            ok(&mut alice, read).await,
            vec![vec![Some(step.to_owned())]]
        );
    }
    // Also when the query reads a table, whose plan the connection would otherwise keep.
    let joined = "SELECT s.query FROM nusadb_sessions s JOIN one ON s.pid > one.x \
                  WHERE s.pid <> nusadb_backend_pid()";
    for step in ["SELECT 14", "SELECT 15", "SELECT 16"] {
        ok(&mut alice2, step).await;
        assert_eq!(
            ok(&mut alice, joined).await,
            vec![vec![Some(step.to_owned())]]
        );
    }
    ok(&mut alice, &format!("PREPARE q AS {read}")).await;
    for step in ["SELECT 21", "SELECT 22"] {
        ok(&mut alice2, step).await;
        assert_eq!(
            ok(&mut alice, "EXECUTE q").await,
            vec![vec![Some(step.to_owned())]]
        );
    }

    // Inside a transaction block, each statement reads the sessions anew.
    ok(&mut alice, "BEGIN").await;
    ok(&mut alice2, "SELECT 31").await;
    assert_eq!(
        ok(&mut alice, read).await,
        vec![vec![Some("SELECT 31".to_owned())]]
    );
    ok(&mut alice2, "SELECT 32").await;
    assert_eq!(
        ok(&mut alice, read).await,
        vec![vec![Some("SELECT 32".to_owned())]]
    );
    ok(&mut alice, "ROLLBACK").await;

    // A session cannot set the process id it reads as its own.
    let before = pid(&mut alice2).await;
    let forged = format!("SET \"{}\" = '1'", nusadb_sql::CONNECTION_PID_SETTING);
    assert!(run(&mut alice2, &forged).await.is_err());
    assert_eq!(pid(&mut alice2).await, before);

    // Its pid stays what the session is listed under.
    let listed_pid = ok(
        &mut alice2,
        "SELECT pid = nusadb_backend_pid() FROM nusadb_sessions WHERE query LIKE '%listed_pid%'",
    )
    .await;
    assert_eq!(listed_pid, vec![vec![Some("true".to_owned())]]);
}

#[tokio::test]
async fn sessions_of_another_server_in_the_process_are_not_listed() {
    let (first, second) = (start().await, start().await);
    let mut a = connect(first, "nusadb-root", "nusadb").await;
    let mut b = connect(second, "nusadb-root", "nusadb").await;
    let b_pid = pid(&mut b).await;
    let on_first = listed(&mut a).await;
    assert_eq!(on_first.len(), 1, "{on_first:?}");
    assert!(on_first.iter().all(|(p, _, _)| *p != b_pid));
    assert_eq!(listed(&mut b).await.len(), 1);
}
