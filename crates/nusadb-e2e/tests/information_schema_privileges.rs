//! `information_schema.column_privileges` and `information_schema.schema_privileges` list the
//! grants a role may see: those to `PUBLIC`, to a role it acts as, or from one; a grant on a column
//! is never listed as a grant on its table.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test harness asserts via unwrap/panic over linear protocol scripts"
)]

mod wire_session;

use wire_session::{Conn, Db, ok, session};

/// The rows of `sql` as text, each row's cells joined with `|`.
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

const COLUMNS: &str = "SELECT grantor, grantee, table_schema, table_name, column_name, \
                       privilege_type, is_grantable FROM information_schema.column_privileges \
                       WHERE table_schema = 'app' ORDER BY 2, 5, 6";
const TABLES: &str = "SELECT grantee, privilege_type FROM information_schema.table_privileges \
                      WHERE table_schema = 'app' ORDER BY 1, 2";
const SCHEMAS: &str = "SELECT grantor, grantee, schema_name, privilege_type, is_grantable \
                       FROM information_schema.schema_privileges ORDER BY 3, 2, 4";

#[tokio::test]
async fn column_and_schema_grants_are_listed_to_the_roles_that_may_see_them() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE grp",
        "CREATE ROLE g LOGIN",
        "CREATE ROLE s LOGIN",
        "GRANT grp TO g",
        "CREATE SCHEMA app",
        "GRANT CREATE ON SCHEMA app TO owner",
        "GRANT USAGE ON SCHEMA app TO grp WITH GRANT OPTION",
        "CREATE TABLE app.cust (id INT, email TEXT, name TEXT)",
        "GRANT SELECT (email) ON app.cust TO g",
        "GRANT UPDATE (name, email) ON app.cust TO grp",
        "GRANT SELECT ON app.cust TO owner WITH GRANT OPTION",
        "GRANT INSERT ON app.cust TO PUBLIC",
    ] {
        ok(&mut db.root, sql).await;
    }
    let public = [
        "nusadb-root|public|app|cust|email|INSERT|NO",
        "nusadb-root|public|app|cust|id|INSERT|NO",
        "nusadb-root|public|app|cust|name|INSERT|NO",
    ];
    let g = [
        "nusadb-root|g|app|cust|email|SELECT|NO",
        "nusadb-root|grp|app|cust|email|UPDATE|NO",
        "nusadb-root|grp|app|cust|name|UPDATE|NO",
    ];
    let owner = [
        "nusadb-root|owner|app|cust|email|SELECT|YES",
        "nusadb-root|owner|app|cust|id|SELECT|YES",
        "nusadb-root|owner|app|cust|name|SELECT|YES",
    ];
    let all: Vec<&str> = public.iter().chain(&g).chain(&owner).copied().collect();
    let mut all_sorted = all.clone();
    all_sorted.sort_by_key(|r| {
        let c: Vec<&str> = r.split('|').collect();
        (c[1].to_owned(), c[4].to_owned(), c[5].to_owned())
    });
    assert_eq!(lines(&mut db.root, COLUMNS).await, all_sorted);
    let mut g_conn = session(&db, "g").await;
    assert_eq!(
        lines(&mut g_conn, COLUMNS).await,
        g.iter().chain(&public).copied().collect::<Vec<_>>()
    );
    let owner_rows: Vec<&str> = owner.iter().chain(&public).copied().collect();
    assert_eq!(lines(&mut db.owner, COLUMNS).await, owner_rows);
    let mut s = session(&db, "s").await;
    assert_eq!(lines(&mut s, COLUMNS).await, public);
    // The column grants are not table grants.
    assert_eq!(
        lines(&mut db.root, TABLES).await,
        ["owner|SELECT", "public|INSERT"]
    );
    // Schema grants, with the built-in CREATE on `public` until it is revoked.
    let schemas = [
        "nusadb-root|grp|app|USAGE|YES",
        "nusadb-root|owner|app|CREATE|NO",
        "nusadb-root|public|public|CREATE|NO",
    ];
    assert_eq!(lines(&mut db.root, SCHEMAS).await, schemas);
    assert_eq!(
        lines(&mut g_conn, SCHEMAS).await,
        [
            "nusadb-root|grp|app|USAGE|YES",
            "nusadb-root|public|public|CREATE|NO"
        ]
    );
    assert_eq!(
        lines(&mut s, SCHEMAS).await,
        ["nusadb-root|public|public|CREATE|NO"]
    );
    ok(&mut db.root, "REVOKE CREATE ON SCHEMA public FROM PUBLIC").await;
    assert!(lines(&mut s, SCHEMAS).await.is_empty());
    // A grant the session's role made is listed to it too.
    ok(&mut db.owner, "GRANT SELECT ON app.cust TO s").await;
    assert!(
        lines(&mut db.owner, COLUMNS)
            .await
            .contains(&"owner|s|app|cust|id|SELECT|NO".to_owned())
    );
}
