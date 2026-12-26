//! `SERIALIZABLE` over the wire when the reads go through an index. Two sessions each read what the
//! other then writes, through a point lookup, an empty lookup, a range, an ordered `LIMIT`, the inner
//! side of a join, an `IN` list, `= ANY`, a primary key or a correlated subquery, and one of them
//! must fail with `40001`, as it does when the same reads scan the table. A `TRUNCATE` of a table
//! read counts as a write of what was read. Disjoint keys commit, and `READ COMMITTED` and
//! `REPEATABLE READ` are unchanged.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, open, run};

const SERIALIZATION_FAILURE: &str = "40001";

async fn setup(root: &mut Conn) {
    for sql in [
        "CREATE TABLE big (id INT PRIMARY KEY, k INT)",
        "INSERT INTO big SELECT g, g % 500 FROM generate_series(1, 30000) g",
        "CREATE INDEX big_k ON big (k)",
        "CREATE TABLE small (id INT PRIMARY KEY, k INT)",
        "INSERT INTO small VALUES (1, 777777), (2, 888888)",
        "ANALYZE",
    ] {
        ok(root, sql).await;
    }
}

/// The `EXPLAIN` lines of `sql`, trimmed.
async fn plan(conn: &mut Conn, sql: &str) -> Vec<String> {
    ok(conn, &format!("EXPLAIN {sql}"))
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default().trim().to_owned())
        .collect()
}

/// The two-session history: both begin at `level`, `x` runs `x_read`, `y` runs `y_read`, `x` runs
/// `x_write`, `y` runs `y_write`, `x` commits, `y` commits. Returns the SQLSTATE each session failed
/// with, if any; a session stops at its first failure.
async fn history(
    db: &Db,
    level: &str,
    [x_read, y_read, x_write, y_write]: [&str; 4],
) -> (Option<String>, Option<String>) {
    let mut x = open(&db.engine, wire_session::ROOT).await;
    let mut y = open(&db.engine, wire_session::ROOT).await;
    let begin = format!("BEGIN ISOLATION LEVEL {level}");
    ok(&mut x, &begin).await;
    ok(&mut y, &begin).await;
    let mut failed: [Option<String>; 2] = [None, None];
    for (who, sql) in [
        (0, x_read),
        (1, y_read),
        (0, x_write),
        (1, y_write),
        (0, "COMMIT"),
        (1, "COMMIT"),
    ] {
        if failed[who].is_some() {
            continue;
        }
        let conn = if who == 0 { &mut x } else { &mut y };
        if let Err(code) = run(conn, sql).await {
            failed[who] = Some(code);
        }
    }
    for conn in [&mut x, &mut y] {
        let _ = run(conn, "ROLLBACK").await;
    }
    failed.into()
}

/// Check `history` on a fresh database at every level: one session fails with `40001` under
/// `SERIALIZABLE`, both commit under the other two. `uses` is a line `x_read`'s plan must hold, so
/// the case really reads through the index.
async fn write_skew_is_refused(steps: [&str; 4], uses: &str) {
    for level in ["SERIALIZABLE", "REPEATABLE READ", "READ COMMITTED"] {
        let mut db = Db::new().await;
        setup(&mut db.root).await;
        let lines = plan(&mut db.root, steps[0]).await;
        assert!(
            lines.iter().any(|l| l.starts_with(uses)),
            "{}: {lines:?}",
            steps[0]
        );
        let outcome = history(&db, level, steps).await;
        if level == "SERIALIZABLE" {
            let failures = [&outcome.0, &outcome.1]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(
                failures,
                vec![SERIALIZATION_FAILURE],
                "{steps:?}: exactly one session must fail with 40001"
            );
        } else {
            assert_eq!(outcome, (None, None), "{level}: {steps:?}");
        }
    }
}

#[tokio::test]
async fn an_empty_index_lookup_is_a_read_of_its_key() {
    write_skew_is_refused(
        [
            "SELECT count(*) FROM big WHERE k = 777777",
            "SELECT count(*) FROM big WHERE k = 888888",
            "INSERT INTO big VALUES (40001, 888888)",
            "INSERT INTO big VALUES (40002, 777777)",
        ],
        "IndexScan: big using big_k",
    )
    .await;
}

#[tokio::test]
async fn an_index_lookup_that_found_rows_is_a_read_of_its_key() {
    write_skew_is_refused(
        [
            "SELECT count(*) FROM big WHERE k = 10",
            "SELECT count(*) FROM big WHERE k = 20",
            "INSERT INTO big VALUES (40001, 20)",
            "INSERT INTO big VALUES (40002, 10)",
        ],
        "IndexScan: big using big_k",
    )
    .await;
}

#[tokio::test]
async fn an_index_range_is_a_read_of_the_whole_range() {
    write_skew_is_refused(
        [
            "SELECT count(*) FROM big WHERE k BETWEEN 1000 AND 1999",
            "SELECT count(*) FROM big WHERE k BETWEEN 2000 AND 2999",
            "INSERT INTO big VALUES (40001, 2500)",
            "INSERT INTO big VALUES (40002, 1500)",
        ],
        "IndexScan: big using big_k",
    )
    .await;
}

#[tokio::test]
async fn an_ordered_limit_is_a_read_up_to_where_it_stopped() {
    write_skew_is_refused(
        [
            "SELECT id FROM big ORDER BY id LIMIT 1",
            "SELECT id FROM big ORDER BY id DESC LIMIT 1",
            "INSERT INTO big VALUES (40001, 1)",
            "INSERT INTO big VALUES (0, 1)",
        ],
        "IndexScan: big using big_pkey",
    )
    .await;
}

#[tokio::test]
async fn the_inner_side_of_a_join_is_a_read_of_each_key_looked_up() {
    write_skew_is_refused(
        [
            "SELECT count(*) FROM small s JOIN big b ON b.k = s.k WHERE s.id = 1",
            "SELECT count(*) FROM small s JOIN big b ON b.k = s.k WHERE s.id = 2",
            "INSERT INTO big VALUES (40001, 888888)",
            "INSERT INTO big VALUES (40002, 777777)",
        ],
        "IndexScan: big using big_k (keys from the other side)",
    )
    .await;
}

#[tokio::test]
async fn an_in_list_is_a_read_of_each_key() {
    write_skew_is_refused(
        [
            "SELECT count(*) FROM big WHERE k IN (777777, 777778)",
            "SELECT count(*) FROM big WHERE k IN (888888, 888889)",
            "INSERT INTO big VALUES (40001, 888889)",
            "INSERT INTO big VALUES (40002, 777778)",
        ],
        "IndexScan: big using big_k (2 keys)",
    )
    .await;
}

#[tokio::test]
async fn an_any_array_is_a_read_of_each_key() {
    write_skew_is_refused(
        [
            "SELECT count(*) FROM big WHERE k = ANY(ARRAY[777777, 777778])",
            "SELECT count(*) FROM big WHERE k = ANY(ARRAY[888888, 888889])",
            "INSERT INTO big VALUES (40001, 888889)",
            "INSERT INTO big VALUES (40002, 777778)",
        ],
        "IndexScan: big using big_k (2 keys)",
    )
    .await;
}

#[tokio::test]
async fn a_primary_key_lookup_is_a_read_of_its_key() {
    write_skew_is_refused(
        [
            "SELECT k FROM big WHERE id = 50001",
            "SELECT k FROM big WHERE id = 50002",
            "INSERT INTO big VALUES (50002, 1)",
            "INSERT INTO big VALUES (50001, 1)",
        ],
        "IndexScan: big using big_pkey",
    )
    .await;
}

#[tokio::test]
async fn a_correlated_subquery_lookup_is_a_read_of_its_key() {
    write_skew_is_refused(
        [
            "SELECT s.id FROM small s WHERE s.id = 1 AND NOT EXISTS \
             (SELECT 1 FROM big b WHERE b.k = s.k)",
            "SELECT s.id FROM small s WHERE s.id = 2 AND NOT EXISTS \
             (SELECT 1 FROM big b WHERE b.k = s.k)",
            "INSERT INTO big VALUES (40001, 888888)",
            "INSERT INTO big VALUES (40002, 777777)",
        ],
        "SubPlan (for each outer row)",
    )
    .await;
}

#[tokio::test]
async fn doctors_cannot_both_sign_up_for_an_empty_shift() {
    // At most one doctor per shift: each checks the shift through the index, finds it empty, and
    // signs up. Both checks read the same key, so the second sign-up to commit is refused.
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    for sql in [
        "CREATE TABLE oncall (shift INT, doctor TEXT)",
        "INSERT INTO oncall SELECT g % 100, 'd' || g FROM generate_series(1, 5000) g",
        "CREATE INDEX oncall_shift ON oncall (shift)",
        "ANALYZE oncall",
    ] {
        ok(&mut db.root, sql).await;
    }
    let check = "SELECT count(*) FROM oncall WHERE shift = 500";
    assert!(
        plan(&mut db.root, check)
            .await
            .iter()
            .any(|l| l.starts_with("IndexScan: oncall using oncall_shift"))
    );
    let outcome = history(
        &db,
        "SERIALIZABLE",
        [
            check,
            check,
            "INSERT INTO oncall VALUES (500, 'alice')",
            "INSERT INTO oncall VALUES (500, 'bob')",
        ],
    )
    .await;
    assert_eq!(outcome, (None, Some(SERIALIZATION_FAILURE.to_owned())));
    assert_eq!(
        ok(&mut db.root, check).await,
        vec![vec![Some("1".to_owned())]]
    );
}

/// `TRUNCATE` empties its table by dropping and recreating it. Committed after another session read
/// the table, through an index or in full, it is a write of every row that session read, as a
/// `DELETE` of them would be.
#[tokio::test]
async fn truncate_after_a_read_is_a_write_of_what_was_read() {
    for (y_read, uses) in [
        (
            "SELECT count(*) FROM big WHERE k = 10",
            "IndexScan: big using big_k",
        ),
        ("SELECT count(*) FROM big", "SeqScan: big"),
    ] {
        let mut db = Db::new().await;
        setup(&mut db.root).await;
        let lines = plan(&mut db.root, y_read).await;
        assert!(
            lines.iter().any(|l| l.starts_with(uses)),
            "{y_read}: {lines:?}"
        );
        write_skew_is_refused(
            [
                "SELECT count(*) FROM small",
                y_read,
                "TRUNCATE big",
                "INSERT INTO small VALUES (3, 1)",
            ],
            "SeqScan: small",
        )
        .await;
    }
}

/// Run `script` in one session on a fresh database, then `ROLLBACK` whatever is left open.
/// Returns the SQLSTATE of the first statement refused, if any.
async fn first_refusal(script: &[&str]) -> Option<String> {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    let mut conn = open(&db.engine, wire_session::ROOT).await;
    let mut refused = None;
    for sql in script {
        if let Err(code) = run(&mut conn, sql).await {
            refused = Some(format!("{sql}: {code}"));
            break;
        }
    }
    let _ = run(&mut conn, "ROLLBACK").await;
    refused
}

/// A table a `SERIALIZABLE` transaction created and read, then lost again to `ROLLBACK TO
/// SAVEPOINT`, nested or not, ordinary or temporary, is no conflict at `COMMIT`; nor is a table it
/// read and then emptied itself.
#[tokio::test]
async fn tables_created_and_lost_again_or_emptied_by_the_reader_commit() {
    let scripts: [&[&str]; 4] = [
        &[
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "SAVEPOINT a",
            "CREATE TABLE sp_tmp (x INT)",
            "SELECT * FROM sp_tmp",
            "ROLLBACK TO SAVEPOINT a",
            "INSERT INTO small VALUES (3, 3)",
            "COMMIT",
        ],
        &[
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "SAVEPOINT a",
            "CREATE TEMP TABLE sp_tmp (x INT)",
            "SELECT * FROM sp_tmp",
            "ROLLBACK TO SAVEPOINT a",
            "INSERT INTO small VALUES (3, 3)",
            "COMMIT",
        ],
        &[
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "SAVEPOINT a",
            "CREATE TABLE n1 (x INT)",
            "CREATE INDEX n1_x ON n1 (x)",
            "SELECT * FROM n1 WHERE x = 1",
            "SAVEPOINT b",
            "CREATE TEMP TABLE n2 (x INT)",
            "SELECT * FROM n2",
            "ROLLBACK TO SAVEPOINT b",
            "ROLLBACK TO SAVEPOINT a",
            "INSERT INTO small VALUES (3, 3)",
            "COMMIT",
        ],
        &[
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "SELECT count(*) FROM small",
            "SELECT count(*) FROM big WHERE k = 10",
            "TRUNCATE small",
            "TRUNCATE big",
            "INSERT INTO small VALUES (9, 9)",
            "COMMIT",
        ],
    ];
    for script in scripts {
        assert_eq!(first_refusal(script).await, None, "{script:?}");
    }
}

#[tokio::test]
async fn disjoint_keys_in_one_index_commit() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    let outcome = history(
        &db,
        "SERIALIZABLE",
        [
            "SELECT count(*) FROM big WHERE k = 777777",
            "SELECT count(*) FROM big WHERE k = 888888",
            "INSERT INTO big VALUES (40001, 555555)",
            "INSERT INTO big VALUES (40002, 666666)",
        ],
    )
    .await;
    assert_eq!(outcome, (None, None));
}
