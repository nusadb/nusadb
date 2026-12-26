//! A materialized view is refreshed, and kept up to date as its base table is written, on behalf of
//! its owner and from the tables it was created over. `CURRENT_USER` and the row-level security of
//! a table it reads are the owner's, whoever runs the statement; a table of the same name created
//! later elsewhere, or made again after the original was dropped, is never read in its place. A
//! view that can no longer be maintained row by row (row-level security now applies to its owner,
//! or a table inherits from its base) is refreshed instead, and writes to the base go on.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, one, refused};

/// The first column of every row `sql` returns, joined with `,` in the order returned.
async fn list(conn: &mut Conn, sql: &str) -> String {
    ok(conn, sql)
        .await
        .into_iter()
        .map(|row| row[0].clone().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",")
}

/// Whether `view` is maintained incrementally.
async fn maintained(root: &mut Conn, view: &str) -> bool {
    one(
        root,
        &format!("SELECT count(*) FROM nusadb_ivm_bases WHERE name = '{view}'"),
    )
    .await
        == "1"
}

/// A refresh reads the tables the view's body named when it was created: not a table of the same
/// name created later in a schema earlier on the creator's `search_path`, and not one made again
/// under the name after the original was dropped.
#[tokio::test]
async fn a_refresh_reads_the_tables_the_view_was_created_over() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA early").await;
    ok(root, "GRANT USAGE, CREATE ON SCHEMA early TO alice").await;
    ok(root, "GRANT USAGE ON SCHEMA early TO owner").await;
    ok(root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(root, "CREATE TABLE acct (n TEXT)").await;
    ok(root, "INSERT INTO acct VALUES ('real')").await;
    ok(root, "GRANT SELECT ON acct TO owner").await;

    let owner = &mut db.owner;
    ok(owner, "SET search_path = early, public").await;
    ok(
        owner,
        "CREATE MATERIALIZED VIEW public.m AS SELECT n FROM acct",
    )
    .await;
    ok(
        owner,
        "CREATE MATERIALIZED VIEW public.mi WITH (incremental = true) AS SELECT n FROM acct",
    )
    .await;
    ok(owner, "RESET search_path").await;

    let alice = &mut db.alice;
    ok(alice, "CREATE TABLE early.acct (n TEXT)").await;
    ok(alice, "INSERT INTO early.acct VALUES ('other')").await;
    ok(alice, "GRANT SELECT ON early.acct TO owner").await;

    for view in ["m", "mi"] {
        ok(&mut db.owner, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(
            list(&mut db.owner, &format!("SELECT n FROM {view}")).await,
            "real"
        );
        ok(&mut db.root, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(
            list(&mut db.owner, &format!("SELECT n FROM {view}")).await,
            "real"
        );
    }

    // Dropped (by an earlier release, as the views hold up a drop here) and made again under its
    // name, the table is another table.
    let root = &mut db.root;
    refused(root, "DROP TABLE acct", "2BP01").await;
    drop_as_an_earlier_release(root, "DROP TABLE acct", "acct").await;
    ok(root, "CREATE TABLE acct (n TEXT)").await;
    ok(root, "INSERT INTO acct VALUES ('new')").await;
    ok(root, "GRANT SELECT ON acct TO owner").await;
    for view in ["m", "mi"] {
        refused(
            &mut db.owner,
            &format!("REFRESH MATERIALIZED VIEW {view}"),
            "42P01",
        )
        .await;
        assert_eq!(
            list(&mut db.owner, &format!("SELECT n FROM {view}")).await,
            "real"
        );
    }
    // Created again, a view reads the table there is now.
    ok(&mut db.owner, "DROP MATERIALIZED VIEW m").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW m AS SELECT n FROM acct",
    )
    .await;
    ok(&mut db.owner, "REFRESH MATERIALIZED VIEW m").await;
    assert_eq!(list(&mut db.owner, "SELECT n FROM m").await, "new");
}

/// A table, view or materialized view that a materialized view reads is not dropped while it does
/// (`2BP01`), so no relation of its name made afterwards is read by the next `REFRESH` in its
/// place. `CASCADE` drops the materialized views that read it, and those that read them in turn;
/// so does `DROP SCHEMA ... CASCADE` for the relations of the schema, and the drop of a partitioned
/// table for its partitions. A plain view reads by name, and does not hold up a drop.
#[tokio::test]
async fn a_relation_a_materialized_view_reads_is_dropped_only_with_it() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE t (x INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE TABLE app.s (x INT)",
        "CREATE VIEW v AS SELECT x FROM t",
        "CREATE VIEW pv AS SELECT x FROM t",
        "CREATE MATERIALIZED VIEW m AS SELECT x FROM v",
        "CREATE MATERIALIZED VIEW mm AS SELECT x FROM m",
        "CREATE MATERIALIZED VIEW ms AS SELECT x FROM app.s",
        "CREATE TABLE p (k INT) PARTITION BY RANGE (k)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "CREATE MATERIALIZED VIEW mp AS SELECT k FROM p1",
    ] {
        ok(root, sql).await;
    }
    for sql in [
        "DROP TABLE t",
        "DROP VIEW v",
        "DROP MATERIALIZED VIEW m",
        "DROP TABLE app.s",
        "DROP TABLE p1",
        "DROP TABLE p",
    ] {
        refused(root, sql, "2BP01").await;
    }
    ok(root, "REFRESH MATERIALIZED VIEW mm").await;
    assert_eq!(list(root, "SELECT x FROM mm").await, "1");

    ok(root, "DROP MATERIALIZED VIEW m CASCADE").await;
    for gone in ["m", "mm"] {
        refused(root, &format!("SELECT * FROM {gone}"), "42P01").await;
    }
    // Nothing reads them now but plain views, which a drop of the table refuses for, and which
    // CASCADE drops with it.
    ok(root, "DROP VIEW v").await;
    refused(root, "DROP TABLE t", "2BP01").await;
    ok(root, "DROP TABLE t CASCADE").await;
    refused(root, "SELECT * FROM pv", "42P01").await;
    ok(root, "DROP SCHEMA app CASCADE").await;
    refused(root, "SELECT * FROM ms", "42P01").await;
    ok(root, "DROP TABLE p CASCADE").await;
    refused(root, "SELECT * FROM mp", "42P01").await;

    for sql in [
        "CREATE TABLE t2 (x INT)",
        "CREATE VIEW w AS SELECT x FROM t2",
        "CREATE MATERIALIZED VIEW mw AS SELECT x FROM w",
        "CREATE MATERIALIZED VIEW mt AS SELECT x FROM t2",
        "DROP VIEW w CASCADE",
    ] {
        ok(root, sql).await;
    }
    refused(root, "SELECT * FROM mw", "42P01").await;
    ok(root, "SELECT * FROM mt").await;
    refused(root, "DROP TABLE t2 RESTRICT", "2BP01").await;
    ok(root, "DROP TABLE t2 CASCADE").await;
    refused(root, "SELECT * FROM mt", "42P01").await;
    assert_eq!(
        one(root, "SELECT count(*) FROM nusadb_matview_tables").await,
        "0"
    );
}

/// A refresh runs on behalf of the view's owner: `CURRENT_USER` is the owner, and so are the
/// policies of a table the body reads, whoever refreshes.
#[tokio::test]
async fn a_refresh_acts_as_the_views_owner() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(root, "CREATE TABLE docs (who TEXT, body TEXT)").await;
    ok(
        root,
        "INSERT INTO docs VALUES ('owner', 'o1'), ('alice', 'a1'), ('nusadb-root', 'r1'), \
         ('public', 'p1')",
    )
    .await;
    ok(root, "GRANT SELECT ON docs TO owner").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW me AS SELECT current_user AS u, session_user AS s",
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON me TO PUBLIC").await;
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW me").await;
    assert_eq!(list(&mut db.alice, "SELECT u FROM me").await, "owner");
    assert_eq!(list(&mut db.alice, "SELECT s FROM me").await, "nusadb-root");

    let root = &mut db.root;
    ok(root, "ALTER TABLE docs ENABLE ROW LEVEL SECURITY").await;
    ok(
        root,
        "CREATE POLICY mine ON docs USING (who = current_user)",
    )
    .await;
    ok(root, "CREATE POLICY shared ON docs USING (who = 'public')").await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
    )
    .await;
    assert_eq!(
        list(&mut db.owner, "SELECT body FROM mv ORDER BY body").await,
        "o1,p1"
    );
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW mv").await;
    assert_eq!(
        list(&mut db.owner, "SELECT body FROM mv ORDER BY body").await,
        "o1,p1"
    );
    // The view's rows are what its owner reads, whoever reads the view.
    ok(&mut db.owner, "GRANT SELECT ON mv TO alice").await;
    assert_eq!(
        list(&mut db.alice, "SELECT body FROM mv ORDER BY body").await,
        "o1,p1"
    );
}

/// Row-level security that applies to the owner of an incrementally maintained view ends its
/// maintenance: from then on a write to the base never reaches the view, and a refresh brings it
/// to what the owner may read. A view a superuser owns, whom no policy applies to, stays
/// maintained.
#[tokio::test]
async fn row_level_security_ends_maintenance_for_an_owner_it_applies_to() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(root, "CREATE TABLE docs (who TEXT, body TEXT, n INT)").await;
    ok(
        root,
        "INSERT INTO docs VALUES ('owner', 'o1', 1), ('alice', 'a1', 1)",
    )
    .await;
    ok(
        root,
        "GRANT SELECT, INSERT, UPDATE, DELETE ON docs TO owner, alice",
    )
    .await;
    ok(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mo WITH (incremental = true) AS SELECT who, body FROM docs \
         WHERE n > 0",
    )
    .await;
    ok(&mut db.owner, "GRANT SELECT ON mo TO PUBLIC").await;
    ok(
        &mut db.root,
        "CREATE MATERIALIZED VIEW mr WITH (incremental = true) AS SELECT who, body FROM docs \
         WHERE n > 0",
    )
    .await;
    let root = &mut db.root;
    ok(root, "ALTER TABLE docs ENABLE ROW LEVEL SECURITY").await;
    assert!(!maintained(root, "mo").await);
    assert!(maintained(root, "mr").await);
    ok(
        root,
        "CREATE POLICY mine ON docs USING (who = current_user) WITH CHECK (who = current_user)",
    )
    .await;
    ok(root, "CREATE POLICY wide ON docs USING (n > 100)").await;

    ok(&mut db.alice, "INSERT INTO docs VALUES ('alice', 'a2', 1)").await;
    ok(
        &mut db.alice,
        "INSERT INTO docs VALUES ('alice', 'big', 200)",
    )
    .await;
    // Neither the owner's view nor anyone reading it sees what the write added.
    assert_eq!(
        list(&mut db.alice, "SELECT body FROM mo ORDER BY body").await,
        "a1,o1"
    );
    // The superuser's view follows every write.
    assert_eq!(
        list(&mut db.root, "SELECT body FROM mr ORDER BY body").await,
        "a1,a2,big,o1"
    );
    // A refresh, by the owner or by a superuser, reads what the owner may read.
    ok(&mut db.owner, "REFRESH MATERIALIZED VIEW mo").await;
    assert_eq!(
        list(&mut db.alice, "SELECT body FROM mo ORDER BY body").await,
        "big,o1"
    );
    ok(&mut db.root, "REFRESH MATERIALIZED VIEW mo").await;
    assert_eq!(
        list(&mut db.alice, "SELECT body FROM mo ORDER BY body").await,
        "big,o1"
    );
    ok(&mut db.alice, "INSERT INTO docs VALUES ('alice', 'a3', 1)").await;
    assert_eq!(
        list(&mut db.alice, "SELECT body FROM mo ORDER BY body").await,
        "big,o1"
    );

    // Nor can it be made incremental again while the policies apply to its owner, even under a
    // policy that reads nothing but the row.
    refused(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mo2 WITH (incremental = true) AS SELECT who FROM docs",
        "0A000",
    )
    .await;
    ok(&mut db.root, "DROP POLICY mine ON docs").await;
    refused(
        &mut db.owner,
        "CREATE MATERIALIZED VIEW mo2 WITH (incremental = true) AS SELECT who FROM docs",
        "0A000",
    )
    .await;

    // A superuser's view handed to a role the policies apply to stops at the next write.
    let root = &mut db.root;
    ok(root, "ALTER MATERIALIZED VIEW mr OWNER TO owner").await;
    ok(root, "INSERT INTO docs VALUES ('alice', 'a4', 1)").await;
    assert!(!maintained(root, "mr").await);
    assert_eq!(
        list(root, "SELECT body FROM mr ORDER BY body").await,
        "a1,a2,a3,big,o1"
    );
}

/// When a table comes to inherit from the base of an incrementally maintained view, or becomes a
/// partition of it, the view is refreshed instead from then on, and writes to the base go on. A
/// session's temporary child is that session's alone and changes nothing for the view, but the
/// session may not refresh the view while it has one.
#[tokio::test]
async fn a_child_of_the_base_ends_maintenance_and_writes_go_on() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE par (x INT)").await;
    ok(root, "INSERT INTO par VALUES (1)").await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW m WITH (incremental = true) AS SELECT x FROM par",
    )
    .await;
    ok(root, "GRANT SELECT ON m TO PUBLIC").await;

    // A temporary child, in the view owner's own session.
    ok(root, "CREATE TEMP TABLE tkid (y INT) INHERITS (par)").await;
    ok(root, "INSERT INTO tkid VALUES (70, 0)").await;
    assert!(maintained(root, "m").await);
    ok(root, "INSERT INTO par VALUES (2)").await;
    assert_eq!(list(root, "SELECT x FROM m ORDER BY x").await, "1,2");
    refused(root, "REFRESH MATERIALIZED VIEW m", "0A000").await;
    ok(&mut db.alice, "SELECT x FROM m").await;
    ok(&mut db.root, "DROP TABLE tkid").await;

    // A permanent child.
    let root = &mut db.root;
    ok(root, "CREATE TABLE kid (y INT) INHERITS (par)").await;
    assert!(!maintained(root, "m").await);
    ok(root, "INSERT INTO par VALUES (3)").await;
    ok(root, "INSERT INTO kid VALUES (4, 0)").await;
    ok(root, "UPDATE par SET x = x + 10 WHERE x = 1").await;
    ok(root, "DELETE FROM par WHERE x = 2").await;
    assert_eq!(list(root, "SELECT x FROM m ORDER BY x").await, "1,2");
    ok(root, "REFRESH MATERIALIZED VIEW m").await;
    assert_eq!(list(root, "SELECT x FROM m ORDER BY x").await, "3,4,11");
    refused(
        root,
        "CREATE MATERIALIZED VIEW m2 WITH (incremental = true) AS SELECT x FROM par",
        "0A000",
    )
    .await;
    // A view over the parent reads whatever children it has when refreshed: one dropped since the
    // view was created is not missed.
    ok(root, "CREATE MATERIALIZED VIEW mall AS SELECT x FROM par").await;
    ok(root, "DROP TABLE kid").await;
    ok(root, "REFRESH MATERIALIZED VIEW mall").await;
    assert_eq!(list(root, "SELECT x FROM mall ORDER BY x").await, "3,11");
    // A grandchild ends the maintenance of a view over its grandparent too.
    ok(root, "CREATE TABLE top (x INT)").await;
    ok(root, "CREATE TABLE mid (y INT) INHERITS (top)").await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW mm WITH (incremental = true) AS SELECT x FROM mid",
    )
    .await;
    ok(root, "CREATE TABLE low (z INT) INHERITS (mid)").await;
    assert!(!maintained(root, "mm").await);

    // A partition of a partitioned table.
    ok(root, "CREATE TABLE pp (x INT) PARTITION BY RANGE (x)").await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW mp WITH (incremental = true) AS SELECT x FROM pp",
    )
    .await;
    ok(
        root,
        "CREATE TABLE pp1 PARTITION OF pp FOR VALUES FROM (0) TO (10)",
    )
    .await;
    assert!(!maintained(root, "mp").await);
    ok(root, "INSERT INTO pp VALUES (5)").await;
    ok(root, "REFRESH MATERIALIZED VIEW mp").await;
    assert_eq!(list(root, "SELECT x FROM mp").await, "5");
}

/// Connect as the bootstrap superuser at protocol minor 3, which receives the notices a statement
/// raises.
async fn open_with_notices(db: &Db) -> Conn {
    open_with_notices_as(db, wire_session::ROOT).await
}

/// Connect as `user` at protocol minor 3, which receives the notices a statement raises.
async fn open_with_notices_as(db: &Db, user: &str) -> Conn {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(nusadb_wire::handle_client(
        server,
        std::sync::Arc::clone(&db.engine),
    ));
    let mut conn = nusadb_wire::Connection::new(client);
    wire_session::send(
        &mut conn,
        nusadb_wire::FrontendMessage::Startup {
            major: 1,
            minor: 3,
            user: user.to_owned(),
            database: "d".to_owned(),
        },
    )
    .await;
    while !matches!(
        wire_session::next(&mut conn).await,
        nusadb_wire::BackendMessage::ReadyForQuery(_)
    ) {}
    conn
}

/// The `(severity, code, message)` of every notice `sql` raises.
async fn notices(conn: &mut Conn, sql: &str) -> Vec<(String, String, String)> {
    wire_session::send(
        conn,
        nusadb_wire::FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut out = Vec::new();
    loop {
        match wire_session::next(conn).await {
            nusadb_wire::BackendMessage::NoticeResponse {
                severity,
                code,
                message,
            } => out.push((severity, code, message)),
            nusadb_wire::BackendMessage::Error { code, message } => {
                panic!("`{sql}` was refused with {code}: {message}")
            },
            nusadb_wire::BackendMessage::ReadyForQuery(_) => return out,
            _ => {},
        }
    }
}

/// The session whose statement ends a view's maintenance is told so with a warning naming it.
#[tokio::test]
async fn ending_maintenance_raises_a_warning() {
    let db = Db::new().await;
    let mut conn = open_with_notices(&db).await;
    notices(&mut conn, "CREATE TABLE par (x INT)").await;
    notices(
        &mut conn,
        "CREATE MATERIALIZED VIEW m WITH (incremental = true) AS SELECT x FROM par",
    )
    .await;
    let raised = notices(&mut conn, "CREATE TABLE kid (y INT) INHERITS (par)").await;
    assert!(
        matches!(raised.as_slice(), [(severity, code, message)]
            if severity == "WARNING" && code == "01000"
                && message.contains("\"m\" is no longer maintained incrementally")),
        "{raised:?}"
    );
    assert!(
        notices(&mut conn, "INSERT INTO par VALUES (1)")
            .await
            .is_empty()
    );
}

/// The SQLSTATE and message `sql` is refused with.
async fn refusal(conn: &mut Conn, sql: &str) -> (String, String) {
    wire_session::send(
        conn,
        nusadb_wire::FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut refused = None;
    loop {
        match wire_session::next(conn).await {
            nusadb_wire::BackendMessage::Error { code, message } => {
                refused = Some((code, message));
            },
            nusadb_wire::BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    refused.unwrap_or_else(|| panic!("`{sql}` was not refused"))
}

/// A refresh reads the views the body named when it was created, as it reads its tables: a view or
/// a table of the same name created later in a schema earlier on the creator's `search_path` is not
/// read in its place. A view replaced with `CREATE OR REPLACE VIEW` is the same view; one an earlier
/// release dropped is gone.
#[tokio::test]
async fn a_refresh_reads_the_views_the_view_was_created_over() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA early").await;
    ok(root, "GRANT USAGE, CREATE ON SCHEMA early TO alice").await;
    ok(root, "GRANT USAGE ON SCHEMA early TO owner").await;
    ok(root, "GRANT CREATE ON SCHEMA public TO owner").await;
    ok(root, "CREATE TABLE acct (n TEXT)").await;
    ok(root, "INSERT INTO acct VALUES ('real')").await;
    ok(root, "GRANT SELECT ON acct TO owner").await;
    for view in ["va", "vb"] {
        ok(root, &format!("CREATE VIEW {view} AS SELECT n FROM acct")).await;
        ok(root, &format!("GRANT SELECT ON {view} TO owner")).await;
    }

    let owner = &mut db.owner;
    ok(owner, "SET search_path = early, public").await;
    ok(
        owner,
        "CREATE MATERIALIZED VIEW public.m2 AS SELECT n FROM va",
    )
    .await;
    ok(
        owner,
        "CREATE MATERIALIZED VIEW public.m4 AS SELECT n FROM acct WHERE n IN (SELECT n FROM va)",
    )
    .await;
    ok(
        owner,
        "CREATE MATERIALIZED VIEW public.m5 AS SELECT n FROM vb",
    )
    .await;
    ok(owner, "RESET search_path").await;

    let alice = &mut db.alice;
    ok(alice, "CREATE TABLE early.junk (n TEXT)").await;
    ok(alice, "INSERT INTO early.junk VALUES ('other')").await;
    ok(alice, "GRANT SELECT ON early.junk TO owner").await;
    ok(alice, "CREATE VIEW early.va AS SELECT n FROM early.junk").await;
    ok(alice, "GRANT SELECT ON early.va TO owner").await;
    ok(alice, "CREATE TABLE early.vb (n TEXT)").await;
    ok(alice, "INSERT INTO early.vb VALUES ('other')").await;
    ok(alice, "GRANT SELECT ON early.vb TO owner").await;

    for view in ["m2", "m4", "m5"] {
        ok(&mut db.owner, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(
            list(&mut db.owner, &format!("SELECT n FROM {view}")).await,
            "real",
            "{view}"
        );
        ok(&mut db.root, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(
            list(&mut db.owner, &format!("SELECT n FROM {view}")).await,
            "real",
            "{view}"
        );
    }

    // Replaced, the view is the one the materialized view reads.
    ok(
        &mut db.root,
        "CREATE OR REPLACE VIEW va AS SELECT n || '!' AS n FROM acct",
    )
    .await;
    ok(&mut db.owner, "REFRESH MATERIALIZED VIEW m2").await;
    assert_eq!(list(&mut db.owner, "SELECT n FROM m2").await, "real!");

    // Dropped (by an earlier release, as the view holds up a drop here), it is gone, even with
    // another of its name on the path.
    refused(&mut db.root, "DROP VIEW vb", "2BP01").await;
    drop_as_an_earlier_release(&mut db.root, "DROP VIEW vb", "vb").await;
    let (code, message) = refusal(&mut db.owner, "REFRESH MATERIALIZED VIEW m5").await;
    assert_eq!(code, "42P01", "{message}");
    assert!(
        message.contains("was created over view \"vb\", which has been dropped"),
        "{message}"
    );
    assert_eq!(list(&mut db.owner, "SELECT n FROM m5").await, "real");
}

/// A materialized view over another one keeps refreshing after the other is replaced with `CREATE
/// OR REPLACE`, which keeps it the same view. One an earlier release dropped and this one created
/// again is another.
#[tokio::test]
async fn a_view_over_a_replaced_materialized_view_refreshes() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (x INT)").await;
    ok(root, "INSERT INTO t VALUES (1)").await;
    ok(root, "CREATE MATERIALIZED VIEW m0 AS SELECT x FROM t").await;
    ok(root, "CREATE MATERIALIZED VIEW mm AS SELECT x FROM m0").await;
    ok(
        root,
        "CREATE OR REPLACE MATERIALIZED VIEW m0 AS SELECT x + 10 AS x FROM t",
    )
    .await;
    ok(root, "REFRESH MATERIALIZED VIEW mm").await;
    assert_eq!(list(root, "SELECT x FROM mm").await, "11");
    ok(
        root,
        "CREATE OR REPLACE MATERIALIZED VIEW m0 AS SELECT x + 20 AS x FROM t",
    )
    .await;
    ok(root, "REFRESH MATERIALIZED VIEW mm").await;
    assert_eq!(list(root, "SELECT x FROM mm").await, "21");

    refused(root, "DROP MATERIALIZED VIEW m0", "2BP01").await;
    drop_as_an_earlier_release(root, "DROP MATERIALIZED VIEW m0", "m0").await;
    ok(root, "CREATE MATERIALIZED VIEW m0 AS SELECT x FROM t").await;
    let (code, message) = refusal(root, "REFRESH MATERIALIZED VIEW mm").await;
    assert_eq!(code, "42P01", "{message}");
    assert!(
        message.contains("was created over table \"m0\", which has been dropped"),
        "{message}"
    );
    assert_eq!(list(root, "SELECT x FROM mm").await, "21");
}

/// Run `drop` as an earlier release did, which knew nothing of what materialized views read: the
/// rows that record views as reading `name` are left in place, and nothing holds up the drop.
async fn drop_as_an_earlier_release(root: &mut Conn, drop: &str, name: &str) {
    let rows = format!("FROM nusadb_matview_tables WHERE name = '{name}' AND view_id <> table_id");
    ok(root, &format!("CREATE TABLE kept_rows AS SELECT * {rows}")).await;
    ok(root, &format!("DELETE {rows}")).await;
    ok(root, drop).await;
    ok(
        root,
        "INSERT INTO nusadb_matview_tables SELECT * FROM kept_rows",
    )
    .await;
    ok(root, "DROP TABLE kept_rows").await;
}

/// Forget what was recorded for the materialized view `view`, as for one an earlier release made.
async fn as_made_earlier(root: &mut Conn, view: &str) {
    let id = one(
        root,
        &format!("SELECT DISTINCT view_id FROM nusadb_matview_tables WHERE name = '{view}'"),
    )
    .await;
    ok(
        root,
        &format!("DELETE FROM nusadb_matview_tables WHERE view_id = {id}"),
    )
    .await;
    ok(
        root,
        &format!("DELETE FROM nusadb_matview_search_paths WHERE name = '{view}'"),
    )
    .await;
}

/// A materialized view an earlier release made recorded neither the relations its body reads nor
/// the `search_path` it was written under, and that release's `REFRESH` resolved the body through
/// the default schema. It is not refreshed before the database records its relations as it opens,
/// resolved the same way: a relation found there or named with its schema is bound when it is a
/// view, or a table older than the view, and no other relation that existed then carries the name
/// in another schema. From then on a relation of the name created later is never read in its
/// place. A view whose body names a relation the default schema does not hold, a table newer than
/// the view, or a name several schemas carry keeps its rows and is not refreshed until it is
/// created again.
#[tokio::test]
async fn a_view_an_earlier_release_made_reads_what_it_was_made_over() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE SCHEMA app").await;
    ok(root, "CREATE SCHEMA other").await;
    ok(root, "CREATE TABLE app.t (n TEXT)").await;
    ok(root, "INSERT INTO app.t VALUES ('app')").await;
    ok(root, "CREATE TABLE app.dup (n TEXT)").await;
    ok(root, "INSERT INTO app.dup VALUES ('app')").await;
    ok(root, "CREATE TABLE dup (n TEXT)").await;
    ok(root, "INSERT INTO dup VALUES ('public')").await;
    ok(root, "CREATE TABLE pub (n TEXT)").await;
    ok(root, "INSERT INTO pub VALUES ('app')").await;
    ok(root, "CREATE TABLE late (n TEXT)").await;
    ok(root, "INSERT INTO late VALUES ('app')").await;
    ok(root, "CREATE VIEW v AS SELECT n FROM app.t").await;
    ok(root, "SET search_path = app, public").await;
    for (view, body) in [
        ("mt", "SELECT n FROM t"),
        ("mq", "SELECT n FROM app.dup"),
        ("mv", "SELECT n FROM v"),
        ("md", "SELECT n FROM dup"),
        ("mg", "SELECT 1 AS n"),
        ("mp", "SELECT n FROM pub"),
        ("ml", "SELECT n FROM late"),
    ] {
        ok(
            root,
            &format!("CREATE MATERIALIZED VIEW public.{view} AS {body}"),
        )
        .await;
        as_made_earlier(root, view).await;
    }
    ok(root, "RESET search_path").await;
    let (code, message) = refusal(root, "REFRESH MATERIALIZED VIEW mt").await;
    assert_eq!(code, "55000", "{message}");
    // The table `ml` was made over is dropped, and a table of its name made again; the table `mt`
    // was made over gets a namesake in a schema the earlier release's `REFRESH` never looked in.
    ok(root, "DROP TABLE late").await;
    ok(root, "CREATE TABLE late (n TEXT)").await;
    ok(root, "INSERT INTO late VALUES ('other')").await;
    ok(root, "CREATE TABLE other.t (n TEXT)").await;
    ok(root, "INSERT INTO other.t VALUES ('other')").await;
    // A table created after the view was made cannot have been read by it: a namesake of `pub` in
    // another schema leaves `mp` bound.
    ok(root, "CREATE TABLE other.pub (n TEXT)").await;
    ok(root, "INSERT INTO other.pub VALUES ('other')").await;
    // What is recorded for a view whose table is gone is forgotten: its id may be given to another
    // table.
    ok(root, "CREATE MATERIALIZED VIEW mx AS SELECT n FROM app.t").await;
    // An earlier release dropped the view, and the rows recorded for it stayed.
    ok(
        root,
        "CREATE TABLE left_rows AS SELECT * FROM nusadb_matview_tables WHERE view_id IN (SELECT \
         view_id FROM nusadb_matview_tables WHERE name = 'mx')",
    )
    .await;
    ok(root, "DROP MATERIALIZED VIEW mx").await;
    ok(
        root,
        "INSERT INTO nusadb_matview_tables SELECT * FROM left_rows",
    )
    .await;
    ok(root, "DROP TABLE left_rows").await;
    let recorded = "SELECT count(*) FROM nusadb_matview_tables WHERE name = 'mx'";
    assert_eq!(one(root, recorded).await, "1");

    // As the database opens.
    let settled = nusadb_sql::settle_materialized_views(&*db.engine).unwrap();
    assert_eq!(settled.recorded, ["mq", "mv", "mg", "mp"]);
    assert_eq!(
        settled.unresolved,
        [
            (
                "mt".to_owned(),
                "no relation \"t\" exists in the default schema".to_owned()
            ),
            (
                "md".to_owned(),
                "\"dup\" is carried by 2 relations".to_owned()
            ),
            (
                "ml".to_owned(),
                "\"late\" was created after the view".to_owned()
            ),
        ]
    );
    assert_eq!(
        nusadb_sql::settle_materialized_views(&*db.engine).unwrap(),
        nusadb_sql::SettledMatviews::default()
    );

    let root = &mut db.root;
    assert_eq!(one(root, recorded).await, "0");
    for name in ["t", "app.v", "app.pub"] {
        ok(root, &format!("CREATE TABLE {name} (n TEXT)")).await;
        ok(root, &format!("INSERT INTO {name} VALUES ('other')")).await;
    }
    ok(root, "SET search_path = app, other, public").await;
    for view in ["mq", "mv", "mp"] {
        ok(root, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(list(root, &format!("SELECT n FROM {view}")).await, "app");
    }
    ok(root, "REFRESH MATERIALIZED VIEW mg").await;
    for (view, why) in [
        ("mt", "no relation \"t\" exists in the default schema"),
        ("md", "\"dup\" is carried by 2 relations"),
        ("ml", "\"late\" was created after the view"),
    ] {
        let (code, message) = refusal(root, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(code, "55000", "{message}");
        assert!(message.contains(why), "{message}");
        assert_eq!(list(root, &format!("SELECT n FROM {view}")).await, "app");
    }
}

/// A body whose rows depend on the role that computes them is never maintained row by row: the
/// rows maintenance projects would then depend on which role writes the base table. Such a view is
/// refreshed, on behalf of its owner.
#[tokio::test]
async fn a_body_that_reads_the_acting_role_is_not_maintained_row_by_row() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (x INT)").await;
    ok(root, "CREATE SEQUENCE s").await;
    for projection in [
        "current_user",
        "current_role",
        "user",
        "session_user",
        "current_setting('search_path')",
        "nextval('s')",
        "currval('s')",
    ] {
        refused(
            root,
            &format!(
                "CREATE MATERIALIZED VIEW m WITH (incremental = true) AS SELECT x, {projection} \
                 AS who FROM t"
            ),
            "0A000",
        )
        .await;
        refused(
            root,
            &format!(
                "CREATE MATERIALIZED VIEW m WITH (incremental = true) AS SELECT x FROM t WHERE \
                 {projection} IS NOT NULL"
            ),
            "0A000",
        )
        .await;
    }
}

/// A materialized view renamed with `ALTER MATERIALIZED VIEW ... RENAME TO`, or with `ALTER TABLE`,
/// keeps its definition, its incremental maintenance and the record of what it reads: it refreshes
/// under its new name from the same tables, also once the database has opened again.
/// `ALTER MATERIALIZED VIEW` refuses a name that is not a materialized view's. Its comment goes with
/// it.
#[tokio::test]
async fn a_renamed_materialized_view_keeps_what_it_reads() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (n TEXT)",
        "INSERT INTO app.t VALUES ('real')",
        "SET search_path = app, public",
        "CREATE MATERIALIZED VIEW public.mv AS SELECT n FROM t",
        "CREATE MATERIALIZED VIEW public.mw WITH (incremental = true) AS SELECT n FROM t",
        "RESET search_path",
        "COMMENT ON MATERIALIZED VIEW mv IS 'kept'",
        "COMMENT ON MATERIALIZED VIEW mw IS 'kept too'",
        "ALTER MATERIALIZED VIEW mv RENAME TO mv2",
        "ALTER TABLE mw RENAME TO mw2",
    ] {
        ok(root, sql).await;
    }
    // The comments go with the views.
    assert_eq!(
        list(
            root,
            "SELECT object_name || '=' || description FROM information_schema.nusadb_comments \
             WHERE object_type = 'MATERIALIZED VIEW' ORDER BY 1"
        )
        .await,
        "mv2=kept,mw2=kept too"
    );
    refused(root, "ALTER MATERIALIZED VIEW app.t RENAME TO x", "42809").await;
    let recorded = "SELECT name FROM nusadb_matview_tables WHERE view_id = table_id ORDER BY 1";
    assert_eq!(list(root, recorded).await, "mv2,mw2");
    refused(root, "REFRESH MATERIALIZED VIEW mv", "42P01").await;
    ok(
        root,
        "ALTER MATERIALIZED VIEW IF EXISTS nothing RENAME TO x",
    )
    .await;

    // As the database opens.
    assert_eq!(
        nusadb_sql::settle_materialized_views(&*db.engine).unwrap(),
        nusadb_sql::SettledMatviews::default()
    );
    let root = &mut db.root;
    assert_eq!(list(root, recorded).await, "mv2,mw2");
    ok(root, "CREATE TABLE t (n TEXT)").await;
    ok(root, "INSERT INTO t VALUES ('other')").await;
    ok(root, "REFRESH MATERIALIZED VIEW mv2").await;
    assert_eq!(list(root, "SELECT n FROM mv2").await, "real");
    ok(root, "INSERT INTO app.t VALUES ('more')").await;
    assert_eq!(
        list(root, "SELECT n FROM mw2 ORDER BY n").await,
        "more,real"
    );
    ok(root, "REFRESH MATERIALIZED VIEW mw2").await;
    assert_eq!(
        list(root, "SELECT n FROM mw2 ORDER BY n").await,
        "more,real"
    );
    refused(root, "DROP TABLE app.t", "2BP01").await;
}

/// `CREATE OR REPLACE MATERIALIZED VIEW` refuses a body that reads the view itself, directly,
/// through a plain view, or through materialized views that read it, with `42P17`, and leaves the
/// view as it was: such views could each only be refreshed from the other's rows.
#[tokio::test]
async fn a_materialized_view_cannot_be_replaced_to_read_itself() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE MATERIALIZED VIEW mva AS SELECT a FROM t",
        "CREATE MATERIALIZED VIEW mvb AS SELECT a FROM mva",
        "CREATE MATERIALIZED VIEW mvc AS SELECT a FROM mvb",
        "CREATE VIEW pv AS SELECT a FROM mvc",
    ] {
        ok(root, sql).await;
    }
    for body in [
        "SELECT a FROM mva",
        "SELECT a FROM mvb",
        "SELECT a FROM mvc",
        "SELECT a FROM pv",
        "SELECT a FROM t WHERE a IN (SELECT a FROM mvc)",
    ] {
        let (code, message) = refusal(
            root,
            &format!("CREATE OR REPLACE MATERIALIZED VIEW mva AS {body}"),
        )
        .await;
        assert_eq!(code, "42P17", "{body}: {message}");
        assert!(message.contains("\"mva\" cannot read itself"), "{message}");
    }
    let (_, message) = refusal(
        root,
        "CREATE OR REPLACE MATERIALIZED VIEW mva AS SELECT a FROM mvc",
    )
    .await;
    assert!(
        message.contains("reads \"mvc\", which reads \"mva\""),
        "{message}"
    );
    ok(root, "INSERT INTO t VALUES (2)").await;
    for view in ["mva", "mvb", "mvc"] {
        ok(root, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
    }
    assert_eq!(list(root, "SELECT a FROM mvc ORDER BY a").await, "1,2");
    // A view that does not lead back may be read, and a replaced view keeps its readers.
    ok(
        root,
        "CREATE OR REPLACE MATERIALIZED VIEW mvc AS SELECT a + 10 AS a FROM mva",
    )
    .await;
    assert_eq!(list(root, "SELECT a FROM pv ORDER BY a").await, "11,12");
    refused(root, "DROP MATERIALIZED VIEW mva", "2BP01").await;
    ok(root, "DROP TABLE t CASCADE").await;
    assert_eq!(
        one(root, "SELECT count(*) FROM nusadb_matview_tables").await,
        "0"
    );
}

/// A drop with `CASCADE` takes a chain of 3000 materialized views, each reading the one before:
/// the plain drop is refused for the dependents, the cascaded one drops every view of the chain,
/// names them in its notices (the first thousand, then a count of the rest), and leaves the
/// session working and the catalog with no view left.
#[tokio::test]
async fn a_drop_cascades_through_a_chain_of_any_length() {
    const DEPTH: usize = 3000;
    let mut db = Db::new().await;
    let root = &mut db.root;
    ok(root, "CREATE TABLE t (a INT)").await;
    ok(root, "INSERT INTO t VALUES (1)").await;
    let mut previous = "t".to_owned();
    for level in 0..DEPTH {
        ok(
            root,
            &format!("CREATE MATERIALIZED VIEW c{level} AS SELECT a FROM {previous}"),
        )
        .await;
        previous = format!("c{level}");
    }
    refused(root, "DROP TABLE t", "2BP01").await;
    let mut conn = open_with_notices(&db).await;
    let raised = notices(&mut conn, "DROP TABLE t CASCADE").await;
    // One notice per view, the first thousand kept and the rest counted.
    assert_eq!(raised.len(), 1001, "{:?}", raised.first());
    assert_eq!(raised[0].2, "drop cascades to materialized view \"c0\"");
    assert_eq!(raised[999].2, "drop cascades to materialized view \"c999\"");
    assert!(
        raised[1000]
            .2
            .starts_with(&format!("{} more notices", DEPTH - 1000)),
        "{:?}",
        raised[1000]
    );
    let root = &mut db.root;
    assert_eq!(one(root, "SELECT count(*) FROM nusadb_matviews").await, "0");
    assert_eq!(
        one(root, "SELECT count(*) FROM nusadb_matview_tables").await,
        "0"
    );
}

/// A table dropped without `CASCADE` takes its partitions and their partitions with it, and a
/// materialized view reading any of them, at any depth, refuses the drop (`2BP01`); `CASCADE` drops
/// the view too, with a notice. A tree of many levels is dropped without nesting.
#[tokio::test]
async fn a_view_over_any_partition_below_holds_up_the_drop() {
    const LEVELS: usize = 60;
    let db = Db::new().await;
    let mut conn = open_with_notices(&db).await;
    for sql in [
        "CREATE TABLE pt (k INT, j INT) PARTITION BY RANGE (k)",
        "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (j)",
        "CREATE TABLE pt1a PARTITION OF pt1 FOR VALUES FROM (0) TO (10)",
        "INSERT INTO pt VALUES (1, 1)",
        "CREATE MATERIALIZED VIEW ma AS SELECT k FROM pt1a",
        "CREATE TABLE par (x INT)",
        "CREATE TABLE kid (y INT) INHERITS (par)",
        "CREATE TABLE gkid (z INT) INHERITS (kid)",
        "CREATE MATERIALIZED VIEW mg AS SELECT z FROM gkid",
    ] {
        notices(&mut conn, sql).await;
    }
    for sql in [
        "DROP TABLE pt",
        "DROP TABLE pt1",
        "DROP TABLE par",
        "DROP TABLE kid",
    ] {
        let (code, message) = refusal(&mut conn, sql).await;
        assert_eq!(code, "2BP01", "{sql}: {message}");
    }
    let (_, message) = refusal(&mut conn, "DROP TABLE pt").await;
    assert!(message.contains("\"pt1a\""), "{message}");
    assert_eq!(list(&mut conn, "SELECT k FROM ma").await, "1");
    for (sql, view) in [
        ("DROP TABLE pt CASCADE", "ma"),
        ("DROP TABLE par CASCADE", "mg"),
    ] {
        let raised = notices(&mut conn, sql).await;
        assert_eq!(
            raised
                .iter()
                .map(|(_, _, message)| message.as_str())
                .collect::<Vec<_>>(),
            [format!("drop cascades to materialized view \"{view}\"")],
            "{sql}"
        );
    }

    // Many levels of partitions, each a partition of the one above.
    notices(&mut conn, "CREATE TABLE d0 (k INT) PARTITION BY RANGE (k)").await;
    for level in 1..LEVELS {
        notices(
            &mut conn,
            &format!(
                "CREATE TABLE d{level} PARTITION OF d{} FOR VALUES FROM (0) TO (10) PARTITION BY \
                 RANGE (k)",
                level - 1
            ),
        )
        .await;
    }
    notices(
        &mut conn,
        &format!(
            "CREATE TABLE dleaf PARTITION OF d{} FOR VALUES FROM (0) TO (10)",
            LEVELS - 1
        ),
    )
    .await;
    notices(
        &mut conn,
        "CREATE MATERIALIZED VIEW md AS SELECT k FROM dleaf",
    )
    .await;
    assert_eq!(refusal(&mut conn, "DROP TABLE d0").await.0, "2BP01");
    assert_eq!(notices(&mut conn, "DROP TABLE d0 CASCADE").await.len(), 1);
    assert_eq!(refusal(&mut conn, "SELECT * FROM dleaf").await.0, "42P01");
    assert_eq!(refusal(&mut conn, "SELECT * FROM md").await.0, "42P01");
}

/// A materialized view being created holds what its body reads until it commits, and a drop or a
/// replacement of one of those holds it exclusively before it reads what depends on it: of the two,
/// whichever comes second is refused (`40001`) while the other runs, and once the other has
/// committed it is held up by it (`2BP01`) or finds the relation gone (`42P01`). So the drop and
/// the creation never both commit.
#[tokio::test]
async fn a_creation_and_a_drop_of_what_it_reads_never_both_commit() {
    let mut db = Db::new().await;
    let mut other = wire_session::session(&db, wire_session::ROOT).await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE t (x INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE VIEW v AS SELECT x FROM t",
        "CREATE TABLE pt (k INT) PARTITION BY RANGE (k)",
        "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (k)",
        "CREATE TABLE pt1a PARTITION OF pt1 FOR VALUES FROM (0) TO (10)",
    ] {
        ok(root, sql).await;
    }
    // The creation first.
    for (create, drops) in [
        (
            "CREATE MATERIALIZED VIEW m AS SELECT x FROM v",
            &[
                "DROP VIEW v",
                "DROP VIEW v CASCADE",
                "CREATE OR REPLACE VIEW v AS SELECT 2 AS x",
            ][..],
        ),
        (
            "CREATE MATERIALIZED VIEW m AS SELECT x FROM t",
            &["DROP TABLE t", "DROP TABLE t CASCADE"][..],
        ),
        (
            "CREATE MATERIALIZED VIEW m AS SELECT k AS x FROM pt1a",
            &["DROP TABLE pt", "DROP TABLE pt CASCADE"][..],
        ),
    ] {
        ok(root, "BEGIN").await;
        ok(root, create).await;
        for drop in drops {
            refused(&mut other, drop, "40001").await;
        }
        ok(root, "COMMIT").await;
        refused(&mut other, drops[0], "2BP01").await;
        ok(root, "DROP MATERIALIZED VIEW m").await;
    }
    // The drop first.
    for (drop, create, then) in [
        (
            "DROP VIEW v",
            "CREATE MATERIALIZED VIEW m AS SELECT x FROM v",
            "42P01",
        ),
        (
            "DROP TABLE pt",
            "CREATE MATERIALIZED VIEW m AS SELECT k FROM pt1a",
            "42P01",
        ),
        (
            "DROP TABLE t",
            "CREATE MATERIALIZED VIEW m AS SELECT x FROM t",
            "42P01",
        ),
    ] {
        ok(&mut other, "BEGIN").await;
        ok(&mut other, drop).await;
        refused(root, create, "40001").await;
        ok(&mut other, "COMMIT").await;
        refused(root, create, then).await;
    }
    // A view dropped and made again under its name after a transaction's snapshot is not the view
    // the creation was analyzed over.
    for sql in [
        "CREATE TABLE t (x INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE VIEW v AS SELECT x FROM t",
        "BEGIN ISOLATION LEVEL REPEATABLE READ",
        "SELECT count(*) FROM t",
    ] {
        ok(root, sql).await;
    }
    ok(&mut other, "DROP VIEW v").await;
    ok(&mut other, "CREATE VIEW v AS SELECT 666 AS x").await;
    refused(
        root,
        "CREATE MATERIALIZED VIEW m AS SELECT x FROM v",
        "40001",
    )
    .await;
    ok(root, "ROLLBACK").await;
    ok(root, "CREATE MATERIALIZED VIEW m AS SELECT x FROM v").await;
    assert_eq!(list(root, "SELECT x FROM m").await, "666");
}

/// `ALTER MATERIALIZED VIEW` refuses a name that holds another kind of relation with `42809`, as
/// it does a table's, whether or not `IF EXISTS` is written; a name that holds nothing is `42P01`,
/// or with `IF EXISTS` a notice.
#[tokio::test]
async fn altering_a_materialized_view_refuses_another_kind_of_relation() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE t (a INT)",
        "CREATE VIEW pv AS SELECT a FROM t",
        "CREATE VIEW app.av AS SELECT a FROM t",
        "CREATE SEQUENCE sq",
        "CREATE MATERIALIZED VIEW mv AS SELECT a FROM t",
    ] {
        ok(root, sql).await;
    }
    for name in ["pv", "app.av", "sq", "t", "app.t2"] {
        if name == "app.t2" {
            ok(root, "CREATE TABLE app.t2 (a INT)").await;
        }
        for form in [
            format!("ALTER MATERIALIZED VIEW {name} RENAME TO x"),
            format!("ALTER MATERIALIZED VIEW IF EXISTS {name} RENAME TO x"),
            format!("ALTER MATERIALIZED VIEW {name} OWNER TO alice"),
            format!("ALTER MATERIALIZED VIEW IF EXISTS {name} OWNER TO alice"),
        ] {
            refused(root, &form, "42809").await;
        }
    }
    refused(root, "ALTER MATERIALIZED VIEW nothing RENAME TO x", "42P01").await;
    refused(
        root,
        "ALTER MATERIALIZED VIEW nothing OWNER TO alice",
        "42P01",
    )
    .await;
    ok(
        root,
        "ALTER MATERIALIZED VIEW IF EXISTS nothing RENAME TO x",
    )
    .await;
    ok(
        root,
        "ALTER MATERIALIZED VIEW IF EXISTS nothing OWNER TO alice",
    )
    .await;
    ok(root, "ALTER MATERIALIZED VIEW mv OWNER TO alice").await;
    ok(root, "ALTER MATERIALIZED VIEW mv RENAME TO mv2").await;
    ok(root, "SELECT * FROM pv").await;
    ok(root, "SELECT nextval('sq')").await;
    assert_eq!(
        list(
            root,
            "SELECT name FROM nusadb_matview_tables WHERE view_id = table_id"
        )
        .await,
        "mv2"
    );
}

/// `ALTER TABLE ... DROP COLUMN ... CASCADE` raises one notice for each object it drops with the
/// column, also for the ones it reaches through another, and none for an object it does not drop.
#[tokio::test]
async fn a_column_dropped_with_cascade_names_each_object_it_takes() {
    let db = Db::new().await;
    let mut conn = open_with_notices(&db).await;
    for sql in [
        "CREATE TABLE tc (a INT, b INT)",
        "CREATE MATERIALIZED VIEW mc AS SELECT a, b FROM tc",
        "CREATE MATERIALIZED VIEW mc2 AS SELECT a FROM tc",
        "CREATE MATERIALIZED VIEW mc3 AS SELECT b FROM mc",
        "CREATE VIEW vc AS SELECT b FROM tc",
        "CREATE VIEW vc2 AS SELECT b FROM vc",
        "CREATE POLICY p ON tc USING (b > 0)",
    ] {
        notices(&mut conn, sql).await;
    }
    let mut raised: Vec<String> = notices(&mut conn, "ALTER TABLE tc DROP COLUMN b CASCADE")
        .await
        .into_iter()
        .map(|(severity, code, message)| {
            assert_eq!((severity.as_str(), code.as_str()), ("NOTICE", "00000"));
            message
        })
        .collect();
    raised.sort();
    assert_eq!(
        raised,
        [
            "drop cascades to materialized view \"mc\"",
            "drop cascades to materialized view \"mc3\"",
            "drop cascades to policy \"p\" on table \"tc\"",
            "drop cascades to view \"vc\"",
            "drop cascades to view \"vc2\"",
        ]
    );
    for gone in ["mc", "mc3", "vc", "vc2"] {
        assert_eq!(
            refusal(&mut conn, &format!("SELECT * FROM {gone}")).await.0,
            "42P01"
        );
    }
    assert_eq!(list(&mut conn, "SELECT count(*) FROM mc2").await, "0");
}

/// A view of another schema carries its own name after the schema's, so a view an earlier release
/// made over a table of that name in the default schema cannot be told from one over the view: it
/// keeps its rows and is not refreshed. Without the namesake view it is recorded over the table.
#[tokio::test]
async fn a_view_of_another_schema_carries_the_name_of_an_earlier_views_table() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA x",
        "CREATE TABLE v (n INT)",
        "CREATE TABLE w (n INT)",
        "CREATE VIEW x.v AS SELECT 1 AS n",
        "CREATE MATERIALIZED VIEW mv_v AS SELECT n FROM v",
        "CREATE MATERIALIZED VIEW mv_w AS SELECT n FROM w",
        // As an earlier release left them: nothing recorded.
        "DELETE FROM nusadb_matview_tables",
    ] {
        ok(root, sql).await;
    }
    let settled = nusadb_sql::settle_materialized_views(&*db.engine).unwrap();
    assert_eq!(settled.recorded, ["mv_w"]);
    assert_eq!(
        settled.unresolved,
        [(
            "mv_v".to_owned(),
            "\"v\" is carried by 2 relations".to_owned()
        )]
    );
}

/// A view an earlier release made over a partitioned table, or a table others inherit from, is
/// recorded over it as the database opens though partitions and children were made after the view:
/// they are read through the table, not named by the body.
#[tokio::test]
async fn an_earlier_view_over_a_parent_reads_the_parts_made_after_it() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE parted (k INT, n TEXT) PARTITION BY RANGE (k)",
        "CREATE TABLE par (n TEXT)",
        "CREATE MATERIALIZED VIEW mpart AS SELECT n FROM parted",
        "CREATE MATERIALIZED VIEW mpar AS SELECT n FROM par",
    ] {
        ok(root, sql).await;
    }
    // As an earlier release left them: nothing recorded.
    ok(root, "DELETE FROM nusadb_matview_tables").await;
    for sql in [
        "CREATE TABLE parted1 PARTITION OF parted FOR VALUES FROM (0) TO (10)",
        "INSERT INTO parted VALUES (1, 'part')",
        "CREATE TABLE kid () INHERITS (par)",
        "INSERT INTO kid VALUES ('kid')",
    ] {
        ok(root, sql).await;
    }
    let settled = nusadb_sql::settle_materialized_views(&*db.engine).unwrap();
    assert_eq!(settled.recorded, ["mpart", "mpar"]);
    assert!(settled.unresolved.is_empty(), "{:?}", settled.unresolved);
    let root = &mut db.root;
    for (view, rows) in [("mpart", "part"), ("mpar", "kid")] {
        ok(root, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
        assert_eq!(list(root, &format!("SELECT n FROM {view}")).await, rows);
    }
}

/// A cascaded drop holds every materialized view it reaches, not only the relation it names, so a
/// creation over a view inside the drop's closure and the drop never both commit: whichever runs
/// second is refused with `40001`, and once the first commits the second meets what it left
/// (`2BP01` for a drop that then has no CASCADE, `42P01` for a creation over what is gone). Two
/// drops whose closures overlap refuse each other the same way, never with an internal error.
#[tokio::test]
async fn a_cascaded_drop_holds_every_view_it_reaches() {
    let mut db = Db::new().await;
    let mut other = wire_session::session(&db, wire_session::ROOT).await;
    let root = &mut db.root;
    let chain = [
        "CREATE TABLE t (x INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE MATERIALIZED VIEW m1 AS SELECT x FROM t",
        "CREATE MATERIALIZED VIEW m2 AS SELECT x FROM m1",
        "CREATE VIEW v2 AS SELECT x FROM m2",
    ];
    for sql in chain {
        ok(root, sql).await;
    }
    // The creation over a member first, uncommitted: every drop reaching the member is refused.
    for (create, drops) in [
        (
            "CREATE MATERIALIZED VIEW m3 AS SELECT x FROM m2",
            &[
                "DROP TABLE t CASCADE",
                "DROP MATERIALIZED VIEW m1 CASCADE",
                "DROP MATERIALIZED VIEW m2 CASCADE",
            ][..],
        ),
        (
            "CREATE MATERIALIZED VIEW m3 AS SELECT x FROM v2",
            &[
                "DROP TABLE t CASCADE",
                "DROP MATERIALIZED VIEW m1 CASCADE",
                "DROP MATERIALIZED VIEW m2 CASCADE",
                "DROP VIEW v2 CASCADE",
            ][..],
        ),
    ] {
        ok(&mut other, "BEGIN").await;
        ok(&mut other, create).await;
        for drop in drops {
            refused(root, drop, "40001").await;
        }
        ok(&mut other, "COMMIT").await;
        refused(root, "DROP MATERIALIZED VIEW m2", "2BP01").await;
        ok(root, "DROP MATERIALIZED VIEW m3").await;
    }
    // The drop first, uncommitted: a creation over a member is refused, and after the commit the
    // member is gone.
    ok(&mut other, "BEGIN").await;
    ok(&mut other, "DROP TABLE t CASCADE").await;
    refused(
        root,
        "CREATE MATERIALIZED VIEW m3 AS SELECT x FROM m2",
        "40001",
    )
    .await;
    refused(
        root,
        "CREATE MATERIALIZED VIEW m3 AS SELECT x FROM m1",
        "40001",
    )
    .await;
    ok(&mut other, "ROLLBACK").await;
    ok(&mut other, "BEGIN").await;
    ok(&mut other, "DROP TABLE t CASCADE").await;
    ok(&mut other, "COMMIT").await;
    refused(
        root,
        "CREATE MATERIALIZED VIEW m3 AS SELECT x FROM m2",
        "42P01",
    )
    .await;
    assert_eq!(
        list(root, "SELECT name FROM nusadb_matviews ORDER BY 1").await,
        ""
    );
    // Two drops whose closures overlap: the second waits for nothing and is refused with 40001,
    // then succeeds, or finds nothing left, once the first commits. (The plain view v2 holds up
    // no drop and was not dropped.)
    ok(root, "DROP VIEW IF EXISTS v2").await;
    for sql in chain {
        ok(root, sql).await;
    }
    ok(root, "CREATE TABLE u (x INT)").await;
    ok(
        root,
        "CREATE MATERIALIZED VIEW mu AS SELECT t.x FROM t JOIN u ON t.x = u.x",
    )
    .await;
    ok(&mut other, "BEGIN").await;
    ok(&mut other, "DROP MATERIALIZED VIEW m1 CASCADE").await;
    refused(root, "DROP TABLE t CASCADE", "40001").await;
    refused(root, "DROP MATERIALIZED VIEW m2 CASCADE", "40001").await;
    ok(&mut other, "COMMIT").await;
    ok(root, "DROP TABLE t CASCADE").await;
    assert_eq!(
        list(root, "SELECT name FROM nusadb_matviews ORDER BY 1").await,
        ""
    );
    ok(&mut other, "BEGIN").await;
    ok(&mut other, "DROP TABLE u CASCADE").await;
    ok(root, "CREATE TABLE t (x INT)").await;
    ok(root, "CREATE MATERIALIZED VIEW mt AS SELECT x FROM t").await;
    ok(&mut other, "COMMIT").await;
    ok(root, "DROP TABLE t CASCADE").await;
    assert_eq!(
        list(root, "SELECT name FROM nusadb_matviews ORDER BY 1").await,
        ""
    );
}

/// A cascaded drop reads the readers of every view it reaches as they are when it holds the view,
/// not as they were when its transaction began: a view created over a member and committed after
/// the drop's snapshot was taken is dropped with the member instead of being left over a table
/// that is gone.
#[tokio::test]
async fn a_cascaded_drop_reads_the_readers_of_each_view_fresh() {
    let mut db = Db::new().await;
    let mut other = wire_session::session(&db, wire_session::ROOT).await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE t (x INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE MATERIALIZED VIEW m1 AS SELECT x FROM t",
        "CREATE MATERIALIZED VIEW m2 AS SELECT x FROM m1",
    ] {
        ok(root, sql).await;
    }
    for (drop, left) in [
        ("DROP TABLE t CASCADE", "CREATE TABLE t (x INT)"),
        (
            "DROP MATERIALIZED VIEW m1 CASCADE",
            "CREATE TABLE t (x INT)",
        ),
    ] {
        // The drop's transaction takes its snapshot before the creation commits.
        ok(root, "BEGIN ISOLATION LEVEL REPEATABLE READ").await;
        assert_eq!(one(root, "SELECT count(*) FROM t").await, "1");
        ok(
            &mut other,
            "CREATE MATERIALIZED VIEW m3 AS SELECT x FROM m2",
        )
        .await;
        ok(root, drop).await;
        ok(root, "COMMIT").await;
        assert_eq!(
            list(root, "SELECT name FROM nusadb_matviews ORDER BY 1").await,
            ""
        );
        refused(root, "REFRESH MATERIALIZED VIEW m3", "42P01").await;
        for sql in [
            "DROP TABLE IF EXISTS t",
            left,
            "INSERT INTO t VALUES (1)",
            "CREATE MATERIALIZED VIEW m1 AS SELECT x FROM t",
            "CREATE MATERIALIZED VIEW m2 AS SELECT x FROM m1",
        ] {
            ok(root, sql).await;
        }
    }
}

/// A rename of a materialized view and a creation over it never both commit: the creation that
/// runs while the rename is open is refused with `40001`, and so is the rename that runs while the
/// creation is open; a creation analyzed before a rename committed is refused as well, since the
/// record it would make names a table no longer there under that name.
#[tokio::test]
async fn a_rename_and_a_creation_over_the_view_never_both_commit() {
    let mut db = Db::new().await;
    let mut other = wire_session::session(&db, wire_session::ROOT).await;
    let root = &mut db.root;
    for sql in [
        "CREATE TABLE t (x INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE MATERIALIZED VIEW m0 AS SELECT x FROM t",
    ] {
        ok(root, sql).await;
    }
    ok(&mut other, "BEGIN").await;
    ok(&mut other, "CREATE MATERIALIZED VIEW m AS SELECT x FROM m0").await;
    refused(root, "ALTER MATERIALIZED VIEW m0 RENAME TO m0x", "40001").await;
    ok(&mut other, "COMMIT").await;
    refused(root, "ALTER MATERIALIZED VIEW m0 RENAME TO m0x", "2BP01").await;
    ok(root, "REFRESH MATERIALIZED VIEW m").await;
    assert_eq!(one(root, "SELECT x FROM m").await, "1");
    ok(root, "DROP MATERIALIZED VIEW m").await;
    ok(&mut other, "BEGIN").await;
    ok(&mut other, "ALTER MATERIALIZED VIEW m0 RENAME TO m0x").await;
    refused(
        root,
        "CREATE MATERIALIZED VIEW m AS SELECT x FROM m0",
        "40001",
    )
    .await;
    ok(&mut other, "COMMIT").await;
    refused(
        root,
        "CREATE MATERIALIZED VIEW m AS SELECT x FROM m0",
        "42P01",
    )
    .await;
    ok(root, "CREATE MATERIALIZED VIEW m AS SELECT x FROM m0x").await;
    assert_eq!(one(root, "SELECT x FROM m").await, "1");
}

/// A drop names in its notices only what it drops: one refused for a conflict names nothing, and a
/// schema drop names each table, view and sequence of the schema once, the materialized views it
/// reaches, and never a partition or child already gone with its parent.
#[tokio::test]
async fn a_drop_names_what_it_drops_and_nothing_else() {
    let db = Db::new().await;
    let mut conn = open_with_notices(&db).await;
    let mut other = wire_session::session(&db, wire_session::ROOT).await;
    for sql in [
        "CREATE TABLE t (x INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE MATERIALIZED VIEW m1 AS SELECT x FROM t",
        "CREATE MATERIALIZED VIEW m2 AS SELECT x FROM m1",
    ] {
        notices(&mut conn, sql).await;
    }
    ok(&mut other, "BEGIN").await;
    ok(
        &mut other,
        "CREATE MATERIALIZED VIEW m3 AS SELECT x FROM m2",
    )
    .await;
    let (code, _) = refusal(&mut conn, "DROP TABLE t CASCADE").await;
    assert_eq!(code, "40001");
    // The refused statement raised no notice: the next statement's notices are only its own.
    let raised = notices(&mut conn, "DROP TABLE IF EXISTS nothing_here").await;
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert!(
        raised[0].2.contains("does not exist, skipping"),
        "{raised:?}"
    );
    ok(&mut other, "COMMIT").await;
    let raised = notices(&mut conn, "DROP TABLE t CASCADE").await;
    let mut names: Vec<&str> = raised.iter().map(|(_, _, m)| m.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "drop cascades to materialized view \"m1\"",
            "drop cascades to materialized view \"m2\"",
            "drop cascades to materialized view \"m3\"",
        ]
    );
    // A schema with a partitioned table, a table, a view and a sequence, and materialized views
    // outside it reading them.
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (a INT)",
        "CREATE VIEW s.v AS SELECT a FROM s.t",
        "CREATE SEQUENCE s.sq",
        "CREATE TABLE s.pt (k INT) PARTITION BY RANGE (k)",
        "CREATE TABLE s.pt1 PARTITION OF s.pt FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (k)",
        "CREATE TABLE s.pt1a PARTITION OF s.pt1 FOR VALUES FROM (0) TO (5)",
        "CREATE MATERIALIZED VIEW mt AS SELECT a FROM s.t",
        "CREATE MATERIALIZED VIEW mv AS SELECT a FROM s.v",
        "CREATE MATERIALIZED VIEW mp AS SELECT k FROM s.pt1a",
    ] {
        notices(&mut conn, sql).await;
    }
    let raised = notices(&mut conn, "DROP SCHEMA s CASCADE").await;
    let mut names: Vec<&str> = raised.iter().map(|(_, _, m)| m.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "drop cascades to materialized view \"mp\"",
            "drop cascades to materialized view \"mt\"",
            "drop cascades to materialized view \"mv\"",
            "drop cascades to sequence \"s.sq\"",
            "drop cascades to table \"s.pt\"",
            "drop cascades to table \"s.t\"",
            "drop cascades to view \"s.v\"",
        ]
    );
}

/// The SQLSTATE `sql` is refused with, and the notices it raised on the way.
async fn refusal_and_notices(conn: &mut Conn, sql: &str) -> (String, Vec<String>) {
    wire_session::send(
        conn,
        nusadb_wire::FrontendMessage::Query {
            sql: sql.to_owned(),
        },
    )
    .await;
    let mut refused = None;
    let mut raised = Vec::new();
    loop {
        match wire_session::next(conn).await {
            nusadb_wire::BackendMessage::NoticeResponse { message, .. } => raised.push(message),
            nusadb_wire::BackendMessage::Error { code, .. } => refused = Some(code),
            nusadb_wire::BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    (
        refused.unwrap_or_else(|| panic!("`{sql}` was not refused")),
        raised,
    )
}

/// A cascaded drop refused part of the way by a conflict with another transaction names none of
/// the objects it would have dropped: its notices are raised once it has dropped them all.
#[tokio::test]
async fn a_drop_refused_part_of_the_way_names_nothing() {
    let db = Db::new().await;
    let mut conn = open_with_notices(&db).await;
    let mut other = wire_session::session(&db, wire_session::ROOT).await;
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.a1 (x INT)",
        "CREATE TABLE s.b2 (x INT)",
        "CREATE TABLE s.c3 (x INT)",
        "CREATE VIEW s.v AS SELECT x FROM s.c3",
        "CREATE TABLE t (x INT)",
        "CREATE MATERIALIZED VIEW m1 AS SELECT x FROM t",
        "CREATE TABLE u (x INT)",
    ] {
        notices(&mut conn, sql).await;
    }
    ok(&mut other, "BEGIN").await;
    ok(
        &mut other,
        "CREATE MATERIALIZED VIEW mc AS SELECT x FROM s.c3",
    )
    .await;
    ok(&mut other, "CREATE MATERIALIZED VIEW mu AS SELECT x FROM u").await;
    for sql in ["DROP SCHEMA s CASCADE", "DROP TABLE t, u CASCADE"] {
        let (code, raised) = refusal_and_notices(&mut conn, sql).await;
        assert_eq!(code, "40001", "{sql}");
        assert!(raised.is_empty(), "{sql}: {raised:?}");
    }
    ok(&mut other, "ROLLBACK").await;
    let raised = notices(&mut conn, "DROP SCHEMA s CASCADE").await;
    assert_eq!(raised.len(), 4, "{raised:?}");
    let raised = notices(&mut conn, "DROP TABLE t, u CASCADE").await;
    assert_eq!(raised.len(), 1, "{raised:?}");
}

/// Copy the tab-separated `data` into `table` with `COPY ... FROM STDIN` and return the notices
/// the statement raises.
async fn copy_in(conn: &mut Conn, table: &str, data: &str) -> Vec<(String, String, String)> {
    use nusadb_wire::{BackendMessage, FrontendMessage};
    wire_session::send(
        conn,
        FrontendMessage::Query {
            sql: format!("COPY {table} FROM STDIN"),
        },
    )
    .await;
    loop {
        match wire_session::next(conn).await {
            BackendMessage::CopyInResponse { .. } => break,
            BackendMessage::Error { code, message } => {
                panic!("COPY refused with {code}: {message}")
            },
            _ => {},
        }
    }
    wire_session::send(
        conn,
        FrontendMessage::CopyData {
            data: data.as_bytes().to_vec(),
        },
    )
    .await;
    wire_session::send(conn, FrontendMessage::CopyDone).await;
    let mut out = Vec::new();
    loop {
        match wire_session::next(conn).await {
            BackendMessage::NoticeResponse {
                severity,
                code,
                message,
            } => out.push((severity, code, message)),
            BackendMessage::Error { code, message } => {
                panic!("COPY refused with {code}: {message}")
            },
            BackendMessage::ReadyForQuery(_) => return out,
            _ => {},
        }
    }
}

/// An owner's incrementally maintained view over functions of schema `app`, made under the path
/// `app, public`: `m` calls `calc`, whose body calls `helper`; `mn` calls `nest`, whose body calls
/// `calc`, and filters on `calc`; `ms` calls `calc2`, whose body calls `helper2`. `alice` may write
/// the base table and create functions in `public`.
async fn views_over_app_functions(db: &mut Db) {
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "GRANT USAGE ON SCHEMA app TO owner",
        "GRANT CREATE ON SCHEMA public TO owner, alice",
        // The bodies resolve their names through the path they are made under.
        "SET search_path = app, public",
        "CREATE FUNCTION app.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 1'",
        "CREATE FUNCTION app.calc(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT helper(v)'",
        "CREATE FUNCTION app.nest(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT calc(v) * 10'",
        "CREATE FUNCTION app.helper2(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 2'",
        "CREATE FUNCTION app.calc2(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT helper2(v)'",
        "RESET search_path",
    ] {
        ok(root, sql).await;
    }
    let owner = &mut db.owner;
    for sql in [
        "CREATE TABLE tb (id INT PRIMARY KEY, v INT)",
        "INSERT INTO tb VALUES (1, 1)",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON tb TO alice",
        "SET search_path = app, public",
        "CREATE MATERIALIZED VIEW public.m WITH (incremental = true) AS \
         SELECT id, calc(v) AS c FROM tb",
        "CREATE MATERIALIZED VIEW public.mn WITH (incremental = true) AS \
         SELECT id, nest(v) AS c FROM tb WHERE calc(v) > 2",
        "CREATE MATERIALIZED VIEW public.ms WITH (incremental = true) AS \
         SELECT id, calc2(v) AS c FROM tb",
        "RESET search_path",
    ] {
        ok(owner, sql).await;
    }
}

/// What the three views of [`views_over_app_functions`] hold, as `id:c` lists.
async fn app_view_rows(root: &mut Conn) -> [String; 3] {
    let mut out = [String::new(), String::new(), String::new()];
    for (slot, view) in out.iter_mut().zip(["m", "mn", "ms"]) {
        *slot = ok(root, &format!("SELECT id, c FROM {view} ORDER BY id"))
            .await
            .into_iter()
            .map(|row| format!("{}:{}", row[0].clone().unwrap(), row[1].clone().unwrap()))
            .collect::<Vec<_>>()
            .join(",");
    }
    out
}

/// The owner refreshes each view of [`views_over_app_functions`] under the path it was made
/// under, and what the views hold is what incremental maintenance gave them.
async fn refreshing_changes_nothing(db: &mut Db) {
    let kept = app_view_rows(&mut db.root).await;
    ok(&mut db.owner, "SET search_path = app, public").await;
    for view in ["m", "mn", "ms"] {
        ok(&mut db.owner, &format!("REFRESH MATERIALIZED VIEW {view}")).await;
    }
    ok(&mut db.owner, "RESET search_path").await;
    assert_eq!(app_view_rows(&mut db.root).await, kept);
}

/// The body of a function an incrementally maintained view calls resolves its names through the
/// path the view was made under, whatever the path of the session writing the base table: a
/// function of the same name that the writer puts ahead on its own path neither changes the rows
/// nor ends the maintenance, whichever statement writes.
#[tokio::test]
async fn a_writers_search_path_does_not_reach_a_called_functions_body() {
    let mut db = Db::new().await;
    views_over_app_functions(&mut db).await;
    ok(&mut db.root, "GRANT USAGE ON SCHEMA app TO alice").await;
    let mut alice = open_with_notices_as(&db, "alice").await;
    for sql in [
        "SET search_path = public, app",
        "CREATE FUNCTION public.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT 1000'",
        "CREATE FUNCTION public.helper2(v INT) RETURNS INT LANGUAGE nusascript AS \
         $$ BEGIN RETURN 5; END $$",
    ] {
        notices(&mut alice, sql).await;
    }
    // A statement of the session calling the function directly reads what the body was made
    // over too.
    assert_eq!(one(&mut alice, "SELECT app.calc(1)").await, "2");
    for sql in [
        "INSERT INTO tb VALUES (2, 2), (3, 3)",
        "UPDATE tb SET v = v + 10 WHERE id = 1",
        "DELETE FROM tb WHERE id = 2",
        "INSERT INTO tb VALUES (3, 30) ON CONFLICT (id) DO UPDATE SET v = excluded.v",
        "MERGE INTO tb USING (SELECT 4 AS id, 4 AS v) s ON tb.id = s.id \
         WHEN MATCHED THEN UPDATE SET v = s.v WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.v)",
        "BEGIN",
        "INSERT INTO tb VALUES (5, 5)",
        "SAVEPOINT s",
        "INSERT INTO tb VALUES (6, 6)",
        "ROLLBACK TO SAVEPOINT s",
        "COMMIT",
        "BEGIN",
        "INSERT INTO tb VALUES (7, 7)",
        "ROLLBACK",
    ] {
        let raised = notices(&mut alice, sql).await;
        assert!(raised.is_empty(), "{sql}: {raised:?}");
    }
    let raised = copy_in(&mut alice, "tb", "8\t8\n").await;
    assert!(raised.is_empty(), "{raised:?}");
    for view in ["m", "mn", "ms"] {
        assert!(maintained(&mut db.root, view).await, "{view}");
    }
    assert_eq!(
        app_view_rows(&mut db.root).await,
        [
            "1:12,3:31,4:5,5:6,8:9",
            "1:120,3:310,4:50,5:60,8:90",
            "1:13,3:32,4:6,5:7,8:10",
        ]
        .map(str::to_owned)
    );
    refreshing_changes_nothing(&mut db).await;
}

/// A writer whose path does not find the names of a called function's body, nor has any right on
/// their schema, writes the base table, and the view is kept as its owner's refresh keeps it.
#[tokio::test]
async fn a_writer_whose_path_lacks_the_bodys_schema_writes_the_base() {
    let mut db = Db::new().await;
    views_over_app_functions(&mut db).await;
    for sql in [
        "INSERT INTO tb VALUES (2, 2)",
        "UPDATE tb SET v = 3 WHERE id = 2",
        "DELETE FROM tb WHERE id = 1",
    ] {
        ok(&mut db.alice, sql).await;
    }
    assert!(copy_in(&mut db.alice, "tb", "4\t4\n").await.is_empty());
    for view in ["m", "mn", "ms"] {
        assert!(maintained(&mut db.root, view).await, "{view}");
    }
    assert_eq!(
        app_view_rows(&mut db.root).await,
        ["2:4,4:5", "2:40,4:50", "2:5,4:6"].map(str::to_owned)
    );
    refreshing_changes_nothing(&mut db).await;
}

/// A view made under the default path keeps no recorded path, and a called function's body
/// resolves through the path the function was made under, not in a schema the writer's `"$user"`
/// or its own path puts first.
#[tokio::test]
async fn a_view_made_under_the_default_path_resolves_bodies_in_the_default_schema() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE SCHEMA alice",
        "GRANT USAGE, CREATE ON SCHEMA alice TO alice",
        "CREATE FUNCTION public.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT v + 1'",
        "CREATE FUNCTION public.calc(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT helper(v)'",
        "CREATE TABLE tb (id INT PRIMARY KEY, v INT)",
        "GRANT INSERT ON tb TO alice",
        "CREATE MATERIALIZED VIEW md WITH (incremental = true) AS SELECT id, calc(v) AS c FROM tb",
        // A view made under another path, which is recorded.
        "SET search_path = alice, public",
        "CREATE MATERIALIZED VIEW public.mo AS SELECT 1 AS x",
        "RESET search_path",
    ] {
        ok(&mut db.root, sql).await;
    }
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_matview_search_paths WHERE name = 'mo'"
        )
        .await,
        "1"
    );
    assert_eq!(
        one(
            &mut db.root,
            "SELECT count(*) FROM nusadb_matview_search_paths WHERE name = 'md'"
        )
        .await,
        "0"
    );
    let alice = &mut db.alice;
    ok(
        alice,
        "CREATE FUNCTION alice.helper(v INT) RETURNS INT LANGUAGE SQL AS 'SELECT 1000'",
    )
    .await;
    assert_eq!(one(alice, "SELECT calc(1)").await, "2");
    ok(alice, "INSERT INTO tb VALUES (1, 1)").await;
    ok(alice, "SET search_path = alice, public").await;
    ok(alice, "INSERT INTO tb VALUES (2, 2)").await;
    assert!(maintained(&mut db.root, "md").await);
    assert_eq!(
        list(&mut db.root, "SELECT c FROM md ORDER BY id").await,
        "2,3"
    );
}
