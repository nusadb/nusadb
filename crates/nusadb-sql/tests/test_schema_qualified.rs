//! Schema-qualified names: `public.table` / `public.table.column` resolve to the default namespace,
//! and a non-`public` qualifier `schema.table` resolves to that real schema. Names
//! with more parts (`db.schema.table`) are still rejected (no silent collapse).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::ast::Value;
use nusadb_sql::{Catalog, Error, ExecutionResult, IndexInfo, Row, Session, analyze, parse, plan};

struct Cat<'a>(&'a dyn StorageEngine);
impl Catalog for Cat<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        self.0.lookup_table(name).map_err(Into::into)
    }
    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        self.0.lookup_table_in(schema, name).map_err(Into::into)
    }
    fn list_indexes(&self, _: &str) -> Result<Vec<IndexInfo>, Error> {
        Ok(Vec::new())
    }
}

fn exec(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> ExecutionResult {
    let logical = analyze(parse(sql).unwrap(), &Cat(engine)).unwrap();
    session.execute(plan(logical)).unwrap()
}

fn rows(engine: &dyn StorageEngine, session: &mut Session, sql: &str) -> Vec<Row> {
    let ExecutionResult::Rows { mut rows, .. } = exec(engine, session, sql) else {
        panic!("expected rows from: {sql}");
    };
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// Whether `sql` is refused *for having too many name parts*.
///
/// Matching only `Error::Unsupported` would also accept a refusal for an unrelated reason — the
/// statement losing support entirely, say — and quietly go on reporting that three-part names are
/// rejected. The message is what distinguishes the two.
fn rejected(sql: &str) -> bool {
    matches!(parse(sql), Err(Error::Unsupported(m)) if m.contains("more than two parts"))
}

#[test]
fn public_schema_qualifier_resolves_to_the_bare_table() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);

    // A `public.`-qualified CREATE / INSERT / DROP all denote the same table as the bare name.
    exec(
        engine,
        &mut session,
        "CREATE TABLE public.t (a INT, b TEXT)",
    );
    exec(engine, &mut session, "INSERT INTO public.t VALUES (1, 'x')");
    exec(engine, &mut session, "INSERT INTO t VALUES (2, 'y')");

    // `public.t` and `t` are the same table; a `public.t.col` column ref resolves like `t.col`.
    assert_eq!(
        rows(
            engine,
            &mut session,
            "SELECT public.t.a, t.b FROM public.t WHERE public.t.a = 1"
        ),
        vec![vec![Value::Int(1), Value::Text("x".to_owned())]]
    );
    // A `public.t.*` wildcard expands like `t.*`.
    assert_eq!(
        rows(
            engine,
            &mut session,
            "SELECT public.t.* FROM public.t ORDER BY a"
        ),
        vec![
            vec![Value::Int(1), Value::Text("x".to_owned())],
            vec![Value::Int(2), Value::Text("y".to_owned())],
        ]
    );
    // A bare table mixed with a public-qualified column resolves too.
    assert_eq!(
        rows(engine, &mut session, "SELECT a FROM t WHERE public.t.a = 2"),
        vec![vec![Value::Int(2)]]
    );

    assert!(matches!(
        exec(engine, &mut session, "DROP TABLE public.t"),
        ExecutionResult::Dropped
    ));
}

#[test]
fn non_public_schema_qualifier_resolves_to_that_schema() {
    // `schema.table` resolves to the real schema: a non-public table is created, queried, and
    // dropped, and it is distinct from a same-named table in the default schema.
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);

    exec(engine, &mut session, "CREATE SCHEMA app");
    exec(
        engine,
        &mut session,
        "CREATE TABLE app.users (id INT, name TEXT)",
    );
    exec(
        engine,
        &mut session,
        "CREATE TABLE users (id INT, name TEXT)",
    );
    exec(
        engine,
        &mut session,
        "INSERT INTO app.users VALUES (1, 'in_app')",
    );
    exec(
        engine,
        &mut session,
        "INSERT INTO users VALUES (2, 'in_public')",
    );

    // Each name resolves to its own table — independent rows.
    assert_eq!(
        rows(engine, &mut session, "SELECT id, name FROM app.users"),
        vec![vec![Value::Int(1), Value::Text("in_app".to_owned())]]
    );
    assert_eq!(
        rows(engine, &mut session, "SELECT id, name FROM users"),
        vec![vec![Value::Int(2), Value::Text("in_public".to_owned())]]
    );

    // Dropping the qualified table leaves the default-schema one intact.
    assert!(matches!(
        exec(engine, &mut session, "DROP TABLE app.users"),
        ExecutionResult::Dropped
    ));
    assert!(matches!(
        analyze(parse("SELECT id FROM app.users").unwrap(), &Cat(engine)),
        Err(Error::TableNotFound { .. })
    ));
    assert_eq!(
        rows(engine, &mut session, "SELECT id FROM users"),
        vec![vec![Value::Int(2)]]
    );
}

#[test]
fn deeper_qualifiers_stay_rejected() {
    // A three-part table name (`db.schema.table`) must not silently collapse.
    assert!(rejected("DROP TABLE d.app.users"));
    assert!(rejected("CREATE TABLE d.app.users (id INT)"));
    // The statements newly routed through the schema-aware helper have to keep refusing a third
    // part. Widening a name path is exactly when this stops being true for free.
    assert!(rejected("ANALYZE d.app.t"));
    assert!(rejected("SHOW COLUMNS FROM d.app.t"));
    assert!(rejected("CREATE TABLE d.app.u AS SELECT 1 AS a"));
    assert!(rejected("COMMENT ON TABLE d.app.t IS 'x'"));
    assert!(rejected("COPY d.app.t TO STDOUT"));
    // A `public`-qualified table with a non-public column qualifier (or extra parts) is rejected.
    assert!(rejected("SELECT a.b.c.d FROM t"));
    assert!(rejected("SELECT public.t.a.extra FROM public.t"));
}

/// Statements that name a table must resolve a schema qualifier, not refuse it.
///
/// These went through a narrow name helper that understood only a bare name or `public.`, and
/// answered anything else with "it does not resolve one yet" — while `CREATE TABLE app.t`,
/// `SELECT`, `INSERT` and `DROP` had resolved qualifiers for some time. The refusal was not a
/// design boundary, it was a helper nobody had revisited.
///
/// Each case here targets a table in `app` that is *shadowed* by a same-named table in the default
/// schema, so accepting the qualifier is not enough — it has to reach the right one.
#[test]
fn table_statements_resolve_a_schema_qualifier() {
    let engine: &'static BtreeEngine = Box::leak(Box::new(BtreeEngine::new()));
    let mut session = Session::new(engine);

    exec(engine, &mut session, "CREATE SCHEMA app");
    exec(engine, &mut session, "CREATE TABLE app.t (a INT, b TEXT)");
    exec(engine, &mut session, "CREATE TABLE t (zzz INT)");
    exec(engine, &mut session, "INSERT INTO app.t VALUES (1, 'x')");

    // Names a column that exists only in `app.t`, so resolving to the default `t` would fail
    // rather than quietly analyse the wrong table.
    exec(engine, &mut session, "ANALYZE app.t (b)");

    // `COMMENT ON TABLE` resolves its target and discards the text — nothing persists a comment
    // yet. Routing it through the shared resolver also subjects it to the reserved-catalog and
    // row-level-security gates every other table-resolving statement already passes. Neither is
    // observable here: this `Catalog` reports `is_superuser() == true` and `rls_enabled() == false`
    // by default, so the RLS gate cannot fire in this harness at all.
    //
    // The target has to be a table that exists ONLY in `app`: against the shadowed `app.t`,
    // ignoring the qualifier would still find the default `t` and pass — a test proving the
    // qualifier was accepted rather than resolved.
    exec(engine, &mut session, "CREATE TABLE app.only_here (a INT)");
    exec(
        engine,
        &mut session,
        "COMMENT ON TABLE app.only_here IS 'the app table'",
    );

    // `SHOW COLUMNS` must describe `app.t`, not the default `t` that shadows it.
    let described = rows(engine, &mut session, "SHOW COLUMNS FROM app.t");
    let names: Vec<String> = described
        .iter()
        .map(|r| match r.first() {
            Some(Value::Text(name)) => name.clone(),
            other => panic!("unexpected column-name value: {other:?}"),
        })
        .collect();
    assert_eq!(names, vec!["a", "b"], "described the wrong table");

    // The headline case: `CREATE TABLE app.t` had resolved a qualifier for some time while
    // `CREATE TABLE app.u AS SELECT` refused one, and the executor wrote `public` regardless.
    exec(
        engine,
        &mut session,
        "CREATE TABLE app.u AS SELECT a FROM app.t",
    );
    assert_eq!(
        rows(engine, &mut session, "SELECT a FROM app.u"),
        vec![vec![Value::Int(1)]]
    );
    // It landed in `app`, not `public` — the default schema must still have no `u`.
    assert!(
        parse("SELECT a FROM u").is_ok(),
        "the statement itself is well-formed; only resolution should fail"
    );
    let unqualified = analyze(parse("SELECT a FROM u").unwrap(), &Cat(engine));
    assert!(
        matches!(unqualified, Err(Error::TableNotFound { .. })),
        "CTAS created the table in the default schema instead of `app`: {unqualified:?}"
    );
}

/// A qualifier that cannot mean anything must still be refused — and say why.
///
/// `CREATE SCHEMA app.x` is not a feature gap: a schema has no parent schema to sit in. The old
/// message ("it does not resolve one yet") described every refusal as unfinished work, which is
/// wrong here in the direction that matters — it invites a reader to wait for a release that will
/// never change this.
#[test]
fn a_qualifier_that_cannot_mean_anything_is_refused_as_such() {
    let Err(err) = parse("CREATE SCHEMA app.x") else {
        panic!("a schema cannot live inside another schema");
    };
    let message = err.to_string();
    assert!(
        !message.contains("does not resolve one yet"),
        "refused as unfinished work rather than as meaningless: {message}"
    );
}

/// The table of a trigger or a policy statement takes a schema like any table reference: the
/// qualifier is kept for the analyzer, which resolves the table in that schema only. `public.` is
/// kept as `public` rather than dropped, so it names the default schema whatever the search path.
#[test]
fn trigger_and_policy_statements_keep_the_table_schema() {
    let schema_of = |sql: &str| -> (Option<String>, String) {
        match parse(sql).unwrap_or_else(|e| panic!("`{sql}` should parse: {e}")) {
            nusadb_sql::ast::Statement::CreateTrigger(s) => (s.schema, s.table),
            nusadb_sql::ast::Statement::DropTrigger(s) => (s.schema, s.table),
            nusadb_sql::ast::Statement::AlterTrigger(s) => (s.schema, s.table),
            nusadb_sql::ast::Statement::CreatePolicy(s) => (s.schema, s.table),
            nusadb_sql::ast::Statement::DropPolicy(s) => (s.schema, s.table),
            nusadb_sql::ast::Statement::AlterPolicy(s) => (s.schema, s.table),
            other => panic!("`{sql}` parsed as {other:?}"),
        }
    };
    for (sql, schema) in [
        ("CREATE POLICY p ON app.t USING (true)", Some("app")),
        ("DROP POLICY p ON App.T", Some("app")),
        ("ALTER POLICY p ON public.t TO alice", Some("public")),
        (
            "CREATE TRIGGER tg BEFORE INSERT ON app.t EXECUTE FUNCTION f()",
            Some("app"),
        ),
        ("DROP TRIGGER IF EXISTS tg ON public.t", Some("public")),
        ("ALTER TRIGGER tg ON \"App\".t RENAME TO tg2", Some("App")),
        ("DROP POLICY p ON t", None),
        ("CREATE TRIGGER tg AFTER DELETE ON t DELETE FROM log", None),
    ] {
        assert_eq!(
            schema_of(sql),
            (schema.map(str::to_owned), "t".to_owned()),
            "{sql}"
        );
    }
    // The only `ALTER TRIGGER` form is still `RENAME TO`, qualified or not.
    assert!(parse("ALTER TRIGGER tg ON app.t DISABLE").is_err());
    for sql in [
        "CREATE POLICY p ON db.app.t USING (true)",
        "DROP TRIGGER tg ON db.app.t",
        "ALTER POLICY p ON db.app.t TO alice",
    ] {
        assert!(rejected(sql), "{sql}");
    }
}

/// A type, a domain or a materialized view is named bare or as `schema.name`, in any schema; the
/// parser keeps the reference as written for the analyzer to resolve, and refuses a new type name
/// holding a dot.
#[test]
fn a_type_is_named_in_any_schema() {
    for sql in [
        "CREATE TYPE app.mood AS ENUM ('x')",
        "CREATE TYPE app.pair AS (a INT)",
        "CREATE TYPE pair AS (m app.mood)",
        "DROP TYPE IF EXISTS app.mood",
        "CREATE DOMAIN app.pos AS INT",
        "DROP DOMAIN app.pos",
        "CREATE TABLE t (m app.mood)",
        "SELECT 'x'::app.mood",
        "COMMENT ON TYPE app.mood IS 'x'",
        "COMMENT ON DOMAIN app.pos IS 'x'",
        "COMMENT ON MATERIALIZED VIEW app.mv IS 'x'",
        "ALTER TYPE app.mood OWNER TO alice",
        "ALTER DOMAIN app.pos OWNER TO alice",
        "CREATE TYPE public.mood AS ENUM ('x')",
        "CREATE TYPE public.pair AS (a INT, m public.mood)",
        "DROP TYPE public.mood",
        "CREATE DOMAIN public.pos AS INT",
        "DROP DOMAIN IF EXISTS public.pos",
        "CREATE TABLE t (m public.mood)",
        "SELECT 'x'::public.mood",
        "COMMENT ON TYPE public.mood IS 'x'",
        "COMMENT ON MATERIALIZED VIEW public.mv IS 'x'",
        "ALTER DOMAIN public.pos OWNER TO alice",
    ] {
        assert!(parse(sql).is_ok(), "`{sql}` should parse");
    }
    let Ok(nusadb_sql::ast::Statement::DropType(dropped)) = parse("DROP TYPE app.mood") else {
        panic!("expected a DROP TYPE");
    };
    assert_eq!(dropped.name, "app.mood");
    for sql in [
        "CREATE TYPE \"a.b\" AS ENUM ('x')",
        "CREATE TYPE app.\"a.b\" AS (a INT)",
        "CREATE DOMAIN \"a.b\" AS INT",
    ] {
        let Err(error) = parse(sql) else {
            panic!("expected `{sql}` to be refused");
        };
        assert_eq!(error.sqlstate(), "42602", "`{sql}`");
    }
    assert!(parse("CREATE TYPE a.b.c AS ENUM ('x')").is_err());
}
