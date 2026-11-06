//! `COPY` over a connection runs under the connection's session: its time zone, its other settings,
//! the block's start time and the role it acts as, for the plan and for the run alike. A table form
//! finds its table the way any statement of the session would. COPY runs on a blocking worker that
//! other connections use too.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, Connection, FrontendMessage, handle_client};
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
async fn open(engine: &Arc<dyn StorageEngine>, user: &str) -> Conn {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_client(server, Arc::clone(engine)));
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
    conn
}

/// Run `sql` and return what it sent back: the fields of its rows or its `COPY` payload, one line
/// per row, or the SQLSTATE of its error.
async fn run(conn: &mut Conn, sql: &str) -> Result<String, String> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut out = String::new();
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::DataRow { values } => {
                let fields: Vec<String> = values
                    .into_iter()
                    .map(|v| String::from_utf8(v.unwrap_or_default()).unwrap())
                    .collect();
                out.push_str(&fields.join("\t"));
                out.push('\n');
            },
            BackendMessage::CopyData { data } => {
                out.push_str(&String::from_utf8(data).unwrap());
            },
            BackendMessage::Error { code, .. } => refused = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.map_or(Ok(out), Err)
}

/// Run a `COPY ... FROM STDIN`, sending `data`, and return its command tag or the SQLSTATE of its
/// error.
async fn copy_in(conn: &mut Conn, sql: &str, data: &str) -> Result<String, String> {
    send(
        conn,
        FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut tag = String::new();
    let mut refused = None;
    loop {
        match next(conn).await {
            BackendMessage::CopyInResponse { .. } => {
                let data = data.as_bytes().to_vec();
                send(conn, FrontendMessage::CopyData { data }).await;
                send(conn, FrontendMessage::CopyDone).await;
            },
            BackendMessage::CommandComplete { tag: done } => tag = done,
            BackendMessage::Error { code, .. } => refused = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.map_or(Ok(tag), Err)
}

/// Run `sql` and expect it to succeed.
async fn ok(conn: &mut Conn, sql: &str) -> String {
    run(conn, sql)
        .await
        .unwrap_or_else(|code| panic!("`{sql}` failed with {code}"))
}

/// An engine with `ts_t` holding one instant, and a connection in zone `+07`.
async fn zone_fixture() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut conn = open(&engine, "nusadb-root").await;
    ok(&mut conn, "CREATE TABLE ts_t (at TIMESTAMPTZ)").await;
    ok(
        &mut conn,
        "INSERT INTO ts_t VALUES ('2026-01-01 00:00:00+00')",
    )
    .await;
    ok(&mut conn, "SET TIME ZONE '+07'").await;
    (engine, conn)
}

#[tokio::test]
async fn copy_query_renders_values_in_the_session_zone() {
    let (_engine, mut conn) = zone_fixture().await;
    let selected = ok(&mut conn, "SELECT at FROM ts_t").await;
    assert!(selected.contains("07:00:00+07"), "{selected}");
    assert_eq!(
        ok(&mut conn, "COPY (SELECT at FROM ts_t) TO STDOUT").await,
        selected
    );
    assert_eq!(ok(&mut conn, "COPY ts_t TO STDOUT").await, selected);
}

/// The table form runs no query of its own, so the only thing that gives it the session's zone is
/// the pin of the COPY itself. No statement before it reads the zone, and the two connections show
/// that one session's rendering does not stand in for another's.
#[tokio::test]
async fn copy_table_renders_values_in_the_session_zone() {
    let (engine, mut conn) = zone_fixture().await;
    let mut other = open(&engine, "nusadb-root").await;
    ok(&mut other, "SET TIME ZONE '-03'").await;
    for _ in 0..2 {
        assert_eq!(
            ok(&mut conn, "COPY ts_t TO STDOUT").await,
            "2026-01-01 07:00:00+07\n"
        );
        assert_eq!(
            ok(&mut other, "COPY ts_t TO STDOUT").await,
            "2025-12-31 21:00:00-03\n"
        );
    }
    assert_eq!(
        ok(&mut conn, "COPY ts_t (at) TO STDOUT WITH (FORMAT csv)").await,
        "2026-01-01 07:00:00+07\n"
    );
}

#[tokio::test]
async fn copy_query_evaluates_in_the_session_zone() {
    let (_engine, mut conn) = zone_fixture().await;
    let matched = "(SELECT at::timestamp FROM ts_t WHERE at::timestamp = '2026-01-01 07:00:00')";
    assert_eq!(
        ok(&mut conn, &format!("COPY {matched} TO STDOUT")).await,
        "2026-01-01 07:00:00\n"
    );
}

#[tokio::test]
async fn copy_query_reports_the_session_zone() {
    let (_engine, mut conn) = zone_fixture().await;
    let shown = ok(&mut conn, "SELECT current_setting('timezone')").await;
    assert_eq!(
        ok(
            &mut conn,
            "COPY (SELECT current_setting('timezone')) TO STDOUT"
        )
        .await,
        shown
    );
    assert_eq!(shown, "<+07>-07\n");
}

/// A zone at offset zero is still the zone the session spelled.
#[tokio::test]
async fn copy_query_keeps_the_zone_as_the_session_spelled_it() {
    let (_engine, mut conn) = zone_fixture().await;
    ok(&mut conn, "SET TIME ZONE 'Etc/GMT'").await;
    let selected = ok(
        &mut conn,
        "SELECT at, current_setting('timezone') FROM ts_t",
    )
    .await;
    assert!(selected.ends_with("Etc/GMT\n"), "{selected}");
    assert_eq!(
        ok(
            &mut conn,
            "COPY (SELECT at, current_setting('timezone') FROM ts_t) TO STDOUT"
        )
        .await,
        selected
    );
}

/// The block's start time reaches the query, as for any statement of the block.
#[tokio::test]
async fn copy_query_in_a_block_sees_the_start_of_the_block() {
    let (_engine, mut conn) = zone_fixture().await;
    ok(&mut conn, "BEGIN").await;
    let started = ok(&mut conn, "SELECT now()").await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    assert_eq!(
        ok(&mut conn, "COPY (SELECT now()) TO STDOUT").await,
        started
    );
    assert_eq!(ok(&mut conn, "SELECT now()").await, started);
    ok(&mut conn, "ROLLBACK").await;
}

#[tokio::test]
async fn copy_query_reads_the_session_settings() {
    let (_engine, mut conn) = zone_fixture().await;
    ok(&mut conn, "SET my.tag = 'blue'").await;
    assert_eq!(
        ok(
            &mut conn,
            "COPY (SELECT current_setting('my.tag')) TO STDOUT"
        )
        .await,
        "blue\n"
    );
    ok(
        &mut conn,
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    )
    .await;
    let shown = ok(&mut conn, "SELECT current_setting('transaction_isolation')").await;
    assert_eq!(
        ok(
            &mut conn,
            "COPY (SELECT current_setting('transaction_isolation')) TO STDOUT"
        )
        .await,
        shown
    );
}

#[tokio::test]
async fn copy_query_resolves_names_like_the_session() {
    let (_engine, mut conn) = zone_fixture().await;
    ok(&mut conn, "CREATE SCHEMA app").await;
    ok(&mut conn, "CREATE TABLE app.only_here (id INT)").await;
    ok(&mut conn, "INSERT INTO app.only_here VALUES (4)").await;
    ok(&mut conn, "SET search_path = app").await;
    let query = "SELECT id, current_schema() FROM only_here";
    let selected = ok(&mut conn, query).await;
    assert_eq!(selected, "4\tapp\n");
    assert_eq!(
        ok(&mut conn, &format!("COPY ({query}) TO STDOUT")).await,
        selected
    );
    // A temporary table shadows through the session, on whichever worker the COPY lands.
    ok(&mut conn, "CREATE TEMP TABLE scratch (id INT)").await;
    ok(&mut conn, "INSERT INTO scratch VALUES (5)").await;
    assert_eq!(
        ok(&mut conn, "COPY (SELECT id FROM scratch) TO STDOUT").await,
        "5\n"
    );
}

/// A role the session switched to is the user the query runs as.
#[tokio::test]
async fn copy_query_runs_as_the_role_the_session_acts_as() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, "nusadb-root").await;
    ok(&mut root, "CREATE ROLE alice LOGIN").await;
    ok(&mut root, "SET TIME ZONE '+07'").await;
    ok(&mut root, "SET ROLE alice").await;
    assert_eq!(
        ok(
            &mut root,
            "COPY (SELECT current_user, current_setting('timezone')) TO STDOUT"
        )
        .await,
        "alice\t<+07>-07\n"
    );
    ok(&mut root, "RESET ROLE").await;
    assert_eq!(
        ok(&mut root, "COPY (SELECT current_user) TO STDOUT").await,
        "nusadb-root\n"
    );
}

/// Connections taking turns on the blocking workers each keep their own user and their own zone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_copies_keep_their_own_user_and_zone() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, "nusadb-root").await;
    ok(&mut root, "CREATE ROLE alice LOGIN").await;
    ok(&mut root, "CREATE ROLE bob LOGIN").await;
    let copy = "COPY (SELECT current_user, current_setting('timezone')) TO STDOUT";
    let mut tasks = Vec::new();
    for (user, zone, shown) in [("alice", "+07", "<+07>-07"), ("bob", "-03", "<-03>+03")] {
        let engine = Arc::clone(&engine);
        tasks.push(tokio::spawn(async move {
            let mut conn = open(&engine, user).await;
            ok(&mut conn, &format!("SET TIME ZONE '{zone}'")).await;
            let expected = format!("{user}\t{shown}\n");
            for _ in 0..200 {
                assert_eq!(ok(&mut conn, copy).await, expected);
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
}

/// Two tables `t`, in `a` and in `public`, and a role that reads only `public.t`.
async fn path_fixture() -> (Arc<dyn StorageEngine>, Conn) {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, "nusadb-root").await;
    for sql in [
        "CREATE SCHEMA a",
        "CREATE TABLE public.t (v TEXT)",
        "CREATE TABLE a.t (v TEXT)",
        "INSERT INTO public.t VALUES ('public')",
        "INSERT INTO a.t VALUES ('a')",
        "CREATE ROLE clerk LOGIN",
        "GRANT SELECT, INSERT ON public.t TO clerk",
    ] {
        ok(&mut root, sql).await;
    }
    (engine, root)
}

#[tokio::test]
async fn copy_table_follows_the_search_path() {
    let (_engine, mut conn) = path_fixture().await;
    assert_eq!(ok(&mut conn, "COPY t TO STDOUT").await, "public\n");
    ok(&mut conn, "SET search_path = a, public").await;
    assert_eq!(ok(&mut conn, "COPY t TO STDOUT").await, "a\n");
    copy_in(&mut conn, "COPY t FROM STDIN", "loaded\n")
        .await
        .unwrap();
    assert_eq!(
        ok(&mut conn, "SELECT v FROM a.t ORDER BY v").await,
        "a\nloaded\n"
    );
    assert_eq!(ok(&mut conn, "SELECT v FROM public.t").await, "public\n");
    assert_eq!(ok(&mut conn, "COPY public.t TO STDOUT").await, "public\n");
    ok(&mut conn, "SET search_path = public, a").await;
    assert_eq!(ok(&mut conn, "COPY t TO STDOUT").await, "public\n");
    // A table only the later schema has.
    ok(&mut conn, "CREATE TABLE a.only_a (v TEXT)").await;
    ok(&mut conn, "SET search_path = a").await;
    assert_eq!(ok(&mut conn, "COPY only_a TO STDOUT").await, "");
    ok(&mut conn, "SET search_path = public").await;
    assert_eq!(
        run(&mut conn, "COPY only_a TO STDOUT").await.unwrap_err(),
        "42P01"
    );
}

#[tokio::test]
async fn copy_table_is_checked_against_the_table_the_path_reaches() {
    let (engine, _root) = path_fixture().await;
    let mut clerk = open(&engine, "clerk").await;
    assert_eq!(ok(&mut clerk, "COPY t TO STDOUT").await, "public\n");
    ok(&mut clerk, "SET search_path = a, public").await;
    assert_eq!(
        run(&mut clerk, "COPY t TO STDOUT").await.unwrap_err(),
        "42501"
    );
    assert_eq!(
        copy_in(&mut clerk, "COPY t FROM STDIN", "x\n")
            .await
            .unwrap_err(),
        "42501"
    );
    assert_eq!(
        ok(&mut clerk, "COPY public.t TO STDOUT").await,
        "public\n",
        "a qualified name is not walked"
    );
}

#[tokio::test]
async fn copy_table_a_role_owns_does_not_open_the_same_name_elsewhere() {
    let (engine, mut root) = path_fixture().await;
    ok(&mut root, "CREATE SCHEMA mine").await;
    ok(&mut root, "GRANT CREATE ON SCHEMA mine TO clerk").await;
    let mut clerk = open(&engine, "clerk").await;
    ok(&mut clerk, "CREATE TABLE mine.t (v TEXT)").await;
    ok(&mut clerk, "INSERT INTO mine.t VALUES ('mine')").await;
    ok(&mut clerk, "SET search_path = mine, a").await;
    assert_eq!(ok(&mut clerk, "COPY t TO STDOUT").await, "mine\n");
    ok(&mut clerk, "SET search_path = a, mine").await;
    assert_eq!(
        run(&mut clerk, "COPY t TO STDOUT").await.unwrap_err(),
        "42501"
    );
}

#[tokio::test]
async fn copy_table_sees_a_temporary_table_first() {
    let (_engine, mut conn) = path_fixture().await;
    ok(&mut conn, "CREATE TEMP TABLE t (v TEXT)").await;
    ok(&mut conn, "INSERT INTO t VALUES ('temp')").await;
    assert_eq!(ok(&mut conn, "COPY t TO STDOUT").await, "temp\n");
    copy_in(&mut conn, "COPY t FROM STDIN", "loaded\n")
        .await
        .unwrap();
    assert_eq!(
        ok(&mut conn, "SELECT v FROM t ORDER BY v").await,
        "loaded\ntemp\n"
    );
    assert_eq!(ok(&mut conn, "SELECT v FROM public.t").await, "public\n");
    assert_eq!(ok(&mut conn, "COPY public.t TO STDOUT").await, "public\n");
}

#[tokio::test]
async fn copy_table_sees_a_table_of_its_own_block() {
    let (_engine, mut conn) = path_fixture().await;
    ok(&mut conn, "SET search_path = a, public").await;
    ok(&mut conn, "BEGIN").await;
    ok(&mut conn, "CREATE TABLE a.fresh (v TEXT)").await;
    copy_in(&mut conn, "COPY fresh FROM STDIN", "x\n")
        .await
        .unwrap();
    assert_eq!(ok(&mut conn, "COPY fresh TO STDOUT").await, "x\n");
    ok(&mut conn, "ROLLBACK").await;
}

/// `d`'s defaults report the session a row was written under.
async fn session_defaults(conn: &mut Conn) {
    ok(
        conn,
        "CREATE TABLE d (\
           id INT, \
           who TEXT DEFAULT current_user, \
           app TEXT DEFAULT current_setting('app.mark'), \
           sch TEXT DEFAULT current_schema, \
           at TIMESTAMPTZ DEFAULT now())",
    )
    .await;
    ok(conn, "CREATE ROLE clerk LOGIN").await;
    ok(conn, "GRANT SELECT, INSERT ON d TO clerk").await;
    ok(conn, "CREATE SCHEMA a").await;
}

#[tokio::test]
async fn copy_from_evaluates_defaults_as_the_session() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, "nusadb-root").await;
    session_defaults(&mut root).await;
    let mut clerk = open(&engine, "clerk").await;
    ok(&mut clerk, "SET app.mark = 'loaded'").await;
    ok(&mut clerk, "SET search_path = a, public").await;
    ok(&mut clerk, "SET TIME ZONE '+07'").await;
    copy_in(&mut clerk, "COPY d (id) FROM STDIN", "1\n")
        .await
        .unwrap();
    assert_eq!(
        ok(&mut root, "SELECT who, app, sch FROM d").await,
        "clerk\tloaded\ta\n"
    );
    // The same defaults, written by an INSERT of the same session, agree.
    ok(&mut clerk, "INSERT INTO d (id) VALUES (2)").await;
    assert_eq!(
        ok(&mut root, "SELECT DISTINCT who, app, sch FROM d").await,
        "clerk\tloaded\ta\n"
    );
}

#[tokio::test]
async fn copy_from_runs_as_the_role_the_session_acts_as() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, "nusadb-root").await;
    session_defaults(&mut root).await;
    ok(&mut root, "SET app.mark = 'x'").await;
    ok(&mut root, "SET ROLE clerk").await;
    copy_in(&mut root, "COPY d (id) FROM STDIN", "1\n")
        .await
        .unwrap();
    ok(&mut root, "RESET ROLE").await;
    assert_eq!(ok(&mut root, "SELECT who FROM d").await, "clerk\n");
}

#[tokio::test]
async fn copy_from_fires_triggers_as_the_session() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, "nusadb-root").await;
    for sql in [
        "CREATE TABLE t (id INT, who TEXT)",
        "CREATE FUNCTION stamp() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN NEW.who := current_user; RETURN NEW; END $$",
        "CREATE TRIGGER tg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION stamp()",
        "CREATE ROLE clerk LOGIN",
        "GRANT SELECT, INSERT ON t TO clerk",
    ] {
        ok(&mut root, sql).await;
    }
    let mut clerk = open(&engine, "clerk").await;
    copy_in(&mut clerk, "COPY t (id) FROM STDIN", "1\n")
        .await
        .unwrap();
    assert_eq!(ok(&mut root, "SELECT who FROM t").await, "clerk\n");
}

#[tokio::test]
async fn copy_from_stays_refused_under_row_level_security() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, "nusadb-root").await;
    for sql in [
        "CREATE TABLE r (id INT, who TEXT DEFAULT current_user)",
        "ALTER TABLE r ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY mine ON r FOR ALL USING (who = current_user) \
         WITH CHECK (who = current_user)",
        "CREATE ROLE clerk LOGIN",
        "GRANT SELECT, INSERT ON r TO clerk",
    ] {
        ok(&mut root, sql).await;
    }
    let mut clerk = open(&engine, "clerk").await;
    assert_eq!(
        copy_in(&mut clerk, "COPY r (id) FROM STDIN", "1\n")
            .await
            .unwrap_err(),
        "42501"
    );
    assert_eq!(ok(&mut root, "SELECT count(*) FROM r").await, "0\n");
}

#[tokio::test]
async fn copy_from_in_a_block_sees_the_start_of_the_block() {
    let (_engine, mut conn) = path_fixture().await;
    ok(
        &mut conn,
        "CREATE TABLE stamped (id INT, at TIMESTAMPTZ DEFAULT now())",
    )
    .await;
    ok(&mut conn, "BEGIN").await;
    let started = ok(&mut conn, "SELECT now()").await;
    copy_in(&mut conn, "COPY stamped (id) FROM STDIN", "1\n")
        .await
        .unwrap();
    assert_eq!(ok(&mut conn, "SELECT at FROM stamped").await, started);
    ok(&mut conn, "ROLLBACK").await;
}
