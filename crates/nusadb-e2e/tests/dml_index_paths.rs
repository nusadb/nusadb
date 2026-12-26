//! `UPDATE` and `DELETE` find their rows with the index plans a `SELECT` with the same `WHERE`
//! uses: a range, a prefix of a composite key, a list of keys, a literal that needs a cast, a
//! parameter. Each statement here also runs against a copy of its table with no index, and the two
//! must agree on the rows changed, on the `RETURNING` rows and their order, on what a row trigger
//! sees and in which order, on what row-level security lets through, on a partitioned table, and on
//! a write conflict with a concurrent transaction.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use nusadb_wire::messages::{BackendMessage, FrontendMessage};
use wire_session::{Conn, Db, ROOT, next, ok, run, run_as, send, session};

/// The `EXPLAIN` lines of `sql`.
async fn plan(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, &format!("EXPLAIN {sql}"))
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default())
        .collect()
}

/// `ev` indexed on `(tenant, ts)` and on `ts`, and `ev2`, the same rows with no index.
async fn setup(root: &mut Conn) {
    for table in ["ev", "ev2"] {
        ok(
            root,
            &format!(
                "CREATE TABLE {table} (id BIGINT NOT NULL, tenant INT, ts BIGINT, note TEXT, n INT)"
            ),
        )
        .await;
        ok(
            root,
            &format!(
                "INSERT INTO {table} SELECT g, CASE WHEN g % 50 = 0 THEN NULL ELSE g % 4 END, \
                 CASE WHEN g % 37 = 0 THEN NULL ELSE (g * 7919) % 5000 END, \
                 CASE WHEN g % 6 = 0 THEN NULL ELSE 'n' || g END, 0 \
                 FROM generate_series(1, 5000) g"
            ),
        )
        .await;
    }
    ok(root, "CREATE INDEX ev_tenant_ts ON ev (tenant, ts)").await;
    ok(root, "CREATE INDEX ev_ts ON ev (ts)").await;
}

/// The same statement against the table with no index.
fn on_copy(statement: &str) -> String {
    let copy = statement
        .replace("UPDATE ev ", "UPDATE ev2 ")
        .replace("DELETE FROM ev ", "DELETE FROM ev2 ");
    assert_ne!(copy, statement);
    copy
}

#[tokio::test]
async fn explain_shows_the_index_a_select_would_use() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for (sql, access) in [
        (
            "DELETE FROM ev WHERE tenant = 1 AND ts >= 500 AND ts < 600",
            "IndexScan: ev using ev_tenant_ts",
        ),
        (
            "UPDATE ev SET n = 1 WHERE tenant = 1 AND ts BETWEEN 500 AND 600",
            "IndexScan: ev using ev_tenant_ts",
        ),
        (
            "UPDATE ev SET n = 1 WHERE tenant = 3",
            "IndexScan: ev using ev_tenant_ts",
        ),
        (
            "DELETE FROM ev WHERE ts > 4990",
            "IndexScan: ev using ev_ts",
        ),
        (
            "DELETE FROM ev WHERE ts IN (1, 2, 3)",
            "IndexScan: ev using ev_ts (3 keys)",
        ),
        (
            "UPDATE ev SET n = 1 WHERE ts = 5::bigint",
            "IndexScan: ev using ev_ts",
        ),
        (
            "UPDATE ev SET n = 1 WHERE ts = '17'",
            "IndexScan: ev using ev_ts",
        ),
        ("DELETE FROM ev WHERE note = 'n5'", "SeqScan: ev"),
        ("DELETE FROM ev WHERE ts + 1 = 5", "SeqScan: ev"),
    ] {
        let lines = plan(root, sql).await;
        assert_eq!(lines[1].trim(), access, "{sql}: {lines:?}");
    }
}

#[tokio::test]
async fn the_index_path_changes_the_same_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let statements = [
        "UPDATE ev SET n = n + 1 WHERE tenant = 1 AND ts >= 500 AND ts < 900 RETURNING id, ts, n",
        "UPDATE ev SET note = note || '!' WHERE ts > 4900 AND note IS NOT NULL RETURNING id, note",
        "UPDATE ev SET n = n + 2 WHERE ts BETWEEN 100 AND 200 AND tenant <> 2 RETURNING *",
        "UPDATE ev SET n = n + 3 WHERE tenant = 2 AND ts < 50 RETURNING id",
        "UPDATE ev SET ts = ts + 1 WHERE ts >= 3000 AND ts < 3010 RETURNING id, ts",
        "UPDATE ev SET n = -1 WHERE tenant = 0 RETURNING id",
        "UPDATE ev SET n = 7 WHERE ts IN (11, 12, 13, NULL, 11) RETURNING id",
        "UPDATE ev SET n = 8 WHERE ts = 5::bigint OR ts = CAST(6 AS bigint) RETURNING id",
        "UPDATE ev SET n = 9 WHERE ts = '7919' RETURNING id",
        "UPDATE ev SET n = 10 WHERE tenant = 1 AND ts > 9999 RETURNING id",
        "UPDATE ev SET n = 11 WHERE ts > 10 AND ts < 5 RETURNING id",
        "UPDATE ev SET n = 12 WHERE ts < NULL RETURNING id",
        "UPDATE ev SET n = 13 WHERE tenant IS NULL AND ts < 1000 RETURNING id",
        "UPDATE ev SET n = 14 WHERE ts IS NULL RETURNING id",
        "DELETE FROM ev WHERE tenant = 3 AND ts >= 4000 RETURNING id, tenant, ts",
        "DELETE FROM ev WHERE ts <= 30 RETURNING id",
        "DELETE FROM ev WHERE ts >= 2000 AND ts < 2100 AND n = 0 RETURNING *",
        "DELETE FROM ev WHERE tenant = 1 AND ts = 5::bigint RETURNING id",
        "DELETE FROM ev WHERE tenant = 99 RETURNING id",
        "DELETE FROM ev WHERE ts IN (SELECT ts FROM ev2 WHERE id < 20) RETURNING id",
    ];
    for extended in [false, true] {
        for statement in statements {
            let indexed = run_as(root, statement, extended).await.unwrap();
            let full = run_as(root, &on_copy(statement), extended).await.unwrap();
            assert_eq!(indexed, full, "{statement} (extended {extended})");
        }
        let left = ok(root, "SELECT * FROM ev ORDER BY id").await;
        let right = ok(root, "SELECT * FROM ev2 ORDER BY id").await;
        assert_eq!(left, right, "extended {extended}");
    }
}

/// Parse `sql` once under `name`, then bind and run it with each set of text `params`.
async fn prepared(
    conn: &mut Conn,
    name: &str,
    sql: &str,
    runs: &[&[Option<&str>]],
) -> Vec<Vec<String>> {
    send(
        conn,
        FrontendMessage::Parse {
            name: name.to_owned(),
            sql: sql.to_owned(),
            param_types: Vec::new(),
        },
    )
    .await;
    send(conn, FrontendMessage::Sync).await;
    loop {
        match next(conn).await {
            BackendMessage::Error { code, message } => panic!("{sql}: {code} {message}"),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    let mut out = Vec::new();
    for params in runs {
        send(
            conn,
            FrontendMessage::Bind {
                portal: String::new(),
                statement: name.to_owned(),
                params: params
                    .iter()
                    .map(|p| p.map(|p| p.as_bytes().to_vec()))
                    .collect(),
                result_formats: Vec::new(),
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
        let mut rows = Vec::new();
        loop {
            match next(conn).await {
                BackendMessage::DataRow { values } => rows.push(
                    values
                        .into_iter()
                        .map(|v| {
                            v.map_or_else(|| "NULL".to_owned(), |b| String::from_utf8(b).unwrap())
                        })
                        .collect::<Vec<_>>()
                        .join(","),
                ),
                BackendMessage::Error { code, message } => panic!("{sql}: {code} {message}"),
                BackendMessage::ReadyForQuery(_) => break,
                _ => {},
            }
        }
        out.push(rows);
    }
    out
}

#[tokio::test]
async fn prepared_statements_with_parameters_change_the_same_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    let runs: &[&[Option<&str>]] = &[
        &[Some("1"), Some("100"), Some("400")],
        &[Some("2"), Some("400"), Some("100")],
        &[Some("3"), None, Some("4000")],
        &[None, Some("0"), Some("5000")],
        &[Some("0"), Some("4500"), Some("6000")],
        &[Some("1"), Some("100"), Some("400")],
    ];
    for (i, statement) in [
        "UPDATE ev SET n = n + 1 WHERE tenant = $1 AND ts >= $2 AND ts < $3 RETURNING id, n",
        "SELECT id, ts FROM ev WHERE tenant = $1 AND ts >= $2 AND ts < $3 ORDER BY ts DESC LIMIT 5",
        "DELETE FROM ev WHERE tenant = $1 AND ts > $2 AND ts <= $3 RETURNING id",
    ]
    .into_iter()
    .enumerate()
    {
        let copy = statement
            .replace("UPDATE ev ", "UPDATE ev2 ")
            .replace("DELETE FROM ev ", "DELETE FROM ev2 ")
            .replace("FROM ev WHERE", "FROM ev2 WHERE");
        let indexed = prepared(root, &format!("s{i}"), statement, runs).await;
        let full = prepared(root, &format!("c{i}"), &copy, runs).await;
        assert_eq!(indexed, full, "{statement}");
    }
    // a single-key parameter with a cast, the form a driver sends
    let indexed = prepared(
        root,
        "k",
        "DELETE FROM ev WHERE ts = $1::bigint RETURNING id",
        &[&[Some("7919")], &[Some("4")], &[None]],
    )
    .await;
    let full = prepared(
        root,
        "k2",
        "DELETE FROM ev2 WHERE ts = $1::bigint RETURNING id",
        &[&[Some("7919")], &[Some("4")], &[None]],
    )
    .await;
    assert_eq!(indexed, full);
    let left = ok(root, "SELECT * FROM ev ORDER BY id").await;
    let right = ok(root, "SELECT * FROM ev2 ORDER BY id").await;
    assert_eq!(left, right);
}

#[tokio::test]
async fn row_triggers_see_the_same_rows_in_the_same_order() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for table in ["ev", "ev2"] {
        for sql in [
            format!("CREATE SEQUENCE {table}_seen_seq"),
            format!("CREATE TABLE {table}_seen (n BIGINT, op TEXT, id BIGINT, ts BIGINT)"),
            format!(
                "CREATE FUNCTION {table}_log() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN \
                 IF TG_OP = 'DELETE' THEN INSERT INTO {table}_seen VALUES (nextval('{table}_seen_seq'), TG_OP, OLD.id, OLD.ts); RETURN OLD; END IF; \
                 INSERT INTO {table}_seen VALUES (nextval('{table}_seen_seq'), TG_OP, NEW.id, NEW.ts); \
                 IF NEW.ts = 777 THEN RETURN NULL; END IF; RETURN NEW; END $$"
            ),
            format!(
                "CREATE TRIGGER {table}_log BEFORE UPDATE OR DELETE ON {table} FOR EACH ROW EXECUTE FUNCTION {table}_log()"
            ),
        ] {
            ok(root, &sql).await;
        }
    }
    for statement in [
        "UPDATE ev SET n = n + 1 WHERE tenant = 1 AND ts >= 500 AND ts < 900 RETURNING id",
        "UPDATE ev SET ts = 777 WHERE ts >= 1000 AND ts < 1050 RETURNING id",
        "DELETE FROM ev WHERE tenant = 2 AND ts < 300 RETURNING id",
        "DELETE FROM ev WHERE ts IN (4, 8, 15, 16, 23, 42) RETURNING id",
    ] {
        let indexed = ok(root, statement).await;
        let full = ok(root, &on_copy(statement)).await;
        assert_eq!(indexed, full, "{statement}");
    }
    let left = ok(root, "SELECT n, op, id, ts FROM ev_seen ORDER BY n").await;
    let right = ok(root, "SELECT n, op, id, ts FROM ev2_seen ORDER BY n").await;
    assert!(!left.is_empty());
    assert_eq!(left, right);
    let left = ok(root, "SELECT * FROM ev ORDER BY id").await;
    let right = ok(root, "SELECT * FROM ev2 ORDER BY id").await;
    assert_eq!(left, right);
}

#[tokio::test]
async fn row_level_security_applies_on_the_index_path() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for table in ["ev", "ev2"] {
        for sql in [
            format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY"),
            format!("CREATE POLICY {table}_odd ON {table} USING (id % 2 = 1) WITH CHECK (n < 100)"),
            format!("GRANT SELECT, UPDATE, DELETE ON {table} TO alice"),
        ] {
            ok(root, &sql).await;
        }
    }
    let alice = &mut db.alice;
    assert_eq!(
        plan(alice, "DELETE FROM ev WHERE tenant = 1 AND ts < 100").await[1].trim(),
        "IndexScan: ev using ev_tenant_ts"
    );
    for statement in [
        "UPDATE ev SET n = n + 1 WHERE tenant = 1 AND ts >= 500 AND ts < 900 RETURNING id",
        "DELETE FROM ev WHERE tenant = 3 AND ts < 600 RETURNING id",
        "DELETE FROM ev WHERE ts IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10) RETURNING id",
    ] {
        let indexed = ok(alice, statement).await;
        let full = ok(alice, &on_copy(statement)).await;
        assert!(!indexed.is_empty(), "{statement}");
        assert_eq!(indexed, full, "{statement}");
    }
    // the WITH CHECK refusal is the same on both paths
    let indexed = run(
        alice,
        "UPDATE ev SET n = 500 WHERE tenant = 1 AND ts < 2000",
    )
    .await;
    let full = run(
        alice,
        "UPDATE ev2 SET n = 500 WHERE tenant = 1 AND ts < 2000",
    )
    .await;
    assert_eq!(indexed, full);
    assert!(indexed.is_err());
    let root = &mut db.root;
    let left = ok(root, "SELECT * FROM ev ORDER BY id").await;
    let right = ok(root, "SELECT * FROM ev2 ORDER BY id").await;
    assert_eq!(left, right);
}

#[tokio::test]
async fn a_partitioned_table_changes_the_same_rows() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for table in ["pe", "pe2"] {
        for sql in [
            format!(
                "CREATE TABLE {table} (id BIGINT NOT NULL, region INT NOT NULL, ts BIGINT, n INT) PARTITION BY LIST (region)"
            ),
            format!("CREATE TABLE {table}_a PARTITION OF {table} FOR VALUES IN (0, 1)"),
            format!("CREATE TABLE {table}_b PARTITION OF {table} FOR VALUES IN (2, 3)"),
            format!(
                "INSERT INTO {table} SELECT g, g % 4, CASE WHEN g % 41 = 0 THEN NULL ELSE (g * 7919) % 3000 END, 0 FROM generate_series(1, 3000) g"
            ),
        ] {
            ok(root, &sql).await;
        }
    }
    ok(root, "CREATE INDEX pe_region_ts ON pe (region, ts)").await;
    for statement in [
        "UPDATE pe SET n = n + 1 WHERE region = 1 AND ts >= 100 AND ts < 400 RETURNING id",
        "UPDATE pe SET n = n + 2 WHERE ts BETWEEN 10 AND 90 RETURNING id, region",
        "DELETE FROM pe WHERE region = 3 AND ts > 2500 RETURNING id",
        "DELETE FROM pe WHERE region IN (0, 2) AND ts < 50 RETURNING id",
        "UPDATE pe SET region = 2 WHERE region = 0 AND ts < 200 RETURNING id, region",
    ] {
        let copy = statement
            .replace("UPDATE pe ", "UPDATE pe2 ")
            .replace("DELETE FROM pe ", "DELETE FROM pe2 ");
        let mut indexed = ok(root, statement).await;
        let mut full = ok(root, &copy).await;
        indexed.sort();
        full.sort();
        assert_eq!(indexed, full, "{statement}");
    }
    let left = ok(root, "SELECT * FROM pe ORDER BY id").await;
    let right = ok(root, "SELECT * FROM pe2 ORDER BY id").await;
    assert_eq!(left, right);
}

#[tokio::test]
async fn a_write_conflict_is_the_same_on_the_index_path() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    let mut other = session(&db, ROOT).await;
    for (table, id) in [("ev", 5), ("ev2", 5)] {
        // a concurrent transaction holds a row inside the range
        ok(&mut other, "BEGIN").await;
        let ts = ok(
            &mut other,
            &format!("UPDATE {table} SET n = 1 WHERE id = {id} RETURNING ts, tenant"),
        )
        .await;
        let ts = ts[0][0].clone().unwrap();
        let tenant = {
            let row = ok(
                &mut db.root,
                &format!("SELECT tenant FROM {table} WHERE id = {id}"),
            )
            .await;
            row[0][0].clone().unwrap()
        };
        let delete = format!(
            "DELETE FROM {table} WHERE tenant = {tenant} AND ts >= {ts} AND ts < {ts} + 10"
        );
        assert_eq!(
            run(&mut db.root, &delete).await,
            Err("40001".to_owned()),
            "{table}"
        );
        ok(&mut other, "ROLLBACK").await;
        // committed first, then the range no longer holds the row: READ COMMITTED sees the update
        ok(
            &mut other,
            &format!("UPDATE {table} SET ts = ts + 100000 WHERE id = {id}"),
        )
        .await;
        let deleted = ok(&mut db.root, &format!("{delete} RETURNING id")).await;
        assert!(
            deleted.iter().all(|r| r[0].as_deref() != Some("5")),
            "{table}"
        );
    }
    let left = ok(&mut db.root, "SELECT * FROM ev ORDER BY id").await;
    let right = ok(&mut db.root, "SELECT * FROM ev2 ORDER BY id").await;
    assert_eq!(left, right);
}

#[tokio::test]
async fn serializable_keeps_the_full_scan() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    ok(root, "BEGIN ISOLATION LEVEL SERIALIZABLE").await;
    let lines = plan(root, "DELETE FROM ev WHERE tenant = 1 AND ts < 100").await;
    assert_eq!(lines[1].trim(), "SeqScan: ev", "{lines:?}");
    ok(root, "ROLLBACK").await;
    let lines = plan(root, "DELETE FROM ev WHERE tenant = 1 AND ts < 100").await;
    assert_eq!(
        lines[1].trim(),
        "IndexScan: ev using ev_tenant_ts",
        "{lines:?}"
    );
}
