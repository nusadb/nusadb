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

/// The rows `column_privileges` lists for an owner `role` on the `columns` of `app.<table>`.
fn owner_column_rows(role: &str, table: &str, columns: &[&str]) -> Vec<String> {
    let mut rows = Vec::new();
    for column in columns {
        for privilege in ["INSERT", "REFERENCES", "SELECT", "UPDATE"] {
            rows.push(format!(
                "{role}|{role}|app|{table}|{column}|{privilege}|YES"
            ));
        }
    }
    rows
}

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
    // The superuser that made the table owns it, and holds every column privilege without a grant.
    let root_owns = owner_column_rows("nusadb-root", "cust", &["email", "id", "name"]);
    let all: Vec<&str> = public
        .iter()
        .chain(&g)
        .chain(&owner)
        .copied()
        .chain(root_owns.iter().map(String::as_str))
        .collect();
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
        [
            "nusadb-root|DELETE",
            "nusadb-root|INSERT",
            "nusadb-root|REFERENCES",
            "nusadb-root|SELECT",
            "nusadb-root|TRIGGER",
            "nusadb-root|TRUNCATE",
            "nusadb-root|UPDATE",
            "owner|SELECT",
            "public|INSERT"
        ]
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

const OWNED: &str = "SELECT grantor, grantee, table_schema, table_name, privilege_type, \
                     is_grantable FROM information_schema.table_privileges \
                     WHERE table_schema = 'own' ORDER BY 4, 2, 5";

/// The rows `table_privileges` lists for an owner `role` on `table` in schema `own`.
fn owner_rows(role: &str, table: &str) -> Vec<String> {
    [
        "DELETE",
        "INSERT",
        "REFERENCES",
        "SELECT",
        "TRIGGER",
        "TRUNCATE",
        "UPDATE",
    ]
    .iter()
    .map(|p| format!("{role}|{role}|own|{table}|{p}|YES"))
    .collect()
}

#[tokio::test]
async fn an_owners_privileges_are_listed_to_whoever_holds_them() {
    let mut db = Db::new().await;
    for sql in [
        "CREATE ROLE mem LOGIN",
        "CREATE ROLE noinh LOGIN NOINHERIT",
        "GRANT owner TO mem",
        "GRANT owner TO noinh",
        "CREATE SCHEMA own",
        "GRANT CREATE, USAGE ON SCHEMA own TO owner",
        "GRANT CREATE ON SCHEMA public TO owner",
        "GRANT USAGE ON SCHEMA own TO PUBLIC",
    ] {
        ok(&mut db.root, sql).await;
    }
    for sql in [
        "CREATE TABLE own.t (a INT, b TEXT)",
        "CREATE VIEW own.v AS SELECT a FROM own.t",
        // A materialized view is not listed (as in the reference).
        "CREATE MATERIALIZED VIEW mv AS SELECT a FROM own.t",
        "GRANT SELECT ON own.t TO alice",
        // A grant to itself, with and without the option, adds nothing to what it owns.
        "GRANT SELECT ON own.t TO owner",
        "GRANT INSERT ON own.v TO owner WITH GRANT OPTION",
    ] {
        ok(&mut db.owner, sql).await;
    }
    let mut owned: Vec<String> = owner_rows("owner", "t");
    owned.insert(0, "owner|alice|own|t|SELECT|NO".to_owned());
    owned.extend(owner_rows("owner", "v"));
    // The owner, a member that inherits it and a superuser read them.
    assert_eq!(lines(&mut db.owner, OWNED).await, owned);
    let mut mem = session(&db, "mem").await;
    assert_eq!(lines(&mut mem, OWNED).await, owned);
    assert_eq!(lines(&mut db.root, OWNED).await, owned);
    // A role that holds a grant sees only that grant; one that holds the owner without inheriting
    // it sees nothing, as it holds none of these privileges until it switches to the owner.
    assert_eq!(
        lines(&mut db.alice, OWNED).await,
        ["owner|alice|own|t|SELECT|NO"]
    );
    let mut noinh = session(&db, "noinh").await;
    assert!(lines(&mut noinh, OWNED).await.is_empty());
    for sql in ["SELECT * FROM own.t", "INSERT INTO own.t VALUES (1, 'x')"] {
        assert_eq!(
            wire_session::run(&mut noinh, sql).await.unwrap_err(),
            wire_session::DENIED
        );
    }
    ok(&mut noinh, "SET ROLE owner").await;
    assert_eq!(lines(&mut noinh, OWNED).await, owned);
    ok(&mut noinh, "INSERT INTO own.t VALUES (1, 'x')").await;
    // Each listed privilege is one the owner is allowed.
    for sql in [
        "SELECT * FROM own.t",
        "UPDATE own.t SET b = 'y'",
        "DELETE FROM own.t",
        "TRUNCATE own.t",
        "SELECT * FROM own.v",
    ] {
        ok(&mut db.owner, sql).await;
    }
    // Each column of a table and view, four privileges each.
    let columns = "SELECT count(*) FROM information_schema.column_privileges \
                   WHERE table_schema = 'own' AND grantee = 'owner' AND is_grantable = 'YES'";
    assert_eq!(lines(&mut db.owner, columns).await, ["12"]);
    let matview = "SELECT count(*) FROM information_schema.table_privileges \
                   WHERE table_name = 'mv'";
    assert_eq!(lines(&mut db.owner, matview).await, ["0"]);
    // A new owner takes the rows over.
    ok(&mut db.root, "ALTER TABLE own.t OWNER TO alice").await;
    let now: Vec<String> = lines(&mut db.alice, OWNED)
        .await
        .into_iter()
        .filter(|row| row.starts_with("alice|alice|own|t|"))
        .collect();
    assert_eq!(now, owner_rows("alice", "t"));
    assert!(
        !lines(&mut db.owner, OWNED)
            .await
            .iter()
            .any(|row| row.starts_with("owner|owner|own|t|"))
    );
}
