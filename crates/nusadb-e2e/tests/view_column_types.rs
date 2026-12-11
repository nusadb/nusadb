//! The columns of a view, in `information_schema.columns` and `SHOW COLUMNS`, carry the type of
//! the value the view returns: a count, a sum of integers, a row number and a rank are `BIGINT`, a
//! `SMALLINT` stays one, and a cast names the type it casts to with its length or precision.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok};

/// The rows of `sql`, each row's cells joined with `|` (`NULL` as `-`).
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

async fn setup(conn: &mut Conn) {
    for sql in [
        "CREATE TABLE src (i INT, s SMALLINT, b BIGINT, n NUMERIC(10, 2), v VARCHAR(5), \
         f DOUBLE PRECISION)",
        "INSERT INTO src VALUES (2000000000, 1, 1, 1.5, 'ab', 0.5), \
         (2000000000, 2, 2, 2.5, 'cd', 1.5)",
        "CREATE VIEW totals AS SELECT count(*) AS c, sum(i) AS si, sum(s) AS ss, max(s) AS ms, \
         avg(i) AS ai FROM src",
        "CREATE VIEW ranked AS SELECT row_number() OVER () AS rn, rank() OVER (ORDER BY i) AS rk, \
         s, s + s AS twice, i + b AS ib, CAST(i AS BIGINT) AS cb, 3000000000 AS big FROM src",
        "CREATE VIEW cast_to AS SELECT CAST(f AS NUMERIC(8, 3)) AS n83, n, n * 2 AS n2, \
         CAST(v AS VARCHAR(3)) AS v3, v, CAST(f AS REAL) AS r, upper(v) AS up FROM src",
    ] {
        ok(conn, sql).await;
    }
}

const COLUMNS: &str = "SELECT table_name, column_name, data_type, character_maximum_length, \
                       numeric_precision, numeric_scale \
                       FROM information_schema.columns \
                       WHERE table_name IN ('totals', 'ranked', 'cast_to') \
                       ORDER BY table_name, ordinal_position";

#[tokio::test]
async fn view_columns_carry_the_type_of_their_value() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    assert_eq!(
        lines(&mut db.root, COLUMNS).await,
        [
            "cast_to|n83|numeric|-|8|3",
            "cast_to|n|numeric|-|10|2",
            "cast_to|n2|numeric|-|-|-",
            "cast_to|v3|character varying|3|-|-",
            "cast_to|v|character varying|5|-|-",
            "cast_to|r|real|-|-|-",
            "cast_to|up|text|-|-|-",
            "ranked|rn|bigint|-|-|-",
            "ranked|rk|bigint|-|-|-",
            "ranked|s|smallint|-|-|-",
            "ranked|twice|smallint|-|-|-",
            "ranked|ib|bigint|-|-|-",
            "ranked|cb|bigint|-|-|-",
            "ranked|big|bigint|-|-|-",
            "totals|c|bigint|-|-|-",
            "totals|si|bigint|-|-|-",
            "totals|ss|bigint|-|-|-",
            "totals|ms|smallint|-|-|-",
            "totals|ai|numeric|-|-|-",
        ]
    );
    // The view returns what its columns say.
    assert_eq!(
        lines(&mut db.root, "SELECT c, si FROM totals").await,
        ["2|4000000000"]
    );
    assert_eq!(
        lines(&mut db.root, "SHOW COLUMNS FROM cast_to").await,
        [
            "n83|NUMERIC(8,3)|true",
            "n|NUMERIC(10,2)|true",
            "n2|NUMERIC|true",
            "v3|VARCHAR(3)|true",
            "v|VARCHAR(5)|true",
            "r|REAL|true",
            "up|TEXT|true",
        ]
    );
    assert_eq!(
        lines(&mut db.root, "SHOW COLUMNS FROM totals").await,
        [
            "c|BIGINT|true",
            "si|BIGINT|true",
            "ss|BIGINT|true",
            "ms|SMALLINT|true",
            "ai|NUMERIC|true",
        ]
    );
}

#[tokio::test]
async fn a_materialized_view_stores_its_counts_and_sums_whole() {
    let mut db = Db::new().await;
    setup(&mut db.root).await;
    ok(
        &mut db.root,
        "CREATE MATERIALIZED VIEW mtotals AS SELECT count(*) AS c, sum(i) AS si, max(s) AS ms \
         FROM src",
    )
    .await;
    assert_eq!(
        lines(
            &mut db.root,
            "SELECT column_name, data_type FROM information_schema.columns \
             WHERE table_name = 'mtotals' ORDER BY ordinal_position"
        )
        .await,
        ["c|bigint", "si|bigint", "ms|smallint"]
    );
    ok(&mut db.root, "INSERT INTO src (i) VALUES (2000000000)").await;
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW mtotals").await;
    assert_eq!(
        lines(&mut db.root, "SELECT c, si, ms FROM mtotals").await,
        ["3|6000000000|2"]
    );
}

#[tokio::test]
async fn a_column_read_through_views_keeps_the_type_its_cast_names() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    setup(root).await;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE VIEW app.cast_to AS SELECT CAST(i AS NUMERIC(4, 1)) AS n83 FROM src",
        "CREATE VIEW once AS SELECT v3 FROM cast_to",
        "CREATE VIEW twice AS SELECT x.v3 AS w, x.n83 FROM cast_to x JOIN src s ON s.v = x.v",
        "CREATE VIEW thrice AS SELECT w FROM twice WHERE w IS NOT NULL",
        "CREATE VIEW every AS SELECT * FROM cast_to",
        "CREATE VIEW derived AS SELECT d.v3 FROM (SELECT v3, r FROM cast_to) AS d",
        "CREATE VIEW computed AS SELECT upper(v3) AS u, v3 || 'x' AS vx FROM cast_to",
        "CREATE VIEW other AS SELECT n83 FROM app.cast_to",
        "CREATE MATERIALIZED VIEW stored AS SELECT v3, CAST(v AS CHAR(4)) AS c4, r FROM cast_to",
        "CREATE VIEW over_stored AS SELECT v3, c4, r FROM stored",
        "CREATE VIEW over_over AS SELECT s.c4 FROM over_stored s",
    ] {
        ok(root, sql).await;
    }
    let types = |table: &str| {
        format!(
            "SELECT column_name, data_type, character_maximum_length, numeric_precision, \
             numeric_scale FROM information_schema.columns WHERE table_name = '{table}' \
             AND table_schema = 'public' ORDER BY ordinal_position"
        )
    };
    let varchar3 = "character varying|3|-|-";
    for (table, expected) in [
        ("once", vec![format!("v3|{varchar3}")]),
        (
            "twice",
            vec![format!("w|{varchar3}"), "n83|numeric|-|8|3".to_owned()],
        ),
        ("thrice", vec![format!("w|{varchar3}")]),
        ("derived", vec![format!("v3|{varchar3}")]),
        (
            "computed",
            vec!["u|text|-|-|-".to_owned(), "vx|text|-|-|-".to_owned()],
        ),
        ("other", vec!["n83|numeric|-|4|1".to_owned()]),
        (
            "over_stored",
            vec![
                format!("v3|{varchar3}"),
                "c4|character|4|-|-".to_owned(),
                "r|real|-|-|-".to_owned(),
            ],
        ),
        ("over_over", vec!["c4|character|4|-|-".to_owned()]),
    ] {
        assert_eq!(lines(root, &types(table)).await, expected, "{table}");
    }
    let every = lines(root, &types("every")).await;
    let cast_to = lines(root, &types("cast_to")).await;
    assert_eq!(every, cast_to);
    assert!(every.contains(&format!("v3|{varchar3}")), "{every:?}");
}

#[tokio::test]
async fn a_cast_keeps_its_type_through_any_number_of_views() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE base (id INT, s TEXT, n NUMERIC)").await;
    ok(
        root,
        "CREATE VIEW c0 AS SELECT id, s::VARCHAR(20) AS s, n::NUMERIC(8, 2) AS n FROM base",
    )
    .await;
    // Two hundred views over one another, with a materialized view in the middle.
    for depth in 1..200 {
        let sql = if depth == 100 {
            "CREATE MATERIALIZED VIEW c100 AS SELECT id, s, n FROM c99".to_owned()
        } else {
            format!(
                "CREATE VIEW c{depth} AS SELECT id, s, n FROM c{}",
                depth - 1
            )
        };
        ok(root, &sql).await;
    }
    let listed = lines(
        root,
        "SELECT table_name, column_name, data_type, character_maximum_length, \
         numeric_precision, numeric_scale FROM information_schema.columns \
         WHERE table_name IN ('c32', 'c33', 'c99', 'c100', 'c199') AND column_name <> 'id' \
         ORDER BY table_name, ordinal_position",
    )
    .await;
    // The materialized view lists the types it stores; the views over it read the cast below.
    let mut expected = vec![
        "c100|s|text|-|-|-".to_owned(),
        "c100|n|numeric|-|8|2".to_owned(),
    ];
    for view in ["c199", "c32", "c33", "c99"] {
        expected.push(format!("{view}|s|character varying|20|-|-"));
        expected.push(format!("{view}|n|numeric|-|8|2"));
    }
    assert_eq!(listed, expected);
    assert_eq!(
        lines(root, "SHOW COLUMNS FROM c199").await,
        ["id|INT|true", "s|VARCHAR(20)|true", "n|NUMERIC(8,2)|true"]
    );
    // A view that reads itself through others lists no columns, and the others still list theirs.
    ok(root, "CREATE VIEW loop_a AS SELECT id FROM base").await;
    ok(root, "CREATE VIEW loop_b AS SELECT id FROM loop_a").await;
    ok(
        root,
        "CREATE OR REPLACE VIEW loop_a AS SELECT id FROM loop_b",
    )
    .await;
    assert_eq!(
        lines(
            root,
            "SELECT count(*) FROM information_schema.columns WHERE table_name LIKE 'c%'"
        )
        .await,
        ["600"]
    );
}
