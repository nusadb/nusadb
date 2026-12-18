//! A server process that stops while sessions hold temporary objects leaves no trace of them in
//! the catalogs once the database opens again: the rows kept for those objects (owners and grants,
//! comments, column defaults and the sequences of `SERIAL` columns, column types, vector index
//! declarations, row-level security, triggers, inheritance and partition links) are cleared, so a
//! later session handed the same temporary schema name starts empty.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema, TxnId};
use nusadb_sql::ast::Value;
use nusadb_sql::{Catalog, ExecutionResult, IndexInfo, Session, analyze, parse, plan};

/// The analyzer's view of the engine, resolved under the session's open transaction when there is
/// one, so DDL earlier in the same `BEGIN` block is visible.
struct TxnCatalog<'a> {
    engine: &'a dyn StorageEngine,
    txn: Option<TxnId>,
}

impl TxnCatalog<'_> {
    fn with_txn<T>(
        &self,
        f: impl FnOnce(TxnId) -> Result<T, nusadb_sql::Error>,
    ) -> Result<T, nusadb_sql::Error> {
        if let Some(txn) = self.txn {
            return f(txn);
        }
        let txn = self.engine.begin(nusadb_core::IsolationLevel::default())?;
        let out = f(txn);
        let _ = self.engine.commit(txn);
        out
    }
}

impl Catalog for TxnCatalog<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.lookup_table_in(nusadb_core::PUBLIC_SCHEMA, name)
    }

    fn lookup_table_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        self.with_txn(|txn| {
            self.engine
                .lookup_table_as_of_in(txn, schema, name)
                .map_err(Into::into)
        })
    }

    fn list_indexes(&self, name: &str) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::catalog_list_indexes(self.engine, txn, name))
    }

    fn list_indexes_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::catalog_list_indexes_in(self.engine, txn, schema, name))
    }

    fn lookup_view(&self, name: &str) -> Result<Option<String>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::lookup_view_definition(self.engine, txn, name))
    }

    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, nusadb_sql::Error> {
        self.with_txn(|txn| nusadb_sql::lookup_view_columns(self.engine, txn, name))
    }
}

/// One client connection: statements run through a [`Session`], so `BEGIN`/`ROLLBACK` behave as
/// they do on the wire.
struct Conn<'a> {
    engine: &'a BtreeEngine,
    session: Session<'a>,
}

impl<'a> Conn<'a> {
    fn new(engine: &'a BtreeEngine) -> Self {
        Self {
            engine,
            session: Session::new(engine),
        }
    }

    fn try_run(&mut self, sql: &str) -> Result<ExecutionResult, nusadb_sql::Error> {
        let catalog = TxnCatalog {
            engine: self.engine,
            txn: self.session.current_txn(),
        };
        let logical = analyze(parse(sql)?, &catalog)?;
        self.session.execute(plan(logical))
    }

    fn run(&mut self, sql: &str) -> ExecutionResult {
        self.try_run(sql)
            .unwrap_or_else(|e| panic!("`{sql}` failed: {e} ({})", e.sqlstate()))
    }

    fn rows(&mut self, sql: &str) -> Vec<Vec<Value>> {
        match self.run(sql) {
            ExecutionResult::Rows { rows, .. } => rows,
            other => panic!("`{sql}`: expected rows, got {other:?}"),
        }
    }

    /// The single integer `sql` returns.
    fn int(&mut self, sql: &str) -> i64 {
        match self.rows(sql).as_slice() {
            [row] => match row.as_slice() {
                [Value::Int(n)] => *n,
                other => panic!("`{sql}`: expected one integer, got {other:?}"),
            },
            other => panic!("`{sql}`: expected one row, got {other:?}"),
        }
    }
}

/// The catalogs that keep rows for a table, and the rows of each that name `schema`.
fn left_in_catalogs(c: &mut Conn<'_>, schema: &str) -> Vec<String> {
    let mut left = Vec::new();
    for catalog in [
        "nusadb_owners",
        "nusadb_privileges",
        "nusadb_column_privileges",
        "nusadb_comments",
        "nusadb_column_defaults",
        "nusadb_sequences",
        "nusadb_object_schemas",
        "nusadb_enum_columns",
        "nusadb_vector_indexes",
        "nusadb_vector_index_graph_chunks",
        "nusadb_rls",
        "nusadb_triggers",
        "nusadb_inheritance",
        "nusadb_partitions",
        "nusadb_constraint_deferral",
    ] {
        let Ok(ExecutionResult::Rows { rows, .. }) = c.try_run(&format!("SELECT * FROM {catalog}"))
        else {
            continue;
        };
        for row in rows {
            if format!("{row:?}").contains(schema) {
                left.push(format!("{catalog}: {row:?}"));
            }
        }
    }
    left
}

#[test]
fn a_crash_leaves_nothing_of_a_sessions_temporary_objects() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    let schema = {
        let engine = BtreeEngine::open(&path).unwrap();
        let mut c = Conn::new(&engine);
        c.run("CREATE ROLE ub LOGIN");
        c.run("CREATE TYPE mood AS ENUM ('a', 'b')");
        c.run("CREATE TABLE parent (a INT)");
        c.run("CREATE TABLE keep (id SERIAL, v TEXT)");
        c.run(
            "CREATE TEMP TABLE secret (id SERIAL PRIMARY KEY, v TEXT DEFAULT 'x', m mood, \
             emb VECTOR(3))",
        );
        c.run("INSERT INTO secret (v, emb) VALUES ('s1', '[1,0,0]'), ('s2', '[0,1,0]')");
        c.run("COMMENT ON TABLE secret IS 'secret'");
        c.run("COMMENT ON COLUMN secret.v IS 'column'");
        c.run("GRANT SELECT ON secret TO ub");
        c.run("GRANT SELECT (v) ON secret TO ub");
        c.run("CREATE INDEX secret_emb ON secret USING hnsw (emb vector_l2_ops)");
        c.run(
            "CREATE TEMP TABLE child (a INT, pid INT REFERENCES secret (id) DEFERRABLE \
             INITIALLY DEFERRED)",
        );
        c.run("CREATE TEMP TABLE st (a INT)");
        c.run("ALTER TABLE st ENABLE ROW LEVEL SECURITY");
        c.run(
            "CREATE FUNCTION trg() RETURNS trigger AS $$ BEGIN RETURN NEW; END $$ \
             LANGUAGE plpgsql",
        );
        c.run("CREATE TRIGGER st_t BEFORE INSERT ON st FOR EACH ROW EXECUTE FUNCTION trg()");
        c.run("CREATE TEMP TABLE kid (b INT) INHERITS (parent)");
        c.run("CREATE TEMP TABLE pt (a INT) PARTITION BY RANGE (a)");
        c.run("CREATE TEMP TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10)");
        c.run("INSERT INTO keep (v) VALUES ('kept')");
        let schema = c.session.temp_schema_name();
        assert!(!left_in_catalogs(&mut c, &schema).is_empty());
        schema
    }; // crash: the session never ends, nothing shuts down.
    let engine = BtreeEngine::open(&path).unwrap();
    let found =
        nusadb_sql::purge_dead_temporary_schemas(&engine, &engine.sequence_names().unwrap())
            .unwrap();
    assert_eq!(found.cleared, std::slice::from_ref(&schema));
    assert!(
        found.kept.is_empty() && found.unrecorded.is_empty(),
        "{found:?}"
    );
    let mut c = Conn::new(&engine);
    assert_eq!(left_in_catalogs(&mut c, &schema), Vec::<String>::new());
    assert!(
        engine
            .lookup_sequence(&format!("{schema}.secret_id_seq"))
            .unwrap()
            .is_none()
    );
    // What is not temporary is untouched (its sequence resumes after the block of 32 values its
    // log reserved), and a second open has nothing to clear.
    assert_eq!(c.int("SELECT count(*) FROM keep"), 1);
    assert_eq!(c.int("SELECT nextval('keep_id_seq')"), 33);
    assert_eq!(
        nusadb_sql::purge_dead_temporary_schemas(&engine, &engine.sequence_names().unwrap())
            .unwrap(),
        nusadb_sql::DeadTemporarySchemas::default()
    );
}

/// A schema that exists keeps everything filed under it, even when it is named like a session's
/// temporary schema: an earlier release let users create such schemas, and their tables are theirs.
#[test]
fn an_existing_schema_named_like_a_temporary_one_is_left_alone() {
    let engine = BtreeEngine::new();
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    engine.create_schema(txn, "nusadb_temp_77").unwrap();
    engine
        .create_table(
            txn,
            &nusadb_core::engine::TableDef {
                schema: "nusadb_temp_77".to_owned(),
                name: "kept".to_owned(),
                columns: vec![nusadb_core::engine::ColumnDef {
                    name: "a".to_owned(),
                    ty: nusadb_core::engine::ColumnType::Int,
                    nullable: true,
                }],
            },
        )
        .unwrap();
    nusadb_sql::rbac::set_owner(
        &engine,
        txn,
        nusadb_sql::ast::ObjectKind::Table,
        "nusadb_temp_77.kept",
        "nusadb-root",
    )
    .unwrap();
    engine.commit(txn).unwrap();
    let found = nusadb_sql::purge_dead_temporary_schemas(&engine, &[]).unwrap();
    assert_eq!(found, nusadb_sql::DeadTemporarySchemas::default());
    // Even a record naming it, which no session leaves for a schema that exists.
    let mut c = Conn::new(&engine);
    c.run("INSERT INTO nusadb_temp_schemas VALUES ('nusadb_temp_77')");
    let found = nusadb_sql::purge_dead_temporary_schemas(&engine, &[]).unwrap();
    assert_eq!(found, nusadb_sql::DeadTemporarySchemas::default());
    assert_eq!(
        c.int("SELECT count(*) FROM nusadb_owners WHERE object = 'nusadb_temp_77.kept'"),
        1
    );
}

/// Clear what ended sessions left, as the server does when it opens a database. The engine stays
/// where it is afterwards: what the open keeps is known by its address.
fn purge(engine: &BtreeEngine) -> nusadb_sql::DeadTemporarySchemas {
    nusadb_sql::purge_dead_temporary_schemas(engine, &engine.sequence_names().unwrap()).unwrap()
}

/// User objects whose names start like a temporary schema's: a sequence and a table with a
/// `SERIAL` column of the default schema, the same in another schema, their grants and comments,
/// and a comment that mentions such a name.
fn make_lookalikes(c: &mut Conn<'_>) {
    c.run("CREATE ROLE ub LOGIN");
    c.run("CREATE SCHEMA app");
    c.run("CREATE SEQUENCE \"nusadb_temp_5.s\"");
    assert_eq!(c.int("SELECT nextval('\"nusadb_temp_5.s\"')"), 1);
    assert_eq!(c.int("SELECT nextval('\"nusadb_temp_5.s\"')"), 2);
    c.run("GRANT USAGE ON SEQUENCE \"nusadb_temp_5.s\" TO ub");
    c.run("COMMENT ON SEQUENCE \"nusadb_temp_5.s\" IS 'mine'");
    c.run("CREATE TABLE \"nusadb_temp_2.t\" (id SERIAL, d INT DEFAULT 7)");
    c.run("INSERT INTO \"nusadb_temp_2.t\" DEFAULT VALUES");
    c.run("GRANT SELECT ON \"nusadb_temp_2.t\" TO ub");
    c.run("COMMENT ON TABLE \"nusadb_temp_2.t\" IS 'see nusadb_temp_7.plain'");
    c.run("CREATE SEQUENCE app.\"nusadb_temp_6.s\"");
    assert_eq!(c.int("SELECT nextval('app.nusadb_temp_6.s')"), 1);
    c.run("CREATE TABLE app.\"nusadb_temp_3.x\" (id SERIAL, v INT DEFAULT 4)");
    c.run("INSERT INTO app.\"nusadb_temp_3.x\" DEFAULT VALUES");
}

/// Every user object [`make_lookalikes`] made is there and works as before. A sequence resumes
/// after the block of 32 values its log reserved.
fn check_lookalikes(c: &mut Conn<'_>) {
    assert_eq!(c.int("SELECT nextval('\"nusadb_temp_5.s\"')"), 33);
    assert_eq!(c.int("SELECT nextval('app.nusadb_temp_6.s')"), 33);
    c.run("INSERT INTO \"nusadb_temp_2.t\" DEFAULT VALUES");
    assert_eq!(
        c.int("SELECT sum(id * 10 + d) FROM \"nusadb_temp_2.t\""),
        17 + 337
    );
    c.run("INSERT INTO app.\"nusadb_temp_3.x\" DEFAULT VALUES");
    assert_eq!(
        c.int("SELECT sum(id * 10 + v) FROM app.\"nusadb_temp_3.x\""),
        14 + 334
    );
    assert_eq!(
        c.int(
            "SELECT count(*) FROM nusadb_owners WHERE object IN ('nusadb_temp_5.s', \
             'public.nusadb_temp_2.t', 'nusadb_temp_2.t_id_seq', 'app.nusadb_temp_6.s', \
             'app.nusadb_temp_3.x', 'app.nusadb_temp_3.x_id_seq')"
        ),
        6
    );
    assert_eq!(
        c.int("SELECT count(*) FROM nusadb_privileges WHERE grantee = 'ub'"),
        2
    );
    assert_eq!(c.int("SELECT count(*) FROM nusadb_comments"), 2);
}

/// A restart, after a clean stop or a crash, never removes a user object, whatever its name: the
/// entries cleared at open are only those of temporary schemas recorded as sessions' own.
#[test]
fn objects_named_like_a_temporary_schema_survive_a_restart() {
    for checkpoint in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("btree.wal");
        {
            let engine = BtreeEngine::open(&path).unwrap();
            let mut c = Conn::new(&engine);
            make_lookalikes(&mut c);
            if checkpoint {
                engine.checkpoint().unwrap();
            }
        }
        let engine = BtreeEngine::open(&path).unwrap();
        purge(&engine);
        let mut c = Conn::new(&engine);
        check_lookalikes(&mut c);
        drop(c);
        drop(engine);
        // A second open finds the same.
        let engine = BtreeEngine::open(&path).unwrap();
        purge(&engine);
        let mut c = Conn::new(&engine);
        assert_eq!(c.int("SELECT nextval('\"nusadb_temp_5.s\"')"), 65);
    }
}

/// The number a session's temporary schema `nusadb_temp_<n>` is named after.
fn temp_number(schema: &str) -> u64 {
    schema
        .strip_prefix(nusadb_sql::TEMP_SCHEMA_PREFIX)
        .and_then(|n| n.parse().ok())
        .unwrap()
}

/// When an object of the default schema is named under a dead session's temporary schema, what the
/// session left is kept rather than told apart from it by name, and no later session is given the
/// schema's name.
#[test]
fn a_dead_sessions_entries_beside_a_default_schema_namesake_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    let schema = {
        let engine = BtreeEngine::open(&path).unwrap();
        let mut c = Conn::new(&engine);
        // The session pins its context, its temporary schema among it, with a first statement.
        c.run("SELECT 1");
        c.run("CREATE TEMP TABLE secret (id SERIAL, v TEXT DEFAULT 'x')");
        c.run("INSERT INTO secret DEFAULT VALUES");
        let schema = c.session.temp_schema_name();
        c.run(&format!("CREATE SEQUENCE \"{schema}.s\""));
        assert_eq!(c.int(&format!("SELECT nextval('\"{schema}.s\"')")), 1);
        schema
    };
    let engine = BtreeEngine::open(&path).unwrap();
    let found = purge(&engine);
    assert_eq!(
        found.kept,
        vec![(schema.clone(), vec![format!("{schema}.s")])]
    );
    assert!(
        found.cleared.is_empty() && found.unrecorded.is_empty(),
        "{found:?}"
    );
    let mut c = Conn::new(&engine);
    // The sequence resumes after the block of 32 values its log reserved.
    assert_eq!(c.int(&format!("SELECT nextval('\"{schema}.s\"')")), 33);
    assert!(!left_in_catalogs(&mut c, &schema).is_empty());
    assert_ne!(
        nusadb_sql::session_temp_schema_name(&engine, temp_number(&schema)),
        schema
    );
}

/// Entries for a schema that is gone, with no record that it was a session's temporary schema
/// (what an earlier release's sessions left when its process stopped), are kept, and no later
/// session is given the schema's name.
#[test]
fn unrecorded_entries_of_a_gone_schema_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    let schema = {
        let engine = BtreeEngine::open(&path).unwrap();
        let mut c = Conn::new(&engine);
        // The session pins its context, its temporary schema among it, with a first statement.
        c.run("SELECT 1");
        c.run("CREATE TEMP TABLE secret (id SERIAL, v INT)");
        c.run("INSERT INTO secret (v) VALUES (1)");
        c.run("COMMENT ON TABLE secret IS 'left'");
        // As an earlier release, which recorded no temporary schema.
        c.run("DELETE FROM nusadb_temp_schemas");
        c.session.temp_schema_name()
    };
    let engine = BtreeEngine::open(&path).unwrap();
    let found = purge(&engine);
    assert_eq!(found.unrecorded, std::slice::from_ref(&schema));
    assert!(
        found.cleared.is_empty() && found.kept.is_empty(),
        "{found:?}"
    );
    let mut c = Conn::new(&engine);
    let left = left_in_catalogs(&mut c, &schema);
    assert!(
        left.iter().any(|row| row.starts_with("nusadb_owners")),
        "{left:?}"
    );
    assert!(
        engine
            .lookup_sequence(&format!("{schema}.secret_id_seq"))
            .unwrap()
            .is_some()
    );
    assert_ne!(
        nusadb_sql::session_temp_schema_name(&engine, temp_number(&schema)),
        schema
    );
}

/// A session that ends, or a transaction that rolls its temporary schema back, leaves no record of
/// the schema, so the next open has nothing to clear.
#[test]
fn a_session_that_ends_leaves_nothing_to_clear() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    {
        let engine = BtreeEngine::open(&path).unwrap();
        purge(&engine);
        let mut c = Conn::new(&engine);
        c.run("SELECT 1");
        c.run("BEGIN");
        c.run("CREATE TEMP TABLE t (id SERIAL)");
        c.run("ROLLBACK");
        assert_eq!(c.int("SELECT count(*) FROM nusadb_temp_schemas"), 0);
        // The note of the rolled-back creation stays until a later one, or the session's end.
        assert_eq!(c.int("SELECT count(*) FROM nusadb_temp_sequences"), 1);
        c.run("CREATE TEMP TABLE t (id SERIAL)");
        assert_eq!(c.int("SELECT count(*) FROM nusadb_temp_schemas"), 1);
        assert_eq!(c.int("SELECT count(*) FROM nusadb_temp_sequences"), 1);
        c.session.drop_temp_schema();
        assert_eq!(c.int("SELECT count(*) FROM nusadb_temp_schemas"), 0);
        assert_eq!(c.int("SELECT count(*) FROM nusadb_temp_sequences"), 0);
    }
    let engine = BtreeEngine::open(&path).unwrap();
    assert_eq!(purge(&engine), nusadb_sql::DeadTemporarySchemas::default());
}

/// Run `sql` as an earlier release did, with no session and so no temporary schema of its own: the
/// way a schema named under the reserved prefix got its tables. On a thread of its own, so no
/// session's pinned context is in force.
fn run_without_session(engine: &BtreeEngine, sql: &str) {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let txn = engine
                    .begin(nusadb_core::IsolationLevel::default())
                    .unwrap();
                let catalog = TxnCatalog {
                    engine,
                    txn: Some(txn),
                };
                let logical = analyze(
                    parse(sql).unwrap_or_else(|e| panic!("`{sql}`: {e}")),
                    &catalog,
                )
                .unwrap_or_else(|e| panic!("`{sql}` failed: {e}"));
                nusadb_sql::execute_in_txn(plan(logical), engine, txn)
                    .unwrap_or_else(|e| panic!("`{sql}` failed: {e} ({})", e.sqlstate()));
                engine.commit(txn).unwrap();
            })
            .join()
            .unwrap();
    });
}

/// The rows of [`left_in_catalogs`] for `schema` that do not belong to the schema `user`, whose
/// name starts with `schema.`.
fn left_beside(c: &mut Conn<'_>, schema: &str, user: &str) -> Vec<String> {
    left_in_catalogs(c, schema)
        .into_iter()
        .filter(|row| !row.contains(user))
        .collect()
}

/// A schema whose name starts with a dead session's temporary schema and a dot (an earlier release
/// let a user create one) keeps every entry of its tables when the dead schema is cleared: owners,
/// grants, comments, defaults and the sequences of `SERIAL` columns, inheritance and partition
/// links and row-level security.
#[test]
fn a_schema_named_under_a_dead_temporary_schema_keeps_its_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    let (schema, user, before) = {
        let engine = BtreeEngine::open(&path).unwrap();
        let mut c = Conn::new(&engine);
        c.run("CREATE ROLE ub LOGIN");
        c.run("CREATE TYPE mood AS ENUM ('a', 'b')");
        c.run("CREATE TEMP TABLE secret (id SERIAL, v TEXT DEFAULT 'x', m mood)");
        c.run("GRANT SELECT (v) ON secret TO ub");
        c.run("GRANT SELECT ON secret TO ub");
        c.run("COMMENT ON TABLE secret IS 'secret'");
        let schema = c.session.temp_schema_name();
        let user = format!("{schema}.x");
        let txn = engine
            .begin(nusadb_core::IsolationLevel::default())
            .unwrap();
        engine.create_schema(txn, &user).unwrap();
        engine.commit(txn).unwrap();
        let q = format!("\"{user}\"");
        for sql in [
            format!("CREATE TABLE {q}.t (id SERIAL, d INT DEFAULT 7, m mood, v TEXT)"),
            format!("INSERT INTO {q}.t (v) VALUES ('a')"),
            format!("GRANT USAGE ON SCHEMA {q} TO ub"),
            format!("GRANT SELECT, INSERT ON {q}.t TO ub"),
            format!("COMMENT ON TABLE {q}.t IS 'kept'"),
            format!("CREATE TABLE {q}.par (k INT, v INT DEFAULT 3) PARTITION BY RANGE (k)"),
            format!("CREATE TABLE {q}.p1 PARTITION OF {q}.par FOR VALUES FROM (0) TO (100)"),
            "CREATE TABLE base (a INT)".to_owned(),
            format!("CREATE TABLE {q}.kid (b INT) INHERITS (base)"),
            format!("INSERT INTO {q}.kid VALUES (1, 2)"),
            format!("ALTER TABLE {q}.kid ENABLE ROW LEVEL SECURITY"),
        ] {
            run_without_session(&engine, &sql);
        }
        // An earlier release recorded no schema for the sequence of a `SERIAL` column.
        c.run(&format!(
            "DELETE FROM nusadb_object_schemas WHERE name = '{user}.t_id_seq'"
        ));
        let before = left_in_catalogs(&mut c, &user);
        for catalog in [
            "nusadb_owners",
            "nusadb_privileges",
            "nusadb_comments",
            "nusadb_column_defaults",
            "nusadb_inheritance",
            "nusadb_partitions",
            "nusadb_rls",
        ] {
            assert!(
                before.iter().any(|row| row.starts_with(catalog)),
                "{catalog}: {before:?}"
            );
        }
        assert!(!left_beside(&mut c, &schema, &user).is_empty());
        (schema, user, before)
    }; // crash: the session never ends.
    let engine = BtreeEngine::open(&path).unwrap();
    let found = purge(&engine);
    assert_eq!(found.cleared, std::slice::from_ref(&schema));
    assert!(
        found.kept.is_empty() && found.unrecorded.is_empty(),
        "{found:?}"
    );
    let mut c = Conn::new(&engine);
    assert_eq!(left_in_catalogs(&mut c, &user), before);
    assert_eq!(left_beside(&mut c, &schema, &user), Vec::<String>::new());
    let q = format!("\"{user}\"");
    c.run(&format!("INSERT INTO {q}.t (v) VALUES ('b')"));
    assert_eq!(
        c.int(&format!("SELECT sum(id * 10 + d) FROM {q}.t")),
        // The new row's id comes after the block of 32 values the log reserved.
        17 + 337
    );
    assert_eq!(c.int(&format!("SELECT count(*) FROM {q}.kid")), 1);
    // The partitioned table still has its partition: a key outside every bound has none.
    let refused = c
        .try_run(&format!("INSERT INTO {q}.par (k) VALUES (500)"))
        .unwrap_err();
    assert_eq!(refused.sqlstate(), "23514", "{refused}");
    // The schema's name is free again for a session.
    assert_eq!(
        nusadb_sql::session_temp_schema_name(&engine, temp_number(&schema)),
        schema
    );
}

/// A process that stops while a session creates a temporary `SERIAL` column leaves the column's
/// sequence behind with no catalog row; it goes with the rest of the dead schema, also when the
/// schema itself was being made by that transaction and so has no record. A sequence left the same
/// way outside a temporary schema stays where it is.
#[test]
fn a_sequence_left_by_an_uncommitted_create_goes_with_its_dead_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("btree.wal");
    let (schema, unrecorded) = {
        let engine = BtreeEngine::open(&path).unwrap();
        let mut c = Conn::new(&engine);
        // The session pins its context, its temporary schema among it, with a first statement.
        c.run("SELECT 1");
        c.run("CREATE TEMP TABLE keep1 (id SERIAL, w TEXT)");
        c.run("INSERT INTO keep1 (w) VALUES ('dead')");
        c.run("GRANT SELECT ON keep1 TO PUBLIC");
        c.run("BEGIN");
        c.run("CREATE TEMP TABLE x (id SERIAL)");
        let mut other = Conn::new(&engine);
        other.run("BEGIN");
        other.run("CREATE TABLE p (id SERIAL)");
        // A session whose first temporary table is not committed: its schema has no record.
        let mut third = Conn::new(&engine);
        third.run("SELECT 1");
        third.run("BEGIN");
        third.run("CREATE TEMP TABLE y (id SERIAL)");
        // A sequence's creation is logged at once and made durable by what is synced after it in
        // the log: here another session's commit, so the crash below finds every creation above.
        let mut fourth = Conn::new(&engine);
        fourth.run("CREATE TABLE later (id INT)");
        let schema = c.session.temp_schema_name();
        let unrecorded = format!("{}.y_id_seq", third.session.temp_schema_name());
        for seq in [
            format!("{schema}.x_id_seq"),
            "p_id_seq".to_owned(),
            unrecorded.clone(),
        ] {
            assert!(engine.lookup_sequence(&seq).unwrap().is_some(), "{seq}");
        }
        std::mem::forget(third);
        std::mem::forget(other);
        std::mem::forget(c);
        (schema, unrecorded)
    }; // crash: no transaction ends.
    let engine = BtreeEngine::open(&path).unwrap();
    assert!(
        engine
            .lookup_sequence(&format!("{schema}.x_id_seq"))
            .unwrap()
            .is_some(),
        "the creation of the sequence is logged outside its transaction"
    );
    let found = purge(&engine);
    assert_eq!(found.cleared, std::slice::from_ref(&schema));
    assert_eq!(found.uncommitted, std::slice::from_ref(&unrecorded));
    assert!(
        found.kept.is_empty() && found.unrecorded.is_empty(),
        "{found:?}"
    );
    assert!(engine.lookup_sequence(&unrecorded).unwrap().is_none());
    for seq in ["x_id_seq", "keep1_id_seq"] {
        assert!(
            engine
                .lookup_sequence(&format!("{schema}.{seq}"))
                .unwrap()
                .is_none(),
            "{seq}"
        );
    }
    let mut c = Conn::new(&engine);
    assert_eq!(left_in_catalogs(&mut c, &schema), Vec::<String>::new());
    // Outside the dead schema nothing is dropped, whatever it looks like.
    assert!(engine.lookup_sequence("p_id_seq").unwrap().is_some());
    assert_eq!(
        nusadb_sql::session_temp_schema_name(&engine, temp_number(&schema)),
        schema
    );
}

/// The sequence of a `SERIAL` column in a schema whose own name holds a dot, which an earlier
/// release recorded no schema for, is that schema's: it is not reported as left behind by a
/// dropped schema, while one whose schema is gone still is.
#[test]
fn an_unfiled_sequence_of_a_schema_named_with_a_dot_is_not_reported() {
    let engine = BtreeEngine::new();
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    engine.create_schema(txn, "nusadb_temp_1.x").unwrap();
    engine.create_schema(txn, "gone").unwrap();
    // A schema whose name begins the dotted key, short of its dot, does not own it.
    engine.create_schema(txn, "go").unwrap();
    engine.commit(txn).unwrap();
    for sql in [
        "CREATE TABLE \"nusadb_temp_1.x\".t (id SERIAL)",
        "CREATE SEQUENCE gone.s",
        // An earlier release recorded no schema for its sequences.
        "DELETE FROM nusadb_object_schemas WHERE name IN ('nusadb_temp_1.x.t_id_seq', 'gone.s')",
    ] {
        run_without_session(&engine, sql);
    }
    assert!(
        engine
            .lookup_sequence("nusadb_temp_1.x.t_id_seq")
            .unwrap()
            .is_some()
    );
    let orphans = || -> Vec<(&str, String)> {
        nusadb_sql::orphaned_schema_objects(&engine)
            .unwrap()
            .into_iter()
            .map(|o| (o.kind, o.name))
            .collect()
    };
    assert_eq!(orphans(), Vec::<(&str, String)>::new());
    let txn = engine
        .begin(nusadb_core::IsolationLevel::default())
        .unwrap();
    let gone = engine.lookup_schema("gone").unwrap().unwrap();
    engine.drop_schema(txn, gone, false).unwrap();
    engine.commit(txn).unwrap();
    assert_eq!(orphans(), [("SEQUENCE", "gone.s".to_owned())]);
}
