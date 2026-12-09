//! The SQL reference lists the `nusadb_*` catalogs a role reads as they are: each catalog checked
//! here is named with its columns, in order, as a database holding rows in it has them, followed
//! by any column its view adds.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Db, ok};

#[tokio::test]
async fn the_reference_lists_the_catalogs_with_their_columns() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    // Rows in each catalog, so each exists.
    ok(root, "CREATE TABLE t (a INT)").await;
    ok(root, "ALTER TABLE t ENABLE ROW LEVEL SECURITY").await;
    ok(root, "CREATE ROLE g").await;
    ok(root, "GRANT g TO alice").await;
    ok(
        root,
        "CREATE FUNCTION f(a INT) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
    )
    .await;
    ok(root, "CREATE VIEW v AS SELECT f(1) AS x").await;
    let reference = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/sql-reference.md"
    ))
    .unwrap();
    for catalog in [
        "nusadb_rls",
        "nusadb_role_members",
        "nusadb_roles",
        "nusadb_dependencies",
    ] {
        let table = db.engine.lookup_table(catalog).unwrap().unwrap();
        let stored: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
        // The catalog's row of the reference's table of catalogs names its columns in order: the
        // stored table's, then any the view adds.
        let row = reference
            .lines()
            .find(|line| line.starts_with(&format!("| `{catalog}` |")))
            .unwrap_or_else(|| panic!("the SQL reference has no row for `{catalog}`"));
        let listed: Vec<&str> = row
            .split('|')
            .nth(2)
            .unwrap()
            .split('`')
            .skip(1)
            .step_by(2)
            .collect();
        assert!(
            listed.starts_with(&stored),
            "the SQL reference lists `{catalog}` as {listed:?}, the catalog has {stored:?}"
        );
    }
}
