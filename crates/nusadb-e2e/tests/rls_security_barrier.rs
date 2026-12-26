//! Row-level security as a security barrier: the policies decide on every row first, and what the
//! statement itself evaluates (its WHERE, the functions it calls there, its subqueries, its select
//! list, its sort and grouping keys, an upsert's WHERE and SET) runs only on rows they accept. A
//! function the session calls, whatever its arguments, is never called for a hidden row, and
//! nothing the statement would raise on one is raised, also where the part that would raise or
//! call reads no column. Only leakproof predicates (comparisons, the boolean connectives, `IN`,
//! `BETWEEN`, `IS NULL`, `CASE` and `COALESCE` over such parts) run beside the policies, so a point
//! lookup keeps its index.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused, run_as};

/// `owner` keeps `sec` (two rows of its own, two of alice's) under a SELECT / UPDATE / DELETE
/// policy that shows a role its own rows; alice may read and write the table and logs every value
/// her functions see.
async fn setup() -> Db {
    let mut db = Db::new().await;
    for sql in [
        "GRANT CREATE, USAGE ON SCHEMA public TO owner, alice",
        "ALTER ROLE owner NOSUPERUSER",
    ] {
        let _ = wire_session::run(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE sec (id INT PRIMARY KEY, who TEXT, secret TEXT, n INT)",
        "INSERT INTO sec VALUES (1, 'alice', 'visible1', 1), (2, 'owner', 'HIDDEN2', 0), \
         (3, 'owner', 'HIDDEN3', 0), (4, 'alice', 'visible4', 4)",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON sec TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for sql in [
        "ALTER TABLE sec ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY ps ON sec FOR SELECT USING (who = current_user)",
        "CREATE POLICY pu ON sec FOR UPDATE USING (who = current_user)",
        "CREATE POLICY pd ON sec FOR DELETE USING (who = current_user)",
        "CREATE POLICY pi ON sec FOR INSERT WITH CHECK (true)",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE leaklog (v TEXT)",
        "CREATE FUNCTION leak(x TEXT) RETURNS BOOLEAN LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO leaklog VALUES (x); RETURN true; END $$",
        "CREATE FUNCTION leakn(x INT) RETURNS INT LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO leaklog VALUES ('n' || x); RETURN x; END $$",
    ] {
        ok(&mut db.alice, sql).await;
    }
    db
}

/// How many values alice's functions logged from hidden rows, emptying the log.
async fn hidden_seen(alice: &mut Conn) -> String {
    let seen = one(
        alice,
        "SELECT count(*) FROM leaklog WHERE v LIKE 'HIDDEN%' OR v = 'n0'",
    )
    .await;
    ok(alice, "DELETE FROM leaklog").await;
    seen
}

/// The rows of `sql` as `a,b|c,d`.
fn joined(rows: &[Vec<Option<String>>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|v| v.clone().unwrap_or_default())
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join("|")
}

#[tokio::test]
async fn a_function_in_a_statement_sees_no_row_the_policies_hide() {
    let mut db = setup().await;
    let alice = &mut db.alice;
    ok(alice, "CREATE VIEW secv AS SELECT * FROM sec").await;
    // Each statement, with what alice is shown: only her rows, whatever she calls on them.
    let reads = [
        ("SELECT id FROM sec WHERE leak(secret) ORDER BY id", "1|4"),
        ("SELECT count(*) FROM sec WHERE leak(secret)", "2"),
        (
            "SELECT id FROM sec WHERE length(secret) > 0 AND leak(secret) ORDER BY id",
            "1|4",
        ),
        (
            "SELECT id FROM sec WHERE leak(secret) AND id < 100 ORDER BY id",
            "1|4",
        ),
        (
            "SELECT id FROM sec WHERE secret = 'HIDDEN2' OR leak(secret) ORDER BY id",
            "1|4",
        ),
        ("SELECT id FROM sec WHERE id = 2 AND leak(secret)", ""),
        ("SELECT (SELECT count(*) FROM sec WHERE leak(secret))", "2"),
        (
            "SELECT s.id FROM (SELECT 1 AS one) t, \
             LATERAL (SELECT id FROM sec WHERE leak(sec.secret) AND t.one = 1) s ORDER BY 1",
            "1|4",
        ),
        (
            "WITH c AS (SELECT id FROM sec WHERE leak(secret)) SELECT id FROM c ORDER BY id",
            "1|4",
        ),
        (
            "WITH c AS (SELECT * FROM sec) SELECT id FROM c WHERE leak(c.secret) ORDER BY id",
            "1|4",
        ),
        (
            "SELECT id FROM (SELECT * FROM sec) s WHERE leak(s.secret) ORDER BY id",
            "1|4",
        ),
        ("SELECT id FROM secv WHERE leak(secret) ORDER BY id", "1|4"),
        (
            "SELECT id FROM sec WHERE EXISTS (SELECT 1 WHERE leak(sec.secret)) ORDER BY id",
            "1|4",
        ),
        (
            "SELECT id FROM sec WHERE (SELECT leak(sec.secret)) ORDER BY id",
            "1|4",
        ),
        (
            "SELECT id, leak(secret) FROM sec ORDER BY id",
            "1,true|4,true",
        ),
        ("SELECT id FROM sec ORDER BY leak(secret), id", "1|4"),
        (
            "SELECT leak(secret), count(*) FROM sec GROUP BY 1",
            "true,2",
        ),
        ("SELECT count(*) FILTER (WHERE leak(secret)) FROM sec", "2"),
        (
            "SELECT id, row_number() OVER (ORDER BY leak(secret), id) FROM sec ORDER BY id",
            "1,1|4,2",
        ),
        ("SELECT DISTINCT leak(secret) FROM sec", "true"),
        ("SELECT id FROM sec WHERE leakn(n) >= 0 ORDER BY id", "1|4"),
    ];
    for extended in [false, true] {
        for (sql, want) in reads {
            let rows = run_as(alice, sql, extended)
                .await
                .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"));
            assert_eq!(joined(&rows), want, "{sql} (extended: {extended})");
            assert_eq!(
                hidden_seen(alice).await,
                "0",
                "{sql} (extended: {extended})"
            );
        }
    }
    // A cursor and a prepared statement are the same statement.
    for sql in [
        "BEGIN",
        "DECLARE cur CURSOR FOR SELECT id FROM sec WHERE leak(secret) ORDER BY id",
    ] {
        ok(alice, sql).await;
    }
    assert_eq!(joined(&ok(alice, "FETCH ALL FROM cur").await), "1|4");
    ok(alice, "COMMIT").await;
    assert_eq!(hidden_seen(alice).await, "0");
    ok(
        alice,
        "PREPARE q AS SELECT id FROM sec WHERE leak(secret) ORDER BY id",
    )
    .await;
    assert_eq!(joined(&ok(alice, "EXECUTE q").await), "1|4");
    assert_eq!(hidden_seen(alice).await, "0");
}

#[tokio::test]
async fn an_error_a_hidden_row_would_raise_is_not_raised() {
    let mut db = setup().await;
    let alice = &mut db.alice;
    // `n` is 0 on the hidden rows only.
    for extended in [false, true] {
        for (sql, want) in [
            ("SELECT id FROM sec WHERE 1 / n > 0 ORDER BY id", "1"),
            (
                "SELECT id FROM sec WHERE (CASE WHEN n = 0 THEN 'oops' ELSE '1' END)::INT > 0 \
                 ORDER BY id",
                "1|4",
            ),
            ("SELECT id FROM sec WHERE id = 2 AND 1 / n > 0", ""),
            ("SELECT sum(10 / n) FROM sec", "12"),
        ] {
            let rows = run_as(alice, sql, extended)
                .await
                .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"));
            assert_eq!(joined(&rows), want, "{sql} (extended: {extended})");
        }
    }
    ok(alice, "UPDATE sec SET n = n WHERE 1 / n > 0").await;
    ok(alice, "DELETE FROM sec WHERE 1 / n > 100").await;
}

/// What reads no column is judged by what it does too: a branch over constants that would raise,
/// in a `CASE` or `COALESCE` whose condition reads the row, runs only on a row the policies accept.
#[tokio::test]
async fn a_failing_part_over_constants_runs_only_on_rows_the_policies_accept() {
    let mut db = setup().await;
    let alice = &mut db.alice;
    for extended in [false, true] {
        for fails in [
            "1 / 0 = 1",
            "1 % 0 = 1",
            "CAST('x' AS INT) = 1",
            "9223372036854775807 + 1 > 0",
            "abs(-9223372036854775807 - 1) > 0",
            "repeat('x', 2000000000) = 'y'",
        ] {
            for (sql, want) in [
                (
                    format!(
                        "SELECT id FROM sec WHERE CASE WHEN secret = 'HIDDEN2' THEN {fails} \
                         ELSE true END ORDER BY id"
                    ),
                    "1|4",
                ),
                (
                    format!(
                        "SELECT id FROM sec WHERE CASE secret WHEN 'HIDDEN3' THEN {fails} \
                         ELSE true END ORDER BY id"
                    ),
                    "1|4",
                ),
                (
                    format!(
                        "SELECT id FROM sec WHERE COALESCE(CASE WHEN n = 0 THEN NULL \
                         ELSE true END, {fails}) ORDER BY id"
                    ),
                    "1|4",
                ),
                (
                    format!("SELECT id FROM sec WHERE secret <> 'HIDDEN2' OR {fails} ORDER BY id"),
                    "1|4",
                ),
                (
                    format!("SELECT id FROM sec WHERE secret = 'HIDDEN2' AND {fails}"),
                    "",
                ),
                (
                    format!(
                        "SELECT count(*) FROM (SELECT 1 AS one) t WHERE EXISTS (SELECT 1 FROM sec \
                         WHERE CASE WHEN secret = 'HIDDEN3' THEN {fails} ELSE false END)"
                    ),
                    "0",
                ),
            ] {
                let rows = run_as(alice, &sql, extended)
                    .await
                    .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"));
                assert_eq!(joined(&rows), want, "{sql} (extended: {extended})");
            }
        }
    }
    ok(
        alice,
        "UPDATE sec SET n = n WHERE CASE WHEN n = 0 THEN 1 / 0 = 1 ELSE true END",
    )
    .await;
    ok(
        alice,
        "DELETE FROM sec WHERE CASE WHEN n = 0 THEN 1 / 0 = 1 ELSE false END",
    )
    .await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM sec").await, "4");
}

/// A function called with constant arguments, or with none, is called for the rows the policies
/// accept and the leakproof conditions keep, never for a hidden row.
#[tokio::test]
async fn a_function_with_constant_arguments_is_not_called_for_a_hidden_row() {
    let mut db = setup().await;
    let alice = &mut db.alice;
    for sql in [
        "CREATE TABLE calls (v TEXT)",
        "CREATE FUNCTION tick() RETURNS BOOLEAN LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO calls VALUES ('tick'); RETURN true; END $$",
        "CREATE FUNCTION named(x TEXT) RETURNS TEXT LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO calls VALUES (x); RETURN x; END $$",
        "CREATE VIEW secv AS SELECT * FROM sec",
    ] {
        ok(alice, sql).await;
    }
    // Alice is shown rows 1 (n = 1) and 4 (n = 4).
    for extended in [false, true] {
        for (sql, want, calls) in [
            ("SELECT id FROM sec WHERE tick() ORDER BY id", "1|4", "2"),
            ("SELECT id FROM sec WHERE n > 1 AND tick()", "4", "1"),
            ("SELECT id FROM sec WHERE tick() AND n > 1", "4", "1"),
            ("SELECT id FROM sec WHERE secret = named('x')", "", "2"),
            (
                "SELECT id FROM sec WHERE secret IN (named('a'), named('b'))",
                "",
                "4",
            ),
            (
                "SELECT id FROM sec WHERE secret = 'visible1' OR tick() ORDER BY id",
                "1|4",
                "1",
            ),
            (
                "SELECT id FROM sec WHERE CASE WHEN secret = 'HIDDEN2' THEN tick() \
                 ELSE true END ORDER BY id",
                "1|4",
                "0",
            ),
            (
                "SELECT id FROM sec WHERE COALESCE(CASE WHEN n = 0 THEN NULL ELSE true END, \
                 tick()) ORDER BY id",
                "1|4",
                "0",
            ),
            ("SELECT id FROM secv WHERE tick() ORDER BY id", "1|4", "2"),
        ] {
            let rows = run_as(alice, sql, extended)
                .await
                .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"));
            assert_eq!(joined(&rows), want, "{sql} (extended: {extended})");
            assert_eq!(
                one(alice, "SELECT count(*) FROM calls").await,
                calls,
                "{sql} (extended: {extended})"
            );
            ok(alice, "DELETE FROM calls").await;
        }
    }
    ok(alice, "UPDATE sec SET n = n WHERE tick()").await;
    assert_eq!(one(alice, "SELECT count(*) FROM calls").await, "2");
}

#[tokio::test]
async fn an_update_or_delete_evaluates_nothing_of_its_own_on_a_hidden_row() {
    let mut db = setup().await;
    let alice = &mut db.alice;
    ok(alice, "UPDATE sec SET n = n WHERE leak(secret)").await;
    assert_eq!(hidden_seen(alice).await, "0");
    assert_eq!(
        joined(
            &ok(
                alice,
                "UPDATE sec SET n = n WHERE id > 0 AND leak(secret) RETURNING id, leak(secret)",
            )
            .await
        ),
        "1,true|4,true"
    );
    assert_eq!(hidden_seen(alice).await, "0");
    ok(alice, "DELETE FROM sec WHERE leak(secret) AND n < 0").await;
    assert_eq!(hidden_seen(alice).await, "0");
}

/// A subquery correlated to the target row runs for the rows the policies accept only.
#[tokio::test]
async fn a_correlated_subquery_of_an_update_or_delete_runs_on_no_hidden_row() {
    let mut db = setup().await;
    let alice = &mut db.alice;
    for (sql, want) in [
        (
            "UPDATE sec SET n = n WHERE EXISTS (SELECT 1 WHERE leak(sec.secret)) RETURNING id",
            "1|4",
        ),
        (
            "UPDATE sec SET n = (SELECT leakn(sec.n) + 10) RETURNING id, n",
            "1,11|4,14",
        ),
        (
            "DELETE FROM sec WHERE n = 14 AND (SELECT leak(sec.secret)) RETURNING id",
            "4",
        ),
    ] {
        assert_eq!(joined(&ok(alice, sql).await), want, "{sql}");
        assert_eq!(hidden_seen(alice).await, "0", "{sql}");
    }
    assert_eq!(
        joined(&ok(&mut db.root, "SELECT id, n FROM sec ORDER BY id").await),
        "1,11|2,0|3,0"
    );
}

/// A sequence or advisory lock function in the `WHERE` of a statement over a table with row-level
/// security is refused before any row is read: whether a row reaches it then depends on nothing,
/// neither on the rows the policies hide nor on those they show.
#[tokio::test]
async fn a_sequence_function_in_where_is_refused_whatever_rows_reach_it() {
    let mut db = setup().await;
    let alice = &mut db.alice;
    ok(alice, "CREATE SEQUENCE s").await;
    for sql in [
        "SELECT id FROM sec WHERE secret LIKE 'vis%' AND nextval('s') > 0",
        "SELECT id FROM sec WHERE secret LIKE 'zzz%' AND nextval('s') > 0",
        "SELECT id FROM sec WHERE id = 2 AND nextval('s') > 0",
        "SELECT id FROM sec WHERE who = 'nobody' AND currval('s') > 0",
        "SELECT id FROM sec WHERE id = 99 AND setval('s', 5) > 0",
        "SELECT id FROM sec WHERE nusadb_try_advisory_lock(1) AND id = 2",
        "UPDATE sec SET n = n WHERE secret LIKE 'nomatch%' AND nextval('s') > 0",
        "DELETE FROM sec WHERE id = 3 AND nextval('s') > 0",
    ] {
        refused(alice, sql, "0A000").await;
    }
    // Nothing was drawn.
    assert_eq!(one(alice, "SELECT nextval('s')").await, "1");
}

#[tokio::test]
async fn an_upsert_onto_a_hidden_row_is_refused_before_its_where_or_set_runs() {
    let mut db = setup().await;
    for sql in [
        "INSERT INTO sec VALUES (2, 'alice', 'x', 0) ON CONFLICT (id) DO UPDATE SET n = 5",
        "INSERT INTO sec VALUES (2, 'alice', 'x', 0) ON CONFLICT (id) \
         DO UPDATE SET n = sec.n WHERE leak(sec.secret)",
        "INSERT INTO sec VALUES (3, 'alice', 'x', 0) ON CONFLICT (id) \
         DO UPDATE SET n = leakn(length(sec.secret))",
        "INSERT INTO sec VALUES (3, 'alice', 'x', 0) ON CONFLICT (id) \
         DO UPDATE SET n = 5 WHERE 1 / sec.n > 0",
    ] {
        refused(&mut db.alice, sql, "42501").await;
        assert_eq!(hidden_seen(&mut db.alice).await, "0", "{sql}");
    }
    // Her own row is upserted as before.
    assert_eq!(
        one(
            &mut db.alice,
            "INSERT INTO sec VALUES (1, 'alice', 'x', 0) ON CONFLICT (id) \
             DO UPDATE SET n = 9 RETURNING n",
        )
        .await,
        "9"
    );
    assert_eq!(
        joined(&ok(&mut db.root, "SELECT id, n FROM sec ORDER BY id").await),
        "1,9|2,0|3,0|4,4"
    );
}

#[tokio::test]
async fn a_point_lookup_under_row_level_security_keeps_its_index() {
    let mut db = setup().await;
    let plan = joined(&ok(&mut db.alice, "EXPLAIN SELECT id FROM sec WHERE id = 4").await);
    assert!(plan.contains("IndexScan: sec"), "{plan}");
    let plan = joined(
        &ok(
            &mut db.alice,
            "EXPLAIN SELECT id FROM sec WHERE id = 4 AND leak(secret)",
        )
        .await,
    );
    assert!(plan.contains("IndexScan: sec"), "{plan}");
    assert_eq!(
        one(&mut db.alice, "SELECT secret FROM sec WHERE id = 4").await,
        "visible4"
    );
    assert!(
        ok(&mut db.alice, "SELECT secret FROM sec WHERE id = 2")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_json_comparison_beside_the_policies_raises_nothing_on_a_hidden_row() {
    let mut db = setup().await;
    // The owner's rows hold documents the json type accepts but jsonb cannot hold: a lone
    // surrogate escape, and nesting deeper than jsonb reads.
    for sql in [
        "CREATE TABLE jd (id INT PRIMARY KEY, who TEXT, j JSON)",
        r#"INSERT INTO jd VALUES (1, 'alice', '{"ok":1}'), (2, 'owner', '{"s": "\ud800 HIDDEN"}'), (3, 'owner', '[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]'), (4, 'alice', '{ "ok" : 2 }')"#,
        "GRANT SELECT ON jd TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for sql in [
        "ALTER TABLE jd ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pj ON jd FOR SELECT USING (who = current_user)",
    ] {
        ok(&mut db.root, sql).await;
    }
    // Each comparison runs beside the policies, on every row, and raises nothing for the hidden
    // ones: alice gets her rows.
    for (sql, rows) in [
        (r#"SELECT id FROM jd WHERE j = '{"ok":1}'"#, "1"),
        (
            r#"SELECT id FROM jd WHERE j = '{"ok": 1}' OR id = 4 ORDER BY id"#,
            "1|4",
        ),
        (r#"SELECT id FROM jd WHERE j <> '{"ok":1}'"#, "4"),
        (r#"SELECT id FROM jd WHERE j < '{"ok":2}'"#, "1"),
        (r#"SELECT id FROM jd WHERE j >= '{"ok":2}'"#, "4"),
        (r#"SELECT id FROM jd WHERE j IN ('{"ok":2}', '[1]')"#, "4"),
        (
            r#"SELECT id FROM jd WHERE j BETWEEN '{"ok":0}' AND '{"ok":1}'"#,
            "1",
        ),
        (
            r#"SELECT id FROM jd WHERE j IS DISTINCT FROM '{"ok":1}'"#,
            "4",
        ),
        (
            r#"SELECT id FROM jd WHERE CASE j WHEN '{"ok":2}' THEN true END"#,
            "4",
        ),
    ] {
        assert_eq!(joined(&ok(&mut db.alice, sql).await), rows, "{sql}");
    }
    // The owner, whom the policies do not filter, compares all four rows, and comparing json
    // values does not fail on the two jsonb cannot hold: each is equal to itself alone.
    for (sql, rows) in [
        (r#"SELECT id FROM jd WHERE j = '{"ok":1}'"#, "1"),
        (
            "SELECT a.id, b.id FROM jd a JOIN jd b ON a.j = b.j ORDER BY 1",
            "1,1|2,2|3,3|4,4",
        ),
        (
            r#"SELECT id FROM jd WHERE j <> '{"s": "x"}' ORDER BY id"#,
            "1|2|3|4",
        ),
        ("SELECT count(DISTINCT j) FROM jd", "4"),
    ] {
        assert_eq!(joined(&ok(&mut db.owner, sql).await), rows, "{sql}");
    }
}
