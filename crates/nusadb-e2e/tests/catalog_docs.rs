//! The SQL reference lists the `nusadb_*` catalogs a role reads as they are: each catalog checked
//! here is named with its columns, in order, as a database holding rows in it has them.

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
    let reference = reference.split_whitespace().collect::<Vec<_>>().join(" ");
    for catalog in [
        "nusadb_rls",
        "nusadb_role_members",
        "nusadb_roles",
        "nusadb_dependencies",
    ] {
        let table = db.engine.lookup_table(catalog).unwrap().unwrap();
        let columns: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
        let listed = format!("`{catalog} ({})`", columns.join(", "));
        assert!(
            reference.contains(&listed),
            "the SQL reference does not list {listed}"
        );
    }
}
