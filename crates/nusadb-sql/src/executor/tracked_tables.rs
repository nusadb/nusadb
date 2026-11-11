//! Following one table by identity across the statements that change its id or its name.
//!
//! A table is known by its id while it lives, under whatever name it has: a rename keeps the id.
//! `TRUNCATE` does not, since it empties a table by rebuilding it under a new id. A caller that has
//! to act on a particular table later (a temporary table's `ON COMMIT DELETE ROWS`, run at the end
//! of every transaction of its session) tracks it here and gets a token. A truncation adds the new
//! id to every token that holds the old one, and the old id stays too, since a rollback of the
//! truncation brings the old table back. Ids are never reused, so whichever of a token's ids a
//! transaction sees is the table; when none is, the table was dropped.
//!
//! The cost for a statement that tracks nothing is one atomic load per truncation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use nusadb_core::{StorageEngine, TableId, TableSchema, TxnId};

use crate::error::Error;

/// Per token: the engine, and the ids the table has had, oldest first.
type Tracked = HashMap<u64, (usize, Vec<TableId>)>;

/// The tracked tables.
static TRACKED: Mutex<Option<Tracked>> = Mutex::new(None);

/// How many tokens are tracked, so a truncation with none costs one load.
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// The next token.
static NEXT: AtomicU64 = AtomicU64::new(1);

/// The key an engine's tables are tracked under: its address, stable while its sessions run.
fn engine_key(engine: &dyn StorageEngine) -> usize {
    std::ptr::from_ref(engine).cast::<()>().addr()
}

/// Track table `table` of `engine`; the token names it from now on.
#[must_use]
pub fn track(engine: &dyn StorageEngine, table: TableId) -> u64 {
    let token = NEXT.fetch_add(1, Ordering::Relaxed);
    TRACKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(token, (engine_key(engine), vec![table]));
    COUNT.fetch_add(1, Ordering::AcqRel);
    token
}

/// Stop tracking `token`.
pub fn untrack(token: u64) {
    let removed = TRACKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .and_then(|tracked| tracked.remove(&token));
    if removed.is_some() {
        COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The table `token` names as `txn` sees it, or `None` when it is gone (or `token` is not
/// tracked). The ids it no longer has are forgotten.
///
/// # Errors
/// Propagates storage errors.
pub fn resolve(
    engine: &dyn StorageEngine,
    txn: TxnId,
    token: u64,
) -> Result<Option<TableSchema>, Error> {
    let ids = TRACKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|tracked| tracked.get(&token))
        .map(|(_, ids)| ids.clone())
        .unwrap_or_default();
    for &id in ids.iter().rev() {
        if let Some(table) = engine.lookup_table_by_id_as_of(txn, id)? {
            if let Some((_, held)) = TRACKED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
                .and_then(|tracked| tracked.get_mut(&token))
            {
                held.retain(|&other| other >= id);
            }
            return Ok(Some(table));
        }
    }
    Ok(None)
}

/// A truncation rebuilt table `old` of `engine` as `new`: every token holding `old` holds `new`
/// too.
pub(super) fn renumbered(engine: &dyn StorageEngine, old: TableId, new: TableId) {
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let key = engine_key(engine);
    if let Some(tracked) = TRACKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
    {
        for (at, ids) in tracked.values_mut() {
            if *at == key && ids.contains(&old) && !ids.contains(&new) {
                ids.push(new);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use nusadb_btree::BtreeEngine;
    use nusadb_core::IsolationLevel;
    use nusadb_core::engine::{ColumnDef, ColumnType, TableDef};

    use super::*;

    fn def(name: &str) -> TableDef {
        TableDef {
            schema: "public".to_owned(),
            name: name.to_owned(),
            columns: vec![ColumnDef {
                name: "a".to_owned(),
                ty: ColumnType::Int,
                nullable: true,
            }],
        }
    }

    #[test]
    fn a_table_is_followed_across_a_rebuild_and_lost_when_dropped() {
        let engine = BtreeEngine::new();
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        let first = engine.create_table(txn, &def("t")).unwrap();
        engine.commit(txn).unwrap();
        let token = track(&engine, first);
        // Rebuilt under a new id, as a truncation does.
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        engine.drop_table(txn, first).unwrap();
        let second = engine.create_table(txn, &def("t")).unwrap();
        renumbered(&engine, first, second);
        engine.commit(txn).unwrap();
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        assert_eq!(
            resolve(&engine, txn, token).unwrap().map(|t| t.id),
            Some(second)
        );
        engine.rollback(txn).unwrap();
        // A table that merely takes the name later is not it.
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        engine.drop_table(txn, second).unwrap();
        engine.create_table(txn, &def("t")).unwrap();
        engine.commit(txn).unwrap();
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        assert!(resolve(&engine, txn, token).unwrap().is_none());
        engine.rollback(txn).unwrap();
        untrack(token);
        assert!(
            TRACKED
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|t| !t.contains_key(&token))
        );
    }

    #[test]
    fn a_rolled_back_rebuild_leaves_the_table_found() {
        let engine = BtreeEngine::new();
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        let first = engine.create_table(txn, &def("u")).unwrap();
        engine.commit(txn).unwrap();
        let token = track(&engine, first);
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        engine.drop_table(txn, first).unwrap();
        let second = engine.create_table(txn, &def("u")).unwrap();
        renumbered(&engine, first, second);
        engine.rollback(txn).unwrap();
        let txn = engine.begin(IsolationLevel::default()).unwrap();
        assert_eq!(
            resolve(&engine, txn, token).unwrap().map(|t| t.id),
            Some(first)
        );
        engine.rollback(txn).unwrap();
        untrack(token);
    }
}
