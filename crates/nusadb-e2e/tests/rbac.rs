//! End-to-end tests for access control: roles, privileges, ownership, and the statements that
//! manage them.
//!
//! These drive the real enforcement path. The catalog below answers privilege questions from the
//! actual role and privilege catalogs, exactly as the wire server's adapter does: a permissive
//! stand-in would make every assertion here vacuous.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests live outside #[cfg(test)], so the test-only lint relaxations in \
              clippy.toml do not reach them"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::ast::{ObjectKind, Privilege, Value};
use nusadb_sql::{Catalog, ExecutionResult, Session, analyze, parse, plan};

/// A catalog that resolves privileges against the real catalogs, one snapshot per question — the
/// same shape as the per-statement catalog the server builds for a connection.
struct RbacCatalog<'a> {
    engine: &'a BtreeEngine,
    user: &'a str,
}

impl RbacCatalog<'_> {
    /// Run `f` against a fresh read snapshot, rolling it back afterwards.
    fn with_txn<T>(
        &self,
        f: impl FnOnce(nusadb_core::TxnId) -> Result<T, nusadb_sql::Error>,
    ) -> Result<T, nusadb_sql::Error> {
        let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
        let out = f(txn);
        let _ = self.engine.rollback(txn);
        out
    }
}

impl Catalog for RbacCatalog<'_> {
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.engine.lookup_table(name).map_err(Into::into)
    }

    fn lookup_table_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.engine
            .lookup_table_in(schema, name)
            .map_err(Into::into)
    }

    fn list_indexes_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Vec<nusadb_sql::IndexInfo>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::catalog_list_indexes_in(self.engine, txn, schema, name))
    }

    fn view_definer(&self, _key: &str) -> Result<Option<String>, nusadb_sql::Error> {
        Ok(None)
    }
    fn is_superuser(&self) -> bool {
        self.with_txn(|txn| nusadb_sql::rbac::principal(self.engine, txn, self.user))
            .is_ok_and(|p| p.superuser)
    }

    fn current_user(&self) -> String {
        self.user.to_owned()
    }

    fn policy_roles(&self) -> Result<Vec<String>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::rbac::effective_roles(self.engine, txn, self.user))
            .map(|roles| roles.into_iter().collect())
    }

    fn has_privilege(
        &self,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| {
            nusadb_sql::rbac::has_privilege(self.engine, txn, self.user, kind, object, privilege)
        })
    }

    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| {
            nusadb_sql::rbac::has_column_privilege(
                self.engine,
                txn,
                self.user,
                object,
                column,
                privilege,
            )
        })
    }

    fn has_any_column_privilege(
        &self,
        object: &str,
        privilege: Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| {
            nusadb_sql::rbac::has_any_column_privilege(
                self.engine,
                txn,
                self.user,
                object,
                privilege,
            )
        })
    }

    fn may_grant_object(
        &self,
        kind: ObjectKind,
        object: &str,
        privilege: Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| {
            nusadb_sql::rbac::may_grant(self.engine, txn, self.user, kind, object, privilege)
        })
    }

    fn may_create_role(&self) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::rbac::may_create_role(self.engine, txn, self.user))
    }

    fn may_create_database(&self) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::rbac::may_create_database(self.engine, txn, self.user))
    }

    fn may_administer_role(&self, role: &str) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| {
            nusadb_sql::rbac::may_administer_role(self.engine, txn, self.user, role)
        })
    }

    fn may_assume_role(&self, role: &str) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| {
            Ok(
                nusadb_sql::rbac::principal(self.engine, txn, self.user)?.superuser
                    || nusadb_sql::rbac::effective_roles(self.engine, txn, self.user)?
                        .contains(role),
            )
        })
    }

    fn role_exists(&self, name: &str) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| {
            Ok(name == nusadb_sql::BOOTSTRAP_SUPERUSER
                || nusadb_sql::rbac::lookup_role(self.engine, txn, name)?.is_some())
        })
    }

    fn owns_object(&self, kind: ObjectKind, object: &str) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| {
            nusadb_sql::rbac::owns_object(self.engine, txn, self.user, kind, object)
        })
    }
    fn object_owner(
        &self,
        _kind: nusadb_sql::ast::ObjectKind,
        _schema: &str,
        _name: &str,
    ) -> Result<String, nusadb_sql::Error> {
        Ok("nusadb-root".to_owned())
    }
    fn role_is_superuser(&self, _role: &str) -> Result<bool, nusadb_sql::Error> {
        Ok(true)
    }

    fn lookup_view(&self, name: &str) -> Result<Option<String>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::lookup_view_definition(self.engine, txn, name))
    }

    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::lookup_view_columns(self.engine, txn, name))
    }

    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::rls_table_enabled(self.engine, txn, schema, name))
    }

    fn lookup_policies(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Vec<nusadb_sql::PolicyDef>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::lookup_policies_for(self.engine, txn, schema, name))
    }
    fn catalog_for_stored_sql(&self) -> &dyn nusadb_sql::Catalog {
        self
    }
}

/// The bootstrap superuser, used for every setup statement.
const ROOT: &str = "nusadb-root";

/// Run `sql` as `user`, returning the result or the error text.
fn as_role(engine: &BtreeEngine, user: &str, sql: &str) -> Result<ExecutionResult, String> {
    let stmt = parse(sql).map_err(|e| e.to_string())?;
    let logical = analyze(stmt, &RbacCatalog { engine, user }).map_err(|e| e.to_string())?;
    let mut session = Session::new(engine);
    session.set_current_user(user);
    session.execute(plan(logical)).map_err(|e| e.to_string())
}

/// Run `sql` as `user` and expect success.
fn ok_as(engine: &BtreeEngine, user: &str, sql: &str) -> ExecutionResult {
    as_role(engine, user, sql).unwrap_or_else(|e| panic!("`{sql}` as {user} should succeed: {e}"))
}

/// Run a setup statement as the superuser.
fn root(engine: &BtreeEngine, sql: &str) -> ExecutionResult {
    ok_as(engine, ROOT, sql)
}

/// Run `sql` as `user` and expect a permission denial.
fn denied_as(engine: &BtreeEngine, user: &str, sql: &str) {
    match as_role(engine, user, sql) {
        Err(msg) => assert!(
            msg.contains("permission denied"),
            "`{sql}` as {user} should be denied, got: {msg}"
        ),
        Ok(other) => panic!("`{sql}` as {user} should have been denied, got {other:?}"),
    }
}

/// The rows of a `SELECT` result.
fn rows(result: ExecutionResult) -> Vec<Vec<Value>> {
    match result {
        ExecutionResult::Rows { rows, .. } => rows,
        other => panic!("expected SELECT rows, got {other:?}"),
    }
}

/// An engine with one superuser-owned table and a bare `app` role that holds nothing.
fn fixture() -> BtreeEngine {
    let engine = BtreeEngine::new();
    root(&engine, "CREATE TABLE orders (id INT, total INT)");
    root(&engine, "INSERT INTO orders VALUES (1, 100), (2, 200)");
    root(&engine, "CREATE ROLE app LOGIN");
    engine
}

#[test]
fn denies_until_granted_and_denies_again_after_revoke() {
    let engine = fixture();

    // Without this check a connected role would reach everything.
    denied_as(&engine, "app", "SELECT id FROM orders");
    denied_as(&engine, "app", "INSERT INTO orders VALUES (3, 300)");

    root(&engine, "GRANT SELECT ON orders TO app");
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders ORDER BY id")),
        vec![vec![Value::Int(1)], vec![Value::Int(2)]]
    );
    // One privilege must not imply the others.
    denied_as(&engine, "app", "INSERT INTO orders VALUES (3, 300)");

    root(&engine, "REVOKE SELECT ON orders FROM app");
    denied_as(&engine, "app", "SELECT id FROM orders");
}

#[test]
fn grant_all_covers_every_table_privilege() {
    let engine = fixture();
    root(&engine, "GRANT ALL PRIVILEGES ON orders TO app");
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders")).len(),
        2
    );
    ok_as(&engine, "app", "INSERT INTO orders VALUES (3, 300)");
    ok_as(&engine, "app", "DELETE FROM orders WHERE id = 3");
}

#[test]
fn privileges_flow_through_role_membership() {
    let engine = fixture();
    root(&engine, "CREATE ROLE reader");
    root(&engine, "GRANT SELECT ON orders TO reader");

    denied_as(&engine, "app", "SELECT id FROM orders");
    root(&engine, "GRANT reader TO app");
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders")).len(),
        2
    );

    root(&engine, "REVOKE reader FROM app");
    denied_as(&engine, "app", "SELECT id FROM orders");
}

#[test]
fn public_grant_reaches_every_role() {
    let engine = fixture();
    root(&engine, "CREATE ROLE other LOGIN");
    root(&engine, "GRANT SELECT ON orders TO PUBLIC");
    // Including a role never named in the grant.
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders")).len(),
        2
    );
    assert_eq!(
        rows(ok_as(&engine, "other", "SELECT id FROM orders")).len(),
        2
    );
    root(&engine, "REVOKE SELECT ON orders FROM PUBLIC");
    denied_as(&engine, "app", "SELECT id FROM orders");
}

#[test]
fn holding_a_privilege_does_not_confer_the_right_to_grant_it() {
    let engine = fixture();
    root(&engine, "CREATE ROLE third LOGIN");
    root(&engine, "GRANT SELECT ON orders TO app");

    denied_as(&engine, "app", "GRANT SELECT ON orders TO third");
    denied_as(&engine, "third", "SELECT id FROM orders");

    root(&engine, "GRANT SELECT ON orders TO app WITH GRANT OPTION");
    ok_as(&engine, "app", "GRANT SELECT ON orders TO third");
    assert_eq!(
        rows(ok_as(&engine, "third", "SELECT id FROM orders")).len(),
        2
    );
}

#[test]
fn revoke_restrict_refuses_dependents_and_cascade_unwinds_them() {
    let engine = fixture();
    root(&engine, "CREATE ROLE third LOGIN");
    root(&engine, "GRANT SELECT ON orders TO app WITH GRANT OPTION");
    ok_as(&engine, "app", "GRANT SELECT ON orders TO third");

    let err = as_role(&engine, ROOT, "REVOKE SELECT ON orders FROM app")
        .expect_err("RESTRICT must refuse while a dependent grant exists");
    assert!(
        err.contains("CASCADE"),
        "message should name the way out: {err}"
    );
    assert_eq!(
        rows(ok_as(&engine, "third", "SELECT id FROM orders")).len(),
        2,
        "a refused revoke must not have partially applied"
    );

    root(&engine, "REVOKE SELECT ON orders FROM app CASCADE");
    denied_as(&engine, "app", "SELECT id FROM orders");
    denied_as(&engine, "third", "SELECT id FROM orders");
}

#[test]
fn filtered_writes_need_select_on_top_of_the_write_privilege() {
    let engine = fixture();
    root(&engine, "GRANT UPDATE, DELETE ON orders TO app");

    // A filtered write reads rows to decide what to change.
    denied_as(&engine, "app", "UPDATE orders SET total = 1 WHERE id = 1");
    denied_as(&engine, "app", "DELETE FROM orders WHERE id = 1");
    // An unconditional one reads nothing.
    ok_as(&engine, "app", "UPDATE orders SET total = 1");

    root(&engine, "GRANT SELECT ON orders TO app");
    ok_as(&engine, "app", "UPDATE orders SET total = 2 WHERE id = 1");
}

#[test]
fn truncate_is_not_implied_by_delete() {
    let engine = fixture();
    root(&engine, "GRANT DELETE, SELECT ON orders TO app");
    denied_as(&engine, "app", "TRUNCATE orders");
    root(&engine, "GRANT TRUNCATE ON orders TO app");
    ok_as(&engine, "app", "TRUNCATE orders");
}

#[test]
fn a_join_needs_select_on_every_table_it_reads() {
    let engine = fixture();
    root(&engine, "CREATE TABLE secret (id INT, code INT)");
    root(&engine, "INSERT INTO secret VALUES (1, 42)");
    root(&engine, "GRANT SELECT ON orders TO app");

    // Joining must not become a way to read a table the session may not read directly.
    denied_as(
        &engine,
        "app",
        "SELECT o.id FROM orders o JOIN secret s ON o.id = s.id",
    );
    root(&engine, "GRANT SELECT ON secret TO app");
    assert_eq!(
        rows(ok_as(
            &engine,
            "app",
            "SELECT o.id FROM orders o JOIN secret s ON o.id = s.id"
        ))
        .len(),
        1
    );
}

#[test]
fn a_creator_owns_its_table_and_needs_no_self_grant() {
    let engine = BtreeEngine::new();
    root(&engine, "CREATE ROLE app LOGIN");
    ok_as(&engine, "app", "CREATE TABLE mine (id INT)");
    ok_as(&engine, "app", "INSERT INTO mine VALUES (1)");
    assert_eq!(rows(ok_as(&engine, "app", "SELECT id FROM mine")).len(), 1);
}

#[test]
fn dropping_a_table_takes_its_grants_with_it() {
    let engine = fixture();
    root(&engine, "GRANT SELECT ON orders TO app");
    root(&engine, "DROP TABLE orders");
    root(&engine, "CREATE TABLE orders (id INT, total INT)");
    // The recreated table is a different object; the old grant must not carry over.
    denied_as(&engine, "app", "SELECT id FROM orders");
}

#[test]
fn dropping_and_altering_need_ownership_which_no_grant_confers() {
    let engine = fixture();
    // Every table privilege there is, still not enough: DROP and ALTER are the owner's rights.
    root(
        &engine,
        "GRANT ALL PRIVILEGES ON orders TO app WITH GRANT OPTION",
    );
    denied_as(&engine, "app", "DROP TABLE orders");
    denied_as(&engine, "app", "ALTER TABLE orders ADD COLUMN note TEXT");

    // On a table it owns, both work without any grant at all.
    ok_as(&engine, "app", "CREATE TABLE mine (id INT)");
    ok_as(&engine, "app", "ALTER TABLE mine ADD COLUMN note TEXT");
    ok_as(&engine, "app", "DROP TABLE mine");
}

#[test]
fn ownership_reaches_through_role_membership() {
    let engine = BtreeEngine::new();
    root(&engine, "CREATE ROLE team");
    root(&engine, "CREATE ROLE app LOGIN");
    root(&engine, "GRANT team TO app");
    ok_as(&engine, "team", "CREATE TABLE shared (id INT)");
    // `app` inherits `team`, so it inherits what `team` owns.
    ok_as(&engine, "app", "ALTER TABLE shared ADD COLUMN note TEXT");
    ok_as(&engine, "app", "DROP TABLE shared");
}

#[test]
fn a_view_is_not_a_way_around_the_check_on_its_base_table() {
    let engine = fixture();
    root(&engine, "CREATE VIEW order_ids AS SELECT id FROM orders");

    // This catalog answers no view as its owner, so a view reads as the querying role, and
    // reading through it needs the privilege on the table as well as SELECT on the view.
    denied_as(&engine, "app", "SELECT id FROM order_ids");
    root(&engine, "GRANT SELECT ON orders TO app");
    denied_as(&engine, "app", "SELECT id FROM order_ids");
    root(&engine, "GRANT SELECT ON order_ids TO app");
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM order_ids")).len(),
        2
    );
}

// === Regressions for privilege bypasses ===============

#[test]
fn a_nested_body_does_not_run_as_superuser() {
    let engine = fixture();
    // A catalog that answered a `DO` / `CALL` / trigger body as a superuser would let the body
    // write the role catalog, handing any authenticated role a superuser row. The body must be
    // analyzed as the same role that reached it.
    let err = as_role(
        &engine,
        "app",
        "DO $$ INSERT INTO nusadb_roles VALUES ('app','t','t','t','t','t') $$",
    )
    .expect_err("a nested body must not reach the role catalog");
    assert!(
        !err.is_empty(),
        "writing the role catalog from a nested body must be refused"
    );
    // The decisive check: `app` must still not be a superuser afterwards.
    denied_as(&engine, "app", "SELECT id FROM orders");
}

#[test]
fn merge_needs_privileges_on_its_target() {
    let engine = fixture();
    // MERGE reads the target through its ON condition and writes it through the WHEN arms, but had
    // no check at all on the target — only on the USING source.
    denied_as(
        &engine,
        "app",
        "MERGE INTO orders t USING (VALUES (1)) s(x) ON t.id = s.x \
         WHEN MATCHED THEN UPDATE SET total = 0",
    );
    denied_as(
        &engine,
        "app",
        "MERGE INTO orders t USING (VALUES (9)) s(x) ON t.id = s.x \
         WHEN NOT MATCHED THEN INSERT (id, total) VALUES (9, 9)",
    );

    // SELECT alone is not enough — the write side still needs its own privilege.
    root(&engine, "GRANT SELECT ON orders TO app");
    denied_as(
        &engine,
        "app",
        "MERGE INTO orders t USING (VALUES (1)) s(x) ON t.id = s.x \
         WHEN MATCHED THEN UPDATE SET total = 0",
    );

    root(&engine, "GRANT UPDATE ON orders TO app");
    ok_as(
        &engine,
        "app",
        "MERGE INTO orders t USING (VALUES (1)) s(x) ON t.id = s.x \
         WHEN MATCHED THEN UPDATE SET total = 0",
    );
}

#[test]
fn renaming_a_table_carries_its_ownership_and_grants() {
    let engine = BtreeEngine::new();
    root(&engine, "CREATE ROLE app LOGIN");
    root(&engine, "CREATE ROLE reader LOGIN");
    ok_as(&engine, "app", "CREATE TABLE t (id INT)");
    ok_as(&engine, "app", "GRANT SELECT ON t TO reader");

    ok_as(&engine, "app", "ALTER TABLE t RENAME TO t2");
    // The owner must not be locked out of its own table by renaming it, and the grant must follow.
    ok_as(&engine, "app", "INSERT INTO t2 VALUES (1)");
    assert_eq!(rows(ok_as(&engine, "reader", "SELECT id FROM t2")).len(), 1);

    // And the vacated name must not carry the old permissions to whatever takes it next.
    root(&engine, "CREATE TABLE t (id INT)");
    denied_as(&engine, "reader", "SELECT id FROM t");
}

#[test]
fn renaming_a_table_carries_its_column_grants_and_dropping_it_clears_them() {
    let engine = BtreeEngine::new();
    root(&engine, "CREATE ROLE app LOGIN");
    root(&engine, "CREATE ROLE reader LOGIN");
    ok_as(&engine, "app", "CREATE TABLE t (id INT, secret INT)");
    ok_as(&engine, "app", "INSERT INTO t VALUES (1, 42)");
    ok_as(&engine, "app", "GRANT SELECT (id) ON t TO reader");
    assert_eq!(rows(ok_as(&engine, "reader", "SELECT id FROM t")).len(), 1);
    denied_as(&engine, "reader", "SELECT secret FROM t");

    ok_as(&engine, "app", "ALTER TABLE t RENAME TO t2");
    // The column grant follows the table, and stays scoped to its column.
    assert_eq!(rows(ok_as(&engine, "reader", "SELECT id FROM t2")).len(), 1);
    denied_as(&engine, "reader", "SELECT secret FROM t2");
    // The vacated name carries nothing.
    root(&engine, "CREATE TABLE t (id INT, secret INT)");
    denied_as(&engine, "reader", "SELECT id FROM t");

    // Dropping a table clears its column grants too, so a successor of the same name inherits none.
    root(&engine, "DROP TABLE t");
    ok_as(&engine, "app", "GRANT SELECT (id) ON t2 TO reader");
    ok_as(&engine, "app", "DROP TABLE t2");
    ok_as(&engine, "app", "CREATE TABLE t2 (id INT, secret INT)");
    denied_as(&engine, "reader", "SELECT id FROM t2");
}

#[test]
fn a_cascade_revoke_terminates_on_a_grantor_cycle() {
    let engine = fixture();
    root(&engine, "CREATE ROLE a LOGIN");
    root(&engine, "CREATE ROLE b LOGIN");
    root(&engine, "GRANT SELECT ON orders TO a WITH GRANT OPTION");
    ok_as(
        &engine,
        "a",
        "GRANT SELECT ON orders TO b WITH GRANT OPTION",
    );
    // Re-granting to `a` re-parents `a`'s row to `b`, closing a grantor cycle a <-> b. The cascade
    // walked that loop forever and overflowed the stack — an abort, not a catchable error.
    ok_as(
        &engine,
        "b",
        "GRANT SELECT ON orders TO a WITH GRANT OPTION",
    );

    root(&engine, "REVOKE SELECT ON orders FROM a CASCADE");
    denied_as(&engine, "a", "SELECT id FROM orders");
    denied_as(&engine, "b", "SELECT id FROM orders");
}

#[test]
fn a_cached_plan_is_not_reused_across_a_role_switch() {
    let engine = fixture();
    root(&engine, "CREATE ROLE weak LOGIN");
    root(&engine, "GRANT SELECT ON orders TO app");
    root(&engine, "GRANT weak TO app");

    // Planning as `app` (which may read) must not leave a plan that `weak` (which may not) can be
    // served. Both directions are checked through the same statement text.
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders")).len(),
        2
    );
    denied_as(&engine, "weak", "SELECT id FROM orders");
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders")).len(),
        2
    );
}

#[test]
fn set_role_requires_membership() {
    let engine = fixture();
    root(&engine, "CREATE ROLE elevated");
    // Otherwise SET ROLE walks straight past every other check.
    denied_as(&engine, "app", "SET ROLE elevated");
    root(&engine, "GRANT elevated TO app");
    ok_as(&engine, "app", "SET ROLE elevated");
}

#[test]
fn membership_cycles_are_refused() {
    let engine = BtreeEngine::new();
    root(&engine, "CREATE ROLE a");
    root(&engine, "CREATE ROLE b");
    root(&engine, "CREATE ROLE c");

    // Self-membership.
    assert!(
        as_role(&engine, ROOT, "GRANT a TO a").is_err(),
        "a role may not be made a member of itself"
    );

    // The two-role loop, which the first version of the check walked past.
    root(&engine, "GRANT a TO b");
    let err =
        as_role(&engine, ROOT, "GRANT b TO a").expect_err("a membership cycle must be refused");
    assert!(err.contains("cycle"), "message should say why: {err}");

    // And a longer chain: a -> b -> c, so c must not flow back into a.
    root(&engine, "GRANT b TO c");
    assert!(
        as_role(&engine, ROOT, "GRANT c TO a").is_err(),
        "a three-role cycle must be refused too"
    );

    // A diamond is not a cycle: both b and c already inherit from a, and c inheriting from b as
    // well keeps the graph acyclic. Refusing this would be over-strict.
    root(&engine, "CREATE ROLE d");
    root(&engine, "GRANT a TO d");
    root(&engine, "GRANT d TO c");
}

#[test]
fn creating_roles_requires_authority_and_is_not_a_path_to_superuser() {
    let engine = fixture();
    denied_as(&engine, "app", "CREATE ROLE sneaky");

    root(&engine, "ALTER ROLE app CREATEROLE");
    ok_as(&engine, "app", "CREATE ROLE ordinary");
    // A CREATEROLE role that could mint a superuser would hold superuser authority by two steps.
    denied_as(&engine, "app", "CREATE ROLE godmode SUPERUSER");
}

#[test]
fn a_wildcard_grant_skips_the_access_control_catalogs() {
    let engine = fixture();
    root(
        &engine,
        "GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA public TO app",
    );
    // The wildcard reached the user's table...
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders")).len(),
        2
    );

    // ...but a grantee that could write the privilege catalog could rewrite its own permissions.
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .expect("begin");
    let grants = nusadb_sql::rbac::all_grants(&engine, txn).expect("read grants");
    let _ = engine.rollback(txn);
    assert!(
        !grants
            .iter()
            .any(|g| g.object.ends_with(nusadb_sql::rbac::PRIVILEGE_CATALOG)),
        "a wildcard grant must not cover the privilege catalog itself"
    );
}

#[test]
fn superuser_bypasses_every_check_directly_and_through_membership() {
    let engine = fixture();
    // The bootstrap user holds nothing explicitly and still reaches everything.
    assert_eq!(rows(ok_as(&engine, ROOT, "SELECT id FROM orders")).len(), 2);
    root(&engine, "CREATE ROLE admin SUPERUSER");
    root(&engine, "GRANT admin TO app");
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders")).len(),
        2
    );
}

#[test]
fn a_role_cannot_be_dropped_while_it_owns_objects() {
    let engine = BtreeEngine::new();
    root(&engine, "CREATE ROLE app LOGIN");
    ok_as(&engine, "app", "CREATE TABLE mine (id INT)");
    let err = as_role(&engine, ROOT, "DROP ROLE app")
        .expect_err("dropping an owner would orphan its tables");
    assert!(err.contains("still owns"), "message should say why: {err}");
    root(&engine, "DROP TABLE mine");
    root(&engine, "DROP ROLE app");
}

#[test]
fn public_is_reserved_and_password_is_refused_rather_than_ignored() {
    let engine = BtreeEngine::new();
    // A real role named `public` would make `GRANT ... TO public` ambiguous, in the direction of
    // more access.
    assert!(
        as_role(&engine, ROOT, "CREATE ROLE public").is_err(),
        "`public` must not be creatable as a real role"
    );
    // A password set here would never be checked at login.
    let err = as_role(&engine, ROOT, "CREATE ROLE app LOGIN PASSWORD 'x'")
        .expect_err("PASSWORD must be refused, not silently dropped");
    assert!(
        err.contains("auth-user"),
        "message should point at the real knob: {err}"
    );
}

#[test]
fn revoking_the_grant_option_keeps_the_privilege() {
    let engine = fixture();
    root(&engine, "GRANT SELECT ON orders TO app WITH GRANT OPTION");
    root(&engine, "REVOKE GRANT OPTION FOR SELECT ON orders FROM app");
    // The privilege itself survives; only the right to pass it on is gone.
    assert_eq!(
        rows(ok_as(&engine, "app", "SELECT id FROM orders")).len(),
        2
    );
    root(&engine, "CREATE ROLE third LOGIN");
    denied_as(&engine, "app", "GRANT SELECT ON orders TO third");
}

#[test]
fn table_privileges_view_lists_what_was_granted() {
    let engine = fixture();
    root(&engine, "GRANT SELECT ON orders TO app");
    let listed = rows(ok_as(
        &engine,
        ROOT,
        "SELECT grantee, table_name, privilege_type FROM information_schema.table_privileges",
    ));
    assert!(
        listed.iter().any(|r| {
            r == &[
                Value::Text("app".to_owned()),
                Value::Text("orders".to_owned()),
                Value::Text("SELECT".to_owned()),
            ]
        }),
        "the grant should be visible through information_schema: {listed:?}"
    );
}

// ---- Role-administration and metadata regressions ---------------------------------------
// Six ways the first RBAC cut let a non-superuser reach past its grants. Each test drives the
// real enforcement path and fails on the pre-fix code.

/// A `CREATEROLE` role cannot grant itself a SUPERUSER role and thereby become superuser.
/// Minting a superuser was already blocked; membership was the unguarded second door.
#[test]
fn createrole_cannot_escalate_via_membership_in_a_superuser_role() {
    let engine = fixture();
    root(&engine, "CREATE ROLE admin SUPERUSER");
    root(&engine, "ALTER ROLE app CREATEROLE");
    // The escalation attempt is refused...
    denied_as(&engine, "app", "GRANT admin TO app");
    // ...and app still cannot read a table it was never granted.
    denied_as(&engine, "app", "SELECT id FROM orders");
}

/// The bootstrap superuser's name is reserved, so no catalog role can be created under it to
/// inherit ownership of every unowned object.
#[test]
fn the_bootstrap_superuser_name_is_reserved() {
    let engine = fixture();
    root(&engine, "ALTER ROLE app CREATEROLE");
    let err = as_role(&engine, "app", "CREATE ROLE \"nusadb-root\"").unwrap_err();
    assert!(
        err.contains("reserved"),
        "creating a role named after the bootstrap superuser must be refused: {err}"
    );
}

/// `CREATE TABLE AS` records the creator as owner, so the creator can read its own table.
#[test]
fn create_table_as_is_owned_by_its_creator() {
    let engine = fixture();
    root(&engine, "GRANT SELECT ON orders TO app");
    root(&engine, "GRANT CREATE ON SCHEMA public TO app");
    ok_as(&engine, "app", "CREATE TABLE mine AS SELECT id FROM orders");
    // Owned by app: app reads it without any further grant.
    let got = rows(ok_as(&engine, "app", "SELECT id FROM mine"));
    assert_eq!(got.len(), 2);
}

/// `DROP SCHEMA` is owner-or-superuser only: a role cannot drop another's schema.
#[test]
fn drop_schema_requires_ownership() {
    let engine = fixture();
    root(&engine, "CREATE SCHEMA victim");
    root(&engine, "CREATE TABLE victim.secrets (id INT)");
    denied_as(&engine, "app", "DROP SCHEMA victim CASCADE");
    // The schema survived the denied attempt: the owner can still drop it (a no-op the second
    // time would error with "schema not found").
    ok_as(&engine, ROOT, "DROP SCHEMA victim CASCADE");
}

/// A schema's own creator (not only a superuser) may drop it, because CREATE SCHEMA now
/// records ownership.
#[test]
fn a_schema_can_be_dropped_by_its_creator() {
    let engine = fixture();
    root(&engine, "GRANT CREATE ON SCHEMA public TO app"); // not required, but mirrors real use
    root(&engine, "ALTER ROLE app CREATEDB");
    // app creates and then drops its own schema.
    ok_as(&engine, "app", "CREATE SCHEMA mine");
    ok_as(&engine, "app", "DROP SCHEMA mine");
}

/// Creating a database or a schema needs the CREATEDB attribute (or superuser): a bare login role
/// is refused both, and the same statements succeed once the attribute is granted. A schema is a
/// namespace, gated like a database rather than left open to every role.
#[test]
fn create_database_and_schema_need_createdb() {
    let engine = fixture();
    // `app` holds nothing: both are refused, naming the missing attribute.
    denied_as(&engine, "app", "CREATE SCHEMA app_schema");
    denied_as(&engine, "app", "CREATE DATABASE app_db");
    // Granting CREATEDB opens both.
    root(&engine, "ALTER ROLE app CREATEDB");
    ok_as(&engine, "app", "CREATE SCHEMA app_schema");
    ok_as(&engine, "app", "CREATE DATABASE app_db");
    // The superuser is never gated.
    ok_as(&engine, ROOT, "CREATE SCHEMA root_schema");
}

/// `DROP DATABASE` is superuser-only.
#[test]
fn drop_database_requires_superuser() {
    let engine = fixture();
    denied_as(&engine, "app", "DROP DATABASE nusadb");
}

/// `ANALYZE` needs SELECT on the table: it reads every row and persists column values.
#[test]
fn analyze_requires_select_privilege() {
    let engine = fixture();
    denied_as(&engine, "app", "ANALYZE orders");
    root(&engine, "GRANT SELECT ON orders TO app");
    // With SELECT it is allowed.
    ok_as(&engine, "app", "ANALYZE orders");
}

/// `REVOKE` of a non-existent role is a loud error, like its `GRANT` twin, not a silent
/// no-op.
#[test]
fn revoke_of_a_missing_role_is_an_error() {
    let engine = fixture();
    let err = as_role(&engine, ROOT, "REVOKE ghost FROM app").unwrap_err();
    assert!(
        err.contains("does not exist"),
        "revoking a missing role should error: {err}"
    );
}

/// Dropping a schema CASCADE clears its member tables' grants, so a later same-named table
/// does not inherit the dropped one's permissions. Without the cleanup a role keeps SELECT on the
/// reincarnated table.
#[test]
fn drop_schema_cascade_clears_member_grants() {
    let engine = fixture();
    root(&engine, "CREATE SCHEMA s");
    root(&engine, "CREATE TABLE s.t (id INT)");
    root(&engine, "GRANT SELECT ON s.t TO app");
    // app can read it now.
    ok_as(&engine, "app", "SELECT id FROM s.t");
    // Drop the whole schema, then recreate the same names.
    root(&engine, "DROP SCHEMA s CASCADE");
    root(&engine, "CREATE SCHEMA s");
    root(&engine, "CREATE TABLE s.t (id INT)");
    // The stale grant must be gone: app cannot read the reincarnated table.
    denied_as(&engine, "app", "SELECT id FROM s.t");
}

/// SHOW COLUMNS must not leak a table's shape to a role with no relationship to it; any single
/// privilege (or ownership) is enough to see it.
#[test]
fn show_columns_requires_some_privilege() {
    let engine = fixture();
    denied_as(&engine, "app", "SHOW COLUMNS FROM orders");
    root(&engine, "GRANT SELECT ON orders TO app");
    // Any privilege suffices — the column list is visible now.
    ok_as(&engine, "app", "SHOW COLUMNS FROM orders");
}

/// CREATE INDEX restructures a table — the owner's right, denied to a mere reader.
#[test]
fn create_index_requires_ownership() {
    let engine = fixture();
    root(&engine, "GRANT SELECT ON orders TO app");
    denied_as(&engine, "app", "CREATE INDEX ord_total ON orders (total)");
}

/// CREATE TRIGGER needs the TRIGGER privilege, not merely the ability to read the table.
#[test]
fn create_trigger_requires_trigger_privilege() {
    let engine = fixture();
    root(&engine, "CREATE TABLE audit (msg TEXT)");
    root(&engine, "GRANT SELECT ON orders TO app");
    denied_as(
        &engine,
        "app",
        "CREATE TRIGGER t AFTER INSERT ON orders FOR EACH ROW INSERT INTO audit VALUES ('x')",
    );
    root(&engine, "GRANT TRIGGER ON orders TO app");
    ok_as(
        &engine,
        "app",
        "CREATE TRIGGER t AFTER INSERT ON orders FOR EACH ROW INSERT INTO audit VALUES ('x')",
    );
}

/// LOCK TABLE guards a write, so a read-only role cannot take one; a write privilege (or
/// ownership) grants it.
#[test]
fn lock_table_requires_write_or_ownership() {
    let engine = fixture();
    root(&engine, "GRANT SELECT ON orders TO app");
    denied_as(&engine, "app", "LOCK TABLE orders IN ACCESS EXCLUSIVE MODE");
    root(&engine, "GRANT UPDATE ON orders TO app");
    ok_as(&engine, "app", "LOCK TABLE orders IN ACCESS EXCLUSIVE MODE");
}

/// A `NOINHERIT` member does not automatically wield its roles' privileges, but it may still
/// `SET ROLE` into them — that is exactly what `NOINHERIT` is for. Eligibility to switch follows
/// membership, not the inherit flag.
#[test]
fn noinherit_member_may_assume_but_does_not_inherit() {
    let engine = fixture();
    root(&engine, "CREATE ROLE parent");
    root(&engine, "GRANT SELECT ON orders TO parent");
    root(&engine, "CREATE ROLE child LOGIN NOINHERIT");
    root(&engine, "GRANT parent TO child");

    // NOINHERIT: child does not inherit parent's SELECT, so a plain read is refused.
    denied_as(&engine, "child", "SELECT id FROM orders");

    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    // ...yet child may SET ROLE into parent (membership, not inheritance, governs this).
    assert!(
        nusadb_sql::rbac::may_assume_role(&engine, txn, "child", "parent").unwrap(),
        "a NOINHERIT member must still be able to SET ROLE into its role"
    );
    // And the inherit-gated effective set correctly excludes parent.
    assert!(
        !nusadb_sql::rbac::effective_roles(&engine, txn, "child")
            .unwrap()
            .contains("parent"),
        "a NOINHERIT member must not silently inherit its role's privileges"
    );
    let _ = engine.rollback(txn);
}

/// Unquoted `PUBLIC` is the pseudo-role every session belongs to; quoted `"PUBLIC"` is an ordinary
/// (case-preserving) role identifier, not the pseudo-role. Treating the quoted spelling as the
/// pseudo-role would widen a grant from "one specific role" to "everyone".
#[test]
fn quoted_public_is_a_role_identifier_not_the_pseudo_role() {
    use nusadb_sql::ast::{Grantee, Statement};
    let unquoted = parse("GRANT SELECT ON t TO PUBLIC").unwrap();
    let Statement::Grant(g) = unquoted else {
        panic!("expected a GRANT, got {unquoted:?}")
    };
    assert_eq!(g.grantees, vec![Grantee::Public]);

    let quoted = parse("GRANT SELECT ON t TO \"PUBLIC\"").unwrap();
    let Statement::Grant(g) = quoted else {
        panic!("expected a GRANT, got {quoted:?}")
    };
    assert_eq!(
        g.grantees,
        vec![Grantee::Role("PUBLIC".to_owned())],
        "quoted \"PUBLIC\" must be a role identifier, not the pseudo-role"
    );
}

// === Column-level privileges ============================================================

/// An engine with a three-column table and a bare `clerk` role.
fn column_fixture() -> BtreeEngine {
    let engine = BtreeEngine::new();
    root(&engine, "CREATE TABLE t (a INT, b INT, secret INT)");
    root(&engine, "INSERT INTO t VALUES (1, 2, 99)");
    root(&engine, "CREATE ROLE clerk LOGIN");
    engine
}

#[test]
fn column_select_grant_admits_only_the_named_columns() {
    let engine = column_fixture();
    root(&engine, "GRANT SELECT (a, b) ON t TO clerk");
    // The granted columns read; the ungranted one, and a `*` that would expand it, are denied.
    assert_eq!(rows(ok_as(&engine, "clerk", "SELECT a, b FROM t")).len(), 1);
    assert_eq!(rows(ok_as(&engine, "clerk", "SELECT a FROM t")).len(), 1);
    denied_as(&engine, "clerk", "SELECT secret FROM t");
    denied_as(&engine, "clerk", "SELECT * FROM t");
    // A predicate on an ungranted column is a read of it, so it is denied too.
    denied_as(&engine, "clerk", "SELECT a FROM t WHERE secret = 99");
}

#[test]
fn column_select_grant_allows_a_column_free_count() {
    let engine = column_fixture();
    root(&engine, "GRANT SELECT (a) ON t TO clerk");
    // `count(*)` reads no specific column, and holding SELECT on *some* column is enough — matching
    // the reference engine.
    assert_eq!(
        rows(ok_as(&engine, "clerk", "SELECT count(*) FROM t")),
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn column_select_grant_satisfies_a_filtered_update() {
    let engine = column_fixture();
    root(&engine, "GRANT UPDATE (b) ON t TO clerk");
    root(&engine, "GRANT SELECT (a) ON t TO clerk");
    // The WHERE reads only the granted column `a` and the SET writes the granted column `b`: the
    // column grants alone satisfy it, with no table-wide SELECT (matching the reference engine).
    ok_as(&engine, "clerk", "UPDATE t SET b = 5 WHERE a = 1");
    // RETURNING a granted column is likewise covered.
    ok_as(
        &engine,
        "clerk",
        "UPDATE t SET b = 6 WHERE a = 1 RETURNING a",
    );
    // A predicate over the ungranted `secret` is a read of it — still denied.
    denied_as(&engine, "clerk", "UPDATE t SET b = 5 WHERE secret = 99");
    // RETURNING the ungranted column is denied too.
    denied_as(
        &engine,
        "clerk",
        "UPDATE t SET b = 5 WHERE a = 1 RETURNING secret",
    );
    // A wildcard RETURNING reads every column — a partial grant cannot cover it.
    denied_as(
        &engine,
        "clerk",
        "UPDATE t SET b = 5 WHERE a = 1 RETURNING *",
    );
    // A subquery that reads only the granted column is covered too.
    ok_as(
        &engine,
        "clerk",
        "UPDATE t SET b = 5 WHERE a = (SELECT max(a) FROM t)",
    );
}

/// A column of the target read on the right-hand side of a `SET`, or in a subquery correlated to
/// the target row, needs SELECT on it like a column read in the `WHERE`.
#[test]
fn column_reads_anywhere_in_a_write_need_select_on_the_column() {
    let engine = column_fixture();
    root(&engine, "CREATE TABLE o (x INT)");
    root(&engine, "INSERT INTO o VALUES (99)");
    root(&engine, "GRANT SELECT ON o TO clerk");
    root(&engine, "GRANT UPDATE (b), DELETE ON t TO clerk");
    root(&engine, "GRANT SELECT (a) ON t TO clerk");
    for sql in [
        "UPDATE t SET b = CASE WHEN secret = 99 THEN 1 ELSE 0 END",
        "UPDATE t SET b = secret",
        "UPDATE t AS x SET b = x.secret",
        "UPDATE t SET b = b + 1",
        "UPDATE t SET b = 1 RETURNING b",
        "UPDATE t SET b = 1 WHERE EXISTS (SELECT 1 FROM o WHERE o.x = t.secret)",
        "DELETE FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.x = t.secret)",
    ] {
        denied_as(&engine, "clerk", sql);
    }
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT a, b, secret FROM t")),
        vec![vec![Value::Int(1), Value::Int(2), Value::Int(99)]]
    );
    // What reads only the granted column, or no column of the target, needs nothing more.
    ok_as(&engine, "clerk", "UPDATE t SET b = a + 1");
    ok_as(
        &engine,
        "clerk",
        "UPDATE t SET b = 2 WHERE (SELECT count(*) FROM o) = 1 RETURNING a",
    );
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT a, b, secret FROM t")),
        vec![vec![Value::Int(1), Value::Int(2), Value::Int(99)]]
    );
    ok_as(
        &engine,
        "clerk",
        "DELETE FROM t WHERE a = (SELECT max(a) FROM t)",
    );
    assert!(rows(ok_as(&engine, ROOT, "SELECT a FROM t")).is_empty());
}

/// A write that reads no column of its target needs no SELECT, and the first thing it reads brings
/// the check back, wherever the read is: constants are the only values that read nothing.
#[test]
fn only_a_write_that_reads_nothing_of_its_target_goes_without_select() {
    let engine = column_fixture();
    root(
        &engine,
        "GRANT UPDATE (b), INSERT (a), DELETE ON t TO clerk",
    );
    for sql in [
        "UPDATE t SET b = 1",
        "UPDATE t SET b = DEFAULT",
        "INSERT INTO t (a) VALUES (2)",
        "DELETE FROM t",
    ] {
        ok_as(&engine, "clerk", sql);
    }
    root(&engine, "INSERT INTO t VALUES (1, 2, 99)");
    for sql in [
        "UPDATE t SET b = secret",
        "UPDATE t SET b = -secret",
        "UPDATE t SET b = COALESCE(secret, 1)",
        "UPDATE t SET b = (SELECT t.secret)",
        "UPDATE t SET b = 1 WHERE secret = 99",
        "UPDATE t SET b = 1 WHERE EXISTS (SELECT 1 WHERE t.secret = 99)",
        "UPDATE t SET b = 1 RETURNING secret",
        "UPDATE t SET b = 1 RETURNING *",
        "DELETE FROM t WHERE secret = 99",
        "DELETE FROM t RETURNING secret",
        "DELETE FROM t RETURNING *",
        "INSERT INTO t (a) VALUES (2) RETURNING secret",
        "INSERT INTO t (a) VALUES (2) RETURNING *",
    ] {
        denied_as(&engine, "clerk", sql);
    }
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT a, b, secret FROM t")),
        vec![vec![Value::Int(1), Value::Int(2), Value::Int(99)]]
    );
}

/// A nested body is analyzed through its own catalog, which keeps the role's column decisions for
/// one statement only: a revoke reaches the next body the role runs, in the same transaction too.
#[test]
fn a_nested_body_sees_a_revoke_made_after_the_last_one_ran() {
    let engine = column_fixture();
    root(
        &engine,
        "GRANT SELECT (a, secret), UPDATE (b) ON t TO clerk",
    );
    root(
        &engine,
        "CREATE PROCEDURE copy_secret() AS $$ UPDATE t SET b = secret $$",
    );
    let bodies = ["DO $$ UPDATE t SET b = secret $$", "CALL copy_secret()"];

    for body in bodies {
        ok_as(&engine, "clerk", body);
        ok_as(&engine, "clerk", body);
    }
    root(&engine, "REVOKE SELECT (secret) ON t FROM clerk");
    for body in bodies {
        denied_as(&engine, "clerk", body);
    }
    root(&engine, "GRANT SELECT (secret) ON t TO clerk");

    let in_block = |sql: &str, session: &mut Session<'_>| {
        let stmt = parse(sql).unwrap();
        let catalog = RbacCatalog {
            engine: &engine,
            user: "clerk",
        };
        session
            .execute(plan(analyze(stmt, &catalog).unwrap()))
            .map_err(|e| e.to_string())
    };
    for body in bodies {
        let mut session = Session::new(&engine);
        session.set_current_user("clerk");
        in_block("BEGIN", &mut session).unwrap();
        in_block(body, &mut session).unwrap();
        in_block(body, &mut session).unwrap();
        root(&engine, "REVOKE SELECT (secret) ON t FROM clerk");
        let refused = in_block(body, &mut session).unwrap_err();
        assert!(refused.contains("permission denied"), "{body}: {refused}");
        in_block("ROLLBACK", &mut session).unwrap();
        root(&engine, "GRANT SELECT (secret) ON t TO clerk");
    }
}

/// An `INSERT` that reads rows back, through `RETURNING` or an `ON CONFLICT` clause, needs SELECT
/// on each column it reads, and an `ON CONFLICT DO UPDATE` needs UPDATE on each column it sets.
#[test]
fn reading_back_through_an_insert_needs_select_on_the_columns_read() {
    let engine = BtreeEngine::new();
    root(
        &engine,
        "CREATE TABLE u (id INT PRIMARY KEY, v TEXT, secret TEXT)",
    );
    root(&engine, "INSERT INTO u VALUES (1, 'sec', 's1')");
    root(&engine, "CREATE ROLE clerk LOGIN");
    root(&engine, "CREATE ROLE writer LOGIN");
    root(
        &engine,
        "GRANT INSERT, SELECT (id), UPDATE (v) ON u TO clerk",
    );
    root(&engine, "GRANT INSERT ON u TO writer");
    for sql in [
        "INSERT INTO u (id, v) VALUES (2, 'n') RETURNING secret",
        "INSERT INTO u (id, v) VALUES (2, 'n') RETURNING *",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET v = 'y' RETURNING \
         secret",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET v = u.secret",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET v = 'y' WHERE \
         u.secret = 's1'",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET v = excluded.v",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET secret = 'q'",
    ] {
        denied_as(&engine, "clerk", sql);
    }
    for sql in [
        "INSERT INTO u (id, v) VALUES (3, 'n') RETURNING id",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT (id) DO NOTHING",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT ON CONSTRAINT u_pkey DO NOTHING",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET v = 'y'",
    ] {
        denied_as(&engine, "writer", sql);
    }
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT id, v, secret FROM u")),
        vec![vec![
            Value::Int(1),
            Value::Text("sec".to_owned()),
            Value::Text("s1".to_owned())
        ]]
    );

    // A conflict with no arbiter reads no column; the granted ones read back.
    ok_as(
        &engine,
        "writer",
        "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT DO NOTHING",
    );
    assert_eq!(
        rows(ok_as(
            &engine,
            "clerk",
            "INSERT INTO u (id, v) VALUES (2, 'n') RETURNING id"
        )),
        vec![vec![Value::Int(2)]]
    );
    assert_eq!(
        rows(ok_as(
            &engine,
            "clerk",
            "INSERT INTO u (id, v) VALUES (1, 'n') ON CONFLICT (id) DO UPDATE SET v = 'y' \
             RETURNING id"
        )),
        vec![vec![Value::Int(1)]]
    );
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT v, secret FROM u WHERE id = 1")),
        vec![vec![
            Value::Text("y".to_owned()),
            Value::Text("s1".to_owned())
        ]]
    );
}

/// A row-level-security policy reads the columns it names on the table's terms: a role whose
/// column grant leaves them out is filtered by the policy, not refused.
#[test]
fn a_policy_reads_columns_outside_a_column_grant() {
    let engine = column_fixture();
    root(&engine, "INSERT INTO t VALUES (2, 3, 0)");
    root(&engine, "GRANT SELECT (a, b), UPDATE (b) ON t TO clerk");
    root(&engine, "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    root(&engine, "CREATE POLICY visible ON t USING (secret = 99)");
    assert_eq!(
        rows(ok_as(&engine, "clerk", "SELECT a FROM t")),
        vec![vec![Value::Int(1)]]
    );
    ok_as(&engine, "clerk", "UPDATE t SET b = 7 WHERE a > 0");
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT a, b FROM t ORDER BY a")),
        vec![
            vec![Value::Int(1), Value::Int(7)],
            vec![Value::Int(2), Value::Int(3)]
        ]
    );
}

#[test]
fn column_select_grant_matches_a_predicate_column_case_exactly() {
    let engine = BtreeEngine::new();
    // A quoted, case-preserving column is distinct from its lowercase sibling, so grants and
    // predicate reads must match case-exactly — a read of "SECRET" must not slip past a grant on
    // `secret`.
    root(
        &engine,
        "CREATE TABLE cf (b INT, secret INT, \"SECRET\" INT)",
    );
    root(&engine, "INSERT INTO cf VALUES (1, 2, 3)");
    root(&engine, "CREATE ROLE clerk LOGIN");
    root(&engine, "GRANT UPDATE (b) ON cf TO clerk");
    root(&engine, "GRANT SELECT (secret) ON cf TO clerk");
    // The granted lowercase `secret` reads.
    ok_as(&engine, "clerk", "UPDATE cf SET b = 5 WHERE secret = 2");
    // The quoted "SECRET" is a different column the role holds no SELECT on — denied, not matched to
    // the `secret` grant.
    denied_as(&engine, "clerk", "UPDATE cf SET b = 5 WHERE \"SECRET\" = 3");
}

#[test]
fn column_select_grant_satisfies_a_filtered_delete() {
    let engine = column_fixture();
    root(&engine, "GRANT DELETE ON t TO clerk");
    root(&engine, "GRANT SELECT (a) ON t TO clerk");
    // The WHERE reads only the granted column `a`: DELETE plus the column grant is enough.
    ok_as(&engine, "clerk", "DELETE FROM t WHERE a = 1");
    // Re-seed and confirm a predicate over the ungranted column is still denied.
    root(&engine, "INSERT INTO t VALUES (1, 2, 99)");
    denied_as(&engine, "clerk", "DELETE FROM t WHERE secret = 99");
}

/// A column-scoped SELECT on the source of an `UPDATE ... FROM`, a `DELETE ... USING` or a
/// `MERGE ... USING` admits reads of the granted columns only, wherever the statement reads them.
#[test]
fn column_select_grant_on_a_write_source_admits_only_the_named_columns() {
    let engine = column_fixture();
    root(&engine, "CREATE TABLE dst (a INT, v INT)");
    root(&engine, "INSERT INTO dst VALUES (1, 0)");
    root(&engine, "GRANT ALL ON dst TO clerk");
    root(&engine, "GRANT SELECT (a, b) ON t TO clerk");

    for sql in [
        "UPDATE dst SET v = t.secret FROM t WHERE t.a = dst.a",
        "UPDATE dst SET v = 1 FROM t WHERE t.secret = 99 AND t.a = dst.a",
        "DELETE FROM dst USING t WHERE t.secret = 99 AND t.a = dst.a",
        "MERGE INTO dst d USING t s ON s.secret = 99 AND d.a = s.a WHEN MATCHED THEN UPDATE SET v \
         = 1",
        "MERGE INTO dst d USING t s ON d.a = s.a WHEN MATCHED THEN UPDATE SET v = s.secret",
        "MERGE INTO dst d USING t s ON d.a = s.a WHEN MATCHED AND s.secret = 99 THEN UPDATE SET v \
         = 1",
        "MERGE INTO dst d USING t s ON d.a = s.a WHEN NOT MATCHED THEN INSERT VALUES (s.a, \
         s.secret)",
    ] {
        denied_as(&engine, "clerk", sql);
    }
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT v FROM dst")),
        vec![vec![Value::Int(0)]]
    );

    // The granted columns read, and a source read for no column needs SELECT on some column only.
    ok_as(&engine, "clerk", "UPDATE dst SET v = 3 FROM t");
    ok_as(
        &engine,
        "clerk",
        "DELETE FROM dst USING t WHERE t.a = dst.a AND t.b = 0",
    );
    ok_as(
        &engine,
        "clerk",
        "MERGE INTO dst d USING t s ON d.a = s.a WHEN MATCHED THEN UPDATE SET v = s.b",
    );
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT v FROM dst")),
        vec![vec![Value::Int(2)]]
    );
    ok_as(
        &engine,
        "clerk",
        "UPDATE dst SET v = t.b + 1 FROM t WHERE t.a = dst.a",
    );
    assert_eq!(
        rows(ok_as(&engine, ROOT, "SELECT v FROM dst")),
        vec![vec![Value::Int(3)]]
    );
}

#[test]
fn no_column_grant_still_denies_the_whole_table() {
    let engine = column_fixture();
    // `clerk` holds nothing: neither a bare column read nor `count(*)` is allowed.
    denied_as(&engine, "clerk", "SELECT a FROM t");
    denied_as(&engine, "clerk", "SELECT count(*) FROM t");
}

#[test]
fn column_insert_grant_admits_only_the_named_columns() {
    let engine = column_fixture();
    root(&engine, "GRANT INSERT (a) ON t TO clerk");
    ok_as(&engine, "clerk", "INSERT INTO t (a) VALUES (10)");
    denied_as(&engine, "clerk", "INSERT INTO t (b) VALUES (10)");
    // A column-less INSERT targets every column, so a single column grant cannot satisfy it.
    denied_as(&engine, "clerk", "INSERT INTO t VALUES (1, 2, 3)");
}

#[test]
fn column_update_grant_admits_only_the_named_columns() {
    let engine = column_fixture();
    root(&engine, "GRANT UPDATE (b) ON t TO clerk");
    // An unconditional UPDATE of the granted column reads no rows, so it needs only column UPDATE.
    ok_as(&engine, "clerk", "UPDATE t SET b = 5");
    denied_as(&engine, "clerk", "UPDATE t SET a = 5");
}

#[test]
fn revoking_a_column_grant_denies_again() {
    let engine = column_fixture();
    root(&engine, "GRANT SELECT (a) ON t TO clerk");
    ok_as(&engine, "clerk", "SELECT a FROM t");
    root(&engine, "REVOKE SELECT (a) ON t FROM clerk");
    denied_as(&engine, "clerk", "SELECT a FROM t");
}

#[test]
fn a_table_wide_grant_covers_every_column() {
    let engine = column_fixture();
    root(&engine, "GRANT SELECT ON t TO clerk");
    // A plain table grant reads every column, including one no column grant named.
    assert_eq!(rows(ok_as(&engine, "clerk", "SELECT * FROM t")).len(), 1);
    assert_eq!(
        rows(ok_as(&engine, "clerk", "SELECT secret FROM t")).len(),
        1
    );
}

#[test]
fn granting_a_column_that_does_not_exist_is_an_error() {
    let engine = column_fixture();
    match as_role(&engine, ROOT, "GRANT SELECT (nope) ON t TO clerk") {
        Err(msg) => assert!(
            msg.contains("column not found") || msg.contains("nope"),
            "expected a column-not-found error, got: {msg}"
        ),
        Ok(other) => panic!("granting on a missing column should fail, got {other:?}"),
    }
}

#[test]
fn a_column_grantee_cannot_regrant_without_grant_option() {
    let engine = column_fixture();
    root(&engine, "GRANT SELECT (a) ON t TO clerk");
    // `clerk` holds the column privilege but not the grant option, so it may not pass it on.
    denied_as(&engine, "clerk", "GRANT SELECT (a) ON t TO app");
}

// === CREATE on a schema ====================================================

/// Run `sql` as `user` and expect the schema-level `CREATE` refusal, with SQLSTATE 42501 and the
/// schema named in the message.
fn create_denied_as(engine: &BtreeEngine, user: &str, sql: &str, schema: &str) {
    let stmt = parse(sql).unwrap_or_else(|e| panic!("`{sql}` should parse: {e}"));
    match analyze(stmt, &RbacCatalog { engine, user }) {
        Err(err) => {
            assert_eq!(err.sqlstate(), "42501", "`{sql}` as {user}: {err}");
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("schema \"{schema}\"")),
                "`{sql}` as {user} should name schema {schema}, got: {msg}"
            );
        },
        Ok(_) => panic!("`{sql}` as {user} should have been refused for schema {schema}"),
    }
}

/// Lock `public` down the way an operator would.
fn lock_public(engine: &BtreeEngine) {
    root(engine, "GRANT USAGE ON SCHEMA public TO app");
    root(engine, "REVOKE CREATE ON SCHEMA public FROM PUBLIC");
    root(engine, "REVOKE CREATE ON SCHEMA public FROM app");
}

/// Out of the box every role may create objects in `public`, as it always could.
#[test]
fn public_schema_allows_create_by_default() {
    let engine = fixture();
    ok_as(&engine, "app", "CREATE TABLE mine (id BIGINT)");
    ok_as(&engine, "app", "CREATE SEQUENCE mine_seq");
    ok_as(&engine, "app", "CREATE VIEW mine_v AS SELECT 1 AS one");
}

/// After `REVOKE CREATE ON SCHEMA public FROM PUBLIC` a plain role can no longer create any
/// schema-scoped object in `public`, and the refusal is a 42501 naming the schema.
#[test]
fn revoking_public_create_refuses_every_object_kind() {
    let engine = fixture();
    lock_public(&engine);
    for sql in [
        "CREATE TABLE evil (id BIGINT)",
        "CREATE TABLE IF NOT EXISTS evil (id BIGINT)",
        "CREATE TABLE evil2 AS SELECT 1 AS one",
        "CREATE VIEW evil_v AS SELECT 1 AS one",
        "CREATE MATERIALIZED VIEW evil_mv AS SELECT 1 AS one",
        "CREATE SEQUENCE evil_seq",
        "CREATE FUNCTION evil_f(x INT) RETURNS INT AS $$ SELECT $1 $$",
        "CREATE PROCEDURE evil_p() AS $$ DELETE FROM orders $$",
        "CREATE TYPE evil_mood AS ENUM ('sad')",
        "CREATE TYPE evil_pair AS (a INT, b INT)",
        "CREATE DOMAIN evil_d AS INT CHECK (VALUE > 0)",
    ] {
        create_denied_as(&engine, "app", sql, "public");
    }
    // Nothing was created behind the refusals.
    assert!(engine.lookup_table("evil").unwrap().is_none());
    // The superuser is never gated.
    ok_as(&engine, ROOT, "CREATE TABLE root_t (id BIGINT)");
}

/// An explicit grant to the role (or back to `PUBLIC`) restores creation after the lock-down.
#[test]
fn granting_create_restores_it() {
    let engine = fixture();
    lock_public(&engine);
    create_denied_as(&engine, "app", "CREATE TABLE t1 (id BIGINT)", "public");

    root(&engine, "GRANT CREATE ON SCHEMA public TO app");
    ok_as(&engine, "app", "CREATE TABLE t1 (id BIGINT)");
    ok_as(&engine, "app", "CREATE SEQUENCE s1");

    // Revoked from the role again: refused again. Then back to everyone through PUBLIC.
    root(&engine, "REVOKE CREATE ON SCHEMA public FROM app");
    create_denied_as(&engine, "app", "CREATE TABLE t2 (id BIGINT)", "public");
    root(&engine, "GRANT CREATE ON SCHEMA public TO PUBLIC");
    ok_as(&engine, "app", "CREATE TABLE t2 (id BIGINT)");

    // Revoking from PUBLIC once more removes the explicit row and the built-in default alike.
    root(&engine, "REVOKE CREATE ON SCHEMA public FROM PUBLIC");
    create_denied_as(&engine, "app", "CREATE TABLE t3 (id BIGINT)", "public");
}

/// A grant through a role membership counts like a direct one.
#[test]
fn create_through_a_membership() {
    let engine = fixture();
    lock_public(&engine);
    root(&engine, "CREATE ROLE builders");
    root(&engine, "GRANT CREATE ON SCHEMA public TO builders");
    create_denied_as(&engine, "app", "CREATE TABLE t (id BIGINT)", "public");
    root(&engine, "GRANT builders TO app");
    ok_as(&engine, "app", "CREATE TABLE t (id BIGINT)");
}

/// A rolled-back revoke leaves the default in place.
#[test]
fn a_rolled_back_revoke_keeps_the_default() {
    let engine = fixture();
    let mut session = Session::new(&engine);
    for sql in [
        "BEGIN",
        "REVOKE CREATE ON SCHEMA public FROM PUBLIC",
        "ROLLBACK",
    ] {
        let logical = analyze(
            parse(sql).unwrap(),
            &RbacCatalog {
                engine: &engine,
                user: ROOT,
            },
        )
        .unwrap();
        session.execute(plan(logical)).unwrap();
    }
    ok_as(&engine, "app", "CREATE TABLE still_open (id BIGINT)");
}

/// The owner of a schema creates in it freely; anyone else needs a grant, which `PUBLIC` does not
/// hold on a schema other than `public`.
#[test]
fn schema_owner_creates_others_need_a_grant() {
    let engine = fixture();
    root(&engine, "CREATE ROLE other LOGIN");
    root(&engine, "ALTER ROLE app CREATEDB");
    ok_as(&engine, "app", "CREATE SCHEMA app_ns");
    // The creator owns it and may create every kind of object there.
    ok_as(&engine, "app", "CREATE TABLE app_ns.t (id BIGINT)");
    ok_as(&engine, "app", "CREATE SEQUENCE app_ns.s");
    ok_as(&engine, "app", "CREATE VIEW app_ns.v AS SELECT 1 AS one");

    // Another role is refused until the owner grants it CREATE.
    create_denied_as(
        &engine,
        "other",
        "CREATE TABLE app_ns.x (id BIGINT)",
        "app_ns",
    );
    create_denied_as(&engine, "other", "CREATE SEQUENCE app_ns.xs", "app_ns");
    create_denied_as(
        &engine,
        "other",
        "CREATE VIEW app_ns.xv AS SELECT 1 AS one",
        "app_ns",
    );
    // USAGE alone does not let a role create.
    ok_as(&engine, "app", "GRANT USAGE ON SCHEMA app_ns TO other");
    create_denied_as(
        &engine,
        "other",
        "CREATE TABLE app_ns.x (id BIGINT)",
        "app_ns",
    );
    ok_as(&engine, "app", "GRANT CREATE ON SCHEMA app_ns TO other");
    ok_as(&engine, "other", "CREATE TABLE app_ns.x (id BIGINT)");

    // A schema made by the superuser is closed to plain roles.
    root(&engine, "CREATE SCHEMA ops");
    create_denied_as(&engine, "app", "CREATE TABLE ops.t (id BIGINT)", "ops");
    ok_as(&engine, ROOT, "CREATE TABLE ops.t (id BIGINT)");
}

/// An unqualified create lands in the current schema and is checked there.
#[test]
fn an_unqualified_create_is_checked_against_its_target_schema() {
    let engine = fixture();
    lock_public(&engine);
    root(&engine, "CREATE SCHEMA ops");
    // `public` is closed; a qualified create in a schema granted to the role is fine.
    root(&engine, "GRANT CREATE ON SCHEMA ops TO app");
    ok_as(&engine, "app", "CREATE TABLE ops.t (id BIGINT)");
    create_denied_as(&engine, "app", "CREATE TABLE t (id BIGINT)", "public");
}

/// Granting or revoking CREATE on a schema is the owner's (or a superuser's) right.
#[test]
fn only_the_owner_may_grant_create_on_a_schema() {
    let engine = fixture();
    root(&engine, "CREATE ROLE other LOGIN");
    denied_as(&engine, "app", "GRANT CREATE ON SCHEMA public TO app");
    denied_as(&engine, "app", "REVOKE CREATE ON SCHEMA public FROM PUBLIC");
    // The refused revoke left the default in place.
    ok_as(&engine, "other", "CREATE TABLE t (id BIGINT)");
}

/// The lock-down and the grants that follow it are durable: they survive a reopen of the engine.
#[test]
fn schema_create_revoke_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    {
        let engine = BtreeEngine::open(&path).unwrap();
        root(&engine, "CREATE ROLE app LOGIN");
        root(&engine, "CREATE ROLE builder LOGIN");
        lock_public(&engine);
        root(&engine, "GRANT CREATE ON SCHEMA public TO builder");
    } // no clean shutdown

    let engine = BtreeEngine::open(&path).unwrap();
    create_denied_as(&engine, "app", "CREATE TABLE evil (id BIGINT)", "public");
    ok_as(&engine, "builder", "CREATE TABLE fine (id BIGINT)");
}

/// `CREATE SCHEMA` itself needs CREATEDB (or superuser), whatever is granted on `public`.
#[test]
fn create_schema_is_not_opened_by_a_schema_grant() {
    let engine = fixture();
    root(&engine, "GRANT CREATE ON SCHEMA public TO app");
    denied_as(&engine, "app", "CREATE SCHEMA evil_schema");
}

/// The recursive term of a CTE is analyzed under an overlay of the catalog, which changes what the
/// CTE's name means and nothing else.
#[test]
fn a_recursive_term_is_checked_like_any_other_read() {
    let engine = fixture();
    root(&engine, "CREATE TABLE guarded (id INT, secret TEXT)");
    root(&engine, "INSERT INTO guarded VALUES (1, 'kept')");
    let read = "WITH RECURSIVE r(n, s) AS (SELECT 1, ''::text UNION ALL \
                SELECT n + 1, x.secret FROM r, guarded x WHERE n < 2) SELECT * FROM r";
    denied_as(&engine, "app", read);
    root(&engine, "GRANT SELECT (id) ON guarded TO app");
    denied_as(&engine, "app", read);
    root(&engine, "GRANT SELECT ON guarded TO app");
    assert_eq!(rows(ok_as(&engine, "app", read)).len(), 2);
}

/// The ids `user` reads from `table`, in order.
fn ids_as(engine: &BtreeEngine, user: &str, table: &str) -> Vec<i64> {
    rows(ok_as(
        engine,
        user,
        &format!("SELECT id FROM {table} ORDER BY id"),
    ))
    .into_iter()
    .map(|row| match row.first() {
        Some(Value::Int(id)) => *id,
        other => panic!("expected an id, got {other:?}"),
    })
    .collect()
}

/// An engine with roles `app` and `other`, and a table `p` of three rows that both may read,
/// under row-level security with no policy yet.
fn policy_fixture() -> BtreeEngine {
    let engine = fixture();
    root(&engine, "CREATE ROLE other LOGIN");
    root(&engine, "CREATE TABLE p (id INT)");
    root(&engine, "INSERT INTO p VALUES (1), (2), (3)");
    root(&engine, "GRANT SELECT ON p TO PUBLIC");
    root(&engine, "ALTER TABLE p ENABLE ROW LEVEL SECURITY");
    engine
}

/// A policy `TO PUBLIC` applies to every role, as a policy without `TO` does, alone or beside
/// other roles, permissive or restrictive, and when `ALTER POLICY` gives it `PUBLIC`.
#[test]
fn a_policy_to_public_applies_to_every_role() {
    let engine = policy_fixture();
    root(&engine, "CREATE POLICY one ON p TO PUBLIC USING (id = 1)");
    assert_eq!(ids_as(&engine, "app", "p"), vec![1]);
    assert_eq!(ids_as(&engine, "other", "p"), vec![1]);

    // Beside another role, `PUBLIC` still means every role; the list keeps only `PUBLIC`.
    root(
        &engine,
        "CREATE POLICY two ON p TO app, public USING (id = 2)",
    );
    assert_eq!(ids_as(&engine, "other", "p"), vec![1, 2]);
    assert_eq!(
        rows(root(
            &engine,
            "SELECT policy_name, roles FROM information_schema.nusadb_policies ORDER BY policy_name"
        )),
        vec![
            vec![
                Value::Text("one".to_owned()),
                Value::Array(vec![Value::Text("public".to_owned())])
            ],
            vec![
                Value::Text("two".to_owned()),
                Value::Array(vec![Value::Text("public".to_owned())])
            ],
        ]
    );

    // A restrictive policy to `PUBLIC` narrows every role.
    root(&engine, "CREATE POLICY wide ON p USING (true)");
    root(
        &engine,
        "CREATE POLICY narrow ON p AS RESTRICTIVE TO PUBLIC USING (id < 3)",
    );
    assert_eq!(ids_as(&engine, "app", "p"), vec![1, 2]);
    assert_eq!(ids_as(&engine, "other", "p"), vec![1, 2]);

    // `ALTER POLICY ... TO app` narrows it to `app`, `TO PUBLIC` widens it again.
    root(&engine, "ALTER POLICY narrow ON p TO app");
    assert_eq!(ids_as(&engine, "other", "p"), vec![1, 2, 3]);
    assert_eq!(ids_as(&engine, "app", "p"), vec![1, 2]);
    root(&engine, "ALTER POLICY narrow ON p TO PUBLIC");
    assert_eq!(ids_as(&engine, "other", "p"), vec![1, 2]);
}

/// A policy an earlier release stored with `public` in its role list (it kept the name instead of
/// the empty list, and the policy matched no role) applies to every role.
#[test]
fn a_stored_public_role_list_applies_to_every_role() {
    let engine = policy_fixture();
    let plant = |name: &str, permissive: bool, roles: &[&str], using: &str| {
        let mut session = Session::new(&engine);
        session.set_current_user(ROOT);
        session
            .execute(plan(nusadb_sql::planner::LogicalPlan::CreatePolicy(
                nusadb_sql::planner::CreatePolicyPlan {
                    schema: "public".to_owned(),
                    name: name.to_owned(),
                    table: "p".to_owned(),
                    replace: false,
                    permissive,
                    command: nusadb_sql::ast::PolicyCommand::All,
                    roles: roles.iter().map(|r| (*r).to_owned()).collect(),
                    // Planted the way an earlier release stored it, without checking the roles.
                    roles_named: false,
                    using: Some(using.to_owned()),
                    check: None,
                    bindings: nusadb_sql::analyzer::NameBindings::default(),
                },
            )))
            .unwrap();
    };
    plant("old_one", true, &["public"], "id = 1");
    plant("old_two", true, &["public", "app"], "id = 2");
    assert_eq!(ids_as(&engine, "other", "p"), vec![1, 2]);
    assert_eq!(ids_as(&engine, "app", "p"), vec![1, 2]);
    plant("old_narrow", false, &["other", "public"], "id = 2");
    assert_eq!(ids_as(&engine, "app", "p"), vec![2]);
    assert_eq!(ids_as(&engine, "other", "p"), vec![2]);
}

/// `CREATE POLICY` and `ALTER POLICY ... TO` refuse a role that does not exist, as `GRANT` does,
/// and leave the policy as it was. A policy an earlier release stored with a missing role keeps
/// working: that name matches no session, the other roles of its list still apply, and an
/// `ALTER POLICY` that does not name roles keeps the list. A role a policy names cannot be dropped.
#[test]
fn a_policy_names_only_roles_that_exist() {
    let engine = policy_fixture();
    let missing = |sql: &str, role: &str| {
        let err = as_role(&engine, ROOT, sql).expect_err(sql);
        assert!(
            err.contains(&format!("role `{role}` does not exist")),
            "`{sql}`: {err}"
        );
    };
    missing("CREATE POLICY gone ON p TO ghost USING (true)", "ghost");
    missing(
        "CREATE POLICY gone ON p TO app, ghost USING (true)",
        "ghost",
    );
    missing(
        "CREATE POLICY gone ON p TO current_user USING (true)",
        "current_user",
    );
    let listed = |name: &str| {
        rows(root(
            &engine,
            &format!("SELECT roles FROM nusadb_policies WHERE name = '{name}'"),
        ))
    };
    assert!(listed("gone").is_empty());
    root(&engine, "CREATE POLICY one ON p TO app USING (id = 1)");
    missing("ALTER POLICY one ON p TO ghost", "ghost");
    missing("ALTER POLICY one ON p TO other, ghost", "ghost");
    assert_eq!(listed("one"), vec![vec![Value::Text("app".to_owned())]]);
    assert_eq!(ids_as(&engine, "app", "p"), vec![1]);

    // Stored by an earlier release with a role that has since gone.
    let mut session = Session::new(&engine);
    session.set_current_user(ROOT);
    session
        .execute(plan(nusadb_sql::planner::LogicalPlan::CreatePolicy(
            nusadb_sql::planner::CreatePolicyPlan {
                schema: "public".to_owned(),
                name: "old".to_owned(),
                table: "p".to_owned(),
                replace: false,
                permissive: true,
                command: nusadb_sql::ast::PolicyCommand::All,
                roles: vec!["ghost".to_owned(), "other".to_owned()],
                roles_named: false,
                using: Some("id = 2".to_owned()),
                check: None,
                bindings: nusadb_sql::analyzer::NameBindings::default(),
            },
        )))
        .unwrap();
    assert_eq!(ids_as(&engine, "other", "p"), vec![2]);
    assert_eq!(ids_as(&engine, "app", "p"), vec![1]);
    root(&engine, "ALTER POLICY old ON p USING (id = 3)");
    assert_eq!(
        listed("old"),
        vec![vec![Value::Text("ghost,other".to_owned())]]
    );
    assert_eq!(ids_as(&engine, "other", "p"), vec![3]);
    // Naming roles again replaces the list, and every name is checked.
    missing("ALTER POLICY old ON p TO ghost, other", "ghost");
    root(&engine, "ALTER POLICY old ON p TO other");
    assert_eq!(listed("old"), vec![vec![Value::Text("other".to_owned())]]);

    // A role a policy names is not dropped while the policy names it.
    let err = as_role(&engine, ROOT, "DROP ROLE other").expect_err("refused");
    assert!(err.contains("target of policy `old`"), "{err}");
    root(&engine, "ALTER POLICY old ON p TO PUBLIC");
    root(&engine, "REVOKE ALL ON p FROM other");
    root(&engine, "DROP ROLE other");
}
