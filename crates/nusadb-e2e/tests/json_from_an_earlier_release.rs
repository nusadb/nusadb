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
//! A `json` value now keeps its text, but a row that release routed is still found by a lookup
//! that prunes to one partition, a row it wrote into the view is still the one maintenance
//! removes when its base row changes, and a composite value it wrote keeps its unique key.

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
