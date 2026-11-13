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
    let cleared =
        nusadb_sql::purge_dead_temporary_schemas(&engine, &engine.sequence_names().unwrap())
            .unwrap();
    assert_eq!(cleared, std::slice::from_ref(&schema));
    let mut c = Conn::new(&engine);
    assert_eq!(left_in_catalogs(&mut c, &schema), Vec::<String>::new());
    assert!(
        engine
            .lookup_sequence(&format!("{schema}.secret_id_seq"))
            .unwrap()
            .is_none()
    );
    // What is not temporary is untouched, and a second open has nothing to clear.
    assert_eq!(c.int("SELECT count(*) FROM keep"), 1);
    assert_eq!(c.int("SELECT nextval('keep_id_seq')"), 2);
    assert!(
        nusadb_sql::purge_dead_temporary_schemas(&engine, &engine.sequence_names().unwrap())
            .unwrap()
            .is_empty()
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
    let cleared = nusadb_sql::purge_dead_temporary_schemas(&engine, &[]).unwrap();
    assert!(cleared.is_empty(), "{cleared:?}");
    let mut c = Conn::new(&engine);
    assert_eq!(
        c.int("SELECT count(*) FROM nusadb_owners WHERE object = 'nusadb_temp_77.kept'"),
        1
    );
}
