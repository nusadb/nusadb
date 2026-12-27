//! Plan cache against the real `BtreeEngine`: a repeated read reuses its planned form,
//! a schema change invalidates it (never serving a stale plan), and plans with an unversioned
//! dependency (an index that could be dropped) are not cached.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts by panicking on failure"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::ast::Value;
use nusadb_sql::{Catalog, ExecutionResult, IndexInfo, PlanCache, execute, parse, plan_cached};

/// Adapts the engine's schema lookup to the analyzer's `Catalog` port, exposing user-maintained
/// secondary indexes (so the plan cache's index guard sees them). Mirrors the `end_to_end` adapter.
struct EngineCatalog<'a>(&'a dyn StorageEngine);

impl Catalog for EngineCatalog<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.0.lookup_table(name).map_err(Into::into)
    }

    fn list_indexes(&self, name: &str) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        let Some(schema) = self.0.lookup_table(name)? else {
            return Ok(Vec::new());
        };
        let backing: std::collections::HashSet<_> = self
            .0
            .list_constraints(schema.id)?
            .into_iter()
            .filter_map(|c| c.index)
            .collect();
        let mut out = Vec::new();
        for def in self.0.list_indexes(schema.id)? {
            if self
                .0
                .lookup_index(&def.name)?
                .is_some_and(|id| backing.contains(&id))
            {
                continue;
            }
            // This harness offers plain column indexes only: an expression-keyed or partial one is
            // left out (the production `catalog_list_indexes` offers both, a partial one with its
            // predicate for the planner to check).
            if !def.key_exprs.is_empty() || def.predicate.is_some() {
                continue;
            }
            out.push(IndexInfo {
                name: def.name,
                columns: def.columns,
                key_exprs: Vec::new(),
                unique: def.unique,
                predicate: None,
            });
        }
        Ok(out)
    }

    // Inheritance/partition metadata, forwarded through a throwaway transaction (each statement here
    // runs in auto-commit) so parent expansion and the plan cache's metadata fingerprint see the
    // real catalogs — mirrors the wire server's catalog.
    fn any_inheritance(&self) -> Result<bool, nusadb_sql::Error> {
        let txn = self.0.begin(nusadb_core::IsolationLevel::default())?;
        let out = nusadb_sql::inheritance_any(self.0, txn);
        let _ = self.0.commit(txn);
        out
    }

    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, nusadb_sql::Error> {
        let txn = self.0.begin(nusadb_core::IsolationLevel::default())?;
        let out = nusadb_sql::inheritance_descendants(self.0, txn, table);
        let _ = self.0.commit(txn);
        out
    }

    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, nusadb_sql::Error> {
        let txn = self.0.begin(nusadb_core::IsolationLevel::default())?;
        let out = nusadb_sql::partition_key_columns(self.0, txn, table);
        let _ = self.0.commit(txn);
        out
    }

    fn inheritance_fingerprint(&self) -> Result<u64, nusadb_sql::Error> {
        let txn = self.0.begin(nusadb_core::IsolationLevel::default())?;
        let out = nusadb_sql::inheritance_partition_fingerprint(self.0, txn);
        let _ = self.0.commit(txn);
        out
    }
}

/// Run a DDL/DML statement straight through (no caching).
fn run(engine: &BtreeEngine, sql: &str) {
    let stmt = parse(sql).expect("parse");
    let logical = nusadb_sql::analyze(stmt, &EngineCatalog(engine)).expect("analyze");
    execute(nusadb_sql::plan(logical), engine).expect("execute");
}

/// Run a query through the plan cache and return its rows.
fn run_cached(engine: &BtreeEngine, cache: &mut PlanCache, sql: &str) -> Vec<Vec<Value>> {
    let stmt = parse(sql).expect("parse");
    let physical =
        plan_cached(cache, sql, stmt, &EngineCatalog(engine), engine).expect("plan_cached");
    match execute(physical, engine).expect("execute") {
        ExecutionResult::Rows { rows, .. } => rows,
        other => panic!("expected SELECT rows, got {other:?}"),
    }
}

#[test]
fn repeated_select_is_served_from_the_plan_cache() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE t (a INT NOT NULL, b INT)");
    run(&engine, "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)");
    let mut cache = PlanCache::new();

    let sql = "SELECT a, b FROM t WHERE a > 1";
    let first = run_cached(&engine, &mut cache, sql);
    assert_eq!(cache.misses(), 1, "first run plans (miss)");
    assert_eq!(cache.hits(), 0);

    let second = run_cached(&engine, &mut cache, sql);
    assert_eq!(cache.hits(), 1, "second run reuses the cached plan");
    assert_eq!(cache.misses(), 1);
    assert_eq!(first, second, "cached plan yields identical rows");
    assert_eq!(first.len(), 2);
}

#[test]
fn schema_change_invalidates_the_cached_plan() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE t (a INT NOT NULL, b INT)");
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    let mut cache = PlanCache::new();

    // Cache a `SELECT *` plan: its projection is the two columns that exist now.
    let sql = "SELECT * FROM t";
    let before = run_cached(&engine, &mut cache, sql);
    assert_eq!(before[0].len(), 2, "two columns before the ALTER");
    assert_eq!(cache.misses(), 1);

    // Add a column: this bumps the table's schema version, so the cached `SELECT *` plan (still
    // 2-wide) must be discarded rather than served stale.
    run(&engine, "ALTER TABLE t ADD COLUMN c INT");
    let after = run_cached(&engine, &mut cache, sql);
    assert_eq!(cache.hits(), 0, "the stale plan was not reused");
    assert_eq!(
        cache.misses(),
        2,
        "the query was re-planned after the schema change"
    );
    assert_eq!(
        after[0].len(),
        3,
        "the re-planned SELECT * reflects the new column (no stale plan served)"
    );
}

#[test]
fn dropping_a_table_invalidates_the_cached_plan() {
    // Regression for the stale-read bug: once a table is dropped, its cached SELECT plan must
    // not be served. The engine reports a committed-dropped table's schema version as `None`, so the
    // fingerprint stops matching and the query is re-planned — which now fails to resolve the table —
    // instead of scanning the MVCC tombstone and returning 0 rows as if the table were empty.
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE t (a INT NOT NULL, b INT)");
    run(&engine, "INSERT INTO t VALUES (1, 10), (2, 20)");
    let mut cache = PlanCache::new();

    let sql = "SELECT a, b FROM t";
    let before = run_cached(&engine, &mut cache, sql);
    assert_eq!(before.len(), 2, "two rows before the drop");
    assert_eq!(cache.misses(), 1);

    run(&engine, "DROP TABLE t");

    // Re-planning the same SQL must now fail to resolve `t` rather than serve the stale plan.
    let stmt = parse(sql).expect("parse");
    let replanned = plan_cached(&mut cache, sql, stmt, &EngineCatalog(&engine), &engine);
    assert!(
        replanned.is_err(),
        "a cached SELECT over a dropped table must be re-planned and fail, not served stale"
    );
    assert_eq!(
        cache.hits(),
        0,
        "the dropped table's plan was never a cache hit"
    );
}

#[test]
fn plans_over_an_indexed_table_are_not_cached() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE t (a INT NOT NULL, b INT)");
    run(&engine, "CREATE INDEX t_a ON t (a)");
    run(&engine, "INSERT INTO t VALUES (1, 10), (2, 20)");
    let mut cache = PlanCache::new();

    // An index could be dropped without bumping the schema version, so a plan that can see one is not
    // cached: both runs are misses.
    let sql = "SELECT a, b FROM t WHERE a = 1";
    let _ = run_cached(&engine, &mut cache, sql);
    let _ = run_cached(&engine, &mut cache, sql);
    assert_eq!(cache.hits(), 0, "indexed-table plans are not cached");
    assert_eq!(cache.misses(), 2);
}

#[test]
fn a_plan_that_cancels_a_session_is_never_cached() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE t (a INT NOT NULL, b INT)");
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    let mut cache = PlanCache::new();

    // The call acts on another session each time it runs: neither the plain query, nor the call
    // made through a CTE or a derived table, is ever served from the cache. With no connection
    // behind this session no pid is found, so each run answers false.
    let mut misses = 0;
    for sql in [
        "SELECT nusadb_cancel_session(a) FROM t",
        "WITH c AS (SELECT a FROM t) SELECT nusadb_cancel_session(a) FROM c",
        "SELECT s.x FROM (SELECT nusadb_cancel_session(a) AS x FROM t) s",
    ] {
        for _ in 0..2 {
            let rows = run_cached(&engine, &mut cache, sql);
            assert_eq!(rows, vec![vec![Value::Bool(false)]], "{sql}");
            misses += 1;
        }
        assert_eq!(
            cache.hits(),
            0,
            "a plan of `{sql}` was served from the cache"
        );
        assert_eq!(cache.misses(), misses);
    }
}

#[test]
fn inheritance_elsewhere_keeps_plans_cacheable() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE parent (a INT)");
    run(&engine, "CREATE TABLE child (b INT) INHERITS (parent)");
    run(&engine, "CREATE TABLE u (a INT)");
    run(&engine, "INSERT INTO u VALUES (1), (2)");
    let mut cache = PlanCache::new();

    // Inheritance exists in the database, but this read touches none of it: the plan records the
    // metadata fingerprint and is served from the cache on the second run (the old behavior barred
    // caching entirely once any edge existed).
    let sql = "SELECT a FROM u WHERE a > 0";
    let first = run_cached(&engine, &mut cache, sql);
    let second = run_cached(&engine, &mut cache, sql);
    assert_eq!(first, second);
    assert_eq!(
        cache.hits(),
        1,
        "plain plan stays cacheable beside inheritance"
    );
    assert_eq!(cache.misses(), 1);

    // A parent expansion is cacheable the same way.
    let sql = "SELECT a FROM parent";
    let _ = run_cached(&engine, &mut cache, sql);
    let _ = run_cached(&engine, &mut cache, sql);
    assert_eq!(
        cache.hits(),
        2,
        "expanded parent plan is served from the cache"
    );
    assert_eq!(cache.misses(), 2);
}

#[test]
fn a_new_edge_invalidates_cached_plans() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE t (a INT)");
    run(&engine, "INSERT INTO t VALUES (1)");
    let mut cache = PlanCache::new();

    // Cached while the database has no inheritance at all (fingerprint 0).
    let sql = "SELECT a FROM t";
    let first = run_cached(&engine, &mut cache, sql);
    assert_eq!(first.len(), 1);
    assert_eq!(cache.misses(), 1);

    // The FIRST edge appears, making `t` a parent. The cached plan has no expansion, so serving it
    // would silently drop the child's rows — the fingerprint moved from 0, so it is discarded.
    run(&engine, "CREATE TABLE tc (b INT) INHERITS (t)");
    run(&engine, "INSERT INTO tc VALUES (2, 20)");
    let expanded = run_cached(&engine, &mut cache, sql);
    assert_eq!(cache.hits(), 0, "the pre-inheritance plan was not reused");
    assert_eq!(cache.misses(), 2);
    assert_eq!(
        expanded.len(),
        2,
        "the re-planned read sees the child's row"
    );

    // The expanded plan is itself cached ...
    let again = run_cached(&engine, &mut cache, sql);
    assert_eq!(cache.hits(), 1);
    assert_eq!(again.len(), 2);

    // ... and a further edge (a grandchild) invalidates it again.
    run(&engine, "CREATE TABLE tgc (c INT) INHERITS (tc)");
    run(&engine, "INSERT INTO tgc VALUES (3, 30, 300)");
    let deeper = run_cached(&engine, &mut cache, sql);
    assert_eq!(cache.hits(), 1, "the two-table expansion was not reused");
    assert_eq!(cache.misses(), 3);
    assert_eq!(
        deeper.len(),
        3,
        "the re-planned read sees the grandchild's row"
    );
}

/// A catalog with a configurable `search_path` over the real engine, for the
/// regression: both qualified and unqualified resolution go to the real `(schema, name)` engine
/// lookup, and the search path drives where a bare name binds.
struct PathCatalog<'a> {
    engine: &'a dyn StorageEngine,
    search_path: Vec<String>,
}

impl Catalog for PathCatalog<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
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

    fn search_path(&self) -> Vec<String> {
        self.search_path.clone()
    }
}

fn path_catalog<'a>(engine: &'a BtreeEngine, search_path: &[&str]) -> PathCatalog<'a> {
    PathCatalog {
        engine,
        search_path: search_path.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn run_path(engine: &BtreeEngine, search_path: &[&str], sql: &str) {
    let stmt = parse(sql).expect("parse");
    let logical = nusadb_sql::analyze(stmt, &path_catalog(engine, search_path)).expect("analyze");
    execute(nusadb_sql::plan(logical), engine).expect("execute");
}

fn run_cached_path(
    engine: &BtreeEngine,
    cache: &mut PlanCache,
    search_path: &[&str],
    sql: &str,
) -> Vec<Vec<Value>> {
    let stmt = parse(sql).expect("parse");
    let physical = plan_cached(cache, sql, stmt, &path_catalog(engine, search_path), engine)
        .expect("plan_cached");
    match execute(physical, engine).expect("execute") {
        ExecutionResult::Rows { rows, .. } => rows,
        other => panic!("expected SELECT rows, got {other:?}"),
    }
}

#[test]
fn search_path_is_part_of_the_plan_cache_key() {
    // The same unqualified SQL must not be served a cached plan that bound the
    // name to a different schema after `search_path` changed which schema the bare name resolves to.
    let engine = BtreeEngine::new();
    run_path(&engine, &["public"], "CREATE SCHEMA spo");
    run_path(
        &engine,
        &["public"],
        "CREATE TABLE spo.spt (v INT NOT NULL)",
    );
    run_path(&engine, &["public"], "INSERT INTO spo.spt VALUES (100)");
    run_path(
        &engine,
        &["public"],
        "CREATE TABLE public.spt (v INT NOT NULL)",
    );
    run_path(&engine, &["public"], "INSERT INTO public.spt VALUES (200)");
    let mut cache = PlanCache::new();

    // Under the default path a bare name resolves to public (200) and is cached.
    let sql = "SELECT v FROM spt";
    assert_eq!(
        run_cached_path(&engine, &mut cache, &["public"], sql),
        vec![vec![Value::Int(200)]]
    );

    // With `spo` first in the path the SAME SQL must resolve to spo (100) — a fresh key, not the
    // stale public plan. Before the fix this returned 200 (the cached public plan).
    assert_eq!(
        run_cached_path(&engine, &mut cache, &["spo", "public"], sql),
        vec![vec![Value::Int(100)]],
        "search_path order is honored through the plan cache"
    );

    // The original path still resolves public from its own cache entry.
    assert_eq!(
        run_cached_path(&engine, &mut cache, &["public"], sql),
        vec![vec![Value::Int(200)]]
    );
}

/// A catalog whose superuser status can be flipped at runtime, and which grants an ordinary role
/// nothing — modelling a real role catalog after `ALTER ROLE ... NOSUPERUSER`.
struct ToggleCatalog<'a> {
    engine: &'a dyn StorageEngine,
    superuser: &'a std::cell::Cell<bool>,
}

impl Catalog for ToggleCatalog<'_> {
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.engine.lookup_table(name).map_err(Into::into)
    }
    fn is_superuser(&self) -> bool {
        self.superuser.get()
    }
    fn view_definer(&self, _key: &str) -> Result<Option<String>, nusadb_sql::Error> {
        Ok(None)
    }
    fn current_user(&self) -> String {
        "u".to_owned()
    }
    fn policy_roles(&self) -> Result<Vec<String>, nusadb_sql::Error> {
        Ok(vec!["u".to_owned()])
    }
    fn has_privilege(
        &self,
        _kind: nusadb_sql::ast::ObjectKind,
        _object: &str,
        _privilege: nusadb_sql::ast::Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        Ok(false)
    }
    fn owns_object(
        &self,
        _kind: nusadb_sql::ast::ObjectKind,
        _object: &str,
    ) -> Result<bool, nusadb_sql::Error> {
        Ok(false)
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
    fn catalog_for_stored_sql(&self) -> &dyn nusadb_sql::Catalog {
        self
    }
    fn rls_enabled(&self, _schema: &str, _name: &str) -> Result<bool, nusadb_sql::Error> {
        Ok(false)
    }
    fn lookup_policies(
        &self,
        _schema: &str,
        _name: &str,
    ) -> Result<Vec<nusadb_sql::PolicyDef>, nusadb_sql::Error> {
        Ok(Vec::new())
    }
    fn has_column_privilege(
        &self,
        _object: &str,
        _column: &str,
        _privilege: nusadb_sql::ast::Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        Ok(false)
    }
    fn has_any_column_privilege(
        &self,
        _object: &str,
        _privilege: nusadb_sql::ast::Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        Ok(false)
    }
    fn may_grant_object(
        &self,
        _kind: nusadb_sql::ast::ObjectKind,
        _object: &str,
        _privilege: nusadb_sql::ast::Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        Ok(true)
    }
    fn may_create_role(&self) -> Result<bool, nusadb_sql::Error> {
        Ok(true)
    }
    fn may_create_database(&self) -> Result<bool, nusadb_sql::Error> {
        Ok(true)
    }
    fn may_administer_role(&self, _role: &str) -> Result<bool, nusadb_sql::Error> {
        Ok(true)
    }
    fn may_assume_role(&self, _role: &str) -> Result<bool, nusadb_sql::Error> {
        Ok(true)
    }
    fn role_exists(&self, _name: &str) -> Result<bool, nusadb_sql::Error> {
        Ok(true)
    }
}

/// A plan cached while the session was a superuser must not be reused after the superuser attribute
/// is stripped. The superuser plan skipped the privilege check (superuser short-circuits before it),
/// so serving it to the now-ordinary role would bypass access control entirely. Keying the cache on
/// the superuser flag makes the stripped session miss and re-analyze — where the check now bites.
#[test]
fn a_stripped_superuser_is_not_served_its_cached_superuser_plan() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE t (v INT NOT NULL)");
    run(&engine, "INSERT INTO t VALUES (1), (2)");
    let superuser = std::cell::Cell::new(true);
    let mut cache = PlanCache::new();
    let sql = "SELECT v FROM t";

    // As a superuser the check is skipped, the query runs, and the plan is cached.
    let planned = plan_cached(
        &mut cache,
        sql,
        parse(sql).expect("parse"),
        &ToggleCatalog {
            engine: &engine,
            superuser: &superuser,
        },
        &engine,
    )
    .expect("superuser plan");
    assert!(matches!(
        execute(planned, &engine).expect("execute"),
        ExecutionResult::Rows { .. }
    ));

    // Strip the superuser attribute. The same SQL by the same user must now be refused — a fresh
    // analysis runs the privilege check the cached plan had skipped. Before the fix this returned
    // the cached superuser plan and the ordinary role read the table with no check.
    superuser.set(false);
    let denied = plan_cached(
        &mut cache,
        sql,
        parse(sql).expect("parse"),
        &ToggleCatalog {
            engine: &engine,
            superuser: &superuser,
        },
        &engine,
    );
    assert!(
        denied.is_err_and(|e| e.to_string().contains("permission denied")),
        "a stripped superuser must be re-checked, not served the cached superuser plan"
    );
}

/// A plan of thousands of joined relations is as many levels deep. Storing it in the cache and
/// serving it from there clones it, on a thread whose own stack, the smallest a statement may be
/// given, holds far less than that clone.
#[test]
fn a_deep_plan_is_cached_and_served_on_a_small_stack() {
    use std::fmt::Write as _;
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    run(engine, "CREATE TABLE tt (a INT)");
    let mut sql = String::from("SELECT count(*) FROM tt t0");
    for i in 1..4000 {
        write!(sql, " JOIN tt t{i} ON t{i}.a = t{}.a", i - 1).expect("write");
    }
    let small = std::thread::Builder::new()
        .stack_size(nusadb_sql::stack::MIN_STATEMENT_STACK_SIZE)
        .spawn(move || {
            let mut cache = PlanCache::new();
            for _ in 0..2 {
                let stmt = parse(&sql).expect("parse");
                plan_cached(&mut cache, &sql, stmt, &EngineCatalog(engine), engine)
                    .expect("planned");
            }
            cache.hits()
        })
        .expect("spawn");
    assert_eq!(small.join().expect("the thread ended"), 1);
}

/// [`PathCatalog`] that also answers the type questions from the engine's type catalogs, as the
/// production catalog does.
struct TypeCatalog<'a>(PathCatalog<'a>);

impl TypeCatalog<'_> {
    fn read<T>(
        &self,
        f: impl FnOnce(nusadb_core::TxnId) -> Result<T, nusadb_sql::Error>,
    ) -> Result<T, nusadb_sql::Error> {
        let txn = self
            .0
            .engine
            .begin(nusadb_core::IsolationLevel::default())?;
        let out = f(txn);
        let _ = self.0.engine.commit(txn);
        out
    }
}

impl Catalog for TypeCatalog<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.0.lookup_table(name)
    }

    fn lookup_table_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.0.lookup_table_in(schema, name)
    }

    fn search_path(&self) -> Vec<String> {
        self.0.search_path()
    }

    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, nusadb_sql::Error> {
        self.read(|txn| nusadb_sql::lookup_enum(self.0.engine, txn, name))
    }

    fn type_schema(&self, key: &str) -> Result<Option<String>, nusadb_sql::Error> {
        self.read(|txn| nusadb_sql::type_schema(self.0.engine, txn, key))
    }

    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, nusadb_sql::Error> {
        self.read(|txn| nusadb_sql::type_identity(self.0.engine, txn, key))
    }
}

/// A read that names a type by name alone stays cached, and a type of the name created in a schema
/// earlier on the search path, which moves no table's version, discards the plan.
#[test]
fn a_plan_naming_a_type_is_cached_until_the_name_resolves_elsewhere() {
    let engine = BtreeEngine::new();
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TYPE public.lvl AS ENUM ('low', 'high')",
        "CREATE TABLE public.t (a INT)",
        "INSERT INTO public.t VALUES (1)",
    ] {
        run_path(&engine, &["public"], sql);
    }
    let path = ["app", "public"];
    let mut cache = PlanCache::new();
    let count = |cache: &mut PlanCache| {
        let sql = "SELECT count(*) FROM t WHERE 'high'::lvl < 'low'::lvl";
        let stmt = parse(sql).expect("parse");
        let catalog = TypeCatalog(path_catalog(&engine, &path));
        let physical = plan_cached(cache, sql, stmt, &catalog, &engine).expect("plan_cached");
        match execute(physical, &engine).expect("execute") {
            ExecutionResult::Rows { rows, .. } => rows,
            other => panic!("expected SELECT rows, got {other:?}"),
        }
    };
    assert_eq!(count(&mut cache), vec![vec![Value::Int(0)]]);
    assert_eq!(count(&mut cache), vec![vec![Value::Int(0)]]);
    assert_eq!(cache.hits(), 1, "the second read reuses the plan");
    run_path(
        &engine,
        &["public"],
        "CREATE TYPE app.lvl AS ENUM ('high', 'low')",
    );
    assert_eq!(count(&mut cache), vec![vec![Value::Int(1)]]);
    assert_eq!(cache.hits(), 1, "the plan resolved lvl to the other type");
    assert_eq!(cache.misses(), 2);
    assert_eq!(count(&mut cache), vec![vec![Value::Int(1)]]);
    assert_eq!(cache.hits(), 2);
    // The type it resolved to, dropped and made again with its labels in the other order.
    run_path(&engine, &["public"], "DROP TYPE app.lvl");
    run_path(
        &engine,
        &["public"],
        "CREATE TYPE app.lvl AS ENUM ('low', 'high')",
    );
    assert_eq!(count(&mut cache), vec![vec![Value::Int(0)]]);
    assert_eq!(cache.hits(), 2, "the plan read the type as it was");
    assert_eq!(cache.misses(), 3);
}
