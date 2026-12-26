//! Table partitioning — metadata catalog + `INSERT` routing (RANGE, LIST, HASH, DEFAULT).
//!
//! `CREATE TABLE m (...) PARTITION BY {RANGE|LIST|HASH} (col, ...)` records a *parent* row here;
//! `CREATE TABLE p PARTITION OF m FOR VALUES ...` records a *partition* row (and a child→parent edge
//! in the inheritance catalog, so a query on the parent expands over its partitions exactly as an
//! inheritance parent does). The parent table holds no rows of its own: an `INSERT` into it is routed
//! to the partition whose bound accepts the key tuple — a `[lo, hi)` range (compared lexicographically
//! for a multi-column key), an `IN (...)` value set, or `hash(key) mod modulus = remainder` — or to
//! the `DEFAULT` catch-all when no other bound matches. `RANGE`/`HASH` allow a multi-column key;
//! `LIST` is single-column. Every table in this catalog is keyed by its schema-qualified name
//! (`schema.name`, bare for `public`), so same-named tables across schemas keep separate metadata.
//! Mirrors the trigger/function catalog pattern — no storage-spine change.
#![allow(clippy::wildcard_imports)]

use std::cmp::Ordering;
use std::collections::HashMap;

use super::*;

/// Engine-scoped system catalog of partition metadata.
pub(super) const PARTITION_CATALOG: &str = "nusadb_partitions";

/// Separator joining a parent's key column names in the catalog's `aux` field. A unit-separator
/// control character never appears in an identifier, so it round-trips names unambiguously.
const KEY_SEP: char = '\u{1f}';

/// Five-text-column schema: `(role, table, aux, kind, payload)`.
/// - a parent row is `("parent", <parent table>, <key columns joined by KEY_SEP>, <strategy>, "")`;
/// - a partition row is `("part", <partition table>, <parent table>, <kind>, <payload>)`, where
///   `kind` is `range`/`list`/`hash`/`default` and `payload` encodes the bound (see [`encode_payload`]).
const PARTITION_CATALOG_SCHEMA: [ColumnType; 5] = [ColumnType::Text; 5];

/// One declared part of a partition key: a plain column (by name), or a parenthesized
/// expression stored as canonical SQL — re-analyzed against the table's columns wherever key
/// values are computed, exactly like a stored CHECK predicate.
#[derive(Clone)]
pub(super) enum KeyPart {
    Column(String),
    Expression(String),
}

/// Marker prefixing an expression part in the catalog's `aux` field (a control character never
/// starts an identifier, so the two entry kinds cannot collide).
const EXPR_MARK: char = '\u{2}';

impl KeyPart {
    fn encode(&self) -> String {
        match self {
            Self::Column(name) => name.clone(),
            Self::Expression(sql) => format!("{EXPR_MARK}{sql}"),
        }
    }

    fn decode(entry: &str) -> Self {
        entry.strip_prefix(EXPR_MARK).map_or_else(
            || Self::Column(entry.to_owned()),
            |sql| Self::Expression(sql.to_owned()),
        )
    }

    /// The single-string view: a column's name, or an expression's SQL text (which can never
    /// collide with an identifier — pruning and is-partitioned checks key off this).
    pub(super) fn display(&self) -> &str {
        match self {
            Self::Column(name) => name,
            Self::Expression(sql) => sql,
        }
    }
}

/// A compiled partition-key slot against a table's full row layout: a column's ordinal, or an
/// expression analyzed to a typed evaluator.
pub(super) enum KeySlot {
    Column {
        pos: usize,
        ty: ColumnType,
    },
    Expression {
        typed: crate::planner::TypedExpr,
        ty: ColumnType,
        /// The columns the expression reads whose values are not text, with their types: a row
        /// about to be written may still hold them as the text it was given.
        typed_inputs: Vec<(usize, ColumnType)>,
    },
}

/// Compile `parts` against `table`'s full row layout. `None` when a named key column is absent
/// from the table (the caller treats the table as not participating, as before).
pub(super) fn compile_key_for_row(
    parts: &[KeyPart],
    table: &TableSchema,
) -> Result<Option<Vec<KeySlot>>, Error> {
    let mut slots = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            KeyPart::Column(name) => {
                let Some((pos, def)) = table
                    .columns
                    .iter()
                    .enumerate()
                    .find(|(_, c)| &c.name == name)
                else {
                    return Ok(None);
                };
                slots.push(KeySlot::Column { pos, ty: def.ty });
            },
            KeyPart::Expression(sql) => {
                let typed =
                    crate::analyzer::analyze_index_key_expr(sql, table, &super::dml::EmptyCatalog)?;
                let ty = typed.ty;
                let mut refs = Vec::new();
                crate::planner::collect_columns(&typed, &mut refs);
                refs.sort_unstable();
                refs.dedup();
                let typed_inputs = refs
                    .into_iter()
                    .filter_map(|at| {
                        let column_ty = table.columns.get(at)?.ty;
                        (column_ty.physical() != ColumnType::Text).then_some((at, column_ty))
                    })
                    .collect();
                slots.push(KeySlot::Expression {
                    typed,
                    ty,
                    typed_inputs,
                });
            },
        }
    }
    Ok(Some(slots))
}

/// The key column types of compiled slots (an expression slot's type is its result type).
pub(super) fn slot_types(slots: &[KeySlot]) -> Vec<ColumnType> {
    slots
        .iter()
        .map(|s| match s {
            KeySlot::Column { ty, .. } | KeySlot::Expression { ty, .. } => *ty,
        })
        .collect()
}

/// The key tuple of one full-width row under the compiled slots. A row about to be written may
/// still hold the text it was given for a column whose type keeps text until it is stored (an
/// untyped literal for an `INTERVAL` key, say): such a value is read in its column's type, so the
/// key compares with the bounds the way the stored value will.
pub(super) fn key_of_row(slots: &[KeySlot], row: &Row) -> Result<Vec<ast::Value>, Error> {
    slots
        .iter()
        .map(|s| match s {
            KeySlot::Column { pos, ty } => in_column_type(row.get(*pos), *ty),
            KeySlot::Expression {
                typed,
                typed_inputs,
                ..
            } => {
                let still_text = typed_inputs
                    .iter()
                    .any(|(at, _)| matches!(row.get(*at), Some(ast::Value::Text(_))));
                if !still_text {
                    return super::eval::eval(typed, row);
                }
                let mut read = row.clone();
                for &(at, ty) in typed_inputs {
                    if let Some(cell) = read.get_mut(at) {
                        *cell = in_column_type(Some(cell), ty)?;
                    }
                }
                super::eval::eval(typed, &read)
            },
        })
        .collect()
}

/// `value` read in its column's type `ty`: a text value of a column that is not text is cast,
/// any other value is kept.
fn in_column_type(value: Option<&ast::Value>, ty: ColumnType) -> Result<ast::Value, Error> {
    match value {
        Some(ast::Value::Text(text)) if ty.physical() != ColumnType::Text => {
            super::eval::cast_value(ast::Value::Text(text.clone()), ty)
        },
        Some(value) => Ok(value.clone()),
        None => Ok(ast::Value::Null),
    }
}

/// One element of a range bound tuple: a concrete value, or an unbounded marker. `Min`
/// (`MINVALUE`) sorts below every value and `Max` (`MAXVALUE`) above, so a marker opens that
/// side of the range; every element after a marker repeats it (enforced at parse).
#[derive(Clone, PartialEq)]
pub(super) enum RangeEdge {
    Value(ast::Value),
    Min,
    Max,
}

/// A partition's bound (values already coerced to the key column types).
#[derive(Clone)]
pub(super) enum PartitionBound {
    /// `[lo, hi)` — a key tuple `k` belongs when `lo <= k < hi` (lexicographic tuple order,
    /// with `Min`/`Max` markers below/above everything).
    Range {
        lo: Vec<RangeEdge>,
        hi: Vec<RangeEdge>,
    },
    /// An explicit value set (single-column) — a key belongs when it equals one of them.
    List(Vec<ast::Value>),
    /// `hash(key) mod modulus = remainder`.
    Hash { modulus: u64, remainder: u64 },
    /// The catch-all partition: holds every row matching no sibling's bound. Never matches via
    /// [`accepts`] — routing falls back to it only when no other partition accepts the key.
    Default,
}

/// Whether `bound` is the catch-all [`PartitionBound::Default`].
pub(super) const fn is_default(bound: &PartitionBound) -> bool {
    matches!(bound, PartitionBound::Default)
}

/// A resolved partition of a parent: its table name and bound.
pub(super) struct PartitionEntry {
    pub table: String,
    pub bound: PartitionBound,
}

/// The strategy string stored for a parent (`range`/`list`/`hash`).
pub(super) const fn strategy_str(s: ast::PartitionStrategy) -> &'static str {
    match s {
        ast::PartitionStrategy::Range => "range",
        ast::PartitionStrategy::List => "list",
        ast::PartitionStrategy::Hash => "hash",
    }
}

/// Record a `PARTITION BY <strategy> (key, ...)` parent.
pub(super) fn record_parent(
    engine: &dyn StorageEngine,
    txn: TxnId,
    parent: &str,
    key_parts: &[KeyPart],
    strategy: ast::PartitionStrategy,
) -> Result<(), Error> {
    let cat = ensure_catalog(engine, txn)?;
    let aux = key_parts
        .iter()
        .map(KeyPart::encode)
        .collect::<Vec<_>>()
        .join(&KEY_SEP.to_string());
    let row = [
        text("parent"),
        text(parent),
        text(&aux),
        text(strategy_str(strategy)),
        text(""),
    ];
    super::global_unique::catalog_written(engine, txn);
    engine.insert(txn, cat, &row::encode(&row, &PARTITION_CATALOG_SCHEMA)?)?;
    Ok(())
}

/// Record a partition of `parent` with a bound already coerced to the key column types.
pub(super) fn record_partition(
    engine: &dyn StorageEngine,
    txn: TxnId,
    partition: &str,
    parent: &str,
    key_tys: &[ColumnType],
    bound: &PartitionBound,
) -> Result<(), Error> {
    let cat = ensure_catalog(engine, txn)?;
    let (kind, payload) = encode_payload(bound, key_tys)?;
    let row = [
        text("part"),
        text(partition),
        text(parent),
        text(kind),
        text(&payload),
    ];
    super::global_unique::catalog_written(engine, txn);
    engine.insert(txn, cat, &row::encode(&row, &PARTITION_CATALOG_SCHEMA)?)?;
    Ok(())
}

/// Whether any partition metadata exists at all — the cheap gate that lets a database with no
/// partitioning skip the per-`INSERT` catalog probes. One catalog lookup + first-row read.
pub(super) fn has_any(engine: &dyn StorageEngine, txn: TxnId) -> Result<bool, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PARTITION_CATALOG)? else {
        return Ok(false);
    };
    Ok(engine.scan(txn, cat.id)?.try_next()?.is_some())
}

/// The partition key parts of `table` if it is a partitioned parent, else `None` (always
/// non-empty when `Some`).
pub(super) fn parent_key_parts(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
) -> Result<Option<Vec<KeyPart>>, Error> {
    for row in rows(engine, txn)? {
        if field(&row, 0) == "parent" && field(&row, 1) == table {
            return Ok(Some(
                field(&row, 2).split(KEY_SEP).map(KeyPart::decode).collect(),
            ));
        }
    }
    Ok(None)
}

/// The single-string view of [`parent_key_parts`]: a column's name, or an expression's SQL text.
/// Kept for the is-partitioned checks and pruning-constraint matching (an expression's text never
/// collides with a column identifier, so a WHERE predicate simply never maps onto it).
pub(super) fn parent_key_columns(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
) -> Result<Option<Vec<String>>, Error> {
    Ok(parent_key_parts(engine, txn, table)?
        .map(|parts| parts.iter().map(|p| p.display().to_owned()).collect()))
}

/// The strategy string of `table` if it is a partitioned parent, else `None`.
pub(super) fn parent_strategy(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
) -> Result<Option<String>, Error> {
    for row in rows(engine, txn)? {
        if field(&row, 0) == "parent" && field(&row, 1) == table {
            return Ok(Some(field(&row, 3).to_owned()));
        }
    }
    Ok(None)
}

/// The partitioned parent of `table` if it is a partition, else `None` (no bound decode needed).
pub(super) fn partition_parent(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
) -> Result<Option<String>, Error> {
    for row in rows(engine, txn)? {
        if field(&row, 0) == "part" && field(&row, 1) == table {
            return Ok(Some(field(&row, 2).to_owned()));
        }
    }
    Ok(None)
}

/// The `(parent, bound)` of `table` if it is a partition, decoded at `key_tys`.
pub(super) fn partition_bound(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
    key_tys: &[ColumnType],
) -> Result<Option<(String, PartitionBound)>, Error> {
    for row in rows(engine, txn)? {
        if field(&row, 0) == "part" && field(&row, 1) == table {
            let bound = decode_payload(field(&row, 3), field(&row, 4), key_tys)?;
            return Ok(Some((field(&row, 2).to_owned(), bound)));
        }
    }
    Ok(None)
}

/// Every `(partition, parent)` edge (schema-qualified keys), read in one pass without decoding
/// bounds.
pub(super) fn partition_edges(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, String)>, Error> {
    Ok(rows(engine, txn)?
        .into_iter()
        .filter(|row| field(row, 0) == "part")
        .map(|row| (field(&row, 1).to_owned(), field(&row, 2).to_owned()))
        .collect())
}

/// Every partition of `parent`, decoded at `key_tys`.
pub(super) fn partitions_of(
    engine: &dyn StorageEngine,
    txn: TxnId,
    parent: &str,
    key_tys: &[ColumnType],
) -> Result<Vec<PartitionEntry>, Error> {
    let mut out = Vec::new();
    for row in rows(engine, txn)? {
        if field(&row, 0) == "part" && field(&row, 2) == parent {
            out.push(PartitionEntry {
                table: field(&row, 1).to_owned(),
                bound: decode_payload(field(&row, 3), field(&row, 4), key_tys)?,
            });
        }
    }
    Ok(out)
}

/// Remove only the partition-catalog row for `partition` (its `("part", partition, …)` row), leaving
/// any parent row and every other partition untouched — for `DETACH PARTITION`, which severs one
/// partition without dropping its table.
pub(super) fn remove_partition_entry(
    engine: &dyn StorageEngine,
    txn: TxnId,
    partition: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PARTITION_CATALOG)? else {
        return Ok(());
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &PARTITION_CATALOG_SCHEMA)?;
        if field(&row, 0) == "part" && field(&row, 1) == partition {
            victims.push(tid);
        }
    }
    if !victims.is_empty() {
        super::global_unique::catalog_written(engine, txn);
    }
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(())
}

/// Rename the plain key column `from` of the partitioned table `table` to `to` in its recorded
/// partition key, after the column itself was renamed. A table that does not partition by `from`
/// is left alone. (An expression key naming the column is refused before the rename: its stored
/// SQL would need rewriting.)
pub(super) fn rename_key_column(
    engine: &dyn StorageEngine,
    txn: TxnId,
    table: &str,
    from: &str,
    to: &str,
) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PARTITION_CATALOG)? else {
        return Ok(());
    };
    let mut found = None;
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &PARTITION_CATALOG_SCHEMA)?;
        if field(&row, 0) == "parent" && field(&row, 1) == table {
            found = Some((tid, row));
            break;
        }
    }
    drop(scan);
    let Some((tid, mut row)) = found else {
        return Ok(());
    };
    let parts: Vec<KeyPart> = field(&row, 2).split(KEY_SEP).map(KeyPart::decode).collect();
    if !parts
        .iter()
        .any(|part| matches!(part, KeyPart::Column(name) if name == from))
    {
        return Ok(());
    }
    let aux = parts
        .into_iter()
        .map(|part| match part {
            KeyPart::Column(name) if name == from => KeyPart::Column(to.to_owned()),
            other => other,
        })
        .map(|part| part.encode())
        .collect::<Vec<_>>()
        .join(&KEY_SEP.to_string());
    if let Some(slot) = row.get_mut(2) {
        *slot = text(&aux);
    }
    super::global_unique::catalog_written(engine, txn);
    engine.update(
        txn,
        cat.id,
        tid,
        &row::encode(&row, &PARTITION_CATALOG_SCHEMA)?,
    )?;
    Ok(())
}

/// Remove every partition-catalog row naming `table` (as parent or partition), on DROP.
pub(super) fn remove_for(engine: &dyn StorageEngine, txn: TxnId, table: &str) -> Result<(), Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PARTITION_CATALOG)? else {
        return Ok(());
    };
    let mut victims = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((tid, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &PARTITION_CATALOG_SCHEMA)?;
        if field(&row, 1) == table || (field(&row, 0) == "part" && field(&row, 2) == table) {
            victims.push(tid);
        }
    }
    if !victims.is_empty() {
        super::global_unique::catalog_written(engine, txn);
    }
    for tid in victims {
        engine.delete(txn, cat.id, tid)?;
    }
    Ok(())
}

/// Whether the key tuple `key` belongs in `bound`. A `NULL` in any key element is matched by no
/// range/hash bound (such a row routes to the catch-all); a `LIST` set may hold an explicit `NULL`.
pub(super) fn accepts(key: &[ast::Value], bound: &PartitionBound, key_tys: &[ColumnType]) -> bool {
    match bound {
        PartitionBound::Range { lo, hi } => {
            !key.iter().any(|v| matches!(v, ast::Value::Null))
                && compare_key_to_edges(key, lo) != Ordering::Less
                && compare_key_to_edges(key, hi) == Ordering::Less
        },
        PartitionBound::List(values) => {
            // LIST is single-column: compare the sole key element to each listed value.
            key.first().is_some_and(|k| {
                values
                    .iter()
                    .any(|v| super::eval::compare(k, v) == Ordering::Equal)
            })
        },
        PartitionBound::Hash { modulus, remainder } => {
            !key.iter().any(|v| matches!(v, ast::Value::Null))
                && *modulus != 0
                && value_hash(key, key_tys) % modulus == *remainder
        },
        // The catch-all never accepts a key directly; routing falls back to it explicitly.
        PartitionBound::Default => false,
    }
}

/// Compare a key tuple to a range bound tuple: a `Min` element is below every key value and
/// `Max` above, so the comparison decides at the first marker.
pub(super) fn compare_key_to_edges(key: &[ast::Value], edges: &[RangeEdge]) -> Ordering {
    for (k, e) in key.iter().zip(edges) {
        let c = match e {
            RangeEdge::Min => Ordering::Greater,
            RangeEdge::Max => Ordering::Less,
            RangeEdge::Value(v) => super::eval::compare(k, v),
        };
        if c != Ordering::Equal {
            return c;
        }
    }
    key.len().cmp(&edges.len())
}

/// Compare two range bound tuples (for the overlap and empty-range checks): `Min` is below
/// every value and `Max` above; two like markers are equal.
pub(super) fn compare_edge_tuples(a: &[RangeEdge], b: &[RangeEdge]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let c = match (x, y) {
            (RangeEdge::Min, RangeEdge::Min) | (RangeEdge::Max, RangeEdge::Max) => Ordering::Equal,
            (RangeEdge::Min, _) | (_, RangeEdge::Max) => Ordering::Less,
            (RangeEdge::Max, _) | (_, RangeEdge::Min) => Ordering::Greater,
            (RangeEdge::Value(v), RangeEdge::Value(w)) => super::eval::compare(v, w),
        };
        if c != Ordering::Equal {
            return c;
        }
    }
    a.len().cmp(&b.len())
}

/// Compare a concrete value to one bound element (`Min` below it, `Max` above it).
fn cmp_value_edge(v: &ast::Value, e: &RangeEdge) -> Ordering {
    match e {
        RangeEdge::Min => Ordering::Greater,
        RangeEdge::Max => Ordering::Less,
        RangeEdge::Value(x) => super::eval::compare(v, x),
    }
}

/// The direct partitions of `parent` whose bound provably contains no key satisfying `constraints`
/// — the partitions a query with those key predicates need not scan. Each `constraint` is tagged with
/// the key column it constrains. A partition is dropped only when the constraints provably leave it
/// empty, so the result never changes which rows a query returns — only how many partitions it scans.
pub(super) fn prune(
    engine: &dyn StorageEngine,
    txn: TxnId,
    parent: &str,
    key_tys: &[ColumnType],
    constraints: &[crate::PruneConstraint],
) -> Result<Vec<String>, Error> {
    let mut dropped = Vec::new();
    for p in partitions_of(engine, txn, parent, key_tys)? {
        if partition_excluded(&p.bound, constraints, key_tys) {
            dropped.push(p.table);
        }
    }
    Ok(dropped)
}

/// Whether `bound` provably contains no key satisfying `constraints`. Conservative — returns `false`
/// (keep the partition) whenever no static proof applies.
///
/// Leading-column (`key_index == 0`) constraints drive range/list/hash pruning: for a single-column
/// key a range bound is `[lo, hi)` (half-open, exact); for a multi-column key the leading value of
/// every row lies in the closed interval `[lo[0], hi[0]]` (a row with leading `= hi[0]` is possible
/// when the trailing bound allows), so the leading test uses that closed interval — a proven superset.
///
/// A *non-leading* (`key_index == 1`) constraint can prune a range partition only when the partition's
/// leading value is pinned (`lo[0] == hi[0]`) **and** the query pins the leading column to that same
/// value with `=`: the partition then reduces to a range on the second column — `[lo[1], hi[1])` when
/// the second column is the last key column (exact), else the closed superset `[lo[1], hi[1]]`.
fn partition_excluded(
    bound: &PartitionBound,
    constraints: &[crate::PruneConstraint],
    key_tys: &[ColumnType],
) -> bool {
    let Some(&lead_ty) = key_tys.first() else {
        return false;
    };
    let multi = key_tys.len() > 1;
    // Cast a constraint's constant to a key column's type; `None` if it cannot coerce or is NULL.
    let cast = |value: &ast::Value, ty: ColumnType| -> Option<ast::Value> {
        match super::eval::cast_value(value.clone(), ty) {
            Ok(v) if !matches!(v, ast::Value::Null) => Some(v),
            _ => None,
        }
    };
    match bound {
        PartitionBound::Range { lo, hi } => {
            let (Some(lo0), Some(hi0)) = (lo.first(), hi.first()) else {
                return false;
            };
            // Leading-column constraints.
            for c in constraints.iter().filter(|c| c.key_index == 0) {
                if let Some(v) = cast(&c.value, lead_ty) {
                    let excluded = if multi {
                        leading_range_excludes(lo0, hi0, c.op, &v)
                    } else {
                        range_excludes(lo0, hi0, c.op, &v)
                    };
                    if excluded {
                        return true;
                    }
                }
            }
            // Second-column constraints, only when the leading value is pinned and the query pins it.
            let leading_pinned =
                compare_edge_tuples(std::slice::from_ref(lo0), std::slice::from_ref(hi0))
                    == Ordering::Equal;
            let query_pins_leading = constraints.iter().any(|c| {
                c.key_index == 0
                    && matches!(c.op, crate::PruneOp::Eq)
                    && cast(&c.value, lead_ty)
                        .is_some_and(|v| cmp_value_edge(&v, lo0) == Ordering::Equal)
            });
            if multi && leading_pinned && query_pins_leading {
                // The second column is exactly bounded (half-open) only when it is the last key
                // column; with further columns it is a closed superset.
                let second_is_last = key_tys.len() == 2;
                if let (Some(&second_ty), Some(lo1), Some(hi1)) =
                    (key_tys.get(1), lo.get(1), hi.get(1))
                {
                    for c in constraints.iter().filter(|c| c.key_index == 1) {
                        if let Some(v) = cast(&c.value, second_ty) {
                            let excluded = if second_is_last {
                                range_excludes(lo1, hi1, c.op, &v)
                            } else {
                                leading_range_excludes(lo1, hi1, c.op, &v)
                            };
                            if excluded {
                                return true;
                            }
                        }
                    }
                }
            }
            false
        },
        // A value set (single-column) is excluded when no member satisfies some leading constraint.
        PartitionBound::List(values) => constraints.iter().filter(|c| c.key_index == 0).any(|c| {
            cast(&c.value, lead_ty).is_some_and(|v| !values.iter().any(|x| op_holds(x, c.op, &v)))
        }),
        // A single-column hash partition can be excluded by a leading equality (route the constant,
        // keep the one that would hold it). A multi-column hash needs every key column.
        PartitionBound::Hash { .. } => {
            !multi
                && constraints.iter().filter(|c| c.key_index == 0).any(|c| {
                    matches!(c.op, crate::PruneOp::Eq)
                        && cast(&c.value, lead_ty)
                            .is_some_and(|v| !accepts(std::slice::from_ref(&v), bound, key_tys))
                })
        },
        // The catch-all can hold any key no sibling covers, so it can never be pruned.
        PartitionBound::Default => false,
    }
}

/// Whether `x <op> v` holds (both already the key type).
fn op_holds(x: &ast::Value, op: crate::PruneOp, v: &ast::Value) -> bool {
    let c = super::eval::compare(x, v);
    match op {
        crate::PruneOp::Eq => c == Ordering::Equal,
        crate::PruneOp::Lt => c == Ordering::Less,
        crate::PruneOp::LtEq => c != Ordering::Greater,
        crate::PruneOp::Gt => c == Ordering::Greater,
        crate::PruneOp::GtEq => c != Ordering::Less,
    }
}

/// Whether the range `[lo, hi)` provably contains no key satisfying `key <op> v`. See the truth table
/// in the partition-pruning tests for each case. A `Min`/`Max` marker sits below/above every
/// value, so an unbounded side simply never proves exclusion in that direction.
fn range_excludes(lo: &RangeEdge, hi: &RangeEdge, op: crate::PruneOp, v: &ast::Value) -> bool {
    match op {
        // `= v`: excluded unless `v` falls in `[lo, hi)`.
        crate::PruneOp::Eq => {
            !(cmp_value_edge(v, lo) != Ordering::Less && cmp_value_edge(v, hi) == Ordering::Less)
        },
        // `< v`: every key is `>= lo`, so none is `< v` once `lo >= v`.
        crate::PruneOp::Lt => cmp_value_edge(v, lo) != Ordering::Greater,
        // `<= v`: none is `<= v` once `lo > v`.
        crate::PruneOp::LtEq => cmp_value_edge(v, lo) == Ordering::Less,
        // `> v` / `>= v`: every key is `< hi`, so none is `> v` (nor `>= v`) once `v >= hi`.
        crate::PruneOp::Gt | crate::PruneOp::GtEq => cmp_value_edge(v, hi) != Ordering::Less,
    }
}

/// Whether a multi-column range partition provably contains no key whose *leading* column satisfies
/// `key <op> v`, given the leading column lies in the **closed** interval `[lo0, hi0]` (both bounds
/// possible — see [`excludes`]). A proven superset, so this only ever keeps extra partitions.
fn leading_range_excludes(
    lo0: &RangeEdge,
    hi0: &RangeEdge,
    op: crate::PruneOp,
    v: &ast::Value,
) -> bool {
    match op {
        // `= v`: excluded unless `v` falls in `[lo0, hi0]`.
        crate::PruneOp::Eq => {
            !(cmp_value_edge(v, lo0) != Ordering::Less
                && cmp_value_edge(v, hi0) != Ordering::Greater)
        },
        // `< v`: every leading value is `>= lo0`, so none is `< v` once `lo0 >= v`.
        crate::PruneOp::Lt => cmp_value_edge(v, lo0) != Ordering::Greater,
        // `<= v`: none is `<= v` once `lo0 > v`.
        crate::PruneOp::LtEq => cmp_value_edge(v, lo0) == Ordering::Less,
        // `> v`: every leading value is `<= hi0`, so none is `> v` once `hi0 <= v`.
        crate::PruneOp::Gt => cmp_value_edge(v, hi0) != Ordering::Less,
        // `>= v`: none is `>= v` once `hi0 < v`.
        crate::PruneOp::GtEq => cmp_value_edge(v, hi0) == Ordering::Greater,
    }
}

/// A deterministic 64-bit hash of a key tuple at its column types, for HASH partition routing. Uses
/// FNV-1a over the tuple's canonical row encoding — self-contained and stable within an engine build
/// (the exact partition a key lands in is engine-specific, as it is in the reference engine).
///
/// A `json` key element is hashed by its canonical form, written as an earlier release stored every
/// `json` value: the hash then depends on the value and not on the text a `json` value keeps, so
/// every spelling of one document routes to one partition, a lookup by any spelling prunes to it,
/// and rows an earlier release routed are still found where it put them.
pub(super) fn value_hash(key: &[ast::Value], key_tys: &[ColumnType]) -> u64 {
    let canonical_key;
    let (key, key_tys) = if key_tys.contains(&ColumnType::Json) {
        canonical_key = canonical_json_key(key, key_tys);
        (canonical_key.0.as_slice(), canonical_key.1.as_slice())
    } else {
        (key, key_tys)
    };
    let bytes = row::encode(key, key_tys).unwrap_or_default();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// `key` with each `json` element replaced by its canonical form, typed so the row codec writes it
/// untagged ([`value_hash`]): the bytes an earlier release wrote for that value in a `json` column.
fn canonical_json_key(
    key: &[ast::Value],
    key_tys: &[ColumnType],
) -> (Vec<ast::Value>, Vec<ColumnType>) {
    key.iter()
        .zip(key_tys)
        .map(|(value, &ty)| match (value, ty) {
            (ast::Value::JsonText(s) | ast::Value::Text(s), ColumnType::Json) => (
                ast::Value::Json(crate::json_text::canonical(s).into_owned()),
                ColumnType::Jsonb,
            ),
            (ast::Value::Json(_), ColumnType::Json) => (value.clone(), ColumnType::Jsonb),
            _ => (value.clone(), ty),
        })
        .unzip()
}

// === helpers ==============================================================

fn text(s: &str) -> ast::Value {
    ast::Value::Text(s.to_owned())
}

fn field(row: &[ast::Value], i: usize) -> &str {
    match row.get(i) {
        Some(ast::Value::Text(s)) => s,
        _ => "",
    }
}

/// All partition-catalog rows (empty when the catalog does not exist yet).
fn rows(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Vec<ast::Value>>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, PARTITION_CATALOG)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        out.push(row::decode(&bytes, &PARTITION_CATALOG_SCHEMA)?);
    }
    Ok(out)
}

/// The partition tree as committed now (plus `txn`'s own catalog writes), not as `txn`'s snapshot
/// shows it: what a check that must not miss a partition attached or created after a
/// `REPEATABLE READ` transaction began reads (see `executor::global_unique`).
pub(super) struct CommittedTree {
    /// Each partitioned table's key parts, by schema-qualified name.
    parents: HashMap<String, Vec<KeyPart>>,
    /// Each partition's direct parent, by schema-qualified name.
    parent_of: HashMap<String, String>,
}

impl CommittedTree {
    /// Whether no table is partitioned at all.
    pub(super) fn is_empty(&self) -> bool {
        self.parents.is_empty()
    }

    /// The key parts of `table` when it is a partitioned table.
    pub(super) fn key_parts(&self, table: &str) -> Option<&[KeyPart]> {
        self.parents.get(table).map(Vec::as_slice)
    }

    /// The direct parent of `table` when it is a partition.
    pub(super) fn parent(&self, table: &str) -> Option<&str> {
        self.parent_of.get(table).map(String::as_str)
    }

    /// Every table below `table` at any depth, partitioned or not.
    pub(super) fn tables_below(&self, table: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut level = vec![table.to_owned()];
        let mut budget = self.parent_of.len() + 1;
        while !level.is_empty() && budget > 0 {
            budget -= 1;
            let mut next = Vec::new();
            for above in &level {
                for (child, parent) in &self.parent_of {
                    if parent == above {
                        out.push(child.clone());
                        next.push(child.clone());
                    }
                }
            }
            level = next;
        }
        out.sort();
        out
    }

    /// The tables below `table` at any depth that are not partitioned themselves (the ones that
    /// hold rows), in a stable order.
    pub(super) fn leaves_below(&self, table: &str) -> Vec<String> {
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for (child, parent) in &self.parent_of {
            children
                .entry(parent.as_str())
                .or_default()
                .push(child.as_str());
        }
        for list in children.values_mut() {
            list.sort_unstable();
        }
        let mut out = Vec::new();
        let mut level = vec![table];
        // A cycle cannot be created by DDL; the bound keeps a hand-edited catalog from looping.
        let mut budget = self.parent_of.len() + 1;
        while !level.is_empty() && budget > 0 {
            budget -= 1;
            let mut next = Vec::new();
            for above in level {
                for &child in children.get(above).map_or(&[][..], Vec::as_slice) {
                    if self.parents.contains_key(child) {
                        next.push(child);
                    } else {
                        out.push(child.to_owned());
                    }
                }
            }
            level = next;
        }
        out
    }
}

/// Read the [`CommittedTree`].
pub(super) fn committed_tree(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<CommittedTree, Error> {
    let mut tree = CommittedTree {
        parents: HashMap::new(),
        parent_of: HashMap::new(),
    };
    let Some(cat) = engine.lookup_table_as_of(txn, PARTITION_CATALOG)? else {
        return Ok(tree);
    };
    let mut scan = engine.scan_committed(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        let row = row::decode(&bytes, &PARTITION_CATALOG_SCHEMA)?;
        match field(&row, 0) {
            "parent" => {
                tree.parents.insert(
                    field(&row, 1).to_owned(),
                    field(&row, 2).split(KEY_SEP).map(KeyPart::decode).collect(),
                );
            },
            "part" => {
                tree.parent_of
                    .insert(field(&row, 1).to_owned(), field(&row, 2).to_owned());
            },
            _ => {},
        }
    }
    Ok(tree)
}

/// Encode a bound to `(kind, payload)`. A range payload is `hex(lo tuple)|hex(hi tuple)` (each side's
/// values row-encoded together, so they survive in a text column and decode back to the exact typed
/// tuple); a list payload is the pipe-separated hex of each single-column value; a hash payload is
/// `modulus|remainder`.
fn encode_payload(
    bound: &PartitionBound,
    key_tys: &[ColumnType],
) -> Result<(&'static str, String), Error> {
    Ok(match bound {
        PartitionBound::Range { lo, hi } => (
            "range",
            format!(
                "{}|{}",
                encode_edges(lo, key_tys)?,
                encode_edges(hi, key_tys)?
            ),
        ),
        PartitionBound::List(values) => {
            let one = key_tys.first().copied().unwrap_or(ColumnType::Text);
            let parts = values
                .iter()
                .map(|v| hex_tuple(std::slice::from_ref(v), &[one]))
                .collect::<Result<Vec<_>, _>>()?;
            ("list", parts.join("|"))
        },
        PartitionBound::Hash { modulus, remainder } => ("hash", format!("{modulus}|{remainder}")),
        PartitionBound::Default => ("default", String::new()),
    })
}

/// Decode a `(kind, payload)` back to a bound at `key_tys`.
fn decode_payload(
    kind: &str,
    payload: &str,
    key_tys: &[ColumnType],
) -> Result<PartitionBound, Error> {
    let bad = || Error::MalformedTuple { offset: 0 };
    match kind {
        "range" => {
            let (lo, hi) = payload.split_once('|').ok_or_else(bad)?;
            Ok(PartitionBound::Range {
                lo: decode_edges(lo, key_tys)?,
                hi: decode_edges(hi, key_tys)?,
            })
        },
        "list" => {
            let one = key_tys.first().copied().unwrap_or(ColumnType::Text);
            let values = payload
                .split('|')
                .map(|h| Ok(unhex_tuple(h, &[one])?.pop().unwrap_or(ast::Value::Null)))
                .collect::<Result<Vec<_>, Error>>()?;
            Ok(PartitionBound::List(values))
        },
        "hash" => {
            let (m, r) = payload.split_once('|').ok_or_else(bad)?;
            Ok(PartitionBound::Hash {
                modulus: m.parse().map_err(|_| bad())?,
                remainder: r.parse().map_err(|_| bad())?,
            })
        },
        "default" => Ok(PartitionBound::Default),
        _ => Err(bad()),
    }
}

/// Encode one side of a range bound. All-concrete tuples keep the plain hex form (so existing
/// catalog rows stay readable); a side carrying `MINVALUE`/`MAXVALUE` markers is prefixed with a
/// per-column flag string (`v` value / `n` min / `x` max) and `@`, and only the concrete values
/// are row-encoded (`@` never appears in hex, so the two forms cannot be confused).
fn encode_edges(edges: &[RangeEdge], key_tys: &[ColumnType]) -> Result<String, Error> {
    let mut flags = String::with_capacity(edges.len());
    let mut values = Vec::new();
    let mut tys = Vec::new();
    for (e, ty) in edges.iter().zip(key_tys) {
        match e {
            RangeEdge::Value(v) => {
                flags.push('v');
                values.push(v.clone());
                tys.push(*ty);
            },
            RangeEdge::Min => flags.push('n'),
            RangeEdge::Max => flags.push('x'),
        }
    }
    let hex = hex_tuple(&values, &tys)?;
    if flags.bytes().all(|b| b == b'v') {
        Ok(hex)
    } else {
        Ok(format!("{flags}@{hex}"))
    }
}

/// Decode one side of a range bound (see [`encode_edges`]); a payload with no `@` is the legacy
/// all-concrete form.
fn decode_edges(payload: &str, key_tys: &[ColumnType]) -> Result<Vec<RangeEdge>, Error> {
    let bad = || Error::MalformedTuple { offset: 0 };
    let Some((flags, hex)) = payload.split_once('@') else {
        return Ok(unhex_tuple(payload, key_tys)?
            .into_iter()
            .map(RangeEdge::Value)
            .collect());
    };
    let tys: Vec<ColumnType> = flags
        .chars()
        .zip(key_tys)
        .filter(|(f, _)| *f == 'v')
        .map(|(_, ty)| *ty)
        .collect();
    let mut values = unhex_tuple(hex, &tys)?.into_iter();
    flags
        .chars()
        .map(|f| match f {
            'v' => values.next().map(RangeEdge::Value).ok_or_else(bad),
            'n' => Ok(RangeEdge::Min),
            'x' => Ok(RangeEdge::Max),
            _ => Err(bad()),
        })
        .collect()
}

/// Hex of a value tuple's row encoding at `key_tys` (round-trips to the exact typed tuple).
fn hex_tuple(values: &[ast::Value], key_tys: &[ColumnType]) -> Result<String, Error> {
    let bytes = row::encode(values, key_tys)?;
    Ok(super::crypto::to_hex(&bytes))
}

fn unhex_tuple(hex: &str, key_tys: &[ColumnType]) -> Result<Vec<ast::Value>, Error> {
    let bytes = super::crypto::from_hex(hex).ok_or(Error::MalformedTuple { offset: 0 })?;
    row::decode(&bytes, key_tys)
}

/// Look up the partition catalog, creating it lazily if absent.
fn ensure_catalog(engine: &dyn StorageEngine, txn: TxnId) -> Result<nusadb_core::TableId, Error> {
    if let Some(schema) = engine.lookup_table_as_of(txn, PARTITION_CATALOG)? {
        return Ok(schema.id);
    }
    let columns = ["role", "table", "aux", "kind", "payload"]
        .into_iter()
        .map(|name| ColumnDef {
            name: name.to_owned(),
            ty: ColumnType::Text,
            nullable: false,
        })
        .collect();
    let def = TableDef {
        schema: "public".to_owned(),
        name: PARTITION_CATALOG.to_owned(),
        columns,
    };
    super::global_unique::catalog_written(engine, txn);
    crate::executor::create_catalog_table(engine, txn, &def)
}

/// The schema and the name a catalog key names: `schema.name`, or a bare name of the default schema.
fn split_key(key: &str) -> (String, String) {
    key.split_once('.').map_or_else(
        || (nusadb_core::PUBLIC_SCHEMA.to_owned(), key.to_owned()),
        |(schema, name)| (schema.to_owned(), name.to_owned()),
    )
}

/// A bound value as SQL: a number as is, `NULL`, anything else a quoted literal of its text form.
fn bound_literal(value: &ast::Value) -> String {
    match value {
        ast::Value::Null => "NULL".to_owned(),
        ast::Value::Int(_) | ast::Value::Float(_) | ast::Value::Numeric(_) => {
            crate::display::value_text(value)
        },
        ast::Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        other => format!(
            "'{}'",
            crate::display::value_text(other).replace('\'', "''")
        ),
    }
}

/// A partition's bound as the `FOR VALUES` clause (or `DEFAULT`) that declares it.
fn bound_sql(bound: &PartitionBound) -> String {
    let edges = |edges: &[RangeEdge]| {
        edges
            .iter()
            .map(|edge| match edge {
                RangeEdge::Value(v) => bound_literal(v),
                RangeEdge::Min => "MINVALUE".to_owned(),
                RangeEdge::Max => "MAXVALUE".to_owned(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    match bound {
        PartitionBound::Range { lo, hi } => {
            format!("FOR VALUES FROM ({}) TO ({})", edges(lo), edges(hi))
        },
        PartitionBound::List(values) => format!(
            "FOR VALUES IN ({})",
            values
                .iter()
                .map(bound_literal)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        PartitionBound::Hash { modulus, remainder } => {
            format!("FOR VALUES WITH (MODULUS {modulus}, REMAINDER {remainder})")
        },
        PartitionBound::Default => "DEFAULT".to_owned(),
    }
}

/// `nusadb_table_partitions`: one row per partition, `(parent_schema, parent, schema, partition,
/// strategy, key, bound)`: the partitioned table, the partition, the parent's strategy (`RANGE`,
/// `LIST`, `HASH`) and key as `PARTITION BY` declares them, and the partition's bound as the `FOR
/// VALUES` clause (or `DEFAULT`) that declares it. A bound that no longer reads at its parent's key
/// types (a key column dropped since) is `NULL`.
///
/// # Errors
/// Storage errors.
pub(super) fn catalog_rows(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let all = rows(engine, txn)?;
    let mut out = Vec::new();
    for row in all.iter().filter(|row| field(row, 0) == "part") {
        let (partition, parent) = (field(row, 1), field(row, 2));
        let Some(parent_row) = all
            .iter()
            .find(|r| field(r, 0) == "parent" && field(r, 1) == parent)
        else {
            continue;
        };
        let parts: Vec<KeyPart> = field(parent_row, 2)
            .split(KEY_SEP)
            .map(KeyPart::decode)
            .collect();
        let key = parts
            .iter()
            .map(|part| match part {
                KeyPart::Column(name) => super::index_defs::ident(name),
                KeyPart::Expression(sql) => format!("({sql})"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let (parent_schema, parent_name) = split_key(parent);
        let (schema, name) = split_key(partition);
        let key_tys = match engine.lookup_table_as_of_in(txn, &parent_schema, &parent_name)? {
            Some(table) => compile_key_for_row(&parts, &table)?.map(|slots| slot_types(&slots)),
            None => None,
        };
        let bound = key_tys
            .and_then(|tys| decode_payload(field(row, 3), field(row, 4), &tys).ok())
            .map_or(ast::Value::Null, |b| ast::Value::Text(bound_sql(&b)));
        out.push(vec![
            ast::Value::Text(parent_schema),
            ast::Value::Text(parent_name),
            ast::Value::Text(schema),
            ast::Value::Text(name),
            ast::Value::Text(field(parent_row, 3).to_ascii_uppercase()),
            ast::Value::Text(key),
            bound,
        ]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FNV-1a over `bytes`, as [`value_hash`] computes it.
    fn fnv(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash: u64, &b| {
            (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    }

    #[test]
    fn a_json_key_hashes_by_its_value_as_an_earlier_release_stored_it() {
        // An earlier release stored a `json` value as its canonical text, untagged: the bytes the
        // `jsonb` column type still writes.
        let earlier = row::encode(
            &[ast::Value::Json(r#"{"a":1,"b":[1,2]}"#.to_owned())],
            &[ColumnType::Jsonb],
        )
        .unwrap();
        let expected = fnv(&earlier);
        for spelling in [
            r#"{"a":1,"b":[1,2]}"#,
            r#"{"b": [1,  2], "a": 1}"#,
            r#"  { "a" : 0, "b" : [1,2], "a" : 1 }  "#,
        ] {
            for value in [
                ast::Value::JsonText(spelling.to_owned()),
                ast::Value::Text(spelling.to_owned()),
            ] {
                assert_eq!(
                    value_hash(&[value], &[ColumnType::Json]),
                    expected,
                    "{spelling}"
                );
            }
        }
        assert_eq!(
            value_hash(
                &[ast::Value::Json(r#"{"a":1,"b":[1,2]}"#.to_owned())],
                &[ColumnType::Json]
            ),
            expected
        );
        // A key element of another type next to it hashes as before.
        let two = row::encode(
            &[
                ast::Value::Int(7),
                ast::Value::Json(r#"{"a":1,"b":[1,2]}"#.to_owned()),
            ],
            &[ColumnType::Int, ColumnType::Jsonb],
        )
        .unwrap();
        assert_eq!(
            value_hash(
                &[
                    ast::Value::Int(7),
                    ast::Value::JsonText(r#"{"b":[1,2],"a":1}"#.to_owned())
                ],
                &[ColumnType::Int, ColumnType::Json]
            ),
            fnv(&two)
        );
    }
}
