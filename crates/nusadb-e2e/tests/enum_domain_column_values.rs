//! A column of an enum or a domain type takes the values an `INSERT` into it takes, whether
//! `CREATE TABLE` or `ALTER TABLE ... ADD COLUMN` declares it: its default and its generation
//! expression are checked as such values, at the statement that declares them where their type
//! is wrong and at the write otherwise. The rows a table already holds take the column's checked
//! default, and the column is listed as `CREATE TABLE` lists it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, refused};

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

async fn types(conn: &mut Conn) {
    for sql in [
        "CREATE TYPE mood AS ENUM ('a', 'b')",
        "CREATE DOMAIN posint AS INT CHECK (VALUE > 0)",
        "CREATE DOMAIN filled AS INT NOT NULL",
    ] {
        ok(conn, sql).await;
    }
}

const COLUMNS: &str = "SELECT column_name, data_type, udt_name, is_nullable \
                       FROM information_schema.columns WHERE table_name = 't' \
                       ORDER BY ordinal_position";

#[tokio::test]
async fn an_added_enum_column_takes_the_values_of_the_enum() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    types(root).await;
    ok(root, "CREATE TABLE t (id INT)").await;
    ok(root, "INSERT INTO t VALUES (1), (2)").await;
    refused(
        root,
        "ALTER TABLE t ADD COLUMN c mood DEFAULT 'zzz'",
        "22P02",
    )
    .await;
    for default in ["7", "true", "now()"] {
        refused(
            root,
            &format!("ALTER TABLE t ADD COLUMN c mood DEFAULT {default}"),
            "42804",
        )
        .await;
    }
    ok(root, "ALTER TABLE t ADD COLUMN c mood DEFAULT 'b'").await;
    ok(root, "ALTER TABLE t ADD COLUMN d mood").await;
    refused(root, "INSERT INTO t (id, c) VALUES (3, 'zzz')", "22P02").await;
    refused(root, "UPDATE t SET d = 'zzz'", "22P02").await;
    ok(root, "INSERT INTO t (id, d) VALUES (3, 'a')").await;
    assert_eq!(
        lines(root, "SELECT id, c, d FROM t ORDER BY id").await,
        ["1|b|-", "2|b|-", "3|b|a"]
    );
    assert_eq!(
        lines(root, "SELECT id FROM t WHERE c = 'b' AND d < 'b'").await,
        ["3"],
        "the columns compare as the enum"
    );
    refused(root, "SELECT id FROM t WHERE c = 'zzz'", "22P02").await;
    assert_eq!(
        lines(root, COLUMNS).await,
        [
            "id|integer|int4|YES",
            "c|USER-DEFINED|mood|YES",
            "d|USER-DEFINED|mood|YES"
        ]
    );
}

#[tokio::test]
async fn an_added_domain_column_takes_the_values_of_the_domain() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    types(root).await;
    ok(root, "CREATE TABLE t (id INT)").await;
    ok(root, "INSERT INTO t VALUES (1)").await;
    refused(root, "ALTER TABLE t ADD COLUMN p posint DEFAULT 0", "23514").await;
    refused(
        root,
        "ALTER TABLE t ADD COLUMN p posint DEFAULT true",
        "42804",
    )
    .await;
    refused(root, "ALTER TABLE t ADD COLUMN f filled", "23502").await;
    ok(root, "ALTER TABLE t ADD COLUMN p posint DEFAULT 2.6").await;
    ok(root, "ALTER TABLE t ADD COLUMN f filled DEFAULT 4").await;
    refused(root, "INSERT INTO t (id, p) VALUES (2, 0)", "23514").await;
    refused(root, "UPDATE t SET p = -1", "23514").await;
    refused(root, "INSERT INTO t (id, f) VALUES (2, NULL)", "23502").await;
    ok(root, "INSERT INTO t (id, p) VALUES (2, 5)").await;
    assert_eq!(
        lines(root, "SELECT id, p, f FROM t ORDER BY id").await,
        ["1|3|4", "2|5|4"]
    );
    assert_eq!(
        lines(root, COLUMNS).await,
        [
            "id|integer|int4|YES",
            "p|integer|int4|YES",
            "f|integer|int4|NO"
        ]
    );
    // An empty table takes a default the domain refuses until a row takes it.
    ok(root, "CREATE TABLE e (id INT)").await;
    ok(root, "ALTER TABLE e ADD COLUMN p posint DEFAULT 0").await;
    refused(root, "INSERT INTO e (id) VALUES (1)", "23514").await;
}

#[tokio::test]
async fn a_domain_column_holds_the_range_of_its_base_type() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    types(root).await;
    ok(root, "CREATE DOMAIN small AS SMALLINT").await;
    ok(root, "CREATE DOMAIN wide AS BIGINT").await;
    ok(root, "CREATE TABLE t (id INT, p posint, s small, w wide)").await;
    for (sql, code) in [
        ("INSERT INTO t (id, p) VALUES (1, 5000000000)", "22003"),
        (
            "INSERT INTO t (id, p) VALUES (1, CAST(5000000000 AS BIGINT))",
            "22003",
        ),
        ("INSERT INTO t (id, s) VALUES (1, 70000)", "22003"),
        ("INSERT INTO t (id, p) VALUES (1, 0)", "23514"),
    ] {
        refused(root, sql, code).await;
    }
    ok(
        root,
        "INSERT INTO t VALUES (1, 2147483647, 32767, 5000000000)",
    )
    .await;
    refused(root, "UPDATE t SET p = p + 1", "22003").await;
    // A column `ADD COLUMN` adds holds the same range, and so does its default for the rows there.
    refused(
        root,
        "ALTER TABLE t ADD COLUMN q posint DEFAULT 5000000000",
        "22003",
    )
    .await;
    ok(root, "ALTER TABLE t ADD COLUMN q small").await;
    refused(root, "UPDATE t SET q = 40000", "22003").await;
    assert_eq!(
        lines(root, "SELECT id, p, s, w, q FROM t").await,
        ["1|2147483647|32767|5000000000|-"]
    );
}

#[tokio::test]
async fn a_declared_default_or_generation_of_an_enum_or_domain_column_is_checked() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    types(root).await;
    refused(root, "CREATE TABLE x (c mood DEFAULT 'zzz')", "22P02").await;
    refused(root, "CREATE TABLE x (c mood DEFAULT (1 + 0))", "42804").await;
    refused(
        root,
        "CREATE TABLE x (id INT, c mood GENERATED ALWAYS AS (id) STORED)",
        "42804",
    )
    .await;
    refused(root, "CREATE TABLE x (p posint DEFAULT 'x')", "42804").await;

    ok(root, "CREATE TABLE m (id INT, c mood DEFAULT 'a'::mood)").await;
    ok(root, "INSERT INTO m (id) VALUES (1)").await;
    assert_eq!(lines(root, "SELECT id, c FROM m").await, ["1|a"]);

    ok(root, "CREATE TABLE d (id INT, p posint DEFAULT 0)").await;
    refused(root, "INSERT INTO d (id) VALUES (1)", "23514").await;
    ok(root, "INSERT INTO d (id, p) VALUES (1, 1)").await;

    ok(root, "CREATE TABLE n (id INT, p posint DEFAULT 2.5)").await;
    ok(root, "INSERT INTO n (id) VALUES (1)").await;
    assert_eq!(lines(root, "SELECT id, p FROM n").await, ["1|3"]);

    ok(
        root,
        "CREATE TABLE g (id INT, p posint GENERATED ALWAYS AS (id - 5) STORED)",
    )
    .await;
    refused(root, "INSERT INTO g (id) VALUES (1)", "23514").await;
    ok(root, "INSERT INTO g (id) VALUES (9)").await;
    assert_eq!(lines(root, "SELECT id, p FROM g").await, ["9|4"]);
}

#[tokio::test]
async fn a_domain_column_holds_the_length_and_precision_of_its_base_type() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE DOMAIN code AS VARCHAR(3)",
        "CREATE DOMAIN pair AS CHAR(2)",
        "CREATE DOMAIN price AS NUMERIC(5, 2)",
        "CREATE DOMAIN flags AS BIT(3)",
        "CREATE DOMAIN scores AS NUMERIC(3, 1)[]",
        "CREATE DOMAIN shorts AS SMALLINT[]",
        "CREATE TABLE t (id INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE TABLE empty (id INT)",
    ] {
        ok(root, sql).await;
    }
    // A default the base type does not hold is refused, whether or not there are rows to fill.
    for table in ["t", "empty"] {
        for (column, code) in [
            ("c code DEFAULT 'abcd'", "22001"),
            ("c pair DEFAULT 'abc'", "22001"),
            ("c price DEFAULT 1234.567", "22003"),
            ("c flags DEFAULT B'1010'", "22026"),
            ("c scores DEFAULT ARRAY[123.4]", "22003"),
            ("c shorts DEFAULT ARRAY[40000]", "22003"),
        ] {
            refused(
                root,
                &format!("ALTER TABLE {table} ADD COLUMN {column}"),
                code,
            )
            .await;
        }
    }
    // So is a generated value of a row there is.
    refused(
        root,
        "ALTER TABLE t ADD COLUMN g code GENERATED ALWAYS AS ('abcd' || id) STORED",
        "22001",
    )
    .await;
    refused(
        root,
        "ALTER TABLE t ADD COLUMN g price GENERATED ALWAYS AS (id * 1000.005) STORED",
        "22003",
    )
    .await;
    ok(
        root,
        "ALTER TABLE empty ADD COLUMN g code GENERATED ALWAYS AS ('abcd' || id) STORED",
    )
    .await;
    refused(root, "INSERT INTO empty (id) VALUES (1)", "22001").await;
    // A value that fits is stored as the base type stores it: blanks past the length are cut, a
    // number is rounded to its scale.
    for sql in [
        "ALTER TABLE t ADD COLUMN c code DEFAULT 'ab   '",
        "ALTER TABLE t ADD COLUMN p price DEFAULT 1.239",
        "ALTER TABLE t ADD COLUMN s scores DEFAULT ARRAY[12.34]",
        "ALTER TABLE t ADD COLUMN g price GENERATED ALWAYS AS (id * 1.005) STORED",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(
        lines(root, "SELECT c, length(c), p, s, g FROM t").await,
        ["ab |3|1.24|{12.3}|1.01"]
    );
    // A column `CREATE TABLE` declares holds an array element as the base type does.
    ok(root, "CREATE TABLE a (id INT, s scores, h shorts)").await;
    refused(
        root,
        "INSERT INTO a (id, s) VALUES (1, ARRAY[123.4])",
        "22003",
    )
    .await;
    refused(
        root,
        "INSERT INTO a (id, h) VALUES (1, ARRAY[40000])",
        "22003",
    )
    .await;
    ok(root, "INSERT INTO a VALUES (1, ARRAY[12.34], ARRAY[7])").await;
    assert_eq!(lines(root, "SELECT s, h FROM a").await, ["{12.3}|{7}"]);
    // Its default is checked when a row takes it.
    ok(root, "CREATE TABLE d (id INT, c code DEFAULT 'abcd')").await;
    refused(root, "INSERT INTO d (id) VALUES (1)", "22001").await;
}

#[tokio::test]
async fn an_added_default_is_read_as_its_column_type() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE full (id INT)",
        "INSERT INTO full VALUES (1)",
        "CREATE TABLE empty (id INT)",
    ] {
        ok(root, sql).await;
    }
    // A quoted default is read as the column's type, as an INSERT reads it, for the rows there
    // are and for each row added later.
    for table in ["full", "empty"] {
        for sql in [
            "ADD COLUMN i INT DEFAULT '0'",
            "ADD COLUMN s SMALLINT DEFAULT '7'",
            "ADD COLUMN b BIGINT DEFAULT '-5'",
            "ADD COLUMN t BOOLEAN DEFAULT 't'",
            "ADD COLUMN y BOOLEAN DEFAULT 'yes'",
            "ADD COLUMN n NUMERIC(5, 2) DEFAULT '1.239'",
        ] {
            ok(root, &format!("ALTER TABLE {table} {sql}")).await;
        }
        ok(root, &format!("INSERT INTO {table} (id) VALUES (2)")).await;
    }
    for table in ["full", "empty"] {
        assert_eq!(
            lines(
                root,
                &format!("SELECT id, i, s, b, t, y, n FROM {table} ORDER BY id")
            )
            .await,
            if table == "full" {
                vec!["1|0|7|-5|true|true|1.24", "2|0|7|-5|true|true|1.24"]
            } else {
                vec!["2|0|7|-5|true|true|1.24"]
            },
            "{table}"
        );
    }
    // A default that does not read as the column's type is refused when a row takes it: at once
    // when there are rows to fill, and at the first row that takes it on an empty table, which a
    // row that names the column does not.
    for (column, code) in [
        ("c TIMESTAMP DEFAULT 'infinity'", "22007"),
        ("c DATE DEFAULT 'today'", "22007"),
        ("c NUMERIC DEFAULT 'Infinity'", "22003"),
        ("c INTERVAL DEFAULT 'P1Y'", "22P02"),
        ("c MONEY DEFAULT '$1.50'", "22P02"),
        ("c INT DEFAULT 'zero'", "42804"),
    ] {
        refused(root, &format!("ALTER TABLE full ADD COLUMN {column}"), code).await;
        ok(root, "CREATE TABLE e (id INT)").await;
        ok(root, &format!("ALTER TABLE e ADD COLUMN {column}")).await;
        refused(root, "INSERT INTO e (id) VALUES (1)", code).await;
        ok(root, "INSERT INTO e (id, c) VALUES (2, NULL)").await;
        assert_eq!(
            lines(root, "SELECT id, c FROM e").await,
            ["2|-"],
            "{column}"
        );
        ok(root, "DROP TABLE e").await;
    }
    // A volatile default fills each row with a value of its own, so with no row to fill it is
    // not checked yet; with rows it is.
    let volatile = "c VARCHAR(3) DEFAULT left(md5(random()::text), 4)";
    refused(
        root,
        &format!("ALTER TABLE full ADD COLUMN {volatile}"),
        "22001",
    )
    .await;
    ok(root, "CREATE TABLE e (id INT)").await;
    ok(root, &format!("ALTER TABLE e ADD COLUMN {volatile}")).await;
    refused(root, "INSERT INTO e (id) VALUES (1)", "22001").await;
    ok(root, "INSERT INTO e (id, c) VALUES (2, 'abc')").await;
    ok(root, "DROP TABLE e").await;
    // A default that reads as the type is still held to its length, precision, bit length and
    // labels on an empty table.
    ok(root, "CREATE TYPE mood AS ENUM ('sad', 'ok')").await;
    ok(root, "CREATE TABLE bare (id INT)").await;
    for (column, code) in [
        ("c VARCHAR(3) DEFAULT 'abcd'", "22001"),
        ("c NUMERIC(5, 2) DEFAULT '1234.5'", "22003"),
        ("c NUMERIC(5, 2) DEFAULT 1234.5", "22003"),
        ("c BIT(3) DEFAULT '1010'", "22026"),
        ("c BIT(3) DEFAULT B'1010'", "22026"),
        ("c SMALLINT DEFAULT '40000'", "22003"),
        ("c mood DEFAULT 'happy'", "22P02"),
    ] {
        refused(root, &format!("ALTER TABLE bare ADD COLUMN {column}"), code).await;
    }
    assert_eq!(lines(root, "SELECT count(*) FROM bare").await, ["0"]);
}

#[tokio::test]
async fn a_declared_default_is_read_as_its_column_type() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE DOMAIN pos AS INT CHECK (VALUE > 0)",
        "CREATE TABLE c (id INT, i INT DEFAULT '0', b BOOLEAN DEFAULT 't', p pos DEFAULT '5')",
        "INSERT INTO c (id) VALUES (1)",
        "CREATE TABLE full (id INT)",
        "INSERT INTO full VALUES (1)",
        "ALTER TABLE full ADD COLUMN p pos DEFAULT '5'",
        "CREATE TABLE bare (id INT)",
        "ALTER TABLE bare ADD COLUMN p pos DEFAULT '6'",
        "INSERT INTO bare (id) VALUES (1)",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(
        lines(root, "SELECT id, i, b, p FROM c").await,
        ["1|0|true|5"]
    );
    assert_eq!(lines(root, "SELECT id, p FROM full").await, ["1|5"]);
    assert_eq!(lines(root, "SELECT id, p FROM bare").await, ["1|6"]);
    // A quoted integer out of the column's range is refused where the column is declared, whether
    // the table has rows or not.
    for (column, code) in [
        ("c SMALLINT DEFAULT '40000'", "22003"),
        ("c INT DEFAULT '2147483648'", "22003"),
        ("c pos DEFAULT '2147483648'", "22003"),
    ] {
        refused(root, &format!("CREATE TABLE d ({column})"), code).await;
        refused(root, &format!("ALTER TABLE full ADD COLUMN {column}"), code).await;
        refused(root, &format!("ALTER TABLE bare ADD COLUMN {column}"), code).await;
    }
}

#[tokio::test]
async fn an_added_array_default_takes_the_declared_element() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE full (id INT)",
        "INSERT INTO full VALUES (1)",
        "ALTER TABLE full ADD COLUMN n NUMERIC(3, 1)[] DEFAULT ARRAY[12.34, 1.25]",
        "INSERT INTO full (id) VALUES (2)",
        "CREATE TABLE bare (id INT)",
    ] {
        ok(root, sql).await;
    }
    // The rows there are take the default as a row added later does, each element rounded.
    assert_eq!(
        lines(root, "SELECT id, n FROM full ORDER BY id").await,
        ["1|{12.3,1.3}", "2|{12.3,1.3}"]
    );
    // An element out of the declared element's range is refused, rows or not.
    for table in ["full", "bare"] {
        for (column, code) in [
            ("c INT[] DEFAULT ARRAY[3000000000]", "22003"),
            ("c SMALLINT[] DEFAULT ARRAY[40000]", "22003"),
            ("c NUMERIC(3, 1)[] DEFAULT ARRAY[123.4]", "22003"),
        ] {
            refused(
                root,
                &format!("ALTER TABLE {table} ADD COLUMN {column}"),
                code,
            )
            .await;
        }
    }
    assert_eq!(lines(root, "SELECT count(*) FROM bare").await, ["0"]);
}
