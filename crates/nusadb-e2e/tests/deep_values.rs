//! Values with a grammar of their own (a `tsquery`, a `jsonpath` filter, a NusaScript body), long
//! chains of CTEs, a FROM clause joining many relations and a `WHERE` that is never true: each is
//! answered, or refused with `54001` past the depth its stack or its bound allows, and the session
//! goes on.
//!
//! The server runs in the test's own process, so these tests also show that no statement here
//! runs its thread out of stack: one that did would end the test run.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused, run_as};

/// How a CTE chain's next body reads the one before it, by that one's number.
type Next = fn(usize) -> String;

/// `n` copies of `item` joined by `sep`.
fn chain(n: usize, sep: &str, item: &str) -> String {
    std::iter::repeat_n(item, n).collect::<Vec<_>>().join(sep)
}

/// `1` when `predicate` holds, else `0`: the boolean's text form is not what is under test.
async fn holds(conn: &mut Conn, predicate: &str) -> String {
    one(
        conn,
        &format!("SELECT CASE WHEN {predicate} THEN 1 ELSE 0 END"),
    )
    .await
}

/// The same statement is refused with `code` over both protocols.
async fn refused_both_ways(conn: &mut Conn, sql: &str, code: &str) {
    refused(conn, sql, code).await;
    match run_as(conn, sql, true).await {
        Err(got) => assert_eq!(got, code, "`{}` over the extended protocol", &sql[..60]),
        Ok(rows) => panic!("extended `{}` should be refused, got {rows:?}", &sql[..60]),
    }
}

/// A `tsquery` chain of one operator of any length is one node; a lexeme in any number of
/// parentheses is the lexeme; a query nested deeper than the engine walks is `54001`.
#[tokio::test]
async fn long_tsquery_chains_are_answered_and_deep_nesting_is_refused() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    let n = 10_000;
    for (sep, matched) in [(" & ", "1"), (" | ", "1"), (" <-> ", "0")] {
        let text = chain(n, sep, "a");
        // `'a'` and the separator between each pair.
        let rendered = 3 * n + sep.len() * (n - 1);
        assert_eq!(
            one(root, &format!("SELECT length(('{text}'::tsquery)::text)")).await,
            rendered.to_string()
        );
        assert_eq!(
            holds(
                root,
                &format!("to_tsvector('simple', 'a') @@ '{text}'::tsquery")
            )
            .await,
            matched,
            "{sep}"
        );
        assert_eq!(
            one(root, &format!("SELECT numnode('{text}'::tsquery)")).await,
            (2 * n - 1).to_string()
        );
        one(
            root,
            &format!("SELECT ts_rank(to_tsvector('simple', 'a b'), '{text}'::tsquery)"),
        )
        .await;
        one(
            root,
            &format!("SELECT ts_rank_cd(to_tsvector('simple', 'a b'), '{text}'::tsquery)"),
        )
        .await;
    }
    // The dictionary paths over many words.
    let words = chain(100_000, " ", "word");
    one(
        root,
        &format!("SELECT length(plainto_tsquery('simple', '{words}')::text)"),
    )
    .await;
    one(
        root,
        &format!("SELECT length(phraseto_tsquery('simple', '{words}')::text)"),
    )
    .await;
    assert_eq!(
        one(
            root,
            &format!(
                "SELECT length(to_tsquery('simple', '{}')::text)",
                chain(n, " & ", "a")
            )
        )
        .await,
        (6 * n - 3).to_string()
    );
    // Parentheses are grouping, not nesting.
    assert_eq!(
        one(
            root,
            &format!(
                "SELECT '{}a{}'::tsquery",
                "(".repeat(5000),
                ")".repeat(5000)
            )
        )
        .await,
        "'a'"
    );
    // Nesting is bounded at 100 operators one under another.
    assert_eq!(
        one(root, &format!("SELECT '{}a'::tsquery", "!".repeat(100))).await,
        format!("{}'a'", "!".repeat(100))
    );
    for deep in [
        format!("SELECT '{}a'::tsquery", "!".repeat(101)),
        format!("SELECT '{}a'::tsquery", "!".repeat(10_000)),
        format!("SELECT to_tsquery('simple', '{}a')", "!".repeat(10_000)),
        format!(
            "SELECT to_tsvector('a') @@ '{}a'::tsquery",
            "!".repeat(10_000)
        ),
        format!(
            "SELECT '{}a{}'::tsquery",
            (0..101)
                .map(|i| if i % 2 == 0 { "a & (" } else { "a | (" })
                .collect::<String>(),
            ")".repeat(101)
        ),
    ] {
        refused_both_ways(root, &deep, "54001").await;
    }
    assert_eq!(one(root, "SELECT 1").await, "1");
}

/// A `jsonpath` filter's `&&`/`||` chain of any length is one node; a filter nested deeper than
/// the engine walks is `54001`.
#[tokio::test]
async fn long_jsonpath_chains_are_answered_and_deep_nesting_is_refused() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    let n = 10_000;
    let ands = chain(n, " && ", "@ > 0");
    assert_eq!(
        holds(
            root,
            &format!("jsonb_path_exists('[1]', '$[*] ? ({ands})')")
        )
        .await,
        "1"
    );
    let ors = chain(n, " || ", "@ > 5");
    assert_eq!(
        holds(root, &format!("jsonb_path_exists('[1]', '$[*] ? ({ors})')")).await,
        "0"
    );
    assert_eq!(
        holds(
            root,
            &format!("'1'::jsonb @@ '{}'", chain(n, " && ", "$ > 0"))
        )
        .await,
        "1"
    );
    assert_eq!(
        one(
            root,
            &format!("SELECT jsonb_path_query('[1, 2]', '$[*] ? ({ands})')")
        )
        .await,
        "1"
    );
    // A thousand `!(` are two thousand levels, the most that is walked.
    assert_eq!(
        holds(
            root,
            &format!(
                "jsonb_path_exists('[1]', '$[*] ? ({}@ > 0{})')",
                "!(".repeat(1000),
                ")".repeat(1000)
            )
        )
        .await,
        "1"
    );
    for deep in [
        format!(
            "SELECT jsonb_path_exists('[1]', '$ ? ({}@ > 0{})')",
            "!(".repeat(1001),
            ")".repeat(1001)
        ),
        format!(
            "SELECT jsonb_path_exists('[1]', '$ ? ({}@ > 0{})')",
            "!(".repeat(10_000),
            ")".repeat(10_000)
        ),
        format!(
            "SELECT jsonb_path_query('[1]', '$[*] ? ({}@ > 0{})')",
            "(".repeat(2001),
            ")".repeat(2001)
        ),
        format!(
            "SELECT '1'::jsonb @@ '{}$ > 0{}'",
            "!(".repeat(10_000),
            ")".repeat(10_000)
        ),
    ] {
        refused_both_ways(root, &deep, "54001").await;
    }
    assert_eq!(one(root, "SELECT 1").await, "1");
}

/// A NusaScript body nested deeper than the engine walks is refused when the routine is created,
/// with `54001`; one within the bound runs, whatever its blocks begin with.
#[tokio::test]
async fn deep_nusascript_bodies_are_refused_and_shallow_ones_run() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    let nested_ifs = |n: usize| {
        format!(
            "BEGIN {}RETURN 1;{} RETURN 0; END",
            "IF n > 0 THEN ".repeat(n),
            " END IF;".repeat(n)
        )
    };
    ok(
        root,
        &format!(
            "CREATE FUNCTION shallow(n INT) RETURNS INT LANGUAGE nusascript AS $${}$$",
            nested_ifs(500)
        ),
    )
    .await;
    assert_eq!(one(root, "SELECT shallow(1)").await, "1");
    assert_eq!(one(root, "SELECT shallow(0)").await, "0");
    ok(
        root,
        &format!(
            "CREATE FUNCTION summed(n INT) RETURNS INT LANGUAGE plpgsql AS $$BEGIN RETURN {}; END$$",
            chain(60, " + ", "n")
        ),
    )
    .await;
    assert_eq!(one(root, "SELECT summed(2)").await, "120");
    ok(root, "CREATE TABLE trig (a INT)").await;
    for (name, body) in [
        ("deep_ifs", nested_ifs(2001)),
        ("deeper_ifs", nested_ifs(5000)),
        (
            "deep_loops",
            format!(
                "BEGIN DECLARE i INT DEFAULT 0; {}i := i + 1;{} RETURN i; END",
                "WHILE i < n LOOP ".repeat(5000),
                " END LOOP;".repeat(5000)
            ),
        ),
        (
            "deep_blocks",
            format!("{}RETURN 1;{}", "BEGIN ".repeat(5000), " END;".repeat(5000)),
        ),
        (
            "wide_sum",
            format!("BEGIN RETURN {}; END", chain(10_000, " + ", "n")),
        ),
        (
            "deep_parens",
            format!(
                "BEGIN RETURN {}n{}; END",
                "(".repeat(10_000),
                ")".repeat(10_000)
            ),
        ),
    ] {
        for language in ["nusascript", "plpgsql"] {
            refused_both_ways(
                root,
                &format!(
                    "CREATE FUNCTION {name}(n INT) RETURNS INT LANGUAGE {language} AS $${body}$$"
                ),
                "54001",
            )
            .await;
        }
    }
    // A trigger function's body is bounded the same way.
    refused(
        root,
        &format!(
            "CREATE FUNCTION deep_trigger() RETURNS trigger LANGUAGE nusascript AS $$BEGIN \
             {}RETURN NEW;{} RETURN NEW; END$$",
            "IF NEW.a > 0 THEN ".repeat(5000),
            " END IF;".repeat(5000)
        ),
        "54001",
    )
    .await;
    refused(
        root,
        &format!(
            "CREATE PROCEDURE deep_proc() LANGUAGE sql AS $$BEGIN {}RETURN;{} END$$",
            "IF 1 > 0 THEN ".repeat(5000),
            " END IF;".repeat(5000)
        ),
        "54001",
    )
    .await;
    assert_eq!(one(root, "SELECT shallow(1)").await, "1");
}

/// A block opened by `IF NOT cond THEN` or `IF EXISTS (...) THEN` nests like any other: a thousand
/// of them run, and a body nested past the bound is refused when the routine is created.
#[tokio::test]
async fn blocks_opened_by_negated_or_exists_conditions_nest_like_any_other() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    let nested = |n: usize, open: &str| {
        format!(
            "BEGIN {}RETURN 1;{} RETURN 0; END",
            open.repeat(n),
            " END IF;".repeat(n)
        )
    };
    ok(
        root,
        &format!(
            "CREATE FUNCTION negated(n INT) RETURNS INT LANGUAGE nusascript AS $${}$$",
            nested(1000, "IF NOT n < 0 THEN ")
        ),
    )
    .await;
    assert_eq!(one(root, "SELECT negated(1)").await, "1");
    assert_eq!(one(root, "SELECT negated(-1)").await, "0");
    for (name, body) in [
        ("deep_negations", nested(2001, "IF NOT n < 0 THEN ")),
        ("deep_exists", nested(5000, "IF EXISTS (SELECT 1) THEN ")),
        (
            "deep_loops",
            format!(
                "BEGIN {}RETURN 1;{} RETURN 0; END",
                "WHILE true LOOP ".repeat(2001),
                " END LOOP;".repeat(2001)
            ),
        ),
    ] {
        refused_both_ways(
            root,
            &format!("CREATE FUNCTION {name}(n INT) RETURNS INT LANGUAGE nusascript AS $${body}$$"),
            "54001",
        )
        .await;
    }
}

/// A chain of CTEs each reading the one before, of any length, gives what the plain query gives,
/// wherever its CTEs are read from: one read once is inlined, a long chain of them is run in pieces
/// of bounded depth, and one read more than once is computed once, so the work grows with the
/// chain and not with how often each CTE reads the one before.
#[tokio::test]
async fn a_long_chain_of_ctes_is_answered() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (a INT)").await;
    ok(root, "INSERT INTO t VALUES (1), (2), (3)").await;
    let ctes = |n: usize, first: &str, next: &dyn Fn(usize) -> String| {
        (0..n)
            .map(|i| {
                if i == 0 {
                    format!("c0 AS (SELECT {first})")
                } else {
                    format!("c{i} AS (SELECT {})", next(i - 1))
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let plain = |i: usize| format!("a FROM c{i}");
    for n in [5, 50, 400, 1000] {
        let with = ctes(n, "a FROM t", &plain);
        let last = n - 1;
        assert_eq!(
            one(
                root,
                &format!("WITH {with} SELECT count(*), sum(a) FROM c{last}")
            )
            .await,
            "3"
        );
        if n == 1000 {
            continue;
        }
        assert_eq!(
            ok(
                root,
                &format!("WITH {with} SELECT a FROM c{last} ORDER BY a DESC LIMIT 1")
            )
            .await[0][0],
            Some("3".to_owned())
        );
        let rows = run_as(
            root,
            &format!("WITH {with} SELECT sum(a) FROM c{last}"),
            true,
        )
        .await
        .unwrap();
        assert_eq!(rows[0][0], Some("6".to_owned()));
    }
    // Through joins, subqueries and set operations.
    let shapes: [(&str, Next); 3] = [
        ("join", |i| {
            format!("c{i}.a FROM c{i} JOIN c{i} AS again ON again.a = c{i}.a")
        }),
        ("subquery", |i| format!("(SELECT max(a) FROM c{i}) AS a")),
        ("union", |i| {
            format!("a FROM (SELECT a FROM c{i} UNION SELECT a FROM c{i}) s")
        }),
    ];
    for (name, next) in shapes {
        let with = ctes(200, "a FROM t", &next);
        let count = one(root, &format!("WITH {with} SELECT count(*) FROM c199")).await;
        assert_eq!(count, if name == "subquery" { "1" } else { "3" }, "{name}");
    }
    // A volatile body stays computed once per CTE.
    let with = ctes(200, "random() AS a", &plain);
    assert_eq!(
        one(
            root,
            &format!("WITH {with} SELECT count(*) FROM c199, c199 AS twice")
        )
        .await,
        "1"
    );
    // The chain feeds a write, and a prepared statement, the same way.
    let with = ctes(100, "a FROM t", &plain);
    ok(root, "CREATE TABLE copied (a INT)").await;
    ok(
        root,
        &format!("WITH {with} INSERT INTO copied SELECT a FROM c99"),
    )
    .await;
    assert_eq!(one(root, "SELECT sum(a) FROM copied").await, "6");
    ok(
        root,
        &format!("PREPARE chained AS WITH {with} SELECT sum(a) FROM c99"),
    )
    .await;
    assert_eq!(one(root, "EXECUTE chained").await, "6");
}

/// A `WHERE` that can never be true scans and joins nothing: the statement answers at once however
/// large the tables, and the clauses above it see an empty input.
#[tokio::test]
async fn a_where_clause_that_is_never_true_scans_nothing() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE big (a INT, b INT)").await;
    ok(
        root,
        "INSERT INTO big SELECT g, g % 7 FROM generate_series(1, 20000) AS g",
    )
    .await;
    assert_eq!(one(root, "SELECT count(*) FROM big").await, "20000");
    let started = std::time::Instant::now();
    for never in [
        "false",
        "1 = 0",
        "NULL",
        "t0.a = 1 AND false",
        "NOT true",
        "false OR NULL",
    ] {
        assert_eq!(
            one(
                root,
                &format!("SELECT count(*) FROM big t0, big t1 WHERE {never}")
            )
            .await,
            "0",
            "{never}"
        );
        assert_eq!(
            one(
                root,
                &format!("SELECT count(*) FROM big t0, big t1, big t2 WHERE {never}")
            )
            .await,
            "0",
            "{never}"
        );
        assert!(
            ok(root, &format!("SELECT t0.b, count(*) FROM big t0 JOIN big t1 ON t0.b = t1.b WHERE {never} GROUP BY t0.b")).await.is_empty(),
            "{never}"
        );
        assert!(
            ok(root, &format!("SELECT t0.a FROM big t0 LEFT JOIN big t1 ON t0.a = t1.b WHERE {never} ORDER BY t0.a LIMIT 3")).await.is_empty(),
            "{never}"
        );
        if !never.contains("t0") {
            assert!(
                ok(root, &format!("SELECT 1 WHERE {never}"))
                    .await
                    .is_empty()
            );
        }
        let rows = ok(
            root,
            &format!(
                "SELECT max(a), count(*) FROM big WHERE {}",
                never.replace("t0.", "")
            ),
        )
        .await;
        assert_eq!(rows, vec![vec![None, Some("0".to_owned())]], "{never}");
    }
    // Twelve joins of 20000 rows each would have taken minutes; nothing was joined.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    // A predicate that only looks constant still filters the real rows.
    assert_eq!(
        one(
            root,
            "SELECT count(*) FROM big t0, big t1 WHERE t0.a = 1 AND t1.a = t0.a"
        )
        .await,
        "1"
    );
    assert_eq!(
        one(root, "SELECT count(*) FROM big WHERE a > 19998").await,
        "2"
    );
}

/// The joins of one FROM clause are built one inside the other, so their number is bounded: a list
/// past the bound is refused with `54001` whatever it holds, and a shorter one runs.
#[tokio::test]
async fn a_from_clause_joining_too_many_relations_is_refused() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE one (a INT)").await;
    ok(root, "INSERT INTO one VALUES (1)").await;
    let tables = |n: usize| {
        (0..n)
            .map(|i| format!("one AS t{i}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    for n in [100, 1000] {
        assert_eq!(
            one(root, &format!("SELECT count(*) FROM {}", tables(n))).await,
            "1"
        );
        assert_eq!(
            one(
                root,
                &format!("SELECT count(*) FROM {} WHERE false", tables(n))
            )
            .await,
            "0"
        );
    }
    assert_eq!(
        one(
            root,
            &format!(
                "SELECT count(*) FROM one AS t0 {}",
                (1..1000)
                    .map(|i| format!("JOIN one AS t{i} ON t{i}.a = t{}.a", i - 1))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        )
        .await,
        "1"
    );
    for wide in [
        format!("SELECT count(*) FROM {}", tables(4097)),
        format!("SELECT count(*) FROM {} WHERE false", tables(4097)),
        format!(
            "SELECT count(*) FROM one AS t0 {}",
            (1..4097)
                .map(|i| format!("CROSS JOIN one AS t{i}"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    ] {
        refused_both_ways(root, &wide, "54001").await;
    }
}

/// An ORDER BY that repeats one column many times sorts by it once: twenty thousand repeats over
/// twenty thousand rows answer at once, in the order of the column, whatever direction a repeat asks.
#[tokio::test]
async fn an_order_by_repeating_one_column_sorts_by_it_once() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE r (a INT, b INT)").await;
    ok(
        root,
        "INSERT INTO r SELECT g, g % 7 FROM generate_series(1, 20000) AS g",
    )
    .await;
    let keys = vec!["a"; 20_000].join(", ");
    assert_eq!(
        one(
            root,
            &format!("SELECT a FROM (SELECT a FROM r ORDER BY b DESC, {keys} LIMIT 1) AS s"),
        )
        .await,
        "6"
    );
    assert_eq!(
        one(
            root,
            "SELECT string_agg(a::text, ',') FROM (SELECT a FROM r WHERE a <= 4 ORDER BY a DESC, a ASC, b) AS s",
        )
        .await,
        "4,3,2,1"
    );
}
