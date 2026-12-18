//! Regression over the `COPY` path: a bulk-loaded row whose value's text form differs from
//! the column type (an integer `45` into a `NUMERIC` column) must be found through an index on that
//! column, not silently missed. COPY shares the insert path that adopts the column type before
//! indexing, so this guards the same fix as `slt/p1_ddl/index_type_coercion.slt` does for `INSERT`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test outside a #[cfg(test)] module"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::ast::{Statement, Value};
use nusadb_sql::{Catalog, ExecutionResult, IndexInfo, Session, analyze, copy_from, parse, plan};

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
}

fn exec(session: &mut Session, engine: &dyn StorageEngine, sql: &str) {
    let stmt = parse(sql).expect("parse");
    let logical = analyze(stmt, &EngineCatalog(engine)).expect("analyze");
    session.execute(plan(logical)).expect("execute");
}

fn ids_where(session: &mut Session, engine: &dyn StorageEngine, sql: &str) -> Vec<i64> {
    let stmt = parse(sql).expect("parse");
    let logical = analyze(stmt, &EngineCatalog(engine)).expect("analyze");
    match session.execute(plan(logical)).expect("execute") {
        ExecutionResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| match r.first() {
                Some(Value::Int(v)) => *v,
                other => panic!("expected int id, got {other:?}"),
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn copy_loaded_numeric_rows_are_found_through_the_index() {
    let engine = BtreeEngine::new();
    let mut session = Session::new(&engine);
    exec(
        &mut session,
        &engine,
        "CREATE TABLE ix (id INT, v NUMERIC(12,2))",
    );
    exec(&mut session, &engine, "CREATE INDEX ix_v ON ix (v)");

    // Bulk-load two rows whose numeric column arrives as the bare integer text `45`.
    let Statement::Copy(copy) = parse("COPY ix FROM STDIN").expect("parse copy") else {
        panic!("expected COPY");
    };
    let n = copy_from(&engine, &copy, "1\t45\n2\t45\n").expect("copy");
    assert_eq!(n, 2, "two rows loaded");

    // Both must be found through the index (WHERE v = 45 plans as an IndexScan on ix_v) and match
    // the sequential scan — the bug returned zero here.
    let mut via_index = ids_where(
        &mut session,
        &engine,
        "SELECT id FROM ix WHERE v = 45 ORDER BY id",
    );
    let mut via_seq = ids_where(
        &mut session,
        &engine,
        "SELECT id FROM ix WHERE v + 0 = 45 ORDER BY id",
    );
    via_index.sort_unstable();
    via_seq.sort_unstable();
    assert_eq!(
        via_index,
        vec![1, 2],
        "index scan must find both COPY-loaded rows"
    );
    assert_eq!(via_index, via_seq, "index and sequential scan must agree");
}

/// A generated column computed from a column of a type written as a string sees the value as it is
/// stored when the row is loaded by `COPY`: a range as its canonical form, an `INET` host with its
/// prefix length.
#[test]
fn copy_computes_generated_columns_from_stored_values() {
    let engine = BtreeEngine::new();
    let mut session = Session::new(&engine);
    exec(
        &mut session,
        &engine,
        "CREATE TABLE g (id INT, r INT4RANGE, ip INET, \
         t TEXT GENERATED ALWAYS AS (r) STORED, u TEXT GENERATED ALWAYS AS (ip) STORED)",
    );
    let Statement::Copy(copy) = parse("COPY g (id, r, ip) FROM STDIN").expect("parse copy") else {
        panic!("expected COPY");
    };
    let n = copy_from(&engine, &copy, "1\t[1,5]\t10.0.0.1\n").expect("copy");
    assert_eq!(n, 1);
    let stmt = parse("SELECT t, u FROM g").expect("parse");
    let logical = analyze(stmt, &EngineCatalog(&engine)).expect("analyze");
    match session.execute(plan(logical)).expect("execute") {
        ExecutionResult::Rows { rows, .. } => assert_eq!(
            rows,
            vec![vec![
                Value::Text("[1,6)".to_owned()),
                Value::Text("10.0.0.1/32".to_owned()),
            ]]
        ),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// `COPY` stores an array column's elements as the declared element type: a `NUMERIC(5, 2)[]`
/// element is rounded to two places, and an `INTEGER[]` element out of range refuses the load.
#[test]
fn copy_fits_array_elements_to_the_declared_type() {
    let engine = BtreeEngine::new();
    let mut session = Session::new(&engine);
    exec(
        &mut session,
        &engine,
        "CREATE TABLE a (id INT, ia INT[], na NUMERIC(5,2)[])",
    );
    let Statement::Copy(copy) = parse("COPY a FROM STDIN").expect("parse copy") else {
        panic!("expected COPY");
    };
    let n = copy_from(&engine, &copy, "1\t{1,2}\t{1.2345}\n").expect("copy");
    assert_eq!(n, 1);
    let err = copy_from(&engine, &copy, "2\t{9000000000}\t{1}\n").expect_err("out of range");
    assert_eq!(err.sqlstate(), "22003", "{err}");
    let stmt = parse("SELECT CAST(na AS TEXT) FROM a").expect("parse");
    let logical = analyze(stmt, &EngineCatalog(&engine)).expect("analyze");
    match session.execute(plan(logical)).expect("execute") {
        ExecutionResult::Rows { rows, .. } => {
            assert_eq!(rows, vec![vec![Value::Text("{1.23}".to_owned())]]);
        },
        other => panic!("expected rows, got {other:?}"),
    }
}

/// What `COPY ... TO` writes for a `BIGINT[]` column loads back with `COPY ... FROM`: an element
/// past 32 bits is kept, while a `SMALLINT[]` element past 16 bits still refuses the load.
#[test]
fn copy_loads_bigint_array_elements_past_32_bits() {
    let engine = BtreeEngine::new();
    let mut session = Session::new(&engine);
    exec(
        &mut session,
        &engine,
        "CREATE TABLE b (id INT, ba BIGINT[], sa SMALLINT[])",
    );
    let Statement::Copy(copy) = parse("COPY b FROM STDIN").expect("parse copy") else {
        panic!("expected COPY");
    };
    let n = copy_from(
        &engine,
        &copy,
        "1\t{2147483648,-9223372036854775808}\t{1}\n",
    )
    .expect("copy");
    assert_eq!(n, 1);
    let err = copy_from(&engine, &copy, "2\t{1}\t{40000}\n").expect_err("out of range");
    assert_eq!(err.sqlstate(), "22003", "{err}");
    let stmt = parse("SELECT CAST(ba AS TEXT) FROM b").expect("parse");
    let logical = analyze(stmt, &EngineCatalog(&engine)).expect("analyze");
    match session.execute(plan(logical)).expect("execute") {
        ExecutionResult::Rows { rows, .. } => {
            assert_eq!(
                rows,
                vec![vec![Value::Text(
                    "{2147483648,-9223372036854775808}".to_owned()
                )]]
            );
        },
        other => panic!("expected rows, got {other:?}"),
    }
}

/// An integer array column of the first table of a data directory, as an early release left it
/// with no element check, reports the 64-bit elements it holds: the table holds the first table id,
/// and the id is no test of whether a relation is a table.
#[test]
fn the_first_table_reports_its_bigint_array_column() {
    use nusadb_core::engine::{ArrayElem, ColumnDef, ColumnType, IsolationLevel, TableDef};
    let engine = BtreeEngine::new();
    let txn = engine.begin(IsolationLevel::default()).expect("begin");
    let id = engine
        .create_table(
            txn,
            &TableDef {
                schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
                name: "first".to_owned(),
                columns: vec![ColumnDef {
                    name: "ba".to_owned(),
                    ty: ColumnType::Array(ArrayElem::Int),
                    nullable: true,
                }],
            },
        )
        .expect("create");
    engine.commit(txn).expect("commit");
    assert_eq!(id.0, 0, "the first table of a fresh engine");
    let mut session = Session::new(&engine);
    for sql in [
        "SELECT udt_name FROM information_schema.columns WHERE table_name = 'first'",
        "SHOW COLUMNS FROM first",
    ] {
        let stmt = parse(sql).expect("parse");
        let logical = analyze(stmt, &EngineCatalog(&engine)).expect("analyze");
        match session.execute(plan(logical)).expect("execute") {
            ExecutionResult::Rows { rows, .. } => {
                let text = format!("{rows:?}");
                assert!(
                    text.contains("_int8") || text.contains("BIGINT[]"),
                    "{sql}: {text}"
                );
            },
            other => panic!("expected rows, got {other:?}"),
        }
    }
}
