//! `CREATE INDEX ... USING gin`, `gist` or `spgist` builds the B-tree, which serves equality, range
//! and order comparisons on the whole key value only. Creating one says so in a notice, so an
//! index on a `jsonb` column does not look like it serves `@>`; the B-tree and the other methods
//! create no such notice.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "integration test harness asserts by panicking on failure"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::notice::Notice;
use nusadb_sql::{Catalog, Error, Session, analyze, parse, plan};

struct EngineCatalog<'a>(&'a dyn StorageEngine);

impl Catalog for EngineCatalog<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        self.0.lookup_table(name).map_err(Into::into)
    }
}

/// The notices `sql` leaves in `session`.
fn notices(engine: &BtreeEngine, session: &mut Session<'_>, sql: &str) -> Vec<Notice> {
    let _ = session.take_notices();
    let logical = analyze(parse(sql).expect("parse"), &EngineCatalog(engine)).expect("analyze");
    session.execute(plan(logical)).expect(sql);
    session.take_notices()
}

#[test]
fn a_method_built_as_the_btree_says_what_it_serves() {
    let engine = BtreeEngine::new();
    let mut session = Session::new(&engine);
    notices(
        &engine,
        &mut session,
        "CREATE TABLE docs (id INT PRIMARY KEY, body JSONB, tag TEXT)",
    );
    for method in ["gin", "gist", "spgist"] {
        let got = notices(
            &engine,
            &mut session,
            &format!("CREATE INDEX docs_{method} ON docs USING {method} (tag)"),
        );
        assert_eq!(got.len(), 1, "{method}: {got:?}");
        let message = &got[0].message;
        assert!(
            message.contains(&format!("\"docs_{method}\" is built as a btree index"))
                && message.contains(&format!("USING {method} is recorded"))
                && message.contains("not @>"),
            "{method}: {message}"
        );
    }
    for sql in [
        "CREATE INDEX docs_b ON docs USING btree (tag)",
        "CREATE INDEX docs_h ON docs USING hash (tag)",
        "CREATE INDEX docs_plain ON docs (id, tag)",
    ] {
        let got = notices(&engine, &mut session, sql);
        assert!(got.is_empty(), "{sql}: {got:?}");
    }
}
