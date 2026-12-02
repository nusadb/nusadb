//! A quoted literal assigned to a column takes the column's type wherever a statement assigns one:
//! `INSERT ... VALUES`, `UPDATE ... SET` with or without `FROM`, `ON CONFLICT DO UPDATE SET`, a
//! `MERGE` arm's `UPDATE SET` and `INSERT VALUES`, and a write to a view through its `INSTEAD OF`
//! trigger. A literal that does not read as the type is refused as the value it is (`22P02`,
//! `22003`), when the statement is analyzed, when `PREPARE` prepares it and, over the extended
//! protocol, when it runs; an expression typed as text stays a type mismatch (`42804`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_wire::{BackendMessage, DescribeTarget, FrontendMessage};
use wire_session::{Conn, Db, next, ok, one, run, run_as, send};

const MISMATCH: &str = "42804";
const BAD_TEXT: &str = "22P02";
const OUT_OF_RANGE: &str = "22003";

async fn ok_as(conn: &mut Conn, sql: &str, extended: bool) -> Vec<Vec<Option<String>>> {
    run_as(conn, sql, extended)
        .await
        .unwrap_or_else(|code| panic!("`{sql}` (extended: {extended}) was refused with {code}"))
}

async fn refused_as(conn: &mut Conn, sql: &str, code: &str, extended: bool) {
    assert_eq!(
        run_as(conn, sql, extended).await.err().as_deref(),
        Some(code),
        "`{sql}` (extended: {extended})"
    );
}

/// `t (id INT PRIMARY KEY, s SMALLINT, big BIGINT, f DOUBLE PRECISION, r REAL, b BOOLEAN,
/// n NUMERIC(6, 2), txt TEXT, d DATE)` holding one row with `id = 1`.
async fn setup(root: &mut Conn) {
    ok(
        root,
        "CREATE TABLE t (id INT PRIMARY KEY, s SMALLINT, big BIGINT, f DOUBLE PRECISION, r REAL, \
         b BOOLEAN, n NUMERIC(6, 2), txt TEXT, d DATE)",
    )
    .await;
    ok(
        root,
        "INSERT INTO t VALUES ('1', '1', '1', '1', '1', 't', '1', '7', '2026-01-01')",
    )
    .await;
}

#[tokio::test]
async fn update_set_gives_a_quoted_literal_the_column_type() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        let rows = ok_as(
            root,
            "UPDATE t SET id = '2', s = ' 3 ', big = '-4', f = '2.5', r = 'NaN', b = 'yes', \
             n = '7.125', d = '2026-02-01' RETURNING id + 1, s, big, f, r, b, n, d",
            extended,
        )
        .await;
        let got: Vec<&str> = rows[0].iter().map(|v| v.as_deref().unwrap()).collect();
        assert_eq!(
            got,
            ["3", "3", "-4", "2.5", "NaN", "true", "7.13", "2026-02-01"],
            "extended: {extended}"
        );
        // The value is stored as the column's type: an index on it finds the row by number.
        ok(root, "CREATE INDEX t_s ON t (s)").await;
        ok_as(root, "UPDATE t SET s = '42' WHERE id = '2'", extended).await;
        assert_eq!(one(root, "SELECT id FROM t WHERE s = 42").await, "2");
        assert_eq!(one(root, "SELECT id FROM t WHERE s > 41").await, "2");
        // A parenthesized literal is still a literal.
        ok_as(root, "UPDATE t SET id = ('5')", extended).await;
        assert_eq!(one(root, "SELECT id * 2 FROM t").await, "10");
    }
}

#[tokio::test]
async fn a_literal_that_does_not_read_as_the_type_is_refused_as_a_value() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for (sql, code) in [
            ("UPDATE t SET id = 'xyz'", BAD_TEXT),
            ("UPDATE t SET id = '1.5'", BAD_TEXT),
            ("UPDATE t SET id = ''", BAD_TEXT),
            ("UPDATE t SET b = 'maybe'", BAD_TEXT),
            ("UPDATE t SET f = 'abc'", BAD_TEXT),
            ("UPDATE t SET n = 'abc'", BAD_TEXT),
            ("UPDATE t SET big = '99999999999999999999'", OUT_OF_RANGE),
            (
                "INSERT INTO t (id, big) VALUES (9, '99999999999999999999')",
                OUT_OF_RANGE,
            ),
            ("UPDATE t SET n = '123456'", OUT_OF_RANGE),
            ("UPDATE t SET d = 'not a date'", "22007"),
        ] {
            refused_as(root, sql, code, extended).await;
        }
        // Nothing changed.
        assert_eq!(one(root, "SELECT id FROM t").await, "1");
    }
}

#[tokio::test]
async fn an_expression_typed_as_text_stays_a_mismatch() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        for sql in [
            "UPDATE t SET id = txt",
            "UPDATE t SET id = 'a' || 'b'",
            "UPDATE t SET id = '5'::text",
            "UPDATE t SET id = CAST('5' AS TEXT)",
            "UPDATE t SET id = COALESCE('5', '6')",
            "UPDATE t SET id = (SELECT '5')",
            "UPDATE t SET b = CASE WHEN true THEN 't' END",
        ] {
            refused_as(root, sql, MISMATCH, extended).await;
        }
    }
}

#[tokio::test]
async fn update_from_upsert_and_merge_assign_a_quoted_literal() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        ok(root, "CREATE TABLE src (k INT, v TEXT)").await;
        ok(root, "INSERT INTO src VALUES (1, '42')").await;
        ok_as(
            root,
            "UPDATE t SET s = '11', n = '0.5' FROM src WHERE src.k = t.id",
            extended,
        )
        .await;
        assert_eq!(one(root, "SELECT s + n FROM t").await, "11.50");
        // A text column of the FROM source is not a literal.
        refused_as(
            root,
            "UPDATE t SET s = src.v FROM src WHERE src.k = t.id",
            MISMATCH,
            extended,
        )
        .await;

        ok_as(
            root,
            "INSERT INTO t (id, s) VALUES (1, 0) ON CONFLICT (id) DO UPDATE SET s = '5', \
             b = 'off'",
            extended,
        )
        .await;
        assert_eq!(one(root, "SELECT s FROM t").await, "5");
        assert_eq!(one(root, "SELECT b FROM t").await, "false");
        ok_as(
            root,
            "INSERT INTO t (id, s) VALUES (1, '6') ON CONFLICT (id) DO UPDATE SET s = EXCLUDED.s, \
             n = '3.75'",
            extended,
        )
        .await;
        assert_eq!(one(root, "SELECT s + 1 FROM t").await, "7");
        assert_eq!(one(root, "SELECT n FROM t").await, "3.75");
        refused_as(
            root,
            "INSERT INTO t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET s = 'zz'",
            BAD_TEXT,
            extended,
        )
        .await;

        ok_as(
            root,
            "MERGE INTO t USING src ON t.id = src.k WHEN MATCHED THEN UPDATE SET s = '12' \
             WHEN NOT MATCHED THEN INSERT (id, s) VALUES ('20', '13')",
            extended,
        )
        .await;
        assert_eq!(one(root, "SELECT s FROM t WHERE id = 1").await, "12");
        ok(root, "INSERT INTO src VALUES (20, 'x')").await;
        ok_as(
            root,
            "MERGE INTO t USING src ON t.id = src.k WHEN MATCHED THEN UPDATE SET s = '1' \
             WHEN NOT MATCHED THEN INSERT (id, s) VALUES ('20', '13')",
            extended,
        )
        .await;
        ok(root, "DELETE FROM src WHERE k = 1").await;
        ok(root, "INSERT INTO src VALUES (30, 'y')").await;
        ok_as(
            root,
            "MERGE INTO t USING src ON t.id = src.k WHEN NOT MATCHED THEN INSERT (id, s) \
             VALUES ('30', '14')",
            extended,
        )
        .await;
        assert_eq!(
            one(
                root,
                "SELECT string_agg(CAST(id AS TEXT) || ':' || CAST(s + 0 AS TEXT), ',' ORDER BY \
                 id) FROM t"
            )
            .await,
            "1:1,20:13,30:14"
        );
        refused_as(
            root,
            "MERGE INTO t USING src ON t.id = src.k WHEN MATCHED THEN UPDATE SET s = 'q'",
            BAD_TEXT,
            extended,
        )
        .await;
    }
}

/// A write to a view through its `INSTEAD OF` trigger hands the trigger values of the view's column
/// types.
#[tokio::test]
async fn a_view_write_hands_its_trigger_the_column_type() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE base (id INT, n INT)").await;
    ok(root, "CREATE VIEW vw AS SELECT id, n FROM base").await;
    ok(
        root,
        "CREATE TRIGGER vw_ins INSTEAD OF INSERT ON vw FOR EACH ROW INSERT INTO base VALUES \
         (NEW.id, NEW.n + 1)",
    )
    .await;
    ok(
        root,
        "CREATE TRIGGER vw_upd INSTEAD OF UPDATE ON vw FOR EACH ROW UPDATE base SET n = NEW.n * 2 \
         WHERE id = OLD.id",
    )
    .await;
    ok(root, "INSERT INTO vw VALUES ('5', '6')").await;
    assert_eq!(one(root, "SELECT n FROM base WHERE id = 5").await, "7");
    ok(root, "UPDATE vw SET n = '9' WHERE id = 5").await;
    assert_eq!(one(root, "SELECT n FROM base WHERE id = 5").await, "18");
}

/// A parameter bound as text is a literal in an assignment, in `UPDATE` as in `INSERT`.
#[tokio::test]
async fn a_parameter_bound_as_text_is_assigned_as_in_insert() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE p (id INT)").await;
    ok(root, "PREPARE ins(text) AS INSERT INTO p (id) VALUES ($1)").await;
    ok(root, "PREPARE upd(text) AS UPDATE p SET id = $1").await;
    ok(root, "PREPARE upd_int(int) AS UPDATE p SET id = $1").await;
    ok(root, "EXECUTE ins('6')").await;
    ok(root, "EXECUTE upd('7')").await;
    assert_eq!(one(root, "SELECT id * 2 FROM p").await, "14");
    ok(root, "EXECUTE upd_int('8')").await;
    assert_eq!(one(root, "SELECT id + 1 FROM p").await, "9");
    assert_eq!(
        run_as(root, "EXECUTE upd('x')", false)
            .await
            .err()
            .as_deref(),
        Some(BAD_TEXT)
    );
}

/// A literal that does not read as the column's type is refused as the statement is analyzed, so
/// even a statement that writes no row is refused.
#[tokio::test]
async fn a_literal_is_read_before_any_row_is() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        setup(root).await;
        ok(root, "CREATE TABLE src (k INT, v TEXT)").await;
        for (sql, code) in [
            ("UPDATE t SET id = 'xyz' WHERE false", BAD_TEXT),
            ("UPDATE t SET b = 'maybe' WHERE id = 42", BAD_TEXT),
            ("UPDATE t SET n = '123456' WHERE false", OUT_OF_RANGE),
            ("UPDATE t SET s = 'q' FROM src WHERE src.k = t.id", BAD_TEXT),
            (
                "MERGE INTO t USING src ON t.id = src.k WHEN MATCHED THEN UPDATE SET s = 'q'",
                BAD_TEXT,
            ),
            (
                "MERGE INTO t USING src ON t.id = src.k WHEN NOT MATCHED THEN INSERT (id) VALUES \
                 ('x')",
                BAD_TEXT,
            ),
            (
                "INSERT INTO t (id) SELECT 2 WHERE false ON CONFLICT (id) DO UPDATE SET s = 'zz'",
                BAD_TEXT,
            ),
        ] {
            refused_as(root, sql, code, extended).await;
        }
        // A literal that reads as the type is fine with no row to write.
        ok_as(root, "UPDATE t SET id = '7' WHERE false", extended).await;
    }
}

/// A statement prepared with `PREPARE` reads the literals it assigns when it is prepared: one that
/// does not read as its column's type is refused then, and nothing is stored under the name.
#[tokio::test]
async fn prepare_reads_an_assigned_literal() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, code) in [
        (
            "PREPARE p AS UPDATE t SET n = 'bad' WHERE id = $1",
            BAD_TEXT,
        ),
        (
            "PREPARE p AS UPDATE t SET b = 'maybe' WHERE id = $1",
            BAD_TEXT,
        ),
        (
            "PREPARE p(int) AS UPDATE t SET n = '123456' WHERE id = $1",
            OUT_OF_RANGE,
        ),
        (
            "PREPARE p AS INSERT INTO t (id, s) VALUES ($1, 'x')",
            BAD_TEXT,
        ),
        (
            "PREPARE p AS INSERT INTO t (id) VALUES ($1) ON CONFLICT (id) DO UPDATE SET f = 'zz'",
            BAD_TEXT,
        ),
    ] {
        refused_as(root, sql, code, false).await;
        refused_as(root, "EXECUTE p(1)", "26000", false).await;
    }
    // A literal that reads as the type is prepared, and runs with each value bound.
    ok(
        root,
        "PREPARE p AS UPDATE t SET n = '2.5', s = $2 WHERE id = $1",
    )
    .await;
    ok(root, "EXECUTE p(1, 9)").await;
    assert_eq!(one(root, "SELECT n FROM t WHERE id = 1").await, "2.50");
    assert_eq!(one(root, "SELECT s FROM t WHERE id = 1").await, "9");
    // An error a bound value decides is still the run's.
    ok(root, "PREPARE q AS UPDATE t SET s = $1 WHERE id = 1").await;
    refused_as(root, "EXECUTE q('x')", BAD_TEXT, false).await;
}

/// `Parse` of `sql` as the unnamed statement.
fn parse_message(sql: &str) -> FrontendMessage {
    FrontendMessage::Parse {
        name: String::new(),
        sql: sql.to_owned(),
        param_types: Vec::new(),
    }
}

/// `Bind` of the unnamed statement to the unnamed portal with the text values `params`.
fn bind_message(params: &[&str]) -> FrontendMessage {
    FrontendMessage::Bind {
        portal: String::new(),
        statement: String::new(),
        params: params.iter().map(|p| Some(p.as_bytes().to_vec())).collect(),
        result_formats: Vec::new(),
    }
}

/// `Describe` of the unnamed portal.
const fn describe_message() -> FrontendMessage {
    FrontendMessage::Describe {
        target: DescribeTarget::Portal,
        name: String::new(),
    }
}

/// `Execute` of the unnamed portal, every row.
const fn execute_message() -> FrontendMessage {
    FrontendMessage::Execute {
        portal: String::new(),
        max_rows: 0,
    }
}

/// The replies to `messages` and a `Sync`, in order, up to `ReadyForQuery`: `parse`, `bind` and
/// `complete` for `ParseComplete`, `BindComplete` and `CommandComplete`, `error <SQLSTATE>` for a
/// refusal.
async fn replies(conn: &mut Conn, messages: Vec<FrontendMessage>) -> Vec<String> {
    for message in messages {
        send(conn, message).await;
    }
    send(conn, FrontendMessage::Sync).await;
    let mut out = Vec::new();
    loop {
        match next(conn).await {
            BackendMessage::ParseComplete => out.push("parse".to_owned()),
            BackendMessage::BindComplete => out.push("bind".to_owned()),
            BackendMessage::CommandComplete { .. } => out.push("complete".to_owned()),
            BackendMessage::Error { code, .. } => out.push(format!("error {code}")),
            BackendMessage::ReadyForQuery(_) => return out,
            _ => {},
        }
    }
}

/// The extended protocol's `Parse` only stores a statement: a literal it assigns that does not read
/// as its column's type is refused when the statement runs, after `ParseComplete` and
/// `BindComplete`, with the code the simple protocol refuses the same statement with, and when its
/// portal is described. A `Parse` alone answers `ParseComplete` and leaves an open block as it was.
#[tokio::test]
async fn the_extended_protocol_reads_an_assigned_literal_when_it_runs() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(root, "CREATE TABLE src (k INT, v TEXT)").await;
    ok(root, "INSERT INTO src VALUES (1, 'a')").await;
    for (sql, code) in [
        ("UPDATE t SET n = 'bad' WHERE id = $1", Some(BAD_TEXT)),
        ("update t SET b = 'maybe' WHERE id = $1", Some(BAD_TEXT)),
        (
            "/* c */ UPDATE t SET n = 'bad' WHERE id = $1",
            Some(BAD_TEXT),
        ),
        (
            "INSERT INTO t (id, big) VALUES ($1, '1e30')",
            Some(BAD_TEXT),
        ),
        (
            "UPDATE t SET n = '123456' WHERE id = $1",
            Some(OUT_OF_RANGE),
        ),
        (
            "MERGE INTO t USING src ON t.id = src.k WHEN MATCHED THEN UPDATE SET r = 'q'",
            Some(BAD_TEXT),
        ),
        ("UPDATE nosuch SET n = 'bad'", Some("42P01")),
        ("UPDATE t SET n = '2.5' WHERE id = $1", None),
        ("UPDATE t SET txt = 'anything' WHERE id = $1", None),
        ("SELECT 'bad' FROM t WHERE id = $1", None),
    ] {
        let params: &[&str] = if sql.contains("$1") { &["2"] } else { &[] };
        assert_eq!(
            replies(root, vec![parse_message(sql)]).await,
            ["parse"],
            "`{sql}`"
        );
        let ran = replies(
            root,
            vec![parse_message(sql), bind_message(params), execute_message()],
        )
        .await;
        let simple = sql.replace("$1", "2");
        if let Some(code) = code {
            assert_eq!(ran, ["parse", "bind", &format!("error {code}")], "`{sql}`");
            refused_as(root, &simple, code, false).await;
            let described = replies(
                root,
                vec![
                    parse_message(sql),
                    bind_message(params),
                    describe_message(),
                    execute_message(),
                ],
            )
            .await;
            assert_eq!(
                described,
                ["parse", "bind", &format!("error {code}")],
                "`{sql}`"
            );
        } else {
            assert_eq!(ran, ["parse", "bind", "complete"], "`{sql}`");
            ok(root, &simple).await;
        }
    }
    // In a block, a `Parse` alone refuses nothing; the run refuses the literal and fails the block.
    ok(root, "BEGIN").await;
    let bad = "UPDATE t SET n = 'bad' WHERE id = $1";
    assert_eq!(replies(root, vec![parse_message(bad)]).await, ["parse"]);
    ok(root, "UPDATE t SET s = 2 WHERE id = 1").await;
    assert_eq!(
        replies(
            root,
            vec![parse_message(bad), bind_message(&["1"]), execute_message()]
        )
        .await,
        ["parse", "bind", &format!("error {BAD_TEXT}")]
    );
    assert_eq!(run(root, "SELECT 1").await.unwrap_err(), "25P02");
    ok(root, "ROLLBACK").await;
    assert_eq!(one(root, "SELECT s FROM t WHERE id = 1").await, "1");
    assert_eq!(one(root, "SELECT count(*) FROM t").await, "1");
}
