//! Every `SET` expression of an `UPDATE` reads the row as it was before the update, so the
//! assignments are simultaneous: `SET a = b, b = a` swaps two columns. This holds for a plain
//! `UPDATE` found by key or by scan, with `RETURNING` and beside `SET ... = DEFAULT`, for `UPDATE
//! ... FROM`, `ON CONFLICT DO UPDATE` and `MERGE`, for a write through a view or its `INSTEAD OF`
//! trigger, and for what reads the new row: a `BEFORE UPDATE` trigger, a generated column, the
//! partition a row moves to, an inheritance child and a row-level security `WITH CHECK`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, run_as};

/// The rows of `sql` as `a,b|c,d`, run over the extended protocol when `extended`.
async fn answer(conn: &mut Conn, sql: &str, extended: bool) -> String {
    match run_as(conn, sql, extended).await {
        Ok(rows) => rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| v.as_deref().unwrap_or("NULL"))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join("|"),
        Err(code) => format!("ERR {code}"),
    }
}

/// The columns of row `id` of `table`, as `a,b,...`.
async fn row_of(conn: &mut Conn, table: &str, columns: &str, id: i32) -> String {
    answer(
        conn,
        &format!("SELECT {columns} FROM {table} WHERE id = {id}"),
        false,
    )
    .await
}

#[tokio::test]
async fn each_set_expression_reads_the_row_before_the_update() {
    for extended in [false, true] {
        let mut db = Db::new().await;
        let root = &mut db.root;
        ok(
            root,
            "CREATE TABLE sw (id INT PRIMARY KEY, a INT, b INT, n INT DEFAULT 0)",
        )
        .await;
        ok(root, "INSERT INTO sw VALUES (1, 10, 20, 5), (2, 30, 40, 6)").await;
        let reset = "UPDATE sw SET a = 10, b = 20, n = 5 WHERE id = 1";
        // (statement, the columns read back, what row 1 then holds or the statement returns)
        for (sql, columns, want) in [
            ("UPDATE sw SET a = b, b = a WHERE id = 1", "a, b", "20,10"),
            ("UPDATE sw SET a = b, b = a WHERE a < 15", "a, b", "20,10"),
            (
                "UPDATE sw SET a = a + 1, b = a + 100 WHERE id = 1",
                "a, b",
                "11,110",
            ),
            ("UPDATE sw SET n = 12, b = n WHERE id = 1", "n, b", "12,5"),
            (
                "UPDATE sw SET n = DEFAULT, a = n WHERE id = 1",
                "n, a",
                "0,5",
            ),
            (
                "UPDATE sw SET b = a, a = b, n = a + b WHERE id = 1",
                "a, b, n",
                "20,10,30",
            ),
            (
                "UPDATE sw SET a = sw.b, b = sw.a FROM (VALUES (1)) AS v(x) WHERE sw.id = v.x",
                "a, b",
                "20,10",
            ),
            (
                "INSERT INTO sw VALUES (1, 7, 0, 0) ON CONFLICT (id) DO UPDATE SET a = sw.b, b = \
                 sw.a + excluded.a",
                "a, b",
                "20,17",
            ),
            (
                "MERGE INTO sw USING (VALUES (1)) AS v(x) ON sw.id = v.x WHEN MATCHED THEN UPDATE \
                 SET a = b, b = a",
                "a, b",
                "20,10",
            ),
        ] {
            ok(root, reset).await;
            answer(root, sql, extended).await;
            assert_eq!(
                row_of(root, "sw", columns, 1).await,
                want,
                "`{sql}` (extended: {extended})"
            );
        }
        // RETURNING reports the new row; the row the WHERE passes over keeps its values.
        ok(root, reset).await;
        assert_eq!(
            answer(
                root,
                "UPDATE sw SET a = b, b = a WHERE id = 1 RETURNING a, b",
                extended
            )
            .await,
            "20,10"
        );
        assert_eq!(row_of(root, "sw", "a, b", 2).await, "30,40");
        // Three columns rotated, and a later expression over columns an earlier one sets.
        ok(
            root,
            "CREATE TABLE r3 (id INT PRIMARY KEY, x INT, y INT, z INT)",
        )
        .await;
        ok(root, "INSERT INTO r3 VALUES (1, 1, 2, 3)").await;
        answer(root, "UPDATE r3 SET x = y, y = z, z = x", extended).await;
        assert_eq!(row_of(root, "r3", "x, y, z", 1).await, "2,3,1");
        answer(
            root,
            "UPDATE r3 SET x = x + y + z, y = x * 10, z = y - x",
            extended,
        )
        .await;
        assert_eq!(row_of(root, "r3", "x, y, z", 1).await, "6,20,1");
    }
}

/// What reads the new row sees the values computed from the old one: a `BEFORE UPDATE` trigger's
/// `NEW`, a generated column, a view's `INSTEAD OF` trigger and a write through a view.
#[tokio::test]
async fn triggers_generated_columns_and_views_see_the_simultaneous_values() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE bt (id INT PRIMARY KEY, a INT, b INT)").await;
    ok(root, "CREATE TABLE btlog (a INT, b INT)").await;
    ok(root, "INSERT INTO bt VALUES (1, 1, 2)").await;
    ok(
        root,
        "CREATE TRIGGER bt_bu BEFORE UPDATE ON bt FOR EACH ROW INSERT INTO btlog VALUES (NEW.a, \
         NEW.b)",
    )
    .await;
    ok(root, "UPDATE bt SET a = b, b = a").await;
    assert_eq!(row_of(root, "bt", "a, b", 1).await, "2,1");
    assert_eq!(answer(root, "SELECT a, b FROM btlog", false).await, "2,1");

    ok(
        root,
        "CREATE TABLE gt (id INT PRIMARY KEY, a INT, b INT, g INT GENERATED ALWAYS AS (a * 10 + \
         b) STORED)",
    )
    .await;
    ok(root, "INSERT INTO gt (id, a, b) VALUES (1, 1, 2)").await;
    ok(root, "UPDATE gt SET a = b, b = a").await;
    assert_eq!(row_of(root, "gt", "a, b, g", 1).await, "2,1,21");

    ok(root, "CREATE VIEW vbt AS SELECT * FROM bt").await;
    ok(root, "UPDATE vbt SET a = b, b = a WHERE id = 1").await;
    assert_eq!(row_of(root, "bt", "a, b", 1).await, "1,2");

    ok(root, "CREATE TABLE ib (id INT PRIMARY KEY, a INT, b INT)").await;
    ok(root, "INSERT INTO ib VALUES (1, 1, 2)").await;
    ok(
        root,
        "CREATE VIEW iv AS SELECT id, a, b FROM ib WHERE id > 0 GROUP BY id, a, b",
    )
    .await;
    ok(
        root,
        "CREATE TRIGGER iv_upd INSTEAD OF UPDATE ON iv FOR EACH ROW UPDATE ib SET a = NEW.a, b = \
         NEW.b WHERE id = OLD.id",
    )
    .await;
    ok(root, "UPDATE iv SET a = b, b = a WHERE id = 1").await;
    assert_eq!(row_of(root, "ib", "a, b", 1).await, "2,1");
}

/// A row whose new values move it to another partition lands there with them, a parent's update
/// reaches its inheritance children so, and a row-level security `WITH CHECK` judges them.
#[tokio::test]
async fn partitions_children_and_policies_see_the_simultaneous_values() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(
        root,
        "CREATE TABLE pt (id INT, a INT, b INT) PARTITION BY RANGE (a)",
    )
    .await;
    ok(
        root,
        "CREATE TABLE pt_lo PARTITION OF pt FOR VALUES FROM (0) TO (100)",
    )
    .await;
    ok(
        root,
        "CREATE TABLE pt_hi PARTITION OF pt FOR VALUES FROM (100) TO (1000)",
    )
    .await;
    ok(root, "INSERT INTO pt VALUES (1, 5, 500)").await;
    ok(root, "UPDATE pt SET a = b, b = a").await;
    assert_eq!(row_of(root, "pt_hi", "a, b", 1).await, "500,5");
    assert_eq!(one(root, "SELECT count(*) FROM pt_lo").await, "0");

    ok(root, "CREATE TABLE ip (id INT, a INT, b INT)").await;
    ok(root, "CREATE TABLE ic (c INT) INHERITS (ip)").await;
    ok(root, "INSERT INTO ic VALUES (1, 3, 4, 0)").await;
    ok(root, "INSERT INTO ip VALUES (2, 5, 6)").await;
    ok(root, "UPDATE ip SET a = b, b = a").await;
    assert_eq!(
        answer(root, "SELECT id, a, b FROM ip ORDER BY id", false).await,
        "1,4,3|2,6,5"
    );

    ok(root, "CREATE TABLE rt (id INT PRIMARY KEY, a INT, b INT)").await;
    ok(root, "INSERT INTO rt VALUES (1, 10, 20)").await;
    ok(root, "GRANT SELECT, UPDATE ON rt TO alice").await;
    ok(root, "ALTER TABLE rt ENABLE ROW LEVEL SECURITY").await;
    ok(
        root,
        "CREATE POLICY rp ON rt FOR ALL TO alice USING (true) WITH CHECK (a > b)",
    )
    .await;
    ok(&mut db.alice, "UPDATE rt SET a = b, b = a").await;
    assert_eq!(row_of(&mut db.root, "rt", "a, b", 1).await, "20,10");
}
