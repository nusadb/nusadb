//! What a write through a view, a write under an alias and a row lock are checked and resolved
//! against.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{DENIED, Db, ok, one, refused};

async fn viewed(db: &mut Db) {
    for sql in [
        "CREATE TABLE t (id INT, a TEXT)",
        "INSERT INTO t VALUES (1, 'x')",
        "CREATE VIEW v AS SELECT id, a FROM t WHERE t.id < 100",
    ] {
        ok(&mut db.root, sql).await;
    }
}

#[tokio::test]
async fn returning_names_the_view_and_not_its_base_table() {
    let mut db = Db::new().await;
    viewed(&mut db).await;
    assert_eq!(
        one(
            &mut db.root,
            "UPDATE v SET a = 'y' RETURNING row_to_json(v)"
        )
        .await,
        r#"{"id": 1, "a": "y"}"#
    );
    assert_eq!(
        one(&mut db.root, "UPDATE v SET a = 'y' RETURNING v.a").await,
        "y"
    );
    assert_eq!(
        one(
            &mut db.root,
            "DELETE FROM v WHERE id = 1 RETURNING row_to_json(v)"
        )
        .await,
        r#"{"id": 1, "a": "y"}"#
    );
    assert_eq!(
        one(
            &mut db.root,
            "INSERT INTO v VALUES (2, 'n') RETURNING row_to_json(v)"
        )
        .await,
        r#"{"id": 2, "a": "n"}"#
    );
    refused(
        &mut db.root,
        "UPDATE v SET a = 'z' RETURNING row_to_json(t)",
        "42703",
    )
    .await;
    refused(
        &mut db.root,
        "DELETE FROM v RETURNING row_to_json(t)",
        "42703",
    )
    .await;
    refused(
        &mut db.root,
        "INSERT INTO v VALUES (3, 'n') RETURNING row_to_json(t)",
        "42703",
    )
    .await;
    assert_eq!(one(&mut db.root, "SELECT a FROM t").await, "n");
}

#[tokio::test]
async fn a_write_through_a_view_keeps_the_view_filter_and_takes_an_alias() {
    let mut db = Db::new().await;
    viewed(&mut db).await;
    ok(&mut db.root, "INSERT INTO t VALUES (200, 'hidden')").await;
    assert_eq!(
        one(&mut db.root, "UPDATE v AS z SET a = 'y' RETURNING z.id").await,
        "1"
    );
    ok(&mut db.root, "UPDATE v SET a = 'y' WHERE v.id = 200").await;
    assert_eq!(
        one(&mut db.root, "SELECT a FROM t WHERE id = 200").await,
        "hidden"
    );
    ok(&mut db.root, "DELETE FROM v").await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM t").await, "1");
}

async fn parent_and_child(db: &mut Db) {
    for sql in [
        "CREATE TABLE ip (id INT, who TEXT, v INT)",
        "CREATE TABLE ic (extra INT) INHERITS (ip)",
        "INSERT INTO ip VALUES (1, 'a', 1)",
        "INSERT INTO ic VALUES (2, 'b', 2, 0)",
    ] {
        ok(&mut db.root, sql).await;
    }
}

#[tokio::test]
async fn a_view_over_an_inheritance_parent_reaches_its_children() {
    let mut db = Db::new().await;
    parent_and_child(&mut db).await;
    ok(
        &mut db.root,
        "CREATE VIEW ipv AS SELECT id, who, v FROM ip WHERE ip.id < 100",
    )
    .await;
    assert_eq!(
        one(
            &mut db.root,
            "UPDATE ipv SET v = v + 1 WHERE id = 2 RETURNING v"
        )
        .await,
        "3"
    );
    assert_eq!(one(&mut db.root, "SELECT v FROM ic").await, "3");
    assert_eq!(
        one(&mut db.root, "DELETE FROM ipv WHERE id = 2 RETURNING who").await,
        "b"
    );
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM ip").await, "1");
}

#[tokio::test]
async fn a_view_over_only_its_parent_leaves_the_children_alone() {
    let mut db = Db::new().await;
    parent_and_child(&mut db).await;
    for sql in [
        "CREATE VIEW ipo AS SELECT * FROM ONLY ip",
        "CREATE VIEW ipall AS SELECT * FROM ip",
        "CREATE TABLE pt (id INT, v INT) PARTITION BY RANGE (id)",
        "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (100)",
        "INSERT INTO pt VALUES (11, 1)",
        "CREATE VIEW pto AS SELECT * FROM ONLY pt",
    ] {
        ok(&mut db.root, sql).await;
    }
    ok(&mut db.root, "UPDATE ipo SET v = 100").await;
    ok(&mut db.root, "DELETE FROM ipo WHERE id = 2").await;
    assert_eq!(one(&mut db.root, "SELECT v FROM ic").await, "2");
    ok(&mut db.root, "INSERT INTO ipo VALUES (3, 'c', 3)").await;
    assert_eq!(
        one(
            &mut db.root,
            "SELECT string_agg(id || ':' || v, ',' ORDER BY id) FROM ip"
        )
        .await,
        "1:100,2:2,3:3"
    );
    ok(&mut db.root, "DELETE FROM ipo").await;
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM ic").await, "1");
    // An ONLY written on the view does not narrow it: the view's own definition decides.
    ok(&mut db.root, "UPDATE ONLY ipall SET v = 7").await;
    assert_eq!(one(&mut db.root, "SELECT v FROM ic").await, "7");
    ok(&mut db.root, "UPDATE pto SET v = 9").await;
    ok(&mut db.root, "DELETE FROM pto").await;
    assert_eq!(
        one(&mut db.root, "SELECT id || ':' || v FROM pt").await,
        "11:1"
    );
}

#[tokio::test]
async fn a_view_check_option_covers_the_children_of_its_parent() {
    let mut db = Db::new().await;
    parent_and_child(&mut db).await;
    ok(
        &mut db.root,
        "CREATE VIEW ipv AS SELECT id, who, v FROM ip WHERE ip.v < 100 WITH CHECK OPTION",
    )
    .await;
    refused(&mut db.root, "UPDATE ipv SET v = 500 WHERE id = 2", "44000").await;
    refused(&mut db.root, "UPDATE ipv SET v = 500 WHERE id = 1", "44000").await;
    ok(&mut db.root, "UPDATE ipv SET v = 50").await;
}

#[tokio::test]
async fn a_policy_naming_its_table_applies_under_an_alias() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE p (id INT, who TEXT, v INT)",
        "INSERT INTO p VALUES (1, 'alice', 1), (2, 'owner', 2)",
        "ALTER TABLE p ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY mine ON p FOR ALL USING (p.who = current_user) \
         WITH CHECK (p.who = current_user)",
        "GRANT SELECT, UPDATE, DELETE ON p TO alice",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(one(&mut db.alice, "SELECT count(*) FROM p AS x").await, "1");
    assert_eq!(
        one(&mut db.alice, "UPDATE p AS x SET v = 9 RETURNING x.id").await,
        "1"
    );
    refused(
        &mut db.alice,
        "UPDATE p AS x SET who = 'owner' WHERE x.id = 1",
        DENIED,
    )
    .await;
    assert_eq!(
        one(&mut db.alice, "DELETE FROM p AS x RETURNING x.id").await,
        "1"
    );
    assert_eq!(one(&mut db.root, "SELECT count(*) FROM p").await, "1");
}

#[tokio::test]
async fn a_row_lock_needs_update_beside_select() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE f (id INT, a TEXT, b TEXT)",
        "INSERT INTO f VALUES (1, 'x', 'y')",
    ] {
        ok(&mut db.owner, sql).await;
    }
    let locks = [
        "SELECT id FROM f FOR UPDATE",
        "SELECT id FROM f FOR SHARE",
        "SELECT id FROM f FOR UPDATE NOWAIT",
        "SELECT id FROM f FOR UPDATE SKIP LOCKED",
        "SELECT id FROM f AS g FOR UPDATE OF g",
    ];
    ok(&mut db.owner, "GRANT SELECT ON f TO alice").await;
    ok(&mut db.alice, "SELECT id FROM f").await;
    for sql in locks {
        refused(&mut db.alice, sql, DENIED).await;
    }
    ok(&mut db.owner, "GRANT DELETE ON f TO alice").await;
    for sql in locks {
        refused(&mut db.alice, sql, DENIED).await;
    }
    ok(&mut db.owner, "GRANT UPDATE (a) ON f TO alice").await;
    for sql in locks {
        ok(&mut db.alice, sql).await;
    }
    ok(&mut db.owner, "REVOKE UPDATE (a) ON f FROM alice").await;
    for sql in locks {
        refused(&mut db.alice, sql, DENIED).await;
    }
    ok(&mut db.owner, "GRANT UPDATE ON f TO alice").await;
    for sql in locks {
        ok(&mut db.alice, sql).await;
    }
    // UPDATE alone reads nothing.
    ok(&mut db.owner, "REVOKE SELECT ON f FROM alice").await;
    for sql in locks {
        refused(&mut db.alice, sql, DENIED).await;
    }
}

#[tokio::test]
async fn a_row_lock_on_a_parent_is_checked_on_the_parent() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE TABLE p (id INT) PARTITION BY RANGE (id)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "INSERT INTO p VALUES (1)",
        "GRANT SELECT ON p TO alice",
    ] {
        ok(&mut db.owner, sql).await;
    }
    refused(&mut db.alice, "SELECT id FROM p FOR UPDATE", DENIED).await;
    ok(&mut db.owner, "GRANT UPDATE ON p TO alice").await;
    ok(&mut db.alice, "SELECT id FROM p FOR UPDATE").await;
}
