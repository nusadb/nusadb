//! Undoing a drop puts the object back exactly as it was: a table with its rows, an index with
//! its entries, a `UNIQUE`, `CHECK` and `FOREIGN KEY` constraint, and a sequence with its counter.
//! The undo entries of a drop keep that state behind a box; this checks a rollback, a rollback to
//! a savepoint and a refused `PREPARE TRANSACTION` each restore it, before and after a restart.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use std::ops::Bound;
use std::path::Path;

use nusadb_btree::BtreeEngine;
use nusadb_core::engine::{
    ColumnDef, ConstraintKind, FkAction, ForeignKeyDef, IndexDef, IndexKind, SequenceDef, TableDef,
};
use nusadb_core::{ColumnType, IndexId, IsolationLevel, StorageEngine, TableId, TxnId};

const RC: IsolationLevel = IsolationLevel::ReadCommitted;

fn table_def(name: &str) -> TableDef {
    TableDef {
        schema: "public".to_owned(),
        name: name.to_owned(),
        columns: vec![ColumnDef {
            name: "v".to_owned(),
            ty: ColumnType::Bytes,
            nullable: false,
        }],
    }
}

fn index_def(name: &str, table: TableId) -> IndexDef {
    IndexDef {
        name: name.to_owned(),
        table,
        columns: vec!["v".to_owned()],
        key_exprs: Vec::new(),
        predicate: None,
        include: Vec::new(),
        kind: IndexKind::BTree,
        unique: false,
    }
}

/// Parent `p` with a primary key, child `c` with a foreign key to it, a check on `c`, an extra
/// index on `c`, a sequence advanced to 3, and a table `gone` with two rows.
fn build(engine: &BtreeEngine) {
    let txn = engine.begin(RC).unwrap();
    let p = engine.create_table(txn, &table_def("p")).unwrap();
    let c = engine.create_table(txn, &table_def("c")).unwrap();
    let gone = engine.create_table(txn, &table_def("gone")).unwrap();
    let pk = engine
        .add_unique_constraint(txn, p, "p_pk", &["v".to_owned()], true, false)
        .unwrap();
    let row = engine.insert(txn, p, b"k").unwrap();
    engine.index_insert(txn, pk, b"k", row).unwrap();
    let fk = engine
        .add_foreign_key(
            txn,
            &ForeignKeyDef {
                name: "c_fk".to_owned(),
                child_table: c,
                child_columns: vec!["v".to_owned()],
                parent_table: p,
                parent_columns: Vec::new(),
                on_delete: FkAction::Restrict,
                on_update: FkAction::Restrict,
            },
        )
        .unwrap();
    let row = engine.insert(txn, c, b"k").unwrap();
    engine.index_insert(txn, fk, b"k", row).unwrap();
    engine
        .add_check_constraint(txn, c, "c_check", b"predicate")
        .unwrap();
    let extra = engine.create_index(txn, &index_def("c_v", c)).unwrap();
    engine.index_insert(txn, extra, b"k", row).unwrap();
    for v in [b"x", b"y"] {
        engine.insert(txn, gone, v).unwrap();
    }
    let seq = engine
        .create_sequence(
            txn,
            &SequenceDef {
                name: "s".to_owned(),
                start: 1,
                increment: 1,
                min_value: 1,
                max_value: 1000,
                cycle: false,
            },
        )
        .unwrap();
    engine.commit(txn).unwrap();
    for _ in 0..3 {
        engine.sequence_next(seq).unwrap();
    }
}

/// Drop every object `build` made, in one transaction, newest dependants first.
fn drop_all(engine: &BtreeEngine, txn: TxnId) {
    let p = engine.lookup_table("p").unwrap().unwrap().id;
    let c = engine.lookup_table("c").unwrap().unwrap().id;
    let gone = engine.lookup_table("gone").unwrap().unwrap().id;
    let extra = engine.lookup_index("c_v").unwrap().unwrap();
    engine.drop_index(txn, extra).unwrap();
    engine.drop_constraint(txn, c, "c_check").unwrap();
    engine.drop_constraint(txn, c, "c_fk").unwrap();
    engine.drop_constraint(txn, p, "p_pk").unwrap();
    engine.drop_table(txn, gone).unwrap();
    let seq = engine.lookup_sequence("s").unwrap().unwrap();
    engine.drop_sequence(txn, seq).unwrap();
}

fn entries(engine: &BtreeEngine, index: IndexId) -> usize {
    let txn = engine.begin(RC).unwrap();
    let mut scan = engine
        .index_scan(txn, index, Bound::Unbounded, Bound::Unbounded)
        .unwrap();
    let mut found = 0;
    while scan.try_next().unwrap().is_some() {
        found += 1;
    }
    drop(scan);
    engine.commit(txn).unwrap();
    found
}

fn rows(engine: &BtreeEngine, table: TableId) -> Vec<Vec<u8>> {
    let txn = engine.begin(RC).unwrap();
    let mut scan = engine.scan(txn, table).unwrap();
    let mut out = Vec::new();
    while let Some((_, tuple)) = scan.try_next().unwrap() {
        out.push(tuple.to_vec());
    }
    drop(scan);
    engine.commit(txn).unwrap();
    out.sort();
    out
}

/// Everything `build` made is there, with its contents, and the sequence goes on from 4.
fn assert_intact(engine: &BtreeEngine) {
    let p = engine.lookup_table("p").unwrap().expect("p").id;
    let c = engine.lookup_table("c").unwrap().expect("c").id;
    let gone = engine.lookup_table("gone").unwrap().expect("gone").id;
    assert_eq!(rows(engine, gone), vec![b"x".to_vec(), b"y".to_vec()]);
    let kinds: Vec<(String, ConstraintKind)> = engine
        .list_constraints(p)
        .unwrap()
        .into_iter()
        .chain(engine.list_constraints(c).unwrap())
        .map(|k| (k.name, k.kind))
        .collect();
    for (name, kind) in [
        ("p_pk", ConstraintKind::PrimaryKey),
        ("c_fk", ConstraintKind::ForeignKey),
        ("c_check", ConstraintKind::Check),
    ] {
        assert!(
            kinds.contains(&(name.to_owned(), kind)),
            "{name} is missing from {kinds:?}"
        );
    }
    let check = engine
        .list_constraints(c)
        .unwrap()
        .into_iter()
        .find(|k| k.name == "c_check")
        .unwrap();
    assert_eq!(check.expr.as_deref(), Some(&b"predicate"[..]));
    assert_eq!(engine.list_foreign_keys(c).unwrap().len(), 1);
    // The indexes answer from their entries again: the extra one and the primary key's.
    for name in ["c_v", "p_pk"] {
        let index = engine.lookup_index(name).unwrap().expect(name);
        assert_eq!(entries(engine, index), 1, "{name}");
    }
    let seq = engine.lookup_sequence("s").unwrap().expect("s");
    assert_eq!(engine.sequence_next(seq).unwrap(), 4);
}

fn check(dir: &Path, undo: impl Fn(&BtreeEngine)) {
    let wal = dir.join("btree.wal");
    let engine = BtreeEngine::open(&wal).unwrap();
    build(&engine);
    undo(&engine);
    assert_intact(&engine);
    drop(engine);
    // The compensations reached the log: a restart rebuilds the same state, with the sequence one
    // further along (the value handed out above).
    let engine = BtreeEngine::open(&wal).unwrap();
    let seq = engine
        .lookup_sequence("s")
        .unwrap()
        .expect("s after restart");
    assert!(engine.sequence_next(seq).unwrap() >= 5);
    let gone = engine.lookup_table("gone").unwrap().expect("gone").id;
    assert_eq!(rows(&engine, gone), vec![b"x".to_vec(), b"y".to_vec()]);
    assert!(engine.lookup_index("c_v").unwrap().is_some());
    assert!(engine.lookup_index("p_pk").unwrap().is_some());
}

#[test]
fn a_rollback_restores_every_dropped_object() {
    let dir = tempfile::tempdir().unwrap();
    check(dir.path(), |engine| {
        let txn = engine.begin(RC).unwrap();
        drop_all(engine, txn);
        assert!(engine.lookup_table("gone").unwrap().is_none());
        engine.rollback(txn).unwrap();
    });
}

#[test]
fn a_rollback_to_a_savepoint_restores_every_dropped_object() {
    let dir = tempfile::tempdir().unwrap();
    check(dir.path(), |engine| {
        let txn = engine.begin(RC).unwrap();
        engine.savepoint(txn, "before").unwrap();
        drop_all(engine, txn);
        engine.rollback_to(txn, "before").unwrap();
        // Still inside the transaction, and the objects are back for it as well.
        assert!(engine.lookup_table("gone").unwrap().is_some());
        engine.commit(txn).unwrap();
    });
}

#[test]
fn a_refused_prepare_leaves_the_drops_to_roll_back() {
    let dir = tempfile::tempdir().unwrap();
    check(dir.path(), |engine| {
        let txn = engine.begin(RC).unwrap();
        drop_all(engine, txn);
        let refused = engine.prepare_transaction(txn, "g", "alice", "db");
        assert!(
            refused.is_err(),
            "a transaction that dropped objects cannot be prepared"
        );
        // The refusal rolled the transaction back: nothing is left prepared or running.
        assert!(engine.list_prepared().unwrap().is_empty());
        assert!(engine.rollback(txn).is_err());
    });
}

#[test]
fn a_committed_drop_stays_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("btree.wal");
    let engine = BtreeEngine::open(&wal).unwrap();
    build(&engine);
    let txn = engine.begin(RC).unwrap();
    drop_all(&engine, txn);
    engine.commit(txn).unwrap();
    drop(engine);
    let engine = BtreeEngine::open(&wal).unwrap();
    assert!(engine.lookup_table("gone").unwrap().is_none());
    assert!(engine.lookup_index("c_v").unwrap().is_none());
    assert!(engine.lookup_sequence("s").unwrap().is_none());
    let c = engine.lookup_table("c").unwrap().unwrap().id;
    assert!(engine.list_constraints(c).unwrap().is_empty());
}
