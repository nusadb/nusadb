//! `information_schema.triggers`, `information_schema.nusadb_policies` and
//! `information_schema.nusadb_matviews` list a trigger, a policy or a materialized view only to a
//! role that may see its table, and its condition or query only to the owner.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, run_as, session};

/// The rows of `sql`, each row's cells joined with `|` (`NULL` as `-`), in the order returned.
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

const TRIGGERS: &str = "SELECT event_object_table, trigger_name, event_manipulation, action_order, \
                        action_timing, action_orientation \
                        FROM information_schema.triggers ORDER BY 1, 2, 3";
const TRIGGER_TEXT: &str = "SELECT trigger_name, action_condition, action_statement \
                            FROM information_schema.triggers \
                            WHERE event_manipulation = 'INSERT' ORDER BY 1";
const POLICIES: &str = "SELECT table_name, policy_name, permissive, roles, command, using_clause, \
                        check_clause FROM information_schema.nusadb_policies ORDER BY 1, 2";
const MATVIEWS: &str = "SELECT table_schema, table_name, view_definition IS NOT NULL \
                        FROM information_schema.nusadb_matviews ORDER BY 2";

/// `owner` owns `t`, `u`, `hid` and the materialized views; `alice` holds SELECT on `t` and on
/// `mt`, `carol` INSERT on `t`, `dave` UPDATE on column `b` of `u`, `erin` SELECT on column `a` of
/// `u`, `mem` is a member of `owner`, `bob` holds nothing.
async fn setup(db: &mut Db) -> [Conn; 5] {
    for sql in [
        "CREATE ROLE bob LOGIN",
        "CREATE ROLE carol LOGIN",
        "CREATE ROLE dave LOGIN",
        "CREATE ROLE erin LOGIN",
        "CREATE ROLE mem LOGIN",
        "GRANT owner TO mem",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE t (a INT PRIMARY KEY, b INT)",
        "CREATE TABLE u (a INT PRIMARY KEY, b INT)",
        "CREATE TABLE hid (a INT PRIMARY KEY)",
        "CREATE TABLE log (a INT)",
        "CREATE FUNCTION note() RETURNS TRIGGER LANGUAGE nusascript AS $$ BEGIN \
         INSERT INTO log VALUES (NEW.a); RETURN NEW; END $$",
        "CREATE TRIGGER t_note BEFORE INSERT OR UPDATE ON t FOR EACH ROW WHEN (NEW.b > 0) \
         EXECUTE FUNCTION note()",
        "CREATE TRIGGER t_after AFTER INSERT ON t FOR EACH ROW INSERT INTO log VALUES (NEW.a)",
        "CREATE TRIGGER t_also BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION note()",
        "CREATE TRIGGER t_stmt AFTER DELETE ON t FOR EACH STATEMENT EXECUTE FUNCTION note()",
        "CREATE TRIGGER u_note AFTER UPDATE ON u FOR EACH ROW EXECUTE FUNCTION note()",
        "CREATE TRIGGER hid_note AFTER INSERT ON hid FOR EACH ROW EXECUTE FUNCTION note()",
        "CREATE MATERIALIZED VIEW mt AS SELECT a FROM t",
        "CREATE MATERIALIZED VIEW mh AS SELECT a FROM hid",
        "GRANT SELECT ON t, mt TO alice",
        "GRANT INSERT ON t TO carol",
        "GRANT UPDATE (b) ON u TO dave",
        "GRANT SELECT (a) ON u TO erin",
    ] {
        ok(&mut db.owner, sql).await;
    }
    for sql in [
        "CREATE POLICY t_read ON t FOR SELECT TO alice USING (a > 0)",
        "CREATE POLICY t_write ON t AS RESTRICTIVE FOR INSERT WITH CHECK (b > 0)",
        "CREATE POLICY hid_all ON hid USING (true)",
    ] {
        ok(&mut db.root, sql).await;
    }
    [
        session(db, "bob").await,
        session(db, "carol").await,
        session(db, "dave").await,
        session(db, "erin").await,
        session(db, "mem").await,
    ]
}

#[tokio::test]
async fn triggers_are_listed_per_event_to_roles_that_may_write_the_table() {
    let mut db = Db::new().await;
    let [mut bob, mut carol, mut dave, mut erin, mut mem] = setup(&mut db).await;
    let of_t = [
        "t|t_after|INSERT|1|AFTER|ROW",
        "t|t_also|INSERT|1|BEFORE|ROW",
        "t|t_note|INSERT|2|BEFORE|ROW",
        "t|t_note|UPDATE|1|BEFORE|ROW",
        "t|t_stmt|DELETE|1|AFTER|STATEMENT",
    ];
    let mut all = vec!["hid|hid_note|INSERT|1|AFTER|ROW"];
    all.extend(of_t);
    all.push("u|u_note|UPDATE|1|AFTER|ROW");
    assert_eq!(lines(&mut db.owner, TRIGGERS).await, all);
    assert_eq!(lines(&mut mem, TRIGGERS).await, all);
    assert_eq!(lines(&mut db.root, TRIGGERS).await, all);
    // SELECT alone, on the table or on a column, does not list a trigger; any other privilege does.
    assert!(lines(&mut db.alice, TRIGGERS).await.is_empty());
    assert!(lines(&mut erin, TRIGGERS).await.is_empty());
    assert!(lines(&mut bob, TRIGGERS).await.is_empty());
    assert_eq!(lines(&mut carol, TRIGGERS).await, of_t);
    assert_eq!(
        lines(&mut dave, TRIGGERS).await,
        ["u|u_note|UPDATE|1|AFTER|ROW"]
    );
    // The condition, and an action written in place, are the owner's to read.
    assert_eq!(
        lines(&mut db.owner, TRIGGER_TEXT).await,
        [
            "hid_note|-|EXECUTE FUNCTION note()",
            "t_after|-|INSERT INTO log VALUES (NEW.a)",
            "t_also|-|EXECUTE FUNCTION note()",
            "t_note|NEW.b > 0|EXECUTE FUNCTION note()",
        ]
    );
    assert_eq!(
        lines(&mut carol, TRIGGER_TEXT).await,
        [
            "t_after|-|-",
            "t_also|-|EXECUTE FUNCTION note()",
            "t_note|-|EXECUTE FUNCTION note()",
        ]
    );
}

#[tokio::test]
async fn a_comment_on_a_column_constraint_or_trigger_goes_with_what_it_describes() {
    let mut db = Db::new().await;
    let [mut bob, mut carol, mut dave, mut erin, _] = setup(&mut db).await;
    for sql in [
        "COMMENT ON TRIGGER t_note ON t IS 'trigger'",
        "COMMENT ON CONSTRAINT t_pkey ON t IS 'key'",
        "COMMENT ON COLUMN t.a IS 'column a of t'",
        "COMMENT ON COLUMN u.a IS 'column a'",
        "COMMENT ON COLUMN u.b IS 'column b'",
    ] {
        ok(&mut db.owner, sql).await;
    }
    let comments = "SELECT description FROM information_schema.nusadb_comments ORDER BY 1";
    let all = ["column a", "column a of t", "column b", "key", "trigger"];
    assert_eq!(lines(&mut db.owner, comments).await, all);
    assert_eq!(lines(&mut db.root, comments).await, all);
    // SELECT on the table lists its columns, not its constraints or triggers.
    assert_eq!(lines(&mut db.alice, comments).await, ["column a of t"]);
    assert_eq!(
        lines(&mut carol, comments).await,
        ["column a of t", "key", "trigger"]
    );
    // A grant on one column lists that column's comment alone.
    assert_eq!(lines(&mut dave, comments).await, ["column b"]);
    assert_eq!(lines(&mut erin, comments).await, ["column a"]);
    assert!(lines(&mut bob, comments).await.is_empty());
}

#[tokio::test]
async fn policies_are_listed_on_the_tables_a_role_may_see() {
    let mut db = Db::new().await;
    let [mut bob, mut carol, _, _, mut mem] = setup(&mut db).await;
    let of_t = [
        "t|t_read|PERMISSIVE|{alice}|SELECT|a > 0|-",
        "t|t_write|RESTRICTIVE|{public}|INSERT|-|b > 0",
    ];
    let mut all = vec!["hid|hid_all|PERMISSIVE|{public}|ALL|true|-"];
    all.extend(of_t);
    assert_eq!(lines(&mut db.root, POLICIES).await, all);
    assert_eq!(lines(&mut db.owner, POLICIES).await, all);
    assert_eq!(lines(&mut mem, POLICIES).await, all);
    assert_eq!(lines(&mut db.alice, POLICIES).await, of_t);
    assert_eq!(lines(&mut carol, POLICIES).await, of_t);
    assert!(lines(&mut bob, POLICIES).await.is_empty());
    // The view is read in the extended protocol the same way.
    assert!(run_as(&mut bob, POLICIES, true).await.unwrap().is_empty());
}

#[tokio::test]
async fn materialized_views_are_listed_with_their_query_to_the_owner() {
    let mut db = Db::new().await;
    let [mut bob, mut carol, _, _, mut mem] = setup(&mut db).await;
    let all = ["public|mh|true", "public|mt|true"];
    assert_eq!(lines(&mut db.owner, MATVIEWS).await, all);
    assert_eq!(lines(&mut mem, MATVIEWS).await, all);
    assert_eq!(lines(&mut db.root, MATVIEWS).await, all);
    assert_eq!(lines(&mut db.alice, MATVIEWS).await, ["public|mt|false"]);
    assert!(lines(&mut carol, MATVIEWS).await.is_empty());
    assert!(lines(&mut bob, MATVIEWS).await.is_empty());
    assert_eq!(
        lines(
            &mut db.owner,
            "SELECT view_definition FROM information_schema.nusadb_matviews \
             WHERE table_name = 'mt'"
        )
        .await,
        ["SELECT a FROM t"]
    );
}

#[tokio::test]
async fn a_grant_rolled_back_lists_nothing_and_set_role_sees_as_the_role() {
    let mut db = Db::new().await;
    let [mut bob, ..] = setup(&mut db).await;
    for sql in [
        "BEGIN",
        "GRANT INSERT ON hid TO bob",
        "SAVEPOINT s",
        "GRANT SELECT ON mh TO bob",
        "ROLLBACK TO SAVEPOINT s",
    ] {
        ok(&mut db.owner, sql).await;
    }
    // Not committed yet: nothing is listed to bob.
    assert!(lines(&mut bob, TRIGGERS).await.is_empty());
    ok(&mut db.owner, "COMMIT").await;
    assert_eq!(
        lines(&mut bob, TRIGGERS).await,
        ["hid|hid_note|INSERT|1|AFTER|ROW"]
    );
    assert_eq!(
        lines(&mut bob, POLICIES).await,
        ["hid|hid_all|PERMISSIVE|{public}|ALL|true|-"]
    );
    assert!(lines(&mut bob, MATVIEWS).await.is_empty());
    ok(&mut db.owner, "REVOKE INSERT ON hid FROM bob").await;
    assert!(lines(&mut bob, TRIGGERS).await.is_empty());
    assert!(lines(&mut bob, POLICIES).await.is_empty());
    // A superuser that sets a role sees what the role sees.
    ok(&mut db.root, "SET ROLE alice").await;
    assert!(lines(&mut db.root, TRIGGERS).await.is_empty());
    assert_eq!(lines(&mut db.root, MATVIEWS).await, ["public|mt|false"]);
    ok(&mut db.root, "RESET ROLE").await;
    assert_eq!(lines(&mut db.root, MATVIEWS).await.len(), 2);
}
