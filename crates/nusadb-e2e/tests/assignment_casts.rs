//! A value written to a column of another type takes the column's type by the reference's
//! assignment casts, the same in `INSERT ... VALUES`, `INSERT ... SELECT`, `UPDATE` and
//! `ON CONFLICT DO UPDATE`, and a pair the reference does not cast by assignment is refused, a
//! value of type text included.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, run};

/// What writing `value` to a `target` column gives in each statement form: the stored value read
/// back as text, or the SQLSTATE of the refusal.
async fn writes(conn: &mut Conn, target: &str, value: &str) -> Vec<Result<String, String>> {
    ok(conn, "DROP TABLE IF EXISTS w").await;
    ok(
        conn,
        &format!("CREATE TABLE w (id INT PRIMARY KEY, c {target})"),
    )
    .await;
    let forms = [
        vec![format!("INSERT INTO w VALUES (1, {value})")],
        vec![format!("INSERT INTO w SELECT 1, {value}")],
        vec![
            "INSERT INTO w (id) VALUES (1)".to_owned(),
            format!("UPDATE w SET c = {value} WHERE id = 1"),
        ],
        vec![
            "INSERT INTO w (id) VALUES (1)".to_owned(),
            format!("INSERT INTO w VALUES (1, NULL) ON CONFLICT (id) DO UPDATE SET c = {value}"),
        ],
    ];
    let mut out = Vec::new();
    for statements in forms {
        ok(conn, "DELETE FROM w").await;
        let mut outcome = Ok(String::new());
        for sql in &statements {
            if let Err(code) = run(conn, sql).await {
                outcome = Err(code);
                break;
            }
        }
        if outcome.is_ok() {
            let rows = ok(conn, "SELECT c::text FROM w").await;
            outcome = Ok(rows[0][0].clone().unwrap());
        }
        out.push(outcome);
    }
    out
}

/// Each `(target, value, outcome)`: what every statement form gives, as the reference does.
const CASES: &[(&str, &str, Result<&str, &str>)] = &[
    ("DATE", "TIMESTAMP '2025-01-01 10:30:00'", Ok("2025-01-01")),
    (
        "DATE",
        "DATE '2025-01-01' + INTERVAL '1 month'",
        Ok("2025-02-01"),
    ),
    (
        "DATE",
        "TIMESTAMPTZ '2025-01-01 10:30:00+00'",
        Ok("2025-01-01"),
    ),
    ("TIME", "TIMESTAMP '2025-01-01 10:30:00'", Ok("10:30:00")),
    ("TIME", "'10:30:00+02'::timetz", Ok("10:30:00")),
    ("TIME", "INTERVAL '1 day 02:00:00'", Ok("02:00:00")),
    ("TIME", "INTERVAL '26:00:00'", Ok("02:00:00")),
    ("TIME", "INTERVAL '-01:00:00'", Ok("23:00:00")),
    (
        "TIMETZ",
        "TIMESTAMPTZ '2025-01-01 10:30:00+00'",
        Ok("10:30:00+00"),
    ),
    ("TIMETZ", "'10:30:00'::time", Ok("10:30:00+00")),
    ("INTERVAL", "'10:30:00'::time", Ok("10:30:00")),
    ("CIDR", "'10.0.0.1'::inet", Ok("10.0.0.1/32")),
    ("INET", "'10.0.0.0/8'::cidr", Ok("10.0.0.0/8")),
    ("TEXT", "(1 = 1)", Ok("true")),
    ("TEXT", "42::int", Ok("42")),
    ("TEXT", "2.5::real", Ok("2.5")),
    (
        "TEXT",
        "TIMESTAMPTZ '2025-01-01 10:30:00+00'",
        Ok("2025-01-01 10:30:00+00"),
    ),
    ("TEXT", "INTERVAL '1 day 02:00:00'", Ok("1 day 02:00:00")),
    (
        "TEXT",
        "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid",
        Ok("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
    ),
    ("VARCHAR(3)", "42::bigint", Ok("42")),
    ("VARCHAR(3)", "70000::int", Err("22001")),
    ("CHAR(3)", "2.5::double precision", Ok("2.5")),
    ("SMALLINT", "70000", Err("22003")),
    ("INT", "5000000000::bigint", Err("22003")),
    ("INT", "(-2.5)::numeric", Ok("-3")),
    ("INT", "2.5::double precision", Ok("2")),
    ("DATE", "'10:30:00'::time", Err("42804")),
    ("INT", "TRUE", Err("42804")),
    ("TIMETZ", "TIMESTAMP '2025-01-01 10:30:00'", Err("42804")),
    // A quoted literal is read as the column's type; a value of type text is text.
    ("DATE", "'2025-01-01'", Ok("2025-01-01")),
    ("DATE", "'2025-01-01'::text", Err("42804")),
    ("NUMERIC", "'12'::text", Err("42804")),
    (
        "UUID",
        "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::varchar",
        Err("42804"),
    ),
    ("JSON", "COALESCE('{}', '[]')", Err("42804")),
    ("INTERVAL", "'1 day' || ''", Err("42804")),
    ("VARCHAR(3)", "'ab'::text", Ok("ab")),
    // A bare number or boolean literal is not text: a parameter sent without a type binds as one.
    ("TEXT", "42", Err("42804")),
    ("TEXT", "TRUE", Err("42804")),
    ("TEXT", "2.5", Err("42804")),
    ("TEXT", "'42'", Ok("42")),
];

#[tokio::test]
async fn each_statement_form_applies_the_assignment_casts() {
    let mut db = Db::new().await;
    for (target, value, want) in CASES {
        let want = want.map(str::to_owned).map_err(str::to_owned);
        assert_eq!(
            writes(&mut db.root, target, value).await,
            vec![want; 4],
            "{value} into {target}"
        );
    }
}

#[tokio::test]
async fn an_integer_past_its_column_is_out_of_range() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE TABLE n (s SMALLINT, i INT)").await;
    for sql in [
        "INSERT INTO n (s) VALUES (40000)",
        "INSERT INTO n (i) SELECT 3000000000",
        "INSERT INTO n (i) VALUES (2.5e9)",
    ] {
        assert_eq!(
            run(&mut db.root, sql).await,
            Err("22003".to_owned()),
            "{sql}"
        );
    }
}

#[tokio::test]
async fn a_zoned_value_is_read_in_the_session_zone() {
    let mut db = Db::new().await;
    ok(&mut db.root, "SET TIME ZONE '+07'").await;
    ok(
        &mut db.root,
        "CREATE TABLE z (a TIME, b TIMETZ, c DATE, d TIMESTAMP)",
    )
    .await;
    for sql in [
        "INSERT INTO z VALUES (TIMESTAMPTZ '2025-01-01 20:30:00+00', \
         TIMESTAMPTZ '2025-01-01 20:30:00+00', TIMESTAMPTZ '2025-01-01 20:30:00+00', \
         TIMESTAMPTZ '2025-01-01 20:30:00+00')",
        "INSERT INTO z (b) VALUES ('10:30:00'::time)",
        "INSERT INTO z (a) VALUES ('10:30:00-05'::timetz)",
    ] {
        ok(&mut db.root, sql).await;
    }
    let rows = ok(
        &mut db.root,
        "SELECT a::text, b::text, c::text, d::text FROM z ORDER BY a, b",
    )
    .await;
    let text = |row: &Vec<Option<String>>| {
        row.iter()
            .map(|c| c.clone().unwrap_or_else(|| "-".to_owned()))
            .collect::<Vec<_>>()
            .join("|")
    };
    assert_eq!(
        rows.iter().map(text).collect::<Vec<_>>(),
        [
            "03:30:00|03:30:00+07|2025-01-02|2025-01-02 03:30:00",
            "10:30:00|-|-|-",
            "-|10:30:00+07|-|-",
        ]
    );
}
