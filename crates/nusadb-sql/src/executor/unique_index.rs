//! `CREATE UNIQUE INDEX ... [NULLS [NOT] DISTINCT] [WHERE pred]`: the SQL side of a unique index
//! that is not the backing index of a `PRIMARY KEY` / `UNIQUE` constraint.
//!
//! # Enforcement
//!
//! Such an index is enforced by the engine itself: every entry goes through `index_insert`, whose
//! uniqueness check and entry write are one atomic step under the index's write latch, against the
//! newest version of every row holding the key (committed or not). Every write path (INSERT, COPY,
//! INSERT ... SELECT, UPDATE, MERGE, upsert, foreign-key cascades, the CREATE INDEX backfill)
//! maintains the index through that call, so a duplicate is refused with `23505` on all of them
//! and two concurrent writers of one key can never both commit, whatever their isolation level:
//! the second one's insert finds the first one's row and fails. A partial index holds only the
//! rows its predicate accepts, so only those rows take part.
//!
//! The engine compares key bytes, and the key encoding gives `NULL` one fixed byte, so two `NULL`
//! keys are equal to it. That is `NULLS NOT DISTINCT`. For the default `NULLS DISTINCT`, an entry
//! whose key holds a `NULL` gets its row's address appended (see [`null_suffix`]), which makes it
//! differ from every other row's entry, so it never conflicts. Scans are unaffected: no equality
//! bound ever holds a `NULL`, and the suffix keeps the entry inside every range its key prefix
//! falls in.
//!
//! # Storage
//!
//! The index catalog has no field for the setting, so `NULLS NOT DISTINCT` is carried in the
//! stored predicate behind a tag (`parser::tag_index_predicate`); [`split_predicate`] reads it back.
//!
//! # `ON CONFLICT`
//!
//! A unique index can be the arbiter of an upsert. `ON CONFLICT (cols)` infers a full unique index
//! over exactly those columns; `ON CONFLICT (cols) WHERE pred` also accepts a partial one whose
//! predicate's conjuncts all appear among `pred`'s ([`infer_arbiter`]). `ON CONFLICT DO NOTHING`
//! skips a row that would collide on any unique index ([`keep_non_conflicting`]).

use super::*;
use crate::planner::TypedExpr;

/// The partial-index predicate of `def` (`None` for a full index) and whether the index is
/// `NULLS NOT DISTINCT`.
pub(super) fn split_predicate(def: &nusadb_core::IndexDef) -> (Option<&str>, bool) {
    crate::parser::untag_index_predicate(def.predicate.as_deref())
}

/// The bytes appended to a `NULLS DISTINCT` unique index entry whose key holds a `NULL`: the row's
/// address, so the entry is unique to its row. A key with no `NULL` is stored as is.
pub(super) fn null_suffix(tid: Tid) -> [u8; 11] {
    let mut out = [0u8; 11];
    // A marker byte above every field tag (`0x00` NULL, `0x01` value), then the address.
    out[0] = 0xFF;
    out[1..9].copy_from_slice(&tid.page.0.to_be_bytes());
    out[9..].copy_from_slice(&tid.slot.0.to_be_bytes());
    out
}

/// The ids of `table`'s constraint-backing indexes. Those are checked by the constraint machinery,
/// not by the engine, and keep their plain key encoding.
pub(super) fn backing_index_ids(
    table: &TableSchema,
    engine: &dyn StorageEngine,
) -> Result<HashSet<nusadb_core::IndexId>, Error> {
    Ok(engine
        .list_constraints(table.id)?
        .into_iter()
        .filter_map(|c| c.index)
        .collect())
}

/// What the write path needs to check one entry of a unique index that backs no constraint.
pub(super) struct Guard {
    /// The index name, for the error.
    pub(super) name: String,
    /// The indexed table (the key locks are taken on it).
    pub(super) table: nusadb_core::TableId,
    /// The table's column types, to decode the rows a probe returns.
    pub(super) types: Vec<ColumnType>,
    /// Whether two `NULL` keys collide.
    pub(super) nulls_not_distinct: bool,
    /// Whether the index was built by an earlier release and reads a `CHAR(n)` column or touches
    /// `json`, so that it may hold an entry in another form than this build computes
    /// (`executor::char_canon`). Always false for an index this release built.
    pub(super) reads_char: bool,
    /// Whether it was built by an earlier release and its predicate reads a `CHAR(n)` column or
    /// touches `json`.
    pub(super) predicate_reads_char: bool,
}

/// The [`Guard`] of index `def` (id `id`) on `table`, or `None` when it is not unique or backs a
/// constraint (whose checks live in the constraint machinery). Its key and predicate are re-read
/// only for an index an earlier release built (the recorded state, cached, is read first).
///
/// # Errors
/// Storage errors reading the record of indexes an earlier release built.
pub(super) fn guard_for(
    def: &nusadb_core::IndexDef,
    id: nusadb_core::IndexId,
    table: &TableSchema,
    backing: &HashSet<nusadb_core::IndexId>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Guard>, Error> {
    if !def.unique || backing.contains(&id) {
        return Ok(None);
    }
    let legacy = super::global_unique::canon_state(engine, txn)?.is_legacy(id);
    Ok(Some(Guard {
        name: def.name.clone(),
        table: table.id,
        types: column_types(table),
        nulls_not_distinct: split_predicate(def).1,
        reads_char: legacy && super::char_canon::may_hold_old_keys(def, table),
        predicate_reads_char: legacy
            && split_predicate(def).0.is_some_and(|sql| {
                crate::analyzer::analyze_check_predicate(sql, table, &dml::EmptyCatalog)
                    .map_or(true, |typed| {
                        super::char_canon::typed_may_hold_old_keys(&typed, table)
                    })
            }),
    }))
}

/// The no-wait key-lock id for `key` of `index`: every writer of the key takes it exclusively and
/// holds it to the end of its transaction, so two transactions writing one key collide at once.
pub(super) fn lock_hash(index: nusadb_core::IndexId, key: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "unique index".hash(&mut hasher);
    index.0.hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

/// The duplicate-key error of unique index `name`, in the engine's wording.
pub(super) fn duplicate(name: &str) -> Error {
    nusadb_core::Error::ConstraintViolation(format!("duplicate key violates unique index {name}"))
        .into()
}

/// One key usable as an `ON CONFLICT` arbiter: a key constraint, or a unique index over plain
/// columns or expressions, optionally partial.
pub(super) struct ArbiterKey {
    /// The key column ordinals, in index order. Empty for an index keyed by expressions.
    pub(super) ordinals: Vec<usize>,
    /// The key expressions of an index keyed by expressions, in index order; empty otherwise.
    pub(super) exprs: Vec<TypedExpr>,
    /// Whether two `NULL` keys collide.
    pub(super) nulls_not_distinct: bool,
    /// The partial-index predicate; a row it does not accept holds no key.
    pub(super) predicate: Option<TypedExpr>,
    /// The unique index the key is, with whether it needs the legacy probe; `None` for a key
    /// constraint.
    pub(super) index: Option<(nusadb_core::IndexId, bool)>,
}

impl ArbiterKey {
    /// An arbiter over a key constraint's columns: a full key, where two `NULL` keys collide only
    /// under `NULLS NOT DISTINCT`, exactly as the constraint itself compares them.
    pub(super) const fn constraint(ordinals: Vec<usize>, nulls_not_distinct: bool) -> Self {
        Self {
            ordinals,
            exprs: Vec::new(),
            nulls_not_distinct,
            predicate: None,
            index: None,
        }
    }

    /// `row`'s key under this arbiter, or `None` when the row takes no part in it.
    pub(super) fn key(&self, row: &Row) -> Result<Option<Vec<ast::Value>>, Error> {
        if let Some(predicate) = &self.predicate
            && !matches!(eval::eval(predicate, row)?, ast::Value::Bool(true))
        {
            return Ok(None);
        }
        if self.exprs.is_empty() {
            return Ok(dml::unique_key(
                row,
                &self.ordinals,
                self.nulls_not_distinct,
            ));
        }
        let key = self
            .exprs
            .iter()
            .map(|e| eval::eval(e, row))
            .collect::<Result<Vec<_>, _>>()?;
        if !self.nulls_not_distinct && key.iter().any(|v| matches!(v, ast::Value::Null)) {
            return Ok(None);
        }
        Ok(Some(key))
    }
}

/// `table`'s unique indexes that back no constraint, over plain columns or expressions, with their
/// definitions.
fn user_unique_indexes(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(nusadb_core::IndexDef, nusadb_core::IndexId, ArbiterKey)>, Error> {
    let defs: Vec<_> = engine
        .list_indexes_as_of(txn, table.id)?
        .into_iter()
        .filter(|d| d.unique)
        .collect();
    if defs.is_empty() {
        return Ok(Vec::new());
    }
    let backing = backing_index_ids(table, engine)?;
    let mut out = Vec::new();
    for def in defs {
        let Some(id) = engine.lookup_table_index(def.table, &def.name)? else {
            continue;
        };
        if backing.contains(&id) {
            continue;
        }
        let (predicate_sql, nulls_not_distinct) = split_predicate(&def);
        let predicate = match predicate_sql {
            Some(sql) => {
                match crate::analyzer::analyze_check_predicate(sql, table, &dml::EmptyCatalog) {
                    Ok(typed) => Some(typed),
                    // An index whose predicate no longer analyzes is not maintained either.
                    Err(_) => continue,
                }
            },
            None => None,
        };
        // An index keyed by expressions holds every key part as an expression, plain columns too.
        let (ordinals, exprs) = if def.key_exprs.is_empty() {
            let Ok(ordinals) = dml::constraint_ordinals(table, &def.columns) else {
                continue;
            };
            (ordinals, Vec::new())
        } else {
            let exprs: Result<Vec<_>, _> = def
                .key_exprs
                .iter()
                .map(|sql| crate::analyzer::analyze_index_key_expr(sql, table, &dml::EmptyCatalog))
                .collect();
            // An index whose key no longer analyzes is not maintained either.
            let Ok(exprs) = exprs else {
                continue;
            };
            (Vec::new(), exprs)
        };
        let legacy = super::char_canon::needs_legacy_probe(engine, txn, id, &def, table)?;
        let key = ArbiterKey {
            ordinals,
            exprs,
            nulls_not_distinct,
            predicate,
            index: Some((id, legacy)),
        };
        out.push((def, id, key));
    }
    Ok(out)
}

/// The unique index an `ON CONFLICT (cols) [WHERE pred]` target names: one over exactly `wanted`
/// (the target's column ordinals, in any order) whose predicate, if it has one, is implied by
/// `inference` (each of its conjuncts is one of `inference`'s). `None` when no index qualifies.
pub(super) fn infer_arbiter(
    table: &TableSchema,
    wanted: &[usize],
    inference: Option<&str>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<ArbiterKey>, Error> {
    let mut wanted = wanted.to_vec();
    wanted.sort_unstable();
    let given = inference
        .map(crate::parser::predicate_conjuncts)
        .transpose()?
        .unwrap_or_default();
    // A full index wins over a partial one, as it covers every row.
    let mut partial = None;
    for (def, _, key) in user_unique_indexes(table, engine, txn)? {
        // A target names columns, never an index keyed by expressions.
        if !key.exprs.is_empty() {
            continue;
        }
        let mut got = key.ordinals.clone();
        got.sort_unstable();
        if got != wanted {
            continue;
        }
        match split_predicate(&def).0 {
            None => return Ok(Some(key)),
            Some(sql) if partial.is_none() => {
                let needed = crate::parser::predicate_conjuncts(sql)?;
                if needed.iter().all(|c| given.contains(c)) {
                    partial = Some(key);
                }
            },
            Some(_) => {},
        }
    }
    Ok(partial)
}

/// `ON CONFLICT DO NOTHING`: drop the rows of `rows` that would collide on a unique index (with a
/// row already in the table, or with an earlier kept row), keeping the first of a colliding set.
/// Each key is probed through its index, reading the latest committed rows plus this transaction's
/// own, the state the write's own check sees; a key found free is locked as the write locks it and
/// probed again.
///
/// A key held by a row the statement's snapshot does not show was committed after the snapshot was
/// taken. Under `READ COMMITTED` the row is skipped, as one the snapshot showed would be; a
/// transaction that reads one snapshot for its whole life cannot act on a row it does not see, and
/// fails with `40001`, as it does for a key constraint.
pub(super) fn keep_non_conflicting(
    table: &TableSchema,
    rows: Vec<Row>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    let indexes = user_unique_indexes(table, engine, txn)?;
    if indexes.is_empty() || rows.is_empty() {
        return Ok(rows);
    }
    dml::after_conflict_snapshot();
    let types = column_types(table);
    let one_snapshot = dml::reads_one_snapshot(engine, txn);
    // A key some row holds: under one snapshot, the snapshot must show such a row.
    let skip_held = |index: &ArbiterKey, encoded: &[u8], key: &[ast::Value]| {
        if one_snapshot && !seen_by_snapshot(table, index, encoded, key, &types, engine, txn)? {
            return Err(Error::from(nusadb_core::Error::SerializationConflict {
                txn,
            }));
        }
        Ok(())
    };
    // Per index, the encoded keys of the rows kept so far.
    let mut kept_keys: Vec<HashSet<Vec<u8>>> = vec![HashSet::new(); indexes.len()];
    let mut kept = Vec::with_capacity(rows.len());
    'rows: for row in rows {
        let mut keys = Vec::with_capacity(indexes.len());
        for ((_, id, index), taken) in indexes.iter().zip(&kept_keys) {
            let Some(key) = index.key(&row)? else {
                keys.push(None);
                continue;
            };
            let encoded = index_key::encode_index_key(&key)?;
            if taken.contains(&encoded) {
                continue 'rows;
            }
            let held = |engine: &dyn StorageEngine| -> Result<bool, Error> {
                held_by_any(table, *id, index, &encoded, &key, &types, engine, txn)
            };
            if held(engine)? {
                skip_held(index, &encoded, &key)?;
                continue 'rows;
            }
            // The key looks free: lock it as the insert will, then read again. A writer of the key
            // that has not finished makes this statement fail with `40001` (locks do not wait), and
            // one that committed since the first read is seen now, so the row is skipped here
            // instead of failing on the index's duplicate check.
            engine.lock_key(
                txn,
                table.id,
                lock_hash(*id, &encoded),
                nusadb_core::engine::RowLockMode::Exclusive,
            )?;
            if held(engine)? {
                skip_held(index, &encoded, &key)?;
                continue 'rows;
            }
            keys.push(Some(encoded));
        }
        for (key, taken) in keys.into_iter().zip(&mut kept_keys) {
            if let Some(key) = key {
                taken.insert(key);
            }
        }
        kept.push(row);
    }
    Ok(kept)
}

/// An upsert's rows to insert, whose `arbiter` key (unique index `id`) its snapshot holds for no
/// row: when another transaction committed one of those keys after the snapshot was taken, the
/// insert would fail with a duplicate key on the statement's own arbiter, and the row to update is
/// one the statement cannot see. That is a serialization failure (`40001`), as for a key constraint.
///
/// Every key is first locked as the insert locks it, so a writer of the key that has not finished
/// makes this statement fail with `40001` (locks do not wait), and once the lock is held no other
/// transaction can commit the key; the index is then read for the latest committed rows.
pub(super) fn refuse_keys_committed_since(
    table: &TableSchema,
    id: nusadb_core::IndexId,
    arbiter: &ArbiterKey,
    inserts: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let mut keys = Vec::with_capacity(inserts.len());
    for row in inserts {
        let Some(key) = arbiter.key(row)? else {
            continue;
        };
        let encoded = index_key::encode_index_key(&key)?;
        engine.lock_key(
            txn,
            table.id,
            lock_hash(id, &encoded),
            nusadb_core::engine::RowLockMode::Exclusive,
        )?;
        keys.push((key, encoded));
    }
    let types = column_types(table);
    for (key, encoded) in &keys {
        if held_by_any(table, id, arbiter, encoded, key, &types, engine, txn)? {
            return Err(nusadb_core::Error::SerializationConflict { txn }.into());
        }
    }
    Ok(())
}

/// Whether a live row holds `key` (encoded `encoded`) in unique index `id`, reading the latest
/// committed rows plus this transaction's own: [`held_by_a_row`], or its legacy form for an index
/// that needs it.
#[expect(
    clippy::too_many_arguments,
    reason = "the probe's inputs, each already at hand at both call sites"
)]
fn held_by_any(
    table: &TableSchema,
    id: nusadb_core::IndexId,
    index: &ArbiterKey,
    encoded: &[u8],
    key: &[ast::Value],
    types: &[ColumnType],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    if index.index.is_some_and(|(_, legacy)| legacy) {
        held_by_a_row_legacy(table, id, index, key, types, engine, txn)
    } else {
        held_by_a_row(id, index, encoded, key, types, engine, txn)
    }
}

/// Whether the statement's snapshot shows a row holding `key` (encoded `encoded`) under `index`.
/// The index is read through the snapshot; an index that needs the legacy probe may hold the key
/// under another spelling, so the table is read instead.
fn seen_by_snapshot(
    table: &TableSchema,
    index: &ArbiterKey,
    encoded: &[u8],
    key: &[ast::Value],
    types: &[ColumnType],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    let holds = |row: &Row| -> Result<bool, Error> {
        Ok(index.key(row)?.is_some_and(|k| dml::unique_key_eq(&k, key)))
    };
    if let Some((id, false)) = index.index {
        let mut scan = engine.index_scan(
            txn,
            id,
            std::ops::Bound::Included(encoded.to_vec()),
            std::ops::Bound::Included(encoded.to_vec()),
        )?;
        while let Some((_, tuple)) = scan.try_next()? {
            if holds(&row::decode(&tuple, types)?)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    for row in scan_rows(table, engine, txn)? {
        if holds(&row)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// [`held_by_a_row`] for an index an earlier release built over a `CHAR(n)` column, whose entries
/// may hold a value with trailing blanks: every spelling of a plain-column key is probed, and a
/// partial index whose predicate reads such a column is matched against the table's keys, read
/// once per statement.
fn held_by_a_row_legacy(
    table: &TableSchema,
    id: nusadb_core::IndexId,
    index: &ArbiterKey,
    key: &[ast::Value],
    types: &[ColumnType],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    let holds = |row: &Row| -> Result<bool, Error> {
        Ok(index.key(row)?.is_some_and(|k| dml::unique_key_eq(&k, key)))
    };
    // An index keyed by expressions: its entries may follow an expression over the padded value,
    // so the table's rows are matched instead.
    if !index.exprs.is_empty() {
        for row in scan_rows_committed(table, engine, txn)? {
            if holds(&row)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let predicate_reads_char = index
        .predicate
        .as_ref()
        .is_some_and(|p| super::char_canon::typed_may_hold_old_keys(p, table));
    if !predicate_reads_char {
        // The key's spellings, each row read checked against the key and the predicate.
        let key_types = dml::ordinal_types(table, &index.ordinals);
        for (_, tuple) in super::global_unique::key_entries(engine, txn, id, key, &key_types)? {
            if holds(&row::decode(&tuple, types)?)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    // A predicate over a CHAR column: entries an earlier release wrote may follow the predicate as it
    // read the padded value. A row written since has a canonical entry; the others are matched
    // against the statement's map of the table's keys.
    let encoded = index_key::encode_index_key(key)?;
    if held_by_a_row(id, index, &encoded, key, types, engine, txn)? {
        return Ok(true);
    }
    let key_of = |row: &Row| -> Result<Option<Vec<u8>>, Error> {
        index
            .key(row)?
            .map(|k| index_key::encode_index_key(&k))
            .transpose()
    };
    super::global_unique::legacy_key_held(
        engine,
        txn,
        id,
        table.id,
        types,
        &encoded,
        None,
        &key_of,
        &|_, row| holds(row),
    )
}

/// Whether a live row already holds `key` (encoded `encoded`) in unique index `id`.
fn held_by_a_row(
    id: nusadb_core::IndexId,
    index: &ArbiterKey,
    encoded: &[u8],
    key: &[ast::Value],
    types: &[ColumnType],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    let mut scan = engine.index_scan_committed(
        txn,
        id,
        std::ops::Bound::Included(encoded.to_vec()),
        std::ops::Bound::Included(encoded.to_vec()),
    )?;
    while let Some((_, tuple)) = scan.try_next()? {
        // The entry may belong to an older version of the row: count it only when the version the
        // probe sees still holds the key.
        let row = row::decode(&tuple, types)?;
        if index
            .key(&row)?
            .is_some_and(|k| dml::unique_key_eq(&k, key))
        {
            return Ok(true);
        }
    }
    Ok(false)
}
