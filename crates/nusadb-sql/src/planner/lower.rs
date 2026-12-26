//! Logical-to-physical lowering: the `plan()` entry point and the SELECT/set-op pipeline builder.
//!
//! Split verbatim out of `planner/mod.rs` (ADR 007). Resolves siblings via `use super::*`.
#![allow(clippy::wildcard_imports)]

use std::ops::Bound;

use super::*;

/// Lower a validated [`LogicalPlan`] into an executable [`PhysicalPlan`].
///
/// Infallible: the analyzer has already resolved and type-checked everything,
/// so the lowering is a pure structural transformation.
#[must_use]
pub fn plan(logical: LogicalPlan) -> PhysicalPlan {
    crate::stack::with_statement_stack(|| lower(logical))
}

/// [`plan`], on the statement's stack.
#[allow(
    clippy::too_many_lines,
    reason = "one flat arm per LogicalPlan variant; length tracks the plan grammar, not complexity"
)]
fn lower(logical: LogicalPlan) -> PhysicalPlan {
    match logical {
        LogicalPlan::LockTable { tables, mode } => PhysicalPlan::LockTable { tables, mode },
        LogicalPlan::Prepare {
            name,
            statement,
            param_count,
        } => PhysicalPlan::Prepare {
            name,
            statement,
            param_count,
        },
        LogicalPlan::Execute { name, args } => PhysicalPlan::Execute { name, args },
        LogicalPlan::Deallocate(target) => PhysicalPlan::Deallocate(target),
        LogicalPlan::CreateTable(p) => PhysicalPlan::CreateTable(p),
        LogicalPlan::CreateTableAs(p) => PhysicalPlan::CreateTableAs(PhysicalCreateTableAs {
            schema: p.schema,
            name: p.name,
            columns: p.columns,
            body: Box::new(plan_select(*p.body)),
            if_not_exists: p.if_not_exists,
        }),
        LogicalPlan::DropTable(p) => PhysicalPlan::DropTable(p),
        LogicalPlan::Batch(children) => {
            PhysicalPlan::Batch(children.into_iter().map(plan).collect())
        },
        LogicalPlan::CreateMaterializedView(p) => {
            PhysicalPlan::CreateMaterializedView(PhysicalMaterializedView {
                schema: p.schema,
                name: p.name,
                or_replace: p.or_replace,
                if_not_exists: p.if_not_exists,
                columns: p.columns,
                body: Box::new(plan_select(*p.body)),
                definition_sql: p.definition_sql,
                ivm_base: p.ivm_base,
                search_path: p.search_path,
                functions: p.functions,
                tables: p.tables,
                views: p.views,
                view_bodies: p.view_bodies,
            })
        },
        LogicalPlan::CreateView(p) => PhysicalPlan::CreateView(p),
        LogicalPlan::DropView(p) => PhysicalPlan::DropView(p),
        LogicalPlan::CreateEnum(p) => PhysicalPlan::CreateEnum(p),
        LogicalPlan::DropType(p) => PhysicalPlan::DropType(p),
        LogicalPlan::CreateComposite(p) => PhysicalPlan::CreateComposite(p),
        LogicalPlan::CreateDomain(p) => PhysicalPlan::CreateDomain(p),
        LogicalPlan::DropDomain(p) => PhysicalPlan::DropDomain(p),
        LogicalPlan::AlterOwner(p) => PhysicalPlan::AlterOwner(p),
        LogicalPlan::CreateTrigger(p) => PhysicalPlan::CreateTrigger(p),
        LogicalPlan::InsteadOfDml(p) => PhysicalPlan::InsteadOfDml(p),
        LogicalPlan::DropTrigger(p) => PhysicalPlan::DropTrigger(p),
        LogicalPlan::AlterTrigger(p) => PhysicalPlan::AlterTrigger(p),
        LogicalPlan::CreateProcedure(p) => PhysicalPlan::CreateProcedure(p),
        LogicalPlan::DropProcedure(p) => PhysicalPlan::DropProcedure(p),
        LogicalPlan::Call(p) => PhysicalPlan::Call(p),
        LogicalPlan::Do(body) => PhysicalPlan::Do(body),
        LogicalPlan::CreateFunction(p) => PhysicalPlan::CreateFunction(p),
        LogicalPlan::DropFunction(p) => PhysicalPlan::DropFunction(p),
        LogicalPlan::RefreshMaterializedView(name) => PhysicalPlan::RefreshMaterializedView(name),
        LogicalPlan::CreatePolicy(p) => PhysicalPlan::CreatePolicy(p),
        LogicalPlan::DropPolicy(p) => PhysicalPlan::DropPolicy(p),
        LogicalPlan::RenamePolicy(p) => PhysicalPlan::RenamePolicy(p),
        // Access-control statements carry no expressions to lower — the analyzer already resolved
        // every name it could, so the physical form is the logical one.
        LogicalPlan::Grant(p) => PhysicalPlan::Grant(p),
        LogicalPlan::Revoke(p) => PhysicalPlan::Revoke(p),
        LogicalPlan::GrantRole(p) => PhysicalPlan::GrantRole(p),
        LogicalPlan::RevokeRole(p) => PhysicalPlan::RevokeRole(p),
        LogicalPlan::CreateRole(p) => PhysicalPlan::CreateRole(p),
        LogicalPlan::DropRole(p) => PhysicalPlan::DropRole(p),
        LogicalPlan::AlterRole(p) => PhysicalPlan::AlterRole(p),
        LogicalPlan::RenameRole(p) => PhysicalPlan::RenameRole(p),
        LogicalPlan::SetRole(p) => PhysicalPlan::SetRole(p),
        LogicalPlan::AlterTable(p) => PhysicalPlan::AlterTable(p),
        LogicalPlan::Insert(p) => PhysicalPlan::Insert(p),
        LogicalPlan::Select(p) => {
            // Carry the single-table scanned-row estimate so the executor can route to the
            // vectorized path without re-fetching. Prefer the exact ANALYZE row count; fall back to
            // the engine's O(1) approximate count when the table was never analyzed, so a large
            // un-analyzed table still vectorizes.
            let est_scan_rows = p
                .joins
                .is_empty()
                .then(|| p.table_stats.as_ref().map(|s| s.row_count))
                .flatten()
                .or(p.approx_scan_rows);
            PhysicalPlan::Select(plan_select(*p), est_scan_rows)
        },
        LogicalPlan::Update(p) => PhysicalPlan::Update(p),
        LogicalPlan::Delete(p) => PhysicalPlan::Delete(p),
        LogicalPlan::TruncateCascade(p) => PhysicalPlan::TruncateCascade(p),
        LogicalPlan::Merge(p) => PhysicalPlan::Merge(p),
        LogicalPlan::Explain(inner, options) => {
            PhysicalPlan::Explain(Box::new(plan(*inner)), options)
        },
        LogicalPlan::BeginTransaction(c) => PhysicalPlan::BeginTransaction(c),
        LogicalPlan::Commit { chain } => PhysicalPlan::Commit { chain },
        LogicalPlan::Rollback { chain } => PhysicalPlan::Rollback { chain },
        LogicalPlan::PrepareTransaction(gid) => PhysicalPlan::PrepareTransaction(gid),
        LogicalPlan::CommitPrepared(gid) => PhysicalPlan::CommitPrepared(gid),
        LogicalPlan::RollbackPrepared(gid) => PhysicalPlan::RollbackPrepared(gid),
        LogicalPlan::SetTransaction(c) => PhysicalPlan::SetTransaction(c),
        LogicalPlan::SetSessionCharacteristics(c) => PhysicalPlan::SetSessionCharacteristics(c),
        LogicalPlan::Savepoint(name) => PhysicalPlan::Savepoint(name),
        LogicalPlan::RollbackToSavepoint(name) => PhysicalPlan::RollbackToSavepoint(name),
        LogicalPlan::ReleaseSavepoint(name) => PhysicalPlan::ReleaseSavepoint(name),
        LogicalPlan::SetConstraints(s) => PhysicalPlan::SetConstraints(s),
        LogicalPlan::SetVariable { name, value, local } => {
            PhysicalPlan::SetVariable { name, value, local }
        },
        LogicalPlan::ShowVariable(name) => PhysicalPlan::ShowVariable(name),
        LogicalPlan::ShowTables => PhysicalPlan::ShowTables,
        LogicalPlan::ShowColumns(schema) => PhysicalPlan::ShowColumns(schema),
        LogicalPlan::Vacuum(options) => PhysicalPlan::Vacuum(options),
        LogicalPlan::Reindex(target) => PhysicalPlan::Reindex(target),
        LogicalPlan::Cluster => PhysicalPlan::Cluster,
        LogicalPlan::Checkpoint => PhysicalPlan::Checkpoint,
        LogicalPlan::Analyze(p) => PhysicalPlan::Analyze(p),
        LogicalPlan::AnalyzeAll => PhysicalPlan::AnalyzeAll,
        LogicalPlan::Comment(p) => PhysicalPlan::Comment(p),
        LogicalPlan::AlterViewSecurity(p) => PhysicalPlan::AlterViewSecurity(p),
        LogicalPlan::DeclareCursor {
            name,
            scroll,
            hold,
            query,
        } => PhysicalPlan::DeclareCursor {
            name,
            scroll,
            hold,
            query: Box::new(plan(*query)),
        },
        LogicalPlan::FetchCursor {
            name,
            direction,
            is_move,
        } => PhysicalPlan::FetchCursor {
            name,
            direction,
            is_move,
        },
        LogicalPlan::CloseCursor(target) => PhysicalPlan::CloseCursor(target),
        LogicalPlan::CreateSchema(p) => PhysicalPlan::CreateSchema(p),
        LogicalPlan::DropSchema(p) => PhysicalPlan::DropSchema(p),
        LogicalPlan::CreateDatabase(p) => PhysicalPlan::CreateDatabase(p),
        LogicalPlan::AlterDatabase(p) => PhysicalPlan::AlterDatabase(p),
        LogicalPlan::DropDatabase(p) => PhysicalPlan::DropDatabase(p),
        LogicalPlan::CreateExtension { name } => PhysicalPlan::CreateExtension { name },
        LogicalPlan::CreateSequence(p) => PhysicalPlan::CreateSequence(p),
        LogicalPlan::AlterSequence(p) => PhysicalPlan::AlterSequence(p),
        LogicalPlan::DropSequence(p) => PhysicalPlan::DropSequence(p),
        LogicalPlan::CreateIndex(p) => PhysicalPlan::CreateIndex(p),
        LogicalPlan::DropIndex(p) => PhysicalPlan::DropIndex(p),
        LogicalPlan::SetOperation(p) => PhysicalPlan::SetOperation(lower_set_op(p)),
    }
}

/// Lower a set operation: its branches to operator pipelines, and the CTEs it computes once.
fn lower_set_op(p: SetOpPlan) -> PhysicalSetOp {
    PhysicalSetOp {
        tree: lower_set_tree(p.tree),
        columns: p.columns,
        column_types: p.column_types,
        order_by: p.order_by,
        limit: p.limit,
        run_once: p
            .run_once
            .into_iter()
            .map(|def| PhysicalModifyingCte {
                id: def.id,
                plan: plan(*def.plan),
            })
            .collect(),
    }
}

/// Lower a set-operation tree's `SELECT` leaves to operator pipelines.
pub(super) fn lower_set_tree(tree: SetOpTree<SelectPlan>) -> SetOpTree<PhysicalOperator> {
    crate::stack::grow_if_short(|| lower_set_tree_step(tree))
}

/// [`lower_set_tree`], with the stack to go on with.
fn lower_set_tree_step(tree: SetOpTree<SelectPlan>) -> SetOpTree<PhysicalOperator> {
    match tree {
        SetOpTree::Leaf(select) => SetOpTree::Leaf(Box::new(plan_select(*select))),
        SetOpTree::Node {
            op,
            all,
            left,
            right,
        } => SetOpTree::Node {
            op,
            all,
            left: Box::new(lower_set_tree(*left)),
            right: Box::new(lower_set_tree(*right)),
        },
    }
}

/// Lower a `SELECT` into its operator pipeline:
/// `scan → [where] → [aggregate] → [having] → [sort] → project → [limit]`.
///
/// `Sort` is placed below `Project`. For a plain `SELECT` its keys reference
/// source-table columns; for an aggregated `SELECT` they reference the
/// synthesized post-aggregation row (so `Sort` sits above the aggregate).
pub fn plan_select(select: SelectPlan) -> PhysicalOperator {
    crate::stack::grow_if_short(|| plan_select_step(select))
}

/// Wrap `body` in the operators that compute a `WITH`'s recursive CTEs (to a fixpoint) and its CTEs
/// run once (data-modifying ones, and read ones computed once), each bound to its synthetic table
/// before what follows it runs. They are computed in the order the `WITH` declares them, so a CTE
/// reads every one declared before it: one computed once over a recursive CTE runs after it, and a
/// recursive CTE over one computed once after that one. Neighbours of one kind share an operator.
fn wrap_computed_ctes(
    body: PhysicalOperator,
    recursive: Vec<RecursiveCteDef>,
    once: Vec<ModifyingCteDef>,
) -> PhysicalOperator {
    enum Computed {
        Recursive(PhysicalRecursiveCte),
        Once(Box<PhysicalModifyingCte>),
    }
    let mut computed: Vec<(usize, Computed)> = recursive
        .into_iter()
        .map(|def| {
            let cte = PhysicalRecursiveCte {
                id: def.id,
                base: Box::new(plan_select(*def.base)),
                recursive: Box::new(plan_select(*def.recursive)),
                union_all: def.union_all,
            };
            (def.at, Computed::Recursive(cte))
        })
        .chain(once.into_iter().map(|def| {
            let cte = PhysicalModifyingCte {
                id: def.id,
                plan: plan(*def.plan),
            };
            (def.at, Computed::Once(Box::new(cte)))
        }))
        .collect();
    computed.sort_by_key(|(at, _)| *at);
    // From the last declared outwards, each run of one kind wraps what follows it.
    let mut op = body;
    while let Some((_, last)) = computed.pop() {
        match last {
            Computed::Recursive(cte) => {
                let mut ctes = vec![cte];
                while let Some((_, Computed::Recursive(_))) = computed.last() {
                    if let Some((_, Computed::Recursive(cte))) = computed.pop() {
                        ctes.push(cte);
                    }
                }
                ctes.reverse();
                op = PhysicalOperator::WithRecursive {
                    ctes,
                    body: Box::new(op),
                };
            },
            Computed::Once(cte) => {
                let mut ctes = vec![*cte];
                while let Some((_, Computed::Once(_))) = computed.last() {
                    if let Some((_, Computed::Once(cte))) = computed.pop() {
                        ctes.push(*cte);
                    }
                }
                ctes.reverse();
                op = PhysicalOperator::WithModifying {
                    ctes,
                    body: Box::new(op),
                };
            },
        }
    }
    op
}

/// Drop each sort key that is a plain column an earlier key already sorts by.
fn dedupe_column_sort_keys(keys: &mut Vec<OrderByKey>) {
    let mut seen = std::collections::HashSet::new();
    keys.retain(|key| match key.expr.kind {
        TypedExprKind::Column(column) => seen.insert(column),
        _ => true,
    });
}

/// [`plan_select`], with the stack to go on with.
#[allow(
    clippy::too_many_lines,
    reason = "flat clause-by-clause pipeline assembly; length tracks the operator set, not branching"
)]
fn plan_select_step(select: SelectPlan) -> PhysicalOperator {
    // Constant-fold the clause expressions first: `WHERE 1=1 AND p` → `WHERE p`, a constant
    // predicate collapses, etc. — so every later step (vector-knn detection, lowering) sees the
    // simplified form.
    let mut select = fold::fold_select(select);
    // A sort key that repeats an earlier one's column can never order two rows the earlier one
    // left equal, so only the first of them is kept: `ORDER BY a, a, ...` sorts by `a` once,
    // instead of holding the column once per repeat for every row it sorts.
    dedupe_column_sort_keys(&mut select.order_by);
    // A `WHERE` that folds to `false` or to NULL is true of no row, whatever the FROM clause holds:
    // nothing of it is scanned or joined (a cross join of large tables under `WHERE false` would
    // otherwise be built in full only to be thrown away), and the clauses above it see an empty
    // input, which is what they would see anyway. Decided here, before any clause is consumed.
    let never_true = select.filter.as_ref().is_some_and(|filter| {
        matches!(
            filter.kind,
            TypedExprKind::Literal(ast::Value::Bool(false) | ast::Value::Null)
        )
    });
    // `ORDER BY col <=> q LIMIT k` over a plain single-table scan lowers to a `VectorKnn`,
    // replacing the Sort+scan: the executor uses an HNSW index when one is declared, else an exact
    // scan. Detected up front, before the clause fields are consumed below.
    // `FETCH FIRST n ROWS WITH TIES` is applied by the `Sort` operator (it needs
    // the ORDER BY keys to find the trailing peers), so suppress the vector-knn rewrite — which would
    // replace the `Sort` — when a tie cap is present, and capture the cap before the fields are
    // consumed. The analyzer guarantees an ORDER BY exists, so the `Sort` branch below is taken.
    let ties_cap = if select.limit_with_ties {
        select.limit.map(|count| TiesLimit {
            offset: select.offset.unwrap_or(0),
            count,
        })
    } else {
        None
    };
    let has_ties = ties_cap.is_some();
    // Limit-aware top-N cap for the `Sort`, captured before any clause
    // field is consumed below — it inspects `limit`/`offset`/`distinct`/`distinct_on`/`projection`.
    let top_n_hint = top_n_cap(&select);
    // Limit-aware top-N cap for a ranking `Window`, likewise captured
    // before `windows`/`order_by` are consumed.
    let window_top_n_hint = window_top_n_cap(&select);
    let vector_knn = if has_ties {
        None
    } else {
        vector_knn_plan(&select)
    };
    // Recursive CTEs are lowered separately and wrapped around the finished body below.
    let recursive_ctes = select.recursive_ctes;
    // Data-modifying CTEs are likewise wrapped around the finished body below.
    let modifying_ctes = select.modifying_ctes;
    // `FOR UPDATE` / `FOR SHARE`: capture the lock target before the table/predicate are
    // consumed below, so the finished pipeline can be wrapped in a `LockRows` that locks each matched
    // base row. The analyzer only sets `row_lock` for the simple single-table shape.
    let row_lock = select.row_lock;
    let lock_table = select.table.clone();
    let lock_tables = std::mem::take(&mut select.lock_tables);
    let lock_predicate = select.filter.clone();
    // The lock scan's walk order and row cap, captured before the sort/limit consume them: a
    // `LIMIT n FOR UPDATE` locks only the first `offset + n` lockable rows in query order — not
    // every match (locking the whole table would starve every other job-queue worker).
    let lock_order = if row_lock.is_some() {
        select.order_by.clone()
    } else {
        Vec::new()
    };
    let lock_cap = if select.limit_with_ties {
        // WITH TIES extends past the cap by the tie group; lock every match rather than guess.
        None
    } else {
        select
            .limit
            .map(|n| n.saturating_add(select.offset.unwrap_or(0)))
    };
    // Width of the row the running operator produces, tracked so each join can
    // NULL-pad the correct number of left columns for unmatched right rows.
    // The base source is a set operation (`(SELECT ... UNION ...) AS x`), inline `VALUES` rows, a
    // CTE's inlined pipeline, a real table's `SeqScan`, or `OneRow`.
    let values = std::mem::take(&mut select.values);
    let set_op_source = select.set_op_source.take();
    let (mut left_width, mut op) = if never_true {
        // No row of the FROM clause can pass: an empty source as wide as the joined row stands in
        // for every source and join, and the filter itself has nothing left to do.
        let width = select.table.as_ref().map_or(0, |t| t.columns.len())
            + select
                .joins
                .iter()
                .map(|join| join.table.columns.len())
                .sum::<usize>();
        select.from_cte = None;
        select.joins.clear();
        select.filter = None;
        (width, PhysicalOperator::Values { rows: Vec::new() })
    } else if let Some(set_op) = set_op_source {
        // `(SELECT ... UNION ...) AS x` base: lower the set-op tree and run it as a row source,
        // exactly like a top-level set operation. Column count = the set-op's output column count.
        let set_op = *set_op;
        let width = set_op.columns.len();
        (
            width,
            PhysicalOperator::SetOperation(Box::new(lower_set_op(set_op))),
        )
    } else if !values.is_empty() {
        // `(VALUES ...) AS x` base: every row has the same width, so column count = the first row's
        // arity.
        let width = values.first().map_or(0, Vec::len);
        (width, PhysicalOperator::Values { rows: values })
    } else if let Some(cte) = select.from_cte {
        (cte.projection.len(), plan_select(*cte))
    } else {
        let width = select.table.as_ref().map_or(0, |t| t.columns.len());
        let op = match &select.table {
            // An `information_schema` view or a system catalog's view: emit an InfoSchemaScan that
            // produces metadata rows from the engine rather than going to storage. Detected by name
            // and by the synthetic id the view's schema carries, so a scan of a stored catalog table
            // of the same name (a superuser's DML on it) still reads the table.
            Some(table)
                if table.id == super::plan_types::info_schema_table_id()
                    && InfoSchemaView::from_full_name(&table.name).is_some() =>
            {
                InfoSchemaView::from_full_name(&table.name).map_or_else(
                    || PhysicalOperator::SeqScan {
                        table: table.clone(),
                        columns: Vec::new(),
                    },
                    |view| PhysicalOperator::InfoSchemaScan {
                        scope: if select.joins.is_empty() {
                            info_schema_scope(view, select.filter.as_ref())
                        } else {
                            InfoSchemaScope::default()
                        },
                        view,
                    },
                )
            },
            // Prefer an index scan when there are no joins (so the `WHERE` predicate references only
            // this table) and a predicate maps onto a single-column index. The full `WHERE`
            // filter is still applied above (it is never dropped), so the index only narrows the row
            // source — the result multiset is identical to a `SeqScan` + `Filter`.
            Some(table) => {
                // Cost-based plan choice: with ANALYZE stats, prefer the index only when it
                // is estimated cheaper than a sequential scan; without stats, keep the heuristic.
                let scan_stats = select
                    .table_stats
                    .as_ref()
                    .map(|st| crate::executor::cost::ScanStats::new(table, st));
                select
                    .joins
                    .is_empty()
                    .then(|| {
                        select.filter.as_ref().and_then(|f| {
                            try_index_scan(table, &select.indexes, f, scan_stats.as_ref())
                        })
                    })
                    .flatten()
                    .unwrap_or_else(|| PhysicalOperator::SeqScan {
                        table: table.clone(),
                        columns: Vec::new(),
                    })
            },
            None => PhysicalOperator::OneRow,
        };
        (width, op)
    };
    // `TABLESAMPLE` wraps the base source, before the filter — the sampled subset is what the
    // WHERE then narrows, exactly like the reference engine. An inheritance parent's expanded
    // union is sampled as a whole: a per-row Bernoulli draw over the union equals drawing per
    // branch. (The analyzer only lets a sample through on a base table or expanded parent.)
    if let Some(sample) = select.sample.take() {
        op = PhysicalOperator::Sample {
            input: Box::new(op),
            percent: sample.percent,
            seed: sample.seed,
        };
    }
    // Predicate pushdown: when joins follow, push each `WHERE` conjunct that references only
    // the base table's columns down onto the base scan, below the joins, so fewer rows enter the
    // join. Sound only when every join is base-preserving (Inner/Left/Cross): the base columns keep
    // ordinals `[0, base_width)` in the joined row and the base side is never NULL-extended, so a
    // base-only conjunct has the same truth value below or above the joins. A subquery-bearing
    // conjunct is left in place — it may correlate to a joined row, which exists only above the join.
    let base_width = left_width;
    let all_base_preserving = select.joins.iter().all(|j| {
        matches!(
            j.kind,
            ast::JoinKind::Inner | ast::JoinKind::Left | ast::JoinKind::Cross
        )
    });
    // Split `WHERE` into conjuncts up front so both the base scan AND each INNER/CROSS join's right
    // input can pull the single-input conjuncts that belong to them (two-sided predicate pushdown).
    // A subquery-bearing conjunct may correlate to a joined row — which exists only above the join —
    // so it is never pushed.
    let mut remaining: Vec<TypedExpr> = Vec::new();
    if let Some(filter) = select.filter.take() {
        split_conjuncts(filter, &mut remaining);
    }
    add_implied_constants(&mut remaining, &select.joins);
    // Base side: a conjunct over only the base columns is sound to push below every base-preserving
    // join (the base keeps ordinals `[0, base_width)` and is never NULL-extended).
    if !select.joins.is_empty() && all_base_preserving {
        let (pushable, keep): (Vec<TypedExpr>, Vec<TypedExpr>) =
            std::mem::take(&mut remaining).into_iter().partition(|c| {
                !crate::executor::ops::contains_subquery(c)
                    && matches!(column_side(c, base_width), Side::Left)
            });
        if let Some(pushed) = rebuild_and(pushable) {
            // The pushed conjuncts may map onto one of the base table's indexes: narrow the
            // scan with it, keeping the full conjunct set as the filter above (the index only
            // narrows the row source, exactly as in the single-table case).
            op = index_narrowed(op, &select.indexes, select.table_stats.as_ref(), &pushed);
            op = PhysicalOperator::Filter {
                input: Box::new(op),
                predicate: pushed,
            };
        }
        remaining = keep;
    }
    // Left-deep join chain. Equi-joins lower to a hash join; anything else
    // falls back to a nested-loop join.
    // Join kinds captured up front so the right-side pushdown below can see whether a DOWNSTREAM
    // join null-extends the table it would push a filter onto.
    let join_kinds: Vec<ast::JoinKind> = select.joins.iter().map(|j| j.kind).collect();
    for (i, join) in select.joins.into_iter().enumerate() {
        let right_width = join.table.columns.len();
        // A LATERAL join input is re-executed per left row (its subquery correlates to the left), so
        // it lowers to a dependent `LateralJoin` rather than a materialized join. One that reads
        // no enclosing row and calls nothing volatile gives the same rows for every left row (a
        // function in `FROM` is lateral by definition), so it joins like any derived input: an
        // equality join over two of them is a hash join, not a loop over every pair. A
        // non-lateral derived input lowers to its inlined subquery pipeline; a named table to a
        // sequential scan.
        if join.lateral && join.input_cte.as_deref().is_none_or(lateral_input_reruns) {
            // A lateral join input is always a derived table, so it always carries an inlined plan;
            // fall back defensively to a one-row source rather than panicking if that ever changes.
            let right = join
                .input_cte
                .map_or(PhysicalOperator::OneRow, |cte| plan_select(*cte));
            op = PhysicalOperator::LateralJoin {
                left: Box::new(op),
                right: Box::new(right),
                predicate: join.on,
                kind: join.kind,
                right_width,
            };
            left_width += right_width;
            continue;
        }
        let mut right = match join.input_cte {
            Some(cte) => plan_select(*cte),
            None => PhysicalOperator::SeqScan {
                table: join.table,
                columns: Vec::new(),
            },
        };
        // Right side: standard two-sided predicate pushdown. A `WHERE`
        // conjunct over only THIS join's right table is sound to push onto the right input when the
        // right side is never NULL-extended, so filtering it before the join cannot change the
        // result — and it shrinks the join's input (the un-pushed form kept `b.id<n` above the join
        // and blew the intermediate up to N×M). Two null-extension hazards forbid it: (1) THIS join
        // is LEFT/RIGHT/FULL — its own right side is null-extended; (2) a DOWNSTREAM RIGHT/FULL join
        // null-extends the whole accumulated left, which by then INCLUDES this right table, so the
        // conjunct must run above that outer join. Remap the conjunct's ordinals from the joined-row
        // space `[left_width, left_width+right_width)` down to the right input's own
        // `[0, right_width)`.
        let downstream_null_extends_left = join_kinds.get(i + 1..).is_some_and(|rest| {
            rest.iter()
                .any(|k| matches!(k, ast::JoinKind::Right | ast::JoinKind::Full))
        });
        if matches!(join.kind, ast::JoinKind::Inner | ast::JoinKind::Cross)
            && !downstream_null_extends_left
        {
            let (pushable, keep): (Vec<TypedExpr>, Vec<TypedExpr>) =
                std::mem::take(&mut remaining).into_iter().partition(|c| {
                    !crate::executor::ops::contains_subquery(c)
                        && matches!(column_side(c, left_width), Side::Right)
                        && matches!(column_side(c, left_width + right_width), Side::Left)
                });
            if let Some(mut pushed) = rebuild_and(pushable) {
                remap_columns(&mut pushed, left_width);
                right = index_narrowed(right, &join.indexes, join.table_stats.as_ref(), &pushed);
                right = PhysicalOperator::Filter {
                    input: Box::new(right),
                    predicate: pushed,
                };
            }
            remaining = keep;
        }
        // A `WHERE` conjunct over the two inputs of an INNER or CROSS join together is that join's
        // own predicate, when no later RIGHT/FULL join null-extends the rows it would remove: inside
        // the join the pairs it rejects are never built, where a Filter above the join has the whole
        // product built first (two tables of twenty thousand rows made four hundred million pairs).
        // A conjunct carrying a subquery stays above, as it may correlate to the joined row.
        let mut on = join.on;
        let mut kind = join.kind;
        if matches!(join.kind, ast::JoinKind::Inner | ast::JoinKind::Cross)
            && !downstream_null_extends_left
        {
            let joined_width = left_width + right_width;
            let (joined, keep): (Vec<TypedExpr>, Vec<TypedExpr>) =
                std::mem::take(&mut remaining).into_iter().partition(|c| {
                    !crate::executor::ops::contains_subquery(c)
                        && matches!(column_side(c, joined_width), Side::Left)
                });
            if !joined.is_empty() {
                let mut conjuncts = Vec::new();
                split_conjuncts(on, &mut conjuncts);
                conjuncts.extend(joined);
                on = rebuild_and(conjuncts).unwrap_or(TypedExpr {
                    kind: TypedExprKind::Literal(ast::Value::Bool(true)),
                    ty: ColumnType::Bool,
                });
                // A cross join with a predicate is an inner join.
                kind = ast::JoinKind::Inner;
            }
            remaining = keep;
        }
        op = build_join(op, right, on, kind, left_width, right_width, join.coalesce);
        left_width += right_width;
    }
    // Whatever `WHERE` conjuncts could not be pushed to a single input (multi-input, subquery, or an
    // outer join's NULL-extended side) apply here, above the joins.
    if let Some(predicate) = rebuild_and(remaining) {
        op = PhysicalOperator::Filter {
            input: Box::new(op),
            predicate,
        };
    }
    // Aggregation folds the (WHERE-filtered) input stream. `GROUP BY` partitions
    // it into groups (one output row each); a bare aggregate is one global
    // group. The output row is `[group keys ++ aggregate results]`.
    if !select.grouping_sets.is_empty() {
        // Route every grouping-sets query here, even when the union of keys is empty
        // (e.g. `GROUPING SETS ((), ())`): the executor seeds a grand-total row per set,
        // so N empty sets correctly yield N rows rather than collapsing to one.
        op = PhysicalOperator::GroupingSetsAggregate {
            input: Box::new(op),
            group_keys: select.group_keys,
            grouping_sets: select.grouping_sets,
            calls: select.aggregates,
        };
    } else if !select.group_keys.is_empty() {
        op = PhysicalOperator::GroupAggregate {
            input: Box::new(op),
            group_keys: select.group_keys,
            calls: select.aggregates,
        };
    } else if !select.aggregates.is_empty() {
        op = PhysicalOperator::ScalarAggregate {
            input: Box::new(op),
            calls: select.aggregates,
        };
    }
    // `HAVING` filters the post-aggregation rows.
    if let Some(predicate) = select.having {
        op = PhysicalOperator::Filter {
            input: Box::new(op),
            predicate,
        };
    }
    // Window functions annotate the (WHERE-filtered, and — when the query aggregates — grouped and
    // HAVING-filtered) rows with appended columns before projection. The operator runs here, ABOVE
    // any aggregate: for a non-aggregated query its input is the filtered scan (columns at their
    // source ordinals); for an aggregated one its input is the post-aggregation row `[group keys ++
    // aggregates]`, which the analyzer rebased the windows' expressions and the projection's
    // window-column references onto. It appends one column per window after the input width.
    if !select.windows.is_empty() {
        op = PhysicalOperator::Window {
            input: Box::new(op),
            windows: select.windows,
            top_n: window_top_n_hint,
        };
    }
    if let Some((table, column_ordinal, query, metric, k, filter)) = vector_knn {
        // Replace the `Sort` (and its scan, and the `WHERE` Filter if any) with a vector-index search
        // returning the k nearest matching rows in distance order; the outer `Limit`/`Project` still
        // apply unchanged. The filter is applied inside the search, so the separately-built
        // `Filter` operator above is discarded along with the scan.
        op = PhysicalOperator::VectorKnn {
            table,
            column_ordinal,
            query,
            metric,
            k,
            filter,
        };
    } else if !select.order_by.is_empty() && !select.sort_after_projection {
        // `FOR UPDATE` / `FOR SHARE` fills its LIMIT from the rows it actually locked: the
        // executor hides a row it could not lock or that changed and no longer matches, and keeps
        // scanning. A capped ordered index scan can't honour that, so it is disqualified below;
        // the Sort+SeqScan path is kept instead.
        let locking = row_lock.is_some();
        if let Some(ordered) =
            try_ordered_index_scan(&op, &select.order_by, &select.indexes, top_n_hint, locking)
        {
            // The ORDER BY is a prefix of a scannable index's key — the ordered scan provides the
            // order and stops at the LIMIT, so the Sort is dropped entirely.
            op = ordered;
        } else {
            // Limit-aware top-N: if a plain LIMIT bounds this sort and nothing
            // between the sort and that LIMIT changes the row count, only the first `offset + limit`
            // rows are ever consumed — let the executor select them without a full O(N log N) sort.
            op = PhysicalOperator::Sort {
                input: Box::new(op),
                keys: std::mem::take(&mut select.order_by),
                limit_ties: ties_cap.clone(),
                top_n: top_n_hint,
            };
        }
    }
    // DISTINCT ON keeps the first source row per key tuple — it must run on the (sorted) source
    // rows, before projection, so its keys see source columns.
    if !select.distinct_on.is_empty() {
        op = PhysicalOperator::DistinctOn {
            input: Box::new(op),
            keys: select.distinct_on,
        };
    }
    // A projection holding a set-returning function expands rows, so it lowers to
    // `ProjectSet` rather than the row-preserving `Project`.
    let has_srf = select
        .projection
        .iter()
        .any(|p| matches!(p.expr.kind, TypedExprKind::SetReturning { .. }));
    op = if has_srf {
        PhysicalOperator::ProjectSet {
            input: Box::new(op),
            columns: select.projection,
            extra_columns: select.extra_columns,
            ordinality: select.ordinality,
        }
    } else {
        PhysicalOperator::Project {
            input: Box::new(op),
            columns: select.projection,
        }
    };
    // A sort whose keys reference the projected output (a set-returning SELECT item — its values
    // exist only after `ProjectSet` expands them) runs here, above the projection. The analyzer
    // rewrote every key to a `Column` of its output position, so they evaluate against these rows.
    if select.sort_after_projection && !select.order_by.is_empty() {
        op = PhysicalOperator::Sort {
            input: Box::new(op),
            keys: std::mem::take(&mut select.order_by),
            limit_ties: ties_cap,
            top_n: top_n_hint,
        };
    }
    // DISTINCT dedupes the projected output rows, so it sits above `Project`
    // (and below `Limit`, which caps the already-deduped stream).
    if select.distinct {
        op = PhysicalOperator::Distinct {
            input: Box::new(op),
        };
    }
    // `LIMIT` and/or `OFFSET` lower to one `Limit` operator. An `OFFSET` with no `LIMIT`
    // uses an unbounded count so it skips the prefix and emits the rest. When a `WITH TIES` cap is
    // present the `Sort` already applied the offset + count (plus the trailing ties), so no separate
    // `Limit` is emitted.
    if !has_ties && (select.limit.is_some() || select.offset.is_some()) {
        op = PhysicalOperator::Limit {
            input: Box::new(op),
            count: select.limit.unwrap_or(u64::MAX),
            offset: select.offset.unwrap_or(0),
        };
    }
    op = wrap_computed_ctes(op, recursive_ctes, modifying_ctes);
    // `FOR UPDATE` / `FOR SHARE`: wrap the finished pipeline so the executor locks every
    // matched base row before producing output. Only set for the validated single-table shape.
    if let Some((mode, skip_locked, nowait)) = row_lock {
        // The ordinary single-table lock targets the base table; an inheritance parent's expanded
        // scan targets the parent plus each kept descendant — one `LockRows` per table, all with
        // the same predicate (a descendant's leading columns are its parent's, so the resolved
        // ordinals line up).
        let targets = if lock_tables.is_empty() {
            lock_table.into_iter().collect()
        } else {
            lock_tables
        };
        for table in targets {
            op = PhysicalOperator::LockRows {
                input: Box::new(op),
                table,
                predicate: lock_predicate.clone(),
                mode,
                skip_locked,
                nowait,
                order_by: lock_order.clone(),
                lock_cap,
            };
        }
    }
    // Projection pushdown: run last, on the finished tree, so a reference from any pipeline
    // layer is visible. A no-op unless the plan is the simple single-table shape — see `pushdown`.
    pushdown::pushdown_projection(&mut op);
    op
}

/// The largest `offset + limit` for which a `Sort` is given a top-N cap
/// Bounds the executor's retained set — beyond it, deep-pagination
/// queries fall back to the ordinary (spill-aware) full sort so the bounded pass never holds an
/// unreasonable number of rows in memory. Comfortably covers real pagination depths.
const TOP_N_CAP_LIMIT: u64 = 65_536;

/// The limit-aware top-N cap for a `Sort`: `Some(offset + limit)` when a
/// plain `LIMIT` bounds the sort's output and nothing between the sort and that `LIMIT` changes the
/// row count, else `None` (a full sort is required).
///
/// Excluded, because the sort must still emit every row: `FETCH … WITH TIES` (handled by the sort's
/// `limit_ties`), a `DISTINCT`/`DISTINCT ON` dedup or a set-returning projection that sits between
/// the sort and the `LIMIT`, an `OFFSET`-only query (no `LIMIT`, so nothing bounds the sort), and an
/// `offset + limit` beyond [`TOP_N_CAP_LIMIT`].
fn top_n_cap(select: &SelectPlan) -> Option<u64> {
    if select.limit_with_ties {
        return None;
    }
    let limit = select.limit?;
    if select.distinct || !select.distinct_on.is_empty() {
        return None;
    }
    let has_srf = select
        .projection
        .iter()
        .any(|p| matches!(p.expr.kind, TypedExprKind::SetReturning { .. }));
    if has_srf {
        return None;
    }
    let m = select.offset.unwrap_or(0).saturating_add(limit);
    (m <= TOP_N_CAP_LIMIT).then_some(m)
}

/// The limit-aware top-N cap for a ranking `Window`:
/// `Some(offset + limit)` when the outer `ORDER BY … LIMIT` provably needs only the first `m` rows
/// in the windows' shared order and the windows are safe to compute over just those rows, else
/// `None` (the full materializing computation).
///
/// Safe only when every window is a **ranking** function (`ROW_NUMBER`/`RANK`/`DENSE_RANK` — whose
/// value at position `k` depends only on rows at positions `≤ k`), over a **single partition** (no
/// `PARTITION BY`), with the **default frame**, all sharing one non-empty `ORDER BY`; and the outer
/// query has a plain bounding `LIMIT` (no `WITH TIES`/`DISTINCT`/set-returning projection) whose
/// `ORDER BY` **equals** that window order — so the first `m` rows by the window order are exactly
/// the first `m` the `LIMIT` selects. Any navigation/aggregate/distribution function, an explicit
/// frame, a partition, or a mismatched order falls back to `None`.
fn window_top_n_cap(select: &SelectPlan) -> Option<u64> {
    use crate::ast::WindowFunc as W;
    if select.limit_with_ties || select.distinct || !select.distinct_on.is_empty() {
        return None;
    }
    // A window over aggregated rows sits ABOVE the GROUP BY / scalar-aggregate stage, not a plain
    // ordered scan, so the top-N-into-window rewrite (which assumes the window reads the sorted input
    // directly) does not apply — compute the window fully.
    if !select.group_keys.is_empty()
        || !select.aggregates.is_empty()
        || !select.grouping_sets.is_empty()
    {
        return None;
    }
    let limit = select.limit?;
    // A set-returning projection expands rows above the window, so the LIMIT no longer bounds it.
    if select
        .projection
        .iter()
        .any(|p| matches!(p.expr.kind, TypedExprKind::SetReturning { .. }))
    {
        return None;
    }
    let (first, rest) = select.windows.split_first()?;
    // Every window: ranking function, no partition, default frame, and the SAME order as the first.
    let ranking_over_one_partition = |w: &crate::planner::WindowExpr| {
        matches!(w.func, W::RowNumber | W::Rank | W::DenseRank)
            && w.partition.is_empty()
            && w.frame.is_none()
    };
    if !ranking_over_one_partition(first) || first.order.is_empty() {
        return None;
    }
    if !rest
        .iter()
        .all(|w| ranking_over_one_partition(w) && w.order == first.order)
    {
        return None;
    }
    // The outer ORDER BY must equal the window order, so the first `m` rows by the window order are
    // exactly the first `m` the outer LIMIT keeps.
    if select.order_by != first.order {
        return None;
    }
    let m = select.offset.unwrap_or(0).saturating_add(limit);
    (m <= TOP_N_CAP_LIMIT).then_some(m)
}

/// Try to lower the base scan of a single (join-free) table to a [`PhysicalOperator::IndexScan`]
/// when `filter` bounds a prefix of an index's key: equality on its leading columns, optionally
/// followed by a range on the next one. A single-column index is the one-column case. Of the
/// usable indexes, the one that bounds the most columns wins (equality before a range, then the
/// most selective). Returns the scan, or `None` to keep the `SeqScan`. The caller always re-applies
/// the full `filter` above, so the returned scan only has to be a *superset* of the qualifying
/// rows, which it is for the value types handled here.
pub(super) fn try_index_scan(
    table: &TableSchema,
    indexes: &[IndexMeta],
    filter: &TypedExpr,
    stats: Option<&crate::executor::cost::ScanStats>,
) -> Option<PhysicalOperator> {
    // Flatten the top-level `AND` chain so each conjunct can be matched independently.
    let mut conjuncts = Vec::new();
    collect_and_conjuncts(filter, &mut conjuncts);

    // First, each index's rank, which needs no statistics (and no key values: those are built
    // only for the indexes weighed below).
    let mut bounded: Vec<(usize, bool, bool)> = Vec::new();
    let mut ranked: Vec<(IndexRank, usize)> = indexes
        .iter()
        .enumerate()
        .filter_map(|(i, index)| Some((index_rank(table, index, &conjuncts, &mut bounded)?, i)))
        .collect();
    // A unique point lookup reads at most one row, so it beats any other candidate (and the DML
    // find path takes only that shape); then the most columns bound by equality, then a range after
    // them, then the most selective, and on a tie an index whose whole key the equalities bound,
    // then a partial index (it holds no more rows than a full one over the same key). So the
    // candidates are weighed best rank first (in index order within a rank, which is index-id
    // order and so the same on every start), and once one is taken nothing of a lower rank can
    // replace it: their implication check and their selectivity, which reads the statistics, are
    // never computed.
    ranked.sort_by_key(|&(rank, _)| std::cmp::Reverse(rank));
    // The selectivity of the conjuncts bounding a key column, shared by the indexes over it.
    let mut column_selectivity: Vec<(usize, f64, f64)> = Vec::new();
    let mut best: Option<IndexCandidate> = None;
    for (rank, i) in ranked {
        if best.as_ref().is_some_and(|(taken, ..)| rank < *taken) {
            break;
        }
        let Some(index) = indexes.get(i) else {
            continue;
        };
        // A partial index holds only the rows its predicate accepts: usable only when the query's
        // conjuncts prove every row they keep is one of those.
        if let Some(predicate) = &index.predicate
            && !super::implication::implies(&conjuncts, predicate)
        {
            continue;
        }
        let Some(shape) = index_shape(table, index, &conjuncts) else {
            continue;
        };
        let selectivity = match stats {
            Some(ctx) => {
                let selectivity =
                    shape_selectivity(&shape, &conjuncts, ctx, &mut column_selectivity);
                // Cost-based gate: only take the index if it is estimated cheaper than scanning
                // the whole table: a barely-selective bound is better served by a sequential scan.
                if !crate::executor::cost::prefers_index_scan(ctx.row_count(), selectivity) {
                    continue;
                }
                selectivity
            },
            // Without stats the bound stays selective enough by assumption.
            None => 1.0,
        };
        let partial = index.predicate.is_some();
        // Equality on every key column: the index holds only rows with exactly these values, so
        // of two candidates that tie (always the case without statistics) it reads no more rows
        // than one whose key the equalities bound only in part (a single-column index on the
        // bound column against a wider index sharing the column).
        let whole = shape.range.is_none() && shape.prefix.len() == shape.parts.len();
        let better = best
            .as_ref()
            .is_none_or(|(r, sel, was_partial, was_whole, _)| {
                shape.rank > *r
                    || (shape.rank == *r
                        && (selectivity < *sel
                            || (selectivity <= *sel
                                && ((whole && !*was_whole)
                                    || (whole == *was_whole && partial && !*was_partial)))))
            });
        if !better {
            continue;
        }

        // A bound on a key prefix covers every key that starts with it (the executor encodes it
        // that way); a range on the next column extends the prefix by that column's bound.
        let prefix = &shape.prefix;
        let side = |bound: Option<(ast::Value, bool)>| match bound {
            Some((value, inclusive)) => {
                let mut key = prefix.clone();
                key.push(value);
                if inclusive {
                    Bound::Included(key)
                } else {
                    Bound::Excluded(key)
                }
            },
            None if prefix.is_empty() => Bound::Unbounded,
            None => Bound::Included(prefix.clone()),
        };
        let (lo_side, hi_side) = shape.range.unwrap_or((None, None));
        let (lo, hi) = (side(lo_side), side(hi_side));
        let scan = PhysicalOperator::IndexScan {
            table: table.clone(),
            index: index.name.clone(),
            lo,
            hi,
            key_columns: shape.parts.len(),
            unique_point: shape.rank.0,
            direction: nusadb_core::engine::ScanDirection::Forward,
            limit: None,
        };
        best = Some((shape.rank, selectivity, partial, whole, scan));
    }
    // A list of keys (`col IN (...)`, `col = a OR col = b`) bounds more of a key than equalities and
    // a range alone can: take it when it bounds more equality columns than the best single range,
    // or when there is no such range, and it reads fewer rows.
    if best.as_ref().is_none_or(|((unique, ..), ..)| !*unique)
        && let Some((columns, selectivity, scan)) =
            best_points_scan(table, indexes, &conjuncts, stats)
        && best.as_ref().is_none_or(|((_, eq_columns, _), sel, ..)| {
            columns > *eq_columns && selectivity <= *sel
        })
    {
        return Some(scan);
    }
    best.map(|(_, _, _, _, scan)| scan)
        .or_else(|| whole_partial_index_scan(table, indexes, &conjuncts, stats))
}

/// A read of a whole partial index whose predicate the `WHERE` implies, when nothing bounds a key
/// of any index: the index holds every row the predicate accepts, NULL keys included, so every row
/// the `WHERE` may keep is among them (`WHERE status = 'pending'` over an index `ON jobs (due_at)
/// WHERE status = 'pending'`). With `stats` it is taken only when the predicate keeps few enough
/// rows that reading them through the index beats the full scan, and of several such indexes the
/// one keeping the fewest; without statistics the first one is taken, as a bound is assumed
/// selective then. Only an index keyed on columns is read this way.
fn whole_partial_index_scan(
    table: &TableSchema,
    indexes: &[IndexMeta],
    conjuncts: &[&TypedExpr],
    stats: Option<&crate::executor::cost::ScanStats>,
) -> Option<PhysicalOperator> {
    let mut best: Option<(f64, &IndexMeta)> = None;
    for meta in indexes {
        let Some(predicate) = &meta.predicate else {
            continue;
        };
        if meta.columns.is_empty() || !super::implication::implies(conjuncts, predicate) {
            continue;
        }
        let selectivity = match stats {
            Some(ctx) => {
                let selectivity: f64 = predicate
                    .iter()
                    .map(|part| crate::executor::cost::selectivity(part, ctx))
                    .product();
                if !crate::executor::cost::prefers_index_scan(ctx.row_count(), selectivity) {
                    continue;
                }
                selectivity
            },
            None => 1.0,
        };
        if best.is_none_or(|(taken, _)| selectivity < taken) {
            best = Some((selectivity, meta));
        }
    }
    let (_, meta) = best?;
    Some(PhysicalOperator::IndexScan {
        table: table.clone(),
        index: meta.name.clone(),
        lo: Bound::Unbounded,
        hi: Bound::Unbounded,
        key_columns: meta.columns.len(),
        unique_point: false,
        direction: nusadb_core::engine::ScanDirection::Forward,
        limit: None,
    })
}

/// With only inner and cross joins, a column the `WHERE` fixes to a constant fixes every column an
/// equality of the `WHERE` or of a join condition makes equal to it: `a.x = 5 AND b.x = a.x` also
/// means `b.x = 5`. Add those conjuncts to `conjuncts`, so the table of each such column can be read
/// through an index on it or filtered before the join. The added conjuncts follow from the others,
/// so the rows are the same. Only columns of exactly one type are linked, so no comparison changes
/// meaning.
fn add_implied_constants(conjuncts: &mut Vec<TypedExpr>, joins: &[JoinPlan]) {
    if joins.is_empty()
        || joins
            .iter()
            .any(|j| j.lateral || !matches!(j.kind, ast::JoinKind::Inner | ast::JoinKind::Cross))
    {
        return;
    }
    let column = |e: &TypedExpr| match e.kind {
        TypedExprKind::Column(c) => Some(c),
        _ => None,
    };
    let mut links: Vec<(usize, usize)> = Vec::new();
    let mut constants: Vec<(usize, TypedExpr)> = Vec::new();
    let mut join_conjuncts: Vec<TypedExpr> = Vec::new();
    for join in joins {
        split_conjuncts(join.on.clone(), &mut join_conjuncts);
    }
    for (i, conjunct) in conjuncts.iter().chain(&join_conjuncts).enumerate() {
        let TypedExprKind::Binary {
            left,
            op: ast::BinaryOp::Eq,
            right,
        } = &conjunct.kind
        else {
            continue;
        };
        if left.ty != right.ty {
            continue;
        }
        match (column(left), column(right)) {
            (Some(a), Some(b)) if a != b => links.push((a, b)),
            (Some(c), None) | (None, Some(c)) if i < conjuncts.len() => {
                let value = if column(left).is_some() { right } else { left };
                if matches!(&value.kind, TypedExprKind::Literal(v) if !matches!(v, ast::Value::Null))
                {
                    constants.push((c, (**value).clone()));
                }
            },
            _ => {},
        }
    }
    if links.is_empty() || constants.is_empty() {
        return;
    }
    // Spread each constant along the links until nothing new is fixed.
    let mut fixed: Vec<(usize, TypedExpr)> = constants.clone();
    let mut grew = true;
    while grew {
        grew = false;
        for &(a, b) in &links {
            for (from, to) in [(a, b), (b, a)] {
                if fixed.iter().any(|(c, _)| *c == to) {
                    continue;
                }
                if let Some((_, value)) = fixed.iter().find(|(c, _)| *c == from) {
                    let value = value.clone();
                    fixed.push((to, value));
                    grew = true;
                }
            }
        }
    }
    for (col, value) in fixed.into_iter().skip(constants.len()) {
        conjuncts.push(TypedExpr {
            kind: TypedExprKind::Binary {
                left: Box::new(TypedExpr {
                    kind: TypedExprKind::Column(col),
                    ty: value.ty,
                }),
                op: ast::BinaryOp::Eq,
                right: Box::new(value),
            },
            ty: ColumnType::Bool,
        });
    }
}

/// The most keys [`best_points_scan`] looks up one by one: past it the list is read as a range or
/// a full scan.
const MAX_INDEX_POINTS: usize = 256;

/// The best [`PhysicalOperator::IndexPoints`] the conjuncts allow over `indexes`, with the number
/// of key columns it bounds and its estimated selectivity: each leading key column is fixed by an
/// equality or by a list of values, at least one by a list. `None` when no index has such a
/// prefix, or (with statistics) when reading the keys one by one is not cheaper than a full scan.
fn best_points_scan(
    table: &TableSchema,
    indexes: &[IndexMeta],
    conjuncts: &[&TypedExpr],
    stats: Option<&crate::executor::cost::ScanStats>,
) -> Option<(usize, f64, PhysicalOperator)> {
    let mut best: Option<(usize, f64, usize, PhysicalOperator)> = None;
    for index in indexes {
        if !index.key_exprs.is_empty() {
            continue;
        }
        if let Some(predicate) = &index.predicate
            && !super::implication::implies(conjuncts, predicate)
        {
            continue;
        }
        let mut sets: Vec<Vec<ast::Value>> = Vec::new();
        let mut selectivity = 1.0_f64;
        let mut listed = false;
        let mut keys = 1_usize;
        for &col in &index.columns {
            let Some(column) = table.columns.get(col) else {
                break;
            };
            let part = KeyPart::Column(col);
            let found = key_part_bounds(conjuncts, &part, stats);
            let (values, share) =
                if let Some(value) = found.eq.and_then(|v| key_value(v, column.ty)) {
                    (vec![value], found.eq_selectivity)
                } else if let Some((values, conjunct)) = listed_values(conjuncts, col, column.ty) {
                    // `= ANY (array)` is estimated as the list of its values, as `IN` is.
                    let share = stats.map_or(1.0, |ctx| {
                        if matches!(conjunct.kind, TypedExprKind::QuantifiedArray { .. }) {
                            crate::executor::cost::selectivity(
                                &values_list(col, column.ty, &values),
                                ctx,
                            )
                        } else {
                            crate::executor::cost::selectivity(conjunct, ctx)
                        }
                    });
                    (values, share)
                } else {
                    break;
                };
            let Some(more) = keys
                .checked_mul(values.len())
                .filter(|&n| n <= MAX_INDEX_POINTS)
            else {
                break;
            };
            listed |= values.len() != 1 || found.eq.is_none();
            keys = more;
            selectivity *= share;
            sets.push(values);
        }
        if !listed || sets.is_empty() {
            continue;
        }
        if let Some(ctx) = stats
            && !crate::executor::cost::prefers_index_scan(ctx.row_count(), selectivity)
        {
            continue;
        }
        let columns = sets.len();
        // The most columns bound, then the fewest rows, then the narrowest key (fewer pages).
        if best.as_ref().is_some_and(|(c, s, width, _)| {
            (*c, -*s, std::cmp::Reverse(*width))
                >= (
                    columns,
                    -selectivity,
                    std::cmp::Reverse(index.columns.len()),
                )
        }) {
            continue;
        }
        let mut points: Vec<Vec<ast::Value>> = vec![Vec::new()];
        for values in &sets {
            points = points
                .into_iter()
                .flat_map(|prefix| {
                    values.iter().map(move |v| {
                        let mut key = prefix.clone();
                        key.push(v.clone());
                        key
                    })
                })
                .collect();
        }
        let scan = PhysicalOperator::IndexPoints {
            table: table.clone(),
            index: index.name.clone(),
            unique: index.unique && columns == index.columns.len(),
            points,
            key_columns: index.columns.len(),
        };
        best = Some((columns, selectivity, index.columns.len(), scan));
    }
    best.map(|(columns, selectivity, _, scan)| (columns, selectivity, scan))
}

/// `col IN (values)` over the table's own row, for estimating the rows a list of keys reads.
fn values_list(col: usize, ty: ColumnType, values: &[ast::Value]) -> TypedExpr {
    TypedExpr {
        kind: TypedExprKind::InList {
            expr: Box::new(TypedExpr {
                kind: TypedExprKind::Column(col),
                ty,
            }),
            list: values
                .iter()
                .map(|value| TypedExpr {
                    kind: TypedExprKind::Literal(value.clone()),
                    ty,
                })
                .collect(),
            negated: false,
            set: None,
        },
        ty: ColumnType::Bool,
    }
}

/// Pushes the elements of the array operand of `col = ANY (array)` onto `out` when it is a constant:
/// an `ARRAY[...]` of literals, an array literal, the `{...}` text of an array cast to an array type
/// (how a bound array parameter, `= ANY ($1)`, arrives), or such an array narrowed to a smaller
/// element type (`'{5,7}'::int[]`). The array is computed as the scan would compute it; `false` for
/// anything else, and when computing it fails (the scan then reports the error as before).
fn array_values(array: &TypedExpr, out: &mut Vec<ast::Value>) -> bool {
    if !constant_array(array) {
        return false;
    }
    match crate::executor::eval::eval(array, &Vec::new()) {
        Ok(ast::Value::Array(items)) => {
            out.extend(items);
            true
        },
        _ => false,
    }
}

/// Whether `expr` is one of the constant array shapes [`array_values`] computes.
fn constant_array(expr: &TypedExpr) -> bool {
    match &expr.kind {
        TypedExprKind::Literal(_) => true,
        TypedExprKind::ArrayLiteral(items) => items
            .iter()
            .all(|item| matches!(item.kind, TypedExprKind::Literal(_))),
        TypedExprKind::Cast(inner, false, false) => {
            matches!(inner.kind, TypedExprKind::Literal(ast::Value::Text(_)))
        },
        TypedExprKind::ScalarFunction {
            func: ast::ScalarFunc::ArrayNarrow,
            args,
        } => match args.as_slice() {
            [array, ty] => constant_array(array) && matches!(ty.kind, TypedExprKind::Literal(_)),
            _ => false,
        },
        _ => false,
    }
}

/// The distinct values a conjunct lists for column `col` (`col IN (a, b)`, `col = ANY (ARRAY[a, b])`
/// or `col = a OR col = b`, either side of each `=`), coerced to the column's type `ty`, in the order written, with the conjunct. A
/// `NULL` in the list matches nothing and is left out. `None` when no conjunct lists the column,
/// or a value cannot be used as an index key.
fn listed_values<'a>(
    conjuncts: &[&'a TypedExpr],
    col: usize,
    ty: ColumnType,
) -> Option<(Vec<ast::Value>, &'a TypedExpr)> {
    let part = KeyPart::Column(col);
    for conjunct in conjuncts {
        let mut literals: Vec<ast::Value> = Vec::new();
        let listed = match &conjunct.kind {
            TypedExprKind::InList {
                expr,
                list,
                negated: false,
                ..
            } if part.is(expr) => list.iter().all(|item| match &item.kind {
                TypedExprKind::Literal(value) => {
                    literals.push(value.clone());
                    true
                },
                _ => false,
            }),
            TypedExprKind::Binary {
                op: ast::BinaryOp::Or,
                ..
            } => {
                let mut found: Vec<&ast::Value> = Vec::new();
                let all = or_equalities(conjunct, &part, &mut found);
                literals.extend(found.into_iter().cloned());
                all
            },
            TypedExprKind::QuantifiedArray {
                expr,
                op: ast::BinaryOp::Eq,
                all: false,
                array,
            } if part.is(expr) => array_values(array, &mut literals),
            _ => false,
        };
        if !listed || literals.is_empty() {
            continue;
        }
        let mut values: Vec<ast::Value> = Vec::new();
        for value in &literals {
            if matches!(value, ast::Value::Null) {
                continue;
            }
            let value = key_value(value, ty)?;
            if !values.contains(&value) {
                values.push(value);
            }
        }
        return Some((values, conjunct));
    }
    None
}

/// Whether `expr` is a chain of `OR`s whose every operand is `part = literal`, pushing each literal.
fn or_equalities<'a>(
    expr: &'a TypedExpr,
    part: &KeyPart<'_>,
    out: &mut Vec<&'a ast::Value>,
) -> bool {
    match &expr.kind {
        TypedExprKind::Binary {
            left,
            op: ast::BinaryOp::Or,
            right,
        } => or_equalities(left, part, out) && or_equalities(right, part, out),
        _ => match part.op_literal(expr) {
            Some((ast::BinaryOp::Eq, value)) => {
                out.push(value);
                true
            },
            _ => false,
        },
    }
}

/// What [`try_index_scan`] ranks an index scan by: whether it is a unique point lookup, how many
/// leading key columns equalities bound, and whether a range bounds the column after them.
type IndexRank = (bool, usize, bool);

/// The rank [`index_shape`] gives `index`, without building its key values, or `None` when the
/// conjuncts bound none of its key. `bounded` remembers, per key column, whether the conjuncts give
/// it an equality the key can hold and a range bound it can hold (`(column, equality, range)`), so
/// indexes over the same column share the work.
fn index_rank(
    table: &TableSchema,
    index: &IndexMeta,
    conjuncts: &[&TypedExpr],
    bounded: &mut Vec<(usize, bool, bool)>,
) -> Option<IndexRank> {
    let part_bounds = |part: &KeyPart<'_>, ty: ColumnType| {
        let found = key_part_bounds(conjuncts, part, None);
        let eq = found.eq.is_some_and(|v| key_value(v, ty).is_some());
        let range = found.lo.is_some_and(|(v, _)| key_value(v, ty).is_some())
            || found.hi.is_some_and(|(v, _)| key_value(v, ty).is_some());
        (eq, range)
    };
    let (mut prefix, mut range, mut parts) = (0_usize, false, 0_usize);
    let mut walking = true;
    if index.key_exprs.is_empty() {
        for &col in &index.columns {
            let Some(column) = table.columns.get(col) else {
                break;
            };
            parts += 1;
            if !walking {
                continue;
            }
            let (eq, ranged) =
                if let Some(&(_, eq, ranged)) = bounded.iter().find(|(c, ..)| *c == col) {
                    (eq, ranged)
                } else {
                    let (eq, ranged) = part_bounds(&KeyPart::Column(col), column.ty);
                    bounded.push((col, eq, ranged));
                    (eq, ranged)
                };
            if eq {
                prefix += 1;
            } else {
                range = ranged;
                walking = false;
            }
        }
    } else {
        for expr in &index.key_exprs {
            parts += 1;
            if !walking {
                continue;
            }
            let (eq, ranged) = part_bounds(&KeyPart::Expr(expr), expr.ty);
            if eq {
                prefix += 1;
            } else {
                range = ranged;
                walking = false;
            }
        }
    }
    if prefix == 0 && !range {
        return None;
    }
    Some((index.unique && !range && prefix == parts, prefix, range))
}

/// The key bounds `conjuncts` put on `index` and the rank they give it (see [`try_index_scan`]),
/// or `None` when they bound none of its key. Needs no statistics.
fn index_shape<'i>(
    table: &TableSchema,
    index: &'i IndexMeta,
    conjuncts: &[&TypedExpr],
) -> Option<IndexShape<'i>> {
    // The key's parts: its columns, or its expressions for an index keyed on expressions.
    let parts: Vec<(KeyPart<'i>, ColumnType)> = if index.key_exprs.is_empty() {
        let mut parts = Vec::with_capacity(index.columns.len());
        for &col in &index.columns {
            let Some(column) = table.columns.get(col) else {
                break;
            };
            parts.push((KeyPart::Column(col), column.ty));
        }
        parts
    } else {
        index
            .key_exprs
            .iter()
            .map(|e| (KeyPart::Expr(e), e.ty))
            .collect()
    };
    let mut prefix: Vec<ast::Value> = Vec::new();
    let mut range: Option<(RangeSide, RangeSide)> = None;
    for (part, ty) in &parts {
        // The index-key encoding is per the key part's type, so a bound value must be coerced to
        // it (e.g. an integer bound on a NUMERIC column), or its bytes would not line up.
        let ty = *ty;
        let found = key_part_bounds(conjuncts, part, None);
        // Equality extends the key prefix; it must coerce exactly to the part's type.
        if let Some(key_val) = found.eq.and_then(|v| key_value(v, ty)) {
            prefix.push(key_val);
            continue;
        }
        // A range on the next column ends the prefix. A side that cannot coerce becomes unbounded
        // (the retained filter removes the extra rows: a superset scan).
        let lo = found
            .lo
            .and_then(|(v, inc)| key_value(v, ty).map(|c| (c, inc)));
        let hi = found
            .hi
            .and_then(|(v, inc)| key_value(v, ty).map(|c| (c, inc)));
        if lo.is_some() || hi.is_some() {
            range = Some((lo, hi));
        }
        break;
    }
    if prefix.is_empty() && range.is_none() {
        return None;
    }
    // Equality on every column of a UNIQUE index matches at most one row: the property the
    // reactor-inline point-get gate requires.
    let unique_point = index.unique && range.is_none() && prefix.len() == parts.len();
    Some(IndexShape {
        index,
        rank: (unique_point, prefix.len(), range.is_some()),
        parts,
        prefix,
        range,
    })
}

/// The share of the table a scan of `shape` reads under statistics `ctx`: the equality conjuncts
/// of its prefix columns and the range ones of the column after them (only the conjuncts a scan
/// uses count toward its cost), and for a partial index its predicate's share. `columns` keeps the
/// selectivities of a key column's conjuncts (`(column, equality, range)`), shared by the indexes
/// over it.
fn shape_selectivity(
    shape: &IndexShape<'_>,
    conjuncts: &[&TypedExpr],
    ctx: &crate::executor::cost::ScanStats,
    columns: &mut Vec<(usize, f64, f64)>,
) -> f64 {
    let mut selectivity = 1.0_f64;
    let used = shape.prefix.len() + usize::from(shape.range.is_some());
    for (i, (part, _)) in shape.parts.iter().take(used).enumerate() {
        let (eq, range) = match part {
            KeyPart::Column(col) => {
                if let Some(&(_, eq, range)) = columns.iter().find(|(c, ..)| c == col) {
                    (eq, range)
                } else {
                    let found = key_part_bounds(conjuncts, part, Some(ctx));
                    columns.push((*col, found.eq_selectivity, found.range_selectivity));
                    (found.eq_selectivity, found.range_selectivity)
                }
            },
            KeyPart::Expr(_) => {
                let found = key_part_bounds(conjuncts, part, Some(ctx));
                (found.eq_selectivity, found.range_selectivity)
            },
        };
        selectivity *= if i < shape.prefix.len() { eq } else { range };
    }
    // A partial index holds only its predicate's rows, so a scan of it reads that share of the
    // rows the key bounds select.
    if let Some(predicate) = &shape.index.predicate {
        for conjunct in predicate.iter() {
            selectivity *= crate::executor::cost::selectivity(conjunct, ctx);
        }
    }
    selectivity
}

/// An index [`try_index_scan`] could scan for the query, before its cost is weighed: the index, its
/// rank (a unique point, the equality-bound key columns, a range after them), its key parts, and
/// the equality prefix and range the query bounds them by.
struct IndexShape<'i> {
    index: &'i IndexMeta,
    rank: IndexRank,
    parts: Vec<(KeyPart<'i>, ColumnType)>,
    prefix: Vec<ast::Value>,
    range: Option<(RangeSide, RangeSide)>,
}

/// An index scan [`try_index_scan`] weighs: its rank (a unique point, the equality-bound key
/// columns, a range after them), its selectivity, whether the index is partial, whether equalities
/// bound its whole key, and the scan.
type IndexCandidate = (IndexRank, f64, bool, bool, PhysicalOperator);

/// One side of a range on an index column: the coerced value and whether it is inclusive.
type RangeSide = Option<(ast::Value, bool)>;

/// The bounds `conjuncts` put on column `col`: an equality value, a lower and an upper range bound
/// (`(value, inclusive)`), and the combined selectivity of the equality conjuncts and of the range
/// conjuncts, so only the ones a scan actually uses count toward its cost.
struct ColumnBounds<'a> {
    eq: Option<&'a ast::Value>,
    lo: Option<(&'a ast::Value, bool)>,
    hi: Option<(&'a ast::Value, bool)>,
    eq_selectivity: f64,
    range_selectivity: f64,
}

/// One part of an index key: a table column, or a key expression of an index keyed on expressions.
enum KeyPart<'a> {
    Column(usize),
    Expr(&'a TypedExpr),
}

impl KeyPart<'_> {
    /// Whether `expr` is this key part: the same column, or the same resolved expression.
    fn is(&self, expr: &TypedExpr) -> bool {
        match self {
            Self::Column(col) => matches!(expr.kind, TypedExprKind::Column(ord) if ord == *col),
            Self::Expr(key) => expr == *key,
        }
    }

    /// A conjunct `part <op> literal` (or `literal <op> part`, flipped) as `(op, literal)`.
    fn op_literal<'e>(&self, conjunct: &'e TypedExpr) -> Option<(ast::BinaryOp, &'e ast::Value)> {
        let TypedExprKind::Binary { left, op, right } = &conjunct.kind else {
            return None;
        };
        match (&left.kind, &right.kind) {
            (_, TypedExprKind::Literal(value)) if self.is(left) => Some((*op, value)),
            (TypedExprKind::Literal(value), _) if self.is(right) => {
                Some((flip_comparison(*op)?, value))
            },
            _ => None,
        }
    }
}

fn key_part_bounds<'a>(
    conjuncts: &[&'a TypedExpr],
    part: &KeyPart<'_>,
    stats: Option<&crate::executor::cost::ScanStats>,
) -> ColumnBounds<'a> {
    let mut found = ColumnBounds {
        eq: None,
        lo: None,
        hi: None,
        eq_selectivity: 1.0,
        range_selectivity: 1.0,
    };
    for conjunct in conjuncts {
        // `col BETWEEN low AND high` is exactly `col >= low AND col <= high`, so it drives the
        // index too. `NOT BETWEEN` is not a contiguous range, and a `SYMMETRIC` BETWEEN's bounds
        // may be reversed: both stay in the retained filter.
        if let TypedExprKind::Between {
            expr,
            low,
            high,
            negated: false,
            symmetric: false,
        } = &conjunct.kind
            && part.is(expr)
            && let (TypedExprKind::Literal(low_value), TypedExprKind::Literal(high_value)) =
                (&low.kind, &high.kind)
            && is_index_safe_value(low_value)
            && is_index_safe_value(high_value)
        {
            if let Some(ctx) = stats {
                found.range_selectivity *= crate::executor::cost::selectivity(conjunct, ctx);
            }
            found.lo.get_or_insert((low_value, true));
            found.hi.get_or_insert((high_value, true));
            continue;
        }
        let Some((op, value)) = part.op_literal(conjunct) else {
            continue;
        };
        if !is_index_safe_value(value) {
            continue;
        }
        let conjunct_selectivity =
            stats.map_or(1.0, |ctx| crate::executor::cost::selectivity(conjunct, ctx));
        if op == ast::BinaryOp::Eq {
            found.eq_selectivity *= conjunct_selectivity;
        } else {
            found.range_selectivity *= conjunct_selectivity;
        }
        // Keep the first bound seen on each side; the retained `Filter` removes anything a looser
        // bound lets through, so this is correctness-safe (just less selective).
        match op {
            ast::BinaryOp::Eq => {
                found.eq.get_or_insert(value);
            },
            ast::BinaryOp::Gt => {
                found.lo.get_or_insert((value, false));
            },
            ast::BinaryOp::GtEq => {
                found.lo.get_or_insert((value, true));
            },
            ast::BinaryOp::Lt => {
                found.hi.get_or_insert((value, false));
            },
            ast::BinaryOp::LtEq => {
                found.hi.get_or_insert((value, true));
            },
            _ => {},
        }
    }
    found
}

/// A plain table scan narrowed by an index that `predicate` (a conjunct set pushed onto that
/// scan) maps onto; any other operator, or no usable index, comes back unchanged. The caller
/// keeps `predicate` as a filter above, so the index only trims the rows that enter it. With
/// `stats` the index is taken only when estimated cheaper than the full scan, exactly as for a
/// single-table query: a bound that keeps most of the table (`id < huge`) stays a scan.
fn index_narrowed(
    scan: PhysicalOperator,
    indexes: &[IndexMeta],
    stats: Option<&nusadb_core::TableStats>,
    predicate: &TypedExpr,
) -> PhysicalOperator {
    match scan {
        PhysicalOperator::SeqScan { table, columns } => {
            let scan_stats = stats.map(|st| crate::executor::cost::ScanStats::new(&table, st));
            try_index_scan(&table, indexes, predicate, scan_stats.as_ref())
                .unwrap_or(PhysicalOperator::SeqScan { table, columns })
        },
        other => other,
    }
}

/// Sort-elimination: when the query's `ORDER BY … LIMIT` is a prefix of some scannable index's key
/// columns, all in the **same** direction, over `NOT NULL` columns, the index already yields
/// exactly that order. Emit a `LIMIT`-capped ordered scan of it (forward for `ASC`, backward for
/// `DESC`) so the executor stops after `offset + limit` rows, and let the caller drop the `Sort`.
/// Two bases qualify: a plain table scan, and a `WHERE` on the ordering column that the index range
/// already answers exactly (the retained `Filter` then drops nothing the bounds let through, so the
/// cap still yields the right rows). Returns `None` (keep the `Sort`) for any other shape: a join,
/// aggregate or window between the scan and the sort, a `WHERE` the bounds do not answer exactly, a
/// mix of `ASC` and `DESC` keys, a nullable ordering column, no bounding `LIMIT`, a non-column sort
/// key, or no matching index.
fn try_ordered_index_scan(
    op: &PhysicalOperator,
    order_by: &[OrderByKey],
    indexes: &[IndexMeta],
    top_n_cap: Option<u64>,
    locking: bool,
) -> Option<PhysicalOperator> {
    // `FOR UPDATE` / `FOR SHARE` must fill its LIMIT from the rows it locked: the executor hides a
    // row another transaction holds locked (`SKIP LOCKED`) or one that changed after the snapshot
    // and no longer matches, and keeps going. A capped ordered index scan can't do that: the
    // engine stops after `cap` *visible* rows in key order with no notion of locks, so a hidden row
    // inside the cap would drop the result below the LIMIT even though lockable rows remain past
    // it. Keep the Sort+SeqScan path whenever rows are locked; the lock step scans the whole table
    // for its candidates anyway, so the capped scan would save little.
    if locking {
        return None;
    }
    // The already-computed top-N cap is `Some(offset + limit)` only when a plain `LIMIT` (no
    // `WITH TIES`/`DISTINCT`/set-returning projection) bounds the rows — exactly the gate we need.
    let cap = usize::try_from(top_n_cap?).ok()?;
    capped_ordered_index_scan(op, order_by, indexes, cap)
        .or_else(|| prefix_fixed_capped_scan(op, order_by, indexes, cap))
        .or_else(|| try_partial_ordered_scan(op, order_by, indexes))
}

/// The capped ordered read of an index whose leading columns the `WHERE` fixes to one value each,
/// and whose next columns are the `ORDER BY` keys: `WHERE tenant = 1 ORDER BY id LIMIT 10` over an
/// index on `(tenant, id)`. The rows of one prefix lie in the index in key order, so the read stops
/// after `cap` of them instead of reading the whole prefix and sorting it. The first ordering column
/// may also be bounded, on one side or both (`AND id >= 1000`): the bound becomes part of the index
/// range, and the rows in it are still in order, so the read of the next value after a bound
/// (`WHERE tenant = 1 AND service > 'a' ORDER BY service LIMIT 1` over `(tenant, service, at)`) reads
/// one row. An `ORDER BY` key the `WHERE` fixes orders nothing and is left out
/// (`ORDER BY tenant, id`).
///
/// The `WHERE` must be exactly those equalities and at most one lower and one upper bound, each a
/// literal the key part takes as its value ([`key_value`]), so the index range holds exactly the
/// rows the retained `Filter` keeps and stopping at `cap` rows loses none; the ordering columns must
/// be `NOT NULL`, as for any sort served by an index.
fn prefix_fixed_capped_scan(
    op: &PhysicalOperator,
    order_by: &[OrderByKey],
    indexes: &[IndexMeta],
    cap: usize,
) -> Option<PhysicalOperator> {
    let PhysicalOperator::Filter { input, predicate } = op else {
        return None;
    };
    let (PhysicalOperator::SeqScan { table, .. } | PhysicalOperator::IndexScan { table, .. }) =
        input.as_ref()
    else {
        return None;
    };
    let mut conjuncts = Vec::new();
    collect_and_conjuncts(predicate, &mut conjuncts);
    // The equalities first: each fixes one column to a value its key takes.
    let mut fixed: Vec<usize> = Vec::with_capacity(conjuncts.len());
    let mut ranges: Vec<&TypedExpr> = Vec::new();
    for &conjunct in &conjuncts {
        match col_op_literal(conjunct) {
            Some((column, ast::BinaryOp::Eq, value)) => {
                let ty = table.columns.get(column)?.ty;
                if key_value(value, ty).is_none() || fixed.contains(&column) {
                    return None;
                }
                fixed.push(column);
            },
            _ => ranges.push(conjunct),
        }
    }
    // The ordering keys the equalities leave free: one direction, bare `NOT NULL` columns.
    let free: Vec<OrderByKey> = order_by
        .iter()
        .filter(|key| !matches!(key.expr.kind, TypedExprKind::Column(c) if fixed.contains(&c)))
        .cloned()
        .collect();
    let (direction, order_cols) = ordered_scan_keys(table, &free)?;
    // The rest bound the first free ordering column: at most one lower and one upper bound.
    let first = *order_cols.first()?;
    let (lower, upper) = bounds_on(&ranges, first, table.columns.get(first)?.ty)?;
    let k = fixed.len();
    if lower > 1 || upper > 1 || (k == 0 && lower + upper == 0) {
        return None;
    }
    let meta = indexes.iter().find(|meta| {
        meta.predicate.is_none()
            && meta
                .columns
                .get(..k)
                .is_some_and(|lead| lead.iter().all(|c| fixed.contains(c)))
            && meta.columns.get(k..k + order_cols.len()) == Some(&order_cols[..])
    })?;
    let PhysicalOperator::IndexScan {
        table,
        index,
        lo,
        hi,
        key_columns,
        unique_point,
        ..
    } = try_index_scan(table, std::slice::from_ref(meta), predicate, None)?
    else {
        return None;
    };
    // The range must be the fixed prefix, extended on each side by that side's bound if any.
    let side_fits = |side: &Bound<Vec<ast::Value>>, bounded: bool| match side {
        Bound::Included(key) | Bound::Excluded(key) => key.len() == k + usize::from(bounded),
        Bound::Unbounded => k == 0 && !bounded,
    };
    if !side_fits(&lo, lower == 1) || !side_fits(&hi, upper == 1) {
        return None;
    }
    Some(PhysicalOperator::Filter {
        input: Box::new(PhysicalOperator::IndexScan {
            table,
            index,
            lo,
            hi,
            key_columns,
            unique_point,
            direction,
            limit: Some(cap),
        }),
        predicate: predicate.clone(),
    })
}

/// How many lower and upper bounds `conjuncts` put on column `col` of type `ty`, when every one of
/// them is a comparison of `col` with a literal its key takes ([`key_value`]) or a plain
/// `BETWEEN` of two such literals; `None` for any other conjunct.
fn bounds_on(conjuncts: &[&TypedExpr], col: usize, ty: ColumnType) -> Option<(usize, usize)> {
    let (mut lower, mut upper) = (0_usize, 0_usize);
    for conjunct in conjuncts {
        if let TypedExprKind::Between {
            expr,
            low,
            high,
            negated: false,
            symmetric: false,
        } = &conjunct.kind
            && matches!(expr.kind, TypedExprKind::Column(c) if c == col)
        {
            let (TypedExprKind::Literal(low), TypedExprKind::Literal(high)) =
                (&low.kind, &high.kind)
            else {
                return None;
            };
            key_value(low, ty)?;
            key_value(high, ty)?;
            lower += 1;
            upper += 1;
            continue;
        }
        let (column, op, value) = col_op_literal(conjunct)?;
        if column != col {
            return None;
        }
        key_value(value, ty)?;
        match op {
            ast::BinaryOp::Gt | ast::BinaryOp::GtEq => lower += 1,
            ast::BinaryOp::Lt | ast::BinaryOp::LtEq => upper += 1,
            _ => return None,
        }
    }
    Some((lower, upper))
}

/// The capped ordered scans of [`try_ordered_index_scan`]: those whose rows the retained `Filter`
/// keeps all of, so the scan may stop at `cap` rows.
fn capped_ordered_index_scan(
    op: &PhysicalOperator,
    order_by: &[OrderByKey],
    indexes: &[IndexMeta],
    cap: usize,
) -> Option<PhysicalOperator> {
    // Under statistics the cost gate keeps a wide range on a sequential scan, which is right for
    // a full read but not here: the cap bounds the ordered scan to `cap` rows however wide the
    // range, while the scan-and-sort reads everything. So a filtered plain scan is first lifted
    // onto the index of the ordering column, gate aside, and then judged like any other.
    let lifted = if let PhysicalOperator::Filter { input, predicate } = op
        && let PhysicalOperator::SeqScan { table, .. } = input.as_ref()
    {
        let (_, order_col) = ordered_scan_direction(table, order_by)?;
        indexes
            .iter()
            .filter(|meta| meta.columns == [order_col])
            .find_map(|meta| try_index_scan(table, std::slice::from_ref(meta), predicate, None))
            .map(|scan| PhysicalOperator::Filter {
                input: Box::new(scan),
                predicate: predicate.clone(),
            })
    } else {
        None
    };
    let op = lifted.as_ref().unwrap_or(op);
    if let Some(scan) = predicate_only_capped_scan(op, order_by, indexes, cap) {
        return Some(scan);
    }
    // A `WHERE` on the ordering column that the index range already answers exactly: the retained
    // `Filter` drops nothing the bounds let through, so capping the ordered scan at the LIMIT still
    // yields the right rows. Any other shape between the sort and the scan keeps the `Sort`.
    if let PhysicalOperator::Filter { input, predicate } = op
        && let PhysicalOperator::IndexScan {
            table,
            index,
            lo,
            hi,
            key_columns,
            unique_point,
            limit: None,
            ..
        } = input.as_ref()
    {
        let (direction, order_col) = ordered_scan_direction(table, order_by)?;
        let meta = indexes.iter().find(|meta| meta.name == *index)?;
        // The scan below was chosen only for a `WHERE` implying a partial index's predicate;
        // checked again here, as capping it is only right when the index holds every row.
        let mut conjuncts = Vec::new();
        collect_and_conjuncts(predicate, &mut conjuncts);
        if meta.columns != [order_col]
            || meta
                .predicate
                .as_ref()
                .is_some_and(|p| !super::implication::implies(&conjuncts, p))
            || !predicate_is_exactly_the_index_range(
                predicate,
                order_col,
                table,
                meta.predicate.as_deref().unwrap_or_default(),
            )
        {
            return None;
        }
        return Some(PhysicalOperator::Filter {
            input: Box::new(PhysicalOperator::IndexScan {
                table: table.clone(),
                index: index.clone(),
                lo: lo.clone(),
                hi: hi.clone(),
                key_columns: *key_columns,
                unique_point: *unique_point,
                direction,
                limit: Some(cap),
            }),
            predicate: predicate.clone(),
        });
    }
    // A plain `SeqScan` here means nothing (filter/join/aggregate/window) wraps the base scan — the
    // order-by keys refer directly to the base row's columns.
    let PhysicalOperator::SeqScan { table, .. } = op else {
        return None;
    };
    let (direction, order_cols) = ordered_scan_keys(table, order_by)?;
    // A scannable index whose leading key columns are exactly these, in order, provides the order.
    // A partial index holds only some rows, and with no `WHERE` nothing implies its predicate.
    let index = indexes
        .iter()
        .find(|meta| meta.predicate.is_none() && meta.columns.starts_with(&order_cols))?;
    Some(PhysicalOperator::IndexScan {
        table: table.clone(),
        index: index.name.clone(),
        lo: Bound::Unbounded,
        hi: Bound::Unbounded,
        key_columns: index.columns.len(),
        unique_point: false,
        direction,
        limit: Some(cap),
    })
}

/// The capped ordered read of a partial index for a `WHERE` that only repeats its predicate: every
/// row the index holds passes it, so the whole index read in order and capped at the LIMIT yields
/// the right rows, in either direction (`WHERE status = 'pending' ORDER BY due DESC LIMIT n`). The
/// `WHERE` must also imply the whole predicate: one that repeats only some of its conditions keeps
/// rows the index does not hold.
fn predicate_only_capped_scan(
    op: &PhysicalOperator,
    order_by: &[OrderByKey],
    indexes: &[IndexMeta],
    cap: usize,
) -> Option<PhysicalOperator> {
    let PhysicalOperator::Filter { input, predicate } = op else {
        return None;
    };
    // A full scan, or the read of a whole partial index chosen for the same `WHERE`.
    let (PhysicalOperator::SeqScan { table, .. }
    | PhysicalOperator::IndexScan {
        table,
        lo: Bound::Unbounded,
        hi: Bound::Unbounded,
        limit: None,
        ..
    }) = input.as_ref()
    else {
        return None;
    };
    let (direction, order_col) = ordered_scan_direction(table, order_by)?;
    let mut conjuncts = Vec::new();
    collect_and_conjuncts(predicate, &mut conjuncts);
    let meta = indexes.iter().find(|meta| {
        meta.columns == [order_col]
            && meta.predicate.as_ref().is_some_and(|p| {
                conjuncts.iter().all(|c| p.contains(c))
                    && super::implication::implies(&conjuncts, p)
            })
    })?;
    Some(PhysicalOperator::Filter {
        input: Box::new(PhysicalOperator::IndexScan {
            table: table.clone(),
            index: meta.name.clone(),
            lo: Bound::Unbounded,
            hi: Bound::Unbounded,
            key_columns: 1,
            unique_point: false,
            direction,
            limit: Some(cap),
        }),
        predicate: predicate.clone(),
    })
}

/// Sort-elimination through a partial index: a `WHERE` over the base table implies the predicate
/// of a partial index whose leading key columns are the `ORDER BY` keys. The index then holds every
/// row the query can return, in the order asked for, so it is scanned in that order (narrowed by
/// whatever key bounds the `WHERE` gives) under the retained `Filter`, and the `Sort` is dropped.
/// The scan is not capped: the `Filter` may drop rows the index holds (a bound that is not a
/// constant, such as `due_at <= now()`), so the `LIMIT` above ends it instead. Only an ascending
/// order qualifies, because only a forward scan streams and so stops there: a backward one reads
/// its whole range when it opens, which for a large index costs more than the sort it saves (as
/// does any index scan under SERIALIZABLE, which records what it reads).
///
/// That is the claim-queue shape `WHERE status = 'pending' AND due_at <= now() ORDER BY due_at
/// LIMIT n` over an index on `(due_at) WHERE status = 'pending'`. An ordering column may be
/// nullable only when the `WHERE` or the predicate proves it non-NULL: the index places NULL first,
/// while an ascending `ORDER BY` places it last. `None` for any other shape.
fn try_partial_ordered_scan(
    op: &PhysicalOperator,
    order_by: &[OrderByKey],
    indexes: &[IndexMeta],
) -> Option<PhysicalOperator> {
    use nusadb_core::engine::ScanDirection;
    let PhysicalOperator::Filter { input, predicate } = op else {
        return None;
    };
    let (table, current) = match input.as_ref() {
        PhysicalOperator::SeqScan { table, .. } => (table, None),
        PhysicalOperator::IndexScan {
            table,
            index,
            limit: None,
            ..
        } => (table, Some(index)),
        _ => return None,
    };
    let mut order_cols = Vec::with_capacity(order_by.len());
    for key in order_by {
        let TypedExprKind::Column(ordinal) = key.expr.kind else {
            return None;
        };
        if !key.ascending {
            return None;
        }
        order_cols.push(ordinal);
    }
    let mut conjuncts = Vec::new();
    collect_and_conjuncts(predicate, &mut conjuncts);
    let meta = indexes.iter().find(|meta| {
        meta.predicate
            .as_ref()
            .is_some_and(|p| super::implication::implies(&conjuncts, p))
            && meta.columns.starts_with(&order_cols)
            // An index scan already chosen stays unless it is this index.
            && current.is_none_or(|name| *name == meta.name)
    })?;
    let mut known = conjuncts.clone();
    known.extend(meta.predicate.as_deref().unwrap_or_default());
    for &col in &order_cols {
        let column = table.columns.get(col)?;
        if column.nullable {
            let not_null = TypedExpr {
                kind: TypedExprKind::IsNull {
                    expr: Box::new(TypedExpr {
                        kind: TypedExprKind::Column(col),
                        ty: column.ty,
                    }),
                    negated: true,
                },
                ty: ColumnType::Bool,
            };
            if !super::implication::implies(&known, std::slice::from_ref(&not_null)) {
                return None;
            }
        }
    }
    let direction = ScanDirection::Forward;
    let scan = match input.as_ref() {
        PhysicalOperator::IndexScan {
            table,
            index,
            lo,
            hi,
            key_columns,
            unique_point,
            ..
        } => PhysicalOperator::IndexScan {
            table: table.clone(),
            index: index.clone(),
            lo: lo.clone(),
            hi: hi.clone(),
            key_columns: *key_columns,
            unique_point: *unique_point,
            direction,
            limit: None,
        },
        _ => PhysicalOperator::IndexScan {
            table: table.clone(),
            index: meta.name.clone(),
            lo: Bound::Unbounded,
            hi: Bound::Unbounded,
            key_columns: meta.columns.len(),
            unique_point: false,
            direction,
            limit: None,
        },
    };
    Some(PhysicalOperator::Filter {
        input: Box::new(scan),
        predicate: predicate.clone(),
    })
}

/// The scan direction and column ordinals an `ORDER BY` asks of an ordered index scan: every key a
/// bare `NOT NULL` column, all in one direction. `None` for a mix of directions, an expression key,
/// a nullable column (the index's null placement could disagree with the SQL default), or no keys.
fn ordered_scan_keys(
    table: &TableSchema,
    order_by: &[OrderByKey],
) -> Option<(nusadb_core::engine::ScanDirection, Vec<usize>)> {
    use nusadb_core::engine::ScanDirection;
    let ascending = order_by.first()?.ascending;
    let mut order_cols: Vec<usize> = Vec::with_capacity(order_by.len());
    for key in order_by {
        if key.ascending != ascending {
            return None;
        }
        let TypedExprKind::Column(ordinal) = key.expr.kind else {
            return None;
        };
        if table.columns.get(ordinal)?.nullable {
            return None;
        }
        order_cols.push(ordinal);
    }
    if order_cols.is_empty() {
        return None;
    }
    let direction = if ascending {
        ScanDirection::Forward
    } else {
        ScanDirection::Backward
    };
    Some((direction, order_cols))
}

/// [`ordered_scan_keys`] for the single-column case a range index serves: the one ordering column.
fn ordered_scan_direction(
    table: &TableSchema,
    order_by: &[OrderByKey],
) -> Option<(nusadb_core::engine::ScanDirection, usize)> {
    let (direction, cols) = ordered_scan_keys(table, order_by)?;
    match cols[..] {
        [col] => Some((direction, col)),
        _ => None,
    }
}

/// Whether `predicate` is exactly the range an index on `col` was given for it, so a scan capped
/// at the LIMIT still returns the right rows. The index bounds keep only the first lower and the
/// first upper bound they meet and leave every other conjunct to the retained `Filter`, so this
/// accepts precisely the shapes that leave nothing behind: one `BETWEEN`, one equality, or at most
/// one lower and one upper comparison, all on `col`, all with literals the index key can hold.
/// A conjunct identical to one of `holds` (the conjuncts of a partial index's predicate, true for
/// every row the index holds) leaves nothing behind either.
fn predicate_is_exactly_the_index_range(
    predicate: &TypedExpr,
    col: usize,
    table: &TableSchema,
    holds: &[TypedExpr],
) -> bool {
    let Some(col_ty) = table.columns.get(col).map(|c| c.ty) else {
        return false;
    };
    let mut conjuncts = Vec::new();
    collect_and_conjuncts(predicate, &mut conjuncts);
    let (mut lower, mut upper) = (0_usize, 0_usize);
    let mut ranged = false;
    for conjunct in &conjuncts {
        if holds.contains(conjunct) {
            continue;
        }
        ranged = true;
        if let TypedExprKind::Between {
            expr,
            low,
            high,
            negated: false,
            symmetric: false,
        } = &conjunct.kind
            && let TypedExprKind::Column(ord) = expr.kind
            && ord == col
            && let (TypedExprKind::Literal(low_value), TypedExprKind::Literal(high_value)) =
                (&low.kind, &high.kind)
            && key_value(low_value, col_ty).is_some()
            && key_value(high_value, col_ty).is_some()
        {
            lower += 1;
            upper += 1;
            continue;
        }
        let Some((ord, op, value)) = col_op_literal(conjunct) else {
            return false;
        };
        if ord != col || key_value(value, col_ty).is_none() {
            return false;
        }
        match op {
            ast::BinaryOp::Eq => {
                lower += 1;
                upper += 1;
            },
            ast::BinaryOp::Gt | ast::BinaryOp::GtEq => lower += 1,
            ast::BinaryOp::Lt | ast::BinaryOp::LtEq => upper += 1,
            _ => return false,
        }
    }
    ranged && lower <= 1 && upper <= 1
}

/// Flatten a predicate's top-level `AND` chain into its conjuncts (a non-`AND` node is one
/// conjunct). Only the top level is split — an `OR` or any other node stays whole.
fn collect_and_conjuncts<'a>(expr: &'a TypedExpr, out: &mut Vec<&'a TypedExpr>) {
    crate::stack::grow_if_short(move || collect_and_conjuncts_step(expr, out));
}

/// [`collect_and_conjuncts`], with the stack to go on with.
fn collect_and_conjuncts_step<'a>(expr: &'a TypedExpr, out: &mut Vec<&'a TypedExpr>) {
    if let TypedExprKind::Binary {
        left,
        op: ast::BinaryOp::And,
        right,
    } = &expr.kind
    {
        collect_and_conjuncts(left, out);
        collect_and_conjuncts(right, out);
    } else {
        out.push(expr);
    }
}

/// Match a `column <cmp> literal` (or `literal <cmp> column`) comparison, returning the column
/// ordinal, the operator oriented as `column <op> value`, and the literal. `None` for any other
/// shape.
fn col_op_literal(expr: &TypedExpr) -> Option<(usize, ast::BinaryOp, &ast::Value)> {
    let TypedExprKind::Binary { left, op, right } = &expr.kind else {
        return None;
    };
    match (&left.kind, &right.kind) {
        (TypedExprKind::Column(ord), TypedExprKind::Literal(value)) => Some((*ord, *op, value)),
        // `5 = x` is `x = 5`; flipping the operator keeps the column on the left.
        (TypedExprKind::Literal(value), TypedExprKind::Column(ord)) => {
            Some((*ord, flip_comparison(*op)?, value))
        },
        _ => None,
    }
}

/// Mirror a comparison operator so `literal <op> column` becomes `column <flipped> literal`.
/// `None` for non-comparison operators (which cannot drive an index bound).
const fn flip_comparison(op: ast::BinaryOp) -> Option<ast::BinaryOp> {
    Some(match op {
        ast::BinaryOp::Eq => ast::BinaryOp::Eq,
        ast::BinaryOp::Lt => ast::BinaryOp::Gt,
        ast::BinaryOp::LtEq => ast::BinaryOp::GtEq,
        ast::BinaryOp::Gt => ast::BinaryOp::Lt,
        ast::BinaryOp::GtEq => ast::BinaryOp::LtEq,
        _ => return None,
    })
}

/// Whether `value`'s order-preserving index-key bytes compare *exactly* like the value itself, so an
/// index bound built from it neither misses nor mis-orders rows. This is the set whose
/// `encode_index_key` byte-equality matches value-equality and whose byte-order matches value-order.
/// `NUMERIC` qualifies: its key encoding is scale-canonical, so `1.5` and `1.50` produce identical
/// bytes. `Float` is excluded (`-0.0`/`+0.0` encode differently yet compare equal — an equality probe
/// would miss rows), as are the composite/opaque types the encoder rejects. Mirrors the executor's
/// hash-safe set, minus `NULL` (never an equality match).
const fn is_index_safe_value(value: &ast::Value) -> bool {
    matches!(
        value,
        ast::Value::Bool(_)
            | ast::Value::Int(_)
            | ast::Value::Numeric(_)
            | ast::Value::Text(_)
            | ast::Value::Date(_)
            | ast::Value::Time(_)
            | ast::Value::Timestamp(_)
            | ast::Value::TimestampTz(_)
            | ast::Value::Uuid(_)
            | ast::Value::Macaddr(_)
            | ast::Value::Macaddr8(_)
            | ast::Value::Bytes(_)
    )
}

/// The key value a literal compared with a key part of type `ty` stands for: the one rule every
/// index path (a range or point read, a list of keys, an ordered read capped at the `LIMIT`) uses to
/// turn a literal into a key. The literal must be a value whose key bytes compare exactly like the
/// value ([`is_index_safe_value`]) and must convert exactly to the part's type
/// ([`coerce_index_bound`]): an integer literal against a `BIGINT` or `SMALLINT` key is that key's
/// value, as all three share one integer form, and against a `NUMERIC` key it widens exactly.
/// `None` for `NULL` (equal to nothing) and for a literal no key can stand for.
fn key_value(value: &ast::Value, ty: ColumnType) -> Option<ast::Value> {
    if matches!(value, ast::Value::Null) || !is_index_safe_value(value) {
        return None;
    }
    coerce_index_bound(value, ty)
}

/// Coerce a constant index-bound value to the index column's type so its order-preserving encoding
/// matches the stored keys. A `NUMERIC` column accepts any `NUMERIC` bound (the encoding is
/// scale-canonical) and widens an integer bound exactly; any other column accepts only a bound that
/// already encodes as its type. `None` when no exact coercion applies — the caller then drops the
/// bound and lets the retained filter handle the predicate on a sequential scan.
fn coerce_index_bound(value: &ast::Value, target: ColumnType) -> Option<ast::Value> {
    use ast::Value;
    match (value, target.physical()) {
        (Value::Numeric(_), ColumnType::Numeric { .. }) => Some(value.clone()),
        (Value::Int(i), ColumnType::Numeric { .. }) => {
            Some(Value::Numeric(crate::numeric::Decimal::from_i64(*i)))
        },
        (v, col) if crate::executor::row::runtime_type_of(v).physical() == col => {
            Some(value.clone())
        },
        _ => None,
    }
}

/// Detect the `ORDER BY col <=> q LIMIT k` shape over a plain single-table scan that lowers to a
/// [`PhysicalOperator::VectorKnn`]. Returns the indexed column ordinal, the (constant)
/// query-vector expression, and `k`. Conservative: any clause that would change the row set or order
/// (joins, filter, grouping, aggregates, windows, distinct, offset, extra sort keys) disqualifies the
/// query, so the result is exactly the k nearest rows — the same as the Sort+Limit it replaces.
fn vector_knn_plan(
    select: &SelectPlan,
) -> Option<(
    TableSchema,
    usize,
    TypedExpr,
    crate::hnsw::Metric,
    u64,
    Option<TypedExpr>,
)> {
    let table = select.table.as_ref()?;
    // A `WHERE` filter is allowed — it is applied to the k-NN candidates. Everything else
    // that would change the row set or order disqualifies routing.
    if select.from_cte.is_some()
        || !select.joins.is_empty()
        || select.having.is_some()
        || !select.group_keys.is_empty()
        || !select.grouping_sets.is_empty()
        || !select.aggregates.is_empty()
        || !select.windows.is_empty()
        || select.distinct
        || !select.distinct_on.is_empty()
        || !select.recursive_ctes.is_empty()
    {
        return None;
    }
    let k = select.limit?;
    if select.offset.unwrap_or(0) != 0 {
        return None;
    }
    let [key] = select.order_by.as_slice() else {
        return None;
    };
    if !key.ascending {
        return None;
    }
    let TypedExprKind::Binary { left, op, right } = &key.expr.kind else {
        return None;
    };
    // Each vector-distance operator names a different metric, and the query is only answerable from a
    // graph built under that same one — the executor re-checks the declared index against this before
    // it uses it.
    let metric = crate::hnsw::Metric::for_operator(*op)?;
    // One side is the indexed column, the other a constant query vector (each metric is symmetric in
    // its two operands).
    let (ordinal, query) = match (&left.kind, &right.kind) {
        (TypedExprKind::Column(o), _) if is_constant_expr(right) => (*o, (**right).clone()),
        (_, TypedExprKind::Column(o)) if is_constant_expr(left) => (*o, (**left).clone()),
        _ => return None,
    };
    if ordinal >= table.columns.len() {
        return None;
    }
    // A filter carrying a subquery may be correlated to this table's own rows; the exact Sort+Limit
    // pipeline resolves that per row (`eval_correlated`), the post-filter path does not. Leave such
    // queries on the exact path rather than routing them (it is correct, just not index-accelerated).
    if select
        .filter
        .as_ref()
        .is_some_and(crate::executor::ops::contains_subquery)
    {
        return None;
    }
    Some((
        table.clone(),
        ordinal,
        query,
        metric,
        k,
        select.filter.clone(),
    ))
}

/// Whether `expr` is a constant — references no row column — so it can serve as a fixed query vector.
/// Conservative: only literal/cast/unary/binary nodes over constants qualify; anything else (a column,
/// outer column, function, subquery, …) is treated as non-constant, leaving the exact Sort path.
fn is_constant_expr(expr: &TypedExpr) -> bool {
    crate::stack::grow_if_short(move || is_constant_expr_step(expr))
}

/// [`is_constant_expr`], with the stack to go on with.
fn is_constant_expr_step(expr: &TypedExpr) -> bool {
    match &expr.kind {
        TypedExprKind::Literal(_) => true,
        TypedExprKind::Cast(inner, ..) => is_constant_expr(inner),
        TypedExprKind::Unary { expr, .. } => is_constant_expr(expr),
        TypedExprKind::Binary { left, right, .. } => {
            is_constant_expr(left) && is_constant_expr(right)
        },
        _ => false,
    }
}

/// Whether a lateral join input has to run again for each left row: it reads a row of an enclosing
/// query (the left row among them), calls a built-in whose value may differ between calls
/// (`random()`, `nextval`, ...), or returns what a routine or another volatile call makes, which may
/// differ for each left row. One whose `WHERE` alone calls such a function is read once, like a
/// table with a filter: the filter runs on its rows once, not again for every left row.
fn lateral_input_reruns(plan: &SelectPlan) -> bool {
    if crate::executor::ops::plan_has_outer_column(plan) {
        return true;
    }
    if crate::executor::rendered_plan_varies_per_call(&format!("{plan:?}")) {
        return true;
    }
    let outputs = SelectPlan {
        filter: None,
        ..plan.clone()
    };
    let rendered = format!("{outputs:?}");
    crate::executor::rendered_plan_is_volatile(&rendered) || rendered.contains("NusaCall")
}

/// The scope of an `information_schema` scan of `view` under `filter`: the schema and table its
/// top-level `AND` conjuncts compare `table_schema` and `table_name` equal to as text literals.
/// Only `columns` is scoped; any other view reads every row.
fn info_schema_scope(view: InfoSchemaView, filter: Option<&TypedExpr>) -> InfoSchemaScope {
    let mut scope = InfoSchemaScope::default();
    if view != InfoSchemaView::Columns {
        return scope;
    }
    let Some(filter) = filter else {
        return scope;
    };
    let mut conjuncts = Vec::new();
    super::join::split_conjuncts(filter.clone(), &mut conjuncts);
    for conjunct in &conjuncts {
        let TypedExprKind::Binary {
            left,
            op: ast::BinaryOp::Eq,
            right,
        } = &conjunct.kind
        else {
            continue;
        };
        let (column, value) = match (&left.kind, &right.kind) {
            (TypedExprKind::Column(column), TypedExprKind::Literal(ast::Value::Text(value)))
            | (TypedExprKind::Literal(ast::Value::Text(value)), TypedExprKind::Column(column)) => {
                (*column, value)
            },
            _ => continue,
        };
        // `table_schema` and `table_name` of `information_schema.columns`.
        let slot = match column {
            1 => &mut scope.schema,
            2 => &mut scope.table,
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some(value.clone());
        }
    }
    scope
}
