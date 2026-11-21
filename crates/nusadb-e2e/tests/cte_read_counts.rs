//! How a CTE runs follows how many times the query reads it: read once, it is inlined into the
//! place that reads it; read more than once, it is computed once and its rows shared; never read,
//! it does not run, unless it writes, which it then does once.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok, one};

/// `n` CTEs, the first over `t`, each later one reading the one before `reads` times.
fn chain(n: usize, reads: usize) -> String {
    (0..n)
        .map(|i| {
            if i == 0 {
                "c0 AS (SELECT a FROM t)".to_owned()
            } else {
                let from = (0..reads)
                    .map(|r| format!("c{} AS x{r}", i - 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let same = (1..reads)
                    .map(|r| format!(" AND x0.a = x{r}.a"))
                    .collect::<Vec<_>>()
                    .concat();
                format!("c{i} AS (SELECT x0.a FROM {from} WHERE true{same})")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A CTE read several times by each next one is computed once: the chain answers at once, where
/// copying every earlier body into each reference would grow as the reads to the power of the
/// length.
#[tokio::test]
async fn a_cte_read_more_than_once_is_computed_once() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (a INT)").await;
    ok(root, "INSERT INTO t VALUES (1), (2)").await;
    for (n, reads) in [(14, 3), (40, 2), (200, 2)] {
        let started = std::time::Instant::now();
        assert_eq!(
            one(
                root,
                &format!("WITH {} SELECT count(*) FROM c{}", chain(n, reads), n - 1)
            )
            .await,
            "2",
            "{n} x {reads}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{n} x {reads}: {:?}",
            started.elapsed()
        );
    }
    // Every reference reads the same rows: a volatile body runs once.
    let rows = ok(
        root,
        "WITH r AS (SELECT random() AS v) SELECT count(DISTINCT x.v) FROM r x, r y WHERE x.v = y.v",
    )
    .await;
    assert_eq!(rows[0][0].as_deref(), Some("1"));
    ok(root, "CREATE SEQUENCE s").await;
    assert_eq!(
        one(
            root,
            "WITH n AS (SELECT nextval('s') AS v) SELECT count(*) FROM n x \
             WHERE x.v IN (SELECT v FROM n)"
        )
        .await,
        "1"
    );
    assert_eq!(one(root, "SELECT nextval('s')").await, "2");
    // And so do the branches of a set operation.
    assert_eq!(
        one(
            root,
            "SELECT count(DISTINCT v) FROM (WITH r AS (SELECT random() AS v) \
             SELECT v FROM r UNION ALL SELECT v FROM r) s"
        )
        .await,
        "1"
    );
}

/// A CTE nothing reads does not run, however many CTEs come before it; one that writes runs once.
#[tokio::test]
async fn a_cte_nothing_reads_does_not_run() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (a INT)").await;
    ok(root, "INSERT INTO t VALUES (1)").await;
    ok(root, "CREATE TABLE side (a INT)").await;
    ok(
        root,
        "CREATE FUNCTION touch() RETURNS INT LANGUAGE nusascript AS $$BEGIN \
         INSERT INTO side VALUES (1); RETURN 1; END$$",
    )
    .await;
    for n in [2, 20, 100] {
        let earlier = (0..n)
            .map(|i| {
                if i == 0 {
                    "c0 AS (SELECT a FROM t)".to_owned()
                } else {
                    format!("c{i} AS (SELECT a FROM c{})", i - 1)
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            one(
                root,
                &format!(
                    "WITH {earlier}, unread AS (SELECT touch() AS a FROM c{}) \
                     SELECT count(*) FROM c0",
                    n - 1
                )
            )
            .await,
            "1"
        );
    }
    // Asked to be computed once, a CTE nothing reads still does not run.
    assert_eq!(
        one(
            root,
            "WITH unread AS MATERIALIZED (SELECT touch() AS a FROM t) SELECT count(*) FROM t"
        )
        .await,
        "1"
    );
    assert_eq!(one(root, "SELECT count(*) FROM side").await, "0");
    ok(
        root,
        "WITH w AS (INSERT INTO side VALUES (2) RETURNING a) SELECT count(*) FROM t",
    )
    .await;
    assert_eq!(one(root, "SELECT count(*) FROM side").await, "1");
}

/// A chain of CTEs each read once is inlined past sixteen of them: the query runs no CTE on its
/// own first, so a filter on the last reaches the table.
#[tokio::test]
async fn a_chain_of_ctes_read_once_is_inlined() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (a INT)").await;
    ok(
        root,
        "INSERT INTO t SELECT g FROM generate_series(1, 100) AS g",
    )
    .await;
    let with = (0..20)
        .map(|i| {
            if i == 0 {
                "c0 AS (SELECT a FROM t)".to_owned()
            } else {
                format!("c{i} AS (SELECT a FROM c{})", i - 1)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!("WITH {with} SELECT a FROM c19 WHERE a = 42");
    assert_eq!(one(root, &query).await, "42");
    let plan = ok(root, &format!("EXPLAIN {query}")).await;
    let text = plan
        .iter()
        .filter_map(|row| row[0].clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("WithMaterialized"), "{text}");
}

/// `AS MATERIALIZED` computes a CTE once even when it is read once, and `AS NOT MATERIALIZED`
/// inlines one read twice, unless its body is volatile: the rows are the same either way.
#[tokio::test]
async fn the_materialized_hints_choose_how_a_cte_runs() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (a INT)").await;
    ok(
        root,
        "INSERT INTO t SELECT g FROM generate_series(1, 10) AS g",
    )
    .await;
    let explained = async |conn: &mut wire_session::Conn, sql: &str| {
        ok(conn, &format!("EXPLAIN {sql}"))
            .await
            .iter()
            .filter_map(|row| row[0].clone())
            .collect::<Vec<_>>()
            .join("\n")
    };
    for (sql, computed_once) in [
        (
            "WITH c AS MATERIALIZED (SELECT a FROM t) SELECT a FROM c WHERE a = 4",
            true,
        ),
        (
            "WITH c AS (SELECT a FROM t) SELECT x.a FROM c x, c y WHERE x.a = y.a AND x.a = 4",
            true,
        ),
        (
            "WITH c AS NOT MATERIALIZED (SELECT a FROM t) \
             SELECT x.a FROM c x, c y WHERE x.a = y.a AND x.a = 4",
            false,
        ),
    ] {
        assert_eq!(one(root, sql).await, "4", "{sql}");
        let plan = explained(root, sql).await;
        assert_eq!(
            plan.contains("WithMaterialized"),
            computed_once,
            "{sql}\n{plan}"
        );
        // A CTE that only reads is never labelled as one that writes.
        assert!(!plan.contains("WithModifying"), "{sql}\n{plan}");
    }
    assert_eq!(
        one(
            root,
            "WITH r AS NOT MATERIALIZED (SELECT random() AS v) \
             SELECT count(DISTINCT x.v) FROM r x, r y WHERE x.v = y.v"
        )
        .await,
        "1"
    );
}

/// A CTE computed once is read with its own columns wherever it is read: by the query, by a scalar
/// subquery and by a subquery under `IN`, whichever of its columns each one takes.
#[tokio::test]
async fn a_cte_computed_once_reads_the_same_columns_everywhere() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE ct (id INT, grp INT, v INT)").await;
    ok(
        root,
        "INSERT INTO ct SELECT g, g % 5, g * 3 FROM generate_series(1, 200) AS g",
    )
    .await;
    assert_eq!(
        one(
            root,
            "WITH a AS (SELECT grp, count(*) AS n FROM ct GROUP BY grp) \
             SELECT grp || ',' || n || ',' || (SELECT sum(n) FROM a) FROM a WHERE grp = 2",
        )
        .await,
        "2,40,200"
    );
    assert_eq!(
        one(
            root,
            "WITH a AS (SELECT grp, v FROM ct WHERE id <= 4) \
             SELECT (SELECT max(v) FROM a) || ',' || (SELECT max(grp) FROM a) || ',' || count(*) \
             FROM a WHERE v IN (SELECT v FROM a)",
        )
        .await,
        "12,4,4"
    );
}

/// A CTE computed once may read a recursive CTE declared before it: it is computed after it.
#[tokio::test]
async fn ctes_computed_before_the_query_run_in_the_order_they_are_declared() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    assert_eq!(
        one(
            root,
            "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 50), \
             u AS (SELECT n FROM t WHERE n % 7 = 0) \
             SELECT count(*) || ',' || sum(a.n) FROM u AS a, u AS b",
        )
        .await,
        "49,1372"
    );
    assert_eq!(
        one(
            root,
            "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 50), \
             u AS MATERIALIZED (SELECT n FROM t) \
             SELECT (SELECT max(n) FROM u) || ',' || count(*) FROM u",
        )
        .await,
        "50,50"
    );
}

/// A recursion that makes no progress toward a base case is refused once its result passes the
/// work memory (`53200`), long before the round backstop, and the session goes on.
#[tokio::test]
async fn a_recursion_that_never_ends_is_refused_at_the_work_memory() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE users (id INT)").await;
    ok(root, "INSERT INTO users VALUES (1), (2), (3)").await;
    ok(root, "SET work_mem = '1MB'").await;
    wire_session::refused(
        root,
        "WITH RECURSIVE r AS (SELECT id FROM users UNION ALL SELECT id FROM r) SELECT count(*) FROM r",
        "53200",
    )
    .await;
    assert_eq!(one(root, "SELECT 1").await, "1");
}
