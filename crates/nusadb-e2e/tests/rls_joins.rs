//! A table under row-level security can be joined, by every join kind, with itself, with another
//! protected table and with an unprotected one, and used as the source of `UPDATE ... FROM` and
//! `DELETE ... USING`, by a role its policies apply to. Each protected table is filtered by its
//! own policies before the join: no hidden row reaches the join condition, the WHERE, the select
//! list or an error message.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, refused, run_as};

/// The rows of `sql`, cells joined with `|` (`NULL` as `-`), rows with `;`, over either protocol.
async fn rows_as(conn: &mut Conn, sql: &str, extended: bool) -> String {
    run_as(conn, sql, extended)
        .await
        .unwrap_or_else(|code| panic!("`{sql}` was refused with {code}"))
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.clone().unwrap_or_else(|| "-".to_owned()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// `docs` (alice owns 1 and 3, bob 2) and `tags` (only `shown` rows visible) under row-level
/// security, `users` without it; `alice` may read and write all three.
async fn setup(db: &mut Db) {
    for sql in [
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, n INT)",
        "INSERT INTO users VALUES (1, 'alice', 0), (2, 'bob', 0), (3, 'carol', 0)",
        "CREATE TABLE docs (id INT PRIMARY KEY, owner TEXT, uid INT, body TEXT)",
        "INSERT INTO docs VALUES (1, 'alice', 1, 'a1'), (2, 'bob', 2, 'b2'), (3, 'alice', 3, 'a3')",
        "CREATE TABLE tags (doc INT, tag TEXT, shown BOOLEAN)",
        "INSERT INTO tags VALUES (1, 'x', true), (2, 'y', true), (3, 'z', false)",
        "GRANT ALL ON users, docs, tags TO alice",
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE tags ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY own ON docs USING (owner = current_user)",
        "CREATE POLICY shown ON tags USING (shown)",
    ] {
        ok(&mut db.root, sql).await;
    }
}

#[tokio::test]
async fn every_join_kind_sees_only_the_rows_each_tables_policies_grant() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    let cases = [
        (
            "SELECT u.name, d.id FROM users u JOIN docs d ON d.uid = u.id ORDER BY 2",
            "alice|1;carol|3",
        ),
        (
            "SELECT u.name, d.id FROM users u LEFT JOIN docs d ON d.uid = u.id ORDER BY 1",
            "alice|1;bob|-;carol|3",
        ),
        (
            "SELECT u.name, d.id FROM docs d RIGHT JOIN users u ON d.uid = u.id ORDER BY 1",
            "alice|1;bob|-;carol|3",
        ),
        (
            "SELECT u.name, d.id FROM users u FULL JOIN docs d ON d.uid = u.id ORDER BY 1",
            "alice|1;bob|-;carol|3",
        ),
        (
            "SELECT d.id, t.tag FROM docs d JOIN tags t ON t.doc = d.id ORDER BY 1",
            "1|x",
        ),
        (
            "SELECT d.id, t.tag FROM docs d LEFT JOIN tags t ON t.doc = d.id ORDER BY 1",
            "1|x;3|-",
        ),
        (
            "SELECT t.tag, d.id FROM tags t FULL JOIN docs d ON t.doc = d.id ORDER BY 1, 2",
            "x|1;y|-;-|3",
        ),
        (
            "SELECT a.id, b.id FROM docs a JOIN docs b ON a.owner = b.owner ORDER BY 1, 2",
            "1|1;1|3;3|1;3|3",
        ),
        ("SELECT count(*) FROM docs CROSS JOIN tags", "4"),
        (
            "SELECT d.id FROM docs d NATURAL JOIN docs ORDER BY 1",
            "1;3",
        ),
        (
            "SELECT u.name FROM users u WHERE u.id IN (SELECT d.uid FROM docs d JOIN tags t \
             ON t.doc = d.id) ORDER BY 1",
            "alice",
        ),
        (
            "WITH v AS (SELECT * FROM docs) SELECT u.name, v.id FROM v JOIN users u \
             ON u.id = v.uid ORDER BY 2",
            "alice|1;carol|3",
        ),
        (
            "SELECT u.name, (SELECT count(*) FROM docs d JOIN tags t ON t.doc = d.id \
             WHERE d.uid = u.id) FROM users u ORDER BY 1",
            "alice|1;bob|0;carol|0",
        ),
        // A filter that fails on a hidden row is never evaluated on one.
        (
            "SELECT d.id FROM docs d JOIN users u ON u.id = d.uid \
             WHERE 1 / (CASE WHEN d.owner = 'bob' THEN 0 ELSE 1 END) = 1 ORDER BY 1",
            "1;3",
        ),
        (
            "SELECT d.id FROM users u JOIN docs d \
             ON u.id = d.uid AND 1 / (CASE WHEN d.owner = 'bob' THEN 0 ELSE 1 END) = 1 ORDER BY 1",
            "1;3",
        ),
        (
            "SELECT d.id FROM docs d JOIN docs e ON e.id = d.id WHERE d.id = 2",
            "",
        ),
    ];
    for extended in [false, true] {
        for (sql, want) in cases {
            assert_eq!(rows_as(&mut db.alice, sql, extended).await, want, "{sql}");
        }
    }
    // A superuser and the owner (here the superuser made the table) see every row.
    assert_eq!(
        rows_as(
            &mut db.root,
            "SELECT count(*) FROM docs d JOIN tags t ON t.doc = d.id",
            false
        )
        .await,
        "3"
    );
    refused(
        &mut db.alice,
        "SELECT d.id FROM docs d JOIN users u ON u.id = d.uid FOR UPDATE",
        "0A000",
    )
    .await;
}

#[tokio::test]
async fn update_from_and_delete_using_read_a_protected_source_through_its_policies() {
    let mut db = Db::new().await;
    setup(&mut db).await;
    ok(
        &mut db.alice,
        "UPDATE users SET n = n + 1 FROM docs d WHERE d.uid = users.id",
    )
    .await;
    assert_eq!(
        rows_as(&mut db.root, "SELECT id, n FROM users ORDER BY 1", false).await,
        "1|1;2|0;3|1"
    );
    ok(
        &mut db.alice,
        "DELETE FROM users USING docs d WHERE d.uid = users.id AND d.id = 2",
    )
    .await;
    assert_eq!(
        rows_as(&mut db.root, "SELECT count(*) FROM users", false).await,
        "3"
    );
    ok(
        &mut db.alice,
        "DELETE FROM users USING tags t WHERE t.doc = users.id",
    )
    .await;
    assert_eq!(
        rows_as(&mut db.root, "SELECT id FROM users ORDER BY 1", false).await,
        "3"
    );
    // A protected target updated from a protected source: the target's policies decide which rows
    // change and check what they become.
    ok(
        &mut db.alice,
        "UPDATE docs SET body = t.tag FROM tags t WHERE t.doc = docs.id",
    )
    .await;
    assert_eq!(
        rows_as(&mut db.root, "SELECT id, body FROM docs ORDER BY 1", false).await,
        "1|x;2|b2;3|a3"
    );
    refused(
        &mut db.alice,
        "UPDATE docs SET owner = 'bob' FROM tags t WHERE t.doc = docs.id",
        "42501",
    )
    .await;
    ok(
        &mut db.alice,
        "DELETE FROM docs USING tags t WHERE t.doc = docs.id",
    )
    .await;
    assert_eq!(
        rows_as(&mut db.root, "SELECT id FROM docs ORDER BY 1", false).await,
        "2;3"
    );
}
