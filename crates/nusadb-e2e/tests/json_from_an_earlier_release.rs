//! `json` values an earlier release wrote, read by this release.
//!
//! The fixture `json_from_an_earlier_release.wal` is the log of a data directory an earlier
//! release wrote, when a `json` column stored the canonical text of its value:
//!
//! - `jh (id INT, j JSON)` partitioned `BY HASH (j)` into `jh0` to `jh3` (modulus 4), holding
//!   `(1, '{"a":1}')`, `(2, '{"b": 2,  "a": 1}')`, `(3, '[1, 2, 3]')`, `(4, '"text"')`,
//!   `(5, '{"k":1,"k":2}')`, `(6, '12')`, `(7, '{"n": {"x": [1, {"y": null}]}}')` and
//!   `(8, 'true')`; that release put 1, 2, 3, 4 and 7 in `jh3`, 5 in `jh2`, 6 in `jh1` and 8 in
//!   `jh0`;
//! - `jm (id INT PRIMARY KEY, j JSON, b JSONB)` holding `(1, '{"a": 1}', '{"a": 1}')`,
//!   `(2, '{"z":2,"y":1}', '{"z":2,"y":1}')` and `(3, '[1,2]', '[1,2]')`, and the incremental
//!   materialized view `jmv` over it:
//!   `SELECT id, j, b, CAST(j AS JSONB) AS jb, json_build_object('id', id, 'j', j) AS o,
//!   b -> 'a' AS ba FROM jm`, and the index `jm_obj` on
//!   `(CAST(json_build_object('id', id) AS TEXT))`, keyed by the text that release wrote for it
//!   (`{"id": 1}`);
//! - `u (id INT PRIMARY KEY, k INT, s TEXT)` holding `(1, 1, '{"e": 1e2}')` and
//!   `(2, 2, '{"e": 2}')`, with the unique index `u_obj` on
//!   `(CAST(json_build_object('k', k) AS TEXT))`, the index `u_cast` on
//!   `(CAST(s AS JSON) ->> 'e')` (which that release keyed `100` for row 1) and the unique index
//!   `u_part` on `(s) WHERE CAST(json_build_object('k', k) AS TEXT) <> '{"k": 1}'`, which left
//!   row 1 out;
//! - the composite type `kp (a INT, j JSON)` and `ct (id INT, c kp)` holding
//!   `(1, '(1,"{""b"":1, ""a"":2}")')`, with the unique index `ct_c` on `(c)`;
//! - `pe (k INT)` partitioned `BY LIST ((CAST(json_build_object('k', k) AS TEXT)))` into `pe1`
//!   (`'{"k": 1}'`) and the default `pe_d`, holding `1` in `pe1` and `2` in `pe_d`.
//!
//! A `json` value now keeps its text, and the json builders write another layout, but a row that
//! release routed is still found by a lookup that prunes to one partition, a row it wrote into
//! the view is still the one maintenance removes when its base row changes, and an index it keyed
//! by such text answers as a scan would and keeps its keys unique until `REINDEX` rebuilds it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::path::Path;
use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Conn, ROOT, ok, open, refused};

/// A copy of the fixture's log in `dir`, opened as a server opens a database.
fn legacy_engine(dir: &Path) -> Arc<dyn StorageEngine> {
    let wal = dir.join("btree.wal");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/json_from_an_earlier_release.wal"),
        &wal,
    )
    .expect("copy the fixture");
    let engine = BtreeEngine::open(&wal).expect("open the engine");
    nusadb_sql::settle_incremental_views(&engine).expect("settle the incremental views");
    nusadb_sql::note_legacy_char_indexes(&engine).expect("record the indexes it built");
    Arc::new(engine)
}

/// The rows of `sql`, each row's cells joined with `|` (`NULL` as `-`), in the order returned.
async fn lines(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, sql)
        .await
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

const PARTITIONS: &str = "SELECT 'jh0', id FROM jh0 UNION ALL SELECT 'jh1', id FROM jh1 \
                          UNION ALL SELECT 'jh2', id FROM jh2 UNION ALL SELECT 'jh3', id FROM jh3 \
                          ORDER BY 2";

#[tokio::test]
async fn a_lookup_by_a_json_hash_key_finds_the_rows_an_earlier_release_routed() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    assert_eq!(
        lines(&mut root, PARTITIONS).await,
        [
            "jh3|1", "jh3|2", "jh3|3", "jh3|4", "jh2|5", "jh1|6", "jh3|7", "jh0|8"
        ]
    );
    // Each document, spelled another way than it was written, finds its row.
    for (spelling, id) in [
        (r#"{ "a" : 1 }"#, "1"),
        (r#"{"a":1,"b":2}"#, "2"),
        ("[1,2,3]", "3"),
        (r#""text""#, "4"),
        (r#"{"k": 2}"#, "5"),
        ("12", "6"),
        (r#"{"n":{"x":[1,{"y":null}]}}"#, "7"),
        (" true ", "8"),
    ] {
        assert_eq!(
            lines(
                &mut root,
                &format!("SELECT id FROM jh WHERE j = '{spelling}'")
            )
            .await,
            [id],
            "{spelling}"
        );
    }
    // A new row spelling an old document lands beside it, and keeps its text.
    ok(&mut root, r#"INSERT INTO jh VALUES (9, '{"b":2, "a":1}')"#).await;
    assert_eq!(
        lines(
            &mut root,
            "SELECT id, j FROM jh3 WHERE id IN (2, 9) ORDER BY id"
        )
        .await,
        [r#"2|{"a": 1, "b": 2}"#, r#"9|{"b":2, "a":1}"#]
    );
    assert_eq!(
        lines(
            &mut root,
            r#"SELECT id FROM jh WHERE j = '{"a": 1, "b": 2}' ORDER BY id"#
        )
        .await,
        ["2", "9"]
    );
    ok(&mut root, r#"DELETE FROM jh WHERE j = '{"b": 2, "a": 1}'"#).await;
    assert_eq!(lines(&mut root, "SELECT count(*) FROM jh").await, ["7"]);
}

#[tokio::test]
async fn an_incremental_view_an_earlier_release_filled_drops_the_rows_its_base_rows_left() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    ok(&mut root, r#"UPDATE jm SET b = '{"a": 5}' WHERE id = 1"#).await;
    ok(&mut root, "DELETE FROM jm WHERE id = 2").await;
    ok(
        &mut root,
        r#"INSERT INTO jm VALUES (4, '{"q": [1,  2]}', '{"q": [1,  2]}')"#,
    )
    .await;
    // One view row per base row: the old rows of 1 and 2 are gone, 3 is as it was written.
    assert_eq!(
        lines(&mut root, "SELECT id, j, b, jb, ba FROM jmv ORDER BY id").await,
        [
            r#"1|{"a": 1}|{"a": 5}|{"a": 1}|5"#,
            "3|[1, 2]|[1, 2]|[1, 2]|-",
            r#"4|{"q": [1,  2]}|{"q": [1, 2]}|{"q": [1, 2]}|-"#,
        ]
    );
    // What the view holds is what its body gives now, value for value.
    assert_eq!(
        lines(
            &mut root,
            "SELECT count(*) FROM jmv v JOIN (SELECT id, j, b, CAST(j AS JSONB) AS jb, \
             json_build_object('id', id, 'j', j) AS o, b -> 'a' AS ba FROM jm) n \
             ON v.id = n.id AND v.j = n.j AND v.b = n.b AND v.jb = n.jb AND v.o = n.o \
             AND v.ba IS NOT DISTINCT FROM n.ba"
        )
        .await,
        ["3"]
    );
    ok(&mut root, "DELETE FROM jm").await;
    assert!(lines(&mut root, "SELECT id FROM jmv").await.is_empty());
}

#[tokio::test]
async fn an_index_an_earlier_release_keyed_by_json_text_answers_as_a_scan_until_reindex() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    // Each lookup finds what a scan finds, though the index holds the old text for these rows: an
    // index whose key or predicate reads such text is not used until it is rebuilt.
    for (sql, index, rows) in [
        (
            r#"SELECT id FROM jm WHERE CAST(json_build_object('id', id) AS TEXT) = '{"id" : 1}'"#,
            "jm_obj",
            vec!["1"],
        ),
        (
            r#"SELECT id FROM u WHERE CAST(json_build_object('k', k) AS TEXT) = '{"k" : 1}'"#,
            "u_obj",
            vec!["1"],
        ),
        (
            "SELECT id FROM u WHERE CAST(s AS JSON) ->> 'e' = '1e2'",
            "u_cast",
            vec!["1"],
        ),
        (
            r#"SELECT id FROM u WHERE s = '{"e": 1e2}' AND CAST(json_build_object('k', k) AS TEXT) <> '{"k": 1}'"#,
            "u_part",
            vec!["1"],
        ),
    ] {
        let plan = lines(&mut root, &format!("EXPLAIN {sql}")).await.join("\n");
        assert!(!plan.contains(index), "{sql}\n{plan}");
        assert_eq!(lines(&mut root, sql).await, rows, "{sql}");
    }
    // The unique indexes hold their keys as the rows give them now.
    refused(&mut root, r#"INSERT INTO u VALUES (3, 1, '"x"')"#, "23505").await;
    refused(
        &mut root,
        r#"INSERT INTO u VALUES (3, 3, '{"e": 1e2}')"#,
        "23505",
    )
    .await;
    ok(&mut root, r#"INSERT INTO u VALUES (3, 3, '{"e": 3}')"#).await;
    refused(&mut root, "UPDATE u SET k = 2 WHERE id = 3", "23505").await;
    // REINDEX rebuilds each index from its rows; then it is used again and still unique.
    for index in ["jm_obj", "u_obj", "u_cast", "u_part"] {
        ok(&mut root, &format!("REINDEX INDEX {index}")).await;
    }
    for (sql, index, rows) in [
        (
            r#"SELECT id FROM jm WHERE CAST(json_build_object('id', id) AS TEXT) = '{"id" : 1}'"#,
            "jm_obj",
            vec!["1"],
        ),
        (
            r#"SELECT id FROM u WHERE CAST(json_build_object('k', k) AS TEXT) = '{"k" : 1}'"#,
            "u_obj",
            vec!["1"],
        ),
        (
            "SELECT id FROM u WHERE CAST(s AS JSON) ->> 'e' = '1e2'",
            "u_cast",
            vec!["1"],
        ),
    ] {
        let plan = lines(&mut root, &format!("EXPLAIN {sql}")).await.join("\n");
        assert!(plan.contains(index), "{sql}\n{plan}");
        assert_eq!(lines(&mut root, sql).await, rows, "{sql}");
    }
    refused(&mut root, r#"INSERT INTO u VALUES (4, 1, '"y"')"#, "23505").await;
    refused(
        &mut root,
        r#"INSERT INTO u VALUES (4, 4, '{"e": 1e2}')"#,
        "23505",
    )
    .await;
    ok(&mut root, "REINDEX TABLE u").await;
    // An index this release builds over such text is used at once.
    ok(
        &mut root,
        "CREATE INDEX jm_new ON jm ((CAST(json_build_object('n', id) AS TEXT)))",
    )
    .await;
    let plan = lines(
        &mut root,
        r#"EXPLAIN SELECT id FROM jm WHERE CAST(json_build_object('n', id) AS TEXT) = '{"n" : 3}'"#,
    )
    .await
    .join("\n");
    assert!(plan.contains("jm_new"), "{plan}");
}

#[tokio::test]
async fn an_index_over_json_text_in_a_new_database_is_used_and_unique() {
    let mut db = wire_session::Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE n (id INT, k INT, s TEXT)",
        r#"INSERT INTO n VALUES (1, 1, '{"e": 1e2}')"#,
        "CREATE UNIQUE INDEX n_obj ON n ((CAST(json_build_object('k', k) AS TEXT)))",
        "CREATE INDEX n_cast ON n ((CAST(s AS JSON) ->> 'e'))",
    ] {
        ok(root, sql).await;
    }
    for (sql, index) in [
        (
            r#"SELECT id FROM n WHERE CAST(json_build_object('k', k) AS TEXT) = '{"k" : 1}'"#,
            "n_obj",
        ),
        (
            "SELECT id FROM n WHERE CAST(s AS JSON) ->> 'e' = '1e2'",
            "n_cast",
        ),
    ] {
        let plan = lines(root, &format!("EXPLAIN {sql}")).await.join("\n");
        assert!(plan.contains(index), "{sql}\n{plan}");
        assert_eq!(lines(root, sql).await, ["1"], "{sql}");
    }
    refused(root, r#"INSERT INTO n VALUES (2, 1, '"x"')"#, "23505").await;
}

#[tokio::test]
async fn a_composite_value_an_earlier_release_wrote_keeps_its_unique_key() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    // The json field is written as the jsonb value it spells, as that release wrote it, so another
    // spelling is the same composite value to DISTINCT, GROUP BY and the unique index.
    refused(
        &mut root,
        r#"INSERT INTO ct VALUES (2, '(1,"{ ""a"" : 2, ""b"" : 1 }")')"#,
        "23505",
    )
    .await;
    ok(
        &mut root,
        r#"INSERT INTO ct VALUES (2, '(2,"{ ""a"" : 2, ""b"" : 1 }")')"#,
    )
    .await;
    assert_eq!(
        lines(&mut root, "SELECT id, c FROM ct ORDER BY id").await,
        [
            r#"1|(1,"{""a"": 2, ""b"": 1}")"#,
            r#"2|(2,"{""a"": 2, ""b"": 1}")"#
        ]
    );
    assert_eq!(
        lines(&mut root, "SELECT count(DISTINCT (c).j) FROM ct").await,
        ["1"]
    );
}

#[tokio::test]
async fn a_list_partition_an_earlier_release_routed_by_json_text_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let engine = legacy_engine(dir.path());
    let mut root = open(&engine, ROOT).await;
    // Every query on the parent reads every partition such a key could route to, so the old rows
    // are found; a new row is routed by the text its key gives now, which the bound written in the
    // old layout no longer names, so it goes to the default partition.
    assert_eq!(
        lines(&mut root, "SELECT k FROM pe WHERE k = 1").await,
        ["1"]
    );
    ok(&mut root, "INSERT INTO pe VALUES (1)").await;
    assert_eq!(
        lines(
            &mut root,
            "SELECT 'pe1', k FROM pe1 UNION ALL SELECT 'pe_d', k FROM pe_d ORDER BY 1, 2"
        )
        .await,
        ["pe1|1", "pe_d|1", "pe_d|2"]
    );
    assert_eq!(
        lines(
            &mut root,
            r#"SELECT count(*) FROM pe WHERE CAST(json_build_object('k', k) AS TEXT) = '{"k" : 1}'"#
        )
        .await,
        ["2"]
    );
}
