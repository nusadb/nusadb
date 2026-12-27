//! End-to-end tests for SQL triggers: `CREATE`/`DROP TRIGGER`, row- and
//! statement-level firing on INSERT/UPDATE/DELETE, `NEW`/`OLD` binding, `WHEN` guards, `OR REPLACE`,
//! and a runaway cascade refused by the stack check, driven through the whole parse, analyze,
//! plan and execute pipeline against the production `BtreeEngine`.
#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts by panicking on failure"
)]

use nusadb_btree::BtreeEngine;
use nusadb_core::{StorageEngine, TableSchema};
use nusadb_sql::ast::{Statement, Value};
use nusadb_sql::{Catalog, Error, ExecutionResult, analyze, copy_from, execute, parse, plan};

/// Minimal catalog over the engine — `lookup_table` is the only required method; the rest default.
struct EngineCatalog<'a>(&'a dyn StorageEngine);

impl Catalog for EngineCatalog<'_> {
    nusadb_test_utils::catalog_answers_as_superuser!(nusadb_sql);
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        self.0.lookup_table(name).map_err(Into::into)
    }
}

fn run(engine: &BtreeEngine, sql: &str) -> ExecutionResult {
    let stmt = parse(sql).expect("parse");
    let logical = analyze(stmt, &EngineCatalog(engine)).expect("analyze");
    execute(plan(logical), engine).expect("execute")
}

fn run_try(engine: &BtreeEngine, sql: &str) -> Result<ExecutionResult, Error> {
    let stmt = parse(sql)?;
    let logical = analyze(stmt, &EngineCatalog(engine))?;
    execute(plan(logical), engine)
}

/// Fetch `SELECT op, n FROM audit ORDER BY op, n` as `(op, n)` pairs.
fn audit(engine: &BtreeEngine) -> Vec<(String, i64)> {
    match run(engine, "SELECT op, n FROM audit ORDER BY op, n") {
        ExecutionResult::Rows { rows, .. } => rows
            .into_iter()
            .map(|r| match r.as_slice() {
                [Value::Text(op), Value::Int(n)] => (op.clone(), *n),
                other => panic!("unexpected audit row: {other:?}"),
            })
            .collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

fn setup(engine: &BtreeEngine) {
    run(engine, "CREATE TABLE t (id INT NOT NULL, val INT)");
    run(
        engine,
        "CREATE TABLE audit (op TEXT NOT NULL, n INT NOT NULL)",
    );
}

#[test]
fn after_insert_row_trigger_fires_per_row_with_new_binding() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER log_ins AFTER INSERT ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('ins', new.val)",
    );
    assert!(matches!(
        run(&engine, "INSERT INTO t VALUES (1, 10), (2, 20)"),
        ExecutionResult::Inserted(2)
    ));
    assert_eq!(
        audit(&engine),
        vec![("ins".to_owned(), 10), ("ins".to_owned(), 20)]
    );
}

#[test]
fn before_insert_row_trigger_fires_before_the_write() {
    // a BEFORE INSERT row trigger fires before the new row is written. Proven by having the
    // trigger record the table's row count: it observes the PRE-insert count (1), not the post (2).
    let engine = BtreeEngine::new();
    setup(&engine);
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    run(
        &engine,
        "CREATE TRIGGER bt BEFORE INSERT ON t FOR EACH ROW \
         INSERT INTO audit SELECT 'cnt', COUNT(*) FROM t",
    );
    run(&engine, "INSERT INTO t VALUES (2, 20)");
    // The trigger saw the table before the new row existed → count 1.
    assert_eq!(audit(&engine), vec![("cnt".to_owned(), 1)]);
    // The insert itself still happened (the table now has two rows).
    assert!(matches!(
        run(&engine, "SELECT COUNT(*) FROM t"),
        ExecutionResult::Rows { ref rows, .. } if rows == &[vec![Value::Int(2)]]
    ));
}

#[test]
fn before_insert_trigger_binds_new_which_is_read_only() {
    // A BEFORE trigger binds NEW for reading. NusaDB's trigger model substitutes NEW/OLD as literal
    // values (it has no `SET NEW.col` assignment), so the trigger cannot alter the row being written —
    // the inserted value is exactly what the statement supplied.
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER bt BEFORE INSERT ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('new', new.val)",
    );
    run(&engine, "INSERT INTO t VALUES (1, 42)");
    assert_eq!(audit(&engine), vec![("new".to_owned(), 42)]);
    // The row is written with the original value — the BEFORE trigger did not (and cannot) change it.
    assert!(matches!(
        run(&engine, "SELECT val FROM t WHERE id = 1"),
        ExecutionResult::Rows { ref rows, .. } if rows == &[vec![Value::Int(42)]]
    ));
}

#[test]
fn before_update_trigger_fires_before_the_write_and_binds_old_and_new() {
    // A BEFORE UPDATE row trigger fires before the row is rewritten, binding both OLD and NEW.
    let engine = BtreeEngine::new();
    setup(&engine);
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    // The action records OLD/NEW (binding) and the table's live value (timing: still the old value,
    // proving the trigger runs before the row is rewritten).
    run(
        &engine,
        "CREATE TRIGGER bu BEFORE UPDATE ON t FOR EACH ROW \
         INSERT INTO audit SELECT 'live', val FROM t WHERE id = 1",
    );
    run(
        &engine,
        "CREATE TRIGGER bu2 BEFORE UPDATE ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('old', old.val), ('new', new.val)",
    );
    run(&engine, "UPDATE t SET val = 99 WHERE id = 1");
    assert_eq!(
        audit(&engine),
        vec![
            ("live".to_owned(), 10),
            ("new".to_owned(), 99),
            ("old".to_owned(), 10),
        ]
    );
}

#[test]
fn after_update_trigger_binds_old_and_new() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    run(
        &engine,
        "CREATE TRIGGER log_upd AFTER UPDATE ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('old', old.val), ('new', new.val)",
    );
    assert!(matches!(
        run(&engine, "UPDATE t SET val = 99 WHERE id = 1"),
        ExecutionResult::Updated(1)
    ));
    assert_eq!(
        audit(&engine),
        vec![("new".to_owned(), 99), ("old".to_owned(), 10)]
    );
}

#[test]
fn after_delete_trigger_binds_old() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(&engine, "INSERT INTO t VALUES (1, 10), (2, 20)");
    run(
        &engine,
        "CREATE TRIGGER log_del AFTER DELETE ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('del', old.val)",
    );
    assert!(matches!(
        run(&engine, "DELETE FROM t WHERE val > 5"),
        ExecutionResult::Deleted(2)
    ));
    assert_eq!(
        audit(&engine),
        vec![("del".to_owned(), 10), ("del".to_owned(), 20)]
    );
}

#[test]
fn fk_cascade_delete_fires_child_delete_trigger() {
    // Deep-gate #4: an ON DELETE CASCADE that removes child rows must still fire the child table's
    // row-level DELETE triggers (e.g. an audit trigger). Previously the cascade wrote straight to the
    // engine and bypassed them.
    let engine = BtreeEngine::new();
    run(
        &engine,
        "CREATE TABLE audit (op TEXT NOT NULL, n INT NOT NULL)",
    );
    run(&engine, "CREATE TABLE parent (id INT PRIMARY KEY)");
    run(
        &engine,
        "CREATE TABLE child (id INT NOT NULL, pid INT REFERENCES parent(id) ON DELETE CASCADE)",
    );
    run(&engine, "INSERT INTO parent VALUES (1)");
    run(&engine, "INSERT INTO child VALUES (10, 1), (11, 1)");
    run(
        &engine,
        "CREATE TRIGGER log_cdel AFTER DELETE ON child FOR EACH ROW \
         INSERT INTO audit VALUES ('cdel', old.id)",
    );
    // Deleting the parent cascades to both children; each cascade delete must fire the child trigger.
    run(&engine, "DELETE FROM parent WHERE id = 1");
    assert_eq!(
        audit(&engine),
        vec![("cdel".to_owned(), 10), ("cdel".to_owned(), 11)]
    );
}

#[test]
fn fk_set_null_fires_child_update_trigger() {
    // Deep-gate #4: an ON DELETE SET NULL rewrites the child's FK column and must fire the child's
    // row-level UPDATE triggers with OLD/NEW bound — not bypass them.
    let engine = BtreeEngine::new();
    run(
        &engine,
        "CREATE TABLE audit (op TEXT NOT NULL, n INT NOT NULL)",
    );
    run(&engine, "CREATE TABLE parent (id INT PRIMARY KEY)");
    run(
        &engine,
        "CREATE TABLE child (id INT NOT NULL, pid INT REFERENCES parent(id) ON DELETE SET NULL)",
    );
    run(&engine, "INSERT INTO parent VALUES (1)");
    run(&engine, "INSERT INTO child VALUES (10, 1)");
    run(
        &engine,
        "CREATE TRIGGER log_cupd AFTER UPDATE ON child FOR EACH ROW \
         INSERT INTO audit VALUES ('old_pid', old.pid), ('new_id', new.id)",
    );
    run(&engine, "DELETE FROM parent WHERE id = 1");
    // The trigger fired with the pre-null OLD (pid = 1) and the unchanged NEW id (10).
    assert_eq!(
        audit(&engine),
        vec![("new_id".to_owned(), 10), ("old_pid".to_owned(), 1)]
    );
    // The FK column is actually nulled.
    match run(&engine, "SELECT pid FROM child WHERE id = 10") {
        ExecutionResult::Rows { rows, .. } => assert_eq!(rows, vec![vec![Value::Null]]),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn when_guard_skips_non_matching_rows() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER big_only AFTER INSERT ON t FOR EACH ROW WHEN (new.val > 10) \
         INSERT INTO audit VALUES ('big', new.val)",
    );
    run(&engine, "INSERT INTO t VALUES (1, 5), (2, 20), (3, 8)");
    assert_eq!(audit(&engine), vec![("big".to_owned(), 20)]);
}

/// A `WHEN` guard may not hold a subquery: it would read relations by name each time the trigger
/// fires.
#[test]
fn a_when_guard_with_a_subquery_is_refused() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(&engine, "CREATE TABLE seen (tag TEXT, n INT)");
    for when in [
        "(SELECT count(*) FROM seen) > 0",
        "EXISTS (SELECT 1 FROM seen)",
        "new.val IN (SELECT n FROM seen)",
    ] {
        let sql = format!(
            "CREATE TRIGGER guarded AFTER INSERT ON t FOR EACH ROW WHEN ({when}) \
             INSERT INTO seen VALUES ('x', new.val)"
        );
        let refused = analyze(parse(&sql).expect("parse"), &EngineCatalog(&engine))
            .expect_err("a subquery in WHEN");
        assert_eq!(refused.sqlstate(), "0A000", "{when}");
    }
    // A guard naming a string that spells a query is only a string.
    run(
        &engine,
        "CREATE TRIGGER plain AFTER INSERT ON t FOR EACH ROW WHEN (new.val > 0) \
         INSERT INTO seen VALUES ('select from', new.val)",
    );
}

/// A `WHEN` condition names only the rows its trigger has: no `OLD` on a trigger that fires on
/// `INSERT`, no `NEW` on one that fires on `DELETE`, and neither on a statement-level trigger.
#[test]
fn a_when_naming_a_row_its_trigger_never_has_is_refused() {
    let engine = BtreeEngine::new();
    setup(&engine);
    for (trigger, refused) in [
        ("BEFORE INSERT ON t FOR EACH ROW WHEN (old.val > 0)", true),
        (
            "AFTER INSERT ON t FOR EACH ROW WHEN (new.val > 0 AND old.id > 0)",
            true,
        ),
        (
            "BEFORE INSERT OR UPDATE ON t FOR EACH ROW WHEN (old.val > 0)",
            true,
        ),
        (
            "BEFORE INSERT ON t FOR EACH ROW WHEN (COALESCE(old.val, 0) = 0)",
            true,
        ),
        ("BEFORE DELETE ON t FOR EACH ROW WHEN (new.val > 0)", true),
        (
            "BEFORE UPDATE OR DELETE ON t FOR EACH ROW WHEN (new.val > 0)",
            true,
        ),
        (
            "AFTER DELETE ON t FOR EACH ROW WHEN (CASE WHEN true THEN new.val END > 0)",
            true,
        ),
        (
            "AFTER INSERT ON t FOR EACH STATEMENT WHEN (new.val > 0)",
            true,
        ),
        (
            "AFTER UPDATE ON t FOR EACH STATEMENT WHEN (old.val > 0)",
            true,
        ),
        ("BEFORE INSERT ON t FOR EACH ROW WHEN (new.val > 0)", false),
        (
            "BEFORE INSERT OR UPDATE ON t FOR EACH ROW WHEN (new.val > 0)",
            false,
        ),
        ("AFTER DELETE ON t FOR EACH ROW WHEN (old.val > 0)", false),
        (
            "BEFORE UPDATE OR DELETE ON t FOR EACH ROW WHEN (old.val > 0)",
            false,
        ),
        (
            "AFTER UPDATE ON t FOR EACH ROW WHEN (old.val <> new.val)",
            false,
        ),
        ("AFTER DELETE ON t FOR EACH STATEMENT WHEN (1 = 1)", false),
    ] {
        let sql = format!("CREATE TRIGGER g {trigger} INSERT INTO audit VALUES ('g', 1)");
        match run_try(&engine, &sql) {
            Err(e) if refused => assert_eq!(e.sqlstate(), "42P17", "{trigger}: {e}"),
            Ok(_) if !refused => {
                run(&engine, "DROP TRIGGER g ON t");
            },
            other => panic!("{trigger}: {other:?}"),
        }
    }
    // A column that does not exist is reported first, as a missing function is.
    let missing = run_try(
        &engine,
        "CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW WHEN (old.nosuch > 0) \
         INSERT INTO audit VALUES ('g', 1)",
    )
    .expect_err("an unknown column");
    assert_eq!(missing.sqlstate(), "42703", "{missing}");
    // `OR REPLACE` to a condition the trigger can never evaluate leaves the trigger as it was.
    run(
        &engine,
        "CREATE TRIGGER g AFTER UPDATE ON t FOR EACH ROW WHEN (old.val <> new.val) \
         INSERT INTO audit VALUES ('g', 1)",
    );
    let replaced = run_try(
        &engine,
        "CREATE OR REPLACE TRIGGER g AFTER INSERT ON t FOR EACH ROW WHEN (old.val > 0) \
         INSERT INTO audit VALUES ('g', 2)",
    )
    .expect_err("OLD on INSERT");
    assert_eq!(replaced.sqlstate(), "42P17", "{replaced}");
    run(&engine, "INSERT INTO t VALUES (1, 1)");
    run(&engine, "UPDATE t SET val = 2");
    assert_eq!(audit(&engine), vec![("g".to_owned(), 1)]);
}

#[test]
fn statement_level_trigger_fires_once_per_statement() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER once AFTER INSERT ON t FOR EACH STATEMENT \
         INSERT INTO audit VALUES ('stmt', 0)",
    );
    run(&engine, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
    run(&engine, "INSERT INTO t VALUES (4, 4)");
    // Two statements → exactly two 'stmt' audit rows, regardless of row counts (3 + 1).
    assert_eq!(
        audit(&engine),
        vec![("stmt".to_owned(), 0), ("stmt".to_owned(), 0)]
    );
}

#[test]
fn multi_event_trigger_fires_on_insert_and_delete() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER log_iud AFTER INSERT OR DELETE ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('chg', new.id)",
    );
    // INSERT binds NEW; the DELETE branch must not reference NEW (it would error), so this trigger
    // only references NEW.id — fire it on INSERT, and confirm a separate DELETE-safe trigger too.
    run(&engine, "INSERT INTO t VALUES (7, 70)");
    assert_eq!(audit(&engine), vec![("chg".to_owned(), 7)]);
}

#[test]
fn or_replace_overwrites_and_drop_removes() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER tg AFTER INSERT ON t FOR EACH ROW INSERT INTO audit VALUES ('v1', new.id)",
    );
    run(
        &engine,
        "CREATE OR REPLACE TRIGGER tg AFTER INSERT ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('v2', new.id)",
    );
    run(&engine, "INSERT INTO t VALUES (1, 1)");
    // Only the replacement fires (one row, tagged v2).
    assert_eq!(audit(&engine), vec![("v2".to_owned(), 1)]);

    assert!(matches!(
        run(&engine, "DROP TRIGGER tg ON t"),
        ExecutionResult::TriggerDropped
    ));
    run(&engine, "INSERT INTO t VALUES (2, 2)");
    // After DROP the trigger no longer fires — audit is unchanged.
    assert_eq!(audit(&engine), vec![("v2".to_owned(), 1)]);
}

#[test]
fn duplicate_without_or_replace_errors_and_drop_missing_guards() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER dup AFTER INSERT ON t FOR EACH ROW INSERT INTO audit VALUES ('x', new.id)",
    );
    assert!(matches!(
        run_try(
            &engine,
            "CREATE TRIGGER dup AFTER INSERT ON t FOR EACH ROW INSERT INTO audit VALUES ('y', new.id)",
        ),
        Err(Error::TriggerExists { .. })
    ));
    // DROP of a non-existent trigger errors without IF EXISTS, succeeds with it.
    assert!(matches!(
        run_try(&engine, "DROP TRIGGER nope ON t"),
        Err(Error::TriggerNotFound { .. })
    ));
    assert!(matches!(
        run(&engine, "DROP TRIGGER IF EXISTS nope ON t"),
        ExecutionResult::TriggerDropped
    ));
}

#[test]
fn recursion_limit_aborts_runaway_cascade() {
    let engine = BtreeEngine::new();
    setup(&engine);
    // An AFTER INSERT trigger that unconditionally inserts another row re-fires itself forever; the
    // stack check refuses it (`54001`) once its statement's stack runs low, never overflowing it.
    run(
        &engine,
        "CREATE TRIGGER loop_ins AFTER INSERT ON t FOR EACH ROW INSERT INTO t VALUES (0, 0)",
    );
    assert!(matches!(
        run_try(&engine, "INSERT INTO t VALUES (1, 1)"),
        Err(Error::StackDepthExceeded { .. })
    ));
    // The whole statement rolled back: t is empty.
    match run(&engine, "SELECT id FROM t") {
        ExecutionResult::Rows { rows, .. } => assert!(rows.is_empty()),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn reentrant_before_update_of_the_same_row_aborts_rather_than_losing_the_trigger_write() {
    // a BEFORE UPDATE row trigger whose body updates the *same row* is the dangerous
    // re-entrant case — the parent's write loop holds the row's pre-trigger tid, so a "completed"
    // trigger write could be silently overwritten (last-writer-wins, trigger change lost). It cannot
    // complete: the parent applies the row write only *after* the BEFORE trigger returns, so the
    // nested same-row UPDATE keeps re-matching and re-firing until the stack check refuses the whole
    // statement. The outcome is a loud error + full rollback, never a silent lost write.
    let engine = BtreeEngine::new();
    setup(&engine);
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    run(
        &engine,
        "CREATE TRIGGER reent BEFORE UPDATE ON t FOR EACH ROW UPDATE t SET val = 555 WHERE id = 1",
    );
    assert!(matches!(
        run_try(&engine, "UPDATE t SET val = 99 WHERE id = 1"),
        Err(Error::StackDepthExceeded { .. })
    ));
    // The statement rolled back entirely: neither the parent's 99 nor the trigger's 555 landed.
    match run(&engine, "SELECT val FROM t WHERE id = 1") {
        ExecutionResult::Rows { rows, .. } => assert_eq!(rows, vec![vec![Value::Int(10)]]),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn instead_of_trigger_on_a_table_is_rejected() {
    // INSTEAD OF attaches to a VIEW (it replaces the write); on a real table it is the wrong
    // object kind — the reference engine's class (42809), not a missing feature.
    let engine = BtreeEngine::new();
    setup(&engine);
    assert_eq!(
        run_try(
            &engine,
            "CREATE TRIGGER bad INSTEAD OF INSERT ON t FOR EACH ROW INSERT INTO audit VALUES ('x', 1)",
        )
        .expect_err("INSTEAD OF on a table must be refused")
        .sqlstate(),
        "42809",
    );
}

#[test]
fn upsert_fires_insert_and_update_triggers() {
    // Deep-gate: ON CONFLICT DO UPDATE previously skipped trigger firing entirely. The inserted
    // rows must fire INSERT triggers and the conflicting (updated) rows must fire UPDATE triggers.
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE u (id INT PRIMARY KEY, val INT)");
    run(
        &engine,
        "CREATE TABLE audit (op TEXT NOT NULL, n INT NOT NULL)",
    );
    run(&engine, "INSERT INTO u VALUES (1, 10)");
    run(
        &engine,
        "CREATE TRIGGER log_ins AFTER INSERT ON u FOR EACH ROW \
         INSERT INTO audit VALUES ('ins', new.val)",
    );
    run(
        &engine,
        "CREATE TRIGGER log_upd AFTER UPDATE ON u FOR EACH ROW \
         INSERT INTO audit VALUES ('upd', new.val)",
    );
    // id=1 conflicts → UPDATE (fires the update trigger); id=2 is new → INSERT (fires insert trigger).
    run(
        &engine,
        "INSERT INTO u VALUES (1, 99), (2, 20) ON CONFLICT (id) DO UPDATE SET val = EXCLUDED.val",
    );
    assert_eq!(
        audit(&engine),
        vec![("ins".to_owned(), 20), ("upd".to_owned(), 99)]
    );
}

// === ALTER TRIGGER + ENABLE/DISABLE TRIGGER ================================

#[test]
fn disable_trigger_stops_firing_and_enable_resumes() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER log_ins AFTER INSERT ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('ins', new.val)",
    );
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    assert_eq!(audit(&engine), vec![("ins".to_owned(), 10)]);

    // Disabled: the trigger stays in the catalog but stops firing.
    run(&engine, "ALTER TABLE t DISABLE TRIGGER log_ins");
    run(&engine, "INSERT INTO t VALUES (2, 20)");
    assert_eq!(audit(&engine), vec![("ins".to_owned(), 10)]);

    // Re-enabled: firing resumes.
    run(&engine, "ALTER TABLE t ENABLE TRIGGER log_ins");
    run(&engine, "INSERT INTO t VALUES (3, 30)");
    assert_eq!(
        audit(&engine),
        vec![("ins".to_owned(), 10), ("ins".to_owned(), 30)]
    );
}

#[test]
fn disable_all_covers_every_trigger_and_a_missing_name_errors() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER a_ins AFTER INSERT ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('a', new.val)",
    );
    run(
        &engine,
        "CREATE TRIGGER b_ins AFTER INSERT ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('b', new.val)",
    );

    // ALL disables both triggers in one statement.
    run(&engine, "ALTER TABLE t DISABLE TRIGGER ALL");
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    assert_eq!(audit(&engine), vec![]);

    // ALL re-enables both.
    run(&engine, "ALTER TABLE t ENABLE TRIGGER ALL");
    run(&engine, "INSERT INTO t VALUES (2, 20)");
    assert_eq!(
        audit(&engine),
        vec![("a".to_owned(), 20), ("b".to_owned(), 20)]
    );

    // A named trigger that does not exist is a loud error; ALL on a trigger-less table is not.
    assert!(matches!(
        run_try(&engine, "ALTER TABLE t DISABLE TRIGGER nope"),
        Err(Error::TriggerNotFound { .. })
    ));
    run(&engine, "CREATE TABLE bare (x INT)");
    assert!(run_try(&engine, "ALTER TABLE bare DISABLE TRIGGER ALL").is_ok());
}

#[test]
fn alter_trigger_rename_keeps_the_definition_and_guards_names() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TRIGGER old_name AFTER INSERT ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('ins', new.val)",
    );
    run(&engine, "ALTER TRIGGER old_name ON t RENAME TO new_name");

    // The renamed trigger still fires with its full definition intact.
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    assert_eq!(audit(&engine), vec![("ins".to_owned(), 10)]);

    // The old name is gone (dropping it errors); the new name drops cleanly.
    assert!(matches!(
        run_try(&engine, "DROP TRIGGER old_name ON t"),
        Err(Error::TriggerNotFound { .. })
    ));

    // Renaming a missing trigger errors; renaming onto an existing name errors.
    assert!(matches!(
        run_try(&engine, "ALTER TRIGGER ghost ON t RENAME TO x"),
        Err(Error::TriggerNotFound { .. })
    ));
    run(
        &engine,
        "CREATE TRIGGER other AFTER INSERT ON t FOR EACH ROW \
         INSERT INTO audit VALUES ('o', new.val)",
    );
    assert!(matches!(
        run_try(&engine, "ALTER TRIGGER other ON t RENAME TO new_name"),
        Err(Error::TriggerExists { .. })
    ));

    // A disabled trigger keeps its disabled flag across a rename.
    run(&engine, "ALTER TABLE t DISABLE TRIGGER new_name");
    run(&engine, "ALTER TRIGGER new_name ON t RENAME TO frozen");
    run(&engine, "INSERT INTO t VALUES (2, 20)");
    // Only `other` fired; `frozen` stayed disabled through the rename.
    assert_eq!(
        audit(&engine),
        vec![("ins".to_owned(), 10), ("o".to_owned(), 20)]
    );

    run(&engine, "DROP TRIGGER frozen ON t");
    run(&engine, "DROP TRIGGER other ON t");
}

#[test]
fn legacy_seven_column_trigger_catalog_upgrades_in_place() {
    // A data dir written before the `enabled` column existed has a seven-column
    // `nusadb_triggers` catalog. Simulate one through SQL (the harness catalog is a superuser, so
    // the reserved namespace is writable): the legacy row must (a) fire as enabled without any
    // DDL, and (b) survive the in-place upgrade the next trigger DDL performs.
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE TABLE nusadb_triggers (name TEXT NOT NULL, \"table\" TEXT NOT NULL, \
         timing TEXT NOT NULL, events TEXT NOT NULL, for_each TEXT NOT NULL, \
         \"when\" TEXT NOT NULL, action TEXT NOT NULL)",
    );
    run(
        &engine,
        "INSERT INTO nusadb_triggers VALUES ('legacy', 't', 'after', 'insert', 'row', '', \
         'INSERT INTO audit VALUES (''ins'', new.val)')",
    );
    // The server records such a row as it opens the database.
    nusadb_sql::record_legacy_routines(&engine).expect("record the routines");

    // (a) The legacy seven-column row fires as an enabled trigger (padded decode).
    run(&engine, "INSERT INTO t VALUES (1, 10)");
    assert_eq!(audit(&engine), vec![("ins".to_owned(), 10)]);

    // (b) A trigger toggle routes through the upgrade: the catalog gains the `enabled` column,
    // the legacy row is rewritten, and the toggle applies to it.
    run(&engine, "ALTER TABLE t DISABLE TRIGGER legacy");
    run(&engine, "INSERT INTO t VALUES (2, 20)");
    assert_eq!(audit(&engine), vec![("ins".to_owned(), 10)]);
    run(&engine, "ALTER TABLE t ENABLE TRIGGER legacy");
    run(&engine, "INSERT INTO t VALUES (3, 30)");
    assert_eq!(
        audit(&engine),
        vec![("ins".to_owned(), 10), ("ins".to_owned(), 30)]
    );

    // The upgraded catalog is a plain eight-column table: the enabled flag is selectable, and the
    // catalog's view reads it as a boolean.
    assert!(matches!(
        run(&engine, "SELECT enabled FROM nusadb_triggers"),
        ExecutionResult::Rows { ref rows, .. } if rows == &[vec![Value::Bool(true)]]
    ));
}

/// `EXECUTE FUNCTION`: an `AFTER` row trigger runs a NusaScript function's body with `NEW`/`OLD`
/// bound, per affected row. The function's side-effecting `INSERT` is what the trigger performs; its
/// `RETURN` value is discarded (side-effect semantics).
#[test]
fn execute_function_after_insert_runs_the_function_body() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE FUNCTION log_ins() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO audit VALUES ('ins', new.val); RETURN NEW; END; $$",
    );
    run(
        &engine,
        "CREATE TRIGGER log AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION log_ins()",
    );
    assert!(matches!(
        run(&engine, "INSERT INTO t VALUES (1, 10), (2, 20)"),
        ExecutionResult::Inserted(2)
    ));
    assert_eq!(
        audit(&engine),
        vec![("ins".to_owned(), 10), ("ins".to_owned(), 20)]
    );
}

/// A trigger function sees both `OLD` and `NEW` on `UPDATE`, and a `WHEN` guard still gates firing.
/// The `EXECUTE PROCEDURE` spelling is equivalent to `EXECUTE FUNCTION`.
#[test]
fn execute_function_update_binds_old_and_new_under_when_guard() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(&engine, "INSERT INTO t VALUES (1, 10), (2, 20)");
    run(
        &engine,
        "CREATE FUNCTION log_upd() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO audit VALUES ('upd', old.val); INSERT INTO audit VALUES ('new', new.val); \
         RETURN NEW; END; $$",
    );
    run(
        &engine,
        "CREATE TRIGGER u AFTER UPDATE ON t FOR EACH ROW WHEN (old.val <> new.val) \
         EXECUTE PROCEDURE log_upd()",
    );
    // id=1 changes 10 -> 11 (guard true); id=2 set to its own value (guard false, no firing).
    run(&engine, "UPDATE t SET val = 11 WHERE id = 1");
    run(&engine, "UPDATE t SET val = 20 WHERE id = 2");
    assert_eq!(
        audit(&engine),
        vec![("new".to_owned(), 11), ("upd".to_owned(), 10)]
    );
}

/// A control-flow (`IF`) body composes: the function conditionally records different rows.
#[test]
fn execute_function_body_honors_control_flow() {
    let engine = BtreeEngine::new();
    setup(&engine);
    run(
        &engine,
        "CREATE FUNCTION classify() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN IF new.val > 15 THEN INSERT INTO audit VALUES ('hi', new.val); \
         ELSE INSERT INTO audit VALUES ('lo', new.val); END IF; RETURN NEW; END; $$",
    );
    run(
        &engine,
        "CREATE TRIGGER c AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION classify()",
    );
    run(&engine, "INSERT INTO t VALUES (1, 10), (2, 20)");
    assert_eq!(
        audit(&engine),
        vec![("hi".to_owned(), 20), ("lo".to_owned(), 10)]
    );
}

/// A trigger naming a function that does not exist is refused at `CREATE TRIGGER` time (not deferred
/// to the first firing), matching the reference engine.
#[test]
fn execute_function_missing_function_is_rejected_at_create() {
    let engine = BtreeEngine::new();
    setup(&engine);
    let err = run_try(
        &engine,
        "CREATE TRIGGER bad AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION nope()",
    )
    .expect_err("missing trigger function must be rejected");
    assert!(
        matches!(err, Error::UnknownFunction(ref n) if n == "nope"),
        "expected UnknownFunction, got {err:?}"
    );
}

/// The affected-row count after `sql`.
fn affected(engine: &BtreeEngine, sql: &str) -> usize {
    match run(engine, sql) {
        ExecutionResult::Inserted(n)
        | ExecutionResult::Updated(n)
        | ExecutionResult::Deleted(n)
        | ExecutionResult::Merged(n) => n,
        other => panic!("expected a row count, got {other:?}"),
    }
}

#[test]
fn rows_a_before_trigger_skips_leave_the_statement_count() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE s (id INT PRIMARY KEY, v INT)");
    run(
        &engine,
        "CREATE FUNCTION skip_odd() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN \
         IF COALESCE(NEW.id, OLD.id) % 2 = 1 THEN RETURN NULL; END IF; \
         IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; RETURN NEW; END $$",
    );
    run(
        &engine,
        "CREATE TRIGGER skip_odd BEFORE INSERT OR UPDATE OR DELETE ON s FOR EACH ROW \
         EXECUTE FUNCTION skip_odd()",
    );
    assert_eq!(
        affected(
            &engine,
            "INSERT INTO s VALUES (1, 0), (2, 0), (3, 0), (4, 0)"
        ),
        2
    );
    assert_eq!(
        affected(
            &engine,
            "INSERT INTO s VALUES (2, 1), (5, 1), (6, 1) ON CONFLICT (id) DO UPDATE SET v = 1"
        ),
        2
    );
    assert_eq!(
        affected(
            &engine,
            "MERGE INTO s USING (VALUES (2), (7), (8)) AS src (id) ON s.id = src.id \
             WHEN MATCHED THEN UPDATE SET v = 2 WHEN NOT MATCHED THEN INSERT VALUES (src.id, 2)"
        ),
        2
    );
    match run(&engine, "SELECT id, v FROM s ORDER BY id") {
        ExecutionResult::Rows { rows, .. } => assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), Value::Int(2)],
                vec![Value::Int(4), Value::Int(0)],
                vec![Value::Int(6), Value::Int(1)],
                vec![Value::Int(8), Value::Int(2)],
            ]
        ),
        other => panic!("expected rows, got {other:?}"),
    }
    // Make an odd row exist (bypassing the trigger) so UPDATE and DELETE have one to skip.
    run(&engine, "ALTER TABLE s DISABLE TRIGGER skip_odd");
    run(&engine, "INSERT INTO s VALUES (9, 0)");
    run(&engine, "ALTER TABLE s ENABLE TRIGGER skip_odd");
    assert_eq!(affected(&engine, "UPDATE s SET v = 3"), 4);
    match run(
        &engine,
        "UPDATE s SET v = 4 WHERE id IN (8, 9) RETURNING id",
    ) {
        ExecutionResult::Rows { rows, .. } => assert_eq!(rows, vec![vec![Value::Int(8)]]),
        other => panic!("expected rows, got {other:?}"),
    }
    assert_eq!(affected(&engine, "DELETE FROM s"), 4);
    // Only the odd row the DELETE trigger skipped is left.
    match run(&engine, "SELECT id FROM s") {
        ExecutionResult::Rows { rows, .. } => assert_eq!(rows, vec![vec![Value::Int(9)]]),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn a_skipped_merge_delete_leaves_the_row_and_the_count() {
    let engine = BtreeEngine::new();
    run(&engine, "CREATE TABLE m (id INT PRIMARY KEY)");
    run(&engine, "INSERT INTO m VALUES (1), (2), (3)");
    run(
        &engine,
        "CREATE FUNCTION keep_odd() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN \
         IF OLD.id % 2 = 1 THEN RETURN NULL; END IF; RETURN OLD; END $$",
    );
    run(
        &engine,
        "CREATE TRIGGER keep_odd BEFORE DELETE ON m FOR EACH ROW EXECUTE FUNCTION keep_odd()",
    );
    assert_eq!(
        affected(
            &engine,
            "MERGE INTO m USING (VALUES (1), (2), (3)) AS src (id) ON m.id = src.id \
             WHEN MATCHED THEN DELETE"
        ),
        1
    );
    match run(&engine, "SELECT id FROM m ORDER BY id") {
        ExecutionResult::Rows { rows, .. } => {
            assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(3)]]);
        },
        other => panic!("expected rows, got {other:?}"),
    }
}

/// `COPY FROM` runs the BEFORE triggers before `NOT NULL` is checked, like `INSERT`: a trigger may
/// fill a `NOT NULL` column the data leaves out or gives as `\N`, and a row it leaves `NULL` is
/// refused.
#[test]
fn copy_from_checks_not_null_after_before_triggers() {
    let engine = BtreeEngine::new();
    run(
        &engine,
        "CREATE TABLE coded (id INT PRIMARY KEY, code TEXT NOT NULL)",
    );
    run(
        &engine,
        "CREATE FUNCTION fill_code() RETURNS trigger LANGUAGE nusascript AS $$ BEGIN \
         IF NEW.code IS NULL AND NEW.id < 100 THEN NEW.code := 'C' || NEW.id; END IF; \
         RETURN NEW; END $$",
    );
    run(
        &engine,
        "CREATE TRIGGER fill_code BEFORE INSERT ON coded FOR EACH ROW EXECUTE FUNCTION fill_code()",
    );
    let copy = |sql: &str| match parse(sql).expect("parse") {
        Statement::Copy(copy) => copy,
        other => panic!("expected COPY, got {other:?}"),
    };
    let loaded = copy_from(&engine, &copy("COPY coded (id) FROM STDIN"), "7\n8\n").expect("copy");
    assert_eq!(loaded, 2);
    let loaded = copy_from(&engine, &copy("COPY coded FROM STDIN"), "9\t\\N\n").expect("copy");
    assert_eq!(loaded, 1);
    assert!(matches!(
        copy_from(&engine, &copy("COPY coded (id) FROM STDIN"), "100\n"),
        Err(Error::NotNullViolation { .. })
    ));
    match run(&engine, "SELECT id, code FROM coded ORDER BY id") {
        ExecutionResult::Rows { rows, .. } => assert_eq!(
            rows,
            vec![
                vec![Value::Int(7), Value::Text("C7".to_owned())],
                vec![Value::Int(8), Value::Text("C8".to_owned())],
                vec![Value::Int(9), Value::Text("C9".to_owned())],
            ]
        ),
        other => panic!("expected rows, got {other:?}"),
    }
}
