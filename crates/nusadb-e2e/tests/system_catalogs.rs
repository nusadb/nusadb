//! The `nusadb_*` system catalogs, over the wire: each exists in a fresh database and answers no
//! rows until something is stored in it, its flags are `BOOLEAN` and its counts integers whatever
//! shape an earlier release stored them in, `nusadb_roles` lists the built-in superuser, and only a
//! superuser may read one.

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
use wire_session::{Db, ROOT, ok, one, open, refused};

/// Every system catalog a query may read.
const CATALOGS: [&str; 19] = [
    "nusadb_roles",
    "nusadb_role_members",
    "nusadb_privileges",
    "nusadb_column_privileges",
    "nusadb_owners",
    "nusadb_triggers",
    "nusadb_policies",
    "nusadb_rls",
    "nusadb_functions",
    "nusadb_procedures",
    "nusadb_matviews",
    "nusadb_partitions",
    "nusadb_inheritance",
    "nusadb_dependencies",
    "nusadb_sequences",
    "nusadb_temp_sequences",
    "nusadb_indexes",
    "nusadb_table_stats",
    "nusadb_table_partitions",
];

/// The rows of `sql` as text, each row's cells joined with `|` (`NULL` as `-`).
async fn lines(conn: &mut wire_session::Conn, sql: &str) -> Vec<String> {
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

#[tokio::test]
async fn every_catalog_exists_in_a_fresh_database_and_a_misspelled_one_does_not() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, ROOT).await;
    for catalog in CATALOGS {
        let want = if catalog == "nusadb_roles" { "1" } else { "0" };
        assert_eq!(
            one(&mut root, &format!("SELECT count(*) FROM {catalog}")).await,
            want,
            "{catalog}"
        );
        assert_eq!(
            one(&mut root, &format!("SELECT count(*) FROM public.{catalog}")).await,
            want,
            "{catalog}"
        );
    }
    for misspelled in ["nusadb_matvewz", "nusadb_role", "nusadb_function"] {
        refused(&mut root, &format!("SELECT * FROM {misspelled}"), "42P01").await;
    }
    // Only the default schema holds the catalogs.
    ok(&mut root, "CREATE SCHEMA s").await;
    refused(&mut root, "SELECT * FROM s.nusadb_roles", "42P01").await;
}

#[tokio::test]
async fn the_builtin_superuser_is_a_role_and_flags_are_booleans() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE ROLE r2 SUPERUSER NOLOGIN NOINHERIT",
        "GRANT r2 TO alice WITH ADMIN OPTION",
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT)",
        "GRANT SELECT ON t TO alice WITH GRANT OPTION",
        "GRANT UPDATE (v) ON t TO owner",
        "CREATE SEQUENCE sq START 5 INCREMENT 2 CYCLE",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t AS RESTRICTIVE USING (id > 0)",
        "CREATE TABLE parent (a INT)",
        "CREATE TABLE child (b INT) INHERITS (parent)",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(
        lines(root, "SELECT * FROM nusadb_roles ORDER BY name").await,
        [
            "alice|false|true|false|false|true|false",
            "nusadb-root|true|true|true|true|true|true",
            "owner|false|true|false|false|true|false",
            "r2|true|false|false|false|false|false",
        ]
    );
    // The flags compare as booleans.
    assert_eq!(
        lines(
            root,
            "SELECT name FROM nusadb_roles WHERE superuser AND NOT builtin ORDER BY name"
        )
        .await,
        ["r2"]
    );
    assert_eq!(
        lines(root, "SELECT role, member, admin FROM nusadb_role_members").await,
        ["r2|alice|true"]
    );
    assert_eq!(
        lines(
            root,
            "SELECT grantee, privilege, grantable FROM nusadb_privileges WHERE object = 'public.t'"
        )
        .await,
        ["alice|SELECT|true"]
    );
    assert_eq!(
        lines(
            root,
            "SELECT grantee, \"column\", grantable FROM nusadb_column_privileges"
        )
        .await,
        ["owner|v|false"]
    );
    assert_eq!(
        lines(root, "SELECT name, permissive FROM nusadb_policies").await,
        ["p|false"]
    );
    assert_eq!(
        lines(
            root,
            "SELECT start + increment, min_value, cycle FROM nusadb_sequences WHERE name = 'sq'"
        )
        .await,
        ["7|1|true"]
    );
    assert_eq!(
        lines(
            root,
            "SELECT child, parent, seq + 1 FROM nusadb_inheritance"
        )
        .await,
        ["child|parent|1"]
    );
}

#[tokio::test]
async fn routines_list_their_parameter_count_modes_and_types() {
    let mut db = Db::new().await;
    let root = &mut db.root;
    for sql in [
        "CREATE SCHEMA app",
        "CREATE FUNCTION app.f(a INT, b NUMERIC(10, 2)) RETURNS INT LANGUAGE SQL AS 'SELECT a'",
        "CREATE FUNCTION g() RETURNS TEXT LANGUAGE SQL AS 'SELECT ''x'''",
        "CREATE PROCEDURE p(IN a INT, INOUT b TEXT, OUT c NUMERIC) LANGUAGE SQL AS 'SELECT b, 1'",
    ] {
        ok(root, sql).await;
    }
    assert_eq!(
        lines(
            root,
            "SELECT schema, name, param_count + 0, param_names, param_types FROM nusadb_functions \
             ORDER BY name"
        )
        .await,
        ["app|f|2|a,b|{INT,\"NUMERIC(10,2)\"}", "public|g|0||{}"]
    );
    assert_eq!(
        lines(
            root,
            "SELECT name, param_count, param_modes, param_types FROM nusadb_procedures"
        )
        .await,
        ["p|2|{IN,INOUT,OUT}|{INT,TEXT,NUMERIC}"]
    );
}

/// A catalog an earlier release made keeps its shape: rows with fewer columns read with the
/// columns they hold, the rest showing the default schema or `NULL`.
#[tokio::test]
async fn a_catalog_of_an_earlier_shape_reads_with_defaults() {
    let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
    let mut root = open(&engine, ROOT).await;
    for sql in [
        "CREATE TABLE nusadb_functions (name TEXT NOT NULL, param_count TEXT NOT NULL, \
         param_names TEXT NOT NULL, body TEXT NOT NULL, language TEXT NOT NULL, \
         return_type TEXT NOT NULL)",
        "INSERT INTO nusadb_functions VALUES ('old', '1', 'x', 'SELECT x', 'sql', 'INT')",
        "CREATE TABLE nusadb_roles (name TEXT NOT NULL, superuser TEXT NOT NULL, \
         login TEXT NOT NULL)",
        "INSERT INTO nusadb_roles VALUES ('legacy', 'f', 't')",
        "CREATE TABLE nusadb_rls (\"table\" TEXT NOT NULL)",
        "INSERT INTO nusadb_rls VALUES ('t')",
    ] {
        ok(&mut root, sql).await;
    }
    assert_eq!(
        lines(&mut root, "SELECT * FROM nusadb_functions").await,
        // A function stored without attributes runs as VOLATILE and not strict.
        ["old|1|x|SELECT x|sql|INT|public|-|volatile|false"]
    );
    // A function this release adds to that table lists the types of its parameters.
    ok(
        &mut root,
        "CREATE FUNCTION fresh(q NUMERIC(6,1), r VARCHAR(4)) RETURNS INT LANGUAGE SQL \
         AS 'SELECT 1'",
    )
    .await;
    assert_eq!(
        lines(
            &mut root,
            "SELECT name, param_types FROM nusadb_functions ORDER BY name"
        )
        .await,
        ["fresh|{\"NUMERIC(6,1)\",VARCHAR(4)}", "old|-"]
    );
    assert_eq!(
        lines(
            &mut root,
            "SELECT * FROM nusadb_roles WHERE name = 'legacy'"
        )
        .await,
        ["legacy|false|true|-|-|-|false"]
    );
    assert_eq!(lines(&mut root, "SELECT * FROM nusadb_rls").await, ["t|-"]);
    // A superuser still writes the stored table.
    ok(&mut root, "DELETE FROM nusadb_rls").await;
    assert_eq!(one(&mut root, "SELECT count(*) FROM nusadb_rls").await, "0");
}

#[tokio::test]
async fn only_a_superuser_reads_a_catalog() {
    let mut db = Db::new().await;
    for catalog in CATALOGS {
        for sql in [
            format!("SELECT * FROM {catalog}"),
            format!("SELECT 1 FROM (VALUES (1)) v(x) JOIN {catalog} ON true"),
            format!("SELECT * FROM (SELECT * FROM public.{catalog}) q"),
        ] {
            refused(&mut db.alice, &sql, "42501").await;
        }
    }
}
