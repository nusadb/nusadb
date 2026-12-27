//! A trigger or a policy statement may name its table with a schema (`ON app.t`). The table is
//! then looked up in that schema only, so two tables of one name in two schemas each keep their own
//! triggers and policies, and `public.t` names the default schema's table whatever the search path.
//! Functions and procedures live in any schema, and a trigger runs one named with its schema.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use std::sync::Arc;

use nusadb_btree::BtreeEngine;
use nusadb_core::StorageEngine;
use wire_session::{Conn, DENIED, Db, ok, one, refused, run};

/// The `src:id` pairs `public.lg` holds, in order.
async fn logged(conn: &mut Conn) -> String {
    one(
        conn,
        "SELECT coalesce(string_agg(src || ':' || CAST(id AS TEXT), ',' ORDER BY src, id), '') \
         FROM public.lg",
    )
    .await
}

/// The `schema.table.name` of every trigger, in order.
async fn triggers(conn: &mut Conn) -> String {
    one(
        conn,
        "SELECT coalesce(string_agg(schema || '.' || \"table\" || '.' || name, ',' \
         ORDER BY schema, \"table\", name), '') FROM nusadb_triggers",
    )
    .await
}

/// The `schema.table.name` of every policy, in order.
async fn policies(conn: &mut Conn) -> String {
    one(
        conn,
        "SELECT coalesce(string_agg(table_schema || '.' || table_name || '.' || policy_name, ',' \
         ORDER BY table_schema, table_name, policy_name), '') \
         FROM information_schema.nusadb_policies",
    )
    .await
}

/// Two schemas `a` and `b` and the default one, each with a table `t (id, v)`, and a log table.
async fn namesakes(root: &mut Conn) {
    for sql in [
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE TABLE a.t (id INT PRIMARY KEY, v INT)",
        "CREATE TABLE b.t (id INT PRIMARY KEY, v INT)",
        "CREATE TABLE public.t (id INT PRIMARY KEY, v INT)",
        "CREATE TABLE public.lg (src TEXT, id INT)",
    ] {
        ok(root, sql).await;
    }
}

#[tokio::test]
async fn a_trigger_statement_acts_on_the_table_of_the_schema_it_names() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    namesakes(root).await;
    ok(
        root,
        "CREATE TRIGGER tr AFTER INSERT ON a.t FOR EACH ROW INSERT INTO public.lg VALUES ('a', NEW.id)",
    )
    .await;
    // The same name on the other schema's table is another trigger.
    ok(
        root,
        "CREATE TRIGGER tr AFTER INSERT ON b.t FOR EACH ROW INSERT INTO public.lg VALUES ('b', NEW.id)",
    )
    .await;
    refused(
        root,
        "CREATE TRIGGER tr AFTER INSERT ON a.t FOR EACH ROW INSERT INTO public.lg VALUES ('x', 0)",
        "42710",
    )
    .await;
    assert_eq!(triggers(root).await, "a.t.tr,b.t.tr");
    for sql in [
        "INSERT INTO a.t VALUES (1, 1)",
        "INSERT INTO b.t VALUES (2, 2)",
        "INSERT INTO public.t VALUES (3, 3)",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(logged(root).await, "a:1,b:2");

    // `public.` names the default schema's table even where the search path finds another first,
    // and an unqualified name still resolves through the search path.
    ok(root, "SET search_path = a, public").await;
    ok(
        root,
        "CREATE TRIGGER pt AFTER INSERT ON public.t FOR EACH ROW INSERT INTO public.lg VALUES ('p', NEW.id)",
    )
    .await;
    ok(
        root,
        "CREATE TRIGGER sp AFTER INSERT ON t FOR EACH ROW INSERT INTO public.lg VALUES ('s', NEW.id)",
    )
    .await;
    ok(root, "RESET search_path").await;
    assert_eq!(triggers(root).await, "a.t.sp,a.t.tr,b.t.tr,public.t.pt");
    // A trigger made through the search path is stored as one made with the schema.
    assert_eq!(
        one(
            root,
            "SELECT count(DISTINCT timing || events || for_each || schema || \"table\") \
             FROM nusadb_triggers WHERE name IN ('tr', 'sp') AND schema = 'a'",
        )
        .await,
        "1"
    );
    ok(root, "INSERT INTO public.t VALUES (4, 4)").await;
    ok(root, "INSERT INTO a.t VALUES (5, 5)").await;
    assert_eq!(logged(root).await, "a:1,a:5,b:2,p:4,s:5");

    // Enabling, disabling, renaming and commenting reach the named schema's trigger only.
    ok(root, "ALTER TABLE b.t DISABLE TRIGGER tr").await;
    ok(root, "INSERT INTO b.t VALUES (6, 6)").await;
    ok(root, "INSERT INTO a.t VALUES (7, 7)").await;
    assert_eq!(logged(root).await, "a:1,a:5,a:7,b:2,p:4,s:5,s:7");
    ok(root, "ALTER TABLE b.t ENABLE TRIGGER tr").await;
    ok(root, "ALTER TRIGGER tr ON b.t RENAME TO tr_b").await;
    assert_eq!(triggers(root).await, "a.t.sp,a.t.tr,b.t.tr_b,public.t.pt");
    ok(root, "COMMENT ON TRIGGER tr ON a.t IS 'on a'").await;
    ok(root, "COMMENT ON TRIGGER tr_b ON b.t IS 'on b'").await;
    refused(root, "COMMENT ON TRIGGER tr ON b.t IS 'x'", "42704").await;
    assert_eq!(
        one(
            root,
            "SELECT string_agg(description, ',' ORDER BY description) \
             FROM information_schema.nusadb_comments WHERE object_type = 'TRIGGER'",
        )
        .await,
        "on a,on b"
    );

    // Dropping on one schema leaves the namesake on the other.
    refused(root, "DROP TRIGGER tr ON b.t", "42704").await;
    ok(root, "DROP TRIGGER IF EXISTS tr ON b.t").await;
    ok(root, "DROP TRIGGER tr ON a.t").await;
    assert_eq!(triggers(root).await, "a.t.sp,b.t.tr_b,public.t.pt");
    ok(root, "INSERT INTO b.t VALUES (8, 8)").await;
    assert!(logged(root).await.ends_with("b:2,b:8,p:4,s:5,s:7"));
}

/// A missing table, an `INSTEAD OF` trigger on another schema's view, a rename and `DROP SCHEMA`.
#[tokio::test]
async fn a_qualified_trigger_target_resolves_like_any_table_reference() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    namesakes(root).await;
    for sql in [
        "INSERT INTO b.t VALUES (6, 6), (8, 8)",
        "CREATE TRIGGER sp AFTER INSERT ON a.t FOR EACH ROW INSERT INTO public.lg VALUES ('s', NEW.id)",
        "CREATE TRIGGER pt AFTER INSERT ON public.t FOR EACH ROW INSERT INTO public.lg VALUES ('p', NEW.id)",
    ] {
        ok(root, sql).await;
    }
    // A schema or table that does not exist is `42P01`, and `IF EXISTS` lets the drop pass.
    for sql in [
        "CREATE TRIGGER x AFTER INSERT ON nosuch.t FOR EACH ROW INSERT INTO public.lg VALUES ('x', 0)",
        "CREATE TRIGGER x AFTER INSERT ON a.nosuch FOR EACH ROW INSERT INTO public.lg VALUES ('x', 0)",
        "DROP TRIGGER x ON nosuch.t",
        "ALTER TRIGGER x ON nosuch.t RENAME TO y",
        "CREATE TRIGGER x AFTER INSERT ON information_schema.tables FOR EACH ROW \
         INSERT INTO public.lg VALUES ('x', 0)",
    ] {
        refused(root, sql, "42P01").await;
    }
    ok(root, "DROP TRIGGER IF EXISTS x ON nosuch.t").await;

    // An INSTEAD OF trigger on a view of another schema.
    ok(root, "CREATE VIEW b.v AS SELECT id, v FROM b.t").await;
    ok(
        root,
        "CREATE TRIGGER vi INSTEAD OF INSERT ON b.v FOR EACH ROW INSERT INTO public.lg VALUES ('v', NEW.id)",
    )
    .await;
    ok(root, "INSERT INTO b.v VALUES (9, 9)").await;
    assert!(logged(root).await.contains("v:9"));
    assert_eq!(
        one(root, "SELECT count(*) FROM b.t WHERE id = 9").await,
        "0"
    );
    ok(
        root,
        "CREATE TRIGGER vd INSTEAD OF DELETE ON b.v FOR EACH ROW INSERT INTO public.lg VALUES ('d', OLD.id)",
    )
    .await;
    ok(
        root,
        "CREATE TRIGGER vu INSTEAD OF UPDATE ON b.v FOR EACH ROW INSERT INTO public.lg VALUES ('u', NEW.v)",
    )
    .await;
    ok(root, "UPDATE b.v SET v = 66 WHERE id = 6").await;
    ok(root, "DELETE FROM b.v WHERE id = 8").await;
    assert_eq!(logged(root).await, "d:8,u:66,v:9");
    assert_eq!(one(root, "SELECT count(*) FROM b.t").await, "2");
    ok(root, "DROP TRIGGER vi ON b.v").await;

    // A renamed table keeps its triggers; dropping a schema drops those of its tables.
    ok(root, "ALTER TABLE a.t RENAME TO t2").await;
    ok(root, "INSERT INTO a.t2 VALUES (10, 10)").await;
    assert_eq!(logged(root).await, "d:8,s:10,u:66,v:9");
    ok(root, "DROP SCHEMA b CASCADE").await;
    assert_eq!(triggers(root).await, "a.t2.sp,public.t.pt");
}

#[tokio::test]
async fn a_trigger_on_another_schemas_table_needs_the_rights_it_needs_on_the_default_one() {
    let mut db = Db::new().await;
    ok(&mut db.root, "CREATE SCHEMA app").await;
    ok(&mut db.root, "GRANT CREATE ON SCHEMA app TO owner").await;
    ok(&mut db.owner, "CREATE TABLE app.t (id INT)").await;
    ok(&mut db.owner, "CREATE TABLE app.lg (id INT)").await;
    ok(
        &mut db.owner,
        "CREATE TRIGGER tr AFTER INSERT ON app.t FOR EACH ROW INSERT INTO app.lg VALUES (NEW.id)",
    )
    .await;
    let alice = &mut db.alice;
    for sql in [
        "CREATE TRIGGER mine AFTER INSERT ON app.t FOR EACH ROW INSERT INTO app.lg VALUES (0)",
        "DROP TRIGGER tr ON app.t",
        "ALTER TRIGGER tr ON app.t RENAME TO gone",
        "ALTER TABLE app.t DISABLE TRIGGER tr",
    ] {
        refused(alice, sql, DENIED).await;
    }
    // The TRIGGER privilege lets her attach one, and dropping stays the owner's right.
    ok(&mut db.owner, "GRANT TRIGGER ON app.t TO alice").await;
    ok(
        &mut db.alice,
        "CREATE TRIGGER mine AFTER INSERT ON app.t FOR EACH ROW INSERT INTO app.lg VALUES (0)",
    )
    .await;
    refused(&mut db.alice, "DROP TRIGGER mine ON app.t", DENIED).await;
    ok(&mut db.owner, "ALTER TRIGGER tr ON app.t RENAME TO tr2").await;
    ok(&mut db.owner, "DROP TRIGGER mine ON app.t").await;
    ok(&mut db.owner, "DROP TRIGGER tr2 ON app.t").await;
}

#[tokio::test]
async fn a_policy_statement_acts_on_the_table_of_the_schema_it_names() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    namesakes(root).await;
    for sql in [
        "INSERT INTO a.t VALUES (1, 1), (2, 20)",
        "INSERT INTO b.t VALUES (1, 1), (2, 20)",
        "INSERT INTO public.t VALUES (1, 1), (2, 20)",
        "ALTER TABLE a.t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE b.t ENABLE ROW LEVEL SECURITY",
        "GRANT USAGE ON SCHEMA a TO alice",
        "GRANT USAGE ON SCHEMA b TO alice",
        "GRANT SELECT ON a.t, b.t, public.t TO alice",
        "CREATE POLICY p ON a.t FOR SELECT USING (v > 10)",
        "CREATE POLICY p ON b.t FOR SELECT USING (v < 10)",
    ] {
        ok(root, sql).await;
    }
    refused(root, "CREATE POLICY p ON b.t USING (true)", "42710").await;
    assert_eq!(policies(root).await, "a.t.p,b.t.p");
    let ids = "SELECT coalesce(string_agg(CAST(id AS TEXT), ',' ORDER BY id), '') FROM";
    assert_eq!(one(&mut db.alice, &format!("{ids} a.t")).await, "2");
    assert_eq!(one(&mut db.alice, &format!("{ids} b.t")).await, "1");
    assert_eq!(one(&mut db.alice, &format!("{ids} public.t")).await, "1,2");

    ok(&mut db.root, "ALTER POLICY p ON b.t USING (v > 100)").await;
    assert_eq!(one(&mut db.alice, &format!("{ids} b.t")).await, "");
    assert_eq!(one(&mut db.alice, &format!("{ids} a.t")).await, "2");
    ok(&mut db.root, "DROP POLICY p ON a.t").await;
    assert_eq!(policies(&mut db.root).await, "b.t.p");
    refused(&mut db.root, "DROP POLICY p ON a.t", "42704").await;
    ok(&mut db.root, "DROP POLICY IF EXISTS p ON a.t").await;

    // `public.` names the default schema's table whatever the search path; a bare name follows it.
    ok(&mut db.root, "SET search_path = a, public").await;
    ok(&mut db.root, "CREATE POLICY q ON public.t USING (v > 10)").await;
    ok(&mut db.root, "CREATE POLICY s ON t USING (v > 10)").await;
    ok(&mut db.root, "ALTER POLICY q ON public.t USING (v > 11)").await;
    ok(&mut db.root, "RESET search_path").await;
    assert_eq!(policies(&mut db.root).await, "a.t.s,b.t.p,public.t.q");
    assert_eq!(
        one(
            &mut db.root,
            "SELECT using_clause FROM information_schema.nusadb_policies WHERE policy_name = 'q'",
        )
        .await,
        "v > 11"
    );

    for sql in [
        "CREATE POLICY x ON nosuch.t USING (true)",
        "ALTER POLICY x ON nosuch.t USING (true)",
        "DROP POLICY x ON nosuch.t",
        "CREATE POLICY x ON information_schema.tables USING (true)",
    ] {
        refused(&mut db.root, sql, "42P01").await;
    }
    ok(&mut db.root, "DROP POLICY IF EXISTS x ON nosuch.t").await;
    // Policies stay a superuser's statement, qualified or not.
    ok(&mut db.root, "GRANT CREATE ON SCHEMA b TO alice").await;
    refused(&mut db.alice, "CREATE POLICY x ON b.t USING (true)", DENIED).await;
    refused(&mut db.alice, "DROP POLICY p ON b.t", DENIED).await;
    ok(&mut db.root, "DROP SCHEMA b CASCADE").await;
    assert_eq!(policies(&mut db.root).await, "a.t.s,public.t.q");
}

/// Trigger and policy rows written before the catalogs had a schema column name a table only;
/// they are read as the default schema's, and so apply to it and not to a namesake elsewhere.
#[tokio::test]
async fn rows_without_a_schema_belong_to_the_default_schema() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    namesakes(root).await;
    for sql in [
        "CREATE TABLE nusadb_triggers (name TEXT NOT NULL, \"table\" TEXT NOT NULL, \
         timing TEXT NOT NULL, events TEXT NOT NULL, for_each TEXT NOT NULL, \
         \"when\" TEXT NOT NULL, action TEXT NOT NULL, enabled TEXT NOT NULL)",
        "INSERT INTO nusadb_triggers VALUES ('old', 't', 'after', 'insert', 'row', '', \
         'INSERT INTO public.lg VALUES (''old'', new.id)', 't')",
        "CREATE TABLE nusadb_policies (\"table\" TEXT NOT NULL, name TEXT NOT NULL, \
         command TEXT NOT NULL, roles TEXT NOT NULL, \"using\" TEXT NOT NULL, \
         \"check\" TEXT NOT NULL, permissive TEXT NOT NULL)",
        "INSERT INTO nusadb_policies VALUES ('t', 'old', 'SELECT', '', 'v > 10', '', 't')",
        "INSERT INTO a.t VALUES (1, 1), (2, 20)",
        "ALTER TABLE a.t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE public.t ENABLE ROW LEVEL SECURITY",
        "GRANT USAGE ON SCHEMA a TO alice",
        "GRANT SELECT ON a.t, public.t TO alice",
    ] {
        ok(root, sql).await;
    }
    // The trigger row is one an older build left, which the server records as it opens the
    // database.
    nusadb_sql::record_legacy_routines(&*db.engine).expect("record the routines");
    let root = &mut db.root;
    ok(root, "INSERT INTO public.t VALUES (1, 1), (2, 20)").await;
    assert_eq!(logged(root).await, "old:1,old:2");
    let ids = "SELECT coalesce(string_agg(CAST(id AS TEXT), ',' ORDER BY id), '') FROM";
    assert_eq!(one(&mut db.alice, &format!("{ids} public.t")).await, "2");
    assert_eq!(one(&mut db.alice, &format!("{ids} a.t")).await, "");
    let root = &mut db.root;
    refused(root, "DROP TRIGGER old ON a.t", "42704").await;
    refused(root, "DROP POLICY old ON a.t", "42704").await;
    ok(root, "DROP TRIGGER old ON public.t").await;
    ok(root, "DROP POLICY old ON public.t").await;
    assert_eq!(triggers(root).await, "");
    assert_eq!(policies(root).await, "");
}

/// What a qualified statement made, a reopened database still has, attached to the same tables.
#[tokio::test]
async fn qualified_triggers_and_policies_survive_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
        let mut root = wire_session::open(&engine, wire_session::ROOT).await;
        namesakes(&mut root).await;
        for sql in [
            "CREATE ROLE alice LOGIN",
            "CREATE TRIGGER tr AFTER INSERT ON a.t FOR EACH ROW INSERT INTO public.lg VALUES ('a', NEW.id)",
            "CREATE TRIGGER tr AFTER INSERT ON b.t FOR EACH ROW INSERT INTO public.lg VALUES ('b', NEW.id)",
            "ALTER TABLE b.t DISABLE TRIGGER tr",
            "INSERT INTO a.t VALUES (1, 1), (2, 20)",
            "INSERT INTO b.t VALUES (1, 1), (2, 20)",
            "ALTER TABLE a.t ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE b.t ENABLE ROW LEVEL SECURITY",
            "GRANT USAGE ON SCHEMA a TO alice",
            "GRANT USAGE ON SCHEMA b TO alice",
            "GRANT SELECT ON a.t, b.t TO alice",
            "CREATE POLICY p ON a.t FOR SELECT USING (v > 10)",
            "CREATE POLICY p ON b.t FOR SELECT USING (v < 10)",
        ] {
            ok(&mut root, sql).await;
        }
        drop(root);
        for _ in 0..1000 {
            if Arc::strong_count(&engine) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(Arc::strong_count(&engine), 1, "the session did not end");
    }
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::open(&path).unwrap());
    let mut root = wire_session::open(&engine, wire_session::ROOT).await;
    let mut alice = wire_session::open(&engine, "alice").await;
    assert_eq!(logged(&mut root).await, "a:1,a:2");
    ok(&mut root, "INSERT INTO a.t VALUES (3, 3)").await;
    ok(&mut root, "INSERT INTO b.t VALUES (3, 3)").await;
    assert_eq!(logged(&mut root).await, "a:1,a:2,a:3");
    let ids = "SELECT coalesce(string_agg(CAST(id AS TEXT), ',' ORDER BY id), '') FROM";
    assert_eq!(one(&mut alice, &format!("{ids} a.t")).await, "2");
    assert_eq!(one(&mut alice, &format!("{ids} b.t")).await, "1,3");
    ok(&mut root, "DROP TRIGGER tr ON b.t").await;
    ok(&mut root, "DROP POLICY p ON b.t").await;
    assert_eq!(triggers(&mut root).await, "a.t.tr");
    assert_eq!(policies(&mut root).await, "a.t.p");
}

/// Functions and procedures may live in any schema: made, called and dropped with the schema,
/// found through the search path, and run by a trigger on another schema's table.
#[tokio::test]
async fn functions_and_procedures_live_in_the_schema_they_name() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    namesakes(root).await;
    for sql in [
        "CREATE SCHEMA s",
        "CREATE FUNCTION s.f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x * 10'",
        "CREATE FUNCTION f(x INT) RETURNS INT LANGUAGE SQL AS 'SELECT x'",
        "CREATE PROCEDURE s.pr(x INT) LANGUAGE SQL AS 'INSERT INTO public.lg VALUES (''pr'', x)'",
        "CREATE FUNCTION s.tf() RETURNS trigger LANGUAGE nusascript AS \
         $$ BEGIN INSERT INTO public.lg VALUES ('tf', NEW.id); RETURN NEW; END $$",
        "CREATE TRIGGER tr AFTER INSERT ON a.t FOR EACH ROW EXECUTE FUNCTION s.tf()",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(one(root, "SELECT s.f(2)").await, "20");
    assert_eq!(one(root, "SELECT f(2)").await, "2");
    ok(root, "CALL s.pr(7)").await;
    ok(root, "INSERT INTO a.t VALUES (5, 5)").await;
    ok(root, "INSERT INTO b.t VALUES (6, 6)").await;
    assert_eq!(logged(root).await, "pr:7,tf:5");
    // Through the search path, the schema listed first wins.
    ok(root, "SET search_path = s, public").await;
    assert_eq!(one(root, "SELECT f(2)").await, "20");
    ok(root, "CALL pr(8)").await;
    ok(root, "RESET search_path").await;
    assert_eq!(one(root, "SELECT f(2)").await, "2");
    refused(root, "CALL pr(9)", "42883").await;
    assert_eq!(
        one(
            root,
            "SELECT string_agg(routine_schema || '.' || routine_name, ',' \
             ORDER BY routine_schema, routine_name) FROM information_schema.routines \
             WHERE routine_name IN ('f', 'pr', 'tf')",
        )
        .await,
        "public.f,s.f,s.pr,s.tf"
    );
    // Dropping one schema's function leaves the namesake; the trigger's function is held by it.
    ok(root, "DROP FUNCTION s.f(INT)").await;
    assert!(run(root, "SELECT s.f(2)").await.is_err());
    assert_eq!(one(root, "SELECT f(2)").await, "2");
    ok(root, "DROP PROCEDURE s.pr").await;
    refused(root, "CALL s.pr(1)", "42883").await;
    ok(root, "DROP TRIGGER tr ON a.t").await;
    ok(root, "DROP FUNCTION s.tf()").await;
    assert_eq!(logged(root).await, "pr:7,pr:8,tf:5");
}
