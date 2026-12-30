//! DML execution: INSERT, UPDATE, DELETE (+ RETURNING projection).
//!
//! Split verbatim out of `executor/mod.rs` (ADR 007). Siblings resolve via `use super::*`.
#![allow(clippy::wildcard_imports)]

use super::trigger::BeforeRow;
use super::*;

// === INSERT ===============================================================

pub(super) fn run_insert(
    plan: &InsertPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // Partition awareness, gated on a cheap "any partitioning at all" probe so a database with no
    // partitions pays a single catalog lookup and behaves exactly as before. A partitioned *parent*
    // routes each row to a partition; a *partition* target bound-checks each row; a sub-partitioned
    // mid-level parent is both (its own bound chain applies, then it routes downward). Either way the
    // streaming `INSERT ... SELECT` fast path (which writes straight into the target, bypassing both)
    // must not apply.
    let (partition_key, target_is_partition) = if super::partition::has_any(engine, txn)? {
        // Partition metadata is keyed by the schema-qualified name (bare = `public`).
        let table_key = crate::analyzer::qualified_display(&plan.table.schema, &plan.table.name);
        let key = super::partition::parent_key_parts(engine, txn, &table_key)?;
        let is_part = super::partition::partition_parent(engine, txn, &table_key)?.is_some();
        (key, is_part)
    } else {
        (None, false)
    };
    // `INSERT ... SELECT` streams its source in bounded batches when that is provably equivalent
    // to the materialized path: memory stays O(batch) instead of O(result), so
    // an ETL-sized source no longer trips the `work_mem` guard. Every non-qualifying shape falls
    // through to the materialized path below, which enforces `work_mem` loudly.
    if let InsertSource::Select(select) = &plan.source
        && plan.on_conflict.is_none()
        && plan.returning.is_empty()
        && partition_key.is_none()
        && !target_is_partition
    {
        let op = crate::planner::plan_select((**select).clone());
        if insert_select_can_stream(&op, &plan.table, engine, txn)? {
            return insert_select_streaming(&op, plan, engine, txn);
        }
    }
    // Each source produces one value tuple per row, in target-`columns` order.
    let value_rows = insert_value_rows(plan, engine, txn)?;
    // A partitioned table or a partition: the rows are built under the target's rules, then
    // checked against its bound or routed down to their leaves.
    let full_rows = if partition_key.is_some() || target_is_partition {
        insert_into_partition_tree(
            plan,
            partition_key.as_deref(),
            value_rows,
            engine,
            txn,
            true,
            None,
        )?
    } else {
        // `ON CONFLICT DO UPDATE` upserts; everything else (plain INSERT, `DO NOTHING`) inserts.
        match &plan.on_conflict {
            Some(OnConflictPlan::DoUpdate {
                target,
                assignments,
                filter,
                rls_using,
                rls_update_check,
            }) => upsert_rows(
                &plan.table,
                &plan.columns,
                value_rows,
                UpsertRls {
                    insert_check: plan.rls_check.as_ref(),
                    conflict_using: rls_using.as_deref(),
                    update_check: rls_update_check.as_deref(),
                },
                RowSource::Statement(plan.overriding),
                target,
                assignments,
                filter.as_ref(),
                engine,
                txn,
                true,
            )?,
            other => {
                // A `DO NOTHING` with a stated target must name a real unique/primary-key arbiter — the
                // reference engine rejects a bad one even when no row collides. Resolving it here is the
                // validation (the skip itself applies to any unique conflict).
                if let Some(OnConflictPlan::DoNothing {
                    target: Some(target),
                }) = other
                {
                    resolve_arbiter(&plan.table, target, engine, txn)?;
                }
                insert_rows(
                    &plan.table,
                    &plan.columns,
                    value_rows,
                    plan.rls_check.as_ref(),
                    plan.view_check.as_ref(),
                    RowSource::Statement(plan.overriding),
                    matches!(other, Some(OnConflictPlan::DoNothing { .. })),
                    engine,
                    txn,
                    true,
                )?
            },
        }
    };

    if plan.returning.is_empty() {
        Ok(ExecutionResult::Inserted(full_rows.len()))
    } else {
        // `RETURNING`: the projection's column ordinals index the table's columns, and each
        // `full` row is in that order. Re-encode + decode each row to its canonical *stored* form first
        // so a coerced type — e.g. a NUMERIC(p,s) rescaled to the column's scale — returns the value
        // actually persisted (what a later SELECT reads), not the un-coerced input. The extra
        // codec round-trip falls only on the RETURNING path, never on a plain INSERT / COPY.
        let schema = column_types(&plan.table);
        let returned = full_rows
            .iter()
            .map(|full| {
                let stored = row::decode(&row::encode(full, &schema)?, &schema)?;
                plan.returning
                    .iter()
                    .map(|p| eval::eval(&p.expr, &stored))
                    .collect::<Result<Row, _>>()
            })
            .collect::<Result<Vec<Row>, _>>()?;
        Ok(ExecutionResult::Rows {
            columns: plan.returning.iter().map(|p| p.name.clone()).collect(),
            rows: returned,
            command: RowsCommand::Insert,
        })
    }
}

/// An `INSERT` (or a `COPY` batch, or a `MERGE` insert) whose target is a partitioned table or a
/// partition. The rows are first built under the target's own rules, exactly as a plain table
/// builds them: defaults, sequences, generated columns and each value's type, so a defaulted or
/// coerced partition key routes like a written one and an insert through the parent takes the
/// parent's defaults. A partition target then checks the rows against its bound chain; a
/// partitioned target routes each row down to the leaf partition whose bound holds its key. Each
/// leaf finally runs the statement's insert or upsert over its complete rows. Returns the
/// inserted (or upserted) full rows, for `RETURNING` and the row count.
///
/// The parent's statement-level triggers fire once around a routed statement (an upsert also
/// fires its UPDATE ones) and the leaves' stay silent; a partition target fires its own. A caller
/// that writes in batches (COPY) passes `fire_statement_triggers = false` and fires them itself.
/// `deferred` is the streaming load's cross-batch uniqueness collector, honoured when the target
/// is itself the leaf.
#[allow(
    clippy::too_many_lines,
    reason = "one write through a partition tree: build, bound check, route, triggers, leaf writes"
)]
fn insert_into_partition_tree(
    plan: &InsertPlan,
    key_parts: Option<&[super::partition::KeyPart]>,
    value_rows: Vec<Vec<Option<ast::Value>>>,
    engine: &dyn StorageEngine,
    txn: TxnId,
    fire_statement_triggers: bool,
    deferred: Option<&mut DeferredUnique>,
) -> Result<Vec<Row>, Error> {
    let rows = prepare_insert_rows(
        &plan.table,
        &plan.columns,
        value_rows,
        RowSource::Statement(plan.overriding),
        engine,
        txn,
    )?
    .rows;
    // A direct insert into a partition must land within that partition's bound chain, including
    // a sub-partitioned mid-level parent, whose own bounds apply before it routes downward.
    if partition_bound_violations(&plan.table, &rows.iter().collect::<Vec<_>>(), engine, txn)?
        .contains(&true)
    {
        return Err(Error::Coded {
            message: format!(
                "the inserted row does not belong to partition \"{}\"",
                plan.table.name
            ),
            sqlstate: "23514",
        });
    }
    let routed = key_parts.is_some();
    let leaves = match key_parts {
        Some(parts) => route_rows_to_leaves(&plan.table, parts, rows, engine, txn)?,
        None => vec![(plan.table.clone(), rows)],
    };
    // The statement names the parent: the parent's statement-level triggers fire, once (an upsert
    // also fires its UPDATE ones), and the leaves' own stay silent.
    let upsert = matches!(plan.on_conflict, Some(OnConflictPlan::DoUpdate { .. }));
    let parent_triggers = |event| -> Result<super::trigger::TriggerSet, Error> {
        Ok(super::trigger::load_table_triggers(
            &plan.table.schema,
            &plan.table.name,
            event,
            engine,
            txn,
        )?
        .statement_triggers_if(routed && fire_statement_triggers))
    };
    let insert_triggers = parent_triggers(ast::TriggerEvent::Insert)?;
    let update_triggers = upsert
        .then(|| parent_triggers(ast::TriggerEvent::Update))
        .transpose()?;
    insert_triggers.fire_stmt_before(&plan.table, engine, txn)?;
    if let Some(triggers) = &update_triggers {
        triggers.fire_stmt_before(&plan.table, engine, txn)?;
    }
    // Every leaf takes its rows whole: one value per column, in column order.
    let all_columns: Vec<usize> = (0..plan.table.columns.len()).collect();
    let as_values = |rows: Vec<Row>| -> Vec<Vec<Option<ast::Value>>> {
        rows.into_iter()
            .map(|row| row.into_iter().map(Some).collect())
            .collect()
    };
    let mut buckets: UpsertBuckets = leaves
        .into_iter()
        .map(|(leaf, rows)| (leaf, as_values(rows)))
        .collect();
    // `ON CONFLICT ON CONSTRAINT` names the constraint the statement's table declares; each leaf
    // arbitrates on its own copy of it.
    let arbiters = LeafArbiters::new(&plan.table, plan.on_conflict.as_ref(), engine, txn)?;
    // An arbiter that leaves out a partitioning column may find its conflict in another
    // partition than the one the row routes to: the row then goes to that partition's upsert.
    if let Some(OnConflictPlan::DoUpdate { .. }) = &plan.on_conflict {
        buckets = send_upserts_to_global_conflicts(&all_columns, &arbiters, buckets, engine, txn)?;
    }
    let mut deferred = deferred;
    let mut inserted = Vec::new();
    for (leaf, rows) in buckets {
        // The leaf the statement names fires its own statement triggers; a leaf reached by
        // routing, or a sibling holding an upsert's conflict, stays silent.
        let own_triggers = !routed && fire_statement_triggers && leaf.id == plan.table.id;
        // The parent's key constraints exist on every partition (propagated at partition
        // create/attach), so the conflict arbiter resolves locally. An arbiter that includes the
        // partition key can only conflict within the leaf the row routes to; one that does not
        // was sent to its conflict's leaf above.
        let written = match &plan.on_conflict {
            Some(OnConflictPlan::DoUpdate {
                assignments,
                filter,
                rls_using,
                rls_update_check,
                ..
            }) => upsert_rows(
                &leaf,
                &all_columns,
                rows,
                UpsertRls {
                    insert_check: plan.rls_check.as_ref(),
                    conflict_using: rls_using.as_deref(),
                    update_check: rls_update_check.as_deref(),
                },
                RowSource::Complete,
                &arbiters.on(&leaf)?,
                assignments,
                filter.as_ref(),
                engine,
                txn,
                own_triggers,
            )?,
            other => {
                // A `DO NOTHING` with a stated target must name a real unique/primary-key arbiter.
                if let Some(OnConflictPlan::DoNothing { target: Some(_) }) = other {
                    resolve_arbiter(&leaf, &arbiters.on(&leaf)?, engine, txn)?;
                }
                insert_rows_with_unique(
                    &leaf,
                    &all_columns,
                    rows,
                    plan.rls_check.as_ref(),
                    plan.view_check.as_ref(),
                    RowSource::Complete,
                    matches!(other, Some(OnConflictPlan::DoNothing { .. })),
                    engine,
                    txn,
                    if leaf.id == plan.table.id {
                        deferred.as_deref_mut()
                    } else {
                        None
                    },
                    own_triggers,
                )?
                .0
            },
        };
        inserted.extend(written);
    }
    insert_triggers.fire_stmt_after(&plan.table, engine, txn)?;
    if let Some(triggers) = &update_triggers {
        triggers.fire_stmt_after(&plan.table, engine, txn)?;
    }
    Ok(inserted)
}

/// Route complete rows of the partitioned table `table` to the leaf partitions whose bounds hold
/// their keys, level by level: bucket the rows under each parent, then re-bucket any bucket whose
/// target is itself a sub-partitioned parent until every bucket is a leaf table. Every level
/// shares the top parent's column list (a partition takes its parent's columns), so the key of
/// each level resolves against `table`. A row whose key matches no partition goes to the
/// catch-all partition when there is one, and is refused otherwise. The depth cap is a defensive
/// backstop: DDL cannot create a partition cycle (ATTACH refuses one), but a hand-edited catalog
/// could.
fn route_rows_to_leaves(
    table: &TableSchema,
    key_parts: &[super::partition::KeyPart],
    rows: Vec<Row>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(TableSchema, Vec<Row>)>, Error> {
    const MAX_DEPTH: usize = 64;
    /// One routing work item: a parent, its key parts, the rows routed to it, and its depth.
    type RouteLevel = (String, Vec<super::partition::KeyPart>, Vec<Row>, usize);

    let mut work: Vec<RouteLevel> = vec![(
        crate::analyzer::qualified_display(&table.schema, &table.name),
        key_parts.to_vec(),
        rows,
        0,
    )];
    let mut leaves: Vec<(String, Vec<Row>)> = Vec::new();
    while let Some((parent_name, level_parts, rows, depth)) = work.pop() {
        if depth >= MAX_DEPTH {
            return Err(Error::Internal(format!(
                "partition routing exceeded {MAX_DEPTH} levels under \"{parent_name}\" (cyclic \
                 partition metadata?)"
            )));
        }
        let slots =
            super::partition::compile_key_for_row(&level_parts, table)?.ok_or_else(|| {
                Error::Internal(format!(
                    "the partition key of \"{parent_name}\" names a column its rows do not have"
                ))
            })?;
        let key_tys = super::partition::slot_types(&slots);
        let partitions = super::partition::partitions_of(engine, txn, &parent_name, &key_tys)?;
        // The catch-all partition (if any) receives every row that matches no other partition's
        // bound, including a key with a NULL element that no range/hash partition can hold.
        let default_partition = partitions
            .iter()
            .find(|p| super::partition::is_default(&p.bound))
            .map(|p| p.table.clone());
        // Bucket the rows by target partition, preserving input order within each bucket.
        let mut buckets: Vec<(String, Vec<Row>)> = Vec::new();
        for row in rows {
            let key = super::partition::key_of_row(&slots, &row)?;
            let matched = partitions
                .iter()
                .find(|p| super::partition::accepts(&key, &p.bound, &key_tys))
                .map(|p| p.table.clone());
            let target = match matched.or_else(|| default_partition.clone()) {
                Some(t) => t,
                None if key.iter().any(|v| matches!(v, ast::Value::Null)) => {
                    return Err(Error::Coded {
                        message:
                            "the partition key has a NULL element, which routes only to a DEFAULT \
                             partition"
                                .to_owned(),
                        sqlstate: "0A000",
                    });
                },
                None => {
                    return Err(Error::Coded {
                        message: format!(
                            "no partition of relation \"{parent_name}\" found for the inserted row"
                        ),
                        sqlstate: "23514",
                    });
                },
            };
            match buckets.iter_mut().find(|(name, _)| name == &target) {
                Some((_, bucket)) => bucket.push(row),
                None => buckets.push((target, vec![row])),
            }
        }
        // A bucket whose target is itself a partitioned parent routes on down; a leaf inserts.
        for (target, bucket) in buckets {
            match super::partition::parent_key_parts(engine, txn, &target)? {
                Some(sub_parts) => work.push((target, sub_parts, bucket, depth + 1)),
                None => match leaves.iter_mut().find(|(name, _)| name == &target) {
                    Some((_, existing)) => existing.extend(bucket),
                    None => leaves.push((target, bucket)),
                },
            }
        }
    }
    let mut resolved = Vec::with_capacity(leaves.len());
    for (part_name, rows) in leaves {
        // The leaf's bucket key is schema-qualified; split it back into the table's coordinates.
        let (leaf_schema, leaf_name) = crate::analyzer::split_qualified(&part_name);
        let part = engine
            .lookup_table_as_of_in(
                txn,
                leaf_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
                leaf_name,
            )?
            .ok_or_else(|| Error::TableNotFound {
                name: part_name.clone(),
            })?;
        resolved.push((part, rows));
    }
    Ok(resolved)
}

/// The `ON CONFLICT` target of a write through a partitioned table, as each partition it reaches
/// arbitrates on it. A target given by columns applies to every partition as it is. `ON CONFLICT ON
/// CONSTRAINT name` names a constraint of the table the statement names, and a partition enforces
/// that constraint through its own copy, which carries a name of its own; a partition that already
/// declared an equivalent key when it joined kept that key instead of a copy, and arbitrates on the
/// key's columns.
struct LeafArbiters {
    /// The table the statement names.
    named: nusadb_core::TableId,
    /// The stated target, `None` without one.
    target: Option<ConflictArbiter>,
    /// For `ON CONSTRAINT`: the copy each partition below holds.
    copies: Vec<(nusadb_core::TableId, String)>,
    /// The named constraint's columns, for a partition that holds no copy.
    columns: Vec<String>,
}

impl LeafArbiters {
    fn new(
        named: &TableSchema,
        on_conflict: Option<&OnConflictPlan>,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Self, Error> {
        let target = match on_conflict {
            Some(OnConflictPlan::DoUpdate { target, .. }) => Some(target.clone()),
            Some(OnConflictPlan::DoNothing { target }) => target.clone(),
            None => None,
        };
        let mut copies = Vec::new();
        let mut columns = Vec::new();
        if let Some(ConflictArbiter::Constraint(name)) = &target {
            let declared = engine
                .list_constraints_as_of(txn, named.id)?
                .into_iter()
                .find(|c| {
                    &c.name == name
                        && matches!(
                            c.kind,
                            nusadb_core::ConstraintKind::PrimaryKey
                                | nusadb_core::ConstraintKind::Unique
                        )
                })
                .ok_or_else(|| Error::Coded {
                    message: format!(
                        "constraint \"{name}\" for table \"{}\" does not exist",
                        named.name
                    ),
                    sqlstate: "42704", // undefined_object
                })?;
            columns = declared.columns;
            copies = super::ddl::partition_copies(named.id, name, engine, txn)?;
        }
        Ok(Self {
            named: named.id,
            target,
            copies,
            columns,
        })
    }

    /// The target as `leaf` arbitrates on it.
    fn on(&self, leaf: &TableSchema) -> Result<ConflictArbiter, Error> {
        match &self.target {
            Some(ConflictArbiter::Constraint(_)) if leaf.id != self.named => Ok(self
                .copies
                .iter()
                .find(|(table, _)| *table == leaf.id)
                .map_or_else(
                    || constraint_ordinals(leaf, &self.columns).map(ConflictArbiter::Columns),
                    |(_, copy)| Ok(ConflictArbiter::Constraint(copy.clone())),
                )?),
            Some(target) => Ok(target.clone()),
            None => Err(Error::Internal(
                "an ON CONFLICT arbiter was asked of a statement without one".to_owned(),
            )),
        }
    }
}

/// Where an upsert key was placed: scope table, scope constraint, key hash.
type PlacedSlot = (nusadb_core::TableId, String, u64);

/// The value rows of an upsert, per partition.
type UpsertBuckets = Vec<(TableSchema, Vec<Vec<Option<ast::Value>>>)>;

/// `ON CONFLICT DO UPDATE` whose arbiter is a key enforced across the partitions of a partitioned
/// table (`global_unique`): move each row whose key a live row of another partition holds into
/// that partition's bucket, so its upsert updates the row where it lives. A second row of the
/// statement with the same key follows the first, so the upsert reports it as affecting one row
/// twice. The keys are locked in their scope first and the conflicting row itself is locked, so
/// it cannot go away before the upsert reaches it. A conflicting row this transaction's snapshot
/// does not see (committed after the snapshot) is never updated: when it sits in another
/// partition the statement fails here with `40001`; when it sits in the routed partition the
/// upsert's own path cannot see it either and the insert it tries fails with `23505`, as on a
/// table that is not partitioned.
///
/// A row whose arbiter key is not supplied by the statement (a default) keeps its routing: its key
/// is still checked across the partitions when the statement ends.
fn send_upserts_to_global_conflicts(
    columns: &[usize],
    arbiters: &LeafArbiters,
    buckets: UpsertBuckets,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<UpsertBuckets, Error> {
    let mut out: UpsertBuckets = Vec::with_capacity(buckets.len());
    // The keys seen so far, with the bucket they went to, bucketed by scope and key hash (a
    // collision only costs a comparison).
    let mut placed: HashMap<PlacedSlot, Vec<(Vec<ast::Value>, nusadb_core::TableId)>> =
        HashMap::new();
    let mut pending: Vec<(TableSchema, Vec<Vec<Option<ast::Value>>>)> = Vec::new();
    for (leaf, rows) in buckets {
        // Only a key constraint is enforced across partitions; a unique index arbiter (full or
        // partial) is the partition's own.
        let arbiter = resolve_arbiter(&leaf, &arbiters.on(&leaf)?, engine, txn)?;
        let mut wanted = arbiter.ordinals.clone();
        wanted.sort_unstable();
        let globals = super::global_unique::leaf_globals(&leaf, engine, txn)?;
        let global = globals.iter().find(|g| {
            let mut ordinals = g.ordinals.clone();
            ordinals.sort_unstable();
            arbiter.predicate.is_none() && ordinals == wanted
        });
        let Some(g) = global else {
            pending.push((leaf, rows));
            continue;
        };
        // The key of each row, when the statement supplies every key column.
        let keys = rows
            .iter()
            .map(|row| {
                supplied_key(row, columns, &g.ordinals, &leaf)?
                    .map(|key| g.stored(&key))
                    .transpose()
            })
            .collect::<Result<Vec<_>, Error>>()?;
        for key in keys.iter().flatten() {
            g.scope.lock(key, engine, txn)?;
        }
        let leaves = super::global_unique::ScopeLeaves::load(&g.scope, engine, txn)?;
        let mut stay = Vec::with_capacity(rows.len());
        for (row, key) in rows.into_iter().zip(keys) {
            let Some(key) = key else {
                stay.push(row);
                continue;
            };
            let slot = (
                g.scope.table.id,
                g.scope.constraint.clone(),
                unique_key_hash(&g.scope.table, &g.scope.columns, &key),
            );
            let earlier = placed
                .get(&slot)
                .and_then(|bucket| bucket.iter().find(|(k, _)| unique_key_eq(k, &key)))
                .map(|(_, to)| *to);
            let destination = if let Some(to) = earlier {
                Some(to)
            } else {
                match leaves.holder(&key, engine, txn)? {
                    Some((holder, tid)) if holder.id != leaf.id => {
                        if conflict_still_there(&holder, tid, engine, txn)? {
                            let id = holder.id;
                            if !pending.iter().any(|(t, _)| t.id == id)
                                && !out.iter().any(|(t, _)| t.id == id)
                            {
                                pending.push((holder, Vec::new()));
                            }
                            Some(id)
                        } else {
                            None
                        }
                    },
                    _ => None,
                }
            };
            placed
                .entry(slot)
                .or_default()
                .push((key, destination.unwrap_or(leaf.id)));
            match destination {
                Some(to) if to != leaf.id => {
                    if let Some((_, bucket)) = pending
                        .iter_mut()
                        .chain(out.iter_mut())
                        .find(|(t, _)| t.id == to)
                    {
                        bucket.push(row);
                    }
                },
                _ => stay.push(row),
            }
        }
        out.push((leaf, stay));
    }
    // Merge the buckets of tables that appear twice (a partition first reached as a conflict's
    // home, then as a routed bucket of its own).
    let mut merged: UpsertBuckets = Vec::with_capacity(out.len() + pending.len());
    for (table, rows) in out.into_iter().chain(pending) {
        match merged.iter_mut().find(|(t, _)| t.id == table.id) {
            Some((_, bucket)) => bucket.extend(rows),
            None => merged.push((table, rows)),
        }
    }
    merged.retain(|(_, rows)| !rows.is_empty());
    Ok(merged)
}

/// The arbiter key of an upsert's value row (`columns` order) at `ordinals` of `leaf`, in its
/// stored form, or `None` when the statement does not supply every key column (or one is NULL).
fn supplied_key(
    row: &[Option<ast::Value>],
    columns: &[usize],
    ordinals: &[usize],
    leaf: &TableSchema,
) -> Result<Option<Vec<ast::Value>>, Error> {
    let mut key = Vec::with_capacity(ordinals.len());
    for &ordinal in ordinals {
        let ty = leaf.columns.get(ordinal).map(|c| c.ty);
        let value = columns
            .iter()
            .position(|&c| c == ordinal)
            .and_then(|pos| row.get(pos))
            .and_then(Clone::clone);
        match (value, ty) {
            (Some(v), Some(ty)) if !matches!(v, ast::Value::Null) => {
                let mut v = eval::cast_value(v, ty)?;
                row::adopt_column_type(&mut v, ty)?;
                stored_form(&mut v, ty)?;
                key.push(v);
            },
            _ => return Ok(None),
        }
    }
    Ok(Some(key))
}

/// Lock the conflicting row `tid` of `holder` for the upsert that will update it: `true` when it
/// is still there as this statement's snapshot reads it, `false` when it was deleted since. A row
/// the snapshot does not see (written after it) is a serialization failure (`40001`): the upsert
/// could not update the version it reads.
fn conflict_still_there(
    holder: &TableSchema,
    tid: Tid,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    match engine.lock_row_current(
        txn,
        holder.id,
        tid,
        nusadb_core::engine::RowLockMode::Exclusive,
    )? {
        nusadb_core::engine::LockedRow::Unchanged => Ok(true),
        nusadb_core::engine::LockedRow::Deleted => Ok(false),
        nusadb_core::engine::LockedRow::Updated(_) => {
            Err(nusadb_core::Error::SerializationConflict { txn }.into())
        },
    }
}

/// Which of `new_rows` (full rows of `table`) fall outside the partition constraint of `table`:
/// its own bound and, under sub-partitioning, every ancestor's bound too (each level may key on
/// different columns). All `false` when `table` is not a partition.
///
/// A direct `INSERT` into a partition refuses a row that belongs to a different partition, as
/// the reference engine does. An `UPDATE` uses it as a guard against silent row loss: a new row
/// image whose key leaves the partition's bound moves to the accepting sibling when the statement
/// names the parent, and is refused otherwise; accepting the write in place would strand the row in
/// a partition whose bound the pruning layer trusts. A row in the catch-all DEFAULT partition is
/// outside only when a non-default sibling claims its key (the catch-all holds everything else).
fn partition_bound_violations(
    table: &TableSchema,
    new_rows: &[&Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<bool>, Error> {
    const MAX_DEPTH: usize = 64;
    let mut mask = vec![false; new_rows.len()];
    if new_rows.is_empty() || !super::partition::has_any(engine, txn)? {
        return Ok(mask);
    }
    let mut current = crate::analyzer::qualified_display(&table.schema, &table.name);
    for _ in 0..MAX_DEPTH {
        let Some(parent) = super::partition::partition_parent(engine, txn, &current)? else {
            return Ok(mask);
        };
        let Some(key_parts) = super::partition::parent_key_parts(engine, txn, &parent)? else {
            return Ok(mask);
        };
        // Compile against the row layout — a partition takes its parent's columns.
        let Some(slots) = super::partition::compile_key_for_row(&key_parts, table)? else {
            return Ok(mask);
        };
        let key_tys = super::partition::slot_types(&slots);
        let Some((_, bound)) = super::partition::partition_bound(engine, txn, &current, &key_tys)?
        else {
            return Ok(mask);
        };
        let is_default = super::partition::is_default(&bound);
        // The DEFAULT partition's constraint is "no sibling claims the key" — load them once.
        let siblings = if is_default {
            super::partition::partitions_of(engine, txn, &parent, &key_tys)?
        } else {
            Vec::new()
        };
        for (i, new_row) in new_rows.iter().enumerate() {
            let key = super::partition::key_of_row(&slots, new_row)?;
            let violates = if is_default {
                siblings.iter().any(|p| {
                    !super::partition::is_default(&p.bound)
                        && super::partition::accepts(&key, &p.bound, &key_tys)
                })
            } else {
                !super::partition::accepts(&key, &bound, &key_tys)
            };
            if violates && let Some(slot) = mask.get_mut(i) {
                *slot = true;
            }
        }
        current = parent;
    }
    Ok(mask)
}

/// Fill each column omitted from the INSERT target list (`!covered`) of `full` from its `DEFAULT`
/// expression or `SERIAL` sequence, in place. A `DEFAULT` evaluates against an empty
/// row (it references no other column) and is re-evaluated per row so a volatile default
/// (`now()`/`random()`) is fresh each time; a `SERIAL` advances its sequence once per row. A column
/// with no fill stays `NULL`. `NOT NULL` is not checked here: the row's `BEFORE` triggers may still
/// fill such a column, and the caller checks once they have run. Shared by `INSERT` and
/// `INSERT ... ON CONFLICT DO UPDATE`.
fn apply_column_fills(
    full: &mut Row,
    fills: &[Option<super::coldefault::ColumnFill>],
    covered: &HashSet<usize>,
    types: &[ColumnType],
    engine: &dyn StorageEngine,
) -> Result<(), Error> {
    // Pass 1: fill omitted DEFAULT / SERIAL columns. GENERATED columns are deferred to pass 2 — their
    // expression references the row's other columns, which must all be populated first.
    for (index, fill) in fills.iter().enumerate() {
        if covered.contains(&index) {
            continue;
        }
        let value = match fill {
            // No default/serial: the column stays NULL. A generated column is computed in pass 2
            // below, once the columns it references are populated.
            None | Some(super::coldefault::ColumnFill::Generated(_)) => continue,
            Some(fill) => fill.value(engine)?,
        };
        set_at(full, index, value)?;
    }
    // Pass 2: compute every GENERATED column against the now-populated row. Always applied
    // (an explicit value was rejected earlier); the generation expression references only non-generated
    // columns, so the order among generated columns does not matter. It reads the values as they
    // will be stored.
    if has_generated(fills) {
        store_string_written(full, types.iter().copied())?;
    }
    for (index, fill) in fills.iter().enumerate() {
        let Some(super::coldefault::ColumnFill::Generated(expr)) = fill else {
            continue;
        };
        let value = eval::eval(expr, &*full)?;
        set_at(full, index, value)?;
    }
    Ok(())
}

/// The set of target columns for which at least one row supplies a *concrete* value (a `Some` cell).
/// An explicit `DEFAULT` (`None`) cell does not make its column explicitly supplied — it is treated
/// like an omitted column and filled from the column's default/serial. Used to decide the
/// GENERATED-ALWAYS rejection and the post-insert sequence bump, which must react only to real values.
fn explicitly_supplied_columns(
    columns: &[usize],
    value_rows: &[Vec<Option<ast::Value>>],
) -> HashSet<usize> {
    let mut explicit = HashSet::new();
    for row in value_rows {
        for (value, &col_idx) in row.iter().zip(columns) {
            if value.is_some() {
                explicit.insert(col_idx);
            }
        }
    }
    explicit
}

/// Reject an explicit value for a `GENERATED ALWAYS AS IDENTITY` column (#9a): such a column is always
/// system-generated (NusaDB does not support `OVERRIDING SYSTEM VALUE`), so naming it in the target
/// list is an error. It still auto-fills from its sequence when omitted. `covered` is the set of
/// target-column ordinals the statement supplies a value for.
fn reject_explicit_identity_always(
    table: &TableSchema,
    fills: &[Option<super::coldefault::ColumnFill>],
    covered: &HashSet<usize>,
) -> Result<(), Error> {
    for (index, fill) in fills.iter().enumerate() {
        if covered.contains(&index)
            && matches!(
                fill,
                Some(super::coldefault::ColumnFill::Serial { always: true, .. })
            )
        {
            return Err(Error::GeneratedAlways(format!(
                "column \"{}\" is GENERATED ALWAYS AS IDENTITY and cannot be given an explicit value",
                table.columns.get(index).map_or("", |c| c.name.as_str())
            )));
        }
    }
    Ok(())
}

/// `OVERRIDING USER VALUE`: a value supplied for a `GENERATED BY DEFAULT AS IDENTITY` column is
/// ignored — blank those cells so the column auto-fills from its sequence instead. A no-op unless the
/// mode is `UserValue`. (`GENERATED ALWAYS` columns are `Serial { always: true }` and untouched.)
fn apply_overriding_user_value(
    overriding: Option<ast::Overriding>,
    columns: &[usize],
    fills: &[Option<super::coldefault::ColumnFill>],
    value_rows: &mut [Vec<Option<ast::Value>>],
) {
    if !matches!(overriding, Some(ast::Overriding::UserValue)) {
        return;
    }
    for (target_pos, &table_ordinal) in columns.iter().enumerate() {
        if matches!(
            fills.get(table_ordinal),
            Some(Some(super::coldefault::ColumnFill::Serial {
                always: false,
                owned: true,
                ..
            }))
        ) {
            for row in value_rows.iter_mut() {
                if let Some(cell) = row.get_mut(target_pos) {
                    *cell = None;
                }
            }
        }
    }
}

/// Whether `OVERRIDING SYSTEM VALUE` was requested — then an explicit value for a `GENERATED ALWAYS`
/// identity column is allowed (its reject is skipped).
const fn overriding_system_value(overriding: Option<ast::Overriding>) -> bool {
    matches!(overriding, Some(ast::Overriding::SystemValue))
}

/// Reject an explicit value for a `GENERATED ALWAYS AS (<expr>) STORED` column: its value is
/// always computed, so naming it in the INSERT target list (or an UPDATE `SET`) is an error. `covered`
/// is the set of column ordinals the statement supplies a concrete value for.
fn reject_explicit_generated(
    table: &TableSchema,
    fills: &[Option<super::coldefault::ColumnFill>],
    covered: &HashSet<usize>,
) -> Result<(), Error> {
    for (index, fill) in fills.iter().enumerate() {
        if covered.contains(&index)
            && matches!(fill, Some(super::coldefault::ColumnFill::Generated(_)))
        {
            return Err(Error::GeneratedAlways(format!(
                "column \"{}\" is a generated column and cannot be given an explicit value",
                table.columns.get(index).map_or("", |c| c.name.as_str())
            )));
        }
    }
    Ok(())
}

/// Bring an updated `row` into its final storable shape, after an UPDATE's `SET` assignments.
///
/// Two jobs. First, recompute every `GENERATED ALWAYS AS (<expr>) STORED` column against the row's
/// current values, since a generated column must reflect the new values of the columns it derives
/// from; generated columns reference only non-generated columns, so a single pass is correct, and a
/// computed `NULL` on a `NOT NULL` column is a violation. Second, let a value whose type differs from
/// its column's only by the time-zone facet adopt the column's type ([`row::adopt_column_type`]), so
/// index keys and `RETURNING` see what a later read decodes. `NOT NULL` is not checked here: the
/// row's `BEFORE` triggers have yet to run, and the caller checks once they have.
fn finalize_updated_row(
    mut row: Row,
    fills: &[Option<super::coldefault::ColumnFill>],
    table: &TableSchema,
    coercions: &[ColumnCoercion],
) -> Result<Row, Error> {
    // Generated columns are computed from the values as they will be stored.
    strip_char_blanks(&mut row, table.columns.iter().map(|c| c.ty));
    if has_generated(fills) {
        store_string_written(&mut row, table.columns.iter().map(|c| c.ty))?;
    }
    for (index, fill) in fills.iter().enumerate() {
        let Some(super::coldefault::ColumnFill::Generated(expr)) = fill else {
            continue;
        };
        let value = eval::eval(expr, &row)?;
        if matches!(value, ast::Value::Null)
            && let Some(column) = table.columns.get(index)
            && !column.nullable
        {
            return Err(Error::NotNullViolation {
                column: column.name.clone(),
            });
        }
        set_at(&mut row, index, value)?;
    }
    for (index, (value, column)) in row.iter_mut().zip(&table.columns).enumerate() {
        let write_type = coercions
            .get(index)
            .map_or(column.ty, |c| c.write_type(column.ty));
        row::adopt_column_type(value, write_type)?;
        // Enforce the `VARCHAR(n)`/`CHAR(n)` length after the SET assignments, matching INSERT.
        row::coerce_char_length(value, column.ty)?;
        // Resolve a text value assigned to an enum column into its ordinal (22P02 if unknown), and
        // bring an array's elements to the declared element type.
        if let Some(coercion) = coercions.get(index) {
            coercion.apply(value, column.ty)?;
        }
        // The stored form, as INSERT writes it: the uniqueness checks, CHECK constraints and
        // triggers see the value a later read returns.
        stored_form(value, column.ty)?;
    }
    Ok(row)
}

/// What [`conform_trigger_row`] needs of a table, loaded once per statement.
pub(super) struct ConformContext {
    fills: Vec<Option<super::coldefault::ColumnFill>>,
    coercions: Vec<ColumnCoercion>,
}

impl ConformContext {
    pub(super) fn load(
        table: &TableSchema,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Self, Error> {
        Ok(Self {
            fills: super::coldefault::column_fills(table, engine, txn)?,
            coercions: column_coercions(table, engine, txn)?,
        })
    }
}

/// Bring a row a `BEFORE` trigger rewrote back to the table's stored form, as the statement's own
/// rows were: generated columns recomputed from the new values, lengths and enum labels enforced.
/// `NOT NULL` is left to the write path, which checks every row once its triggers have run.
pub(super) fn conform_trigger_row(
    table: &TableSchema,
    row: Row,
    context: &ConformContext,
) -> Result<Row, Error> {
    finalize_updated_row(row, &context.fills, table, &context.coercions)
}

/// After inserting `full_rows`, advance each `SERIAL`/`IDENTITY` column's sequence past the largest
/// explicit value any row supplied for it. A row that overrides a serial
/// column with an explicit value would otherwise leave the sequence behind, so the next auto-generated
/// value would collide with the override — fatal for a `SERIAL PRIMARY KEY`. The sequence only moves
/// forward (never below its current value); the advance is non-transactional, matching `nextval`.
fn advance_serials_past_explicit(
    fills: &[Option<super::coldefault::ColumnFill>],
    covered: &HashSet<usize>,
    full_rows: &[Row],
    engine: &dyn StorageEngine,
) -> Result<(), Error> {
    for (index, fill) in fills.iter().enumerate() {
        // A sequence the column does not own (a `nextval('<sequence>')` default) is the user's:
        // an explicit value leaves it where it is.
        let Some(super::coldefault::ColumnFill::Serial {
            id: seq,
            owned: true,
            ..
        }) = fill
        else {
            continue;
        };
        // A column filled from the sequence (not in the target list) already advanced it.
        if !covered.contains(&index) {
            continue;
        }
        let Some(max_explicit) = full_rows
            .iter()
            .filter_map(|row| match row.get(index) {
                Some(ast::Value::Int(n)) => Some(*n),
                _ => None,
            })
            .max()
        else {
            continue;
        };
        // `currval` is undefined until the first `nextval`; treat that as "behind any explicit value".
        let behind = engine
            .sequence_current(*seq)
            .map_or(true, |current| max_explicit > current);
        if behind {
            engine.sequence_set(*seq, max_explicit)?;
        }
    }
    Ok(())
}

/// Rows pulled from the source and inserted per batch on the streaming `INSERT ... SELECT` path —
/// the executor's vectorized batch size, bounding the statement's memory to O(batch).
const INSERT_SELECT_BATCH: usize = 1024;

/// Deferred `PRIMARY KEY`/`UNIQUE` enforcement for the streaming `INSERT ... SELECT` / `COPY` paths
/// (the PK/UNIQUE-target residual), with two strategies chosen once at [`load`](Self::load):
///
/// **Index-probe path (`eligible`)** — every constraint has a backing index and only
/// index-equality-safe key columns. [`admit_batch`](Self::admit_batch) is then exactly the immediate
/// `INSERT` check per batch: lock the keys, probe each backing index in O(log n). The probe's fresh
/// view sees this statement's own still-uncommitted entries from earlier batches (`sees(own)`), so a
/// cross-batch duplicate surfaces there just like an intra-batch or committed one, and the held key
/// locks close the concurrent-writer race. Memory is O(batch): no per-statement key state, and
/// [`finish`](Self::finish) is a no-op. This is the common case (integer/text keys) and the reason a
/// multi-million-row bulk load no longer accumulates every key.
///
/// **Accumulating path (ineligible)** — a `Float`/`NUMERIC` key (whose values encode inconsistently,
/// so a byte-exact probe could miss a compare-equal duplicate) or a constraint without a backing
/// index. Auxiliary state is then linear in the inserted row count, but holds only each row's **key
/// values + tid** — key-width, not full-row-width. Per batch, [`admit_batch`](Self::admit_batch)
/// takes the no-wait key locks and checks the batch against the keys this statement already inserted
/// (an intra-statement duplicate fails loudly right there). After the last batch,
/// [`finish`](Self::finish) runs **one** latest-committed scan — with every key lock still held —
/// excluding the statement's own rows by tid: any other committed row holding one of our keys is a
/// duplicate. (An ineligible probe would degrade to an O(table) scan *per batch* — quadratic — so
/// accumulating the keys and scanning once is the cheaper bound here.)
///
/// Soundness of the single end-of-stream check (accumulating path): a concurrent writer of key `K` either
/// (a) committed *before* this statement locked `K` — then the final committed scan sees its row
/// and the statement fails with the honest duplicate error, or (b) tried to lock `K` *after* us —
/// then it aborted on our held lock (`40001`). There is no in-between: the lock is taken before
/// the key's row is written and held to transaction end.
/// One PK/UNIQUE constraint's enforcement metadata:
/// `(name, kind label, column names, ordinals, nulls_not_distinct)`.
type DeferredConstraint = (String, &'static str, Vec<String>, Vec<usize>, bool);

struct DeferredUnique {
    /// Per PK/UNIQUE constraint (see [`DeferredConstraint`]).
    constraints: Vec<DeferredConstraint>,
    /// Per constraint (same order), the statement's inserted keys, bucketed by the shared
    /// [`unique_key_hash`] (collisions only cost a comparison, never correctness).
    seen: Vec<HashMap<u64, Vec<Vec<ast::Value>>>>,
    /// Every tid this statement inserted — excluded from the final committed re-check. Empty on the
    /// index-probe path (`eligible`), which needs no end-of-stream scan.
    inserted: HashSet<Tid>,
    /// Whether every constraint is index-probe-eligible: it has a backing index and all its key
    /// columns hold only index-equality-safe values ([`super::ops::is_hash_safe_key_type`]). When set, each batch
    /// is checked in O(log n) by probing the backing index — whose fresh view sees this statement's
    /// own still-uncommitted entries from earlier batches — so `seen`/`inserted` stay empty and
    /// [`finish`](Self::finish) is a no-op (O(batch) memory). When clear (a `Float`/`NUMERIC` key, or
    /// a constraint without a backing index), the O(N) key set + one end-of-stream scan below is used
    /// instead, because an ineligible probe would degrade to an O(table) scan *per batch* — quadratic.
    eligible: bool,
    /// The statement's exclusion-constraint check, run once at the end of the stream.
    exclusion: super::exclusion::Deferred,
    /// Whether the transaction defers some PK/UNIQUE constraint of the table: each batch then
    /// still takes its key locks, which queue the deferred constraints' keys.
    defers_some: bool,
}

impl DeferredUnique {
    /// Load the target's PK/UNIQUE constraints; a table without any yields an empty (free)
    /// collector.
    fn load(table: &TableSchema, engine: &dyn StorageEngine, txn: TxnId) -> Result<Self, Error> {
        let checked = checked_unique_constraints(table, engine, txn)?;
        // The constraints that hold an index of their own (see [`constraint_index`]).
        let mut owned: HashSet<String> = HashSet::new();
        for c in &checked {
            if constraint_index(engine, c)?.is_some() {
                owned.insert(c.name.clone());
            }
        }
        let constraints: Vec<DeferredConstraint> = checked
            .into_iter()
            .filter_map(|c| {
                let kind = match c.kind {
                    nusadb_core::ConstraintKind::PrimaryKey => "primary key",
                    nusadb_core::ConstraintKind::Unique => "unique",
                    _ => return None,
                };
                Some((c.name, kind, c.columns, c.nulls_not_distinct))
            })
            .map(|(name, kind, columns, nnd)| {
                constraint_ordinals(table, &columns)
                    .map(|ordinals| (name, kind, columns, ordinals, nnd))
            })
            .collect::<Result<_, _>>()?;
        // Index-probe eligibility: every constraint must have a backing index (named after the
        // constraint) and only index-equality-safe key columns. When all qualify, `admit_batch` leans
        // on the backing index per batch (O(batch) memory) instead of accumulating the whole
        // statement's keys; otherwise the O(N) `seen`/`inserted` path is kept (an ineligible probe
        // would fall back to an O(table) scan per batch — quadratic — so accumulation is cheaper).
        let mut eligible = !constraints.is_empty();
        for (name, _, _, ordinals, nulls_not_distinct) in &constraints {
            let has_backing = owned.contains(name);
            let keys_safe = ordinals.iter().all(|&o| {
                table
                    .columns
                    .get(o)
                    .is_some_and(|c| super::ops::is_hash_safe_key_type(c.ty))
            });
            // A NULLS NOT DISTINCT constraint must detect NULL-key collisions, which the backing
            // index cannot probe — so it forces the accumulating scan path, like an ineligible key.
            if !has_backing || !keys_safe || *nulls_not_distinct {
                eligible = false;
                break;
            }
        }
        let seen = constraints.iter().map(|_| HashMap::new()).collect();
        let deferral = super::deferred::table_state(engine, txn, table.id)?;
        let defers_some = !deferral.is_empty()
            && engine
                .list_constraints_as_of(txn, table.id)?
                .iter()
                .any(|c| {
                    deferral.defers(&super::deferred::ConstraintRef::unique(table.id, &c.name))
                });
        Ok(Self {
            constraints,
            seen,
            inserted: HashSet::new(),
            eligible,
            exclusion: super::exclusion::Deferred::load(table, engine, txn)?,
            defers_some,
        })
    }

    /// Lock the batch's keys and fold them into the statement's key state; an intra-statement
    /// duplicate fails here, before the batch is written.
    fn admit_batch(
        &mut self,
        table: &TableSchema,
        rows: &[Row],
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<(), Error> {
        if self.constraints.is_empty() {
            if self.defers_some {
                lock_unique_keys(table, rows, engine, txn)?;
            }
            return Ok(());
        }
        if self.eligible {
            // Lean on the backing index: this is exactly the immediate `INSERT` path — lock the
            // batch's keys, then probe each backing index in O(log n). The probe's fresh view sees
            // this statement's own still-uncommitted entries from earlier batches (`sees(own)`), so a
            // cross-batch duplicate is caught here just like an intra-batch or committed one; the
            // held key locks close the concurrent-writer race. No per-statement key state is retained
            // and `finish` has nothing left to do.
            return enforce_unique_on_insert(table, rows, engine, txn);
        }
        lock_unique_keys(table, rows, engine, txn)?;
        for row in rows {
            for ((name, kind, columns, ordinals, nulls_not_distinct), buckets) in
                self.constraints.iter().zip(&mut self.seen)
            {
                let Some(key) = unique_key(row, ordinals, *nulls_not_distinct) else {
                    continue;
                };
                let bucket = buckets
                    .entry(unique_key_hash(table, columns, &key))
                    .or_default();
                if bucket.iter().any(|prior| unique_key_eq(prior, &key)) {
                    return Err(duplicate_key_error(kind, name, columns));
                }
                bucket.push(key);
            }
        }
        Ok(())
    }

    /// Record a written row's tid so [`finish`](Self::finish) does not count the statement's own
    /// rows as duplicates.
    fn record_inserted(&mut self, tid: Tid) {
        self.exclusion.record(tid);
        // Only the end-of-stream scan (the ineligible path) needs to exclude our own rows by tid; the
        // index-probe path runs no such scan, so it records nothing (keeping its memory O(batch)).
        if !self.constraints.is_empty() && !self.eligible {
            self.inserted.insert(tid);
        }
    }

    /// The end-of-stream check: one latest-committed scan (every key lock already held); any row
    /// this statement did **not** write whose key is in the statement's set is a duplicate.
    fn finish(
        &self,
        table: &TableSchema,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<(), Error> {
        self.exclusion.finish(table, engine, txn)?;
        // The index-probe path (`eligible`) checked every batch against the backing index as it
        // streamed, so there is nothing left to verify; only the accumulating path needs this scan.
        if self.constraints.is_empty() || self.eligible {
            return Ok(());
        }
        for (tid, row) in scan_table_committed(table, engine, txn)? {
            if self.inserted.contains(&tid) {
                continue;
            }
            for ((name, kind, columns, ordinals, nulls_not_distinct), buckets) in
                self.constraints.iter().zip(&self.seen)
            {
                let Some(key) = unique_key(&row, ordinals, *nulls_not_distinct) else {
                    continue;
                };
                let clash = buckets
                    .get(&unique_key_hash(table, columns, &key))
                    .is_some_and(|bucket| bucket.iter().any(|k| unique_key_eq(k, &key)));
                if clash {
                    return Err(duplicate_key_error(kind, name, columns));
                }
            }
        }
        Ok(())
    }
}

/// The duplicate-key constraint violation, in the exact wording of the immediate path
/// (`enforce_unique_over_rows`).
fn duplicate_key_error(kind: &str, name: &str, columns: &[String]) -> Error {
    nusadb_core::Error::ConstraintViolation(format!(
        "duplicate key violates {} constraint \"{}\" on ({})",
        kind,
        name,
        columns.join(", "),
    ))
    .into()
}

/// Whether this `INSERT ... SELECT` may stream its source in batches instead of materializing it.
///
/// Streaming interleaves reads of the source with writes to the target, so it must be provably
/// equivalent to the materialized path. That holds only when **all** of:
///
/// - The source pipeline is a whitelist of operators [`stream_op`](super::stream::stream_op)
///   streams without materializing: seq-scan, filter, project and limit, plus (with spill
///   configured) sort, `DISTINCT`, aggregates and window, which drain their input before their
///   first row. Joins, SRF projections and set operations are excluded. **None of its scans may
///   read the target table**, and none of its expressions may carry a subquery (a subquery
///   re-scans at eval time). A single
///   already-open scan of the target would be Halloween-safe (the version list is snapshotted at
///   scan open), but re-scans (join inner, subquery) would observe our own fresh inserts; ruling
///   the target out entirely keeps the proof local.
/// - The target is not an FK child (parent re-scan per batch), has no triggers (statement-level
///   triggers must fire exactly once), and feeds no IVM view (per-batch deltas unverified).
///
/// A `PRIMARY KEY`/`UNIQUE` target streams too (the PK/UNIQUE-target residual): enforcement is
/// **deferred** — per-batch key locks + O(inserted keys) state, one committed-visibility scan at
/// the end of the stream (see [`DeferredUnique`] for the soundness argument).
///
/// `CHECK`, `NOT NULL`, defaults/serials, generated columns, and RLS `WITH CHECK` are all
/// per-row and stay enforced per batch.
fn insert_select_can_stream(
    op: &PhysicalOperator,
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    if !stream_safe_source(op, table.id) {
        return Ok(false);
    }
    if engine
        .list_foreign_keys_as_of(txn, table.id)?
        .iter()
        .any(|fk| fk.child_table == table.id)
    {
        return Ok(false);
    }
    let triggers = super::trigger::load_table_triggers(
        &table.schema,
        &table.name,
        ast::TriggerEvent::Insert,
        engine,
        txn,
    )?;
    if !triggers.is_empty() {
        return Ok(false);
    }
    if super::ivm::has_views_for_base(engine, txn, table)? {
        return Ok(false);
    }
    Ok(true)
}

/// Whether `op` is a pipeline of streaming operators that never reads `target` and carries no
/// subquery (see [`insert_select_can_stream`]). The whitelist is the set
/// [`stream_op`](super::stream::stream_op) streams without materializing: the linear operators,
/// the lazy literal-integer `generate_series` source, and (with spill configured) sorts,
/// `DISTINCT`, aggregates and windows. Anything else (joins, general SRF projections, set
/// operations, …) it buffers via `execute_op`, so streaming them here would buy nothing and dodge
/// the `work_mem` guard. Fails closed on operators outside the list.
fn stream_safe_source(op: &PhysicalOperator, target: nusadb_core::TableId) -> bool {
    crate::stack::grow_if_short(move || stream_safe_source_step(op, target))
}

/// [`stream_safe_source`], with the stack to go on with.
fn stream_safe_source_step(op: &PhysicalOperator, target: nusadb_core::TableId) -> bool {
    use super::ops::contains_subquery;
    match op {
        // An index range streams from the engine's index cursor (drained before its own
        // transaction writes the scanned table, which here is never the target anyway).
        PhysicalOperator::SeqScan { table, .. }
        | PhysicalOperator::IndexScan { table, .. }
        | PhysicalOperator::IndexPoints { table, .. } => table.id != target,
        // A literal integer `generate_series` source streams lazily (see
        // [`stream::lazy_int_series`]) — no table read at all.
        PhysicalOperator::ProjectSet { .. } => super::stream::lazy_int_series(op).is_some(),
        PhysicalOperator::Filter { input, predicate } => {
            !contains_subquery(predicate) && stream_safe_source(input, target)
        },
        PhysicalOperator::Project { input, columns } => {
            columns.iter().all(|p| !contains_subquery(&p.expr)) && stream_safe_source(input, target)
        },
        PhysicalOperator::Limit { input, .. } => stream_safe_source(input, target),
        // With spill configured these stream their output too (a sort, `DISTINCT`, sort-based
        // `GROUP BY` and window from their spill files), and each drains its whole input before
        // producing a row. They qualify on the same terms: no scan of the target and no subquery
        // anywhere in their expressions.
        PhysicalOperator::Sort {
            input,
            limit_ties: None,
            top_n: None,
            ..
        }
        | PhysicalOperator::Distinct { input }
        | PhysicalOperator::GroupAggregate { input, .. }
        | PhysicalOperator::ScalarAggregate { input, .. }
        | PhysicalOperator::Window {
            input, top_n: None, ..
        } => {
            super::spill::spill_config().is_some()
                && stream_safe_source(input, target)
                && !mentions_subquery(op)
        },
        _ => false,
    }
}

/// Whether any expression in `op` (or below it) may hold a subquery. Checked on the operator's
/// debug form, which names every expression variant: a false hit only keeps the statement on the
/// materializing path.
fn mentions_subquery(op: &PhysicalOperator) -> bool {
    let rendered = format!("{op:?}");
    [
        "ScalarSubquery",
        "Exists",
        "InSubquery",
        "QuantifiedSubquery",
    ]
    .iter()
    .any(|variant| rendered.contains(variant))
}

/// Stream an `INSERT ... SELECT` source into the target in [`INSERT_SELECT_BATCH`]-row batches:
/// pull a batch from the streaming source, push it through [`insert_rows`],
/// repeat. Memory is O(batch) instead of O(result), so a multi-million-row backfill no longer
/// trips the `work_mem` guard. Only reached when [`insert_select_can_stream`] proved per-batch
/// insertion equivalent to whole-statement insertion.
fn insert_select_streaming(
    op: &PhysicalOperator,
    plan: &InsertPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let mut source = super::stream::stream_op(op, engine, txn)?;
    let mut inserted = 0_usize;
    // PK/UNIQUE targets stream with deferred enforcement (free for a table without any).
    let mut unique = DeferredUnique::load(&plan.table, engine, txn)?;
    let mut batch: Vec<Vec<Option<ast::Value>>> = Vec::with_capacity(INSERT_SELECT_BATCH);
    let mut flush = |batch: &mut Vec<Vec<Option<ast::Value>>>,
                     unique: &mut DeferredUnique|
     -> Result<(), Error> {
        let rows = std::mem::replace(batch, Vec::with_capacity(INSERT_SELECT_BATCH));
        inserted += insert_rows_with_unique(
            &plan.table,
            &plan.columns,
            rows,
            plan.rls_check.as_ref(),
            plan.view_check.as_ref(),
            RowSource::Statement(plan.overriding),
            false,
            engine,
            txn,
            Some(unique),
            true,
        )?
        .0
        .len();
        Ok(())
    };
    while let Some(row) = source.try_next()? {
        // Cooperative cancellation: honor a statement timeout / cancel request at row
        // granularity, exactly as the buffered scan path does.
        crate::cancel::check()?;
        batch.push(row.into_iter().map(Some).collect());
        if batch.len() >= INSERT_SELECT_BATCH {
            flush(&mut batch, &mut unique)?;
        }
    }
    if !batch.is_empty() {
        flush(&mut batch, &mut unique)?;
    }
    // Every key lock is held; one committed-visibility pass closes the concurrent-committer
    // window (see `DeferredUnique`).
    unique.finish(&plan.table, engine, txn)?;
    Ok(ExecutionResult::Inserted(inserted))
}

/// Produce the rows to insert, one value tuple per row in target-`columns` order.
///
/// `VALUES` evaluates each typed expression against an empty input row; `INSERT ... SELECT`
/// lowers the analyzed subquery and runs it, taking its output rows. The subquery runs in the same
/// transaction `txn`, so it observes the table's pre-INSERT snapshot.
fn insert_value_rows(
    plan: &InsertPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Vec<Option<ast::Value>>>, Error> {
    match &plan.source {
        InsertSource::Values(rows) => {
            let empty_row: Row = Vec::new();
            // Resolve any *uncorrelated* subquery in a VALUES cell to a literal before evaluating it
            // (e.g. `INSERT INTO t VALUES (1, (SELECT max(v) FROM other))`). VALUES cells reference no
            // columns, so defer-correlated keeps a (meaningless) correlated subquery in place to be
            // rejected at eval rather than mis-resolved against the empty row.
            let _defer = super::ops::defer_correlated(true);
            rows.iter()
                .map(|row_exprs| {
                    row_exprs
                        .iter()
                        // A `None` cell is an explicit `DEFAULT`: keep it `None` so `insert_rows`
                        // fills it from the target column's default/serial/NULL, exactly as it
                        // does for a column omitted from the target list.
                        .map(|cell| match cell {
                            None => Ok(None),
                            // The common no-subquery / no-sequence case evaluates directly (no
                            // clone); only a cell carrying a subquery or a sequence built-in is
                            // cloned + resolved first. Each VALUES tuple is evaluated exactly once,
                            // so an advancing `nextval`/`setval` advances once per tuple — the
                            // correct N advances for N tuples.
                            Some(expr)
                                if super::ops::contains_subquery(expr)
                                    || super::ops::contains_sequence_call(expr) =>
                            {
                                let mut resolved = expr.clone();
                                super::ops::resolve_subqueries(&mut resolved, engine, txn)?;
                                super::ops::resolve_sequence_calls(&mut resolved, engine)?;
                                eval::eval(&resolved, &empty_row).map(Some)
                            },
                            Some(expr) => eval::eval(expr, &empty_row).map(Some),
                        })
                        .collect::<Result<Vec<Option<ast::Value>>, _>>()
                })
                .collect()
        },
        InsertSource::Select(select) => {
            // Mirror `lower.rs`'s top-level routing estimate: prefer the exact ANALYZE row count,
            // then fall back to the engine's O(1) approximate count, so `INSERT ... SELECT` from a
            // large un-analyzed source still routes to the vectorized path. Routing hint only —
            // the vectorized and row paths produce identical results, so a wrong estimate can only
            // mis-route, never corrupt.
            let est_scan_rows = select
                .joins
                .is_empty()
                .then(|| select.table_stats.as_ref().map(|s| s.row_count))
                .flatten()
                .or(select.approx_scan_rows);
            let op = crate::planner::plan_select((**select).clone());
            match run_select(&op, est_scan_rows, engine, txn)? {
                // A subquery never produces `DEFAULT`; every output value is concrete.
                ExecutionResult::Rows { rows, .. } => Ok(rows
                    .into_iter()
                    .map(|r| r.into_iter().map(Some).collect())
                    .collect()),
                // `run_select` always yields `Rows`; anything else is an internal invariant break.
                _ => Err(Error::Internal(
                    "INSERT ... SELECT subquery did not produce a row set".to_owned(),
                )),
            }
        },
    }
}

/// Insert `value_rows` (each in target-`columns` order) into `table`, returning the inserted
/// full-width rows. Shared by `INSERT` and `COPY FROM`: NOT-NULL coverage check, build the full
/// table-width rows, enforce UNIQUE/FK over the whole batch (against existing + the new rows), then
/// encode + insert each tuple and maintain secondary indexes.
#[allow(
    clippy::too_many_arguments,
    reason = "the batch context plus the write-check predicates (RLS, view CHECK OPTION) and the \
              identity OVERRIDING mode; each is a distinct concern"
)]
pub(super) fn insert_rows(
    table: &TableSchema,
    columns: &[usize],
    value_rows: Vec<Vec<Option<ast::Value>>>,
    rls_check: Option<&crate::planner::TypedExpr>,
    view_check: Option<&crate::planner::ViewCheck>,
    source: RowSource,
    conflict_do_nothing: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
    fire_statement_triggers: bool,
) -> Result<Vec<Row>, Error> {
    insert_rows_with_unique(
        table,
        columns,
        value_rows,
        rls_check,
        view_check,
        source,
        conflict_do_nothing,
        engine,
        txn,
        None,
        fire_statement_triggers,
    )
    .map(|(rows, _)| rows)
}

/// Encode `rows` against `schema` and write them in one engine call, returning the new tids.
///
/// The batch amortizes the per-row write costs (one log record, one writer-latch acquisition)
/// that dominate a bulk load. The tid list is positional by treaty and enforced here rather than
/// trusted — a short return from some engine would otherwise silently skip index maintenance for
/// the tail rows.
fn insert_encoded_batch(
    rows: &[Row],
    schema: &[ColumnType],
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Tid>, Error> {
    let encoded: Vec<Vec<u8>> = rows
        .iter()
        .map(|r| row::encode(r, schema))
        .collect::<Result<_, _>>()?;
    let tids = engine.insert_batch(txn, table.id, &encoded)?;
    if tids.len() != rows.len() {
        return Err(Error::Internal(format!(
            "storage engine returned {} tids for a {}-row insert batch; the treaty requires one \
             per row, in input order",
            tids.len(),
            rows.len()
        )));
    }
    Ok(tids)
}

/// What a write does to a column's value beyond converting it to the column's stored type.
#[derive(Debug, Default)]
pub(super) struct ColumnCoercion {
    /// For an enum column, its `(type name, ordered labels)`: a text value resolves to its ordinal.
    enum_type: Option<(String, Vec<String>)>,
    /// For an array column declared with an element narrower than the one an array keeps
    /// (`SMALLINT[]`, `INTEGER[]`, `NUMERIC(p, s)[]`), that element type: each element is brought to
    /// it ([`row::fit_array_elements`]).
    array_element: Option<ColumnType>,
    /// For a `SMALLINT` or `INTEGER` column without the range check its declared type adds (a
    /// `SERIAL` column, or a column that `CREATE TABLE ... AS` or a domain gave an earlier release
    /// before such columns had one): its values are written as the 64-bit integers it has always
    /// taken.
    unranged: bool,
    /// For a temporal column declared with fewer than six fractional digits (`TIMESTAMP(0)`), those
    /// digits (named by the column's synthetic `nusadb_time_fits` check): a value is rounded to
    /// them.
    time_precision: Option<u8>,
}

impl ColumnCoercion {
    /// The type a value written to a column of type `ty` is converted to: `ty`, or `BIGINT` for an
    /// integer column without a range check of its declared width.
    pub(super) const fn write_type(&self, ty: ColumnType) -> ColumnType {
        if self.unranged && matches!(ty, ColumnType::SmallInt | ColumnType::Int) {
            ColumnType::BigInt
        } else {
            ty
        }
    }

    /// Apply the coercion to `value`, a value of a column of type `ty` about to be written.
    fn apply(&self, value: &mut ast::Value, ty: ColumnType) -> Result<(), Error> {
        if let Some((enum_type, labels)) = &self.enum_type {
            row::coerce_enum(value, labels, enum_type)?;
        }
        if let Some(elem) = self.array_element {
            // An array still in the text it was written as is first read as its column would store
            // it.
            if matches!(value, ast::Value::Text(_)) {
                let schema = [ty];
                let stored =
                    row::decode(&row::encode(std::slice::from_ref(value), &schema)?, &schema)?;
                if let Some(array) = stored.into_iter().next() {
                    *value = array;
                }
            }
            row::fit_array_elements(value, elem)?;
        }
        if let Some(precision) = self.time_precision {
            round_to_precision(value, ty, precision)?;
        }
        Ok(())
    }
}

/// Round `value`, about to be written to a temporal column of type `ty` that keeps `precision`
/// fractional digits, to those digits. A value still in the text it was written as is first read
/// as the column would store it.
pub(super) fn round_to_precision(
    value: &mut ast::Value,
    ty: ColumnType,
    precision: u8,
) -> Result<(), Error> {
    if matches!(value, ast::Value::Text(_)) {
        let schema = [ty];
        let stored = row::decode(&row::encode(std::slice::from_ref(value), &schema)?, &schema)?;
        if let Some(typed) = stored.into_iter().next() {
            *value = typed;
        }
    }
    *value = eval::round_temporal(value, i64::from(precision));
    Ok(())
}

/// The column and precision the predicate of a synthetic `nusadb_time_fits("col", p)` check
/// names, or `None` for any other predicate.
pub(super) fn time_precision_check(sql: &str) -> Result<Option<(String, u8)>, Error> {
    if !sql.starts_with("nusadb_time_fits(") {
        return Ok(None);
    }
    let ast::Expr::ScalarFunction {
        func: ast::ScalarFunc::TimeFits,
        args,
    } = crate::parser::parse_expression(sql)?
    else {
        return Ok(None);
    };
    let [
        ast::Expr::Column(column),
        ast::Expr::Literal(ast::Value::Int(precision)),
    ] = args.as_slice()
    else {
        return Ok(None);
    };
    Ok(u8::try_from(*precision)
        .ok()
        .map(|precision| (column.clone(), precision)))
}

/// The precision a temporal column of `table` was declared with, by column name, for each column
/// declared with fewer than six fractional digits.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn declared_time_precisions(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &nusadb_core::TableSchema,
) -> Result<std::collections::HashMap<String, u8>, Error> {
    let mut declared = std::collections::HashMap::new();
    if !table.columns.iter().any(|c| is_temporal(c.ty)) {
        return Ok(declared);
    }
    for constraint in engine.list_constraints_as_of(txn, table.id)? {
        if constraint.kind != nusadb_core::ConstraintKind::Check
            || !constraint
                .name
                .starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
        {
            continue;
        }
        let Some(sql) = constraint
            .expr
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
        else {
            continue;
        };
        if let Some((column, precision)) = time_precision_check(sql)? {
            declared.insert(column, precision);
        }
    }
    Ok(declared)
}

/// Whether `ty` is a type a precision applies to: `TIMESTAMP`, `TIMESTAMPTZ`, `TIME` or `TIMETZ`.
pub(super) const fn is_temporal(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::Timestamp | ColumnType::TimestampTz | ColumnType::Time | ColumnType::TimeTz
    )
}

/// For each column of `table` (indexed by ordinal), what a write does to its value: an enum
/// column's type and labels (the per-column enum catalog gives the type name, the enum type registry
/// the labels), the declared element of an array column narrower than the array keeps (named by
/// the column's synthetic `nusadb_array_fits` check), and whether a `SMALLINT` or `INTEGER` column
/// has the synthetic range check of its declared width (named for the column alone).
fn column_coercions(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<ColumnCoercion>, Error> {
    let mut coercions = Vec::with_capacity(table.columns.len());
    for col in &table.columns {
        let mut coercion = ColumnCoercion::default();
        if col.ty == ColumnType::Enum
            && let Some(name) =
                super::lookup_enum_column(engine, txn, &table.schema, &table.name, &col.name)?
        {
            let labels = super::lookup_enum(engine, txn, &name)?.unwrap_or_default();
            coercion.enum_type = Some((name, labels));
        }
        coercions.push(coercion);
    }
    let precisions = declared_time_precisions(engine, txn, table)?;
    if !precisions.is_empty() {
        for (coercion, col) in coercions.iter_mut().zip(&table.columns) {
            if is_temporal(col.ty) {
                coercion.time_precision = precisions.get(&col.name).copied();
            }
        }
    }
    let narrowable = table.columns.iter().any(|c| {
        matches!(
            c.ty,
            ColumnType::Array(
                nusadb_core::engine::ArrayElem::Int | nusadb_core::engine::ArrayElem::Numeric
            )
        )
    });
    let narrow_ints = table
        .columns
        .iter()
        .any(|c| matches!(c.ty, ColumnType::SmallInt | ColumnType::Int));
    if narrowable || narrow_ints {
        for (coercion, col) in coercions.iter_mut().zip(&table.columns) {
            coercion.unranged = matches!(col.ty, ColumnType::SmallInt | ColumnType::Int);
        }
        for constraint in engine.list_constraints_as_of(txn, table.id)? {
            if let Some(column) = range_checked_column(&constraint)
                && let Some(at) = table.columns.iter().position(|c| c.name == column)
                && let Some(coercion) = coercions.get_mut(at)
            {
                coercion.unranged = false;
            }
            let Some((column, elem)) = narrowed_array_column(&constraint)? else {
                continue;
            };
            if let Some(at) = table.columns.iter().position(|c| c.name == column)
                && let Some(coercion) = coercions.get_mut(at)
            {
                coercion.array_element = Some(elem);
            }
        }
    }
    Ok(coercions)
}

/// The column a synthetic type check named for the column alone guards (`nusadb_typeck_<col>`):
/// the range check of an integer column's declared width, or the length check of a character
/// column. `None` for any other constraint.
fn range_checked_column(constraint: &nusadb_core::engine::Constraint) -> Option<&str> {
    if constraint.kind != nusadb_core::ConstraintKind::Check {
        return None;
    }
    constraint
        .name
        .strip_prefix(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
}

/// The array column and declared element type a synthetic `nusadb_array_fits("col", 'type')` check
/// names, or `None` for any other constraint.
fn narrowed_array_column(
    constraint: &nusadb_core::engine::Constraint,
) -> Result<Option<(String, ColumnType)>, Error> {
    if constraint.kind != nusadb_core::ConstraintKind::Check
        || !constraint
            .name
            .starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
    {
        return Ok(None);
    }
    let Some(sql) = constraint
        .expr
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
    else {
        return Ok(None);
    };
    narrowed_array_check(sql)
}

/// The element types the array columns of `table` were declared with, where the stored type does
/// not say it, by column name: the narrower element a column's synthetic `nusadb_array_fits` check
/// names, or `BIGINT` for an integer array without one, whose elements are 64-bit.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn declared_array_elements(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &nusadb_core::TableSchema,
) -> Result<std::collections::HashMap<String, ColumnType>, Error> {
    let mut declared = std::collections::HashMap::new();
    if !table
        .columns
        .iter()
        .any(|c| matches!(c.ty, ColumnType::Array(_)))
    {
        return Ok(declared);
    }
    // A view reports the types its query gives. Its schema carries no table id of its own, and an
    // id is no test of that: the first table of a data directory an early release made has id 0.
    let is_table = engine
        .lookup_table_as_of_in(txn, &table.schema, &table.name)?
        .is_some_and(|found| found.id == table.id);
    if !is_table {
        return Ok(declared);
    }
    for constraint in engine.list_constraints_as_of(txn, table.id)? {
        if let Ok(Some((column, ty))) = narrowed_array_column(&constraint) {
            declared.insert(column, ty);
        }
    }
    for col in &table.columns {
        if col.ty == ColumnType::Array(nusadb_core::engine::ArrayElem::Int) {
            declared
                .entry(col.name.clone())
                .or_insert(ColumnType::BigInt);
        }
    }
    declared.retain(|name, _| {
        table
            .columns
            .iter()
            .any(|c| c.name == *name && matches!(c.ty, ColumnType::Array(_)))
    });
    Ok(declared)
}

/// The array column and declared element type the predicate of a synthetic
/// `nusadb_array_fits("col", 'type')` check names, or `None` for any other predicate.
pub(super) fn narrowed_array_check(sql: &str) -> Result<Option<(String, ColumnType)>, Error> {
    if !sql.starts_with("nusadb_array_fits(") {
        return Ok(None);
    }
    let ast::Expr::ScalarFunction {
        func: ast::ScalarFunc::ArrayFits,
        args,
    } = crate::parser::parse_expression(sql)?
    else {
        return Ok(None);
    };
    let [
        ast::Expr::Column(column),
        ast::Expr::Literal(ast::Value::Text(ty)),
    ] = args.as_slice()
    else {
        return Ok(None);
    };
    Ok(Some((column.clone(), row::narrowed_element_type(ty)?)))
}

/// Where the value rows handed to an insert come from, which decides how the target's defaults
/// and identity rules apply to them.
#[derive(Debug, Clone, Copy)]
pub(super) enum RowSource {
    /// Written by the statement: an omitted column or a `DEFAULT` cell takes the target's default,
    /// sequence or NULL, an explicit value for a generated or `GENERATED ALWAYS` identity column is
    /// refused, and the statement's `OVERRIDING` clause applies.
    Statement(Option<ast::Overriding>),
    /// Complete rows, one value per column of the target: rows a partitioned table already built
    /// under its own defaults before routing them to this partition, or a row an `UPDATE` moves
    /// here from a sibling partition. Every value is kept as given except the generated columns,
    /// which the target computes again from its own expressions.
    Complete,
}

/// The rows of an insert in their final form, with what built them.
struct Prepared {
    /// One full-width row per value row, in the target's column order.
    rows: Vec<Row>,
    /// The target's column fills (defaults, sequences, generated columns).
    fills: Vec<Option<super::coldefault::ColumnFill>>,
    /// The columns some row gave a concrete value, which push a sequence past them.
    explicit: HashSet<usize>,
}

/// Build the full rows of an insert into `table` from `value_rows` (each in `columns` order):
/// fill each omitted column and `DEFAULT` cell from the column's default, sequence or NULL,
/// compute the generated columns, and bring every value to its column's stored form (time zone
/// facet, `CHAR(n)`/`VARCHAR(n)` length, enum label, keyable text). Every insert path takes its
/// rows through here, on a plain table, a partitioned table and a partition alike, so they all
/// treat a row the same way.
fn prepare_insert_rows(
    table: &TableSchema,
    columns: &[usize],
    value_rows: Vec<Vec<Option<ast::Value>>>,
    source: RowSource,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Prepared, Error> {
    // Column DEFAULTs / SERIAL: a column omitted from the target list — or written as
    // an explicit `DEFAULT` cell (`None`) — is filled by its default expression or its sequence (if
    // any) rather than NULL. Loaded once for the batch.
    let fills = super::coldefault::column_fills(table, engine, txn)?;
    let mut value_rows = value_rows;
    let explicit = match source {
        RowSource::Statement(overriding) => {
            // `OVERRIDING USER VALUE`: blank supplied values for GENERATED BY DEFAULT identity
            // columns so they auto-fill from their sequence.
            apply_overriding_user_value(overriding, columns, &fills, &mut value_rows);
            // Columns the statement supplies a *concrete* value for in at least one row (an
            // explicit `DEFAULT` cell does not count): the basis for the GENERATED-ALWAYS reject
            // and the post-insert serial bump.
            let any_explicit = explicitly_supplied_columns(columns, &value_rows);
            // `OVERRIDING SYSTEM VALUE` allows an explicit value for a GENERATED ALWAYS identity,
            // so skip the reject that otherwise forbids it.
            if !overriding_system_value(overriding) {
                reject_explicit_identity_always(table, &fills, &any_explicit)?;
            }
            reject_explicit_generated(table, &fills, &any_explicit)?;
            // A `NOT NULL` column left `NULL` here (omitted, with no default) is not refused yet:
            // a `BEFORE` trigger may fill it, and the caller checks the rows once they have run.
            any_explicit
        },
        // Complete rows were checked where they were written; each value counts as given.
        RowSource::Complete => columns.iter().copied().collect(),
    };

    let schema = column_types(table);
    // For each enum column, its `(type name, ordered labels)` — so a text value can be resolved to
    // its declaration-order ordinal on write (an unknown label is rejected with 22P02). Resolved
    // once for the batch; `None` for every non-enum column.
    let coercions = column_coercions(table, engine, txn)?;
    // Complete rows laid out in column order need no per-row placement: only their generated
    // columns, if any, are computed again.
    let complete_in_order = matches!(source, RowSource::Complete)
        && columns.len() == table.columns.len()
        && columns.iter().enumerate().all(|(i, &c)| i == c);
    let generated = has_generated(&fills);
    let mut rows: Vec<Row> = Vec::with_capacity(value_rows.len());
    for values in value_rows {
        if values.len() != columns.len() {
            return Err(Error::ArityMismatch {
                context: "INSERT".to_owned(),
                expected: columns.len(),
                found: values.len(),
            });
        }
        let mut full = if complete_in_order {
            let mut full: Row = values
                .into_iter()
                .map(|v| v.unwrap_or(ast::Value::Null))
                .collect();
            strip_char_blanks(&mut full, schema.iter().copied());
            if generated {
                apply_column_fills(&mut full, &fills, &explicit, &schema, engine)?;
            }
            full
        } else {
            let mut full = vec![ast::Value::Null; table.columns.len()];
            // A `DEFAULT` (`None`) cell leaves its column uncovered for this row so the per-row
            // fill below supplies the default/serial/NULL, exactly as for an omitted column.
            let mut row_covered: HashSet<usize> = HashSet::with_capacity(columns.len());
            for (value, &col_idx) in values.into_iter().zip(columns) {
                if let Some(value) = value {
                    set_at(&mut full, col_idx, value)?;
                    row_covered.insert(col_idx);
                }
            }
            // Generated columns are computed from the values as they will be stored.
            strip_char_blanks(&mut full, schema.iter().copied());
            apply_column_fills(&mut full, &fills, &row_covered, &schema, engine)?;
            full
        };
        // A `timestamptz` written to a `timestamp` column (or the reverse) adopts the column's own
        // type here, before uniqueness/RLS/`RETURNING` ever see the row — so all three agree with
        // what a later read decodes.
        for (idx, (value, ty)) in full.iter_mut().zip(&schema).enumerate() {
            let write_type = coercions.get(idx).map_or(*ty, |c| c.write_type(*ty));
            row::adopt_column_type(value, write_type)?;
            // A `VARCHAR(n)`/`CHAR(n)` value over the declared length errors (`22001`) here, before
            // the row is written, unless the overflow is all trailing blanks (then it is truncated).
            row::coerce_char_length(value, *ty)?;
            // An enum column resolves its text value to a declaration-order ordinal (22P02 if the
            // label is unknown), so what is stored and compared carries the ordinal; an array's
            // elements are brought to the declared element type (22003 when one is out of range).
            if let Some(coercion) = coercions.get(idx) {
                coercion.apply(value, *ty)?;
            }
            stored_form(value, *ty)?;
        }
        rows.push(full);
    }
    Ok(Prepared {
        rows,
        fills,
        explicit,
    })
}

/// [`insert_rows`] with the uniqueness mode explicit: `None` validates against the committed
/// table now (every whole-statement path); `Some(collector)` is the streaming `INSERT ... SELECT`
/// path: per-batch key locks + key collection now, one committed re-scan at end of stream
/// ([`DeferredUnique::finish`]).
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "insert_rows' shared batch context plus the one uniqueness-mode knob"
)]
fn insert_rows_with_unique(
    table: &TableSchema,
    columns: &[usize],
    value_rows: Vec<Vec<Option<ast::Value>>>,
    rls_check: Option<&crate::planner::TypedExpr>,
    view_check: Option<&crate::planner::ViewCheck>,
    source: RowSource,
    conflict_do_nothing: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
    mut deferred: Option<&mut DeferredUnique>,
    fire_statement_triggers: bool,
) -> Result<(Vec<Row>, Vec<Tid>), Error> {
    let Prepared {
        rows: mut full_rows,
        fills,
        explicit: any_explicit,
    } = prepare_insert_rows(table, columns, value_rows, source, engine, txn)?;
    let schema = column_types(table);
    // Triggers: load the INSERT triggers once, fire statement- and row-level BEFORE triggers (a
    // row trigger may rewrite or skip a row, so they run before the checks below), then (after the
    // writes) the AFTER triggers. Firing happens here so `COPY FROM` triggers too.
    let triggers = super::trigger::load_table_triggers(
        &table.schema,
        &table.name,
        ast::TriggerEvent::Insert,
        engine,
        txn,
    )?
    .statement_triggers_if(fire_statement_triggers);
    triggers.fire_stmt_before(table, engine, txn)?;
    triggers.fire_rows_before(table, &mut full_rows, |row| (None, Some(row)), engine, txn)?;
    // NOT NULL, on the rows as they will be written: whatever produced the value (a VALUES
    // expression, a SELECT, a COPY field, a default, a BEFORE trigger), and against this table's own
    // columns, so a partition reached through its parent applies its own NOT NULL.
    enforce_not_null(table, &full_rows)?;
    // Row-level security WITH CHECK: every row a non-superuser writes must satisfy the
    // applicable policies. Checked before any tuple is written, so a violation aborts the whole
    // INSERT (the transaction rolls back). `None` for a superuser / RLS-free table.
    if let Some(check) = rls_check {
        for full in &full_rows {
            if !predicate_matches(Some(check), full)? {
                return Err(Error::RlsCheckViolation {
                    table: table.name.clone(),
                });
            }
        }
    }
    // WITH CHECK OPTION: a row inserted through a checked view must remain visible through it (satisfy
    // the view's `WHERE`, resolved against base columns). Like the RLS check, this runs before any
    // tuple is written, so a violation aborts the whole INSERT. `None` for a direct-table INSERT.
    if let Some(check) = view_check {
        for full in &full_rows {
            if !predicate_matches(Some(&check.predicate), full)? {
                return Err(Error::ViewCheckOptionViolation {
                    view: check.view.clone(),
                });
            }
        }
    }
    // `ON CONFLICT DO NOTHING`: drop the rows that would violate a UNIQUE/PRIMARY KEY
    // constraint (against existing rows or an earlier row in this batch) so the rest still insert.
    let full_rows = if conflict_do_nothing {
        let kept = keep_non_conflicting(table, full_rows, engine, txn)?;
        // ... the rows that would collide on a unique index ...
        let kept = super::unique_index::keep_non_conflicting(table, kept, engine, txn)?;
        // ... and the rows that would violate an exclusion constraint.
        super::exclusion::keep_non_conflicting(table, kept, engine, txn)?
    } else {
        full_rows
    };

    match deferred.as_deref_mut() {
        Some(collector) => {
            collector.admit_batch(table, &full_rows, engine, txn)?;
            collector.exclusion.admit(table, &full_rows, engine, txn)?;
        },
        None => enforce_unique_on_insert(table, &full_rows, engine, txn)?,
    }
    // The statement's own rows are offered as parent material, so a child may reference a parent
    // arriving beside it. Checking before anything is written spares the statement savepoint the
    // work of undoing a refused batch.
    enforce_fk_on_child_write(table, &full_rows, &full_rows, engine, txn)?;
    enforce_check_on_write(table, &full_rows, engine, txn)?;
    // A batched statement checks its exclusion constraints once, at the end of the stream.
    if deferred.is_none() {
        super::exclusion::enforce_on_write(table, &full_rows, &HashSet::new(), &[], engine, txn)?;
    }

    let index_targets = secondary_index_targets(table, engine, txn)?;
    // A bulk insert — COPY or a streamed INSERT ... SELECT, the callers that pass a cross-batch
    // uniqueness collector — builds each secondary index by handing all of the batch's entries to
    // `index_insert_batch`, which applies them in key order (sequential index writes) rather than a
    // random one per row. The flush runs below, before the serial bump / AFTER-row triggers / view
    // maintenance, so each of those sees the index exactly as the per-row path would leave it. A
    // plain insert keeps the immediate per-row maintenance.
    let defer_index_build = deferred.is_some();
    // One engine call for the whole statement; tids come back in input order — the contract
    // `RETURNING` and the index maintenance below pair rows by.
    let tids = insert_encoded_batch(&full_rows, &schema, table, engine, txn)?;
    let mut deferred_tids: Vec<Tid> = Vec::new();
    for (full, &tid) in full_rows.iter().zip(&tids) {
        if let Some(collector) = deferred.as_deref_mut() {
            collector.record_inserted(tid);
        }
        if defer_index_build {
            deferred_tids.push(tid);
        } else {
            insert_into_indexes(&index_targets, full, tid, engine, txn)?;
        }
    }
    if defer_index_build {
        // Group by index, matching `insert_into_indexes`'s per-row filtering (partial-index
        // predicate, functional-key evaluation), then apply each index's entries in one sorted call.
        for target in &index_targets {
            let mut entries: Vec<(Vec<u8>, Tid)> = Vec::with_capacity(deferred_tids.len());
            for (full, &tid) in full_rows.iter().zip(&deferred_tids) {
                if row_is_indexed(target, full)? {
                    guard_unique_entry(target, full, tid, engine, txn)?;
                    entries.push((entry_key(target, full, tid)?, tid));
                }
            }
            engine.index_insert_batch(txn, target.id, entries)?;
        }
    }
    // A row that supplied an explicit value for a SERIAL column must push its sequence forward so a
    // later auto-generated value cannot collide. A `DEFAULT` cell is not explicit:
    // it already advanced the sequence via `apply_column_fills`, so `any_explicit`, not `covered`.
    // A BEFORE row trigger may have written any column, a serial one included.
    let written_by_triggers: HashSet<usize>;
    let explicit = if triggers.has_before_row() {
        written_by_triggers = (0..table.columns.len()).collect();
        &written_by_triggers
    } else {
        &any_explicit
    };
    advance_serials_past_explicit(&fills, explicit, &full_rows, engine)?;

    if triggers.has_after_row() {
        for full in &full_rows {
            triggers.fire_row_after(table, None, Some(full), engine, txn)?;
        }
    }
    triggers.fire_stmt_after(table, engine, txn)?;
    // Incremental view maintenance: append the projected rows to any IVM view over this
    // table.
    super::ivm::maintain_on_change(table, &full_rows, &[], engine, txn)?;
    Ok((full_rows, tids))
}

/// Refuse a row that holds `NULL` in a column `table` declares `NOT NULL`.
///
/// Every write path calls this once per row, on the row as it will be stored: after the row's
/// `BEFORE` triggers have run (they may repair a NULL or introduce one) and against the written
/// table's own columns (a partition's, not its parent's).
fn enforce_not_null<'r>(
    table: &TableSchema,
    rows: impl IntoIterator<Item = &'r Row>,
) -> Result<(), Error> {
    for row in rows {
        for (value, column) in row.iter().zip(&table.columns) {
            if !column.nullable && matches!(value, ast::Value::Null) {
                return Err(Error::NotNullViolation {
                    column: column.name.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Whether any of `fills` computes a generated column.
fn has_generated(fills: &[Option<super::coldefault::ColumnFill>]) -> bool {
    fills
        .iter()
        .any(|f| matches!(f, Some(super::coldefault::ColumnFill::Generated(_))))
}

/// Replace each value of `cells` that is still the text it was written as, in a column of a type
/// written as a string (an array, a range, `INET`, ...; `types` are the column types), with the value
/// storage keeps for it: the value encoded and decoded as its column, so it fails as the write would
/// (a malformed literal, a `BIT(n)` of the wrong length) and canonicalizes as stored (`[1,5]` as
/// `[1,6)`). A generated column computed from such a value then sees what a later read returns.
fn store_string_written(
    cells: &mut [ast::Value],
    types: impl IntoIterator<Item = ColumnType>,
) -> Result<(), Error> {
    for (value, ty) in cells.iter_mut().zip(types) {
        if crate::analyzer::written_as_string(ty) && matches!(value, ast::Value::Text(_)) {
            let schema = [ty];
            let stored = row::decode(&row::encode(std::slice::from_ref(value), &schema)?, &schema)?;
            if let Some(typed) = stored.into_iter().next() {
                *value = typed;
            }
        }
    }
    Ok(())
}

/// Drop the trailing blanks of every `CHAR(n)` text value of `row` (`types` its column types), as
/// storing it does: what generated columns, `CHECK` constraints and triggers compute from is then
/// the value a later read returns.
fn strip_char_blanks(row: &mut [ast::Value], types: impl IntoIterator<Item = ColumnType>) {
    for (value, ty) in row.iter_mut().zip(types) {
        if let (ColumnType::Char(_), ast::Value::Text(text)) = (ty, &mut *value) {
            let kept = text.trim_end_matches(' ').len();
            text.truncate(kept);
        }
    }
}

/// Turn a value supplied as text for a column of another type (an untyped literal such as
/// `'2026-09-15'` for a `DATE`, or a text parameter) into the column's own type: the value it reads
/// back as once stored. Without this the row would only take its column's type when encoded,
/// so a uniqueness or `ON CONFLICT` check made before that compares text with the stored value and
/// misses a duplicate. A malformed value fails here with the same error the write would raise.
///
/// Only the types whose values have an index-key encoding are converted. Any other type keeps its
/// text until it is stored, as before: its typed values cannot be index keys yet.
///
/// A `CHAR(n)` value loses its trailing blanks here, as it does when stored: they are not
/// significant, and an index entry made from the row must be the entry a lookup of the stored
/// value finds (`'x  '` and `'x'` are one key).
fn stored_form(value: &mut ast::Value, ty: ColumnType) -> Result<(), Error> {
    let keyable = matches!(
        ty,
        ColumnType::Char(_)
            | ColumnType::Bool
            | ColumnType::Int
            | ColumnType::SmallInt
            | ColumnType::BigInt
            | ColumnType::Float
            | ColumnType::Real
            | ColumnType::Numeric { .. }
            | ColumnType::Bytes
            | ColumnType::Date
            | ColumnType::Time
            | ColumnType::TimeTz
            | ColumnType::Timestamp
            | ColumnType::TimestampTz
            | ColumnType::Uuid
            | ColumnType::Macaddr
            | ColumnType::Macaddr8
    );
    if !keyable || !matches!(value, ast::Value::Text(_)) {
        return Ok(());
    }
    let schema = [ty];
    let stored = row::decode(&row::encode(std::slice::from_ref(value), &schema)?, &schema)?;
    if let Some(typed) = stored.into_iter().next() {
        *value = typed;
    }
    Ok(())
}

/// Fire an upsert's `BEFORE ... FOR EACH ROW` triggers (INSERT ones on the rows it inserts, UPDATE
/// ones on the rows it updates), drop the rows a trigger skipped from `inserts` / `updates`, and
/// return the remaining affected rows, as the triggers left them, in proposal `order`.
#[allow(
    clippy::too_many_arguments,
    reason = "both trigger sets and both row sets of one upsert, with their shared order"
)]
fn fire_upsert_before_rows(
    table: &TableSchema,
    insert_triggers: &super::trigger::TriggerSet,
    update_triggers: &super::trigger::TriggerSet,
    order: &[(bool, usize)],
    inserts: &mut Vec<Row>,
    updates: &mut Vec<(Tid, Row, Row)>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    let mut kept_inserts = vec![true; inserts.len()];
    if insert_triggers.has_before_row() {
        for (row, kept) in inserts.iter_mut().zip(&mut kept_inserts) {
            *kept = insert_triggers.fire_row_before(table, None, Some(row), engine, txn)?
                == BeforeRow::Proceed;
        }
    }
    let mut kept_updates = vec![true; updates.len()];
    if update_triggers.has_before_row() {
        for ((_, old, new), kept) in updates.iter_mut().zip(&mut kept_updates) {
            *kept = update_triggers.fire_row_before(table, Some(old), Some(new), engine, txn)?
                == BeforeRow::Proceed;
        }
    }
    let affected = order
        .iter()
        .filter_map(|&(update, i)| {
            if update {
                kept_updates
                    .get(i)
                    .copied()
                    .unwrap_or(false)
                    .then(|| updates.get(i).map(|(_, _, new)| new.clone()))
                    .flatten()
            } else {
                kept_inserts
                    .get(i)
                    .copied()
                    .unwrap_or(false)
                    .then(|| inserts.get(i).cloned())
                    .flatten()
            }
        })
        .collect();
    let mut keep = kept_inserts.into_iter();
    inserts.retain(|_| keep.next().unwrap_or(true));
    let mut keep = kept_updates.into_iter();
    updates.retain(|_| keep.next().unwrap_or(true));
    Ok(affected)
}

/// The row-level security checks of an upsert, each `None` for a superuser or a table without
/// row-level security.
#[derive(Clone, Copy)]
struct UpsertRls<'a> {
    /// What every proposed row must pass, inserted or not: the INSERT policies' check (and the
    /// SELECT policies' USING, as an upsert reads).
    insert_check: Option<&'a crate::planner::TypedExpr>,
    /// What the existing row of a conflict must pass, over `existing ++ EXCLUDED`: the UPDATE and
    /// SELECT policies' USING.
    conflict_using: Option<&'a crate::planner::TypedExpr>,
    /// What an updated row must pass: the UPDATE policies' check and the SELECT policies' USING.
    update_check: Option<&'a crate::planner::TypedExpr>,
}

/// Execute `INSERT ... ON CONFLICT (target) DO UPDATE SET ... [WHERE ...]` — the upsert.
///
/// Each proposed row that collides (on the arbiter's `PRIMARY KEY`/`UNIQUE` key) with an existing
/// row updates that row instead of inserting; a non-colliding row inserts normally. The `SET` values
/// and the optional `WHERE` are evaluated against the concatenated `existing ++ EXCLUDED` row (the
/// existing row's columns at `[0, n)`, the proposed row at `[n, 2n)`), so `excluded.col` reads the
/// proposed value and a bare column reads the existing one. Returns every affected row (final
/// values), in proposal order, for `RETURNING` and the affected-row count.
///
/// `UNIQUE`/`PRIMARY KEY` is enforced over the full post-statement state when any row is updated (a
/// `DO UPDATE` may move a unique key onto another row), matching plain `UPDATE`. A subquery
/// in the `SET`/`WHERE` is rejected at analysis time.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one cohesive upsert pass: build rows, probe conflicts, enforce, then apply"
)]
fn upsert_rows(
    table: &TableSchema,
    columns: &[usize],
    value_rows: Vec<Vec<Option<ast::Value>>>,
    rls: UpsertRls<'_>,
    source: RowSource,
    target: &ConflictArbiter,
    assignments: &[(usize, crate::planner::TypedExpr)],
    filter: Option<&crate::planner::TypedExpr>,
    engine: &dyn StorageEngine,
    txn: TxnId,
    fire_statement_triggers: bool,
) -> Result<Vec<Row>, Error> {
    // The proposed rows, built exactly as a plain INSERT builds them (defaults, sequences,
    // generated columns, each value in its column's own type), so the conflict probe and the
    // uniqueness checks below compare them with the stored rows.
    let Prepared {
        rows: proposed,
        fills,
        explicit: covered,
    } = prepare_insert_rows(table, columns, value_rows, source, engine, txn)?;
    let schema = column_types(table);
    // The DO UPDATE may not SET a generated column either; it is recomputed after the other SETs below.
    reject_explicit_generated(
        table,
        &fills,
        &assignments.iter().map(|(ordinal, _)| *ordinal).collect(),
    )?;
    let coercions = column_coercions(table, engine, txn)?;

    let arbiter = resolve_arbiter(table, target, engine, txn)?;
    let mut finder = ConflictFinder::new(table, &arbiter, engine, txn)?;
    let index_targets = secondary_index_targets(table, engine, txn)?;

    // Each conflicting row's `(tid, old image, new image)` — the old image feeds UPDATE triggers
    // (`OLD.col`) and the delete side of IVM.
    let mut updates: Vec<(Tid, Row, Row)> = Vec::new();
    let mut inserts: Vec<Row> = Vec::new();
    // Where each affected row sits, in proposal order: `(true, i)` for `updates[i]`, `(false, i)`
    // for `inserts[i]`.
    let mut order: Vec<(bool, usize)> = Vec::new();
    // Keys already updated/inserted this statement — a second proposed row on the same key is an
    // error (a single upsert may not affect one row twice), matching the standard upsert semantics.
    // Kept ordered, so each proposed row costs a search of the set rather than a walk of it.
    let mut affected_keys: std::collections::BTreeSet<HandledKey> =
        std::collections::BTreeSet::new();
    // The table's CHECK constraints, compiled when the first proposed row conflicts.
    let mut hit_checks = None;

    for prow in proposed {
        // The arbiter compares keys as its constraint or index does: a key holding a NULL never
        // collides under `NULLS DISTINCT`, and collides with an equal key (NULL matching NULL)
        // under `NULLS NOT DISTINCT`, so the upsert updates the row that holds it.
        let Some(key) = arbiter.key(&prow)? else {
            // A NULL key of a `NULLS DISTINCT` arbiter never collides, and a row a partial index's
            // predicate rejects is not in it → plain insert.
            order.push((false, inserts.len()));
            inserts.push(prow);
            continue;
        };
        let key = HandledKey(key);
        if affected_keys.contains(&key) {
            return Err(Error::Coded {
                message: format!(
                    "ON CONFLICT DO UPDATE command cannot affect row a second time: two rows \
                     proposed for \"{}\" have the same key",
                    table.name
                ),
                sqlstate: "21000", // cardinality_violation
            });
        }
        // The existing row holding the key, found through the arbiter's index.
        if let Some((tid, erow)) = finder.find(&key.0, engine, txn)? {
            // The proposed row is checked against NOT NULL and CHECK even though it is not
            // inserted, as it would be before an insert, whatever the WHERE decides. So is the
            // row-level security check of an insert.
            enforce_not_null(table, std::iter::once(&prow))?;
            if let Some(check) = rls.insert_check
                && !predicate_matches(Some(check), &prow)?
            {
                return Err(Error::RlsCheckViolation {
                    table: table.name.clone(),
                });
            }
            if hit_checks.is_none() {
                hit_checks = Some(compile_checks(table, engine, txn)?);
            }
            if let Some(checks) = &hit_checks {
                enforce_compiled_checks(checks, table, std::slice::from_ref(&prow), engine, txn)?;
            }
            // Evaluate SET / WHERE against `existing ++ EXCLUDED(proposed)`.
            let mut combined = erow.clone();
            combined.extend(prow.iter().cloned());
            // Under row-level security the existing row must be one the UPDATE and SELECT
            // policies grant, decided before anything the statement wrote is evaluated on it.
            if let Some(using) = rls.conflict_using
                && !matches!(eval::eval(using, &combined)?, ast::Value::Bool(true))
            {
                return Err(Error::Coded {
                    message: format!(
                        "new row violates row-level security policy (USING expression) for table \"{}\"",
                        table.name
                    ),
                    sqlstate: "42501",
                });
            }
            if let Some(predicate) = filter
                && !matches!(eval::eval(predicate, &combined)?, ast::Value::Bool(true))
            {
                continue; // WHERE not satisfied → leave the existing row untouched, insert nothing.
            }
            let mut new_row = erow.clone();
            for (ordinal, expr) in assignments {
                let value = eval::eval(expr, &combined)?;
                set_at(&mut new_row, *ordinal, value)?;
            }
            // Recompute generated columns against the updated row, like plain UPDATE.
            let new_row = finalize_updated_row(new_row, &fills, table, &coercions)?;
            affected_keys.insert(key);
            order.push((true, updates.len()));
            updates.push((tid, erow, new_row));
        } else {
            affected_keys.insert(key);
            order.push((false, inserts.len()));
            inserts.push(prow);
        }
    }
    after_conflict_snapshot();
    refuse_arbiter_keys_committed_since(table, &arbiter, &inserts, engine, txn)?;

    // Triggers: an upsert fires INSERT triggers for the inserted rows and UPDATE triggers for
    // the conflicting rows it updates (`OLD`→`NEW`), so audit/maintenance triggers are not bypassed.
    // BEFORE triggers fire before the constraint checks and the writes, and may rewrite or skip a
    // row; AFTER triggers fire after the writes.
    let insert_triggers = super::trigger::load_table_triggers(
        &table.schema,
        &table.name,
        ast::TriggerEvent::Insert,
        engine,
        txn,
    )?
    .statement_triggers_if(fire_statement_triggers);
    let update_triggers = super::trigger::load_table_triggers(
        &table.schema,
        &table.name,
        ast::TriggerEvent::Update,
        engine,
        txn,
    )?
    .statement_triggers_if(fire_statement_triggers);
    if !inserts.is_empty() {
        insert_triggers.fire_stmt_before(table, engine, txn)?;
    }
    if !updates.is_empty() {
        update_triggers.fire_stmt_before(table, engine, txn)?;
    }
    let affected = fire_upsert_before_rows(
        table,
        &insert_triggers,
        &update_triggers,
        &order,
        &mut inserts,
        &mut updates,
        engine,
        txn,
    )?;
    // NOT NULL over every affected row, inserted or updated, as the BEFORE triggers left it.
    enforce_not_null(table, &affected)?;

    // Row-level security WITH CHECK: an inserted row must satisfy the INSERT policies, an updated
    // row the UPDATE policies (each with the SELECT policies when the statement reads). Checked
    // before any write, so a violation aborts the whole statement.
    let inserted = inserts.iter().map(|row| (rls.insert_check, row));
    let updated = updates.iter().map(|(_, _, row)| (rls.update_check, row));
    for (check, row) in inserted.chain(updated) {
        if let Some(check) = check
            && !predicate_matches(Some(check), row)?
        {
            return Err(Error::RlsCheckViolation {
                table: table.name.clone(),
            });
        }
    }
    // UNIQUE: when any row is updated, a `DO UPDATE` may move a (secondary or arbiter) unique key
    // onto another row, so check the written keys over the *whole* post-statement table state, as
    // plain UPDATE does. For an insert-only upsert the cheaper inserts-vs-existing check suffices.
    if updates.is_empty() {
        enforce_unique_on_insert(table, &inserts, engine, txn)?;
    } else {
        let updated_tids: HashSet<Tid> = updates.iter().map(|(tid, _, _)| *tid).collect();
        // The rows actually written this statement: each updated row's new image + each inserted row.
        let written: Vec<Row> = updates
            .iter()
            .map(|(_, _, row)| row.clone())
            .chain(inserts.iter().cloned())
            .collect();
        // Serialize concurrent same-key writers before the snapshot scan: a
        // `DO UPDATE` matched arm that moves a key, like INSERT/UPDATE/MERGE, needs the no-wait key
        // lock or two overlapping upserts could both commit a duplicate. An updated row that keeps
        // its keys takes no lock, as in UPDATE: the lock would collide with a child row's shared
        // hold on a key the upsert leaves where it is.
        let old_images: Vec<Row> = updates.iter().map(|(_, old, _)| old.clone()).collect();
        let new_images: Vec<Row> = updates.iter().map(|(_, _, new)| new.clone()).collect();
        let mut moving = rows_changing_a_unique_key(table, &old_images, &new_images, engine, txn)?;
        moving.extend(inserts.iter().cloned());
        lock_unique_keys(table, &moving, engine, txn)?;
        // Fast path: probe each backing index for the new keys (latest-committed, O(log n)); fall back
        // to the whole-table snapshot check + the latest-committed cross-transaction check when a
        // constraint is not probe-eligible.
        if !try_update_unique_by_index_probe(
            table,
            &updated_tids,
            &old_images,
            &written,
            engine,
            txn,
        )? {
            // Whole post-statement snapshot check — catches an in-statement key move.
            let existing = finder.into_rows(engine, txn)?;
            let mut full_result: Vec<Row> = existing
                .iter()
                .filter(|(tid, _)| !updated_tids.contains(tid))
                .map(|(_, row)| row.clone())
                .collect();
            full_result.extend(written.iter().cloned());
            enforce_unique_over_rows(table, &full_result, &written, engine, txn)?;
            enforce_new_keys_vs_committed(
                table,
                &updated_tids,
                &old_images,
                &written,
                engine,
                txn,
            )?;
        }
    }
    // Every affected row validates FOREIGN KEY and CHECK. As with a plain insert, the statement's
    // own rows count as parent material for a key pointing back at this table.
    enforce_fk_on_child_write(table, &affected, &affected, engine, txn)?;
    enforce_check_on_write(table, &affected, engine, txn)?;
    {
        let updated_tids: HashSet<Tid> = updates.iter().map(|(tid, _, _)| *tid).collect();
        let old_images: Vec<Row> = updates.iter().map(|(_, old, _)| old.clone()).collect();
        super::exclusion::enforce_on_write(
            table,
            &affected,
            &updated_tids,
            &old_images,
            engine,
            txn,
        )?;
    }

    // A DO UPDATE assignment may not move the row out of its partition's bound either — the same
    // stranding the plain-UPDATE guard refuses (the reference engine refuses the move here too).
    {
        let new_rows: Vec<&Row> = updates.iter().map(|(_, _, row)| row).collect();
        let mask = partition_bound_violations(table, &new_rows, engine, txn)?;
        if mask.iter().any(|&violates| violates) {
            // The reference engine's class: a DO UPDATE may not move the row between partitions.
            return Err(Error::Coded {
                message: format!(
                    "invalid ON CONFLICT DO UPDATE: the assignment would move the row out of \
                     partition \"{}\" (row movement applies to plain UPDATE only)",
                    table.name
                ),
                sqlstate: "0A000",
            });
        }
    }
    // The update arm is an UPDATE of the conflicting row: a referenced key it moves is refused or
    // carried to the referencing rows by each foreign key's ON UPDATE action, as UPDATE does, and
    // as the last check before any write, because an action writes. An update that keeps every
    // referenced key moves none and reads no referencing row.
    if !updates.is_empty() && table_is_fk_parent(table, engine, txn)? {
        enforce_fk_on_parent_update(table, &updates, engine, txn)?;
        refuse_inserts_referencing_moved_keys(table, &updates, &inserts, &affected, engine, txn)?;
    }

    // Apply: update the conflicting rows in place, then insert the rest.
    for (tid, old_row, new_row) in &updates {
        let bytes = row::encode(new_row, &schema)?;
        let new_tid = engine.update(txn, table.id, *tid, &bytes)?;
        if !index_targets.is_empty() {
            remove_departed_index_entries(&index_targets, old_row, *tid, new_row, engine, txn)?;
            insert_into_indexes(&index_targets, new_row, new_tid, engine, txn)?;
        }
    }
    for row in &inserts {
        let bytes = row::encode(row, &schema)?;
        let tid = engine.insert(txn, table.id, &bytes)?;
        insert_into_indexes(&index_targets, row, tid, engine, txn)?;
    }
    // An inserted row that supplied an explicit SERIAL value advances its sequence too,
    // matching the plain INSERT path.
    let written_by_triggers: HashSet<usize>;
    let explicit = if insert_triggers.has_before_row() {
        written_by_triggers = (0..table.columns.len()).collect();
        &written_by_triggers
    } else {
        &covered
    };
    advance_serials_past_explicit(&fills, explicit, &inserts, engine)?;

    if insert_triggers.has_after_row() {
        for row in &inserts {
            insert_triggers.fire_row_after(table, None, Some(row), engine, txn)?;
        }
    }
    if update_triggers.has_after_row() {
        for (_, old, new) in &updates {
            update_triggers.fire_row_after(table, Some(old), Some(new), engine, txn)?;
        }
    }
    if !inserts.is_empty() {
        insert_triggers.fire_stmt_after(table, engine, txn)?;
    }
    if !updates.is_empty() {
        update_triggers.fire_stmt_after(table, engine, txn)?;
    }

    // Incremental view maintenance: the upsert's delta is the inserted rows plus the new
    // image of each updated row on the insert side, and the old image of each updated row on the
    // delete side — so a materialized view over this table stays consistent.
    let new_rows: Vec<Row> = updates
        .iter()
        .map(|(_, _, new)| new.clone())
        .chain(inserts.iter().cloned())
        .collect();
    let old_rows: Vec<Row> = updates.iter().map(|(_, old, _)| old.clone()).collect();
    super::ivm::maintain_on_change(table, &new_rows, &old_rows, engine, txn)?;
    Ok(affected)
}

/// A key ordered by [`unique_key_cmp`], for the set of keys one upsert has already handled. Every
/// key of one arbiter holds values of the same column or expression types, which that order ranks
/// totally.
struct HandledKey(Vec<ast::Value>);

impl PartialEq for HandledKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for HandledKey {}

impl PartialOrd for HandledKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HandledKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        unique_key_cmp(&self.0, &other.0)
    }
}

/// The index an upsert probes for its arbiter's key, with the key column types when the index may
/// hold a key in more than one spelling.
type ArbiterIndex = (nusadb_core::IndexId, Option<Vec<ColumnType>>);

/// A table's rows, with the arbiter key of each row that has one and the row's position, sorted
/// by key.
type KeyedRows = (Vec<(Tid, Row)>, Vec<(Vec<ast::Value>, usize)>);

/// How an upsert finds the existing row a proposed row conflicts with, through the statement's
/// snapshot: by probing the index behind the arbiter, or, for a key a probe could miss, in the
/// table's rows read once and sorted by key.
struct ConflictFinder<'a> {
    table: &'a TableSchema,
    arbiter: &'a super::unique_index::ArbiterKey,
    /// The index holding the arbiter's key, with the key column types when it may hold a key in
    /// more than one spelling; `None` when there is no index to probe.
    index: Option<ArbiterIndex>,
    types: Vec<ColumnType>,
    /// The table's rows and, sorted, the arbiter key of each that has one with its position, read
    /// the first time a key cannot be probed.
    rows: Option<KeyedRows>,
}

impl<'a> ConflictFinder<'a> {
    fn new(
        table: &'a TableSchema,
        arbiter: &'a super::unique_index::ArbiterKey,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Self, Error> {
        let index = match arbiter.index {
            // A unique index that backs no constraint. One an earlier release built over a
            // `CHAR(n)` column may hold a key in other spellings: read through the table instead.
            Some((id, legacy)) => (!legacy).then_some((id, None)),
            None => arbiter_constraint_index(table, arbiter, engine, txn)?,
        };
        Ok(Self {
            table,
            arbiter,
            index,
            types: column_types(table),
            rows: None,
        })
    }

    /// The existing row holding `key`, if the statement's snapshot shows one. A unique arbiter
    /// lets at most one visible row hold it.
    fn find(
        &mut self,
        key: &[ast::Value],
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Option<(Tid, Row)>, Error> {
        // A key holding NULL is not probed, nor a float or NUMERIC key, whose equal values may be
        // stored in more than one byte form.
        let probe = self.index.as_ref().filter(|_| {
            key.iter()
                .all(|v| !matches!(v, ast::Value::Null) && super::ops::is_hash_safe_value(v))
        });
        let Some((id, spellings)) = probe else {
            return self.find_in_rows(key, engine, txn);
        };
        let ranges = if let Some(types) = spellings {
            super::global_unique::probe_ranges(key, types)?
        } else {
            let encoded = index_key::encode_index_key(key)?;
            vec![(
                std::ops::Bound::Included(encoded.clone()),
                std::ops::Bound::Included(encoded),
            )]
        };
        for (lo, hi) in ranges {
            let mut scan = engine.index_scan(txn, *id, lo, hi)?;
            while let Some((tid, tuple)) = scan.try_next()? {
                crate::cancel::check()?;
                // Under a `FOR UPDATE` / `FOR SHARE` guard: hidden or replaced (see `scan_table`).
                let tuple = match super::lock_skip::resolve(self.table.id, tid) {
                    super::lock_skip::Seen::Hide => continue,
                    super::lock_skip::Seen::Replace(newer) => newer,
                    super::lock_skip::Seen::Keep => tuple,
                };
                // An entry may belong to an older version of a row whose key has moved since.
                let row = row::decode(&tuple, &self.types)?;
                if self
                    .arbiter
                    .key(&row)?
                    .is_some_and(|k| unique_key_eq(&k, key))
                {
                    return Ok(Some((tid, row)));
                }
            }
        }
        Ok(None)
    }

    /// [`ConflictFinder::find`] through the table's rows, read and sorted on first use.
    fn find_in_rows(
        &mut self,
        key: &[ast::Value],
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Option<(Tid, Row)>, Error> {
        if self.rows.is_none() {
            let rows = scan_table(self.table, engine, txn)?;
            let mut keys = Vec::with_capacity(rows.len());
            for (at, (_, row)) in rows.iter().enumerate() {
                if let Some(k) = self.arbiter.key(row)? {
                    keys.push((k, at));
                }
            }
            keys.sort_by(|a, b| unique_key_cmp(&a.0, &b.0));
            self.rows = Some((rows, keys));
        }
        let Some((rows, keys)) = &self.rows else {
            return Ok(None);
        };
        Ok(keys
            .binary_search_by(|(k, _)| unique_key_cmp(k, key))
            .ok()
            .and_then(|i| keys.get(i))
            .and_then(|(_, at)| rows.get(*at))
            .cloned())
    }

    /// The table's rows as the statement's snapshot shows them: the ones already read, or a read
    /// now.
    fn into_rows(self, engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<(Tid, Row)>, Error> {
        match self.rows {
            Some((rows, _)) => Ok(rows),
            None => scan_table(self.table, engine, txn),
        }
    }
}

/// The index backing the key constraint an upsert's `arbiter` stands for, with the key column
/// types when the index may hold a key in more than one spelling, or `None` when the constraint
/// has no index of its own.
fn arbiter_constraint_index(
    table: &TableSchema,
    arbiter: &super::unique_index::ArbiterKey,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<ArbiterIndex>, Error> {
    for c in arbiter_constraints(table, engine, txn)? {
        // The arbiter's key columns are the constraint's, in its order, which is its index's.
        if c.nulls_not_distinct != arbiter.nulls_not_distinct
            || constraint_ordinals(table, &c.columns)? != arbiter.ordinals
        {
            continue;
        }
        let Some(id) = constraint_index(engine, &c)? else {
            return Ok(None);
        };
        let spellings = super::global_unique::canon_state(engine, txn)?
            .is_legacy(id)
            .then(|| ordinal_types(table, &arbiter.ordinals));
        return Ok(Some((id, spellings)));
    }
    Ok(None)
}

/// Resolve an `ON CONFLICT` arbiter to the key of the matching `PRIMARY KEY`/`UNIQUE` constraint,
/// or of a unique index the target infers. Errors if there is none: an upsert needs a unique arbiter so that
/// at most one existing row collides.
fn resolve_arbiter(
    table: &TableSchema,
    target: &ConflictArbiter,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<super::unique_index::ArbiterKey, Error> {
    let constraints: Vec<_> = engine
        .list_constraints_as_of(txn, table.id)?
        .into_iter()
        .filter(|c| {
            matches!(
                c.kind,
                nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
            )
        })
        .collect();
    // A deferrable constraint cannot arbitrate: whether a row conflicts would depend on rows the
    // transaction has not checked yet.
    let deferral = super::deferred::table_state(engine, txn, table.id)?;
    let deferrable = |c: &nusadb_core::Constraint| {
        deferral.deferrable(&super::deferred::ConstraintRef::unique(table.id, &c.name))
    };
    let refuse_deferrable = |c: &nusadb_core::Constraint| Error::Coded {
        message: format!(
            "ON CONFLICT does not support deferrable unique constraints as arbiters (\"{}\" on \
             \"{}\")",
            c.name, table.name
        ),
        sqlstate: "0A000",
    };
    match target {
        ConflictArbiter::Constraint(name) => {
            let constraint = constraints
                .iter()
                .find(|c| &c.name == name)
                .ok_or_else(|| Error::Coded {
                    message: format!(
                        "constraint \"{name}\" for table \"{}\" does not exist",
                        table.name
                    ),
                    sqlstate: "42704", // undefined_object
                })?;
            if deferrable(constraint) {
                return Err(refuse_deferrable(constraint));
            }
            constraint_ordinals(table, &constraint.columns).map(|ordinals| {
                super::unique_index::ArbiterKey::constraint(ordinals, constraint.nulls_not_distinct)
            })
        },
        ConflictArbiter::Columns(ordinals) | ConflictArbiter::ColumnsWhere(ordinals, _) => {
            let mut wanted = ordinals.clone();
            wanted.sort_unstable();
            let mut deferrable_match = None;
            for constraint in &constraints {
                let mut got = constraint_ordinals(table, &constraint.columns)?;
                got.sort_unstable();
                if got == wanted {
                    if deferrable(constraint) {
                        deferrable_match.get_or_insert(constraint);
                        continue;
                    }
                    return constraint_ordinals(table, &constraint.columns).map(|ordinals| {
                        super::unique_index::ArbiterKey::constraint(
                            ordinals,
                            constraint.nulls_not_distinct,
                        )
                    });
                }
            }
            // No key constraint: a unique index over the columns (a partial one only when the
            // target's WHERE implies its predicate).
            let inference = match target {
                ConflictArbiter::ColumnsWhere(_, predicate) => Some(predicate.as_str()),
                _ => None,
            };
            if let Some(arbiter) =
                super::unique_index::infer_arbiter(table, &wanted, inference, engine, txn)?
            {
                return Ok(arbiter);
            }
            if let Some(constraint) = deferrable_match {
                return Err(refuse_deferrable(constraint));
            }
            Err(Error::Coded {
                message: format!(
                    "there is no unique or primary key constraint matching the ON CONFLICT \
                     specification on \"{}\"",
                    table.name
                ),
                sqlstate: "42P10", // invalid_column_reference
            })
        },
    }
}

/// Resolve the table a `COPY` names.
///
/// An explicit qualifier resolves in exactly that schema. A connection's `COPY` carries one by the
/// time it gets here: [`resolve_copy_table`](super::resolve_copy_table) walks the session's temporary
/// schema and `search_path` first. Without one the lookup is the default namespace, for a caller
/// with no session.
///
/// The wire layer's access check keys the privilege catalog by the same rule, and must keep doing
/// so: a check that drops the qualifier is asking about a different table than the one loaded.
/// Another session's temporary table is refused, as in any other statement.
fn lookup_copy_table(
    copy: &ast::Copy,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<TableSchema, Error> {
    let found = match &copy.schema {
        Some(schema) => {
            super::temp_schemas::check_pinned(engine, txn, schema)?;
            engine.lookup_table_as_of_in(txn, schema, &copy.table)?
        },
        None => engine.lookup_table_as_of(txn, &copy.table)?,
    };
    found.ok_or_else(|| Error::TableNotFound {
        name: copy.schema.as_ref().map_or_else(
            || copy.table.clone(),
            |schema| crate::analyzer::qualified_display(schema, &copy.table),
        ),
    })
}

/// How a `COPY` load meets partitioning. A partitioned parent stores no rows of its own: each loaded
/// row goes to the partition its key selects, exactly as an INSERT through the parent does, and a
/// partition takes only rows inside its bound. Returns the parent's key parts (when `table` is a
/// partitioned parent), whether `table` is a partition, and the INSERT plan equivalent to the load,
/// through which the INSERT path's routing and bound check are reused.
fn copy_partition_target(
    table: &TableSchema,
    columns: &[usize],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(Option<Vec<super::partition::KeyPart>>, bool, InsertPlan), Error> {
    let (partition_key, target_is_partition) = if super::partition::has_any(engine, txn)? {
        let table_key = crate::analyzer::qualified_display(&table.schema, &table.name);
        (
            super::partition::parent_key_parts(engine, txn, &table_key)?,
            super::partition::partition_parent(engine, txn, &table_key)?.is_some(),
        )
    } else {
        (None, false)
    };
    let as_insert = InsertPlan {
        table: table.clone(),
        columns: columns.to_vec(),
        source: InsertSource::Values(Vec::new()),
        returning: Vec::new(),
        rls_check: None,
        view_check: None,
        overriding: None,
        on_conflict: None,
    };
    Ok((partition_key, target_is_partition, as_insert))
}

/// The records of a text (`csv` false) or CSV (`csv` true) `COPY ... FROM` payload, one at a time,
/// as raw field text. The binary format has its own reader ([`crate::copy::BinaryRecords`]).
fn copy_records<'a>(
    format: &'a ast::CopyFormat,
    data: &'a str,
    csv: bool,
) -> Box<dyn Iterator<Item = Result<Vec<Option<String>>, Error>> + 'a> {
    // Records stream one at a time (text splits on newlines, CSV parses quote-aware, where a quoted
    // field may span newlines), so a multi-million-row load never materializes every parsed row up
    // front, preserving the bounded-memory batching of `run_copy_from`.
    if !csv {
        return Box::new(copy_data_lines(data, format.header).map(|line| {
            Ok(crate::copy::parse_text_row(
                line,
                format.delimiter,
                &format.null,
            ))
        }));
    }
    Box::new(
        crate::copy::CsvRecords::new(
            data,
            format.delimiter,
            format.quote,
            format.escape,
            &format.null,
        )
        .skip(usize::from(format.header))
        .map(|record| {
            record.map_err(|message| Error::Coded {
                message,
                sqlstate: "22P04", // bad_copy_file_format
            })
        }),
    )
}

/// Decode one binary `COPY` field at its column's type, naming the row and column in a format error.
fn decode_binary_copy_field(
    bytes: &[u8],
    ty: ColumnType,
    record_no: usize,
    name: &str,
) -> Result<ast::Value, Error> {
    crate::binary::decode_value(bytes, ty).map_err(|e| match e {
        Error::Coded { message, sqlstate } => Error::Coded {
            message: format!("COPY row {}, column {name}: {message}", record_no + 1),
            sqlstate,
        },
        other => other,
    })
}

/// A row of a `COPY ... FROM` payload, decoded to one value per target column.
type CopyRow = Vec<Option<ast::Value>>;

/// The rows of a binary `COPY ... FROM` payload, each checked by `arity` and decoded at `types`.
fn binary_copy_rows<'a>(
    data: &'a [u8],
    types: &'a [ColumnType],
    names: &'a [&'a str],
    arity: impl Fn(usize, usize) -> Result<(), Error> + 'a,
) -> Result<Box<dyn Iterator<Item = Result<CopyRow, Error>> + 'a>, Error> {
    let records = crate::copy::BinaryRecords::new(data).map_err(|message| Error::Coded {
        message,
        sqlstate: "22P04", // bad_copy_file_format
    })?;
    Ok(Box::new(records.enumerate().map(
        move |(record_no, record)| {
            let fields = record.map_err(|message| Error::Coded {
                message,
                sqlstate: "22P04", // bad_copy_file_format
            })?;
            arity(record_no, fields.len())?;
            fields
                .into_iter()
                .zip(types.iter().zip(names))
                .map(|(field, (&ty, name))| {
                    field.map_or(Ok(Some(ast::Value::Null)), |bytes| {
                        decode_binary_copy_field(bytes, ty, record_no, name).map(Some)
                    })
                })
                .collect()
        },
    )))
}

/// The rows of a `COPY ... FROM` payload in any format, one at a time, each checked for the
/// column count and decoded at the target columns' types (`names` label errors).
///
/// Text and CSV fields go through [`parse_copy_field`]; a binary field is decoded from its binary
/// layout by [`crate::binary::decode_value`], which hands text-form types on as text so they meet
/// the same write-time coercion. Every row, whatever its format, then takes the same insert path.
fn copy_rows<'a>(
    copy: &'a ast::Copy,
    data: &'a [u8],
    types: &'a [ColumnType],
    names: &'a [&'a str],
) -> Result<Box<dyn Iterator<Item = Result<CopyRow, Error>> + 'a>, Error> {
    // A line or row with the wrong number of fields is a badly formed COPY file, not a badly formed
    // SQL statement, so it reports the same class as the record decoders.
    let arity = move |record_no: usize, found: usize| -> Result<(), Error> {
        if found == types.len() {
            return Ok(());
        }
        Err(Error::Coded {
            message: format!(
                "COPY data line {}: expected {} value(s), found {found}",
                record_no + 1,
                types.len(),
            ),
            sqlstate: "22P04", // bad_copy_file_format
        })
    };
    let csv = match copy.format.kind {
        ast::CopyFormatKind::Text => false,
        ast::CopyFormatKind::Csv => true,
        ast::CopyFormatKind::Binary => return binary_copy_rows(data, types, names, arity),
    };
    let text = std::str::from_utf8(data).map_err(|_| Error::Coded {
        message: "COPY data is not valid UTF-8".to_owned(),
        sqlstate: "22021", // character_not_in_repertoire
    })?;
    Ok(Box::new(
        copy_records(&copy.format, text, csv)
            .enumerate()
            .map(move |(record_no, record)| {
                let fields = record?;
                arity(record_no, fields.len())?;
                // COPY names every column explicitly; an empty/NULL field is a concrete NULL, never a
                // `DEFAULT` cell, so each value is `Some`.
                fields
                    .into_iter()
                    .zip(types)
                    .map(|(field, &ty)| {
                        field.map_or(Ok(Some(ast::Value::Null)), |text| {
                            parse_copy_field(&text, ty).map(Some)
                        })
                    })
                    .collect()
            }),
    ))
}

/// Execute `COPY <table> FROM STDIN`: resolve the target columns, tokenize the text-format
/// `data` into rows, parse each field into a value of the column's type, and bulk-insert them all
/// under `txn`. Returns the number of rows inserted. The whole load is one transaction at the
/// caller's level — a single bad row aborts it (all-or-nothing), matching a non-streamed batch.
pub(super) fn run_copy_from(
    copy: &ast::Copy,
    data: &[u8],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<usize, Error> {
    // A column DEFAULT such as `now()` reads the statement clock, which COPY pins like any
    // statement (it runs outside `dispatch`).
    let _clock = super::clock::enter_statement(txn);
    // Pin the transaction too, as `dispatch` does, so a sequence a column draws from can name its
    // bound when it runs out.
    let _exec_ctx = super::eval::bind_exec_context(engine, txn);
    // The load is one statement: the keys it writes under a unique key enforced across
    // partitions are checked once, when it ends.
    super::global_unique::new_statement();
    super::global_unique::statement(engine, txn, || copy_from_body(copy, data, engine, txn))
}

/// The body of [`run_copy_from`].
#[allow(
    clippy::too_many_lines,
    reason = "one streaming load: column resolution, batching, partition routing, uniqueness"
)]
fn copy_from_body(
    copy: &ast::Copy,
    data: &[u8],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<usize, Error> {
    let table = lookup_copy_table(copy, engine, txn)?;
    super::read_only::check_table_write("COPY FROM", &table, engine, txn)?;
    super::claim_write_target(engine, txn, table.id)?;
    let columns = resolve_copy_columns(copy, &table)?;
    let target_types: Vec<ColumnType> = columns
        .iter()
        .filter_map(|&i| table.columns.get(i).map(|c| c.ty))
        .collect();
    let target_names: Vec<&str> = columns
        .iter()
        .filter_map(|&i| table.columns.get(i).map(|c| c.name.as_str()))
        .collect();
    // A composite column is stored as text, so the load checks each value against its composite
    // type here, as an INSERT would, and stores the canonical form.
    let mut composite_targets = Vec::with_capacity(target_names.len());
    for name in &target_names {
        let fields = match lookup_composite_column(engine, txn, &table.schema, &table.name, name)? {
            Some(type_name) => lookup_composite(engine, txn, &type_name)?
                .map(|fields| crate::composite::field_types(&fields)),
            None => None,
        };
        composite_targets.push(fields);
    }

    // Stream the payload in INSERT_SELECT_BATCH-row batches rather than materializing every parsed
    // row up front: a multi-million-row COPY otherwise builds a Vec holding
    // every row's decoded `ast::Value`s — gigabytes — and OOM-kills the whole server before the
    // engine's per-transaction write ceiling can reject it. Per-batch insertion keeps executor
    // memory at O(batch), and each insert is charged against that ceiling, so an oversized COPY now
    // aborts loudly (like a giant INSERT/UPDATE/DELETE) instead of exhausting memory. Uniqueness is
    // enforced with the same deferred mechanism `INSERT ... SELECT` streaming uses — a naive
    // per-batch immediate check would not see prior batches' still-uncommitted keys.
    let mut inserted = 0_usize;
    let mut unique = DeferredUnique::load(&table, engine, txn)?;
    let (partition_key, target_is_partition, as_insert) =
        copy_partition_target(&table, &columns, engine, txn)?;
    // The load is one statement however many batches it takes: its statement-level triggers fire
    // once, around all of them (each batch leaves them out).
    let statement_triggers = super::trigger::load_table_triggers(
        &table.schema,
        &table.name,
        ast::TriggerEvent::Insert,
        engine,
        txn,
    )?;
    statement_triggers.fire_stmt_before(&table, engine, txn)?;
    let mut batch: Vec<Vec<Option<ast::Value>>> = Vec::with_capacity(INSERT_SELECT_BATCH);
    let mut flush = |batch: &mut Vec<Vec<Option<ast::Value>>>,
                     unique: &mut DeferredUnique|
     -> Result<(), Error> {
        let rows = std::mem::replace(batch, Vec::with_capacity(INSERT_SELECT_BATCH));
        // A partitioned table routes each row to its leaf, a partition checks its bound; both
        // build the rows under the target's rules first, as an INSERT through it does.
        if partition_key.is_some() || target_is_partition {
            inserted += insert_into_partition_tree(
                &as_insert,
                partition_key.as_deref(),
                rows,
                engine,
                txn,
                false,
                Some(unique),
            )?
            .len();
            return Ok(());
        }
        // COPY runs only for a superuser on an RLS table (the wire layer refuses it otherwise), so
        // there is no per-row WITH CHECK to apply here; nor does COPY target a view or carry OVERRIDING.
        inserted += insert_rows_with_unique(
            &table,
            &columns,
            rows,
            None,
            None,
            RowSource::Statement(None),
            false,
            engine,
            txn,
            Some(unique),
            false,
        )?
        .0
        .len();
        Ok(())
    };
    for row in copy_rows(copy, data, &target_types, &target_names)? {
        // Honor a statement timeout / cancel request at row granularity on a long load.
        crate::cancel::check()?;
        let mut row = row?;
        for (value, fields) in row.iter_mut().zip(&composite_targets) {
            if let (Some(ast::Value::Text(text)), Some(fields)) = (value.as_mut(), fields) {
                let parsed = crate::composite::parse(text, fields).ok_or_else(|| {
                    Error::InvalidParameterValue(format!("malformed composite value {text:?}"))
                })?;
                *text = parsed.format();
            }
        }
        batch.push(row);
        if batch.len() >= INSERT_SELECT_BATCH {
            flush(&mut batch, &mut unique)?;
        }
    }
    if !batch.is_empty() {
        flush(&mut batch, &mut unique)?;
    }
    // Every inserted key lock is held; one committed-visibility pass closes the concurrent-committer
    // window (see `DeferredUnique`).
    unique.finish(&table, engine, txn)?;
    statement_triggers.fire_stmt_after(&table, engine, txn)?;
    Ok(inserted)
}

/// Render a value for `COPY ... TO`: a boolean is `t`/`f` — the interchange form the load side
/// (`parse_copy_field`) reads back and the form a bulk export is expected to carry — and every other
/// type keeps its ordinary display text.
fn copy_value_text(value: &ast::Value) -> String {
    match value {
        ast::Value::Bool(b) => if *b { "t" } else { "f" }.to_owned(),
        other => crate::display::value_text(other),
    }
}

/// A NULL to stand in for a column a short row lacks.
static NULL_VALUE: ast::Value = ast::Value::Null;

/// Render the rows of a `COPY ... TO` in its format: text or CSV data lines (newline-terminated,
/// after a header line of `names` when `HEADER` is set), or a binary stream with its header and
/// trailer.
fn render_copy_output<'v>(
    format: &ast::CopyFormat,
    names: &[&str],
    rows: impl Iterator<Item = Vec<&'v ast::Value>>,
) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    if format.kind == ast::CopyFormatKind::Binary {
        crate::copy::binary_header(&mut out);
        for row in rows {
            let fields: Vec<Option<Vec<u8>>> =
                row.into_iter().map(crate::binary::encode_value).collect();
            crate::copy::push_binary_row(&mut out, &fields).map_err(Error::LimitExceeded)?;
        }
        crate::copy::binary_trailer(&mut out);
        return Ok(out);
    }
    // Render one row of fields in the requested format (text or CSV).
    let format_row = |fields: &[Option<&str>]| -> String {
        match format.kind {
            ast::CopyFormatKind::Csv => crate::copy::format_csv_row(
                fields,
                format.delimiter,
                format.quote,
                format.escape,
                &format.null,
            ),
            ast::CopyFormatKind::Text | ast::CopyFormatKind::Binary => {
                crate::copy::format_text_row(fields, format.delimiter, &format.null)
            },
        }
    };
    if format.header {
        let names: Vec<Option<&str>> = names.iter().copied().map(Some).collect();
        out.extend_from_slice(format_row(&names).as_bytes());
        out.push(b'\n');
    }
    for row in rows {
        let fields: Vec<Option<String>> = row
            .into_iter()
            .map(|value| match value {
                ast::Value::Null => None,
                value => Some(copy_value_text(value)),
            })
            .collect();
        let refs: Vec<Option<&str>> = fields.iter().map(Option::as_deref).collect();
        out.extend_from_slice(format_row(&refs).as_bytes());
        out.push(b'\n');
    }
    Ok(out)
}

/// Execute `COPY <table> TO STDOUT`: render the table's visible rows in the statement's format,
/// returning the row count, the number of columns copied, and the rendered payload
/// (newline-terminated lines for text and CSV, a complete stream for binary). A leading header line
/// of column names is emitted when `WITH (HEADER)` is set.
///
/// COPY runs outside the ordinary statement pipeline, on a thread that may last have run another
/// connection's statement, so the session it runs under is pinned here from `settings`, the session's
/// `SET` variables.
pub(super) fn run_copy_to(
    copy: &ast::Copy,
    user: &str,
    settings: &HashMap<String, String>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(usize, usize, Vec<u8>), Error> {
    super::session_ctx::set_session_user_with_settings(engine, user, settings);
    let _clock = super::clock::enter_statement(txn);
    // `COPY (<query>) TO STDOUT`: analyze + plan + run the query as the COPY user (so it is checked
    // for privileges and row-level security exactly like a direct SELECT), then render its result.
    if let Some(query) = &copy.query {
        return run_copy_query_to(query, user, settings, &copy.format, engine, txn);
    }

    let table = lookup_copy_table(copy, engine, txn)?;
    // A partitioned table stores no rows of its own, so copying it table-wise would put out
    // nothing: refused, as the reference engine does, in favour of `COPY (SELECT ...) TO`, which
    // reads the partitions through the table (and is checked as a query on it).
    if super::partition::has_any(engine, txn)?
        && super::partition::parent_key_parts(
            engine,
            txn,
            &crate::analyzer::qualified_display(&table.schema, &table.name),
        )?
        .is_some()
    {
        return Err(Error::Coded {
            message: format!(
                "cannot copy from partitioned table \"{}\"; use COPY (SELECT ...) TO",
                table.name
            ),
            sqlstate: "42809", // wrong_object_type
        });
    }
    let columns = resolve_copy_columns(copy, &table)?;
    let rows = scan_rows(&table, engine, txn)?;
    let names: Vec<&str> = columns
        .iter()
        .filter_map(|&i| table.columns.get(i).map(|c| c.name.as_str()))
        .collect();
    let out = render_copy_output(
        &copy.format,
        &names,
        rows.iter().map(|row| {
            columns
                .iter()
                .map(|&i| row.get(i).unwrap_or(&NULL_VALUE))
                .collect()
        }),
    )?;
    Ok((rows.len(), names.len(), out))
}

/// The number of columns a table-form `COPY` transfers: the listed columns, or every column of the
/// table when none are listed.
///
/// # Errors
/// [`Error::TableNotFound`] for an unknown table, and the column-list errors of the load itself.
pub(super) fn copy_table_column_count(
    copy: &ast::Copy,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<usize, Error> {
    let table = lookup_copy_table(copy, engine, txn)?;
    Ok(resolve_copy_columns(copy, &table)?.len())
}

/// The settings of a COPY whose caller carries none: the zone the caller pinned for its output.
pub(super) fn pinned_zone_settings() -> HashMap<String, String> {
    match super::statement_tz_offset_secs() {
        0 => HashMap::new(),
        secs => HashMap::from([(
            "timezone".to_owned(),
            crate::temporal::zone_setting_for_offset(secs),
        )]),
    }
}

/// `COPY (<query>) TO STDOUT`: analyze + plan + execute `query` as `user` under `txn` and the session
/// `settings`, then render its rows (all projected columns, in order) in `format`, with a header
/// line of column names when the format asks for one. Returns the row count, the column count, and
/// the payload.
fn run_copy_query_to(
    query: &ast::Select,
    user: &str,
    settings: &HashMap<String, String>,
    format: &ast::CopyFormat,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(usize, usize, Vec<u8>), Error> {
    let catalog = super::SessionCatalog::new(
        engine,
        txn,
        user,
        super::function::search_path_for(
            engine,
            settings.get("search_path").map(String::as_str),
            user,
        ),
        settings,
    );
    let logical = crate::analyze(ast::Statement::Select(query.clone()), &catalog)?;
    let physical = crate::plan(logical);
    // Run it under the session it was planned under: `CURRENT_USER` and every row-level security
    // predicate that reads it must see the COPY user, and the zone must stay the one the plan
    // assumed, through to the rendering below.
    let ExecutionResult::Rows { columns, rows, .. } =
        super::execute_in_txn_as_with_settings(physical, engine, txn, user, settings)?
    else {
        return Err(Error::Internal(
            "COPY (query) TO STDOUT: the query did not produce a row set".to_owned(),
        ));
    };
    let names: Vec<&str> = columns.iter().map(String::as_str).collect();
    let out = render_copy_output(format, &names, rows.iter().map(|row| row.iter().collect()))?;
    Ok((rows.len(), names.len(), out))
}

/// Resolve a `COPY`'s column list to table ordinals (empty = all columns, table order).
fn resolve_copy_columns(copy: &ast::Copy, table: &TableSchema) -> Result<Vec<usize>, Error> {
    if copy.columns.is_empty() {
        return Ok((0..table.columns.len()).collect());
    }
    let mut seen = HashSet::new();
    let mut indices = Vec::with_capacity(copy.columns.len());
    for name in &copy.columns {
        if !seen.insert(name.as_str()) {
            return Err(Error::DuplicateColumn { name: name.clone() });
        }
        let index = table
            .columns
            .iter()
            .position(|c| c.name == *name)
            .ok_or_else(|| Error::ColumnNotFound {
                column: name.clone(),
                table: table.name.clone(),
            })?;
        indices.push(index);
    }
    Ok(indices)
}

/// Split COPY data into non-empty data lines, optionally skipping a leading header line. A trailing
/// `\r` (CRLF) is trimmed; a final line without a newline is still yielded.
fn copy_data_lines(data: &str, header: bool) -> impl Iterator<Item = &str> {
    data.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .skip(usize::from(header))
}

/// Parse one COPY text field into a value of `ty`. `INT`/`FLOAT`/`BOOL` are parsed here; the other
/// types are carried as text and parsed at encode time (the same coercion `INSERT` relies on).
fn parse_copy_field(text: &str, ty: ColumnType) -> Result<ast::Value, Error> {
    let invalid = || Error::InvalidValue {
        ty,
        value: text.to_owned(),
    };
    // Match on the storage type so a declared alias parses like its base type:
    // BIGINT/SMALLINT are stored as Int and REAL as Float — leaving them to the Text fallback made
    // `COPY` into such a column fail at encode ("expected Int, found Text") while INSERT worked.
    match ty.physical() {
        ColumnType::Int => text
            .trim()
            .parse::<i64>()
            .map(ast::Value::Int)
            .map_err(|_| invalid()),
        ColumnType::Float => text
            .trim()
            .parse::<f64>()
            .map(ast::Value::Float)
            .map_err(|_| invalid()),
        ColumnType::Bool => match text.trim().to_ascii_lowercase().as_str() {
            "t" | "true" | "1" | "yes" | "on" => Ok(ast::Value::Bool(true)),
            "f" | "false" | "0" | "no" | "off" => Ok(ast::Value::Bool(false)),
            _ => Err(invalid()),
        },
        // Text, and every type whose `assignable` rule accepts a text value (numeric / temporal /
        // uuid / json / array / interval), are carried as text and coerced by `row::encode`.
        _ => Ok(ast::Value::Text(text.to_owned())),
    }
}

/// Enforce `PRIMARY KEY` / `UNIQUE` constraints for an INSERT batch: the new rows must not
/// collide with each other or with the table's existing visible rows.
fn enforce_unique_on_insert(
    table: &TableSchema,
    new_rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if !table_has_unique_constraint(table, engine)? {
        return Ok(());
    }
    // Serialize concurrent writers of the same key *before* the snapshot scan: without this,
    // two READ COMMITTED inserts of the same key each scan a snapshot that does not see the other and
    // both commit a duplicate. The no-wait key lock makes the second writer abort here instead.
    lock_unique_keys(table, new_rows, engine, txn)?;
    // Fast path: probe each constraint's backing index for the new keys in O(log n), instead of
    // scanning + sorting the whole table. Falls back below when a constraint is not probe-eligible.
    if try_unique_by_index_probe(table, new_rows, engine, txn)? {
        return Ok(());
    }
    // The post-insert table = existing rows + the new rows; no new key may be held twice in it. The
    // existing rows are read with *latest-committed* visibility (not the txn's snapshot) so a row another
    // transaction committed after a REPEATABLE READ / SERIALIZABLE txn began is still seen — otherwise
    // a frozen snapshot lets a duplicate key commit. The key lock above already serialized any
    // concurrent writer of the same key.
    let mut all = scan_rows_committed(table, engine, txn)?;
    all.extend_from_slice(new_rows);
    enforce_unique_over_rows(table, &all, new_rows, engine, txn)
}

/// O(log n) uniqueness check: for each `PRIMARY KEY`/`UNIQUE` constraint, probe its backing index for
/// each new key with **latest-committed** visibility instead of scanning + sorting the whole table.
///
/// Returns `Ok(false)` — so [`enforce_unique_on_insert`] falls back to the full scan — unless EVERY
/// constraint is probe-eligible: a backing index exists and every participating key value is
/// index-equality-safe (`Float`/`NUMERIC` encode inconsistently, so a compare-equal duplicate could
/// be byte-unequal and slip past a byte-exact probe). Semantics then match [`enforce_unique_over_rows`]
/// exactly: a `NULL` key column means the row does not participate, and a collision — against a
/// committed row OR another new row in the batch — raises the same [`Error::ConstraintViolation`].
/// The caller already holds the per-key lock (`lock_unique_keys`) that serializes concurrent same-key
/// writers; the probe replaces the scan, not the lock, and its latest-committed view sees a key
/// committed after a `REPEATABLE READ`/`SERIALIZABLE` txn began (never a frozen snapshot).
fn try_unique_by_index_probe(
    table: &TableSchema,
    new_rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    struct Probe {
        kind: nusadb_core::ConstraintKind,
        name: String,
        columns: Vec<String>,
        ordinals: Vec<usize>,
        index: nusadb_core::IndexId,
    }
    let mut probes: Vec<Probe> = Vec::new();
    for constraint in checked_unique_constraints(table, engine, txn)? {
        // A NULLS NOT DISTINCT constraint must also detect NULL-key collisions; the backing index
        // does not index NULL keys, so an index probe cannot see them — take the scan path, which
        // evaluates NULL equality via `enforce_unique_over_rows`.
        if constraint.nulls_not_distinct {
            return Ok(false);
        }
        let ordinals = constraint_ordinals(table, &constraint.columns)?;
        let Some(index) = constraint_index(engine, &constraint)? else {
            return Ok(false); // no backing index for some constraint → take the scan path
        };
        probes.push(Probe {
            kind: constraint.kind,
            name: constraint.name,
            columns: constraint.columns,
            ordinals,
            index,
        });
    }
    // Eligibility: every participating key value must be index-equality-safe. A single Float/NUMERIC
    // key column disqualifies the whole table (fall back to the scan, which uses `eval::compare`).
    for probe in &probes {
        for row in new_rows {
            // Only non-NND constraints reach the probe path (NND takes the scan), so NULLs are
            // distinct here.
            if let Some(key) = unique_key(row, &probe.ordinals, false)
                && !key.iter().all(super::ops::is_hash_safe_value)
            {
                return Ok(false);
            }
        }
    }
    // Probe. New rows are not yet in any index (enforcement runs before `insert_into_indexes`), so an
    // index hit holding the key is always a distinct committed row. The probe covers every spelling
    // an index entry may hold the key in (a `CHAR(n)` entry written with its trailing blanks, see
    // `global_unique::probe_ranges`), so each row read is compared with the key.
    let schema = column_types(table);
    for probe in &probes {
        let key_types = ordinal_types(table, &probe.ordinals);
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        for row in new_rows {
            let Some(key) = unique_key(row, &probe.ordinals, false) else {
                continue; // a NULL key column: the row does not participate (NULL is distinct)
            };
            let encoded = index_key::encode_index_key(&key)?;
            if !seen.insert(encoded) {
                return Err(unique_violation_error(
                    probe.kind,
                    &probe.name,
                    &probe.columns,
                ));
            }
            for (_, tuple) in
                super::global_unique::key_entries(engine, txn, probe.index, &key, &key_types)?
            {
                let hit = row::decode(&tuple, &schema)?;
                if unique_key(&hit, &probe.ordinals, false).is_some_and(|k| unique_key_eq(&k, &key))
                {
                    return Err(unique_violation_error(
                        probe.kind,
                        &probe.name,
                        &probe.columns,
                    ));
                }
            }
        }
    }
    Ok(true)
}

/// The index that backs key constraint `c`: the index named after it, when that is the one the
/// constraint holds. `None` sends the caller to the scan path. A database written by an earlier
/// release may hold a constraint whose index is gone, and an index created since under the same
/// name is not the constraint's (it may hold only some rows).
pub(super) fn constraint_index(
    engine: &dyn StorageEngine,
    c: &nusadb_core::Constraint,
) -> Result<Option<nusadb_core::IndexId>, Error> {
    Ok(engine
        .lookup_table_index(c.table, &c.name)?
        .filter(|id| c.index == Some(*id)))
}

/// The `PRIMARY KEY`/`UNIQUE` duplicate-key error — shared by the scan path
/// ([`enforce_unique_over_rows`]) and the index-probe path so both raise a byte-identical message.
pub(super) fn unique_violation_error(
    kind: nusadb_core::ConstraintKind,
    name: &str,
    columns: &[String],
) -> Error {
    nusadb_core::Error::ConstraintViolation(format!(
        "duplicate key violates {} constraint \"{}\" on ({})",
        match kind {
            nusadb_core::ConstraintKind::PrimaryKey => "primary key",
            _ => "unique",
        },
        name,
        columns.join(", "),
    ))
    .into()
}

/// Take an exclusive key-level lock for every `PRIMARY KEY`/`UNIQUE` key `rows` will write,
/// so concurrent transactions writing the same key serialize on it. Combined with the snapshot scan
/// this closes the duplicate-key race at every isolation level: overlapping writers conflict on the
/// lock (the second aborts no-wait), and a writer that starts after another commits sees that row in
/// its own snapshot. A `NULL` key column does not participate (SQL treats `NULL` as distinct).
///
/// Every write of a key passes here, so this is also where a constraint the transaction defers
/// queues the keys for its commit-time check (`executor::deferred`): the lock is taken all the
/// same, and held to the end of the transaction, which is what makes that later check sound.
fn lock_unique_keys(
    table: &TableSchema,
    rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let deferral = super::deferred::table_state(engine, txn, table.id)?;
    #[allow(
        clippy::type_complexity,
        reason = "a local tuple of the per-constraint lock inputs, read once below"
    )]
    let constraints: Vec<(
        Vec<String>,
        Vec<usize>,
        bool,
        Option<super::deferred::ConstraintRef>,
    )> = engine
        .list_constraints_as_of(txn, table.id)?
        .into_iter()
        .filter(|c| {
            matches!(
                c.kind,
                nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
            )
        })
        .map(|c| {
            let r = super::deferred::ConstraintRef::unique(table.id, &c.name);
            let deferred = deferral.defers(&r).then_some(r);
            constraint_ordinals(table, &c.columns)
                .map(|ord| (c.columns, ord, c.nulls_not_distinct, deferred))
        })
        .collect::<Result<_, _>>()?;
    let mut queued: Vec<Vec<super::deferred::Pending>> =
        constraints.iter().map(|_| Vec::new()).collect();
    for row in rows {
        for ((columns, ordinals, nulls_not_distinct, deferred), queue) in
            constraints.iter().zip(&mut queued)
        {
            if let Some(key) = unique_key(row, ordinals, *nulls_not_distinct) {
                let key_hash = unique_key_hash(table, columns, &key);
                engine.lock_key(
                    txn,
                    table.id,
                    key_hash,
                    nusadb_core::engine::RowLockMode::Exclusive,
                )?;
                if deferred.is_some() {
                    queue.push(super::deferred::Pending::Key(key));
                }
            }
        }
    }
    for ((_, _, _, deferred), queue) in constraints.iter().zip(queued) {
        if let Some(r) = deferred {
            super::deferred::defer_keys(engine, txn, r, queue);
        }
    }
    // A key enforced across the partitions of a partitioned table is also locked in that table's
    // namespace, and checked when the statement ends (or at commit, when deferred).
    let globals = super::global_unique::leaf_globals(table, engine, txn)?;
    for g in globals.iter() {
        let mut keys = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(key) = g.key_of(row)? {
                g.scope.lock(&key, engine, txn)?;
                keys.push(key);
            }
        }
        if deferral.defers(&super::deferred::ConstraintRef::unique(
            table.id,
            &g.leaf_constraint,
        )) {
            super::global_unique::defer(&g.scope, keys, engine, txn);
        } else {
            super::global_unique::record(&g.scope, keys, engine, txn);
        }
    }
    Ok(())
}

/// The `PRIMARY KEY` / `UNIQUE` constraints of `table` a write must check now: every one but those
/// the transaction defers (whose keys [`lock_unique_keys`] queues instead).
fn checked_unique_constraints(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<nusadb_core::Constraint>, Error> {
    let deferral = super::deferred::table_state(engine, txn, table.id)?;
    Ok(engine
        .list_constraints_as_of(txn, table.id)?
        .into_iter()
        .filter(|c| {
            matches!(
                c.kind,
                nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
            ) && !deferral.defers(&super::deferred::ConstraintRef::unique(table.id, &c.name))
        })
        .collect())
}

/// A stable hash of a unique key (constraint identity + key values) for [`StorageEngine::lock_key`].
///
/// Numeric values are hashed by a common `f64` form because the uniqueness check's equality
/// (`eval::compare`) treats `Int(1)`, `Float(1.0)`, and `Numeric(1)` as the *same* key — hashing
/// their debug strings would let two cross-representation writers of the same key skip the lock.
/// Any residual collision only *over*-serializes (the real uniqueness scan still runs); it never
/// mis-enforces, so a coarse-but-consistent hash is safe.
pub(super) fn unique_key_hash(table: &TableSchema, columns: &[String], key: &[ast::Value]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    table.id.0.hash(&mut hasher);
    columns.hash(&mut hasher);
    for value in key {
        match value {
            ast::Value::Int(_) | ast::Value::Float(_) | ast::Value::Numeric(_) => {
                "num".hash(&mut hasher);
                crate::executor::agg::value_as_f64(value)
                    .to_bits()
                    .hash(&mut hasher);
            },
            other => format!("{other:?}").hash(&mut hasher),
        }
    }
    hasher.finish()
}

/// `ON CONFLICT DO NOTHING`: return the subset of `new_rows` that can be inserted without
/// violating any `PRIMARY KEY`/`UNIQUE` constraint — a row whose key (for some constraint) already
/// exists, in the table or in an earlier accepted row of this batch, is dropped. Rows are considered
/// in order, so the first of a set of colliding new rows is the one kept.
///
/// Key equality uses [`unique_key_cmp`] (the executor's total order) exactly as the enforcing path,
/// so a row this keeps would not have been rejected by [`enforce_unique_over_rows`]; a `NULL` key
/// column means the row does not participate in that constraint (NULL is distinct from everything).
fn keep_non_conflicting(
    table: &TableSchema,
    new_rows: Vec<Row>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    if !table_has_unique_constraint(table, engine)? {
        return Ok(new_rows);
    }
    let kept = keep_locally_non_conflicting(table, new_rows, engine, txn)?;
    let kept = keep_globally_non_conflicting(table, kept, engine, txn)?;
    after_conflict_snapshot();
    keep_unless_committed_since(table, kept, engine, txn)
}

#[cfg(test)]
thread_local! {
    /// Run once between an `ON CONFLICT` statement's snapshot read of the existing keys and its
    /// re-check of the keys it is about to insert, so a test can commit a concurrent insert of the
    /// same key in that window.
    pub(super) static AFTER_CONFLICT_SNAPSHOT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// The test hook [`AFTER_CONFLICT_SNAPSHOT`], taken and run once.
#[cfg(test)]
pub(super) fn after_conflict_snapshot() {
    if let Some(hook) = AFTER_CONFLICT_SNAPSHOT.with(|h| h.borrow_mut().take()) {
        hook();
    }
}

/// Without tests there is no hook.
#[cfg(not(test))]
pub(super) const fn after_conflict_snapshot() {}

/// The `PRIMARY KEY`/`UNIQUE` constraints of `table` that can arbitrate an `ON CONFLICT`: every
/// one that is not deferrable.
fn arbiter_constraints(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<nusadb_core::Constraint>, Error> {
    let deferral = super::deferred::table_state(engine, txn, table.id)?;
    Ok(engine
        .list_constraints_as_of(txn, table.id)?
        .into_iter()
        .filter(|c| {
            matches!(
                c.kind,
                nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
            ) && !deferral.deferrable(&super::deferred::ConstraintRef::unique(table.id, &c.name))
        })
        .collect())
}

/// Whether `txn` reads one snapshot for its whole life (`REPEATABLE READ`, `SERIALIZABLE`): such a
/// transaction cannot act on a row committed after that snapshot.
pub(super) fn reads_one_snapshot(engine: &dyn StorageEngine, txn: TxnId) -> bool {
    matches!(
        engine.txn_isolation(txn),
        Some(
            nusadb_core::IsolationLevel::RepeatableRead | nusadb_core::IsolationLevel::Serializable
        )
    )
}

/// For each of `rows` (none of whose keys the statement's snapshot holds), whether a row committed
/// since that snapshot holds one of its keys under one of `constraints`.
///
/// Every key is first locked exclusively, the lock the insert itself takes, so a concurrent writer
/// of the key that has not finished yet makes this statement fail with `40001` (locks do not wait),
/// and once the lock is held no other transaction can commit the key. The committed rows are then
/// read through each constraint's index, or once from the table when a key cannot be probed.
fn keys_committed_since(
    table: &TableSchema,
    rows: &[Row],
    constraints: &[nusadb_core::Constraint],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<bool>, Error> {
    let mut prepared = Vec::with_capacity(constraints.len());
    for c in constraints {
        let ordinals = constraint_ordinals(table, &c.columns)?;
        let key_types = ordinal_types(table, &ordinals);
        prepared.push((c, ordinals, constraint_index(engine, c)?, key_types));
    }
    for row in rows {
        for (c, ordinals, _, _) in &prepared {
            if let Some(key) = unique_key(row, ordinals, c.nulls_not_distinct) {
                engine.lock_key(
                    txn,
                    table.id,
                    unique_key_hash(table, &c.columns, &key),
                    nusadb_core::engine::RowLockMode::Exclusive,
                )?;
            }
        }
    }
    let schema = column_types(table);
    let mut committed: Option<Vec<Row>> = None;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut held = false;
        for (c, ordinals, index, key_types) in &prepared {
            let nnd = c.nulls_not_distinct;
            let Some(key) = unique_key(row, ordinals, nnd) else {
                continue;
            };
            let holds = |other: &Row| {
                unique_key(other, ordinals, nnd).is_some_and(|k| unique_key_eq(&k, &key))
            };
            // An index does not hold NULL keys, and a float or NUMERIC key may be spelled in more
            // than one byte form: those keys are compared with the table's rows instead.
            let probe = index.filter(|_| !nnd && key.iter().all(super::ops::is_hash_safe_value));
            held = if let Some(index) = probe {
                let mut found = false;
                for (_, tuple) in
                    super::global_unique::key_entries(engine, txn, index, &key, key_types)?
                {
                    if holds(&row::decode(&tuple, &schema)?) {
                        found = true;
                        break;
                    }
                }
                found
            } else {
                if committed.is_none() {
                    committed = Some(scan_rows_committed(table, engine, txn)?);
                }
                committed.iter().flatten().any(holds)
            };
            if held {
                break;
            }
        }
        out.push(held);
    }
    Ok(out)
}

/// The rows an upsert is about to insert because its snapshot holds none of their arbiter keys:
/// when another transaction committed one of those keys after the snapshot was taken, the insert
/// would fail with a duplicate key on the statement's own arbiter, and the row to update is one the
/// statement cannot see. That is a serialization failure (`40001`), retried like any other, at
/// every isolation level, whether the arbiter is a key constraint or a unique index.
fn refuse_arbiter_keys_committed_since(
    table: &TableSchema,
    arbiter: &super::unique_index::ArbiterKey,
    inserts: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if inserts.is_empty() {
        return Ok(());
    }
    if let Some((id, _)) = arbiter.index {
        return super::unique_index::refuse_keys_committed_since(
            table, id, arbiter, inserts, engine, txn,
        );
    }
    let mut wanted = arbiter.ordinals.clone();
    wanted.sort_unstable();
    let mut constraints = Vec::new();
    for c in arbiter_constraints(table, engine, txn)? {
        let mut got = constraint_ordinals(table, &c.columns)?;
        got.sort_unstable();
        if got == wanted && c.nulls_not_distinct == arbiter.nulls_not_distinct {
            constraints.push(c);
        }
    }
    if constraints.is_empty() {
        return Ok(());
    }
    if keys_committed_since(table, inserts, &constraints, engine, txn)?.contains(&true) {
        return Err(nusadb_core::Error::SerializationConflict { txn }.into());
    }
    Ok(())
}

/// The last step of [`keep_non_conflicting`]: the rows whose key another transaction committed
/// after the statement's snapshot was taken. The snapshot did not show that row, so the steps
/// before kept the new one, and inserting it would fail with a duplicate key. Under `READ
/// COMMITTED` the row is skipped, as one the snapshot showed would be; a transaction that reads one
/// snapshot for its whole life cannot act on a row it does not see, and fails with `40001`.
fn keep_unless_committed_since(
    table: &TableSchema,
    rows: Vec<Row>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    if rows.is_empty() {
        return Ok(rows);
    }
    let constraints = arbiter_constraints(table, engine, txn)?;
    if constraints.is_empty() {
        return Ok(rows);
    }
    let held = keys_committed_since(table, &rows, &constraints, engine, txn)?;
    if !held.contains(&true) {
        return Ok(rows);
    }
    if reads_one_snapshot(engine, txn) {
        return Err(nusadb_core::Error::SerializationConflict { txn }.into());
    }
    Ok(rows
        .into_iter()
        .zip(held)
        .filter_map(|(row, held)| (!held).then_some(row))
        .collect())
}

/// The part of [`keep_non_conflicting`] for the keys enforced across the partitions of a
/// partitioned table: a row whose key a live row of another partition (or an earlier row of the
/// statement, already written) holds is dropped. Each key is locked in its scope before the
/// partitions are read, so the read is not racing a writer of the same key.
fn keep_globally_non_conflicting(
    table: &TableSchema,
    rows: Vec<Row>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    let globals = super::global_unique::leaf_globals(table, engine, txn)?;
    if globals.is_empty() || rows.is_empty() {
        return Ok(rows);
    }
    // A deferrable key is no arbiter (as for a key of one table).
    let deferral = super::deferred::table_state(engine, txn, table.id)?;
    let arbiters: Vec<&super::global_unique::LeafGlobal> = globals
        .iter()
        .filter(|g| {
            !deferral.deferrable(&super::deferred::ConstraintRef::unique(
                table.id,
                &g.leaf_constraint,
            ))
        })
        .collect();
    if arbiters.is_empty() {
        return Ok(rows);
    }
    // Lock every key first, then list the partitions once and look the keys up.
    let mut probes = Vec::with_capacity(arbiters.len());
    for g in &arbiters {
        for row in &rows {
            if let Some(key) = g.key_of(row)? {
                g.scope.lock(&key, engine, txn)?;
            }
        }
        probes.push(super::global_unique::ScopeLeaves::load(
            &g.scope, engine, txn,
        )?);
    }
    let mut kept = Vec::with_capacity(rows.len());
    'rows: for row in rows {
        for (g, leaves) in arbiters.iter().zip(&probes) {
            if let Some(key) = g.key_of(&row)?
                && leaves.holder(&key, engine, txn)?.is_some()
            {
                continue 'rows;
            }
        }
        kept.push(row);
    }
    Ok(kept)
}

/// The part of [`keep_non_conflicting`] that compares the rows with `table`'s own.
fn keep_locally_non_conflicting(
    table: &TableSchema,
    new_rows: Vec<Row>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    // The key-column ordinals of each PK/UNIQUE constraint, plus its NULLS-NOT-DISTINCT flag. A
    // deferrable constraint is no arbiter: the kept rows are checked against it as usual (queued
    // for commit, when deferred), so a conflict on it is reported rather than skipped.
    let deferral = super::deferred::table_state(engine, txn, table.id)?;
    let constraints: Vec<(Vec<usize>, bool)> = engine
        .list_constraints_as_of(txn, table.id)?
        .into_iter()
        .filter(|c| {
            matches!(
                c.kind,
                nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
            ) && !deferral.deferrable(&super::deferred::ConstraintRef::unique(table.id, &c.name))
        })
        .map(|c| constraint_ordinals(table, &c.columns).map(|ord| (ord, c.nulls_not_distinct)))
        .collect::<Result<_, _>>()?;
    if constraints.is_empty() {
        return Ok(new_rows);
    }
    // Per constraint, a sorted set of the keys already present (existing rows + accepted rows), so a
    // collision is a binary search under the total order.
    let existing = scan_rows(table, engine, txn)?;
    let mut seen: Vec<Vec<Vec<ast::Value>>> = constraints
        .iter()
        .map(|(ordinals, nnd)| {
            let mut keys: Vec<Vec<ast::Value>> = existing
                .iter()
                .filter_map(|row| unique_key(row, ordinals, *nnd))
                .collect();
            keys.sort_by(|a, b| unique_key_cmp(a, b));
            keys
        })
        .collect();
    let mut kept = Vec::with_capacity(new_rows.len());
    for row in new_rows {
        let keys: Vec<Option<Vec<ast::Value>>> = constraints
            .iter()
            .map(|(ordinals, nnd)| unique_key(&row, ordinals, *nnd))
            .collect();
        let conflicts = keys.iter().enumerate().any(|(i, key)| {
            key.as_ref().is_some_and(|k| {
                seen.get(i).is_some_and(|set| {
                    set.binary_search_by(|probe| unique_key_cmp(probe, k))
                        .is_ok()
                })
            })
        });
        if conflicts {
            continue;
        }
        // Accept: record its keys so a later row in the same batch collides with it too.
        for (i, key) in keys.into_iter().enumerate() {
            if let (Some(k), Some(set)) = (key, seen.get_mut(i)) {
                let pos = set
                    .binary_search_by(|probe| unique_key_cmp(probe, &k))
                    .unwrap_or_else(|insert_at| insert_at);
                set.insert(pos, k);
            }
        }
        kept.push(row);
    }
    Ok(kept)
}

/// Enforce `PRIMARY KEY` / `UNIQUE` constraints for the rows a statement writes: in `rows`, the
/// table's state once the statement is done (the rows it writes included), no key one of `written`
/// holds may be held by any other row. A row with a `NULL` in any key column does not take part
/// (SQL `UNIQUE` treats `NULL` as distinct from everything), unless the constraint is `NULLS NOT
/// DISTINCT`.
///
/// Only the written keys are checked, as the index probe does: the rows a statement leaves alone
/// held no duplicate when they were written, and a constraint whose index an earlier release lost
/// may already hold one, which must not refuse every later write of another key. Keys are compared
/// under the executor's total order (`eval::compare`), so `-0.0`/`+0.0` and `NUMERIC` scale match as
/// they do everywhere else; the written keys are sorted once and each row is a binary search.
fn enforce_unique_over_rows(
    table: &TableSchema,
    rows: &[Row],
    written: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if written.is_empty() {
        return Ok(());
    }
    for constraint in &checked_unique_constraints(table, engine, txn)? {
        let ordinals = constraint_ordinals(table, &constraint.columns)?;
        let nnd = constraint.nulls_not_distinct;
        let mut keys: Vec<Vec<ast::Value>> = written
            .iter()
            .filter_map(|row| unique_key(row, &ordinals, nnd))
            .collect();
        keys.sort_by(|a, b| unique_key_cmp(a, b));
        keys.dedup_by(|a, b| unique_key_cmp(a, b) == std::cmp::Ordering::Equal);
        if keys.is_empty() {
            continue;
        }
        let mut holders = vec![0_usize; keys.len()];
        for row in rows {
            if let Some(k) = unique_key(row, &ordinals, nnd)
                && let Ok(i) = keys.binary_search_by(|p| unique_key_cmp(p, &k))
                && let Some(h) = holders.get_mut(i)
            {
                *h += 1;
                if *h > 1 {
                    return Err(unique_violation_error(
                        constraint.kind,
                        &constraint.name,
                        &constraint.columns,
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Reject a rewritten row whose new key collides with a row another transaction committed after this
/// txn's snapshot (the UPDATE / MERGE matched-update analogue of `enforce_unique_on_insert`).
/// The snapshot-based [`enforce_unique_over_rows`] cannot see such a row under REPEATABLE READ /
/// SERIALIZABLE. Checks the `new_rows` keys against the *latest-committed* state minus the rows this
/// statement itself rewrites, plus the new rows among themselves. The key lock the caller already
/// holds serializes any concurrent same-key writer.
///
/// "Rows this statement rewrites" are excluded two ways:
/// - by `rewritten` **tid** — the row version this statement saw; and
/// - by the **key its old image held** (`old_rows`, per PK/UNIQUE constraint) — a concurrent
///   transaction that committed an update to the same logical row gave it a *new* tid, so without
///   this the unchanged key "collides" with the newer committed version of the very row being
///   rewritten and a plain concurrent `UPDATE` misreports as a duplicate-key violation.
///
/// The key exclusion cannot hide a genuine duplicate: it fires only when the committed state of a
/// row this statement rewrites has changed, which makes the statement's later write to that stale
/// tid fail with the retryable serialization conflict (`40001`) before anything commits — the
/// exclusion exists purely so *that* honest error surfaces instead of a bogus dup-key.
fn enforce_new_keys_vs_committed(
    table: &TableSchema,
    rewritten: &HashSet<Tid>,
    old_rows: &[Row],
    new_rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if !table_has_unique_constraint(table, engine)? {
        return Ok(());
    }
    // Per PK/UNIQUE constraint checked now, the (sorted) keys the rewritten rows held before this
    // statement, plus its NULLS-NOT-DISTINCT flag (so a NULL old key matches under that mode).
    let constraints: Vec<(Vec<usize>, bool)> = checked_unique_constraints(table, engine, txn)?
        .into_iter()
        .map(|c| constraint_ordinals(table, &c.columns).map(|ord| (ord, c.nulls_not_distinct)))
        .collect::<Result<_, _>>()?;
    if constraints.is_empty() {
        return Ok(());
    }
    let old_keys: Vec<Vec<Vec<ast::Value>>> = constraints
        .iter()
        .map(|(ordinals, nnd)| {
            let mut keys: Vec<Vec<ast::Value>> = old_rows
                .iter()
                .filter_map(|row| unique_key(row, ordinals, *nnd))
                .collect();
            keys.sort_by(|a, b| unique_key_cmp(a, b));
            keys
        })
        .collect();
    let holds_a_rewritten_key = |row: &Row| {
        constraints
            .iter()
            .zip(&old_keys)
            .any(|((ordinals, nnd), keys)| {
                unique_key(row, ordinals, *nnd).is_some_and(|key| {
                    keys.binary_search_by(|probe| unique_key_cmp(probe, &key))
                        .is_ok()
                })
            })
    };
    let mut universe: Vec<Row> = scan_table_committed(table, engine, txn)?
        .into_iter()
        .filter(|(tid, row)| !rewritten.contains(tid) && !holds_a_rewritten_key(row))
        .map(|(_, row)| row)
        .collect();
    universe.extend_from_slice(new_rows);
    enforce_unique_over_rows(table, &universe, new_rows, engine, txn)
}

/// O(log n) uniqueness re-check for an UPDATE/MERGE: probe each PK/UNIQUE constraint's backing index
/// for the rewritten rows' NEW keys with latest-committed visibility, instead of scanning + sorting
/// the whole table. The unified index probe subsumes BOTH the snapshot whole-table check
/// ([`enforce_unique_over_rows`] over the post-update image) and the latest-committed check
/// ([`enforce_new_keys_vs_committed`]): a duplicate is a duplicate against the state the statement
/// will actually commit into, and the latest-committed view (plus this txn's own writes) is exactly
/// that state.
///
/// Returns `Ok(false)` — so the caller runs the unchanged scan-based checks — unless every constraint
/// is probe-eligible (a backing index and index-equality-safe new keys). A hit is a duplicate UNLESS
/// it is a row this statement is itself rewriting, excluded exactly as [`enforce_new_keys_vs_committed`]
/// does: by rewritten `Tid` (the version this statement saw) OR by an old key one of the rewritten
/// rows held (a concurrent update gave that logical row a new `Tid`, so the unchanged key must not
/// read as a duplicate — the stale write then fails with the retryable `40001` instead). New rows are
/// checked against each other via a `HashSet` of encoded keys. The caller already holds the per-key
/// lock (`lock_unique_keys`).
fn try_update_unique_by_index_probe(
    table: &TableSchema,
    rewritten: &HashSet<Tid>,
    old_rows: &[Row],
    new_rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    struct Probe {
        kind: nusadb_core::ConstraintKind,
        name: String,
        columns: Vec<String>,
        ordinals: Vec<usize>,
        index: nusadb_core::IndexId,
    }
    let mut probes: Vec<Probe> = Vec::new();
    for constraint in checked_unique_constraints(table, engine, txn)? {
        // A NULLS NOT DISTINCT constraint needs NULL-key collision detection the backing index cannot
        // probe → take the scan path.
        if constraint.nulls_not_distinct {
            return Ok(false);
        }
        let ordinals = constraint_ordinals(table, &constraint.columns)?;
        let Some(index) = constraint_index(engine, &constraint)? else {
            return Ok(false);
        };
        probes.push(Probe {
            kind: constraint.kind,
            name: constraint.name,
            columns: constraint.columns,
            ordinals,
            index,
        });
    }
    for probe in &probes {
        for row in new_rows {
            // Only non-NND constraints reach the probe path (NND takes the scan), so NULLs are
            // distinct here.
            if let Some(key) = unique_key(row, &probe.ordinals, false)
                && !key.iter().all(super::ops::is_hash_safe_value)
            {
                return Ok(false);
            }
        }
    }
    // The (sorted) keys the rewritten rows held before this statement, per constraint — a committed
    // row still holding one of these is the concurrently-reversioned version of a row we are
    // rewriting, so it must be excluded (mirrors `enforce_new_keys_vs_committed`).
    let old_keys: Vec<Vec<Vec<ast::Value>>> = probes
        .iter()
        .map(|probe| {
            let mut keys: Vec<Vec<ast::Value>> = old_rows
                .iter()
                .filter_map(|row| unique_key(row, &probe.ordinals, false))
                .collect();
            keys.sort_by(|a, b| unique_key_cmp(a, b));
            keys
        })
        .collect();
    let holds_a_rewritten_key = |row: &Row| {
        probes.iter().zip(&old_keys).any(|(probe, keys)| {
            unique_key(row, &probe.ordinals, false)
                .is_some_and(|key| keys.binary_search_by(|p| unique_key_cmp(p, &key)).is_ok())
        })
    };
    let schema = column_types(table);
    for probe in &probes {
        let key_types = ordinal_types(table, &probe.ordinals);
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        for row in new_rows {
            let Some(key) = unique_key(row, &probe.ordinals, false) else {
                continue;
            };
            let encoded = index_key::encode_index_key(&key)?;
            if !seen.insert(encoded) {
                return Err(unique_violation_error(
                    probe.kind,
                    &probe.name,
                    &probe.columns,
                ));
            }
            // Every spelling an entry may hold the key in (see `global_unique::probe_ranges`).
            for (tid, tuple) in
                super::global_unique::key_entries(engine, txn, probe.index, &key, &key_types)?
            {
                if rewritten.contains(&tid) {
                    continue; // the version this statement is itself rewriting
                }
                let hit = row::decode(&tuple, &schema)?;
                if !unique_key(&hit, &probe.ordinals, false)
                    .is_some_and(|k| unique_key_eq(&k, &key))
                {
                    continue; // another key the range holds
                }
                if holds_a_rewritten_key(&hit) {
                    continue; // a concurrently-reversioned copy of a row being rewritten
                }
                return Err(unique_violation_error(
                    probe.kind,
                    &probe.name,
                    &probe.columns,
                ));
            }
        }
    }
    Ok(true)
}

/// The types of `table`'s columns at `ordinals`, in that order.
pub(super) fn ordinal_types(table: &TableSchema, ordinals: &[usize]) -> Vec<ColumnType> {
    ordinals
        .iter()
        .filter_map(|&i| table.columns.get(i).map(|c| c.ty))
        .collect()
}

/// Whether `table` has any `PRIMARY KEY` / `UNIQUE` constraint to enforce (avoids a needless scan).
/// Uses the treaty existence check so the engine answers from its catalog without cloning the whole
/// constraint list on every INSERT/UPDATE.
fn table_has_unique_constraint(
    table: &TableSchema,
    engine: &dyn StorageEngine,
) -> Result<bool, Error> {
    Ok(engine.has_unique_constraint(table.id)?)
}

/// Whether an `UPDATE` whose assigned columns are `set_cols` can change any `PRIMARY KEY` / `UNIQUE`
/// key of `table` — the gate for the whole-table uniqueness check on the update path. When no
/// assigned column participates in a unique/PK constraint, the SET cannot alter any key, so a table
/// that was unique before the update stays unique without materializing and re-sorting every row.
fn update_touches_unique_columns(
    table: &TableSchema,
    set_cols: &HashSet<usize>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    for constraint in engine.list_constraints_as_of(txn, table.id)? {
        if !matches!(
            constraint.kind,
            nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
        ) {
            continue;
        }
        if constraint_ordinals(table, &constraint.columns)?
            .iter()
            .any(|ordinal| set_cols.contains(ordinal))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The rows of `new_rows` that hold, under some `PRIMARY KEY` or `UNIQUE` constraint of `table`, a
/// key other than the one their old image (`old_rows`, same order) held. Every row is kept when the
/// old images are not there to compare with.
fn rows_changing_a_unique_key(
    table: &TableSchema,
    old_rows: &[Row],
    new_rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    if old_rows.len() != new_rows.len() {
        return Ok(new_rows.to_vec());
    }
    let mut keys = Vec::new();
    for c in engine.list_constraints_as_of(txn, table.id)? {
        if matches!(
            c.kind,
            nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
        ) {
            keys.push((
                constraint_ordinals(table, &c.columns)?,
                c.nulls_not_distinct,
            ));
        }
    }
    Ok(old_rows
        .iter()
        .zip(new_rows)
        .filter(|(old, new)| {
            keys.iter().any(|(ordinals, nnd)| {
                match (
                    unique_key(old, ordinals, *nnd),
                    unique_key(new, ordinals, *nnd),
                ) {
                    (Some(a), Some(b)) => !unique_key_eq(&a, &b),
                    (None, None) => false,
                    _ => true,
                }
            })
        })
        .map(|(_, new)| new.clone())
        .collect())
}

/// The key tuple of `row` for a constraint's columns. With the standard `NULLS DISTINCT` semantics
/// (`nulls_not_distinct = false`), a `NULL` key column yields `None` — such a row does not participate
/// in `UNIQUE`, since `NULL` is distinct from everything, including `NULL`. With `NULLS NOT DISTINCT`,
/// a `NULL` is a real key value (`NULL` equals `NULL`), so the row participates: `NULL` columns are
/// carried as `Value::Null` and the key is always `Some`.
pub(super) fn unique_key(
    row: &Row,
    ordinals: &[usize],
    nulls_not_distinct: bool,
) -> Option<Vec<ast::Value>> {
    let mut key = Vec::with_capacity(ordinals.len());
    for &ordinal in ordinals {
        match row.get(ordinal) {
            Some(ast::Value::Null) | None => {
                if !nulls_not_distinct {
                    return None;
                }
                key.push(ast::Value::Null);
            },
            Some(value) => key.push(value.clone()),
        }
    }
    Some(key)
}

/// Equality of two non-NULL key tuples, using the executor's total-order comparison.
pub(super) fn unique_key_eq(a: &[ast::Value], b: &[ast::Value]) -> bool {
    a.len() == b.len() && unique_key_cmp(a, b) == std::cmp::Ordering::Equal
}

/// Lexicographic total order over two equal-length key tuples, via the executor's `compare` (so the
/// uniqueness sort and the `eq` check share one definition of "same key").
pub(super) fn unique_key_cmp(a: &[ast::Value], b: &[ast::Value]) -> std::cmp::Ordering {
    a.iter()
        .zip(b)
        .map(|(x, y)| eval::compare(x, y))
        .find(|ordering| *ordering != std::cmp::Ordering::Equal)
        // Zipping stops at the shorter tuple, so a prefix match would otherwise report `Equal` for
        // keys of different width. Length decides, as it does for arrays — a caller that sorts or
        // searches on this ordering inherits the guard rather than having to remember it.
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

/// Resolve a constraint's column names to their ordinals in `table` (declaration order). The names
/// come from the catalog, so they always resolve; a miss is an internal inconsistency.
pub(super) fn constraint_ordinals(
    table: &TableSchema,
    columns: &[String],
) -> Result<Vec<usize>, Error> {
    columns
        .iter()
        .map(|name| {
            table
                .columns
                .iter()
                .position(|c| &c.name == name)
                .ok_or_else(|| {
                    nusadb_core::Error::ConstraintViolation(format!(
                        "constraint references unknown column \"{name}\""
                    ))
                    .into()
                })
        })
        .collect()
}

// === FOREIGN KEY enforcement ======================================

/// The schema of a table by id as `txn` sees it (FK enforcement scans the *other* table, which the
/// caller only knows by [`TableId`]). Another transaction's uncommitted change to that table is not
/// visible, so its committed rows are decoded under the layout they were written in.
pub(super) fn schema_by_id(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: nusadb_core::TableId,
) -> Result<Option<TableSchema>, Error> {
    Ok(engine.lookup_table_by_id_as_of(txn, table)?)
}

/// The ordinals of a table's `PRIMARY KEY` columns (a foreign key references the parent's PK), or
/// `None` if the table has no primary key.
fn primary_key_ordinals(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Vec<usize>>, Error> {
    let pk = engine
        .list_constraints_as_of(txn, table.id)?
        .into_iter()
        .find(|c| matches!(c.kind, nusadb_core::ConstraintKind::PrimaryKey));
    match pk {
        Some(constraint) => Ok(Some(constraint_ordinals(table, &constraint.columns)?)),
        None => Ok(None),
    }
}

/// The ordinals (into `parent`) of the columns a foreign key references — the explicit referenced
/// `UNIQUE`/`PRIMARY KEY` columns the engine recorded, or the parent's `PRIMARY KEY` when none were
/// recorded. `None` only when the parent has no primary key and the FK named no columns —
/// nothing can reference such a parent.
pub(super) fn fk_parent_ordinals(
    parent: &TableSchema,
    fk: &nusadb_core::ForeignKeyDef,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Vec<usize>>, Error> {
    if fk.parent_columns.is_empty() {
        primary_key_ordinals(parent, engine, txn)
    } else {
        Ok(Some(constraint_ordinals(parent, &fk.parent_columns)?))
    }
}

/// Lock the parent key `key` (at `ordinals` of `parent`) that a foreign key references. A child
/// write holds the lock shared for each parent it points at; a parent delete, or an update that
/// changes a referenced key, holds it exclusive for the key it removes. The engine's locks do not
/// wait, so of a child write and a parent change racing on one key, whichever locks second fails
/// with a serialization conflict and neither commits beside the other. Writes that do not touch the
/// key (a child of another parent, a parent update of other columns) take no conflicting lock.
pub(super) fn lock_referenced_key(
    parent: &TableSchema,
    ordinals: &[usize],
    key: &[ast::Value],
    mode: nusadb_core::engine::RowLockMode,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let columns: Vec<String> = ordinals
        .iter()
        .filter_map(|&i| parent.columns.get(i).map(|c| c.name.clone()))
        .collect();
    engine.lock_key(txn, parent.id, unique_key_hash(parent, &columns, key), mode)?;
    Ok(())
}

/// [`lock_referenced_key`] in exclusive mode for each parent key a delete or key change removes.
fn lock_removed_keys(
    parent: &TableSchema,
    ordinals: &[usize],
    keys: &[Vec<ast::Value>],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for key in keys {
        lock_referenced_key(
            parent,
            ordinals,
            key,
            nusadb_core::engine::RowLockMode::Exclusive,
            engine,
            txn,
        )?;
    }
    Ok(())
}

/// Enforce that every foreign key on `table` references an existing parent row, for the rows being
/// written by an INSERT/UPDATE. A row whose FK columns contain a `NULL` does not reference
/// anything (MATCH SIMPLE) and is skipped. Each parent key is looked up in an index over the
/// referenced columns where one can answer for it, else by one walk of the parent (see
/// [`parents_hold_all`]).
///
/// `pending` is the set of rows this statement is about to write, and it counts as parent material
/// for a key pointing back at `table` itself. A statement loading a tree into a self-referencing
/// table carries the parent and the child together, and arrival order should not decide whether it
/// is accepted. Passing the rows in — rather than checking after they are written — keeps the
/// guarantee that a refused statement writes nothing, which matters because a statement error
/// inside an explicit transaction leaves that transaction open rather than undoing it. Callers with
/// nothing pending pass `&[]`.
///
/// The scope is one call, not one statement, and for `COPY` those differ: it loads in batches and
/// each batch sees only its own rows, so a child separated from its parent by a batch boundary is
/// still refused. `INSERT ... SELECT` into such a table is buffered whole rather than streamed, so
/// it does not have that seam.
///
/// A foreign key the transaction defers takes the same shared parent-key locks, then queues the
/// rows' keys for its commit-time check instead of looking for the parents now.
pub(super) fn enforce_fk_on_child_write(
    table: &TableSchema,
    rows: &[Row],
    pending: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    check_fk_children(table, rows, pending, true, engine, txn)
}

/// [`enforce_fk_on_child_write`] for the rows a table already holds when a foreign key is added
/// to it or copied onto it: always checked now, deferrable or not.
pub(super) fn validate_fk_child_rows(
    table: &TableSchema,
    rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    check_fk_children(table, rows, &[], false, engine, txn)
}

/// A foreign key whose `side` (`referencing` or `referenced`) table no longer exists constrains
/// nothing: no row can be on that end. Such a key is left by an earlier build's
/// `DROP SCHEMA ... CASCADE`; it is skipped, and the engine removes it the next time the database
/// opens.
fn dangling_foreign_key(name: &str, side: &str) {
    tracing::warn!(
        constraint = %name,
        "foreign key \"{name}\" is skipped: its {side} table no longer exists; it is removed the \
         next time the database opens"
    );
}

fn check_fk_children(
    table: &TableSchema,
    rows: &[Row],
    pending: &[Row],
    honour_deferral: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let fks: Vec<_> = engine
        .list_foreign_keys_as_of(txn, table.id)?
        .into_iter()
        .filter(|fk| fk.child_table == table.id)
        .collect();
    if fks.is_empty() {
        return Ok(());
    }
    let deferral = if honour_deferral {
        super::deferred::table_state(engine, txn, table.id)?
    } else {
        super::deferred::TableDeferral::default()
    };
    for fk in fks {
        let child_ordinals = constraint_ordinals(table, &fk.child_columns)?;
        let Some(parent) = schema_by_id(engine, txn, fk.parent_table)? else {
            dangling_foreign_key(&fk.name, "referenced");
            continue;
        };
        let Some(parent_key) = fk_parent_ordinals(&parent, &fk, engine, txn)? else {
            return Err(nusadb_core::Error::ConstraintViolation(format!(
                "foreign key \"{}\": parent table \"{}\" has no referenced key",
                fk.name, parent.name
            ))
            .into());
        };
        // Hold each referenced parent key before looking for it, then look in the latest committed
        // state rather than this transaction's snapshot: a parent deleted after the snapshot was
        // taken is gone, and once the key is held no other transaction can remove it before this
        // one ends.
        let constraint = super::deferred::ConstraintRef::foreign_key(table.id, &fk.name);
        let deferred = deferral.defers(&constraint);
        let mut queued = Vec::new();
        for row in rows {
            if let Some(key) = unique_key(row, &child_ordinals, false) {
                lock_referenced_key(
                    &parent,
                    &parent_key,
                    &key,
                    nusadb_core::engine::RowLockMode::Shared,
                    engine,
                    txn,
                )?;
                if deferred {
                    queued.push(super::deferred::Pending::Key(key));
                }
            }
        }
        if deferred {
            super::deferred::defer_keys(engine, txn, &constraint, queued);
            continue;
        }
        // Rows this statement is adding to the parent table count as parents. They only can be
        // when the key points back at this same table; a key to another table is unaffected by
        // what this statement writes here.
        let self_referencing = fk.parent_table == table.id;
        let pending = if self_referencing { pending } else { &[] };
        // Each referenced key once, less the keys the statement's own rows hold.
        //
        // Keys are ranked by `unique_key_cmp`, the comparison the equality check itself uses, so
        // the answer does not depend on how a key is found. The ordering is a sound one to search
        // because a key position holds one value variant (a column has a single type) and
        // `compare` is a total order within a variant. Across variants it is not transitive (an
        // exact `NUMERIC` and an `INT` can each compare equal to the same `FLOAT` while differing
        // from each other), which a binary search would not survive; that is unreachable here, and
        // worth knowing before this ordering is reused somewhere columns do mix.
        let mut wanted: Vec<Vec<ast::Value>> = rows
            .iter()
            .filter_map(|row| unique_key(row, &child_ordinals, false))
            .collect();
        wanted.sort_by(|a, b| unique_key_cmp(a, b));
        wanted.dedup_by(|a, b| unique_key_cmp(a, b) == std::cmp::Ordering::Equal);
        if !pending.is_empty() && !wanted.is_empty() {
            let mut held: Vec<Vec<ast::Value>> = pending
                .iter()
                .filter_map(|prow| unique_key(prow, &parent_key, false))
                .collect();
            held.sort_by(|a, b| unique_key_cmp(a, b));
            wanted.retain(|key| held.binary_search_by(|k| unique_key_cmp(k, key)).is_err());
        }
        if wanted.is_empty() {
            continue;
        }
        // The rest are looked up in the latest committed state, by key in the parent's index when
        // it can answer for them, so a write of a few children does not read a large parent.
        if !parents_hold_all(
            table,
            &child_ordinals,
            &parent,
            &parent_key,
            &wanted,
            engine,
            txn,
        )? {
            return Err(nusadb_core::Error::ConstraintViolation(format!(
                "insert or update on \"{}\" violates foreign key \"{}\": no matching row in \"{}\"",
                table.name,
                fk_declared_name(table, &fk.name, engine, txn)?,
                parent.name
            ))
            .into());
        }
    }
    Ok(())
}

/// Whether a key value read from a child column of type `child` can be looked up by its index
/// bytes in an index over a parent column of type `parent`: both types hold only values whose equal
/// values share one byte form, and both hold the same kind of value (integers of any width, text of
/// any length, or the same type otherwise).
fn probes_alike(child: ColumnType, parent: ColumnType) -> bool {
    use nusadb_core::ColumnType as T;
    if !super::ops::is_hash_safe_key_type(child) || !super::ops::is_hash_safe_key_type(parent) {
        return false;
    }
    matches!(
        (child, parent),
        (
            T::Int | T::SmallInt | T::BigInt,
            T::Int | T::SmallInt | T::BigInt
        ) | (
            T::Text | T::VarChar(_) | T::Char(_),
            T::Text | T::VarChar(_) | T::Char(_)
        )
    ) || child == parent
}

/// Whether live parent rows hold every key of `wanted` at `parent_ordinals`, in the latest committed
/// state plus the transaction's own writes. `wanted` is sorted by [`unique_key_cmp`], deduplicated,
/// and holds no NULL.
///
/// The keys are probed in an index when one covers exactly the referenced columns, every key column
/// can be probed (see [`probes_alike`]), and the statement looks up few keys against the parent's
/// size. Otherwise the parent is walked once (see [`walk_parent_for_keys`]). Both answer alike: a
/// probe compares every row it reads with the key, as the walk does.
fn parents_hold_all(
    child: &TableSchema,
    child_ordinals: &[usize],
    parent: &TableSchema,
    parent_ordinals: &[usize],
    wanted: &[Vec<ast::Value>],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    let alike = child_ordinals.len() == parent_ordinals.len()
        && child_ordinals.iter().zip(parent_ordinals).all(|(&c, &p)| {
            match (child.columns.get(c), parent.columns.get(p)) {
                (Some(c), Some(p)) => probes_alike(c.ty, p.ty),
                _ => false,
            }
        });
    // A probe costs a descent of the index; a walk costs a pass over the parent. Past one key in
    // eight of the parent's rows the walk is the cheaper.
    let few = wanted.len() <= 64
        || wanted.len().saturating_mul(8)
            <= usize::try_from(engine.approx_row_count(parent.id)?).unwrap_or(usize::MAX);
    if alike && few {
        let columns: Vec<String> = parent_ordinals
            .iter()
            .filter_map(|&i| parent.columns.get(i).map(|c| c.name.clone()))
            .collect();
        if let Some((id, order)) = super::deferred::index_over(parent, &columns, None, engine, txn)?
        {
            let probe_types: Vec<ColumnType> = order
                .iter()
                .filter_map(|&i| parent_ordinals.get(i))
                .filter_map(|&o| parent.columns.get(o).map(|c| c.ty))
                .collect();
            let types = column_types(parent);
            for key in wanted {
                crate::cancel::check()?;
                let probe: Vec<ast::Value> =
                    order.iter().filter_map(|&i| key.get(i).cloned()).collect();
                let mut held = false;
                // Every spelling an entry may hold the key in (see `global_unique::probe_ranges`).
                for (_, tuple) in
                    super::global_unique::key_entries(engine, txn, id, &probe, &probe_types)?
                {
                    // An entry may belong to an older version of a row whose key has moved since.
                    let row = row::decode(&tuple, &types)?;
                    if unique_key(&row, parent_ordinals, false)
                        .is_some_and(|k| unique_key_eq(&k, key))
                    {
                        held = true;
                        break;
                    }
                }
                if !held {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
    }
    walk_parent_for_keys(parent, parent_ordinals, wanted, engine, txn)
}

/// [`parents_hold_all`] by one walk over the parent's live rows. Only the key columns are decoded;
/// each row's key is searched for in `wanted`, and the walk stops once every wanted key is found,
/// so one key held by an early row costs that much of the parent and no more.
fn walk_parent_for_keys(
    parent: &TableSchema,
    parent_ordinals: &[usize],
    wanted: &[Vec<ast::Value>],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    let types = column_types(parent);
    // The key columns in stored order, and per key position its place among them.
    let mut keep: Vec<usize> = parent_ordinals.to_vec();
    keep.sort_unstable();
    keep.dedup();
    let at: Vec<usize> = parent_ordinals
        .iter()
        .filter_map(|o| keep.binary_search(o).ok())
        .collect();
    let mut found = vec![false; wanted.len()];
    let mut left = wanted.len();
    let mut scan = engine.scan_committed(txn, parent.id)?;
    while let Some((_, tuple)) = scan.try_next()? {
        crate::cancel::check()?;
        #[cfg(test)]
        super::scan::TABLE_ROWS_READ.with(|n| n.set(n.get() + 1));
        let cols = row::decode_projected(&tuple, &types, &keep)?;
        // A parent key holding NULL matches no wanted key, which never holds one.
        let held: Option<Vec<&ast::Value>> = at
            .iter()
            .map(|&i| cols.get(i).filter(|v| !matches!(v, ast::Value::Null)))
            .collect();
        let Some(held) = held else {
            continue;
        };
        let hit = wanted.binary_search_by(|key| {
            key.iter()
                .zip(&held)
                .map(|(k, v)| eval::compare(k, v))
                .find(|ordering| *ordering != std::cmp::Ordering::Equal)
                .unwrap_or_else(|| key.len().cmp(&held.len()))
        });
        if let Ok(i) = hit
            && let Some(slot) = found.get_mut(i)
            && !*slot
        {
            *slot = true;
            left -= 1;
            if left == 0 {
                return Ok(true);
            }
        }
    }
    Ok(left == 0)
}

/// The name a violation of the foreign key `name` that `child` declares reports: a partition's copy
/// of its partitioned parent's key is named as the parent declared it.
pub(super) fn fk_declared_name(
    child: &TableSchema,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<String, Error> {
    super::ddl::declared_constraint_name(
        child,
        name,
        super::ddl::CopiedConstraint::ForeignKey,
        engine,
        txn,
    )
}

pub(super) use crate::analyzer::EmptyCatalog;

/// Enforce every `CHECK` constraint declared on `table` against the `rows` about to be written.
/// Each constraint persists its predicate as canonical SQL; we re-parse and type-check it
/// against the table's column scope, then evaluate it per row. A row passes when the predicate is
/// `TRUE` *or* `NULL` (SQL's three-valued CHECK semantics) — only an explicit `FALSE` is a
/// violation. Shared by INSERT, COPY, and UPDATE so every write path enforces it identically.
pub(super) fn enforce_check_on_write(
    table: &TableSchema,
    rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let checks = compile_checks(table, engine, txn)?;
    enforce_compiled_checks(&checks, table, rows, engine, txn)
}

/// The `CHECK` constraints of `table`, each with its predicate analyzed against the table's
/// columns, for [`enforce_compiled_checks`]: a write path that checks rows one at a time compiles
/// them once.
pub(super) fn compile_checks(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, crate::planner::TypedExpr)>, Error> {
    engine
        .list_constraints_as_of(txn, table.id)?
        .into_iter()
        .filter(|c| {
            c.kind == nusadb_core::engine::ConstraintKind::Check
                && !super::exclusion::is_exclusion(c)
        })
        .map(|c| {
            let bytes = c.expr.ok_or_else(|| {
                nusadb_core::Error::ConstraintViolation(format!(
                    "check constraint \"{}\" has no stored predicate",
                    c.name
                ))
            })?;
            let sql = String::from_utf8(bytes).map_err(|_| {
                nusadb_core::Error::ConstraintViolation(format!(
                    "check constraint \"{}\" has a corrupt (non-UTF-8) predicate",
                    c.name
                ))
            })?;
            let typed = crate::analyzer::analyze_check_predicate(&sql, table, &EmptyCatalog)?;
            Ok::<_, Error>((c.name, typed))
        })
        .collect()
}

/// [`enforce_check_on_write`] with the checks [`compile_checks`] returned. A violation names the
/// constraint as it was declared: a partition's copy of its partitioned parent's `CHECK` reports
/// the parent's name.
pub(super) fn enforce_compiled_checks(
    checks: &[(String, crate::planner::TypedExpr)],
    table: &TableSchema,
    rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for row in rows {
        for (name, predicate) in checks {
            if matches!(eval::eval(predicate, row)?, ast::Value::Bool(false)) {
                let declared = super::ddl::declared_constraint_name(
                    table,
                    name,
                    super::ddl::CopiedConstraint::Check,
                    engine,
                    txn,
                )?;
                return Err(nusadb_core::Error::ConstraintViolation(format!(
                    "new row for \"{}\" violates check constraint \"{declared}\"",
                    table.name
                ))
                .into());
            }
        }
    }
    Ok(())
}

/// The error for a `BEFORE` row trigger that skipped (returned `NULL` for) a row a referential
/// action must change: leaving it would break the foreign key the action enforces.
fn skipped_referential_action(child: &TableSchema) -> Error {
    Error::Coded {
        message: format!(
            "a BEFORE trigger on \"{}\" skipped a row a referential action must change",
            child.name
        ),
        sqlstate: "27000",
    }
}

/// The columns of `table` in a foreign key it declares or in a unique key.
fn key_columns(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<usize>, Error> {
    let mut columns = Vec::new();
    for fk in engine.list_foreign_keys_as_of(txn, table.id)? {
        if fk.child_table == table.id {
            columns.extend(constraint_ordinals(table, &fk.child_columns)?);
        }
    }
    for c in engine.list_constraints_as_of(txn, table.id)? {
        if matches!(
            c.kind,
            nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
        ) {
            columns.extend(constraint_ordinals(table, &c.columns)?);
        }
    }
    Ok(columns)
}

/// Cascade-delete `rows` from `child`, firing the child table's row-level DELETE triggers around
/// each write. A referential action must not bypass the child's
/// audit/validation triggers the way a raw `engine.delete` would. Statement-level child triggers are
/// intentionally not fired: a cascade is a side effect of the parent statement, and firing them
/// inside the per-parent-row enforcement loop would fire them more than once.
fn cascade_delete_children(
    child: &TableSchema,
    rows: Vec<(Tid, Row)>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let triggers = super::trigger::load_table_triggers(
        &child.schema,
        &child.name,
        ast::TriggerEvent::Delete,
        engine,
        txn,
    )?;
    let mut deleted: Vec<Row> = Vec::with_capacity(rows.len());
    for (tid, row) in rows {
        if triggers.fire_row_before(child, Some(&row), None, engine, txn)? == BeforeRow::Skip {
            return Err(skipped_referential_action(child));
        }
        engine.delete(txn, child.id, tid)?;
        if triggers.has_after_row() {
            triggers.fire_row_after(child, Some(&row), None, engine, txn)?;
        }
        deleted.push(row);
    }
    // Incremental view maintenance: remove the cascade-deleted rows from any view over
    // the child. The child's secondary-index entries are left in place — the per-tid
    // visibility filter hides them, and VACUUM reclaims them — exactly as `run_delete` does.
    super::ivm::maintain_on_change(child, &[], &deleted, engine, txn)?;
    Ok(())
}

/// Cascade-update `changes` (each `(tid, old, new)`) on `child`, firing the child table's row-level
/// UPDATE triggers around each write, for `ON ... CASCADE` (key rewrite) and
/// `ON ... SET NULL`. See [`cascade_delete_children`] for why statement-level triggers are not fired.
fn cascade_update_children(
    child: &TableSchema,
    changes: Vec<(Tid, Row, Row)>,
    statement_rows: &HashSet<(nusadb_core::TableId, Tid)>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(Tid, Row, Row)>, Error> {
    // A row the statement itself rewrites would be written again by the statement after this
    // action, discarding the action's change: refuse rather than leave its reference behind.
    if changes
        .iter()
        .any(|(tid, _, _)| statement_rows.contains(&(child.id, *tid)))
    {
        return Err(nusadb_core::Error::ConstraintViolation(format!(
            "an ON UPDATE action would change a row of \"{}\" that this statement also \
             updates; give that row its new values in this statement instead",
            child.name
        ))
        .into());
    }
    let triggers = super::trigger::load_table_triggers(
        &child.schema,
        &child.name,
        ast::TriggerEvent::Update,
        engine,
        txn,
    )?;
    let child_types = column_types(child);
    let index_targets = secondary_index_targets(child, engine, txn)?;
    // A BEFORE trigger may change other columns of the row the action writes, but not its keys:
    // the action computed the foreign key values.
    let keys = if triggers.has_before_row() {
        key_columns(child, engine, txn)?
    } else {
        Vec::new()
    };
    // The child's unique key columns: a rewritten row whose key changes is locked (and queued,
    // for a deferred or partition-spanning key) before it is written, and checked once every row
    // of the action is written, so keys the action moves between rows do not count twice.
    let unique_columns: Vec<usize> = if table_has_unique_constraint(child, engine)? {
        let mut columns = Vec::new();
        for c in engine.list_constraints_as_of(txn, child.id)? {
            if matches!(
                c.kind,
                nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
            ) {
                columns.extend(constraint_ordinals(child, &c.columns)?);
            }
        }
        columns
    } else {
        Vec::new()
    };
    let mut key_changed: Vec<Row> = Vec::new();
    // The child's exclusion constraints, checked per row after its BEFORE triggers. Every row the
    // action rewrites has its old version left out by Tid; the rows already rewritten are compared
    // through their new versions (this transaction's own writes), so two rewritten rows that come
    // to conflict are caught too.
    let exclusions = super::exclusion::load(child, engine, txn)?;
    let checks = compile_checks(child, engine, txn)?;
    let rewritten: HashSet<Tid> = changes.iter().map(|(tid, _, _)| *tid).collect();
    // Each rewritten row at its new address, for the child's own foreign keys below.
    let mut written: Vec<(Tid, Row, Row)> = Vec::with_capacity(changes.len());
    for (tid, old, mut new) in changes {
        let computed = triggers.has_before_row().then(|| new.clone());
        if triggers.fire_row_before(child, Some(&old), Some(&mut new), engine, txn)?
            == BeforeRow::Skip
        {
            return Err(skipped_referential_action(child));
        }
        // A SET NULL action, or a trigger, may leave NULL in a NOT NULL column of the child.
        enforce_not_null(child, std::iter::once(&new))?;
        if let Some(computed) = computed
            && computed != new
            && keys.iter().any(|&i| computed.get(i) != new.get(i))
        {
            return Err(Error::Coded {
                message: format!(
                    "a BEFORE trigger on \"{}\" changed a key of a row a referential action \
                     writes",
                    child.name
                ),
                sqlstate: "27000",
            });
        }
        // The action's new values (and a trigger's) must satisfy the child's CHECK constraints.
        enforce_compiled_checks(&checks, child, std::slice::from_ref(&new), engine, txn)?;
        super::exclusion::enforce_compiled(
            &exclusions,
            child,
            std::slice::from_ref(&new),
            &rewritten,
            std::slice::from_ref(&old),
            engine,
            txn,
        )?;
        if unique_columns.iter().any(|&i| old.get(i) != new.get(i)) {
            lock_unique_keys(child, std::slice::from_ref(&new), engine, txn)?;
            key_changed.push(new.clone());
        }
        let bytes = row::encode(&new, &child_types)?;
        let new_tid = engine.update(txn, child.id, tid, &bytes)?;
        // Maintain the child's secondary indexes for the rewritten row version, as `run_update`
        // does: the old version's entries stay until VACUUM, and a partial index the row is
        // leaving has its entry dead-stamped.
        if !index_targets.is_empty() {
            remove_departed_index_entries(&index_targets, &old, tid, &new, engine, txn)?;
            insert_into_indexes(&index_targets, &new, new_tid, engine, txn)?;
        }
        if triggers.has_after_row() {
            triggers.fire_row_after(child, Some(&old), Some(&new), engine, txn)?;
        }
        written.push((new_tid, old, new));
    }
    check_written_unique_keys(child, &key_changed, engine, txn)?;
    // Incremental view maintenance: apply the cascade rewrite's delta to any view over
    // the child, so a materialized view does not go stale after a cascade.
    let olds: Vec<Row> = written.iter().map(|(_, old, _)| old.clone()).collect();
    let news: Vec<Row> = written.iter().map(|(_, _, new)| new.clone()).collect();
    super::ivm::maintain_on_change(child, &news, &olds, engine, txn)?;
    // The caller carries on with these: the rewrite may change a key other rows reference.
    Ok(written)
}

/// After `rows` were written into `table` (their key locks already held): no key one of them holds
/// under a `PRIMARY KEY` / `UNIQUE` constraint checked now may be held by any other live row. The
/// rows are already in place, so a holder count above one is the duplicate. A deferred constraint
/// queued the keys when they were locked and is checked at commit.
fn check_written_unique_keys(
    table: &TableSchema,
    rows: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if rows.is_empty() {
        return Ok(());
    }
    let types = column_types(table);
    for c in checked_unique_constraints(table, engine, txn)? {
        let ordinals = constraint_ordinals(table, &c.columns)?;
        let nnd = c.nulls_not_distinct;
        let violation = || unique_violation_error(c.kind, &c.name, &c.columns);
        let key_types = ordinal_types(table, &ordinals);
        let mut keys: Vec<Vec<ast::Value>> = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(key) = unique_key(row, &ordinals, nnd) {
                // In the form a read of the stored row returns, to compare with the rows read back.
                keys.push(row::decode(&row::encode(&key, &key_types)?, &key_types)?);
            }
        }
        keys.sort_by(|a, b| unique_key_cmp(a, b));
        keys.dedup_by(|a, b| unique_key_cmp(a, b) == std::cmp::Ordering::Equal);
        if keys.is_empty() {
            continue;
        }
        let index = if nnd {
            None
        } else {
            constraint_index(engine, &c)?
        };
        let probe = index.is_some()
            && keys
                .iter()
                .all(|k| k.iter().all(super::ops::is_hash_safe_value));
        if let (Some(index), true) = (index, probe) {
            for key in &keys {
                let mut holders: HashSet<Tid> = HashSet::new();
                for (tid, tuple) in
                    super::global_unique::key_entries(engine, txn, index, key, &key_types)?
                {
                    let row = row::decode(&tuple, &types)?;
                    if unique_key(&row, &ordinals, nnd).is_some_and(|k| unique_key_eq(&k, key)) {
                        holders.insert(tid);
                    }
                }
                if holders.len() > 1 {
                    return Err(violation());
                }
            }
            continue;
        }
        let mut holders = vec![0_usize; keys.len()];
        for (_, row) in scan_table_committed(table, engine, txn)? {
            if let Some(k) = unique_key(&row, &ordinals, nnd)
                && let Ok(i) = keys.binary_search_by(|p| unique_key_cmp(p, &k))
                && let Some(h) = holders.get_mut(i)
            {
                *h += 1;
                if *h > 1 {
                    return Err(violation());
                }
            }
        }
    }
    Ok(())
}

/// Build the `(tid, old, new)` triples for a `SET NULL` cascade: each `new` image is the referencing
/// child row with its `fk_ordinals` columns set to `NULL`. Retaining `old` lets the child's UPDATE
/// triggers bind `OLD`.
fn null_fk_changes(
    referencing: Vec<(Tid, Row)>,
    fk_ordinals: &[usize],
) -> Result<Vec<(Tid, Row, Row)>, Error> {
    referencing
        .into_iter()
        .map(|(tid, old)| {
            let mut new = old.clone();
            for &ordinal in fk_ordinals {
                set_at(&mut new, ordinal, ast::Value::Null)?;
            }
            Ok((tid, old, new))
        })
        .collect()
}

/// Enforce referential actions when the rows in `deleting` are about to be removed from `table`:
/// for each foreign key pointing at `table`, find the child rows referencing a deleted key and
/// apply `RESTRICT` (reject), `CASCADE` (delete the children, and in turn apply the actions of the
/// foreign keys pointing at *them*, to any depth), `SET NULL` (null the child FK columns) or
/// `NO ACTION` (reject, unless the dependant is itself removed by this statement). `SET DEFAULT`
/// needs a column DEFAULT clause and is rejected for honesty. Cascade writes fire the child's row
/// triggers (see [`cascade_delete_children`]).
///
/// The cascades are walked breadth first through a growing list rather than by recursion, so a
/// long chain of rows referencing one another (a self-referencing table holding a linked list, say)
/// cannot exhaust the stack. Nothing is written until the walk is over.
///
/// Every row this statement removes, at any depth, is held in one set and is never counted as a
/// dependant. That is what lets a self-referencing table be emptied (otherwise every row is a
/// reason not to remove another), what stops a cycle of references from being followed forever,
/// and what keeps a row from being cascade-deleted twice. `NO ACTION` and `SET NULL` are settled
/// against the finished set: a dependant some other path of the statement removes neither blocks
/// the delete nor is updated on its way out. Rows are told apart by `(table, tid)`: a tid is only
/// unique within its table.
fn enforce_fk_on_parent_delete(
    table: &TableSchema,
    deleting: &[(Tid, Row)],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    // Most tables are referenced by nothing: then a delete owes no foreign key any work.
    if deleting.is_empty() || !table_is_fk_parent(table, engine, txn)? {
        return Ok(());
    }
    let mut walk = DeleteWalk {
        leaving: deleting.iter().map(|(tid, _)| (table.id, *tid)).collect(),
        ..DeleteWalk::default()
    };
    let mut cascades = walk.step(table, deleting, engine, txn)?;
    let mut next = 0;
    while let Some((child, rows)) = cascades.get(next) {
        let found = walk.step(child, rows, engine, txn)?;
        cascades.extend(found);
        next += 1;
    }
    walk.finish(cascades, engine, txn)
}

/// Rows of one table that a delete cascades to.
type CascadeBatch = (TableSchema, Vec<(Tid, Row)>);

/// Rewrites `(tid, old, new)` of rows in one table.
type RewriteBatch = (TableSchema, Vec<(Tid, Row, Row)>);

/// What [`enforce_fk_on_parent_delete`] has found so far.
#[derive(Default)]
struct DeleteWalk {
    /// Every `(table, tid)` this statement removes.
    leaving: HashSet<(nusadb_core::TableId, Tid)>,
    /// `NO ACTION` dependants, each with the index in `messages` of the error to report if it is
    /// still there at the end.
    blocked: Vec<((nusadb_core::TableId, Tid), usize)>,
    messages: Vec<String>,
    /// `SET NULL` rewrites by row: the child table, the row as read, and the columns to null (the
    /// union over every foreign key that nulls it, so the row is rewritten once).
    nulls: Vec<(nusadb_core::TableId, Tid, Row, Vec<usize>)>,
    null_index: HashMap<(nusadb_core::TableId, Tid), usize>,
    /// The schema of each table with a `SET NULL` rewrite.
    null_tables: HashMap<nusadb_core::TableId, TableSchema>,
}

impl DeleteWalk {
    /// The foreign keys pointing at `table`, for its rows in `removed`. Returns the cascade
    /// deletes found, to be walked on from.
    #[allow(
        clippy::too_many_lines,
        reason = "one arm per referential action, the deferred NO ACTION among them"
    )]
    fn step(
        &mut self,
        table: &TableSchema,
        removed: &[(Tid, Row)],
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Vec<CascadeBatch>, Error> {
        let mut cascades = Vec::new();
        let fks: Vec<_> = engine
            .list_foreign_keys_as_of(txn, table.id)?
            .into_iter()
            .filter(|fk| fk.parent_table == table.id)
            .collect();
        for fk in fks {
            // The parent key this FK references (a non-PK UNIQUE or the PRIMARY KEY), resolved per
            // FK, since different FKs pointing at this table may reference different parent keys.
            let Some(parent_ordinals) = fk_parent_ordinals(table, &fk, engine, txn)? else {
                continue; // This FK references the PK, but the parent has none.
            };
            let deleted_keys: Vec<Vec<ast::Value>> = removed
                .iter()
                .filter_map(|(_, r)| unique_key(r, &parent_ordinals, false))
                .collect();
            if deleted_keys.is_empty() {
                continue;
            }
            lock_removed_keys(table, &parent_ordinals, &deleted_keys, engine, txn)?;
            let Some(child) = schema_by_id(engine, txn, fk.child_table)? else {
                dangling_foreign_key(&fk.name, "referencing");
                continue;
            };
            let child_ordinals = constraint_ordinals(&child, &fk.child_columns)?;
            // The latest committed children, not the snapshot's: a child committed after this
            // transaction's snapshot still references the key.
            let referencing: Vec<(Tid, Row)> = scan_table_committed(&child, engine, txn)?
                .into_iter()
                .filter(|(ctid, crow)| {
                    !self.leaving.contains(&(child.id, *ctid))
                        && unique_key(crow, &child_ordinals, false).is_some_and(|ckey| {
                            deleted_keys.iter().any(|dk| unique_key_eq(dk, &ckey))
                        })
                })
                .collect();
            if referencing.is_empty() {
                continue;
            }
            let violation = || -> Result<String, Error> {
                Ok(format!(
                    "delete on \"{}\" violates foreign key \"{}\": {} dependent row(s) in \"{}\"",
                    table.name,
                    fk_declared_name(&child, &fk.name, engine, txn)?,
                    referencing.len(),
                    child.name
                ))
            };
            match fk.on_delete {
                nusadb_core::FkAction::Restrict => {
                    return Err(nusadb_core::Error::ConstraintViolation(violation()?).into());
                },
                // A deferred key settles at commit: queue the keys that are still referenced.
                nusadb_core::FkAction::NoAction
                    if super::deferred::table_state(engine, txn, child.id)?.defers(
                        &super::deferred::ConstraintRef::foreign_key(child.id, &fk.name),
                    ) =>
                {
                    let removed = referencing
                        .iter()
                        .filter_map(|(_, crow)| unique_key(crow, &child_ordinals, false))
                        .map(super::deferred::Pending::RemovedParentKey);
                    super::deferred::defer_keys(
                        engine,
                        txn,
                        &super::deferred::ConstraintRef::foreign_key(child.id, &fk.name),
                        removed,
                    );
                },
                nusadb_core::FkAction::NoAction => {
                    let message = self.messages.len();
                    self.messages.push(violation()?);
                    self.blocked.extend(
                        referencing
                            .iter()
                            .map(|(tid, _)| ((child.id, *tid), message)),
                    );
                },
                nusadb_core::FkAction::Cascade => {
                    self.leaving
                        .extend(referencing.iter().map(|(tid, _)| (child.id, *tid)));
                    cascades.push((child, referencing));
                },
                nusadb_core::FkAction::SetNull => {
                    // `SET NULL (cols)` sets only the listed columns.
                    let null_ordinals = super::fk_set_columns::set_null_ordinals(
                        &fk,
                        &child_ordinals,
                        engine,
                        txn,
                    )?;
                    for (tid, row) in referencing {
                        let key = (child.id, tid);
                        if let Some(&at) = self.null_index.get(&key) {
                            if let Some((_, _, _, columns)) = self.nulls.get_mut(at) {
                                columns.extend(&null_ordinals);
                            }
                        } else {
                            self.null_index.insert(key, self.nulls.len());
                            self.nulls.push((child.id, tid, row, null_ordinals.clone()));
                        }
                    }
                    self.null_tables.entry(child.id).or_insert(child);
                },
                // SET DEFAULT is accepted in a definition but not run: reject honestly rather than
                // silently nulling.
                nusadb_core::FkAction::SetDefault => {
                    return Err(Error::Unsupported(format!(
                        "foreign key \"{}\" ON DELETE SET DEFAULT cannot run: setting the referencing \
                         columns to their defaults is not supported",
                        fk.name
                    )));
                },
            }
        }
        Ok(cascades)
    }

    /// Settle the walk: refuse a `NO ACTION` dependant that stays, null the `SET NULL` ones that
    /// stay, and delete the cascaded rows.
    fn finish(
        self,
        cascades: Vec<CascadeBatch>,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<(), Error> {
        if let Some((_, message)) = self
            .blocked
            .iter()
            .find(|(row, _)| !self.leaving.contains(row))
        {
            let message = self.messages.get(*message).cloned().unwrap_or_default();
            return Err(nusadb_core::Error::ConstraintViolation(message).into());
        }
        // One rewrite per child table, of the rows that stay.
        let mut by_table: Vec<RewriteBatch> = Vec::new();
        let mut null_tables = self.null_tables;
        for (child_id, tid, row, columns) in self.nulls {
            if self.leaving.contains(&(child_id, tid)) {
                continue;
            }
            let mut new = row.clone();
            for ordinal in columns {
                set_at(&mut new, ordinal, ast::Value::Null)?;
            }
            match by_table.iter_mut().find(|(t, _)| t.id == child_id) {
                Some((_, changes)) => changes.push((tid, row, new)),
                None => {
                    if let Some(child) = null_tables.remove(&child_id) {
                        by_table.push((child, vec![(tid, row, new)]));
                    }
                },
            }
        }
        // A key a SET NULL rewrites may be referenced in turn: its own ON UPDATE actions run.
        let no_statement_rows = HashSet::new();
        for (child, changes) in by_table {
            let written =
                cascade_update_children(&child, changes, &no_statement_rows, engine, txn)?;
            carry_update_actions(vec![(child, written)], &no_statement_rows, engine, txn)?;
        }
        for (child, rows) in cascades {
            cascade_delete_children(&child, rows, engine, txn)?;
        }
        Ok(())
    }
}

/// Whether any foreign key in the catalog points at `table` (i.e. `table` is an FK parent). Lets
/// the UPDATE path skip per-row PK-change tracking when nothing can reference this table.
fn table_is_fk_parent(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    Ok(engine
        .list_foreign_keys_as_of(txn, table.id)?
        .iter()
        .any(|fk| fk.parent_table == table.id))
}

/// Enforce referential actions when a parent `table`'s rows are updated: for any row whose
/// PRIMARY KEY changed, apply each pointing foreign key's `ON UPDATE` action to the children that
/// referenced the *old* key — `NO ACTION`/`RESTRICT` (reject), `CASCADE` (rewrite the child FK to
/// the new key), or `SET NULL` (null the child FK). `SET DEFAULT` is rejected when it has to run.
/// Refuse when a repairing `ON UPDATE` action would have to rewrite a row this statement is already
/// rewriting.
///
/// The repair goes through `engine.update`, and the statement's own write loop then puts its
/// version at that row afterwards, discarding it — leaving the table referencing a key that is
/// gone, with nothing reported. Refusing is the honest answer. It can only arise for a
/// self-referencing key, which is the only case where `post` is non-empty.
fn refuse_action_the_statement_would_overwrite(
    table: &TableSchema,
    fk: &nusadb_core::ForeignKeyDef,
    child_ordinals: &[usize],
    referencing: &[(Tid, Row)],
    post: &HashMap<Tid, &Row>,
) -> Result<(), Error> {
    if !matches!(
        fk.on_update,
        nusadb_core::FkAction::Cascade | nusadb_core::FkAction::SetNull
    ) {
        return Ok(());
    }
    let Some((tid, crow)) = referencing.iter().find(|(tid, _)| post.contains_key(tid)) else {
        return Ok(());
    };
    // The row is in `referencing` because of the image it *will* have, so report that image. The
    // stored one can carry a different reference entirely, and the sentence below would then name a
    // value that has nothing to do with the refusal.
    let crow = post.get(tid).copied().unwrap_or(crow);
    // Name the row by the key it references, not by where it sits: a page and slot mean nothing to
    // the caller, and the advice below is about a row they have to be able to find. Only the
    // foreign-key columns — they identify the row for this purpose, and every other column of it
    // would be carried into a client-visible error for no reason.
    let referenced = child_ordinals
        .iter()
        .filter_map(|&ordinal| crow.get(ordinal))
        .map(|v| format!("{v:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(nusadb_core::Error::ConstraintViolation(format!(
        "update on \"{}\" violates foreign key \"{}\": the row ({referenced}) both \
         references the old key and is rewritten by this statement, so the ON UPDATE action \
         cannot be applied to it; give that row its new reference in this statement instead",
        table.name, fk.name
    ))
    .into())
}

/// The `(old_key, new_key)` pairs among `changes` that actually move the referenced key.
///
/// Selected before any child table is scanned: a table that is a foreign-key parent gets updated
/// constantly without touching its key, and scanning there would decode every referencing row to
/// find nothing. A `NULL` old key is dropped — nothing can be referencing it.
fn keys_this_statement_moves(
    changes: &[(Tid, Row, Row)],
    parent_ordinals: &[usize],
) -> Vec<(Vec<ast::Value>, Option<Vec<ast::Value>>)> {
    changes
        .iter()
        .filter_map(|(_, old, new)| {
            let old_key = unique_key(old, parent_ordinals, false)?;
            let new_key = unique_key(new, parent_ordinals, false);
            let unchanged = new_key
                .as_ref()
                .is_some_and(|nk| unique_key_eq(nk, &old_key));
            (!unchanged).then_some((old_key, new_key))
        })
        .collect()
}

/// After [`enforce_fk_on_parent_update`] for an upsert's updates: refuse when a row the same upsert
/// inserts references, through a foreign key from `table` to itself, a key one of its updates moves
/// away and no row of the statement holds afterwards. The insert is checked against the table as
/// the statement leaves it, and the referencing-row walk above reads only rows already stored, so
/// it cannot see these. A deferred key is left to its commit-time check, which sees them.
fn refuse_inserts_referencing_moved_keys(
    table: &TableSchema,
    updates: &[(Tid, Row, Row)],
    inserts: &[Row],
    affected: &[Row],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if inserts.is_empty() || updates.is_empty() {
        return Ok(());
    }
    let deferral = super::deferred::table_state(engine, txn, table.id)?;
    for fk in engine.list_foreign_keys_as_of(txn, table.id)? {
        if fk.parent_table != table.id || fk.child_table != table.id {
            continue;
        }
        let constraint = super::deferred::ConstraintRef::foreign_key(table.id, &fk.name);
        if deferral.defers(&constraint) {
            continue;
        }
        let Some(parent_ordinals) = fk_parent_ordinals(table, &fk, engine, txn)? else {
            continue;
        };
        let mut moved: Vec<Vec<ast::Value>> = keys_this_statement_moves(updates, &parent_ordinals)
            .into_iter()
            .map(|(old, _)| old)
            .collect();
        if moved.is_empty() {
            continue;
        }
        moved.sort_by(|a, b| unique_key_cmp(a, b));
        let mut held: Vec<Vec<ast::Value>> = affected
            .iter()
            .filter_map(|row| unique_key(row, &parent_ordinals, false))
            .collect();
        held.sort_by(|a, b| unique_key_cmp(a, b));
        let child_ordinals = constraint_ordinals(table, &fk.child_columns)?;
        for row in inserts {
            let Some(key) = unique_key(row, &child_ordinals, false) else {
                continue;
            };
            let found = |keys: &[Vec<ast::Value>]| {
                keys.binary_search_by(|k| unique_key_cmp(k, &key)).is_ok()
            };
            if found(&moved) && !found(&held) {
                return Err(nusadb_core::Error::ConstraintViolation(format!(
                    "insert or update on \"{}\" violates foreign key \"{}\": no matching row in \
                     \"{}\"",
                    table.name,
                    fk_declared_name(table, &fk.name, engine, txn)?,
                    table.name
                ))
                .into());
            }
        }
    }
    Ok(())
}

/// Refuse a key change that would strand a child row, and carry out `ON UPDATE` propagation for
/// the ones that are allowed.
///
/// `changes` carries tids because for a self-referencing table the child being scanned *is* this
/// table, and the scan returns each row as it stands *before* the statement. A row that is itself
/// moving its reference onto the new key would otherwise be read in its old shape and counted as
/// stranded — so a key and the references to it could never move together, and such a table could
/// never be renumbered.
///
/// Where the delete side subtracts the statement's own rows, this one substitutes them: a child in
/// the change set is judged by the image it will have, not the one it has.
fn enforce_fk_on_parent_update(
    table: &TableSchema,
    changes: &[(Tid, Row, Row)],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let statement_rows: HashSet<(nusadb_core::TableId, Tid)> =
        changes.iter().map(|(tid, _, _)| (table.id, *tid)).collect();
    let first = parent_update_step(table, changes, &statement_rows, engine, txn)?;
    carry_update_actions(first, &statement_rows, engine, txn)
}

/// Carry `ON UPDATE` actions on down from rows an action already rewrote: each batch may change
/// keys other rows reference in turn, whose own actions then run, until no key moves. A worklist,
/// not recursion, so a deep chain (a tall self-referencing tree) needs no deep stack.
fn carry_update_actions(
    batches: Vec<RewriteBatch>,
    statement_rows: &HashSet<(nusadb_core::TableId, Tid)>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let mut work: std::collections::VecDeque<RewriteBatch> = batches.into();
    while let Some((child, written)) = work.pop_front() {
        work.extend(parent_update_step(
            &child,
            &written,
            statement_rows,
            engine,
            txn,
        )?);
    }
    Ok(())
}

/// One step of [`enforce_fk_on_parent_update`]: apply the `ON UPDATE` actions of the foreign keys
/// pointing at `table` to the keys `changes` move, and return the rows those actions rewrote, by
/// table, for the next step. `statement_rows` are the rows the statement itself writes, which an
/// action may not change under it.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per referential action, the deferred NO ACTION among them"
)]
fn parent_update_step(
    table: &TableSchema,
    changes: &[(Tid, Row, Row)],
    statement_rows: &HashSet<(nusadb_core::TableId, Tid)>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<RewriteBatch>, Error> {
    let mut rewritten = Vec::new();
    let fks: Vec<_> = engine
        .list_foreign_keys_as_of(txn, table.id)?
        .into_iter()
        .filter(|fk| fk.parent_table == table.id)
        .collect();
    if fks.is_empty() {
        return Ok(rewritten);
    }
    for fk in &fks {
        // The parent key this FK references (a non-PK UNIQUE or the PRIMARY KEY) — resolved per FK,
        // since different FKs pointing at this table may reference different parent keys.
        let Some(parent_ordinals) = fk_parent_ordinals(table, fk, engine, txn)? else {
            continue;
        };
        let Some(child) = schema_by_id(engine, txn, fk.child_table)? else {
            dangling_foreign_key(&fk.name, "referencing");
            continue;
        };
        let child_ordinals = constraint_ordinals(&child, &fk.child_columns)?;
        // For a self-referencing key, the post-statement image of every row this statement moves.
        let post: HashMap<Tid, &Row> = if fk.child_table == table.id {
            changes.iter().map(|(tid, _, new)| (*tid, new)).collect()
        } else {
            HashMap::new()
        };
        let moving = keys_this_statement_moves(changes, &parent_ordinals);
        // One scan for this foreign key, taken before any of *its* propagation runs, and every
        // moving key judged against that one image. Re-scanning per key reads the writes an earlier
        // key's `CASCADE` just made, which is how renaming `1 -> 2` and `2 -> 3` in one statement
        // used to drag a child of `1` all the way to `3`: the cascade moved it to `2`, and the next
        // key's scan found it there.
        //
        // The image is the pre-statement one with this statement's own rewrites applied on top —
        // `post` above — so a self-referencing row is judged as the row it will become.
        //
        // A *later* foreign key does see an earlier one's cascade writes, because this scan sits
        // inside the `for fk` loop. That is deliberate: two foreign keys touch different child
        // columns, and the second must not undo the first.
        if moving.is_empty() {
            continue;
        }
        let old_keys: Vec<Vec<ast::Value>> = moving.iter().map(|(old, _)| old.clone()).collect();
        lock_removed_keys(table, &parent_ordinals, &old_keys, engine, txn)?;
        // The latest committed children, as for a delete.
        let child_rows = scan_table_committed(&child, engine, txn)?;
        for (old_key, new_key) in moving {
            let referencing: Vec<(Tid, Row)> = child_rows
                .iter()
                .filter(|(ctid, crow)| {
                    let judged = post.get(ctid).copied().unwrap_or(crow);
                    unique_key(judged, &child_ordinals, false)
                        .is_some_and(|ck| unique_key_eq(&ck, &old_key))
                })
                .cloned()
                .collect();
            if referencing.is_empty() {
                continue;
            }
            refuse_action_the_statement_would_overwrite(
                table,
                fk,
                &child_ordinals,
                &referencing,
                &post,
            )?;
            let deferred_ref = super::deferred::ConstraintRef::foreign_key(child.id, &fk.name);
            if fk.on_update == nusadb_core::FkAction::NoAction
                && super::deferred::table_state(engine, txn, child.id)?.defers(&deferred_ref)
            {
                // Settled at commit: the old key needs a parent again, or no child holding it.
                super::deferred::defer_keys(
                    engine,
                    txn,
                    &deferred_ref,
                    std::iter::once(super::deferred::Pending::RemovedParentKey(old_key.clone())),
                );
                continue;
            }
            match fk.on_update {
                nusadb_core::FkAction::NoAction | nusadb_core::FkAction::Restrict => {
                    return Err(nusadb_core::Error::ConstraintViolation(format!(
                        "update on \"{}\" violates foreign key \"{}\": {} dependent row(s) in \"{}\"",
                        table.name,
                        fk_declared_name(&child, &fk.name, engine, txn)?,
                        referencing.len(),
                        child.name
                    ))
                    .into());
                },
                nusadb_core::FkAction::Cascade => {
                    // Rewrite each child's FK columns to the parent's new key.
                    let Some(new_key) = new_key.as_ref() else {
                        return Err(nusadb_core::Error::ConstraintViolation(format!(
                            "foreign key \"{}\" ON UPDATE CASCADE: new key is NULL",
                            fk.name
                        ))
                        .into());
                    };
                    let mut changes = Vec::with_capacity(referencing.len());
                    for (tid, crow) in referencing {
                        // FK columns map positionally onto the parent key columns (same arity).
                        let mut updated = crow.clone();
                        for (&ordinal, value) in child_ordinals.iter().zip(new_key) {
                            set_at(&mut updated, ordinal, value.clone())?;
                        }
                        changes.push((tid, crow, updated));
                    }
                    let written =
                        cascade_update_children(&child, changes, statement_rows, engine, txn)?;
                    rewritten.push((child.clone(), written));
                },
                nusadb_core::FkAction::SetNull => {
                    let changes = null_fk_changes(referencing, &child_ordinals)?;
                    let written =
                        cascade_update_children(&child, changes, statement_rows, engine, txn)?;
                    rewritten.push((child.clone(), written));
                },
                nusadb_core::FkAction::SetDefault => {
                    return Err(Error::Unsupported(format!(
                        "foreign key \"{}\" ON UPDATE SET DEFAULT cannot run: setting the referencing \
                         columns to their defaults is not supported",
                        fk.name
                    )));
                },
            }
        }
    }
    Ok(rewritten)
}

// === Secondary index maintenance =================================

/// Every index of `table` the SQL layer maintains on writes, as `(index id, key-column ordinals)`
/// — explicit `CREATE INDEX` indexes **and**, since the backing-index unification, the `PRIMARY KEY`/`UNIQUE`
/// constraint-backing indexes, which are now scannable access paths and so must cover every live
/// row. Backing indexes are maintained purely as lookup structures: the engine skips its
/// byte-level unique check for them (the scan-based constraint checks + key locks above own the
/// SQL semantics — NULLs never conflict, statements may pass through transient duplicates). Empty
/// for the common no-index table, so callers skip all per-row index work.
pub(super) fn secondary_index_targets(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<IndexTarget>, Error> {
    let mut targets = Vec::new();
    let defs = engine.list_indexes(table.id)?;
    // A unique index that backs no constraint is checked on each write (see
    // `executor::unique_index`); the backing ones are read only when the table has a unique index.
    let backing = if defs.iter().any(|d| d.unique) {
        super::unique_index::backing_index_ids(table, engine)?
    } else {
        HashSet::new()
    };
    for def in defs {
        let Some(id) = engine.lookup_table_index(def.table, &def.name)? else {
            continue;
        };
        // An index that cannot be resolved against the current schema (its key columns dropped,
        // or a functional-key/partial-predicate that no longer analyzes) cannot be maintained —
        // skip it, mirroring the analyzer's plan-time skip, which also keeps such an index from
        // ever being offered as a scan candidate.
        if let Some(target) = build_index_target(id, table, &def) {
            let guard = super::unique_index::guard_for(&def, id, table, &backing, engine, txn)?;
            targets.push(target.with_guard(guard));
        }
    }
    Ok(targets)
}

/// How an index's key is built from a row: plain column ordinals (the common case) or evaluated
/// key expressions (a functional/expression index).
pub(super) enum IndexKeys {
    /// Read these column ordinals from the row.
    Columns(Vec<usize>),
    /// Evaluate these key expressions against the row (functional/expression index).
    Exprs(Vec<TypedExpr>),
}

/// A resolved index the SQL layer maintains on writes: its id, how to build its key, and an
/// optional partial-index predicate (only rows for which it is true are indexed).
pub(super) struct IndexTarget {
    id: nusadb_core::IndexId,
    keys: IndexKeys,
    predicate: Option<TypedExpr>,
    /// Set for a unique index that backs no constraint: each new entry is checked against the
    /// latest committed rows under a key lock, and under `NULLS DISTINCT` an entry whose key holds a
    /// `NULL` carries its row's address, so it never collides (see `executor::unique_index`).
    guard: Option<super::unique_index::Guard>,
}

impl IndexTarget {
    /// This target with its unique-index guard (`None` for none).
    pub(super) fn with_guard(mut self, guard: Option<super::unique_index::Guard>) -> Self {
        self.guard = guard;
        self
    }

    /// Whether `row`'s entry carries the row's address: a `NULLS DISTINCT` guarded index and a key
    /// that holds a `NULL`.
    fn suffixes(&self, row: &Row) -> Result<bool, Error> {
        match &self.guard {
            Some(guard) if !guard.nulls_not_distinct => key_has_null(row, &self.keys),
            _ => Ok(false),
        }
    }
}

/// Whether an `UPDATE` whose assigned columns are `set_cols` can change `target`'s entries. A plain
/// column index is touched only when the SET assigns one of its key columns (the row keeps its
/// address across MVCC versions, so an unchanged key still maps to the same live row and its entry
/// needs no rewrite). A functional (expression) index or a partial index is treated as always
/// touched: its key or its membership can depend on columns the target list does not obviously name,
/// and keeping such an index maintained is only ever redundant work, never incorrect.
fn index_target_touched_by_set(target: &IndexTarget, set_cols: &HashSet<usize>) -> bool {
    if target.predicate.is_some() {
        return true;
    }
    match &target.keys {
        IndexKeys::Columns(cols) => cols.iter().any(|ordinal| set_cols.contains(ordinal)),
        IndexKeys::Exprs(_) => true,
    }
}

/// Resolve one index `def` (already mapped to `id`) into a maintainable [`IndexTarget`], or `None`
/// when it cannot be resolved against the current schema (key columns dropped, or a stored key
/// expression / partial predicate that no longer analyzes) — such an index is skipped on writes,
/// exactly as it is excluded from scan candidates.
pub(super) fn build_index_target(
    id: nusadb_core::IndexId,
    table: &TableSchema,
    def: &nusadb_core::IndexDef,
) -> Option<IndexTarget> {
    let predicate = match super::unique_index::split_predicate(def).0 {
        Some(sql) => {
            Some(crate::analyzer::analyze_check_predicate(sql, table, &EmptyCatalog).ok()?)
        },
        None => None,
    };
    let keys = if def.key_exprs.is_empty() {
        IndexKeys::Columns(constraint_ordinals(table, &def.columns).ok()?)
    } else {
        let mut exprs = Vec::with_capacity(def.key_exprs.len());
        for sql in &def.key_exprs {
            exprs.push(crate::analyzer::analyze_index_key_expr(sql, table, &EmptyCatalog).ok()?);
        }
        IndexKeys::Exprs(exprs)
    };
    Some(IndexTarget {
        id,
        keys,
        predicate,
        guard: None,
    })
}

/// The order-preserving key for `row` under an index's key definition (plain columns or evaluated
/// key expressions).
pub(super) fn index_key_for(row: &Row, keys: &IndexKeys) -> Result<Vec<u8>, Error> {
    let values: Vec<ast::Value> = match keys {
        IndexKeys::Columns(ordinals) => ordinals
            .iter()
            .map(|&o| row.get(o).cloned().unwrap_or(ast::Value::Null))
            .collect(),
        IndexKeys::Exprs(exprs) => exprs
            .iter()
            .map(|e| eval::eval(e, row))
            .collect::<Result<_, _>>()?,
    };
    index_key::encode_index_key(&values)
}

/// The entry key `row`@`tid` is stored under in `target`: [`index_key_for`], plus the row's address
/// when `target` treats NULL keys as distinct and this key holds one.
fn entry_key(target: &IndexTarget, row: &Row, tid: Tid) -> Result<Vec<u8>, Error> {
    let mut key = index_key_for(row, &target.keys)?;
    if target.suffixes(row)? {
        key.extend_from_slice(&super::unique_index::null_suffix(tid));
    }
    Ok(key)
}

/// Check the entry `row`@`tid` is about to get in a guarded unique index: lock its key (no-wait,
/// held to the end of the transaction), then refuse it when another live row already holds the
/// key, reading the latest committed rows plus this transaction's own. A key that cannot collide
/// (a `NULL` under `NULLS DISTINCT`) is neither locked nor checked.
fn guard_unique_entry(
    target: &IndexTarget,
    row: &Row,
    tid: Tid,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(guard) = &target.guard else {
        return Ok(());
    };
    if target.suffixes(row)? {
        return Ok(());
    }
    let key = index_key_for(row, &target.keys)?;
    lock_unique_index_key(target, guard, &key, engine, txn)?;
    if guard.reads_char && super::global_unique::canon_state(engine, txn)?.is_legacy(target.id) {
        return guard_legacy_unique_entry(target, guard, row, tid, &key, engine, txn);
    }
    let mut scan = engine.index_scan_committed(
        txn,
        target.id,
        std::ops::Bound::Included(key.clone()),
        std::ops::Bound::Included(key.clone()),
    )?;
    while let Some((other, tuple)) = scan.try_next()? {
        if other == tid {
            continue;
        }
        // The entry may belong to an older version of the row: count it only when the version the
        // probe sees still holds the key.
        let held = row::decode(&tuple, &guard.types)?;
        if row_is_indexed(target, &held)? && index_key_for(&held, &target.keys)? == key {
            return Err(super::unique_index::duplicate(&guard.name));
        }
    }
    Ok(())
}

/// [`guard_unique_entry`] for a unique index an earlier release built over a `CHAR(n)` column, whose
/// entries may hold a value with trailing blanks (`executor::char_canon`): a plain-column key is
/// probed under every spelling it may have been written in (a predicate that reads no `CHAR(n)`
/// column is rechecked on each row read); a key on expressions, or a predicate over such a column,
/// is matched against the table's keys, read once per statement
/// ([`super::global_unique::legacy_key_held`]).
fn guard_legacy_unique_entry(
    target: &IndexTarget,
    guard: &super::unique_index::Guard,
    row: &Row,
    tid: Tid,
    key: &[u8],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let holds = |other: Tid, held: &Row| -> Result<bool, Error> {
        Ok(other != tid
            && row_is_indexed(target, held)?
            && index_key_for(held, &target.keys)? == key)
    };
    let duplicate = || super::unique_index::duplicate(&guard.name);
    if let (IndexKeys::Columns(ordinals), false) = (&target.keys, guard.predicate_reads_char) {
        // A plain-column key: its spellings, each row read checked against the key and the
        // predicate (which reads no CHAR column, so it means for an old row what it means now).
        let values: Vec<ast::Value> = ordinals
            .iter()
            .map(|&o| row.get(o).cloned().unwrap_or(ast::Value::Null))
            .collect();
        let types: Vec<ColumnType> = ordinals
            .iter()
            .filter_map(|&o| guard.types.get(o).copied())
            .collect();
        for (other, tuple) in
            super::global_unique::key_entries(engine, txn, target.id, &values, &types)?
        {
            if holds(other, &row::decode(&tuple, &guard.types)?)? {
                return Err(duplicate());
            }
        }
        return Ok(());
    }
    // An expression key, or a predicate over a CHAR column: a row written since has a canonical
    // entry, found by the exact probe; the older rows are matched against the statement's map of
    // the table's keys (one pass over the table per statement).
    let mut probe = engine.index_scan_committed(
        txn,
        target.id,
        std::ops::Bound::Included(key.to_vec()),
        std::ops::Bound::Included(key.to_vec()),
    )?;
    while let Some((other, tuple)) = probe.try_next()? {
        if holds(other, &row::decode(&tuple, &guard.types)?)? {
            return Err(duplicate());
        }
    }
    drop(probe);
    let key_of = |held: &Row| -> Result<Option<Vec<u8>>, Error> {
        if row_is_indexed(target, held)? {
            index_key_for(held, &target.keys).map(Some)
        } else {
            Ok(None)
        }
    };
    if super::global_unique::legacy_key_held(
        engine,
        txn,
        target.id,
        guard.table,
        &guard.types,
        key,
        Some(tid),
        &key_of,
        &holds,
    )? {
        return Err(duplicate());
    }
    Ok(())
}

/// Take the exclusive key lock on `key` of guarded index `target`.
fn lock_unique_index_key(
    target: &IndexTarget,
    guard: &super::unique_index::Guard,
    key: &[u8],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    engine.lock_key(
        txn,
        guard.table,
        super::unique_index::lock_hash(target.id, key),
        nusadb_core::engine::RowLockMode::Exclusive,
    )?;
    Ok(())
}

/// Whether `row`'s key under `keys` holds a NULL.
fn key_has_null(row: &Row, keys: &IndexKeys) -> Result<bool, Error> {
    Ok(match keys {
        IndexKeys::Columns(ordinals) => ordinals
            .iter()
            .any(|&o| matches!(row.get(o), None | Some(ast::Value::Null))),
        IndexKeys::Exprs(exprs) => {
            for e in exprs {
                if matches!(eval::eval(e, row)?, ast::Value::Null) {
                    return Ok(true);
                }
            }
            false
        },
    })
}

/// Whether `row` is indexed by `target` — a partial index skips rows whose predicate is not true
/// (NULL or false); a full index indexes every row.
fn row_is_indexed(target: &IndexTarget, row: &Row) -> Result<bool, Error> {
    match &target.predicate {
        Some(pred) => Ok(matches!(eval::eval(pred, row)?, ast::Value::Bool(true))),
        None => Ok(true),
    }
}

/// [`insert_into_indexes`] without the unique-index check (tests that write entries the way an
/// earlier release did).
#[cfg(test)]
pub(super) fn insert_into_indexes_unchecked(
    targets: &[IndexTarget],
    row: &Row,
    tid: Tid,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for target in targets {
        if row_is_indexed(target, row)? {
            engine.index_insert(txn, target.id, &entry_key(target, row, tid)?, tid)?;
        }
    }
    Ok(())
}

/// Add `row`@`tid` to every secondary index that indexes it (partial indexes skip non-matching
/// rows; functional/expression indexes evaluate their key).
pub(super) fn insert_into_indexes(
    targets: &[IndexTarget],
    row: &Row,
    tid: Tid,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for target in targets {
        if !row_is_indexed(target, row)? {
            continue;
        }
        guard_unique_entry(target, row, tid, engine, txn)?;
        engine.index_insert(txn, target.id, &entry_key(target, row, tid)?, tid)?;
    }
    Ok(())
}

/// Build one index over `table` (a `CREATE INDEX` backfill) by streaming its rows and applying their
/// entries in key-sorted chunks via `index_insert_batch`, so the build drives sequential index writes
/// without materializing the whole table or all of its entries at once. A chunk is flushed once its
/// buffered entries reach the maintenance-memory budget ([`maintenance_work_mem`](super::ops::maintenance_work_mem)),
/// so the footprint is bounded in bytes regardless of row width. A partial index's predicate skips
/// non-matching rows and a functional/expression key is evaluated, exactly as [`insert_into_indexes`]
/// does per row; a `unique` index still rejects a duplicate — each chunk is applied before the next
/// is read, so a later chunk sees an earlier one's keys.
pub(super) fn backfill_index_streaming(
    target: &IndexTarget,
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let schema = column_types(table);
    let budget = super::ops::maintenance_work_mem();
    let mut scan = engine.scan(txn, table.id)?;
    let mut entries: Vec<(Vec<u8>, Tid)> = Vec::new();
    let mut buffered = 0usize;
    while let Some((tid, tuple)) = scan.try_next()? {
        // Honor a statement timeout / cancel at row granularity on a long build, and skip a row a
        // concurrent transaction holds locked — matching the scan the per-row backfill used.
        crate::cancel::check()?;
        if super::lock_skip::hidden(table.id, tid) {
            continue;
        }
        let row = row::decode(&tuple, &schema)?;
        if row_is_indexed(target, &row)? {
            let key = entry_key(target, &row, tid)?;
            buffered += key.len() + std::mem::size_of::<(Vec<u8>, Tid)>();
            entries.push((key, tid));
            // Flush once the buffered entries reach the budget, so the build stays bounded in bytes.
            if buffered >= budget {
                engine.index_insert_batch(txn, target.id, std::mem::take(&mut entries))?;
                buffered = 0;
            }
        }
    }
    if !entries.is_empty() {
        engine.index_insert_batch(txn, target.id, entries)?;
    }
    Ok(())
}

/// Build one index over `table` (a `CREATE INDEX` backfill), choosing the strategy by whether
/// spill-to-disk is configured. With spill, an external merge sort applies the entries in one global
/// key order for sequential index writes across the whole build; without it, the in-memory chunked
/// path ([`backfill_index_streaming`]) keeps the build bounded with per-chunk order. Both are bounded
/// by the maintenance-memory budget and produce the same complete, uniqueness-enforced index.
pub(super) fn backfill_index(
    target: &IndexTarget,
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    super::spill::spill_config().map_or_else(
        || backfill_index_streaming(target, table, engine, txn),
        |config| backfill_index_external_sort(target, table, engine, txn, &config),
    )
}

/// Monotonic id for index-build spill-run file names (process-local; not persisted).
static INDEX_SORT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The fixed tid suffix of a spilled entry: `page` (`u64`) then `slot` (`u16`), little-endian.
const SPILLED_TID_BYTES: usize = 8 + 2;

/// A merged run's current head: the key drives the min-heap; the tid rides along.
struct EntryHead {
    key: Vec<u8>,
    tid: Tid,
    run: usize,
}

impl PartialEq for EntryHead {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.run == other.run
    }
}
impl Eq for EntryHead {}
impl Ord for EntryHead {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key
            .cmp(&other.key)
            .then_with(|| self.run.cmp(&other.run))
    }
}
impl PartialOrd for EntryHead {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Encode one `(key, tid)` entry for a spill run: the key bytes followed by the fixed tid suffix.
fn encode_entry(key: &[u8], tid: Tid) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + SPILLED_TID_BYTES);
    out.extend_from_slice(key);
    out.extend_from_slice(&tid.page.0.to_le_bytes());
    out.extend_from_slice(&tid.slot.0.to_le_bytes());
    out
}

/// Decode a spilled entry record back into `(key, tid)` — the key is everything before the fixed
/// tid suffix.
fn decode_entry(record: &[u8]) -> Result<(Vec<u8>, Tid), Error> {
    let corrupt = || {
        Error::Core(nusadb_core::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corrupt spilled index entry",
        )))
    };
    let split = record
        .len()
        .checked_sub(SPILLED_TID_BYTES)
        .ok_or_else(corrupt)?;
    let key = record.get(..split).ok_or_else(corrupt)?.to_vec();
    let page: [u8; 8] = record
        .get(split..split + 8)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(corrupt)?;
    let slot: [u8; 2] = record
        .get(split + 8..)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(corrupt)?;
    Ok((
        key,
        Tid {
            page: nusadb_core::PageId(u64::from_le_bytes(page)),
            slot: nusadb_core::SlotIdx(u16::from_le_bytes(slot)),
        },
    ))
}

/// Sort `buf` by key and write it as one on-disk run, then clear `buf`.
fn spill_entry_run(
    buf: &mut Vec<(Vec<u8>, Tid)>,
    config: &super::spill::SpillConfig,
    seq: u64,
    run: usize,
    runs: &mut Vec<super::spill::SpillReader>,
) -> Result<(), Error> {
    buf.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    let path = config.dir.join(format!(
        "nusadb-spill-index-{}-{seq}-{run}.tmp",
        std::process::id()
    ));
    let mut writer = super::spill::SpillWriter::create(path)?;
    for (key, tid) in buf.drain(..) {
        writer.write_bytes(&encode_entry(&key, tid))?;
    }
    runs.push(writer.into_reader()?);
    Ok(())
}

/// Build one index by external merge sort: stream the table into sorted runs on disk (a run whenever
/// the buffer fills the maintenance-memory budget), then k-way merge the runs and apply the entries
/// in one global key order via `index_insert_batch`. That drives sequential index writes across the
/// whole build while bounding memory to one run buffer plus the merge heads. Semantics match the
/// chunked path (partial-index predicate, functional key, uniqueness). The runs are transient
/// scratch, deleted on drop; a crash mid-build rolls back with the transaction, so the index ends up
/// complete or absent.
fn backfill_index_external_sort(
    target: &IndexTarget,
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
    config: &super::spill::SpillConfig,
) -> Result<(), Error> {
    let schema = column_types(table);
    let budget = super::ops::maintenance_work_mem();
    let seq = INDEX_SORT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut scan = engine.scan(txn, table.id)?;
    let mut buf: Vec<(Vec<u8>, Tid)> = Vec::new();
    let mut buffered = 0usize;
    let mut runs: Vec<super::spill::SpillReader> = Vec::new();

    // Phase 1: stream the table, generating a sorted run each time the buffer fills the budget.
    while let Some((tid, tuple)) = scan.try_next()? {
        crate::cancel::check()?;
        if super::lock_skip::hidden(table.id, tid) {
            continue;
        }
        let row = row::decode(&tuple, &schema)?;
        if row_is_indexed(target, &row)? {
            let key = entry_key(target, &row, tid)?;
            buffered += key.len() + std::mem::size_of::<(Vec<u8>, Tid)>();
            buf.push((key, tid));
            if buffered >= budget {
                spill_entry_run(&mut buf, config, seq, runs.len(), &mut runs)?;
                buffered = 0;
            }
        }
    }

    // The whole set fit the budget — apply it as one sorted batch (whole-table order, no spill).
    if runs.is_empty() {
        engine.index_insert_batch(txn, target.id, buf)?;
        return Ok(());
    }
    if !buf.is_empty() {
        spill_entry_run(&mut buf, config, seq, runs.len(), &mut runs)?;
    }

    // Phase 2: k-way merge the runs, applying entries in global key order in budget-sized batches.
    let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<EntryHead>> =
        std::collections::BinaryHeap::new();
    for (run, reader) in runs.iter_mut().enumerate() {
        if let Some(record) = reader.read_bytes()? {
            let (key, tid) = decode_entry(&record)?;
            heap.push(std::cmp::Reverse(EntryHead { key, tid, run }));
        }
    }
    let mut out: Vec<(Vec<u8>, Tid)> = Vec::new();
    let mut out_bytes = 0usize;
    while let Some(std::cmp::Reverse(head)) = heap.pop() {
        crate::cancel::check()?;
        let run = head.run;
        out_bytes += head.key.len() + std::mem::size_of::<(Vec<u8>, Tid)>();
        out.push((head.key, head.tid));
        if out_bytes >= budget {
            engine.index_insert_batch(txn, target.id, std::mem::take(&mut out))?;
            out_bytes = 0;
        }
        if let Some(reader) = runs.get_mut(run)
            && let Some(record) = reader.read_bytes()?
        {
            let (key, tid) = decode_entry(&record)?;
            heap.push(std::cmp::Reverse(EntryHead { key, tid, run }));
        }
    }
    if !out.is_empty() {
        engine.index_insert_batch(txn, target.id, out)?;
    }
    Ok(())
}

/// On UPDATE, retire a row's entry from every **partial** index it is leaving: it was indexed
/// (`old` satisfied the predicate) but its new version is not.
///
/// The append-only maintenance dead-stamps an old index entry only when a NEW entry is inserted for
/// the same row under a different key (inside `index_insert`); a row that departs a partial
/// predicate inserts no new entry, so without this its stale entry would linger forever and cause a
/// spurious uniqueness conflict against a genuinely new row. A full (non-partial) index needs
/// nothing here: a key change still inserts a new entry, which dead-stamps the old one.
///
/// The entry must be dead-stamped, not removed: a partial index is a scan path, and a snapshot that
/// still sees the old version (any transaction while this one is open, a REPEATABLE READ one after
/// it commits) must still find the row through it. So the row first moves to a key of its own that
/// no real key can equal ([`parked_key`]), which stamps its entry exactly as a key change does, and
/// that entry, visible to no one else, is then removed.
pub(super) fn remove_departed_index_entries(
    targets: &[IndexTarget],
    old_row: &Row,
    old_tid: Tid,
    new_row: &Row,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for target in targets {
        // A row leaving a key of a guarded unique index keeps the key locked until this
        // transaction ends, so no other one can take the key while this one may still roll back.
        if let Some(guard) = &target.guard
            && row_is_indexed(target, old_row)?
            && !target.suffixes(old_row)?
        {
            let old_key = index_key_for(old_row, &target.keys)?;
            let leaves = !row_is_indexed(target, new_row)?
                || index_key_for(new_row, &target.keys)? != old_key;
            if leaves {
                lock_unique_index_key(target, guard, &old_key, engine, txn)?;
            }
        }
        // Only partial indexes can shed a row without a compensating insert.
        if target.predicate.is_none() {
            continue;
        }
        if row_is_indexed(target, old_row)? && !row_is_indexed(target, new_row)? {
            retire_entry(target, Some(old_row), old_tid, engine, txn)?;
        }
    }
    Ok(())
}

/// Dead-stamp the entry row `tid` holds in `target` (whatever its key), so snapshots that still
/// see the entry keep finding the row while every later one does not: the row moves to its
/// [`parked_key`], which stamps its entry exactly as a key change does, and that entry, visible to
/// no one else, is then removed. When the row holds no entry this leaves the index as it was.
/// `old_row`, when known, is the version the entry was written for (see below).
fn retire_entry(
    target: &IndexTarget,
    old_row: Option<&Row>,
    tid: Tid,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let parked = parked_key(tid);
    engine.index_insert(txn, target.id, &parked, tid)?;
    engine.index_delete(txn, target.id, &parked, tid)?;
    if target.guard.is_some()
        && let Some(old_row) = old_row
    {
        // An entry written before the suffix existed carries the bare key.
        let key = entry_key(target, old_row, tid)?;
        let bare = index_key_for(old_row, &target.keys)?;
        if bare != key {
            engine.index_delete(txn, target.id, &bare, tid)?;
        }
    }
    Ok(())
}

/// Bring the entries every row of `table` holds in the indexes `ids` in line with the rows and with
/// the indexes' keys and predicates as they resolve against the table now ([`resync_index_entries`]
/// with nothing known of before). Rows are streamed. The caller holds the table against writers.
pub(super) fn resync_table_indexes(
    table: &TableSchema,
    ids: &[nusadb_core::IndexId],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let targets: Vec<IndexTarget> = secondary_index_targets(table, engine, txn)?
        .into_iter()
        .filter(|t| ids.contains(&t.id))
        .collect();
    if targets.is_empty() {
        return Ok(());
    }
    let schema = column_types(table);
    let mut scan = engine.scan(txn, table.id)?;
    while let Some((tid, tuple)) = scan.try_next()? {
        crate::cancel::check()?;
        let row = row::decode(&tuple, &schema)?;
        resync_index_entries(&targets, None, &row, tid, engine, txn)?;
    }
    Ok(())
}

/// Bring the entries of `row`@`tid` in every index of `targets` in line with the row as it now is
/// and the predicates and keys as they now resolve, after a DDL statement rewrote the row or changed
/// what an index's predicate or key means (`ALTER COLUMN ... TYPE`, `REINDEX`).
///
/// A row the index holds gets its entry under its current key (an entry under another key is
/// dead-stamped by the insert, and one under the same key is left as it is). A row a partial index
/// does not hold has its entry dead-stamped ([`retire_entry`]), so a snapshot taken before the
/// statement still finds it while every later one does not. `before` gives the targets as they
/// resolved before the change and the row as it was: a row that the index did not hold before
/// needs no retiring. Without it, or for an index that did not resolve before (it was not
/// maintained then), every row the predicate leaves out is retired.
pub(super) fn resync_index_entries(
    targets: &[IndexTarget],
    before: Option<(&[IndexTarget], &Row)>,
    row: &Row,
    tid: Tid,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for target in targets {
        if row_is_indexed(target, row)? {
            guard_unique_entry(target, row, tid, engine, txn)?;
            engine.index_insert(txn, target.id, &entry_key(target, row, tid)?, tid)?;
            continue;
        }
        let old = before.and_then(|(old_targets, old_row)| {
            old_targets
                .iter()
                .find(|t| t.id == target.id)
                .map(|t| (t, old_row))
        });
        match old {
            Some((old_target, old_row)) => {
                if row_is_indexed(old_target, old_row)? {
                    retire_entry(old_target, Some(old_row), tid, engine, txn)?;
                }
            },
            None => retire_entry(target, None, tid, engine, txn)?,
        }
    }
    Ok(())
}

/// The key a row departing a partial index moves to for an instant (see
/// [`remove_departed_index_entries`]): a leading `0xFF`, above every field tag an encoded key starts
/// with, then the row's address, so it equals no real key and no other row's.
fn parked_key(tid: Tid) -> [u8; 12] {
    let mut out = [0xFF; 12];
    out[2..10].copy_from_slice(&tid.page.0.to_be_bytes());
    out[10..].copy_from_slice(&tid.slot.0.to_be_bytes());
    out
}

// === UPDATE / DELETE ======================================================

/// The source of an `UPDATE ... FROM` / `DELETE ... USING`: the derived relation `sub` when there is
/// one, else the rows of `table`; `None` without a source. Held in memory while it fits the work
/// budget, else spilled (see [`super::dml_join`]).
fn join_source(
    sub: Option<&crate::planner::SelectPlan>,
    table: Option<&TableSchema>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<super::dml_join::JoinSource>, Error> {
    let Some(table) = table else {
        return Ok(None);
    };
    let source = if let Some(sub) = sub {
        let op = crate::planner::plan_select(sub.clone());
        let mut rows = super::stream::stream_op(&op, engine, txn)?;
        super::dml_join::JoinSource::load(&mut *rows)?
    } else {
        super::dml_join::JoinSource::load(&mut super::dml_join::TableRows(TargetRows::scan(
            table, engine, txn,
        )?))?
    };
    Ok(Some(source))
}

/// Find an UPDATE/DELETE's target rows through an index, the way a `SELECT` with the same `WHERE`
/// finds its rows, in place of the full [`scan_table`].
///
/// Returns `None` (the caller then reads the whole table) when no index serves the `WHERE` (see
/// [`target_scan`]). The `WHERE` is constant-folded first, exactly as a `SELECT`'s is before an
/// index is chosen, so `id = 5::bigint` or a quoted `uuid` literal is a key like `id = 5`; the
/// caller still applies the `WHERE` as written to every row found.
///
/// Correctness: the rows returned are a *superset* of the qualifying rows (an index read over the
/// bounds the `WHERE` implies holds every row the `WHERE` keeps, and the caller re-applies the full
/// `WHERE` per row), so no qualifying row is missed and no extra row is affected. They are visible
/// under the statement's snapshot exactly as a full scan would see them, and a range or list read
/// comes back in the order a full scan reads them (row address order), so row triggers fire and
/// `RETURNING` rows come out in the same order as before; a unique point lookup or a list of unique
/// keys keeps the order of its keys, as it always has.
pub(super) fn try_point_get_rows(
    table: &TableSchema,
    filter: Option<&TypedExpr>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<Vec<(Tid, Row)>>, Error> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let folded = crate::planner::fold_constants(filter.clone());
    let Some(found) = target_scan(table, &folded, engine, txn)? else {
        return Ok(None);
    };
    let mut rows = Vec::new();
    for (lo, hi) in &found.ranges {
        rows.extend(index_scan_table(
            table,
            &found.index,
            lo,
            hi,
            found.key_columns,
            engine,
            txn,
        )?);
    }
    if !found.unique {
        // A row has one visible key per index, but two listed keys may meet one row only if the
        // list repeats a key; the row is changed once either way.
        rows.sort_by_key(|(tid, _)| *tid);
        rows.dedup_by_key(|(tid, _)| *tid);
    }
    Ok(Some(rows))
}

/// The index read that finds the target rows of a plain `UPDATE` or `DELETE` of `table` under the
/// constant-folded `WHERE` `filter`, or `None` for a full read.
///
/// A unique point lookup (`WHERE pk = const`, or a list of whole unique keys) is taken first, over
/// the complete column indexes and then the unique partial ones whose predicate the `WHERE` implies,
/// with no statistics needed: it reads at most one row per key. Otherwise the index is chosen
/// exactly as for a `SELECT` with the same `WHERE` (ranges, a prefix of a composite key, a list of
/// keys, a partial index the `WHERE` implies), weighed with the table's statistics when it has
/// them, so a bound that keeps most of the table stays a full read. Under `SERIALIZABLE` only the
/// unique point lookup is used: a full read of the table there also guards against a concurrent
/// insert of a new matching row, which a range read through an index does not record.
fn target_scan(
    table: &TableSchema,
    filter: &TypedExpr,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<TargetScan>, Error> {
    let (metas, partial) = point_metas(table, engine, txn)?;
    // A unique point lookup: a `SeqScan`-superset guarantee plus the bound of at most one row per
    // key. No stats are passed: an equality on a unique whole key is always cheaper than a full
    // scan, so the cost gate is unnecessary here.
    if let Some(found) = unique_point_scan(table, &metas, filter) {
        return Ok(Some(found));
    }
    let partial_metas: Vec<crate::planner::IndexMeta> = if partial.is_empty() {
        Vec::new()
    } else {
        let predicates = super::partial_index_predicates(table);
        partial
            .into_iter()
            .filter_map(|(info, columns)| {
                let (predicate, _) = predicates.get(info.predicate.as_deref()?)?;
                Some(crate::planner::IndexMeta {
                    name: info.name,
                    columns,
                    key_exprs: Vec::new(),
                    unique: info.unique,
                    predicate: Some(predicate),
                })
            })
            .collect()
    };
    let unique_partial: Vec<crate::planner::IndexMeta> =
        partial_metas.iter().filter(|m| m.unique).cloned().collect();
    if !unique_partial.is_empty()
        && let Some(found) = unique_point_scan(table, &unique_partial, filter)
    {
        return Ok(Some(found));
    }
    if matches!(
        engine.txn_isolation(txn),
        Some(nusadb_core::IsolationLevel::Serializable)
    ) {
        return Ok(None);
    }
    let mut all = metas;
    all.extend(partial_metas);
    if all.is_empty() {
        return Ok(None);
    }
    let stats = engine.table_stats(table.id)?;
    let ctx = stats
        .as_ref()
        .map(|stats| super::cost::ScanStats::new(table, stats));
    Ok(
        match crate::planner::try_index_scan_for(table, &all, filter, ctx.as_ref()) {
            Some(crate::planner::PhysicalOperator::IndexScan {
                index,
                lo,
                hi,
                key_columns,
                unique_point,
                ..
            }) => Some(TargetScan {
                index,
                ranges: vec![(lo, hi)],
                key_columns,
                unique: unique_point,
            }),
            Some(crate::planner::PhysicalOperator::IndexPoints {
                index,
                points,
                key_columns,
                unique,
                ..
            }) => Some(TargetScan {
                index,
                ranges: points
                    .into_iter()
                    .map(|key| {
                        (
                            std::ops::Bound::Included(key.clone()),
                            std::ops::Bound::Included(key),
                        )
                    })
                    .collect(),
                key_columns,
                unique,
            }),
            _ => None,
        },
    )
}

/// The indexes of `table` a target row can be found through: the complete plain-column indexes
/// over every row, and apart from them the partial ones with their key columns (their predicates
/// are resolved only when the first are not enough).
#[allow(
    clippy::type_complexity,
    reason = "two lists the one caller takes apart at once"
)]
fn point_metas(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<
    (
        Vec<crate::planner::IndexMeta>,
        Vec<(crate::IndexInfo, Vec<usize>)>,
    ),
    Error,
> {
    // Resolve the table's scannable indexes to planner metadata with key-column ordinals (mirrors
    // the analyzer's `resolve_table_indexes`, but from the executor's live catalog view).
    let mut metas: Vec<crate::planner::IndexMeta> = Vec::new();
    let mut partial: Vec<(crate::IndexInfo, Vec<usize>)> = Vec::new();
    // The indexes of this very table: another schema's table of the same name, or a temporary one,
    // has indexes of its own, and a row address read through them belongs to that other table.
    for info in super::scannable_indexes_of(engine, txn, table)? {
        let mut columns = Vec::with_capacity(info.columns.len());
        let mut ok = true;
        for col in &info.columns {
            let Some(ord) = table.columns.iter().position(|c| &c.name == col) else {
                ok = false;
                break;
            };
            columns.push(ord);
        }
        if !ok || columns.is_empty() {
            continue;
        }
        if info.predicate.is_some() {
            // Its predicate waits for the second pass.
            partial.push((info, columns));
            continue;
        }
        metas.push(crate::planner::IndexMeta {
            name: info.name,
            columns,
            key_exprs: Vec::new(),
            unique: info.unique,
            predicate: None,
        });
    }
    Ok((metas, partial))
}

/// How `EXPLAIN` says the rows a plain `UPDATE` or `DELETE` of `table` changes are found: through
/// the index it reads them from (by one key or range, a list of keys, or the keys an uncorrelated
/// subquery returns), or by a full read.
///
/// # Errors
/// Storage errors.
pub(super) fn describe_target_rows(
    table: &TableSchema,
    filter: Option<&TypedExpr>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<String, Error> {
    let full = format!("SeqScan: {}", table.name);
    let Some(filter) = filter else {
        return Ok(full);
    };
    let mut sampled = crate::planner::fold_constants(filter.clone());
    let from_subquery = sample_subquery_lists(&mut sampled);
    Ok(match target_scan(table, &sampled, engine, txn)? {
        Some(found) if from_subquery => {
            format!(
                "IndexScan: {} using {} (keys from a subquery)",
                table.name, found.index
            )
        },
        Some(found) if found.ranges.len() > 1 => {
            format!(
                "IndexScan: {} using {} ({} keys)",
                table.name,
                found.index,
                found.ranges.len()
            )
        },
        Some(found) => format!("IndexScan: {} using {}", table.name, found.index),
        None => full,
    })
}

/// Put a list of two sample values in place of each uncorrelated `col IN (SELECT ...)` of the
/// top-level `AND` chain of `filter`, as it becomes a list of values before the rows are found.
/// Whether any was replaced.
fn sample_subquery_lists(filter: &mut TypedExpr) -> bool {
    use crate::planner::TypedExprKind as K;
    match &mut filter.kind {
        K::Binary {
            left,
            op: ast::BinaryOp::And,
            right,
        } => {
            let left = sample_subquery_lists(left);
            sample_subquery_lists(right) || left
        },
        K::InSubquery {
            expr,
            plan,
            negated: false,
        } if !super::ops::plan_has_outer_column(plan) => {
            let ty = expr.ty;
            let Some(first) = super::ops::sample_value(ty) else {
                return false;
            };
            let second = match &first {
                ast::Value::Int(_) => ast::Value::Int(1),
                ast::Value::Text(_) => ast::Value::Text("a".to_owned()),
                other => other.clone(),
            };
            let list = [first, second]
                .into_iter()
                .map(|v| TypedExpr {
                    kind: K::Literal(v),
                    ty,
                })
                .collect();
            let probe = std::mem::replace(
                expr,
                Box::new(TypedExpr {
                    kind: K::Literal(ast::Value::Null),
                    ty,
                }),
            );
            filter.kind = K::InList {
                expr: probe,
                list,
                negated: false,
                set: None,
            };
            true
        },
        _ => false,
    }
}

/// An index read that finds target rows: the index, the key range of each read, how many key
/// columns a range bounds, and whether each range is a unique point (at most one row).
struct TargetScan {
    index: String,
    ranges: Vec<KeyRange>,
    key_columns: usize,
    unique: bool,
}

/// The bounds of one index key range.
type KeyRange = (
    std::ops::Bound<Vec<ast::Value>>,
    std::ops::Bound<Vec<ast::Value>>,
);

/// The index ranges of the unique point lookups `filter` maps onto among `metas`, if any: one
/// whole-key equality, or a list of whole keys (`pk IN (...)`), each matching at most one row.
fn unique_point_scan(
    table: &TableSchema,
    metas: &[crate::planner::IndexMeta],
    filter: &TypedExpr,
) -> Option<TargetScan> {
    match crate::planner::try_point_get_index(table, metas, filter) {
        Some(crate::planner::PhysicalOperator::IndexScan {
            index,
            lo,
            hi,
            key_columns,
            unique_point: true,
            ..
        }) => Some(TargetScan {
            index,
            ranges: vec![(lo, hi)],
            key_columns,
            unique: true,
        }),
        Some(crate::planner::PhysicalOperator::IndexPoints {
            index,
            points,
            key_columns,
            unique: true,
            ..
        }) => Some(TargetScan {
            index,
            ranges: points
                .into_iter()
                .map(|key| {
                    (
                        std::ops::Bound::Included(key.clone()),
                        std::ops::Bound::Included(key),
                    )
                })
                .collect(),
            key_columns,
            unique: true,
        }),
        _ => None,
    }
}

/// Rebuild the whole-table **post-update image** for a plain `UPDATE` whose target rows were found
/// through the index (so the image was not materialized during the match pass). Scans every visible
/// row and substitutes each updated row's new value by `Tid`, yielding exactly what `result_rows`
/// would have held on the sequential-scan path — the set the whole-table uniqueness fallback checks.
/// Only reached when the `O(log n)` uniqueness probe cannot cover a constraint, so paying a full scan
/// here is unavoidable and no worse than the pre-index behavior.
fn rebuild_post_update_rows(
    table: &TableSchema,
    to_update: &[(Tid, Option<Row>, Row)],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    let updated: HashMap<Tid, &Row> = to_update.iter().map(|(tid, _, new)| (*tid, new)).collect();
    Ok(scan_table(table, engine, txn)?
        .into_iter()
        .map(|(tid, row)| updated.get(&tid).map_or(row, |new| (*new).clone()))
        .collect())
}

/// Combine a parent write's result with a descendant sub-plan's, for inheritance/partition
/// propagation: row counts add; `RETURNING` row sets concatenate (keeping the parent's column
/// headers). Both operands always share a shape (all sub-plans are the same verb over the same
/// column set), so a mismatch is an internal invariant break.
fn combine_write_results(
    parent: ExecutionResult,
    child: ExecutionResult,
) -> Result<ExecutionResult, Error> {
    Ok(match (parent, child) {
        (ExecutionResult::Updated(a), ExecutionResult::Updated(b)) => {
            ExecutionResult::Updated(a + b)
        },
        (ExecutionResult::Deleted(a), ExecutionResult::Deleted(b)) => {
            ExecutionResult::Deleted(a + b)
        },
        (
            ExecutionResult::Rows {
                columns,
                mut rows,
                command,
            },
            ExecutionResult::Rows { rows: more, .. },
        ) => {
            rows.extend(more);
            ExecutionResult::Rows {
                columns,
                rows,
                command,
            }
        },
        _ => {
            return Err(Error::Internal(
                "mismatched result shapes while propagating a write to descendants".to_owned(),
            ));
        },
    })
}

pub(super) fn run_update(
    plan: &UpdatePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // An `UPDATE` on an inheritance/partition parent (without `ONLY`) also updates every descendant:
    // run the parent's own (`ONLY`) update, then each descendant sub-plan, combining the row counts
    // (or `RETURNING` rows). The common non-parent case has an empty `propagate` and returns directly.
    // The movement registry keeps a row this statement moved between partitions from being
    // re-matched by a later branch's scan (each row is visited once, like the reference engine).
    let _moves = super::move_skip::scope();
    if plan.propagate.is_empty() {
        return run_update_single(plan, &plan.table, engine, txn, None);
    }
    // The statement names the parent, so only the parent's statement-level triggers fire, once,
    // around every row the statement changes in any descendant.
    over_parent_statement(&plan.table, ast::TriggerEvent::Update, engine, txn, || {
        let mut reads = ParentReads {
            source: join_source(plan.from_plan.as_deref(), plan.from.as_ref(), engine, txn)?,
            subqueries: Vec::new(),
        };
        let mut take = |table: &UpdatePlan| {
            let values = table.assignments.iter().map(|a| &a.value);
            reads.take(values.chain(table.filter.as_ref()), engine, txn)
        };
        let own = take(plan)?;
        let subs = plan
            .propagate
            .iter()
            .map(take)
            .collect::<Result<Vec<_>, _>>()?;
        let mut result =
            run_update_single(plan, &plan.table, engine, txn, Some(reads.answered(&own)))?;
        for (sub, answers) in plan.propagate.iter().zip(&subs) {
            // A row reached through the parent takes the parent's default for `SET x = DEFAULT`,
            // as the statement names the parent.
            result = combine_write_results(
                result,
                run_update_single(sub, &plan.table, engine, txn, Some(reads.answered(answers)))?,
            )?;
        }
        Ok(result)
    })
}

/// Run `write`, a statement naming the parent `table` whose rows land in its descendants, between
/// the parent's `BEFORE` and `AFTER` statement-level triggers for `event`. The descendants' own
/// statement triggers are the caller's to leave out (see
/// [`super::trigger::TriggerSet::statement_triggers_if`]).
fn over_parent_statement<T>(
    table: &TableSchema,
    event: ast::TriggerEvent,
    engine: &dyn StorageEngine,
    txn: TxnId,
    write: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    let triggers =
        super::trigger::load_table_triggers(&table.schema, &table.name, event, engine, txn)?;
    triggers.fire_stmt_before(table, engine, txn)?;
    let out = write()?;
    triggers.fire_stmt_after(table, engine, txn)?;
    Ok(out)
}

#[allow(
    clippy::too_many_lines,
    reason = "one contiguous UPDATE path: point-get vs scan, per-row eval, uniqueness, RLS, RETURNING"
)]
fn run_update_single(
    plan: &UpdatePlan,
    named: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
    reads: Option<TableReads<'_>>,
) -> Result<ExecutionResult, Error> {
    let schema = column_types(&plan.table);
    // Find the target rows through the backing index when the `WHERE` is a unique point lookup
    // (`UPDATE t ... WHERE pk = const`) — `O(log n)` instead of a full-table `scan_table`. Only for a
    // plain `UPDATE` (an `UPDATE ... FROM` join needs the whole target relation); the per-row `WHERE`
    // below is re-applied unchanged, so the index path only narrows the candidate set to a superset.
    // `via_index` records that the whole-table image (`result_rows`) was NOT materialized, so the
    // uniqueness fallback rebuilds it on demand (see `enforce_unique_over_rows` call below).
    // Resolve any *uncorrelated* subquery in the SET values / WHERE to a literal once, before the
    // target rows are found and the per-row loop runs, for example
    // `SET x = (SELECT max(v) FROM other)`, or `WHERE id IN (SELECT ...)`, whose list of keys can
    // then find the rows through the key's index.
    // A correlated subquery (one referencing the target row) is left in place for `per_row`, which
    // runs it for each row.
    let mut assignments = plan.assignments.clone();
    let mut filter = plan.filter.clone();
    let values = assignments.iter_mut().map(|a| &mut a.value);
    resolve_uncorrelated(values.chain(filter.as_mut()), reads, engine, txn)?;
    let (mut rows, via_index) = match plan
        .from
        .is_none()
        .then(|| try_point_get_rows(&plan.table, filter.as_ref(), engine, txn))
        .transpose()?
        .flatten()
    {
        Some(rows) => (TargetRows::Found(rows.into_iter()), true),
        None => (TargetRows::scan(&plan.table, engine, txn)?, false),
    };
    // Compute the post-update state first: matched rows take their new values, unmatched rows stay.
    // PRIMARY KEY / UNIQUE must hold over the *whole* resulting table (a new key may collide with an
    // untouched row or with another updated row), so validate before writing anything.
    //
    // Heap-only-tuple fast path: gate the whole-table uniqueness materialize+sort and the per-row
    // index maintenance on the columns the SET actually assigns. A row keeps its address (row-id)
    // across MVCC versions (an update rewrites in place with a version chain), so an index whose key
    // columns the SET does not touch still maps its unchanged key to the same live row — its entry
    // needs no rewrite. Likewise a SET that touches no unique/PK column cannot create a duplicate.
    // This turns a large non-key range UPDATE from O(n log n) whole-table work into a pure in-place
    // update. `set_cols` is the assigned column ordinals, PLUS every STORED generated column: a
    // generated column's stored value is recomputed from its dependencies on any assignment, so it
    // can change without being assigned directly — folding all generated columns in (conservatively)
    // keeps a generated key/index column from ever being mis-classified as untouched.
    // Triggers: load UPDATE triggers once; a per-row trigger needs the old row image so
    // `OLD.col` can be bound, so force capture when one exists.
    let triggers = super::trigger::load_table_triggers(
        &plan.table.schema,
        &plan.table.name,
        ast::TriggerEvent::Update,
        engine,
        txn,
    )?
    .statement_triggers_if(reads.is_none());
    let mut set_cols: HashSet<usize> = plan.assignments.iter().map(|a| a.column).collect();
    if triggers.has_before_row() {
        // A BEFORE row trigger may rewrite any column of the new row.
        set_cols.extend(0..plan.table.columns.len());
    } else if !set_cols.is_empty() {
        set_cols.extend(super::coldefault::generated_column_ordinals(
            &plan.table,
            engine,
            txn,
        )?);
    }
    let needs_unique = table_has_unique_constraint(&plan.table, engine)?
        && update_touches_unique_columns(&plan.table, &set_cols, engine, txn)?;
    let is_fk_parent = table_is_fk_parent(&plan.table, engine, txn)?;
    let mut index_targets = secondary_index_targets(&plan.table, engine, txn)?;
    index_targets.retain(|target| index_target_touched_by_set(target, &set_cols));
    // Track each matched row's pre-update value when a changed PRIMARY KEY must propagate to FK
    // children, its old secondary-index entries must be removed, a row trigger binds
    // `OLD`, or an IVM view over this table needs the delete side of the delta.
    let has_ivm = super::ivm::has_views_for_base(engine, txn, &plan.table)?;
    // An update through a partitioned parent may move a row, which fires the source partition's
    // DELETE row triggers with the old row.
    // An exclusion constraint compares the old images too (an unchanged row is not re-checked).
    let has_exclusion = super::exclusion::table_has_exclusion(&plan.table, engine, txn)?;
    let track_old = is_fk_parent
        || has_exclusion
        || !index_targets.is_empty()
        || triggers.needs_old_image()
        || has_ivm
        || (plan.partition_via_parent
            && super::trigger::load_table_triggers(
                &plan.table.schema,
                &plan.table.name,
                ast::TriggerEvent::Delete,
                engine,
                txn,
            )?
            .needs_old_image());
    let mut to_update: Vec<(Tid, Option<Row>, Row)> = Vec::new();
    let mut result_rows: Vec<Row> = Vec::new();
    // The matched rows' pre-update images, for the committed-state uniqueness re-check's
    // rewritten-key exclusion. Only kept when uniqueness is enforced.
    let mut old_for_unique: Vec<Row> = Vec::new();
    // `UPDATE ... FROM <src>`: the FROM rows the SET values and WHERE join against. Scanned
    // once; each target row uses the first FROM row the WHERE (over `target ++ from`) matches.
    // The FROM source rows: a derived source (`FROM (VALUES ...)` / `(SELECT ...)`) runs its inlined
    // plan; a named source is scanned; a plain UPDATE has none.
    let from_rows = match reads {
        Some(reads) => reads.parent.source.clone(),
        None => join_source(plan.from_plan.as_deref(), plan.from.as_ref(), engine, txn)?,
    };
    let per_row = PerRow {
        enabled: reads.is_none(),
        engine,
        txn,
    };
    // Generated columns: SET-ting one is an error; any other SET recomputes them against the
    // new row (`finalize_updated_row` per updated row below). `fills` is a no-op when none are generated.
    let fills = super::coldefault::column_fills(&plan.table, engine, txn)?;
    let coercions = column_coercions(&plan.table, engine, txn)?;
    {
        let set_cols: HashSet<usize> = assignments
            .iter()
            .filter(|a| !a.default)
            .map(|a| a.column)
            .collect();
        reject_explicit_generated(&plan.table, &fills, &set_cols)?;
    }
    // `SET x = DEFAULT` takes the default of the table the statement names: a partitioned
    // parent's for a row reached through it, the target's own otherwise.
    let named_fills = if !assignments.iter().any(|a| a.default) || named.id == plan.table.id {
        None
    } else {
        Some(defaults_by_name(&plan.table, named, engine, txn)?)
    };
    let defaults = named_fills.as_deref().unwrap_or(&fills);
    if let Some(from_rows) = from_rows {
        // Join: each target row takes the first FROM row matching the WHERE over the concatenated
        // row and applies the SET against that combined row. No match leaves the row unchanged.
        super::dml_join::join_each(
            rows,
            from_rows,
            filter.as_ref(),
            plan.table.columns.len(),
            &mut |tid, row, candidates| {
                // A row this statement's own row movement just inserted here is already final.
                if super::move_skip::moved_here(plan.table.id, tid) {
                    return Ok(());
                }
                while let Some(frow) = candidates.next_row()? {
                    let mut combined = row.clone();
                    combined.extend(frow.iter().cloned());
                    if per_row.matches(filter.as_ref(), &combined)? {
                        let old = track_old.then(|| row.clone());
                        let mut assigned = apply_assignments_ctx(
                            &per_row.assignments(&assignments, &combined)?,
                            &plan.table,
                            row.clone(),
                            &combined,
                        )?;
                        apply_default_assignments(&mut assigned, &assignments, defaults, engine)?;
                        let new_row =
                            finalize_updated_row(assigned, &fills, &plan.table, &coercions)?;
                        if needs_unique {
                            result_rows.push(new_row.clone());
                            old_for_unique.push(row);
                        }
                        to_update.push((tid, old, new_row));
                        return Ok(());
                    }
                }
                if needs_unique {
                    result_rows.push(row);
                }
                Ok(())
            },
        )?;
    } else {
        while let Some((tid, row)) = rows.try_next()? {
            // A row this statement's own row movement just inserted here is already final — a later
            // branch re-matching it would double-apply the SET (and double its RETURNING row).
            if super::move_skip::moved_here(plan.table.id, tid) {
                continue;
            }
            if per_row.matches(filter.as_ref(), &row)? {
                let old = track_old.then(|| row.clone());
                if needs_unique {
                    old_for_unique.push(row.clone());
                }
                let values = per_row.assignments(&assignments, &row)?;
                let mut assigned = apply_assignments(&values, &plan.table, row)?;
                apply_default_assignments(&mut assigned, &assignments, defaults, engine)?;
                let new_row = finalize_updated_row(assigned, &fills, &plan.table, &coercions)?;
                if needs_unique {
                    result_rows.push(new_row.clone());
                }
                to_update.push((tid, old, new_row));
            } else if needs_unique {
                result_rows.push(row);
            }
        }
    }
    // BEFORE triggers: fire statement-level once, then row-level for each matched row, before
    // any constraint check, partition check or write. A row trigger may rewrite the new row or skip
    // it, so the images the uniqueness check carries are taken again from what remains.
    triggers.fire_stmt_before(&plan.table, engine, txn)?;
    if triggers.has_before_row() {
        triggers.fire_rows_before(
            &plan.table,
            &mut to_update,
            |(_, old, new)| (old.as_deref(), Some(new)),
            engine,
            txn,
        )?;
        if needs_unique {
            old_for_unique = to_update
                .iter()
                .filter_map(|(_, old, _)| old.clone())
                .collect();
        }
    }
    // NOT NULL on the new images, after the BEFORE triggers that may repair or introduce a NULL.
    enforce_not_null(&plan.table, to_update.iter().map(|(_, _, new)| new))?;
    // Row movement: a SET whose new image leaves this partition's bound is performed as a DELETE
    // here plus an INSERT routed through the topmost parent (the reference engine's behavior) —
    // never an in-place write that would strand the row where the pruning layer misses it. Moved
    // entries stay in `to_update` (RETURNING order is position-based); the apply loop below
    // diverts them.
    let moved_mask = {
        let new_rows: Vec<&Row> = to_update.iter().map(|(_, _, row)| row).collect();
        partition_bound_violations(&plan.table, &new_rows, engine, txn)?
    };
    // A direct `UPDATE <partition>` names the partition as the statement's target, so a row may
    // not leave it — the reference engine refuses rather than moves (movement applies only when
    // the update arrived THROUGH the parent, whose tree the row stays inside).
    if !plan.partition_via_parent && moved_mask.iter().any(|&moved| moved) {
        return Err(Error::Coded {
            message: format!(
                "new row for relation \"{}\" violates partition constraint; the updated \
                 partition key leaves this partition's bound; UPDATE the partitioned parent \
                 instead to move the row",
                plan.table.name
            ),
            sqlstate: "23514", // check_violation
        });
    }
    // Row-level security WITH CHECK: each post-update row must satisfy the applicable policies.
    // Checked before any write, so a violation aborts the whole UPDATE (the transaction rolls back).
    if let Some(check) = plan.rls_check.as_ref() {
        for (_, _, new_row) in &to_update {
            if !predicate_matches(Some(check), new_row)? {
                return Err(Error::RlsCheckViolation {
                    table: plan.table.name.clone(),
                });
            }
        }
    }
    // WITH CHECK OPTION: each post-update row written through a checked view must remain visible
    // through it (satisfy the view's `WHERE`). Checked before any write, like the RLS check.
    if let Some(check) = plan.view_check.as_ref() {
        for (_, _, new_row) in &to_update {
            if !predicate_matches(Some(&check.predicate), new_row)? {
                return Err(Error::ViewCheckOptionViolation {
                    view: check.view.clone(),
                });
            }
        }
    }
    // FOREIGN KEY: each updated row must still reference an existing parent…
    let updated_rows: Vec<Row> = to_update.iter().map(|(_, _, new)| new.clone()).collect();
    if needs_unique {
        // Serialize concurrent writers of the same key before the snapshot-based uniqueness check:
        // two UPDATEs that set different rows to the *same* new key each scan a
        // snapshot blind to the other and would both commit a duplicate. The no-wait key lock over
        // the rows actually written makes the second writer abort here, exactly as the INSERT path
        // (`enforce_unique_on_insert`) does. (The deeper frozen-snapshot case under RR/SER is
        // handled by the engine.) A row that keeps every key it had writes no new key and takes no
        // lock: a BEFORE trigger makes every column count as assigned, and locking a key the row
        // already held would conflict with a concurrent child row that references it.
        let changing =
            rows_changing_a_unique_key(&plan.table, &old_for_unique, &updated_rows, engine, txn)?;
        lock_unique_keys(&plan.table, &changing, engine, txn)?;
        let rewritten: HashSet<Tid> = to_update.iter().map(|(tid, _, _)| *tid).collect();
        // Fast path: probe each constraint's backing index for the new keys in O(log n) under the
        // latest-committed view, instead of the two whole-table scan+sort checks. Falls back to those
        // (snapshot whole-table check + the latest-committed cross-transaction check) when a
        // constraint is not probe-eligible (no backing index, or a Float/NUMERIC key that encodes
        // inconsistently).
        if !try_update_unique_by_index_probe(
            &plan.table,
            &rewritten,
            &old_for_unique,
            &updated_rows,
            engine,
            txn,
        )? {
            // The probe could not cover a constraint (no backing index, or a key type that encodes
            // inconsistently), so fall back to checking the new keys over the whole post-update
            // image. When the target rows
            // were found through the index (`via_index`), the whole-table post-update image was never
            // materialized — rebuild it now (a full scan, unavoidable for this check) so the fallback
            // sees exactly the rows the scan path would have.
            let whole_table;
            // A BEFORE row trigger may have rewritten or skipped rows the image was built from.
            let result_rows = if via_index || triggers.has_before_row() {
                whole_table = rebuild_post_update_rows(&plan.table, &to_update, engine, txn)?;
                &whole_table
            } else {
                &result_rows
            };
            enforce_unique_over_rows(&plan.table, result_rows, &updated_rows, engine, txn)?;
            enforce_new_keys_vs_committed(
                &plan.table,
                &rewritten,
                &old_for_unique,
                &updated_rows,
                engine,
                txn,
            )?;
        }
    }
    enforce_fk_on_child_write(&plan.table, &updated_rows, &updated_rows, engine, txn)?;
    enforce_check_on_write(&plan.table, &updated_rows, engine, txn)?;
    if has_exclusion {
        let rewritten: HashSet<Tid> = to_update.iter().map(|(tid, _, _)| *tid).collect();
        let olds: Vec<Row> = to_update
            .iter()
            .filter_map(|(_, old, _)| old.clone())
            .collect();
        super::exclusion::enforce_on_write(
            &plan.table,
            &updated_rows,
            &rewritten,
            &olds,
            engine,
            txn,
        )?;
    }
    // …and a changed parent key must be propagated to its children (ON UPDATE) before any write.
    if is_fk_parent {
        let fk_changes: Vec<(Tid, Row, Row)> = to_update
            .iter()
            .filter_map(|(tid, old, new)| old.as_ref().map(|o| (*tid, o.clone(), new.clone())))
            .collect();
        enforce_fk_on_parent_update(&plan.table, &fk_changes, engine, txn)?;
    }
    // RETURNING projects each updated row's *post-update* values.
    let mut returned: Vec<(Tid, Row)> = Vec::new();
    let mut moved: Vec<(Tid, Option<Row>, Row)> = Vec::new();
    for (i, (tid, old, new_row)) in to_update.iter().enumerate() {
        if moved_mask.get(i).copied().unwrap_or(false) {
            // Row movement: delete-from-source + routed insert, applied after this loop so the
            // in-place updates land first. RETURNING still projects the moved row's new image
            // here, in matched order.
            moved.push((*tid, old.clone(), new_row.clone()));
            if !plan.returning.is_empty() {
                returned.push((*tid, project_row(&plan.returning, new_row)?));
            }
            continue;
        }
        let bytes = row::encode(new_row, &schema)?;
        let new_tid = engine.update(txn, plan.table.id, *tid, &bytes)?;
        // Add the new row version's secondary-index entries. The old tid's entries are
        // *not* removed here: they stay until VACUUM reclaims the old version, so a frozen
        // REPEATABLE READ / SERIALIZABLE snapshot can still find the pre-update version through the
        // index. The index scan filters every entry by per-tid MVCC visibility, so the superseded
        // old version (now `xmax`-stamped) is invisible to readers that should not see it.
        if !index_targets.is_empty() {
            // First shed any PARTIAL index the row is leaving (its predicate no longer holds), so
            // the departed entry does not linger and cause a false uniqueness conflict.
            if let Some(old) = old {
                remove_departed_index_entries(&index_targets, old, *tid, new_row, engine, txn)?;
            }
            insert_into_indexes(&index_targets, new_row, new_tid, engine, txn)?;
        }
        if !plan.returning.is_empty() {
            returned.push((*tid, project_row(&plan.returning, new_row)?));
        }
    }
    // Row movement happens after the in-place applies: DELETE from this partition + INSERT
    // routed through the topmost parent (uniqueness enforced in the destination). The reference
    // firing order applies: the moved rows already fired BEFORE UPDATE above; the movement fires
    // DELETE triggers here and INSERT triggers in the destination — never AFTER UPDATE.
    // A row whose move a BEFORE DELETE trigger skipped stays where it was, unchanged.
    let unmoved = if moved.is_empty() {
        HashSet::new()
    } else {
        move_rows_across_partitions(
            &plan.table,
            &moved,
            plan.rls_check.as_ref(),
            is_fk_parent,
            engine,
            txn,
        )?
    };
    // AFTER triggers: row-level for each updated-in-place row, then statement-level once.
    if triggers.has_after_row() {
        for (i, (_, old, new_row)) in to_update.iter().enumerate() {
            if moved_mask.get(i).copied().unwrap_or(false) {
                continue;
            }
            triggers.fire_row_after(&plan.table, old.as_deref(), Some(new_row), engine, txn)?;
        }
    }
    triggers.fire_stmt_after(&plan.table, engine, txn)?;
    // Incremental view maintenance: an UPDATE is a delete of the old image + insert of the
    // new one on each IVM view (old images captured above via `has_ivm`).
    if has_ivm {
        // A moved row leaves this table: its old image is removed here and its new image is
        // accounted to the destination (inside the movement's insert path).
        let new_rows: Vec<Row> = to_update
            .iter()
            .enumerate()
            .filter(|(i, _)| !moved_mask.get(*i).copied().unwrap_or(false))
            .map(|(_, (_, _, new))| new.clone())
            .collect();
        let old_rows: Vec<Row> = to_update
            .iter()
            .filter(|(tid, _, _)| !unmoved.contains(tid))
            .filter_map(|(_, old, _)| old.clone())
            .collect();
        super::ivm::maintain_on_change(&plan.table, &new_rows, &old_rows, engine, txn)?;
    }
    let updated = to_update.len() - unmoved.len();
    if plan.returning.is_empty() {
        Ok(ExecutionResult::Updated(updated))
    } else {
        Ok(ExecutionResult::Rows {
            columns: plan.returning.iter().map(|p| p.name.clone()).collect(),
            rows: returned
                .into_iter()
                .filter(|(tid, _)| !unmoved.contains(tid))
                .map(|(_, row)| row)
                .collect(),
            command: RowsCommand::Update,
        })
    }
}

/// Execute DML on a view whose `INSTEAD OF` trigger replaces the write: build the `NEW`/`OLD`
/// view rows, fire the trigger for each, and report the row count (or `RETURNING` projection) —
/// nothing else is written by the statement itself; whatever the trigger's action does IS the
/// write, exactly the reference engine's contract.
pub(super) fn run_instead_of_dml(
    plan: &crate::planner::InsteadOfDmlPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let set = super::trigger::load_table_triggers(
        &plan.view.schema,
        &plan.view.name,
        plan.event,
        engine,
        txn,
    )?;
    if !set.has_instead_row() {
        // The trigger was dropped between analysis and execution — refuse rather than guess.
        return Err(Error::Coded {
            message: format!(
                "view \"{}\" no longer has an INSTEAD OF {} trigger",
                plan.view.name,
                plan.event.as_str()
            ),
            sqlstate: "55000", // object_not_in_prerequisite_state
        });
    }
    let view_types: Vec<ColumnType> = plan.view.columns.iter().map(|c| c.ty).collect();
    let empty: Row = Vec::new();
    // The affected rows, paired as (OLD, NEW) per event shape.
    let mut fired: Vec<(Option<Row>, Option<Row>)> = Vec::new();
    match plan.event {
        ast::TriggerEvent::Insert => {
            let mut new_rows: Vec<Row> = Vec::new();
            if let Some(source) = &plan.source {
                let op = crate::planner::plan_select((**source).clone());
                for row in execute_op(&op, engine, txn)? {
                    let mut full: Row = view_types.iter().map(|_| ast::Value::Null).collect();
                    for (value, &pos) in row.into_iter().zip(&plan.source_columns) {
                        let ty = view_types.get(pos).copied().unwrap_or(ColumnType::Text);
                        if let Some(slot) = full.get_mut(pos) {
                            *slot = super::eval::cast_value(value, ty)?;
                        }
                    }
                    new_rows.push(full);
                }
            } else {
                for row in &plan.rows {
                    let mut full = Vec::with_capacity(row.len());
                    for (expr, &ty) in row.iter().zip(&view_types) {
                        let value = eval::eval(expr, &empty)?;
                        full.push(super::eval::cast_value(value, ty)?);
                    }
                    new_rows.push(full);
                }
            }
            for new_row in new_rows {
                set.fire_row_instead(&plan.view, None, Some(&new_row), engine, txn)?;
                fired.push((None, Some(new_row)));
            }
        },
        ast::TriggerEvent::Update => {
            for old_row in instead_of_old_rows(plan, engine, txn)? {
                let mut new_row = old_row.clone();
                for (pos, expr) in &plan.assignments {
                    let ty = view_types.get(*pos).copied().unwrap_or(ColumnType::Text);
                    let value = super::eval::cast_value(eval::eval(expr, &old_row)?, ty)?;
                    if let Some(slot) = new_row.get_mut(*pos) {
                        *slot = value;
                    }
                }
                set.fire_row_instead(&plan.view, Some(&old_row), Some(&new_row), engine, txn)?;
                fired.push((Some(old_row), Some(new_row)));
            }
        },
        ast::TriggerEvent::Delete => {
            for old_row in instead_of_old_rows(plan, engine, txn)? {
                set.fire_row_instead(&plan.view, Some(&old_row), None, engine, txn)?;
                fired.push((Some(old_row), None));
            }
        },
    }
    let count = fired.len();
    if plan.returning.is_empty() {
        return Ok(match plan.event {
            ast::TriggerEvent::Insert => ExecutionResult::Inserted(count),
            ast::TriggerEvent::Update => ExecutionResult::Updated(count),
            ast::TriggerEvent::Delete => ExecutionResult::Deleted(count),
        });
    }
    // RETURNING projects NEW (INSERT/UPDATE) or OLD (DELETE), like the reference engine.
    let mut rows = Vec::with_capacity(count);
    for (old_row, new_row) in &fired {
        let subject = new_row.as_ref().or(old_row.as_ref()).unwrap_or(&empty);
        rows.push(project_row(&plan.returning, subject)?);
    }
    Ok(ExecutionResult::Rows {
        columns: plan.returning.iter().map(|p| p.name.clone()).collect(),
        rows,
        command: match plan.event {
            ast::TriggerEvent::Insert => RowsCommand::Insert,
            ast::TriggerEvent::Update => RowsCommand::Update,
            ast::TriggerEvent::Delete => RowsCommand::Delete,
        },
    })
}

/// The `OLD` view rows an instead-of UPDATE/DELETE affects: the view body's output, narrowed by
/// the statement's `WHERE` (resolved over the view's output columns).
fn instead_of_old_rows(
    plan: &crate::planner::InsteadOfDmlPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Row>, Error> {
    let Some(body) = &plan.view_body else {
        return Ok(Vec::new());
    };
    let op = crate::planner::plan_select((**body).clone());
    let rows = execute_op(&op, engine, txn)?;
    let Some(filter) = &plan.filter else {
        return Ok(rows);
    };
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        if matches!(eval::eval(filter, &row)?, ast::Value::Bool(true)) {
            kept.push(row);
        }
    }
    Ok(kept)
}

/// Perform row movement for a plain `UPDATE` on a partition: each moved row is deleted from the
/// source partition and inserted through the topmost partitioned ancestor's routing, landing in
/// the partition whose bound accepts its new key (uniqueness, RLS and index maintenance run in
/// the destination's ordinary insert path). Trigger firing follows the reference engine's row
/// movement: the caller already fired BEFORE UPDATE on the source; this fires the source's DELETE
/// row triggers (when the old image is available) and the destination's INSERT row triggers —
/// AFTER UPDATE never fires for a moved row. Returns the rows a BEFORE DELETE trigger kept from
/// moving: they stay in the source, unchanged. On a table other rows reference (`is_fk_parent`)
/// that is refused instead, since the referential actions already applied the new key.
fn move_rows_across_partitions(
    source: &TableSchema,
    moved: &[(Tid, Option<Row>, Row)],
    rls_check: Option<&crate::planner::TypedExpr>,
    is_fk_parent: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<HashSet<Tid>, Error> {
    // The topmost partitioned ancestor: routing starts there, so a multi-level tree re-routes
    // through every level's key.
    let mut root_key = crate::analyzer::qualified_display(&source.schema, &source.name);
    while let Some(parent) = super::partition::partition_parent(engine, txn, &root_key)? {
        root_key = parent;
    }
    let (root_schema, root_name) = crate::analyzer::split_qualified(&root_key);
    let root = engine
        .lookup_table_as_of_in(
            txn,
            root_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
            root_name,
        )?
        .ok_or_else(|| Error::TableNotFound {
            name: root_key.clone(),
        })?;
    let delete_triggers = super::trigger::load_table_triggers(
        &source.schema,
        &source.name,
        ast::TriggerEvent::Delete,
        engine,
        txn,
    )?;
    let all_columns: Vec<usize> = (0..source.columns.len()).collect();
    let mut unmoved = HashSet::new();
    for (tid, old, new_row) in moved {
        if delete_triggers.has_before_row()
            && let Some(old) = old
            && delete_triggers.fire_row_before(source, Some(old), None, engine, txn)?
                == BeforeRow::Skip
        {
            // The referencing rows already follow the moved row's new key.
            if is_fk_parent {
                return Err(Error::Coded {
                    message: format!(
                        "a BEFORE DELETE trigger on \"{}\" kept in place a row whose key the \
                         referencing rows already follow",
                        source.name
                    ),
                    sqlstate: "27000",
                });
            }
            unmoved.insert(*tid);
            continue;
        }
        engine.delete(txn, source.id, *tid)?;
        // The move is a delete and then an insert: the delete's AFTER row triggers run first.
        if delete_triggers.has_after_row()
            && let Some(old) = old
        {
            delete_triggers.fire_row_after(source, Some(old), None, engine, txn)?;
        }
        // Route the new image from the root; the accepting leaf runs the ordinary insert path.
        let leaf_key = route_row_to_leaf(&root, new_row, engine, txn)?;
        let (leaf_schema, leaf_name) = crate::analyzer::split_qualified(&leaf_key);
        let leaf = engine
            .lookup_table_as_of_in(
                txn,
                leaf_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
                leaf_name,
            )?
            .ok_or_else(|| Error::TableNotFound {
                name: leaf_key.clone(),
            })?;
        // The ordinary insert path enforces uniqueness/RLS/checks, maintains indexes, fires the
        // destination's INSERT triggers, and maintains its IVM views — exactly what the moved row
        // needs; the returned tid feeds the movement registry so a later branch of this same
        // statement does not re-match the row.
        let value_row: Vec<Option<ast::Value>> = new_row.iter().cloned().map(Some).collect();
        // The statement is the UPDATE: the destination's INSERT statement triggers do not fire.
        let (_, tids) = insert_rows_with_unique(
            &leaf,
            &all_columns,
            vec![value_row],
            rls_check,
            None,
            RowSource::Complete,
            false,
            engine,
            txn,
            None,
            false,
        )?;
        for new_tid in tids {
            super::move_skip::record(leaf.id, new_tid);
        }
    }
    Ok(unmoved)
}

/// The leaf partition (schema-qualified key) that accepts `row` when routed from partitioned
/// parent `root`, walking sub-partitioned levels downward. Errors like a routed INSERT when no
/// partition accepts the key.
fn route_row_to_leaf(
    root: &TableSchema,
    row: &Row,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<String, Error> {
    const MAX_DEPTH: usize = 64;
    let mut current = crate::analyzer::qualified_display(&root.schema, &root.name);
    for _ in 0..MAX_DEPTH {
        let Some(key_parts) = super::partition::parent_key_parts(engine, txn, &current)? else {
            return Ok(current);
        };
        let Some(slots) = super::partition::compile_key_for_row(&key_parts, root)? else {
            return Ok(current);
        };
        let key = super::partition::key_of_row(&slots, row)?;
        let key_tys = super::partition::slot_types(&slots);
        let partitions = super::partition::partitions_of(engine, txn, &current, &key_tys)?;
        let matched = partitions
            .iter()
            .find(|p| super::partition::accepts(&key, &p.bound, &key_tys))
            .or_else(|| {
                partitions
                    .iter()
                    .find(|p| super::partition::is_default(&p.bound))
            })
            .map(|p| p.table.clone());
        match matched {
            Some(next) => current = next,
            None => {
                return Err(Error::Coded {
                    message: format!(
                        "no partition of relation \"{current}\" found for the moved row"
                    ),
                    sqlstate: "23514",
                });
            },
        }
    }
    Err(Error::Internal(format!(
        "partition routing exceeded {MAX_DEPTH} levels under \"{current}\" (cyclic partition          metadata?)"
    )))
}

pub(super) fn run_delete(
    plan: &DeletePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // A `DELETE` on an inheritance/partition parent (without `ONLY`) also deletes from every
    // descendant: run the parent's own (`ONLY`) delete, then each descendant sub-plan, combining the
    // row counts (or `RETURNING` rows). The common non-parent case has an empty `propagate`.
    if plan.propagate.is_empty() {
        return run_delete_single(plan, engine, txn, None);
    }
    // As for UPDATE: the parent's statement-level triggers, once, around every descendant's rows.
    over_parent_statement(&plan.table, ast::TriggerEvent::Delete, engine, txn, || {
        let source = plan.using_plan.as_deref();
        let mut reads = ParentReads {
            source: join_source(source, plan.using.as_ref(), engine, txn)?,
            subqueries: Vec::new(),
        };
        let mut take = |table: &DeletePlan| reads.take(table.filter.as_ref(), engine, txn);
        let own = take(plan)?;
        let subs = plan
            .propagate
            .iter()
            .map(take)
            .collect::<Result<Vec<_>, _>>()?;
        let mut result = run_delete_single(plan, engine, txn, Some(reads.answered(&own)))?;
        for (sub, answers) in plan.propagate.iter().zip(&subs) {
            let deleted = run_delete_single(sub, engine, txn, Some(reads.answered(answers)))?;
            result = combine_write_results(result, deleted)?;
        }
        Ok(result)
    })
}

fn run_delete_single(
    plan: &DeletePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    reads: Option<TableReads<'_>>,
) -> Result<ExecutionResult, Error> {
    // Find the target rows through the backing index when the `WHERE` is a unique point lookup
    // (`DELETE FROM t WHERE pk = const`) — `O(log n)` instead of a full-table `scan_table`. Only for
    // a plain `DELETE` (a `USING` join needs the whole target relation); the per-row `WHERE` below is
    // re-applied unchanged, so the index path only narrows the candidate set to a correct superset.
    // Resolve any uncorrelated subquery in the WHERE to a literal once, before the target rows are
    // found, for example `DELETE FROM t WHERE id IN (SELECT id FROM stale)`, whose list of keys
    // can then find them through the key's index. A correlated subquery is left in place for
    // `per_row`, which runs it for each row.
    let mut filter = plan.filter.clone();
    resolve_uncorrelated(filter.as_mut(), reads, engine, txn)?;
    let mut rows = match plan
        .using
        .is_none()
        .then(|| try_point_get_rows(&plan.table, filter.as_ref(), engine, txn))
        .transpose()?
        .flatten()
    {
        Some(rows) => TargetRows::Found(rows.into_iter()),
        None => TargetRows::scan(&plan.table, engine, txn)?,
    };
    // `DELETE ... USING <src>`: the USING rows the WHERE joins against. A target row is
    // deleted if it matches the WHERE over `target ++ using` for *any* USING row.
    let using_rows = match reads {
        Some(reads) => reads.parent.source.clone(),
        None => join_source(plan.using_plan.as_deref(), plan.using.as_ref(), engine, txn)?,
    };
    let per_row = PerRow {
        enabled: reads.is_none(),
        engine,
        txn,
    };
    // Collect the matching rows first, so foreign keys pointing at this table can be enforced
    // (RESTRICT) or propagated (CASCADE) before any parent row is removed.
    let mut to_delete: Vec<(Tid, Row)> = Vec::new();
    if let Some(using_rows) = using_rows {
        // A target row is deleted when the WHERE over `target ++ using` matches any USING row.
        super::dml_join::join_each(
            rows,
            using_rows,
            filter.as_ref(),
            plan.table.columns.len(),
            &mut |tid, row, candidates| {
                while let Some(urow) = candidates.next_row()? {
                    let mut combined = row.clone();
                    combined.extend(urow.iter().cloned());
                    if per_row.matches(filter.as_ref(), &combined)? {
                        to_delete.push((tid, row));
                        return Ok(());
                    }
                }
                Ok(())
            },
        )?;
    } else {
        while let Some((tid, row)) = rows.try_next()? {
            if per_row.matches(filter.as_ref(), &row)? {
                to_delete.push((tid, row));
            }
        }
    }
    // BEFORE triggers: statement-level once, then row-level for each matched row, before the
    // FK delete actions and the writes.
    let triggers = super::trigger::load_table_triggers(
        &plan.table.schema,
        &plan.table.name,
        ast::TriggerEvent::Delete,
        engine,
        txn,
    )?
    .statement_triggers_if(reads.is_none());
    triggers.fire_stmt_before(&plan.table, engine, txn)?;
    triggers.fire_rows_before(
        &plan.table,
        &mut to_delete,
        |(_, row)| (Some(row), None),
        engine,
        txn,
    )?;
    let deleted_rows: Vec<Row> = to_delete.iter().map(|(_, row)| row.clone()).collect();

    // RETURNING projects each deleted row's *pre-delete* values.
    let mut returned: Vec<Row> = Vec::new();
    for (tid, row) in &to_delete {
        if !plan.returning.is_empty() {
            returned.push(project_row(&plan.returning, row)?);
        }
        // The row's secondary-index entries are left in place: the delete only stamps
        // `xmax` on the version, which the index scan's per-tid visibility filter already hides from
        // readers that should not see it. VACUUM removes the entries when it reclaims the version, so
        // a frozen snapshot can still reach the pre-delete row through the index until then.
        engine.delete(txn, plan.table.id, *tid)?;
    }
    // The foreign key actions run once the rows are gone, so a trigger a cascade fires on a
    // referencing row sees its parent already deleted.
    enforce_fk_on_parent_delete(&plan.table, &to_delete, engine, txn)?;
    // AFTER triggers: row-level for each deleted row, then statement-level once.
    if triggers.has_after_row() {
        for (_, row) in &to_delete {
            triggers.fire_row_after(&plan.table, Some(row), None, engine, txn)?;
        }
    }
    triggers.fire_stmt_after(&plan.table, engine, txn)?;
    // Incremental view maintenance: remove the projected rows from any IVM view over this
    // table.
    super::ivm::maintain_on_change(&plan.table, &[], &deleted_rows, engine, txn)?;
    let deleted = to_delete.len();
    if plan.returning.is_empty() {
        Ok(ExecutionResult::Deleted(deleted))
    } else {
        Ok(ExecutionResult::Rows {
            columns: plan.returning.iter().map(|p| p.name.clone()).collect(),
            rows: returned,
            command: RowsCommand::Delete,
        })
    }
}

/// Without CASCADE, a referencing key from any table outside the statement refuses the whole
/// statement outright (`0A000`), even when that referencing table holds no rows. Emptiness is a
/// point-in-time accident; the reference itself is what makes the truncate unsafe to order freely.
/// A self-reference is fine: the referencing table *is* being truncated.
fn refuse_outside_references(
    members: &[&TableSchema],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let member_ids: HashSet<nusadb_core::TableId> = members.iter().map(|t| t.id).collect();
    for table in members {
        for fk in engine.list_foreign_keys_as_of(txn, table.id)? {
            if fk.parent_table == table.id && !member_ids.contains(&fk.child_table) {
                // Error path only: worth a catalog walk to name the referencing table.
                let child = table_name_by_id(engine, txn, fk.child_table)?
                    .unwrap_or_else(|| "?".to_owned());
                return Err(Error::Coded {
                    message: format!(
                        "cannot truncate a table referenced in a foreign key constraint: table \
                         \"{child}\" references \"{}\" through foreign key \"{}\" (use \
                         TRUNCATE ... CASCADE)",
                        table.name, fk.name
                    ),
                    sqlstate: "0A000", // feature_not_supported
                });
            }
        }
    }
    Ok(())
}

/// `TRUNCATE [CASCADE]` — empty the target (and, with `CASCADE`, every table that references it,
/// directly or transitively, through a FOREIGN KEY).
///
/// Two paths. The **constant-time** one rebuilds each table through the rollback-aware DDL the
/// treaty already has — drop and recreate the table, then its constraints, keys and secondary
/// indexes — so the cost scales with the schema, not the row count, and an empty index over an
/// empty table is exactly right. It runs only when nothing outside the statement tracks the
/// rows: no incrementally-maintained view, no vector index. Either falls back to the
/// **row-by-row** path (an unfiltered MVCC delete feeding view maintenance). Neither path fires
/// DELETE triggers — `TRUNCATE` is not a `DELETE`. Both report the `TRUNCATE` tag, and both roll
/// back like any DDL/DML.
///
/// The closure is discovered by walking the FK-parent graph rooted at the target in post-order
/// (children before self); a cycle through other tables terminates via the visited set. Without
/// `CASCADE`, a referencing key from any table outside the statement refuses it outright — even
/// when that referencing table is empty — while a self-reference is fine (the referencing table
/// is the one being truncated).
///
/// Known limitation: the constant-time path makes `TRUNCATE` behave like DDL for concurrency,
/// because the catalog it rewrites is eager and unversioned (the same model as `DROP`/`ALTER`).
/// Concretely: an uncommitted truncate is visible to other sessions before commit; and under
/// SERIALIZABLE it stamps no row versions, so it raises no rw-antidependency against concurrent
/// readers the way the row-by-row path did.
pub(super) fn run_truncate(
    plan: &TruncateCascadePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let root = engine
        .lookup_table_as_of_in(txn, &plan.schema, &plan.table)?
        .ok_or_else(|| Error::TableNotFound {
            name: crate::analyzer::qualified_display(&plan.schema, &plan.table),
        })?;
    // `list_foreign_keys` reports table ids only; with CASCADE, walk the catalog up front so
    // each closure member's id can be resolved back to its schema. The root is seeded directly,
    // which is all the non-CASCADE form needs — no catalog walk on that (common) form, and an
    // engine without a catalog listing (`list_tables` defaults to empty) can still truncate the
    // table it just resolved.
    let mut by_id: HashMap<nusadb_core::TableId, TableSchema> = HashMap::new();
    by_id.insert(root.id, root.clone());
    // A partitioned table has no rows of its own, so `ONLY` would empty nothing: refused, as the
    // reference engine does, rather than reported as done.
    if plan.only
        && super::partition::has_any(engine, txn)?
        && super::partition::parent_key_parts(
            engine,
            txn,
            &crate::analyzer::qualified_display(&root.schema, &root.name),
        )?
        .is_some()
    {
        return Err(Error::Coded {
            message: format!(
                "cannot truncate only a partitioned table \"{}\"; leave out ONLY, or truncate its \
                 partitions directly",
                root.name
            ),
            sqlstate: "42809", // wrong_object_type
        });
    }
    // The rows of a partitioned or inheritance parent include its descendants' rows, so they are
    // emptied too, as part of the statement on the parent (whose privilege was checked), unless
    // `ONLY` names the parent's own rows.
    let mut roots = vec![root.id];
    if !plan.only && super::inheritance::has_any(engine, txn)? {
        let below = super::inheritance::descendants(
            engine,
            txn,
            &crate::analyzer::qualified_display(&root.schema, &root.name),
        )?;
        let own = super::session_ctx::current_temp_schema();
        for key in super::temp_schemas::visible_descendants(engine, below, own.as_deref()) {
            let (schema, name) = crate::analyzer::split_qualified(&key);
            let table = engine
                .lookup_table_as_of_in(txn, schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA), name)?
                .ok_or_else(|| Error::TableNotFound { name: key.clone() })?;
            roots.push(table.id);
            by_id.insert(table.id, table);
        }
    }
    let order = if plan.cascade {
        for (schema, name) in engine.list_tables_qualified_as_of(txn)? {
            if let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name)? {
                by_id.insert(table.id, table);
            }
        }
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        for id in &roots {
            collect_cascade_closure(*id, engine, txn, &mut visited, &mut order)?;
        }
        order
    } else {
        roots
    };
    // A closure member that cannot be resolved is an error, never a skip: silently truncating
    // only part of the closure would report success for work that was not done.
    let members: Vec<&TableSchema> = order
        .iter()
        .map(|id| {
            by_id.get(id).ok_or_else(|| {
                Error::Internal(format!(
                    "TRUNCATE cascade closure member {id:?} has no resolvable schema"
                ))
            })
        })
        .collect::<Result<_, _>>()?;
    refuse_outside_references(&members, engine, txn)?;
    if truncate_fast_path_applies(&members, engine, txn)? {
        truncate_rebuild(&members, engine, txn)?;
    } else {
        // Row-by-row fallback, kept for anything that tracks rows by tid (an incrementally
        // maintained view, a vector index): stamp each row deleted and hand the removed set to
        // view maintenance. Deliberately NOT `run_delete`: `TRUNCATE` fires no DELETE triggers
        // (per the reference semantics) on either path, and the per-row FK enforcement is
        // unnecessary here — a referencing table outside the statement already refused the
        // whole statement above, and every one inside it is being emptied too.
        for table in &members {
            let mut removed: Vec<Row> = Vec::new();
            for (tid, row) in scan_table(table, engine, txn)? {
                engine.delete(txn, table.id, tid)?;
                removed.push(row);
            }
            super::ivm::maintain_on_change(table, &[], &removed, engine, txn)?;
        }
    }
    if plan.restart_identity {
        for table in &members {
            restart_serial_sequences(table, engine, txn)?;
        }
    }
    Ok(ExecutionResult::Truncated)
}

/// Resolve a table id back to its (bare) name through the qualified catalog listing, for error
/// messages. `Ok(None)` when no visible table carries the id.
fn table_name_by_id(
    engine: &dyn StorageEngine,
    txn: TxnId,
    id: nusadb_core::TableId,
) -> Result<Option<String>, Error> {
    for (schema, name) in engine.list_tables_qualified_as_of(txn)? {
        if let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name)?
            && table.id == id
        {
            return Ok(Some(table.name));
        }
    }
    Ok(None)
}

/// Whether the constant-time rebuild may run: nothing tracks these rows by tid.
///
/// An incrementally-maintained view needs the removed set to subtract; a vector index holds a
/// graph over the old rows that a rebuild would silently orphan. Either keeps the row-by-row
/// path. DELETE triggers deliberately do NOT gate it: `TRUNCATE` is not a `DELETE` and fires no
/// DELETE triggers, so there is nothing for the fast path to skip. A referencing key from
/// outside the statement never reaches here — `run_truncate` already refused that shape.
fn truncate_fast_path_applies(
    members: &[&TableSchema],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    for table in members {
        if super::ivm::has_views_for_base(engine, txn, table)? {
            return Ok(false);
        }
    }
    let vector_indexed: HashSet<(String, String)> = super::list_vector_indexes(engine, txn)?
        .into_iter()
        .map(|v| (v.schema, v.table))
        .collect();
    if members
        .iter()
        .any(|t| vector_indexed.contains(&(t.schema.clone(), t.name.clone())))
    {
        return Ok(false);
    }
    Ok(true)
}

/// Empty every member by rebuilding it: drop and recreate the table, then its constraints, keys
/// and secondary indexes, all through the same rollback-aware DDL any other statement uses — a
/// ROLLBACK restores the originals, rows included. Runs in passes across the whole member set
/// because members may reference each other: every foreign key goes first (a key cannot be
/// dropped while one inside the set still depends on it), then the rest and the tables, then
/// everything is declared again over the new — empty — tables.
fn truncate_rebuild(
    members: &[&TableSchema],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    // Pass 0: read every definition before touching anything.
    let saved = truncate_snapshot(members, engine, txn)?;
    // Drop every foreign key first, then the rest, then the tables.
    let mut old_index_ids: HashMap<String, nusadb_core::IndexId> = HashMap::new();
    for (table, s) in members.iter().zip(&saved) {
        for fk in &s.fks {
            engine.drop_constraint(txn, table.id, &fk.name)?;
        }
    }
    for (table, s) in members.iter().zip(&saved) {
        for c in s.uniques.iter().chain(&s.checks) {
            engine.drop_constraint(txn, table.id, &c.name)?;
        }
        for def in &s.indexes {
            if let Some(id) = engine.lookup_table_index(def.table, &def.name)? {
                engine.drop_index(txn, id)?;
                old_index_ids.insert(def.name.clone(), id);
            }
        }
        engine.drop_table(txn, table.id)?;
    }
    // Recreate every table, remembering old id -> new id for the keys (a member's foreign key
    // may point at another member, whose id also changed).
    let mut new_ids: HashMap<nusadb_core::TableId, nusadb_core::TableId> = HashMap::new();
    let mut created = Vec::with_capacity(saved.len());
    for s in &saved {
        let new_id = engine.create_table(txn, &s.def)?;
        new_ids.insert(s.old_id, new_id);
        created.push(new_id);
        // Whoever follows the table (an `ON COMMIT DELETE ROWS` registration) follows it here.
        super::tracked_tables::renumbered(engine, s.old_id, new_id);
        // The constraints keep their timing.
        super::deferred::retarget_table(engine, txn, s.old_id, new_id)?;
    }
    // Declare everything again over the empty tables. An empty unique index over an empty table
    // is correct by construction — the hazard a rebuild has on a populated table is absent here.
    for (s, &id) in saved.iter().zip(&created) {
        for c in &s.uniques {
            engine.add_unique_constraint(
                txn,
                id,
                &c.name,
                &c.columns,
                c.kind == nusadb_core::engine::ConstraintKind::PrimaryKey,
                c.nulls_not_distinct,
            )?;
        }
        for c in &s.checks {
            // Non-None guaranteed by `truncate_snapshot`, which refuses a CHECK without bytes.
            let expr = c.expr.as_deref().ok_or_else(|| {
                Error::Internal(format!("TRUNCATE CHECK \"{}\" lost its predicate", c.name))
            })?;
            engine.add_check_constraint(txn, id, &c.name, expr)?;
        }
    }
    for (s, &id) in saved.iter().zip(&created) {
        for fk in &s.fks {
            let mut fk = fk.clone();
            fk.child_table = id;
            // A parent inside the statement moved to its new id; one outside kept its own.
            if let Some(&parent) = new_ids.get(&fk.parent_table) {
                fk.parent_table = parent;
            }
            engine.add_foreign_key(txn, &fk)?;
        }
        for def in &s.indexes {
            let mut def = def.clone();
            def.table = id;
            let new = engine.create_index(txn, &def)?;
            // The index keeps its key order and method.
            if let Some(&old) = old_index_ids.get(&def.name) {
                super::index_defs::carry(engine, txn, &def.name, old, new)?;
            }
        }
    }
    Ok(())
}

/// One member's full definition, read before the rebuild touches anything: the table shape plus
/// everything `truncate_rebuild` must declare again over the recreated table.
struct TruncateSaved {
    def: TableDef,
    old_id: nusadb_core::TableId,
    uniques: Vec<nusadb_core::engine::Constraint>,
    checks: Vec<nusadb_core::engine::Constraint>,
    fks: Vec<nusadb_core::engine::ForeignKeyDef>,
    indexes: Vec<nusadb_core::engine::IndexDef>,
}

/// Read every member's definition — constraints split by kind, child-side foreign keys, true
/// secondary indexes — without modifying anything.
fn truncate_snapshot(
    members: &[&TableSchema],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<TruncateSaved>, Error> {
    let mut saved = Vec::with_capacity(members.len());
    for table in members {
        // Each key and foreign key is declared again over a new index under its name.
        super::char_canon::require_free_names(engine, txn, table, &|_| true)?;
        let constraints = engine.list_constraints_as_of(txn, table.id)?;
        let fks: Vec<_> = engine
            .list_foreign_keys_as_of(txn, table.id)?
            .into_iter()
            .filter(|fk| fk.child_table == table.id)
            .collect();
        let fk_names: HashSet<&str> = fks.iter().map(|f| f.name.as_str()).collect();
        // Keep only true secondary indexes: a constraint-backing index carries its constraint's
        // name and is recreated by that constraint's re-declaration; the FK child-side index
        // carries the key's name and is recreated by the key's. Only a constraint that actually
        // BACKS an index (`index.is_some()` — PK/UNIQUE, never CHECK) may shadow one by name: a
        // CHECK shares the table's constraint namespace but not the index namespace, so a
        // secondary index that happens to bear a CHECK's name is still a real index to keep.
        let backing_names: HashSet<&str> = constraints
            .iter()
            .filter(|c| c.index.is_some())
            .map(|c| c.name.as_str())
            .collect();
        let indexes: Vec<_> = engine
            .list_indexes(table.id)?
            .into_iter()
            .filter(|def| {
                !backing_names.contains(def.name.as_str()) && !fk_names.contains(def.name.as_str())
            })
            .collect();
        let mut uniques = Vec::new();
        let mut checks = Vec::new();
        for c in constraints {
            if fk_names.contains(c.name.as_str()) {
                continue; // Re-declared from `fks`, which carries the full key definition.
            }
            match c.kind {
                nusadb_core::engine::ConstraintKind::PrimaryKey
                | nusadb_core::engine::ConstraintKind::Unique => uniques.push(c),
                nusadb_core::engine::ConstraintKind::Check => {
                    // A CHECK without its predicate bytes cannot be re-declared faithfully;
                    // refusing beats silently rebuilding the table with a broken constraint.
                    if c.expr.is_none() {
                        return Err(Error::Internal(format!(
                            "TRUNCATE found CHECK \"{}\" on \"{}\" with no stored predicate",
                            c.name, table.name
                        )));
                    }
                    checks.push(c);
                },
                nusadb_core::engine::ConstraintKind::ForeignKey => {
                    return Err(Error::Internal(format!(
                        "TRUNCATE found foreign key \"{}\" on \"{}\" missing from list_foreign_keys",
                        c.name, table.name
                    )));
                },
            }
        }
        saved.push(TruncateSaved {
            def: TableDef {
                schema: table.schema.clone(),
                name: table.name.clone(),
                columns: table.columns.clone(),
            },
            old_id: table.id,
            uniques,
            checks,
            fks,
            indexes,
        });
    }
    Ok(saved)
}

/// `TRUNCATE ... RESTART IDENTITY`: reset the backing sequence of each SERIAL/IDENTITY column so
/// the next insert restarts at the start value (sequences are created with start 1, increment 1,
/// so current-value 0 makes the next `nextval` return 1, matching the reference engine).
fn restart_serial_sequences(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let key = super::coldefault::catalog_key(&table.schema, &table.name);
    for (column, sql) in super::coldefault::load_defaults(&key, engine, txn)? {
        if let Some(seq) = super::coldefault::serial_sequence(&sql) {
            let id = engine.lookup_sequence(seq)?.ok_or_else(|| {
                Error::Internal(format!(
                    "serial column \"{column}\" has no backing sequence"
                ))
            })?;
            // Restarting is a change to the sequence, which the TRUNCATE privilege does not cover.
            // A sequence with no recorded owner is left to the table's privilege, as it was.
            let kind = ast::ObjectKind::Sequence;
            if crate::rbac::recorded_owner(engine, txn, kind, seq)?.is_some() {
                super::ownership::require(engine, txn, kind, seq, "restart")?;
            }
            engine.sequence_set(id, 0)?;
        }
    }
    Ok(())
}

/// Post-order walk of the FK-parent graph rooted at `table`: for every other table with a
/// FOREIGN KEY whose parent is `table`, recurse into it first, then append `table` — so `order`
/// ends with every table's referencing children ahead of it. `visited` guards against both
/// re-visiting a table reachable through two paths and an infinite loop on a cycle.
fn collect_cascade_closure(
    table: nusadb_core::TableId,
    engine: &dyn StorageEngine,
    txn: TxnId,
    visited: &mut HashSet<nusadb_core::TableId>,
    order: &mut Vec<nusadb_core::TableId>,
) -> Result<(), Error> {
    crate::stack::grow_if_short(move || {
        collect_cascade_closure_step(table, engine, txn, visited, order)
    })
}

/// [`collect_cascade_closure`], with the stack to go on with.
fn collect_cascade_closure_step(
    table: nusadb_core::TableId,
    engine: &dyn StorageEngine,
    txn: TxnId,
    visited: &mut HashSet<nusadb_core::TableId>,
    order: &mut Vec<nusadb_core::TableId>,
) -> Result<(), Error> {
    if !visited.insert(table) {
        return Ok(());
    }
    for fk in engine.list_foreign_keys_as_of(txn, table)? {
        if fk.parent_table == table && fk.child_table != table {
            collect_cascade_closure(fk.child_table, engine, txn, visited, order)?;
        }
    }
    order.push(table);
    Ok(())
}

// === MERGE ========================================================

/// Run `MERGE INTO target USING source ON ... WHEN [NOT] MATCHED ...`. Each source row is
/// classified against the target by the `ON` condition: a matched row drives the first satisfied
/// `WHEN MATCHED` clause (UPDATE/DELETE), an unmatched row the first `WHEN NOT MATCHED` (INSERT). A
/// target row may be affected at most once (a second hit is a cardinality error).
///
/// A `WHEN NOT MATCHED BY SOURCE` clause then runs the mirror pass, over target rows no source row
/// matched (UPDATE/DELETE). Every clause is classified against the pre-merge state — the op sets are
/// built first and applied after — so one MERGE's own writes never feed its later decisions.
///
/// The op sets are applied DELETE → UPDATE → INSERT, each with the same constraint/trigger/index/IVM
/// enforcement a plain `DELETE`/`UPDATE`/`INSERT` performs (inserts run through [`insert_rows`]).
#[allow(
    clippy::too_many_lines,
    reason = "one cohesive MERGE pass: classify every source row, then apply the three op sets"
)]
pub(super) fn run_merge(
    plan: &crate::planner::MergePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    use crate::planner::MergeWhen;
    // A partitioned table holds no rows of its own: a MERGE into it would match nothing and write
    // its inserts into the parent itself, outside every partition (and every partition's keys).
    // Refused until MERGE routes through partitions; a partition can be its target.
    let has_partitions = super::partition::has_any(engine, txn)?;
    let table_key = crate::analyzer::qualified_display(&plan.table.schema, &plan.table.name);
    if has_partitions && super::partition::parent_key_parts(engine, txn, &table_key)?.is_some() {
        return Err(Error::Coded {
            message: format!(
                "MERGE into the partitioned table \"{}\" is not supported; merge into its \
                 partitions",
                plan.table.name
            ),
            sqlstate: "0A000",
        });
    }
    let target_is_partition =
        has_partitions && super::partition::partition_parent(engine, txn, &table_key)?.is_some();
    // The source: a derived `USING (VALUES ...)` / `USING (SELECT ...)` runs its inlined plan, a
    // named source is scanned; held in memory while it fits the work budget, else spilled.
    let source = join_source(plan.source_plan.as_deref(), Some(&plan.source), engine, txn)?
        .ok_or_else(|| Error::Internal("a MERGE without a source".to_owned()))?;
    let null_target = vec![ast::Value::Null; plan.table.columns.len()];
    let null_source = vec![ast::Value::Null; plan.source.columns.len()];

    // Both callbacks below stage into these.
    let ops = std::cell::RefCell::new(MergeOps {
        updates: Vec::new(),
        deletes: Vec::new(),
    });
    let count = std::cell::Cell::new(0usize);
    // NOT-MATCHED inserts grouped by their target-column list so each group is one `insert_rows` batch.
    let mut insert_groups: HashMap<Vec<usize>, Vec<Row>> = HashMap::new();
    let mut affected: HashSet<Tid> = HashSet::new();
    // Whether a `NOT MATCHED BY SOURCE` clause is present. Everything that pass needs is gated on
    // this, so a MERGE without one keeps exactly the cost it had.
    let has_by_source = plan
        .whens
        .iter()
        .any(|w| matches!(w, MergeWhen::NotMatchedBySource { .. }));
    // Generated columns: a matched UPDATE recomputes them; `fills` is a no-op when none exist.
    let fills = super::coldefault::column_fills(&plan.table, engine, txn)?;
    let coercions = column_coercions(&plan.table, engine, txn)?;

    // A source row with the first target row its ON condition matched: the first matching WHEN
    // MATCHED clause acts on that target row; with no match, the first matching WHEN NOT MATCHED
    // clause inserts.
    let mut each_source = |srow: Row, hit: Option<(Tid, Row)>| -> Result<(), Error> {
        if let Some((tid, trow)) = hit {
            let mut combined = trow.clone();
            combined.extend(srow);
            for when in &plan.whens {
                let MergeWhen::Matched { pred, action } = when else {
                    continue;
                };
                if !predicate_matches(pred.as_ref(), &combined)? {
                    continue;
                }
                if !affected.insert(tid) {
                    return Err(nusadb_core::Error::ConstraintViolation(format!(
                        "MERGE on \"{}\" cannot affect one target row more than once",
                        plan.table.name
                    ))
                    .into());
                }
                stage_merge_matched_action(
                    action,
                    &plan.table,
                    &fills,
                    &coercions,
                    tid,
                    &trow,
                    &combined,
                    &mut ops.borrow_mut(),
                    engine,
                )?;
                count.set(count.get() + 1);
                break;
            }
        } else {
            let mut combined = null_target.clone();
            combined.extend(srow);
            for when in &plan.whens {
                let MergeWhen::NotMatched {
                    pred,
                    columns,
                    values,
                } = when
                else {
                    continue;
                };
                if !predicate_matches(pred.as_ref(), &combined)? {
                    continue;
                }
                let value_row: Row = values
                    .iter()
                    .map(|v| eval::eval(v, &combined))
                    .collect::<Result<_, _>>()?;
                insert_groups
                    .entry(columns.clone())
                    .or_default()
                    .push(value_row);
                count.set(count.get() + 1);
                break;
            }
        }
        Ok(())
    };
    // `WHEN NOT MATCHED BY SOURCE` fires for a target row that NO source row matched. No source row
    // is there to read, so the source half of the evaluation row is NULL (the mirror of the NULL
    // target half a `WHEN NOT MATCHED` insert evaluates against).
    let mut unmatched = |tid: Tid, trow: Row| -> Result<(), Error> {
        let mut combined = trow.clone();
        combined.extend(null_source.iter().cloned());
        for when in &plan.whens {
            let MergeWhen::NotMatchedBySource { pred, action } = when else {
                continue;
            };
            if !predicate_matches(pred.as_ref(), &combined)? {
                continue;
            }
            // No cardinality check here: every entry of `affected` comes from a matched clause,
            // which requires a hit, and this row had none, so it cannot already be affected.
            // The `break` below keeps a second BY SOURCE clause from firing on the same row.
            stage_merge_matched_action(
                action,
                &plan.table,
                &fills,
                &coercions,
                tid,
                &trow,
                &combined,
                &mut ops.borrow_mut(),
                engine,
            )?;
            count.set(count.get() + 1);
            break;
        }
        Ok(())
    };
    super::dml_join::merge_each(
        TargetRows::scan(&plan.table, engine, txn)?,
        source,
        &mut super::dml_join::Merge {
            on: &plan.on,
            left_width: plan.table.columns.len(),
            by_source: has_by_source,
            each_source: &mut each_source,
            unmatched: &mut unmatched,
        },
    )?;
    let mut ops = ops.into_inner();
    let mut count = count.get();
    // UNIQUE / PRIMARY KEY need the whole post-merge table checked only when an UPDATE can change
    // one of their columns (a generated column counts, since any assignment recomputes it).
    let mut set_cols: HashSet<usize> = plan
        .whens
        .iter()
        .filter_map(|when| match when {
            MergeWhen::Matched {
                action: crate::planner::MergeMatchedAction::Update { assignments },
                ..
            }
            | MergeWhen::NotMatchedBySource {
                action: crate::planner::MergeMatchedAction::Update { assignments },
                ..
            } => Some(assignments),
            _ => None,
        })
        .flatten()
        .map(|a| a.column)
        .collect();
    if !set_cols.is_empty() {
        set_cols.extend(super::coldefault::generated_column_ordinals(
            &plan.table,
            engine,
            txn,
        )?);
    }
    let needs_unique = table_has_unique_constraint(&plan.table, engine)?
        && update_touches_unique_columns(&plan.table, &set_cols, engine, txn)?;

    // Apply DELETE, then UPDATE, then INSERT — so the inserts' constraint checks see the updated
    // state (a not-matched insert never collides with a row a matched clause just changed/removed).
    // A row a BEFORE trigger skipped is not merged, so it leaves the count.
    count -= commit_merge_deletes(&plan.table, &mut ops.deletes, engine, txn)?;
    count -= commit_merge_updates(
        &plan.table,
        &mut ops.updates,
        &ops.deletes,
        needs_unique,
        engine,
        txn,
    )?;
    for (columns, value_rows) in insert_groups {
        // A `MERGE ... WHEN NOT MATCHED THEN INSERT` row carries concrete evaluated values, never a
        // `DEFAULT` cell — wrap each as `Some` for `insert_rows`.
        let value_rows: Vec<Vec<Option<ast::Value>>> = value_rows
            .into_iter()
            .map(|r| r.into_iter().map(Some).collect())
            .collect();
        let offered = value_rows.len();
        // A partition target takes only rows inside its bound, built under its rules exactly as
        // an INSERT into it builds them.
        let inserted = if target_is_partition {
            let as_insert = InsertPlan {
                table: plan.table.clone(),
                columns,
                source: InsertSource::Values(Vec::new()),
                returning: Vec::new(),
                rls_check: None,
                view_check: None,
                overriding: None,
                on_conflict: None,
            };
            insert_into_partition_tree(&as_insert, None, value_rows, engine, txn, true, None)?
        } else {
            insert_rows(
                &plan.table,
                &columns,
                value_rows,
                None,
                None,
                RowSource::Statement(None),
                false,
                engine,
                txn,
                true,
            )?
        };
        count -= offered - inserted.len();
    }
    Ok(ExecutionResult::Merged(count))
}

/// The row operations a `MERGE` stages against its target before applying any of them, so no write
/// of the statement can feed a later decision of the same statement.
struct MergeOps {
    /// Matched / not-matched-by-source `UPDATE`s as `(tid, old row, new row)`.
    updates: Vec<(Tid, Row, Row)>,
    /// Matched / not-matched-by-source `DELETE`s as `(tid, old row)`.
    deletes: Vec<(Tid, Row)>,
}

/// Stage one target-row action (`UPDATE SET ... ` / `DELETE`) into `ops`.
///
/// Shared by `WHEN MATCHED` and `WHEN NOT MATCHED BY SOURCE`, which apply the same two actions to an
/// existing target row and differ only in how the row was selected and what the source half of
/// `combined` holds (the matched source row, or all `NULL`).
#[allow(
    clippy::too_many_arguments,
    reason = "the shared merge-action context plus the per-column enum resolution table"
)]
fn stage_merge_matched_action(
    action: &crate::planner::MergeMatchedAction,
    table: &TableSchema,
    fills: &[Option<super::coldefault::ColumnFill>],
    coercions: &[ColumnCoercion],
    tid: Tid,
    trow: &Row,
    combined: &Row,
    ops: &mut MergeOps,
    engine: &dyn StorageEngine,
) -> Result<(), Error> {
    match action {
        crate::planner::MergeMatchedAction::Update { assignments } => {
            reject_explicit_generated(
                table,
                fills,
                &assignments
                    .iter()
                    .filter(|a| !a.default)
                    .map(|a| a.column)
                    .collect(),
            )?;
            let mut assigned = apply_assignments_ctx(assignments, table, trow.clone(), combined)?;
            apply_default_assignments(&mut assigned, assignments, fills, engine)?;
            let new = finalize_updated_row(assigned, fills, table, coercions)?;
            ops.updates.push((tid, trow.clone(), new));
        },
        crate::planner::MergeMatchedAction::Delete => ops.deletes.push((tid, trow.clone())),
    }
    Ok(())
}

/// Commit a `MERGE`'s matched-DELETE set with the same enforcement a plain `DELETE` performs:
/// triggers, parent-side foreign-key actions, and IVM. Returns how many rows a `BEFORE` trigger
/// skipped (removed from `deletes`).
fn commit_merge_deletes(
    table: &TableSchema,
    deletes: &mut Vec<(Tid, Row)>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<usize, Error> {
    if deletes.is_empty() {
        return Ok(0);
    }
    let triggers = super::trigger::load_table_triggers(
        &table.schema,
        &table.name,
        ast::TriggerEvent::Delete,
        engine,
        txn,
    )?;
    triggers.fire_stmt_before(table, engine, txn)?;
    let staged = deletes.len();
    triggers.fire_rows_before(table, deletes, |(_, row)| (Some(row), None), engine, txn)?;
    let deleted_rows: Vec<Row> = deletes.iter().map(|(_, r)| r.clone()).collect();
    for (tid, _) in deletes.iter() {
        engine.delete(txn, table.id, *tid)?;
    }
    // After the deletes, as for a plain DELETE.
    enforce_fk_on_parent_delete(table, deletes, engine, txn)?;
    if triggers.has_after_row() {
        for (_, row) in deletes.iter() {
            triggers.fire_row_after(table, Some(row), None, engine, txn)?;
        }
    }
    triggers.fire_stmt_after(table, engine, txn)?;
    super::ivm::maintain_on_change(table, &[], &deleted_rows, engine, txn)?;
    Ok(staged - deletes.len())
}

/// Commit a `MERGE`'s matched-UPDATE set with the same enforcement a plain `UPDATE` performs:
/// triggers, UNIQUE (over the resulting target state, with the deletes removed), CHECK, foreign keys
/// (child + parent-update), secondary indexes, and IVM. The `deletes` and `needs_unique` are used
/// only for the uniqueness check, which runs when an update can change a unique column. Returns how
/// many rows a `BEFORE` trigger skipped (removed from `updates`).
fn commit_merge_updates(
    table: &TableSchema,
    updates: &mut Vec<(Tid, Row, Row)>,
    deletes: &[(Tid, Row)],
    needs_unique: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<usize, Error> {
    if updates.is_empty() {
        return Ok(0);
    }
    let schema = column_types(table);
    let index_targets = secondary_index_targets(table, engine, txn)?;
    let triggers = super::trigger::load_table_triggers(
        &table.schema,
        &table.name,
        ast::TriggerEvent::Update,
        engine,
        txn,
    )?;
    triggers.fire_stmt_before(table, engine, txn)?;
    let staged = updates.len();
    triggers.fire_rows_before(
        table,
        updates,
        |(_, old, new)| (Some(old), Some(new)),
        engine,
        txn,
    )?;
    let new_rows: Vec<Row> = updates.iter().map(|(_, _, n)| n.clone()).collect();
    enforce_not_null(table, &new_rows)?;
    // UNIQUE over the post-merge target state: deletes removed, updates applied (fresh inserts are
    // checked separately by `insert_rows` against the already-updated table).
    if needs_unique {
        // Serialize concurrent writers of the same key before the snapshot scan:
        // two MERGE statements that update different rows to the *same* new key each scan a
        // snapshot blind to the other and would both commit a duplicate. The no-wait key lock over
        // the rows actually written makes the second writer abort, exactly as the INSERT path does.
        // A row that keeps its keys takes no lock, as in UPDATE.
        let old_rows: Vec<Row> = updates.iter().map(|(_, o, _)| o.clone()).collect();
        let changing = rows_changing_a_unique_key(table, &old_rows, &new_rows, engine, txn)?;
        lock_unique_keys(table, &changing, engine, txn)?;
        let deleted_tids: HashSet<Tid> = deletes.iter().map(|(t, _)| *t).collect();
        let updated: HashMap<Tid, &Row> = updates.iter().map(|(t, _, n)| (*t, n)).collect();
        // The deletes are already applied, so a fresh scan no longer sees those rows; the updates
        // are not yet, so their new images replace the scanned ones.
        let mut result_rows: Vec<Row> = Vec::new();
        for (tid, row) in &scan_table(table, engine, txn)? {
            if deleted_tids.contains(tid) {
                continue;
            }
            result_rows.push(
                updated
                    .get(tid)
                    .map_or_else(|| row.clone(), |new| (*new).clone()),
            );
        }
        enforce_unique_over_rows(table, &result_rows, &new_rows, engine, txn)?;
        // Also reject a new key that collides with a row another txn committed after a frozen
        // RR/SER snapshot — the snapshot-based check above cannot see it. The rewritten set is the
        // matched UPDATE *and* DELETE tids (their old keys no longer occupy the space).
        let mut rewritten = deleted_tids;
        rewritten.extend(updates.iter().map(|(tid, _, _)| *tid));
        let old_images: Vec<Row> = updates
            .iter()
            .map(|(_, old, _)| old.clone())
            .chain(deletes.iter().map(|(_, old)| old.clone()))
            .collect();
        enforce_new_keys_vs_committed(table, &rewritten, &old_images, &new_rows, engine, txn)?;
    }
    enforce_fk_on_child_write(table, &new_rows, &new_rows, engine, txn)?;
    enforce_check_on_write(table, &new_rows, engine, txn)?;
    {
        let rewritten: HashSet<Tid> = updates
            .iter()
            .map(|(tid, _, _)| *tid)
            .chain(deletes.iter().map(|(tid, _)| *tid))
            .collect();
        let olds: Vec<Row> = updates
            .iter()
            .map(|(_, old, _)| old.clone())
            .chain(deletes.iter().map(|(_, old)| old.clone()))
            .collect();
        super::exclusion::enforce_on_write(table, &new_rows, &rewritten, &olds, engine, txn)?;
    }
    if table_is_fk_parent(table, engine, txn)? {
        enforce_fk_on_parent_update(table, updates, engine, txn)?;
    }
    for (tid, old, new) in updates.iter() {
        let bytes = row::encode(new, &schema)?;
        let new_tid = engine.update(txn, table.id, *tid, &bytes)?;
        if !index_targets.is_empty() {
            remove_departed_index_entries(&index_targets, old, *tid, new, engine, txn)?;
            insert_into_indexes(&index_targets, new, new_tid, engine, txn)?;
        }
    }
    if triggers.has_after_row() {
        for (_, old, new) in updates.iter() {
            triggers.fire_row_after(table, Some(old), Some(new), engine, txn)?;
        }
    }
    triggers.fire_stmt_after(table, engine, txn)?;
    if super::ivm::has_views_for_base(engine, txn, table)? {
        let olds: Vec<Row> = updates.iter().map(|(_, o, _)| o.clone()).collect();
        super::ivm::maintain_on_change(table, &new_rows, &olds, engine, txn)?;
    }
    Ok(staged - updates.len())
}

/// Evaluate a `RETURNING` projection list against one affected row. The projections'
/// column ordinals index the table's columns, and `row` is in that order.
pub(super) fn project_row(
    returning: &[crate::planner::Projection],
    row: &Row,
) -> Result<Row, Error> {
    returning.iter().map(|p| eval::eval(&p.expr, row)).collect()
}

/// Apply `assignments` to `row`. Every value is computed from the row as it was before the update
/// and only then written, so the assignments are simultaneous: `SET a = b, b = a` swaps the two
/// columns, and `SET a = a + 1, b = a` gives `b` the old `a`.
pub(super) fn apply_assignments(
    assignments: &[Assignment],
    table: &TableSchema,
    mut row: Row,
) -> Result<Row, Error> {
    // One assignment reads the row before it writes it, so it needs no staging.
    if let [assignment] = assignments {
        let value = eval::eval(&assignment.value, &row)?;
        column_at(table, assignment.column)?;
        set_at(&mut row, assignment.column, value)?;
        return Ok(row);
    }
    let values = assignments
        .iter()
        .map(|assignment| eval::eval(&assignment.value, &row))
        .collect::<Result<Vec<_>, _>>()?;
    for (assignment, value) in assignments.iter().zip(values) {
        column_at(table, assignment.column)?;
        set_at(&mut row, assignment.column, value)?;
    }
    Ok(row)
}

/// Like [`apply_assignments`], but each value is evaluated against a separate context row `ctx` — the
/// concatenated `target ++ from` row of `UPDATE ... FROM` — while the result is written into
/// `row` (the target row). Every RHS sees the same pre-update context, so the assignments are
/// simultaneous.
fn apply_assignments_ctx(
    assignments: &[Assignment],
    table: &TableSchema,
    mut row: Row,
    ctx: &Row,
) -> Result<Row, Error> {
    for assignment in assignments {
        let value = eval::eval(&assignment.value, ctx)?;
        column_at(table, assignment.column)?;
        set_at(&mut row, assignment.column, value)?;
    }
    Ok(row)
}

/// Assign each `SET column = DEFAULT` of `assignments` in `row` from `defaults` (column fills
/// indexed by `row`'s column ordinals): the default expression's value, the sequence's next value
/// (taken once per row), or NULL for a column with no default. A generated column is left to
/// [`finalize_updated_row`], which computes it from the updated row.
fn apply_default_assignments(
    row: &mut Row,
    assignments: &[Assignment],
    defaults: &[Option<super::coldefault::ColumnFill>],
    engine: &dyn StorageEngine,
) -> Result<(), Error> {
    for assignment in assignments.iter().filter(|a| a.default) {
        let value = match defaults.get(assignment.column).and_then(Option::as_ref) {
            Some(super::coldefault::ColumnFill::Generated(_)) => continue,
            Some(fill) => fill.value(engine)?,
            None => ast::Value::Null,
        };
        set_at(row, assignment.column, value)?;
    }
    Ok(())
}

/// The column fills of `named`, laid out by the columns of `table` (matched by name): the
/// defaults a statement naming `named` applies to a row of its partition or child `table`.
fn defaults_by_name(
    table: &TableSchema,
    named: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<Option<super::coldefault::ColumnFill>>, Error> {
    let mut named_fills = super::coldefault::column_fills(named, engine, txn)?;
    Ok(table
        .columns
        .iter()
        .map(|column| {
            named
                .columns
                .iter()
                .position(|c| c.name == column.name)
                .and_then(|at| named_fills.get_mut(at))
                .and_then(Option::take)
        })
        .collect())
}

/// What an `UPDATE` or `DELETE` over an inheritance or partition parent reads besides its target
/// rows, read once before its first write. The parent and each descendant are written one after
/// another and a statement sees its own writes, so a subquery or a `FROM` / `USING` source read
/// again for a later table could hold rows the statement had already changed.
struct ParentReads {
    /// The `FROM` / `USING` rows, the same for every table.
    source: Option<super::dml_join::JoinSource>,
    /// Each uncorrelated subquery with the number of rows asked of it, and those rows. The tables
    /// of one statement share the ones that are the same for them.
    subqueries: Vec<(crate::planner::SelectPlan, Option<usize>, Vec<Row>)>,
}

/// [`ParentReads`] as one table of the statement uses them.
#[derive(Clone, Copy)]
struct TableReads<'a> {
    parent: &'a ParentReads,
    /// Where the rows of the table's subqueries are, in the order they are asked for.
    answers: &'a [usize],
}

impl ParentReads {
    /// Run the uncorrelated subqueries of `exprs`, one table's, that no earlier table had, and say
    /// where the rows of each are. Two equal subqueries of the same table are run each on its own,
    /// as they are for a single table: they may call a volatile function.
    fn take<'e>(
        &mut self,
        exprs: impl IntoIterator<Item = &'e TypedExpr>,
        engine: &dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Vec<usize>, Error> {
        let mut answers: Vec<usize> = Vec::new();
        let _defer = super::ops::defer_correlated(true);
        for expr in exprs {
            if !super::ops::contains_subquery(expr) {
                continue;
            }
            // Only the subqueries are of interest here; the expression is resolved from their rows
            // when its table's turn comes.
            super::ops::resolve_subqueries_with(&mut expr.clone(), &mut |plan, limit| {
                let known = self
                    .subqueries
                    .iter()
                    .enumerate()
                    .position(|(at, (p, l, _))| {
                        !answers.contains(&at) && *l == limit && *p == plan
                    });
                let at = if let Some(at) = known {
                    at
                } else {
                    let rows = super::ops::run_subquery(plan.clone(), limit, engine, txn)?;
                    self.subqueries.push((plan, limit, rows));
                    self.subqueries.len() - 1
                };
                answers.push(at);
                Ok(Vec::new())
            })?;
        }
        Ok(answers)
    }

    const fn answered<'a>(&'a self, answers: &'a [usize]) -> TableReads<'a> {
        TableReads {
            parent: self,
            answers,
        }
    }
}

/// Replace each uncorrelated subquery of `exprs` by its value: run now for a statement on one
/// table, taken from `reads` for one table of a statement over a parent. `exprs` are those given to
/// [`ParentReads::take`], in the same order. A correlated subquery is left in place.
fn resolve_uncorrelated<'e>(
    exprs: impl IntoIterator<Item = &'e mut TypedExpr>,
    reads: Option<TableReads<'_>>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let _defer = super::ops::defer_correlated(true);
    let Some(reads) = reads else {
        for expr in exprs {
            super::ops::resolve_subqueries(expr, engine, txn)?;
        }
        return Ok(());
    };
    let mut answers = reads.answers.iter();
    for expr in exprs {
        super::ops::resolve_subqueries_with(expr, &mut |_, _| {
            answers
                .next()
                .and_then(|&at| reads.parent.subqueries.get(at))
                .map(|(_, _, rows)| rows.clone())
                .ok_or_else(|| {
                    Error::Internal("a subquery was not read before the first write".to_owned())
                })
        })?;
    }
    Ok(())
}

/// Runs the correlated subqueries of an `UPDATE` or `DELETE` for one target row at a time (the
/// combined `target ++ source` row with `FROM` / `USING`), as a `SELECT` does for its rows.
///
/// Sound only while every row is evaluated before the first one is written: a statement sees its
/// own writes, so a subquery that ran after some of them could read rows the statement had already
/// changed. One table is written in that order. A statement over an inheritance or partition parent
/// is not (each descendant is evaluated after the one before it was written), so there `enabled` is
/// false and a correlated subquery is refused when it is evaluated.
struct PerRow<'a> {
    enabled: bool,
    engine: &'a dyn StorageEngine,
    txn: TxnId,
}

impl PerRow<'_> {
    /// Whether `expr`, whose uncorrelated subqueries are already resolved, has one to run per row.
    fn applies(&self, expr: &TypedExpr) -> bool {
        self.enabled && super::ops::contains_subquery(expr)
    }

    /// [`predicate_matches`], with the correlated subqueries of `filter` run for `row`.
    fn matches(&self, filter: Option<&TypedExpr>, row: &Row) -> Result<bool, Error> {
        match filter {
            Some(expr) if self.applies(expr) => Ok(matches!(
                super::ops::eval_correlated(expr, row, self.engine, self.txn)?,
                ast::Value::Bool(true)
            )),
            _ => predicate_matches(filter, row),
        }
    }

    /// `assignments` with each value that holds a correlated subquery replaced by its value for
    /// `row`; borrowed unchanged when there is none.
    fn assignments<'s>(
        &self,
        assignments: &'s [Assignment],
        row: &Row,
    ) -> Result<std::borrow::Cow<'s, [Assignment]>, Error> {
        if !assignments.iter().any(|a| self.applies(&a.value)) {
            return Ok(std::borrow::Cow::Borrowed(assignments));
        }
        let mut resolved = assignments.to_vec();
        for assignment in &mut resolved {
            if self.applies(&assignment.value) {
                let value =
                    super::ops::eval_correlated(&assignment.value, row, self.engine, self.txn)?;
                assignment.value.kind = crate::planner::TypedExprKind::Literal(value);
            }
        }
        Ok(std::borrow::Cow::Owned(resolved))
    }
}

pub(super) fn predicate_matches(
    filter: Option<&crate::planner::TypedExpr>,
    row: &Row,
) -> Result<bool, Error> {
    match filter {
        Some(expr) => Ok(matches!(eval::eval(expr, row)?, ast::Value::Bool(true))),
        None => Ok(true),
    }
}
