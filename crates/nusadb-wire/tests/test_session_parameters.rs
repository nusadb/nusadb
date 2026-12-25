//! Session parameters over the wire: `current_setting`, `set_config` and the parameters that
//! tools set when they connect.

#![allow(
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic/indexing over linear protocol scripts"
)]

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use nusadb_wire::{BackendMessage, Connection, FrontendMessage, TxnStatus, handle_client};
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

#[tokio::test]
async fn current_setting_of_an_unknown_parameter_is_an_error_unless_missing_is_ok() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb").await;
    assert_eq!(
        q(&mut c, "SELECT current_setting('app.never_set')").await,
        ["T", "E:42704", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT current_setting('no_such_parameter')").await,
        ["T", "E:42704", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT current_setting('app.never_set', true)").await,
        ["T", "D:NULL", "C:SELECT 1", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT current_setting('timezone', false)").await,
        ["T", "D:UTC", "C:SELECT 1", "Z:I"]
    );
    // A built-in parameter reads as SHOW reports it.
    assert_eq!(
        q(&mut c, "SELECT current_setting('lock_timeout')").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn set_config_sets_for_the_session_or_the_transaction() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb").await;
    // Seen by the rest of the statement, and by later statements.
    assert_eq!(
        q(
            &mut c,
            "SELECT set_config('app.tenant', '42', false), current_setting('app.tenant')"
        )
        .await,
        ["T", "D:42,42", "C:SELECT 1", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT current_setting('app.tenant')").await,
        ["T", "D:42", "C:SELECT 1", "Z:I"]
    );
    // `is_local` lasts to the end of the transaction.
    q(&mut c, "BEGIN").await;
    q(&mut c, "SELECT set_config('app.tenant', '7', true)").await;
    assert_eq!(
        q(&mut c, "SHOW app.tenant").await,
        ["T", "D:7", "C:SHOW", "Z:T"]
    );
    q(&mut c, "COMMIT").await;
    assert_eq!(
        q(&mut c, "SHOW app.tenant").await,
        ["T", "D:42", "C:SHOW", "Z:I"]
    );
    // A rolled back transaction takes a session-wide change back too.
    q(&mut c, "BEGIN").await;
    q(&mut c, "SELECT set_config('app.tenant', '9', false)").await;
    q(&mut c, "ROLLBACK").await;
    assert_eq!(
        q(&mut c, "SHOW app.tenant").await,
        ["T", "D:42", "C:SHOW", "Z:I"]
    );
    // A statement that fails keeps nothing it set.
    assert_eq!(
        q(&mut c, "SELECT set_config('app.tenant', '1', false), 1 / 0").await,
        ["T", "E:22012", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SHOW app.tenant").await,
        ["T", "D:42", "C:SHOW", "Z:I"]
    );
    // A built-in parameter takes what SET takes, in the form SHOW reports.
    assert_eq!(
        q(&mut c, "SELECT set_config('timezone', '+07', false)").await,
        ["T", "D:<+07>-07", "C:SELECT 1", "Z:I"]
    );
    assert_eq!(
        q(
            &mut c,
            "SELECT set_config('statement_timeout', 'abc', false)"
        )
        .await,
        ["T", "E:22023", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SELECT set_config('nosuch', '1', false)").await,
        ["T", "E:42704", "Z:I"]
    );
}

#[tokio::test]
async fn set_config_cannot_switch_the_role() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb").await;
    q(&mut c, "CREATE ROLE lowly").await;
    q(&mut c, "CREATE TABLE secret (v INT)").await;
    let (mut l, _hl) = open(&engine, "lowly").await;
    assert_eq!(
        q(
            &mut l,
            "SELECT set_config('nusadb.assumed_role', 'nusadb', false)"
        )
        .await,
        ["T", "E:55P02", "Z:I"]
    );
    assert_eq!(
        q(
            &mut l,
            "SELECT set_config('NUSADB.ASSUMED_ROLE', 'nusadb', true)"
        )
        .await,
        ["T", "E:55P02", "Z:I"]
    );
    assert_eq!(q(&mut l, "SELECT v FROM secret").await, ["E:42501", "Z:I"]);
}

#[tokio::test]
async fn set_config_cannot_write_the_connections_reserved_settings() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb").await;
    q(&mut c, "CREATE ROLE lowly").await;
    let (mut l, _hl) = open(&engine, "lowly").await;
    // The connection's own settings carry a NUL first character, which no parameter name has; a
    // statement cannot write them, so the session user and database stay the connection's.
    for key in [
        nusadb_sql::CONNECTION_SESSION_USER_SETTING,
        nusadb_sql::CONNECTION_DATABASE_SETTING,
    ] {
        let name = key.trim_start_matches('\0');
        for local in ["false", "true"] {
            let sql = format!("SELECT set_config(U&'\\0000{name}', 'nusadb', {local})");
            assert_eq!(q(&mut l, &sql).await, ["T", "E:55P02", "Z:I"], "{sql}");
        }
    }
    assert_eq!(
        q(&mut l, "SELECT session_user, current_user").await,
        ["T", "D:lowly,lowly", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn set_config_leaves_the_transaction_characteristics_to_set_transaction() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb").await;
    for (name, value) in [
        ("transaction_isolation", "serializable"),
        ("TRANSACTION_ISOLATION", "serializable"),
        ("transaction_read_only", "on"),
    ] {
        let sql = format!("SELECT set_config('{name}', '{value}', false)");
        assert_eq!(q(&mut c, &sql).await, ["T", "E:0A000", "Z:I"], "{sql}");
    }
    assert_eq!(
        q(&mut c, "SHOW transaction_isolation").await,
        ["T", "D:read committed", "C:SHOW", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SHOW transaction_read_only").await,
        ["T", "D:off", "C:SHOW", "Z:I"]
    );
}

#[tokio::test]
async fn an_applications_parameter_stays_defined_once_set() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb").await;
    q(&mut c, "BEGIN").await;
    q(&mut c, "SET LOCAL app.ws = '5'").await;
    q(&mut c, "COMMIT").await;
    assert_eq!(
        q(&mut c, "SELECT current_setting('app.ws')").await,
        ["T", "D:", "C:SELECT 1", "Z:I"]
    );
    q(&mut c, "SET app.other = 'x'").await;
    q(&mut c, "RESET app.other").await;
    assert_eq!(
        q(&mut c, "SELECT current_setting('app.other')").await,
        ["T", "D:", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn connection_parameters_are_accepted_and_shown() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb").await;
    for (name, default) in [
        ("lock_timeout", "0"),
        ("idle_in_transaction_session_timeout", "0"),
        ("extra_float_digits", "1"),
    ] {
        assert_eq!(
            q(&mut c, &format!("SHOW {name}")).await,
            [
                "T".to_owned(),
                format!("D:{default}"),
                "C:SHOW".to_owned(),
                "Z:I".to_owned()
            ],
            "{name}"
        );
    }
    assert_eq!(q(&mut c, "SET lock_timeout = '5s'").await, ["C:SET", "Z:I"]);
    assert_eq!(
        q(&mut c, "SHOW lock_timeout").await,
        ["T", "D:5s", "C:SHOW", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SET lock_timeout = 'soon'").await,
        ["E:22023", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SET extra_float_digits = 3").await,
        ["C:SET", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SET extra_float_digits = 0").await,
        ["E:0A000", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SET extra_float_digits = -16").await,
        ["E:22023", "Z:I"]
    );
    // Parameters whose behaviour is fixed: shown, set to their one value in any spelling, and
    // refused for another value the reference knows (0A000) or a word that is no value (22023).
    for (sql, reply) in [
        ("SHOW IntervalStyle", "D:nusadb"),
        ("SHOW max_identifier_length", "D:63"),
        ("SHOW bytea_output", "D:hex"),
        ("SHOW DateStyle", "D:ISO, MDY"),
        ("SHOW client_encoding", "D:UTF8"),
        ("SHOW standard_conforming_strings", "D:on"),
    ] {
        assert_eq!(q(&mut c, sql).await, ["T", reply, "C:SHOW", "Z:I"], "{sql}");
    }
    for (sql, code) in [
        ("SET IntervalStyle = 'NUSADB'", "C:SET"),
        ("SET IntervalStyle = sql_standard", "E:0A000"),
        ("SET IntervalStyle = iso_8601", "E:0A000"),
        ("SET IntervalStyle = 'nope'", "E:22023"),
        ("SET bytea_output = escape", "E:0A000"),
        ("SET max_identifier_length = 100", "E:55P02"),
        ("SET DateStyle = 'iso'", "C:SET"),
        ("SET DateStyle = 'German'", "E:0A000"),
        ("SET DateStyle = 'ISO, DMY'", "E:0A000"),
        ("SET DateStyle = 'nope'", "E:22023"),
        ("SET client_encoding = 'utf-8'", "C:SET"),
        ("SET client_encoding = 'LATIN1'", "E:0A000"),
        ("SET client_encoding = 'nope'", "E:22023"),
        ("SET standard_conforming_strings = off", "E:0A000"),
        ("SET standard_conforming_strings = 'maybe'", "E:22023"),
    ] {
        assert_eq!(q(&mut c, sql).await, [code, "Z:I"], "{sql}");
    }
    assert_eq!(
        q(&mut c, "SHOW DateStyle").await,
        ["T", "D:ISO, MDY", "C:SHOW", "Z:I"]
    );
    assert_eq!(
        q(&mut c, "SHOW client_encoding").await,
        ["T", "D:UTF8", "C:SHOW", "Z:I"]
    );
    // nusadb_settings lists every built-in parameter, to any role.
    assert_eq!(
        q(
            &mut c,
            "SELECT setting FROM nusadb_settings WHERE name IN ('IntervalStyle', \
             'max_identifier_length') ORDER BY name"
        )
        .await,
        ["T", "D:nusadb", "D:63", "C:SELECT 2", "Z:I"]
    );
    // Its description shows the text form an interval really has.
    assert_eq!(
        q(
            &mut c,
            "SELECT INTERVAL '1 year 2 months 3 days 4 hours 5 minutes 6 seconds', \
             position('as in 1 year 2 mons 3 days 04:05:06' IN description) > 0 \
             FROM nusadb_settings WHERE name = 'IntervalStyle'"
        )
        .await,
        [
            "T",
            "D:1 year 2 mons 3 days 04:05:06,true",
            "C:SELECT 1",
            "Z:I"
        ]
    );
    assert_eq!(
        q(&mut c, "SHOW no_such_parameter").await,
        ["E:42704", "Z:I"]
    );
}

#[tokio::test]
async fn settings_list_only_the_sessions_parameters() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    assert_eq!(
        q(&mut c, "CREATE ROLE helper").await,
        ["C:CREATE ROLE", "Z:I"]
    );
    q(&mut c, "SET app.tag = 'x'").await;
    assert_eq!(q(&mut c, "SET ROLE helper").await, ["C:SET", "Z:I"]);
    // The role a session switched to is kept by the server, not a parameter: neither SHOW ALL nor
    // nusadb_settings lists it, while an application parameter the session set is listed.
    let all = q(&mut c, "SHOW ALL").await;
    assert!(
        all.iter().any(|row| row.starts_with("D:app.tag,x")),
        "{all:?}"
    );
    assert!(
        !all.iter()
            .any(|row| row.to_ascii_lowercase().contains("assumed_role")),
        "{all:?}"
    );
    q(&mut c, "RESET ROLE").await;
    q(&mut c, "SET ROLE helper").await;
    assert_eq!(
        q(
            &mut c,
            "SELECT name FROM nusadb_settings WHERE name LIKE 'nusadb.%' OR name = 'app.tag'"
        )
        .await,
        ["T", "D:app.tag", "C:SELECT 1", "Z:I"]
    );
    q(&mut c, "RESET ROLE").await;
}

#[tokio::test]
async fn max_identifier_length_says_which_names_are_shortened() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, _h) = open(&engine, "nusadb-root").await;
    let table = format!("t60_{}", "x".repeat(56));
    assert_eq!(table.len(), 60);
    q(
        &mut c,
        &format!("CREATE TABLE {table} (id INT PRIMARY KEY)"),
    )
    .await;
    // The engine makes up a 65-byte name for the key, past the 63 the parameter reports, while the
    // name CREATE INDEX makes up stays within it.
    assert_eq!(
        q(
            &mut c,
            &format!("SELECT length(name) FROM nusadb_indexes WHERE \"table\" = '{table}'")
        )
        .await,
        ["T", "D:65", "C:SELECT 1", "Z:I"]
    );
    q(&mut c, &format!("CREATE INDEX ON {table} (id)")).await;
    assert_eq!(
        q(
            &mut c,
            &format!(
                "SELECT max(length(name)) FROM nusadb_indexes WHERE \"table\" = '{table}' \
                 AND name LIKE '%idx'"
            )
        )
        .await,
        ["T", "D:63", "C:SELECT 1", "Z:I"]
    );
    assert_eq!(
        q(
            &mut c,
            "SELECT setting, description LIKE '%CREATE INDEX%not shortened%' FROM \
             nusadb_settings WHERE name = 'max_identifier_length'"
        )
        .await,
        ["T", "D:63,true", "C:SELECT 1", "Z:I"]
    );
}

#[tokio::test]
async fn a_session_idle_in_a_transaction_too_long_is_ended() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let (mut c, h) = open(&engine, "nusadb").await;
    q(&mut c, "CREATE TABLE t (v INT)").await;
    q(&mut c, "SET idle_in_transaction_session_timeout = 100").await;
    // Outside a block the session may wait as long as it likes.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert_eq!(q(&mut c, "BEGIN").await, ["C:BEGIN", "Z:T"]);
    q(&mut c, "INSERT INTO t VALUES (1)").await;
    // A deadline well past the timeout, so a timer that never fires fails the test instead of
    // leaving it waiting.
    let deadline = std::time::Duration::from_secs(10);
    let ended = tokio::time::timeout(deadline, next(&mut c))
        .await
        .expect("the idle session is ended within the deadline");
    assert_eq!(render(&ended), "E:25P03");
    assert!(
        tokio::time::timeout(deadline, c.read_frame())
            .await
            .expect("the connection closes within the deadline")
            .unwrap()
            .is_none(),
        "the connection is closed"
    );
    tokio::time::timeout(deadline, h)
        .await
        .expect("the connection task ends within the deadline")
        .unwrap()
        .unwrap();
    // Its block was rolled back.
    let (mut d, _hd) = open(&engine, "nusadb").await;
    assert_eq!(
        q(&mut d, "SELECT count(*) FROM t").await,
        ["T", "D:0", "C:SELECT 1", "Z:I"]
    );
}
