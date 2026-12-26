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

/// Create the roles and the table the tests share. Returns the pids of the two sessions it used;
/// they close as it returns, and a test that counts sessions waits for them with
/// [`wait_until_gone`], since a closed session leaves the list a moment later.
async fn setup_roles(addr: std::net::SocketAddr) -> Vec<String> {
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
    vec![pid(&mut root).await, pid(&mut other).await]
}

/// Wait until none of `pids` is listed any more, as seen by `client`.
async fn wait_until_gone(client: &mut Client, pids: &[String]) {
    for _ in 0..500 {
        if !listed(client)
            .await
            .iter()
            .any(|(p, _, _)| pids.contains(p))
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("sessions {pids:?} stay listed after they closed");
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
    let setup = setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    wait_until_gone(&mut root, &setup).await;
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

    // Nor can it cancel one: even a superuser finds no such session on its own server.
    let reply = call(&mut a, &format!("SELECT nusadb_cancel_session({b_pid})")).await;
    assert_eq!(reply.0, Ok(one("false")));
    assert_eq!(
        reply.1,
        vec![(
            "WARNING".to_owned(),
            "01000".to_owned(),
            format!("PID {b_pid} is not a NusaDB server process"),
        )]
    );
    assert_eq!(ok(&mut b, "SELECT 1").await, one("1"));
}

/// A statement that runs until it is cancelled: a count over a cross join of 10^10 rows.
const LONG: &str =
    "SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b";

/// What a statement answered: its rows, or its error's SQLSTATE and message; and the notices
/// (`severity`, `code`, `message`) it raised.
type Reply = (
    Result<Rows, (String, String)>,
    Vec<(String, String, String)>,
);

/// Run `sql` on `client` and read everything up to the next `ReadyForQuery`.
async fn call(client: &mut Client, sql: &str) -> Reply {
    send(
        client,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut rows = Vec::new();
    let mut error = None;
    let mut notices = Vec::new();
    loop {
        let frame = client.read_frame().await.unwrap().expect("server closed");
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::DataRow { values } => rows.push(
                values
                    .into_iter()
                    .map(|v| v.map(|b| String::from_utf8(b).unwrap()))
                    .collect(),
            ),
            BackendMessage::Error { code, message } => error = Some((code, message)),
            BackendMessage::NoticeResponse {
                severity,
                code,
                message,
            } => notices.push((severity, code, message)),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    (error.map_or(Ok(rows), Err), notices)
}

fn one(value: &str) -> Rows {
    vec![vec![Some(value.to_owned())]]
}

/// Start [`LONG`] on `target` without reading its result, and wait until `watch` (a superuser)
/// lists session `pid` running it.
async fn start_long(watch: &mut Client, target: &mut Client, pid: &str) {
    send(
        target,
        FrontendMessage::Query {
            sql: LONG.to_owned(),
        },
    )
    .await;
    // Nothing reads this connection until the statement ends, so send the query now.
    target.flush_now().await.unwrap();
    let running = vec![vec![Some("active".to_owned()), Some(LONG.to_owned())]];
    let mut rows = Vec::new();
    for _ in 0..1000 {
        rows = ok(
            watch,
            &format!("SELECT state, query FROM nusadb_sessions WHERE pid = {pid}"),
        )
        .await;
        if rows == running {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("session {pid} never ran the long statement: {rows:?}");
}

/// The long statement `target` runs ends cancelled (`57014`) within half a minute.
async fn ends_cancelled(target: &mut Client) {
    let ended = tokio::time::timeout(std::time::Duration::from_secs(30), collect(target))
        .await
        .expect("the cancelled statement ends");
    assert_eq!(ended, Err("57014".to_owned()));
}

/// The long statement session `pid` runs is still running a moment after a refused cancel;
/// `watch` then cancels it.
async fn still_running_then_stop(watch: &mut Client, target: &mut Client, pid: &str) {
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        ok(
            watch,
            &format!("SELECT state FROM nusadb_sessions WHERE pid = {pid}")
        )
        .await,
        one("active"),
        "a refused cancel left the statement running"
    );
    assert_eq!(
        ok(watch, &format!("SELECT nusadb_cancel_session({pid})")).await,
        one("true")
    );
    ends_cancelled(target).await;
}

/// `caller` asks to cancel the long statement `target` (session `pid`) runs. A call answering
/// `true` ends that statement with `57014`; any other answer leaves it running. The target works
/// afterwards. The call's reply is returned.
async fn cancel_long(
    watch: &mut Client,
    caller: &mut Client,
    target: &mut Client,
    pid: &str,
) -> Reply {
    start_long(watch, target, pid).await;
    let reply = call(caller, &format!("SELECT nusadb_cancel_session({pid})")).await;
    if reply.0 == Ok(one("true")) {
        ends_cancelled(target).await;
    } else {
        still_running_then_stop(watch, target, pid).await;
    }
    assert_eq!(ok(target, "SELECT 7").await, one("7"));
    reply
}

/// The error a reply carries, as `(code, message)`.
fn refusal(reply: Reply) -> (String, String) {
    reply.0.expect_err("the call is refused")
}

#[tokio::test]
async fn a_role_cancels_the_statements_of_the_sessions_whose_role_it_holds() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    for sql in ["CREATE ROLE carol LOGIN", "GRANT \"nusadb-root\" TO carol"] {
        ok(&mut root, sql).await;
    }
    let mut watch = connect(addr, "nusadb-root", "nusadb").await;
    let mut alice = connect(addr, "alice", "nusadb").await;
    let mut alice2 = connect(addr, "alice", "nusadb").await;
    let mut bob = connect(addr, "bob", "nusadb").await;
    let mut boss = connect(addr, "boss", "nusadb").await;
    let mut ned = connect(addr, "ned", "nusadb").await;
    let mut carol = connect(addr, "carol", "nusadb").await;
    let mut elsewhere = connect(addr, "alice", "other").await;
    let (alice_pid, alice2_pid) = (pid(&mut alice).await, pid(&mut alice2).await);
    let (bob_pid, root_pid) = (pid(&mut bob).await, pid(&mut root).await);
    let elsewhere_pid = pid(&mut elsewhere).await;

    // A role cancels another session of its own role, and a member that inherits it does too.
    let reply = cancel_long(&mut watch, &mut alice, &mut alice2, &alice2_pid).await;
    assert_eq!(reply, (Ok(one("true")), Vec::new()));
    let reply = cancel_long(&mut watch, &mut boss, &mut alice, &alice_pid).await;
    assert_eq!(reply.0, Ok(one("true")));

    // Not the session of a role it does not hold, nor a superuser's session even when it holds
    // the superuser's role: 42501, and the statement runs on.
    let (code, message) = refusal(cancel_long(&mut watch, &mut alice, &mut bob, &bob_pid).await);
    assert_eq!(code, "42501");
    assert!(
        message.contains("privileges of the session's role"),
        "{message}"
    );
    let (code, message) = refusal(cancel_long(&mut watch, &mut alice, &mut root, &root_pid).await);
    assert_eq!(code, "42501");
    assert!(message.contains("superuser"), "{message}");
    let (code, message) = refusal(cancel_long(&mut watch, &mut carol, &mut root, &root_pid).await);
    assert_eq!(code, "42501");
    assert!(message.contains("superuser"), "{message}");

    // A member that does not inherit alice only once it switches to her.
    let (code, _) = refusal(cancel_long(&mut watch, &mut ned, &mut alice, &alice_pid).await);
    assert_eq!(code, "42501");
    ok(&mut ned, "SET ROLE alice").await;
    let reply = cancel_long(&mut watch, &mut ned, &mut alice, &alice_pid).await;
    assert_eq!(reply.0, Ok(one("true")));
    ok(&mut ned, "RESET ROLE").await;

    // A session of another database is not found for a role: false with a warning, even under
    // its own role's name there.
    let reply = cancel_long(&mut watch, &mut alice, &mut elsewhere, &elsewhere_pid).await;
    assert_eq!(reply.0, Ok(one("false")));
    assert_eq!(
        reply.1,
        vec![(
            "WARNING".to_owned(),
            "01000".to_owned(),
            format!("PID {elsewhere_pid} is not a NusaDB server process"),
        )]
    );

    // A superuser cancels any session of the server, in either database; switched to alice it
    // acts as alice.
    let reply = cancel_long(&mut watch, &mut root, &mut bob, &bob_pid).await;
    assert_eq!(reply.0, Ok(one("true")));
    let reply = cancel_long(&mut watch, &mut root, &mut elsewhere, &elsewhere_pid).await;
    assert_eq!(reply.0, Ok(one("true")));
    ok(&mut root, "SET ROLE alice").await;
    let (code, _) = refusal(cancel_long(&mut watch, &mut root, &mut bob, &bob_pid).await);
    assert_eq!(code, "42501");
    let reply = cancel_long(&mut watch, &mut root, &mut alice2, &alice2_pid).await;
    assert_eq!(reply.0, Ok(one("true")));
    ok(&mut root, "RESET ROLE").await;
}

#[tokio::test]
async fn a_pid_that_is_unknown_null_idle_or_the_callers_own() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    let mut watch = connect(addr, "nusadb-root", "nusadb").await;
    let mut alice = connect(addr, "alice", "nusadb").await;
    let mut bob = connect(addr, "bob", "nusadb").await;
    let bob_pid = pid(&mut bob).await;

    // No session has the pid: false with a warning, for a superuser as for anyone.
    for (superuser, unknown) in [(true, "999999"), (false, "999999"), (false, "-1")] {
        let client = if superuser { &mut root } else { &mut alice };
        let reply = call(client, &format!("SELECT nusadb_cancel_session({unknown})")).await;
        assert_eq!(
            reply,
            (
                Ok(one("false")),
                vec![(
                    "WARNING".to_owned(),
                    "01000".to_owned(),
                    format!("PID {unknown} is not a NusaDB server process"),
                )]
            )
        );
    }
    assert_eq!(
        call(&mut alice, "SELECT nusadb_cancel_session(NULL)").await,
        (Ok(vec![vec![None]]), Vec::new())
    );

    // Its own pid cancels the caller's own statement, unless it acts as a role that may not
    // cancel its session.
    for client in [&mut alice, &mut root] {
        let (code, _) =
            refusal(call(client, "SELECT nusadb_cancel_session(nusadb_backend_pid())").await);
        assert_eq!(code, "57014");
        assert_eq!(ok(client, "SELECT 1").await, one("1"));
    }
    ok(&mut root, "SET ROLE alice").await;
    let (code, message) = refusal(
        call(
            &mut root,
            "SELECT nusadb_cancel_session(nusadb_backend_pid())",
        )
        .await,
    );
    assert_eq!(code, "42501");
    assert!(message.contains("superuser"), "{message}");
    ok(&mut root, "RESET ROLE").await;

    // A session that waits for its client has no statement to stop: its next one runs, and a
    // block it holds open stays open.
    let cancel_bob = format!("SELECT nusadb_cancel_session({bob_pid})");
    assert_eq!(ok(&mut root, &cancel_bob).await, one("true"));
    assert_eq!(ok(&mut bob, "SELECT 2").await, one("2"));
    ok(&mut bob, "BEGIN").await;
    ok(&mut bob, "SELECT 3").await;
    assert_eq!(ok(&mut root, &cancel_bob).await, one("true"));
    assert_eq!(ok(&mut bob, "SELECT 4").await, one("4"));
    ok(&mut bob, "COMMIT").await;

    // A statement cancelled inside a block fails the block, which then waits for its rollback.
    ok(&mut bob, "BEGIN").await;
    start_long(&mut watch, &mut bob, &bob_pid).await;
    assert_eq!(ok(&mut root, &cancel_bob).await, one("true"));
    ends_cancelled(&mut bob).await;
    assert_eq!(run(&mut bob, "SELECT 5").await, Err("25P02".to_owned()));
    ok(&mut bob, "ROLLBACK").await;
    assert_eq!(ok(&mut bob, "SELECT 6").await, one("6"));
}

#[tokio::test]
async fn each_call_cancels_the_session_it_names_when_it_runs() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    let mut watch = connect(addr, "nusadb-root", "nusadb").await;
    let mut alice = connect(addr, "alice", "nusadb").await;
    let mut bob = connect(addr, "bob", "nusadb").await;
    let (alice_pid, bob_pid) = (pid(&mut alice).await, pid(&mut bob).await);

    // One call per row, each for the pid of its row: both sessions are cancelled.
    let per_row = format!(
        "SELECT pid, nusadb_cancel_session(pid) FROM nusadb_sessions \
         WHERE pid IN ({alice_pid}, {bob_pid}) ORDER BY pid"
    );
    start_long(&mut watch, &mut alice, &alice_pid).await;
    start_long(&mut watch, &mut bob, &bob_pid).await;
    let rows = ok(&mut root, &per_row).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|row| row[1].as_deref() == Some("true")),
        "{rows:?}"
    );
    ends_cancelled(&mut alice).await;
    ends_cancelled(&mut bob).await;

    // The same statement over a table, whose plan the connection would otherwise keep, run
    // twice: each run cancels both again.
    ok(&mut root, "CREATE TABLE targets (pid BIGINT)").await;
    ok(
        &mut root,
        &format!("INSERT INTO targets VALUES ({alice_pid}), ({bob_pid})"),
    )
    .await;
    let over_table = "SELECT nusadb_cancel_session(pid) FROM targets";
    for _ in 0..2 {
        start_long(&mut watch, &mut alice, &alice_pid).await;
        start_long(&mut watch, &mut bob, &bob_pid).await;
        assert_eq!(
            ok(&mut root, over_table).await,
            vec![vec![Some("true".to_owned())]; 2]
        );
        ends_cancelled(&mut alice).await;
        ends_cancelled(&mut bob).await;
    }

    // A prepared statement, run again, calls it again.
    ok(
        &mut root,
        "PREPARE stop(BIGINT) AS SELECT nusadb_cancel_session($1)",
    )
    .await;
    for _ in 0..2 {
        start_long(&mut watch, &mut bob, &bob_pid).await;
        assert_eq!(
            ok(&mut root, &format!("EXECUTE stop({bob_pid})")).await,
            one("true")
        );
        ends_cancelled(&mut bob).await;
    }

    // So does the extended protocol, with the pid bound as a parameter.
    start_long(&mut watch, &mut alice, &alice_pid).await;
    for message in [
        FrontendMessage::Parse {
            name: String::new(),
            sql: "SELECT nusadb_cancel_session($1)".to_owned(),
            param_types: Vec::new(),
        },
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: vec![Some(alice_pid.clone().into_bytes())],
            result_formats: Vec::new(),
        },
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
        FrontendMessage::Sync,
    ] {
        send(&mut root, message).await;
    }
    assert_eq!(collect(&mut root).await, Ok(one("true")));
    ends_cancelled(&mut alice).await;
    assert_eq!(ok(&mut alice, "SELECT 8").await, one("8"));
    assert_eq!(ok(&mut bob, "SELECT 9").await, one("9"));
}

/// Read what a terminated session's connection sends until the server closes it: the rows of a
/// statement it ran, then the error frames (code, message). Panics if a `ReadyForQuery` follows
/// the termination or the connection stays open half a minute.
async fn ends_terminated(target: &mut Client) -> Vec<(String, String)> {
    let read = async {
        let mut errors = Vec::new();
        loop {
            let Ok(Some(frame)) = target.read_frame().await else {
                return errors;
            };
            match BackendMessage::decode(&frame).unwrap() {
                BackendMessage::Error { code, message } => errors.push((code, message)),
                BackendMessage::ReadyForQuery(_) if !errors.is_empty() => {
                    panic!("the session went on after {errors:?}")
                },
                _ => {},
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), read)
        .await
        .expect("the terminated connection closes")
}

/// The one error a terminated session's client reads before its connection closes.
fn terminated() -> Vec<(String, String)> {
    vec![(
        "57P01".to_owned(),
        "terminating connection due to administrator command".to_owned(),
    )]
}

#[tokio::test]
async fn a_terminated_session_ends_with_57p01_and_its_block_rolls_back() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    let mut watch = connect(addr, "nusadb-root", "nusadb").await;
    ok(&mut root, "CREATE TABLE kept (x INT)").await;
    ok(&mut root, "GRANT INSERT, SELECT ON kept TO alice").await;

    // An idle session: told why, then closed, and no longer listed.
    let mut idle = connect(addr, "alice", "nusadb").await;
    let idle_pid = pid(&mut idle).await;
    let stop = |p: &str| format!("SELECT nusadb_terminate_session({p})");
    assert_eq!(ok(&mut root, &stop(&idle_pid)).await, one("true"));
    assert_eq!(ends_terminated(&mut idle).await, terminated());
    let listed_idle = format!("SELECT count(*) FROM nusadb_sessions WHERE pid = {idle_pid}");
    let mut gone = Vec::new();
    for _ in 0..100 {
        gone = ok(&mut watch, &listed_idle).await;
        if gone == one("0") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(gone, one("0"));

    // A session waiting inside a block: the block rolls back.
    let mut in_block = connect(addr, "alice", "nusadb").await;
    let in_block_pid = pid(&mut in_block).await;
    ok(&mut in_block, "BEGIN").await;
    ok(&mut in_block, "INSERT INTO kept VALUES (1)").await;
    assert_eq!(ok(&mut root, &stop(&in_block_pid)).await, one("true"));
    assert_eq!(ends_terminated(&mut in_block).await, terminated());
    assert_eq!(ok(&mut root, "SELECT count(*) FROM kept").await, one("0"));
    // Its row lock went with it: another session writes the same table at once.
    ok(&mut root, "INSERT INTO kept VALUES (2)").await;

    // A session running a statement inside a block: the statement stops, the block rolls back.
    let mut busy = connect(addr, "alice", "nusadb").await;
    let busy_pid = pid(&mut busy).await;
    ok(&mut busy, "BEGIN").await;
    ok(&mut busy, "INSERT INTO kept VALUES (3)").await;
    start_long(&mut watch, &mut busy, &busy_pid).await;
    assert_eq!(ok(&mut root, &stop(&busy_pid)).await, one("true"));
    assert_eq!(ends_terminated(&mut busy).await, terminated());
    assert_eq!(ok(&mut root, "SELECT x FROM kept").await, one("2"));

    // The caller's own session ends after the statement that asked it to.
    let mut own = connect(addr, "bob", "nusadb").await;
    send(
        &mut own,
        FrontendMessage::Query {
            sql: "SELECT nusadb_terminate_session(nusadb_backend_pid())".to_owned(),
        },
    )
    .await;
    assert_eq!(ends_terminated(&mut own).await, terminated());

    // Unknown and NULL pids answer as the cancel call does; the caller goes on.
    let reply = call(&mut root, &stop("999999")).await;
    assert_eq!(
        reply,
        (
            Ok(one("false")),
            vec![(
                "WARNING".to_owned(),
                "01000".to_owned(),
                "PID 999999 is not a NusaDB server process".to_owned(),
            )]
        )
    );
    assert_eq!(
        call(&mut root, &stop("NULL")).await,
        (Ok(vec![vec![None]]), Vec::new())
    );
    assert_eq!(ok(&mut root, "SELECT 1").await, one("1"));
}

#[tokio::test]
async fn a_role_terminates_only_the_sessions_it_may_cancel() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    for sql in ["CREATE ROLE carol LOGIN", "GRANT \"nusadb-root\" TO carol"] {
        ok(&mut root, sql).await;
    }
    let mut alice = connect(addr, "alice", "nusadb").await;
    let mut boss = connect(addr, "boss", "nusadb").await;
    let mut ned = connect(addr, "ned", "nusadb").await;
    let mut carol = connect(addr, "carol", "nusadb").await;
    let mut bob = connect(addr, "bob", "nusadb").await;
    let mut elsewhere = connect(addr, "alice", "other").await;
    let stop = |p: &str| format!("SELECT nusadb_terminate_session({p})");

    // Refused with 42501, and the target goes on: another role's session, a superuser's session
    // even for a member of the superuser's role, a role held without inheriting it, a session
    // of another database (not found there).
    let (bob_pid, root_pid) = (pid(&mut bob).await, pid(&mut root).await);
    let alice_pid = pid(&mut alice).await;
    let refused = [
        (
            call(&mut alice, &stop(&bob_pid)).await,
            "privileges of the session's role",
        ),
        (call(&mut alice, &stop(&root_pid)).await, "superuser"),
        (call(&mut carol, &stop(&root_pid)).await, "superuser"),
        (
            call(&mut ned, &stop(&alice_pid)).await,
            "privileges of the session's role",
        ),
    ];
    for (reply, word) in refused {
        let (code, message) = refusal(reply);
        assert_eq!(code, "42501", "{message}");
        assert!(message.contains(word), "{message}");
    }
    let elsewhere_pid = pid(&mut elsewhere).await;
    assert_eq!(ok(&mut alice, &stop(&elsewhere_pid)).await, one("false"));
    for client in [&mut bob, &mut root, &mut alice, &mut elsewhere] {
        assert_eq!(ok(client, "SELECT 1").await, one("1"));
    }

    // A role that inherits the target's role ends it.
    assert_eq!(ok(&mut boss, &stop(&alice_pid)).await, one("true"));
    assert_eq!(ends_terminated(&mut alice).await, terminated());
    assert_eq!(ok(&mut boss, "SELECT 2").await, one("2"));

    // A member that does not inherit a role ends its sessions once it switches to it.
    let mut alice = connect(addr, "alice", "nusadb").await;
    let alice_pid = pid(&mut alice).await;
    ok(&mut ned, "SET ROLE alice").await;
    assert_eq!(ok(&mut ned, &stop(&alice_pid)).await, one("true"));
    assert_eq!(ends_terminated(&mut alice).await, terminated());

    // A superuser ends any session of the server, in either database.
    assert_eq!(ok(&mut root, &stop(&elsewhere_pid)).await, one("true"));
    assert_eq!(ends_terminated(&mut elsewhere).await, terminated());
    assert_eq!(ok(&mut root, &stop(&bob_pid)).await, one("true"));
    assert_eq!(ends_terminated(&mut bob).await, terminated());
}

/// Wait until session `pid` is no longer listed to `watch`; panics after half a minute.
async fn gone(watch: &mut Client, pid: &str) {
    let listed = format!("SELECT count(*) FROM nusadb_sessions WHERE pid = {pid}");
    for _ in 0..3000 {
        if ok(watch, &listed).await == one("0") {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("session {pid} is still listed after it was told to end");
}

/// `sql` succeeds on `client` within ten seconds (a lock a terminated session held is given back
/// while its connection closes).
async fn succeeds_soon(client: &mut Client, sql: &str) {
    let mut last = Err(String::new());
    for _ in 0..1000 {
        last = run(client, sql).await;
        if last.is_ok() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{sql} still fails: {last:?}");
}

/// A table `cp` with the row `10`, which alice may read, insert into and update.
async fn copy_table(root: &mut Client) {
    for sql in [
        "CREATE TABLE cp (x INT)",
        "INSERT INTO cp VALUES (10)",
        "GRANT SELECT, INSERT, UPDATE ON cp TO alice",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_session_waiting_inside_copy_from_stdin_is_terminated() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    copy_table(&mut root).await;

    // Inside a block that holds a row lock and a row of its own, a COPY FROM STDIN whose client
    // sends one line and then nothing more.
    let mut stalled = connect(addr, "alice", "nusadb").await;
    let stalled_pid = pid(&mut stalled).await;
    ok(&mut stalled, "BEGIN").await;
    ok(&mut stalled, "UPDATE cp SET x = 11 WHERE x = 10").await;
    ok(&mut stalled, "INSERT INTO cp VALUES (1)").await;
    send(
        &mut stalled,
        FrontendMessage::Query {
            sql: "COPY cp FROM STDIN".to_owned(),
        },
    )
    .await;
    stalled.flush_now().await.unwrap();
    loop {
        let frame = stalled.read_frame().await.unwrap().unwrap();
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::CopyInResponse { .. } => break,
            BackendMessage::Error { code, message } => panic!("COPY refused: {code} {message}"),
            _ => {},
        }
    }
    send(
        &mut stalled,
        FrontendMessage::CopyData {
            data: b"2\n".to_vec(),
        },
    )
    .await;
    stalled.flush_now().await.unwrap();

    assert_eq!(
        ok(
            &mut root,
            &format!("SELECT nusadb_terminate_session({stalled_pid})")
        )
        .await,
        one("true")
    );
    assert_eq!(ends_terminated(&mut stalled).await, terminated());
    gone(&mut root, &stalled_pid).await;
    // The block rolled back: neither its row, nor the line it sent, nor its update is kept.
    assert_eq!(
        ok(&mut root, "SELECT x FROM cp ORDER BY x").await,
        one("10")
    );
    // And its row lock went with it.
    ok(&mut root, "UPDATE cp SET x = 12 WHERE x = 10").await;
    assert_eq!(ok(&mut root, "SELECT x FROM cp").await, one("12"));
}

#[tokio::test]
async fn a_session_whose_client_stops_reading_is_terminated() {
    let addr = start().await;
    setup_roles(addr).await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    let mut watch = connect(addr, "nusadb-root", "nusadb").await;
    copy_table(&mut root).await;

    // Inside a block that holds a row lock, a result far larger than what the sockets buffer,
    // which the client never reads: the server blocks writing it.
    let mut deaf = connect(addr, "alice", "nusadb").await;
    let deaf_pid = pid(&mut deaf).await;
    ok(&mut deaf, "BEGIN").await;
    ok(&mut deaf, "UPDATE cp SET x = 11 WHERE x = 10").await;
    let big = "COPY (SELECT repeat('x', 1000) FROM generate_series(1, 32000)) TO STDOUT";
    send(
        &mut deaf,
        FrontendMessage::Query {
            sql: big.to_owned(),
        },
    )
    .await;
    deaf.flush_now().await.unwrap();
    // Give the server time to fill the sockets and block.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    assert_eq!(
        ok(
            &mut root,
            &format!("SELECT nusadb_terminate_session({deaf_pid})")
        )
        .await,
        one("true")
    );
    // The connection is dropped although its client never reads, and the block rolls back.
    gone(&mut watch, &deaf_pid).await;
    succeeds_soon(&mut root, "UPDATE cp SET x = 12 WHERE x = 10").await;
    assert_eq!(ok(&mut root, "SELECT x FROM cp").await, one("12"));
    drop(deaf);
}

#[tokio::test]
async fn a_session_ending_itself_gets_its_statements_result_first() {
    let addr = start().await;
    let mut own = connect(addr, "nusadb-root", "nusadb").await;
    // The statement goes on after the call and returns its rows, and the request completes; then
    // the session ends.
    send(
        &mut own,
        FrontendMessage::Query {
            sql: "WITH t AS MATERIALIZED (SELECT nusadb_terminate_session(nusadb_backend_pid()) \
                  AS ok) SELECT ok, (SELECT count(*) FROM generate_series(1, 3000000)) FROM t"
                .to_owned(),
        },
    )
    .await;
    let read = async {
        let (mut rows, mut errors) = (Vec::new(), Vec::new());
        loop {
            let Ok(Some(frame)) = own.read_frame().await else {
                return (rows, errors);
            };
            match BackendMessage::decode(&frame).unwrap() {
                BackendMessage::DataRow { values } => rows.push(
                    values
                        .into_iter()
                        .map(|v| v.map(|b| String::from_utf8(b).unwrap()))
                        .collect::<Vec<_>>(),
                ),
                BackendMessage::Error { code, message } => errors.push((code, message)),
                BackendMessage::ReadyForQuery(_) if !errors.is_empty() => {
                    panic!("the session went on after {errors:?}")
                },
                _ => {},
            }
        }
    };
    let (rows, errors) = tokio::time::timeout(std::time::Duration::from_secs(30), read)
        .await
        .expect("the session ends");
    assert_eq!(
        rows,
        vec![vec![Some("true".to_owned()), Some("3000000".to_owned())]]
    );
    assert_eq!(errors, terminated());
}

/// Send `sql` on `victim` as one simple-query request without reading the reply, wait until it
/// runs, then end the session from `root` a moment later. The victim reads `57P01` and closes.
async fn terminate_mid_request(root: &mut Client, victim: &mut Client, pid: &str, sql: &str) {
    send(
        victim,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    victim.flush_now().await.unwrap();
    let state = format!("SELECT state FROM nusadb_sessions WHERE pid = {pid}");
    for _ in 0..3000 {
        if ok(root, &state).await == one("active") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        ok(root, &format!("SELECT nusadb_terminate_session({pid})")).await,
        one("true")
    );
    let ended = ends_terminated(victim).await;
    assert_eq!(ended.last(), terminated().last(), "{ended:?}");
}

#[tokio::test]
async fn a_request_of_many_statements_terminated_mid_way_commits_nothing() {
    let addr = start().await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    ok(&mut root, "CREATE TABLE b (x INT)").await;

    // An implicit transaction of many statements in one request.
    let mut victim = connect(addr, "nusadb-root", "nusadb").await;
    let victim_pid = pid(&mut victim).await;
    let batch = (0..20_000)
        .map(|i| format!("INSERT INTO b VALUES ({i})"))
        .collect::<Vec<_>>()
        .join("; ");
    terminate_mid_request(&mut root, &mut victim, &victim_pid, &batch).await;
    gone(&mut root, &victim_pid).await;
    assert_eq!(ok(&mut root, "SELECT count(*) FROM b").await, one("0"));

    // A transaction block opened and committed by the same request.
    let mut block = connect(addr, "nusadb-root", "nusadb").await;
    let block_pid = pid(&mut block).await;
    let sql = format!("BEGIN; {batch}; COMMIT");
    terminate_mid_request(&mut root, &mut block, &block_pid, &sql).await;
    gone(&mut root, &block_pid).await;
    assert_eq!(ok(&mut root, "SELECT count(*) FROM b").await, one("0"));
}

#[tokio::test]
async fn a_session_ending_itself_runs_no_later_statement_of_its_request() {
    let addr = start().await;
    let mut root = connect(addr, "nusadb-root", "nusadb").await;
    ok(&mut root, "CREATE TABLE b (x INT)").await;
    let mut own = connect(addr, "nusadb-root", "nusadb").await;
    send(
        &mut own,
        FrontendMessage::Query {
            sql: "SELECT nusadb_terminate_session(nusadb_backend_pid()); \
                  INSERT INTO b VALUES (1); INSERT INTO b VALUES (2)"
                .to_owned(),
        },
    )
    .await;
    // The call's own statement returns its row; the session ends before the next statement.
    let read = async {
        let (mut rows, mut errors) = (Vec::new(), Vec::new());
        loop {
            let Ok(Some(frame)) = own.read_frame().await else {
                return (rows, errors);
            };
            match BackendMessage::decode(&frame).unwrap() {
                BackendMessage::DataRow { values } => rows.push(
                    values
                        .into_iter()
                        .map(|v| v.map(|b| String::from_utf8(b).unwrap()))
                        .collect::<Vec<_>>(),
                ),
                BackendMessage::Error { code, message } => errors.push((code, message)),
                BackendMessage::ReadyForQuery(_) if !errors.is_empty() => {
                    panic!("the session went on after {errors:?}")
                },
                _ => {},
            }
        }
    };
    let (rows, errors) = tokio::time::timeout(std::time::Duration::from_secs(30), read)
        .await
        .expect("the session ends");
    assert_eq!(rows, one("true"));
    assert_eq!(errors, terminated());
    assert_eq!(ok(&mut root, "SELECT count(*) FROM b").await, one("0"));
}
