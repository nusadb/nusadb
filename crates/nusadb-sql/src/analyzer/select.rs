//! SELECT analysis: FROM/scope resolution, grouping sets, set operations, projection.
//!
//! Split verbatim out of `analyzer/mod.rs` (ADR 007). Siblings resolve via `use super::*`.
#![allow(clippy::wildcard_imports)]

use super::*;

// === SELECT ===============================================================

/// A resolved `FROM` clause: base source, join chain, and the column scope.
pub(super) struct ResolvedFrom {
    /// Base source table; `None` for a `SELECT` without `FROM` or a CTE base (see `base_cte`).
    table: Option<TableSchema>,
    /// Inlined plan when the base source is a non-recursive CTE. Mutually exclusive with
    /// `table`; its output columns form the base scope.
    base_cte: Option<SelectPlan>,
    /// When the FROM base is an inheritance parent whose scan was expanded over its descendants:
    /// the resolved lock targets (parent first, then the kept descendants) a `FOR UPDATE` /
    /// `FOR SHARE` must cover. Empty for every other base — including a real CTE/view, whose rows
    /// have no single lockable origin.
    expanded_lock_tables: Vec<TableSchema>,
    /// Whether `table` is a real catalog table, as opposed to the synthetic schema a recursive,
    /// modifying or materialized CTE resolves to under its own name. Only a real table's
    /// indexes and statistics may be looked up: a CTE that shadows an indexed table must never
    /// be scanned through that table's index.
    base_is_real_table: bool,
    /// Resolved joins, in order.
    joins: Vec<JoinPlan>,
    /// Column scope `[base cols ++ join0 cols ++ ...]`, indexed by row ordinal.
    scope: Vec<ScopedColumn>,
}

/// Resolve a derived-table FROM base `(SELECT ...) AS x`: analyze the subquery standalone
/// and inline its plan exactly like a non-recursive CTE — its projection becomes the relation's
/// schema. A `LATERAL` derived table cannot be the first FROM item (nothing to its left to reference).
fn resolve_derived_base(
    base: &ast::TableRef,
    subquery: &ast::Select,
    catalog: &dyn Catalog,
) -> Result<(TableSchema, Option<SelectPlan>), Error> {
    // A `LATERAL` derived table cannot be the first FROM item — there is nothing to its left. A
    // table function is implicitly `LATERAL` (the parser marks it) but is allowed first: as the
    // first item it simply references nothing, exactly as `FROM unnest(arr)` does.
    if base.lateral && !is_table_function_ref(base) {
        return Err(Error::InvalidStatement(
            "a LATERAL derived table cannot be the first item in FROM".to_owned(),
        ));
    }
    let plan = apply_ordinality(analyze_select(subquery.clone(), catalog)?, base)?;
    let schema = cte_schema(&base.name, &base.column_aliases, &plan)?;
    Ok((schema, Some(plan)))
}

/// Apply a `FROM ... WITH ORDINALITY` to a freshly-analyzed derived-table plan: require a
/// set-returning projection (the `ProjectSet` that appends the row number) and flag the plan so the
/// planner emits the 1-based `ordinality` column. A no-op when the table has no
/// `WITH ORDINALITY`.
fn apply_ordinality(mut plan: SelectPlan, table: &ast::TableRef) -> Result<SelectPlan, Error> {
    if table.with_ordinality {
        let has_srf = plan
            .projection
            .iter()
            .any(|p| matches!(p.expr.kind, TypedExprKind::SetReturning { .. }));
        if !has_srf {
            return Err(Error::InvalidStatement(
                "WITH ORDINALITY requires a set-returning function (e.g. unnest, generate_series)"
                    .to_owned(),
            ));
        }
        plan.ordinality = true;
    }
    Ok(plan)
}

/// Resolve a `(VALUES (row), ...) AS x` derived table into a [`SelectPlan`] whose source is the inline
/// rows. Every row must have the same arity; each column's type is unified across all rows (numeric
/// widening per `unify_result_ty`, and a bare `NULL` takes the type inferred from the column's other
/// rows). The plan's projection is the identity over the value columns, named `column1`, `column2`,
/// … — [`cte_schema`] then applies any `(a, b)` alias list positionally and qualifies by `name`.
fn analyze_values_table(
    rows: &[Vec<ast::Expr>],
    catalog: &dyn Catalog,
) -> Result<SelectPlan, Error> {
    // The parser guarantees at least one row.
    let ncols = rows.first().map_or(0, Vec::len);
    for row in rows {
        if row.len() != ncols {
            return Err(Error::ArityMismatch {
                context: "VALUES".to_owned(),
                expected: ncols,
                found: row.len(),
            });
        }
    }
    // VALUES cells resolve against an empty scope, and against no enclosing scope either: an
    // enclosing query's columns are reachable through a thread-local, and a cell that reaches one
    // is refused (`hide_outer_scopes` carries the reasoning and what the refusal costs).
    // Pass 1: infer each column's type, deferring a bare NULL (typed in pass 2 once the
    // column type is known from its other rows). Every row has `ncols` cells (checked above), so the
    // per-column accumulator is indexed by `enumerate` ordinal without bounds risk.
    let _no_outer = super::hide_outer_scopes();
    let empty_scope: Vec<ScopedColumn> = Vec::new();
    let mut col_seen: Vec<Option<ColumnType>> = vec![None; ncols];
    for row in rows {
        for (slot, cell) in col_seen.iter_mut().zip(row) {
            match analyze_expr(cell, &empty_scope, catalog, None) {
                Ok(te) => *slot = Some(unify_result_ty(*slot, te.ty, "VALUES column")?),
                Err(Error::AmbiguousNull { .. }) => {},
                Err(e) => return Err(e),
            }
        }
    }
    let col_types: Vec<ColumnType> = col_seen
        .into_iter()
        .enumerate()
        .map(|(j, seen)| {
            seen.ok_or_else(|| Error::AmbiguousNull {
                context: format!("VALUES column {} is entirely NULL; add a cast", j + 1),
            })
        })
        .collect::<Result<_, _>>()?;
    // Pass 2: type every cell against its column type (resolving the deferred NULLs).
    let mut typed_rows: Vec<Vec<TypedExpr>> = Vec::with_capacity(rows.len());
    for row in rows {
        let typed = row
            .iter()
            .zip(&col_types)
            .map(|(cell, &ty)| {
                analyze_expr(cell, &empty_scope, catalog, Some(ty))
                    .map(|te| promote_temporal(te, ty))
            })
            .collect::<Result<_, _>>()?;
        typed_rows.push(typed);
    }
    let projection = col_types
        .iter()
        .enumerate()
        .map(|(j, &ty)| Projection {
            expr: TypedExpr {
                kind: TypedExprKind::Column(j),
                ty,
            },
            name: format!("column{}", j + 1),
        })
        .collect();
    Ok(SelectPlan {
        table: None,
        values: typed_rows,
        set_op_source: None,
        from_cte: None,
        joins: Vec::new(),
        distinct: false,
        distinct_on: Vec::new(),
        projection,
        filter: None,
        order_by: Vec::new(),
        sort_after_projection: false,
        limit: None,
        limit_with_ties: false,
        offset: None,
        group_keys: Vec::new(),
        grouping_sets: Vec::new(),
        windows: Vec::new(),
        having: None,
        aggregates: Vec::new(),
        indexes: Vec::new(),
        table_stats: None,
        approx_scan_rows: None,
        recursive_ctes: Vec::new(),
        modifying_ctes: Vec::new(),
        row_lock: None,
        lock_tables: Vec::new(),
        sample: None,
        ordinality: false,
        extra_columns: Vec::new(),
    })
}

/// Resolve a `(SELECT ... UNION/INTERSECT/EXCEPT ...) AS x` derived table into a [`SelectPlan`] whose
/// source is the set operation. The set-op's output columns (names + types from the leftmost branch)
/// become the relation's columns; the identity projection over them flows through
/// [`cte_schema`], which applies any `(a, b)` alias list positionally and qualifies by `name`.
fn analyze_set_op_table(so: ast::SetOperation, catalog: &dyn Catalog) -> Result<SelectPlan, Error> {
    let set_op = analyze_set_operation(so, catalog)?;
    // The relation's typing is the branches' UNIFIED typing, not the
    // leftmost leaf's — `(SELECT 1 UNION SELECT 2.5) AS x` is a NUMERIC column.
    let types = set_op.column_types.clone();
    let projection = set_op
        .columns
        .iter()
        .zip(&types)
        .enumerate()
        .map(|(j, (name, &ty))| Projection {
            expr: TypedExpr {
                kind: TypedExprKind::Column(j),
                ty,
            },
            name: name.clone(),
        })
        .collect();
    Ok(SelectPlan {
        table: None,
        values: Vec::new(),
        set_op_source: Some(Box::new(set_op)),
        from_cte: None,
        joins: Vec::new(),
        distinct: false,
        distinct_on: Vec::new(),
        projection,
        filter: None,
        order_by: Vec::new(),
        sort_after_projection: false,
        limit: None,
        limit_with_ties: false,
        offset: None,
        group_keys: Vec::new(),
        grouping_sets: Vec::new(),
        windows: Vec::new(),
        having: None,
        aggregates: Vec::new(),
        indexes: Vec::new(),
        table_stats: None,
        approx_scan_rows: None,
        recursive_ctes: Vec::new(),
        modifying_ctes: Vec::new(),
        row_lock: None,
        lock_tables: Vec::new(),
        sample: None,
        ordinality: false,
        extra_columns: Vec::new(),
    })
}

/// Expand a query on an inheritance parent into a `SELECT <cols> FROM ONLY parent UNION ALL SELECT
/// <cols> FROM ONLY d1 UNION ALL ...` over the parent and each descendant, projected to the parent's
/// columns by name (so a descendant's extra columns drop and the order is the parent's). Each branch
/// scans `ONLY` its table, so none is expanded again. The branches are reached through the parent:
/// their privileges are the parent's, which the caller checks, and the parent's row-level security
/// filters every branch. The result is inlined like a derived table, and the caller checks the
/// query's column reads against the parent, so the generated read of every column of the parent's
/// own branch is not checked again.
fn expand_inheritance(
    parent: &TableSchema,
    descendants: &[String],
    branch_filter: Option<&ast::Expr>,
    locks: bool,
    catalog: &dyn Catalog,
) -> Result<SelectPlan, Error> {
    // A branch names a catalog table, and the term of a recursive CTE of the same name must not take
    // it for its working table.
    let catalog = catalog.catalog_for_stored_sql();
    let cols: Vec<String> = parent.columns.iter().map(|c| c.name.clone()).collect();
    let branch = |table: &str| {
        let mut select = inheritance_branch(&cols, table);
        select.filter = branch_filter.cloned();
        ast::SelectBody::Select(Box::new(select))
    };
    // Every branch takes a schema-qualified key (bare = `public`) so a descendant living in another
    // schema resolves to exactly the recorded table, not a search-path lookalike.
    let branches = std::iter::once(branch(&super::qualified_display(
        &parent.schema,
        &parent.name,
    )))
    .chain(descendants.iter().map(|descendant| branch(descendant)))
    .collect();
    let body = union_all_balanced(branches).ok_or_else(|| {
        Error::Internal("an inheritance expansion without its parent's branch".to_owned())
    })?;
    // The branches are reached through the parent, whose privileges the enclosing query checks
    // (per column, against the columns it really reads). The generated branches name their own
    // table and nothing else, so the name-keyed answers of `ViaParent` reach no other reference.
    let via_parent = super::via_parent::ViaParent::new(catalog, parent, descendants);
    let mut plan = super::through_parent(|| {
        analyze_set_op_table(
            ast::SetOperation {
                with: Vec::new(),
                body,
                order_by: Vec::new(),
                limit: None,
                limit_param: None,
            },
            &via_parent,
        )
    })?;
    // The parent's row-level security covers every branch's rows. Its policies are analyzed under
    // the plain catalog, so a table a policy reads is checked and filtered as itself. A query that
    // locks the rows (`locks`) takes only those the UPDATE policies grant as well.
    if !catalog.is_superuser() && catalog.rls_enabled(&parent.schema, &parent.name)? {
        let set_op = plan.set_op_source.as_deref_mut().ok_or_else(|| {
            Error::Internal("an inheritance expansion analyzed without its union".to_owned())
        })?;
        add_parent_rls(&mut set_op.tree, parent, locks, catalog)?;
    }
    Ok(plan)
}

/// `branches` joined by `UNION ALL` in their order, as a balanced tree: its depth grows with the
/// logarithm of their number, so a parent with thousands of partitions or children is analyzed,
/// planned and read without nesting once per branch, which would need far more stack than a
/// statement runs on. `None` when there is no branch.
fn union_all_balanced(mut branches: Vec<ast::SelectBody>) -> Option<ast::SelectBody> {
    while branches.len() > 1 {
        let mut paired = Vec::with_capacity(branches.len().div_ceil(2));
        let mut each = branches.into_iter();
        while let Some(left) = each.next() {
            paired.push(match each.next() {
                Some(right) => ast::SelectBody::SetOp {
                    op: ast::SetOp::Union,
                    all: true,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                None => left,
            });
        }
        branches = paired;
    }
    branches.pop()
}

/// AND the parent's `SELECT` policies into the `WHERE` of every branch of its expansion. A branch
/// reads one table whose columns include the parent's, so a policy written against the parent
/// resolves against the branch's row, under the parent's name.
fn add_parent_rls(
    tree: &mut SetOpTree<SelectPlan>,
    parent: &TableSchema,
    locks: bool,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    crate::stack::grow_if_short(move || add_parent_rls_step(tree, parent, locks, catalog))
}

/// [`add_parent_rls`], with the stack to go on with.
fn add_parent_rls_step(
    tree: &mut SetOpTree<SelectPlan>,
    parent: &TableSchema,
    locks: bool,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    match tree {
        SetOpTree::Leaf(branch) => {
            let table = branch.table.as_ref().ok_or_else(|| {
                Error::Internal("an inheritance branch analyzed without its table".to_owned())
            })?;
            let scope = super::base_scope(table, &parent.name, catalog, false)?;
            let policy = build_rls_read_predicate(parent, &scope, locks, catalog)?;
            branch.filter = Some(super::security_barrier(policy, branch.filter.take())?);
            Ok(())
        },
        SetOpTree::Node { left, right, .. } => {
            add_parent_rls(left, parent, locks, catalog)?;
            add_parent_rls(right, parent, locks, catalog)
        },
    }
}

/// The conjuncts of `filter` (the query's `WHERE`) that each branch of an inheritance expansion can
/// apply to its own table: a column of `parent` compared with a constant or another of its columns,
/// tested with `IN` against constants, `BETWEEN` constants, or `IS [NOT] NULL`. Such a conjunct
/// reads only the row, raises no error the full `WHERE` would not, and calls nothing, so repeating
/// it below the union keeps the result while letting a branch use an index (the caller leaves out a
/// sampled or joined parent, where filtering earlier would change which rows reach the rest).
/// `qualifier` is the name the query gives the parent; references through it become bare column
/// names in the branch.
fn branch_filter(
    filter: Option<&ast::Expr>,
    qualifier: &str,
    parent: &TableSchema,
) -> Option<ast::Expr> {
    fn conjuncts<'e>(expr: &'e ast::Expr, out: &mut Vec<&'e ast::Expr>) {
        crate::stack::grow_if_short(move || conjuncts_step(expr, out));
    }

    /// [`conjuncts`], with the stack to go on with.
    fn conjuncts_step<'e>(expr: &'e ast::Expr, out: &mut Vec<&'e ast::Expr>) {
        if let ast::Expr::Binary {
            left,
            op: ast::BinaryOp::And,
            right,
        } = expr
        {
            conjuncts(left, out);
            conjuncts(right, out);
        } else {
            out.push(expr);
        }
    }
    let column = |expr: &ast::Expr| -> Option<ast::Expr> {
        let name = match expr {
            ast::Expr::Column(name) => name,
            ast::Expr::QualifiedColumn { table, column } if table == qualifier => column,
            _ => return None,
        };
        parent
            .columns
            .iter()
            .any(|c| &c.name == name)
            .then(|| ast::Expr::Column(name.clone()))
    };
    let constant = |expr: &ast::Expr| -> bool {
        match expr {
            ast::Expr::Literal(_) | ast::Expr::Parameter(_) => true,
            ast::Expr::Cast { expr, .. } | ast::Expr::Unary { expr, .. } => {
                matches!(**expr, ast::Expr::Literal(_) | ast::Expr::Parameter(_))
            },
            _ => false,
        }
    };
    let operand = |expr: &ast::Expr| -> Option<ast::Expr> {
        column(expr).or_else(|| constant(expr).then(|| expr.clone()))
    };
    let mut parts = Vec::new();
    conjuncts(filter?, &mut parts);
    parts
        .into_iter()
        .filter_map(|part| match part {
            ast::Expr::Binary { left, op, right }
                if matches!(
                    op,
                    ast::BinaryOp::Eq
                        | ast::BinaryOp::NotEq
                        | ast::BinaryOp::Lt
                        | ast::BinaryOp::LtEq
                        | ast::BinaryOp::Gt
                        | ast::BinaryOp::GtEq
                ) =>
            {
                let (l, r) = (operand(left)?, operand(right)?);
                // At least one side reads the row; two constants say nothing about it.
                (matches!(l, ast::Expr::Column(_)) || matches!(r, ast::Expr::Column(_))).then(
                    || ast::Expr::Binary {
                        left: Box::new(l),
                        op: *op,
                        right: Box::new(r),
                    },
                )
            },
            ast::Expr::InList {
                expr,
                list,
                negated,
            } if list.iter().all(constant) => Some(ast::Expr::InList {
                expr: Box::new(column(expr)?),
                list: list.clone(),
                negated: *negated,
            }),
            ast::Expr::Between {
                expr,
                low,
                high,
                negated,
                symmetric,
            } if constant(low) && constant(high) => Some(ast::Expr::Between {
                expr: Box::new(column(expr)?),
                low: low.clone(),
                high: high.clone(),
                negated: *negated,
                symmetric: *symmetric,
            }),
            ast::Expr::IsNull { expr, negated } => Some(ast::Expr::IsNull {
                expr: Box::new(column(expr)?),
                negated: *negated,
            }),
            _ => None,
        })
        .reduce(|acc, next| ast::Expr::Binary {
            left: Box::new(acc),
            op: ast::BinaryOp::And,
            right: Box::new(next),
        })
}

/// One `SELECT col1, col2, ... FROM ONLY <table>` branch of an inheritance-expansion union. `table`
/// is a schema-qualified edge key (bare = `public`), split back into an explicit qualifier so the
/// branch reads exactly the recorded table.
fn inheritance_branch(cols: &[String], table: &str) -> ast::Select {
    // A bare key is a `public` table: name the schema, so the branch reads the recorded table and
    // not a lookalike the session's search path would reach first.
    let (schema, name) = super::split_qualified(table);
    let schema = Some(schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA));
    ast::Select {
        with: Vec::new(),
        distinct: None,
        projection: cols
            .iter()
            .map(|c| ast::SelectItem::Expr {
                expr: ast::Expr::Column(c.clone()),
                alias: None,
            })
            .collect(),
        from: Some(ast::FromClause {
            base: ast::TableRef {
                schema: schema.map(str::to_owned),
                name: name.to_owned(),
                alias: None,
                subquery: None,
                values: None,
                set_op: None,
                lateral: false,
                column_aliases: Vec::new(),
                with_ordinality: false,
                only: true,
                sample: None,
            },
            joins: Vec::new(),
        }),
        filter: None,
        group_by: ast::GroupBy::Expressions(Vec::new()),
        having: None,
        order_by: Vec::new(),
        limit: None,
        limit_with_ties: false,
        offset: None,
        limit_param: None,
        offset_param: None,
        lock: None,
    }
}

/// The descendants of a partitioned parent to keep in its scan expansion, given the query's `WHERE`.
/// If `parent` is a partitioned parent and the filter constrains its key column with constants, the
/// partitions whose bound provably cannot match are dropped; every other descendant is kept. A
/// non-partitioned parent (plain `INHERITS`), an absent filter, or no key constraints keep all
/// descendants. A dropped partition's own sub-partition subtree drops with it — every row in a
/// sub-partition satisfies its ancestor's bound (the bound chain is enforced on insert/attach), so a
/// bound that provably matches nothing excludes the whole subtree.
fn prune_partitions(
    parent: &str,
    descendants: &[String],
    filter: Option<&ast::Expr>,
    base_qual: &str,
    catalog: &dyn Catalog,
) -> Result<Vec<String>, Error> {
    let Some(filter) = filter else {
        return Ok(descendants.to_vec());
    };
    let Some(key_cols) = catalog.partition_key_columns(parent)? else {
        return Ok(descendants.to_vec());
    };
    let mut constraints = Vec::new();
    collect_prune_constraints(filter, &key_cols, base_qual, &mut constraints);
    if constraints.is_empty() {
        return Ok(descendants.to_vec());
    }
    let mut dropped = catalog.partitions_to_prune(parent, &constraints)?;
    if dropped.is_empty() {
        return Ok(descendants.to_vec());
    }
    // Expand each dropped partition to its whole subtree (a pruned mid-level parent takes its
    // sub-partitions with it).
    let mut index = 0;
    while let Some(name) = dropped.get(index).cloned() {
        for sub in catalog.inheritance_descendants(&name)? {
            if !dropped.contains(&sub) {
                dropped.push(sub);
            }
        }
        index += 1;
    }
    Ok(descendants
        .iter()
        .filter(|d| !dropped.contains(d))
        .cloned()
        .collect())
}

/// Collect `key <op> constant` constraints from the top-level `AND`-conjoined predicates of `filter`,
/// each tagged with which key column (by index in `key_cols`) it constrains. Only bare comparisons of
/// a partition-key column — referenced unqualified or qualified by `base_qual` — against a constant
/// literal are collected; anything else (an `OR`, a function, a non-key column, a non-constant
/// operand) contributes nothing. This is deliberately conservative: a partition is pruned only when a
/// collected constraint provably excludes it.
fn collect_prune_constraints(
    filter: &ast::Expr,
    key_cols: &[String],
    base_qual: &str,
    out: &mut Vec<crate::PruneConstraint>,
) {
    crate::stack::grow_if_short(move || {
        collect_prune_constraints_step(filter, key_cols, base_qual, out);
    });
}

/// [`collect_prune_constraints`], with the stack to go on with.
fn collect_prune_constraints_step(
    filter: &ast::Expr,
    key_cols: &[String],
    base_qual: &str,
    out: &mut Vec<crate::PruneConstraint>,
) {
    match filter {
        ast::Expr::Binary {
            left,
            op: ast::BinaryOp::And,
            right,
        } => {
            collect_prune_constraints(left, key_cols, base_qual, out);
            collect_prune_constraints(right, key_cols, base_qual, out);
        },
        ast::Expr::Binary { left, op, right } => {
            if let Some(c) = key_constraint(left, *op, right, key_cols, base_qual) {
                out.push(c);
            }
        },
        // A plain `key BETWEEN low AND high` is `key >= low AND key <= high`. `NOT BETWEEN` and the
        // `SYMMETRIC` form (bounds in either order) are left alone — no static prune.
        ast::Expr::Between {
            expr,
            low,
            high,
            negated: false,
            symmetric: false,
        } => {
            if let Some(key_index) = key_column_index(expr, key_cols, base_qual) {
                if let Some(value) = prune_const(low) {
                    out.push(crate::PruneConstraint {
                        key_index,
                        op: crate::PruneOp::GtEq,
                        value,
                    });
                }
                if let Some(value) = prune_const(high) {
                    out.push(crate::PruneConstraint {
                        key_index,
                        op: crate::PruneOp::LtEq,
                        value,
                    });
                }
            }
        },
        _ => {},
    }
}

/// Build a [`PruneConstraint`] from a single comparison, oriented so the key is on the left. Returns
/// `None` unless exactly one side is a key column and the other is a constant literal, and the
/// operator is a prunable comparison.
fn key_constraint(
    left: &ast::Expr,
    op: ast::BinaryOp,
    right: &ast::Expr,
    key_cols: &[String],
    base_qual: &str,
) -> Option<crate::PruneConstraint> {
    let prune_op = to_prune_op(op)?;
    // Try `key <op> const` (key on the left), then `const <op> key` (flip the operator). The first
    // side that is a key column decides; if its counterpart is not a constant there is no constraint.
    for (key_side, const_side, flipped) in [(left, right, false), (right, left, true)] {
        if let Some(key_index) = key_column_index(key_side, key_cols, base_qual) {
            return prune_const(const_side).map(|value| crate::PruneConstraint {
                key_index,
                op: if flipped {
                    flip_prune_op(prune_op)
                } else {
                    prune_op
                },
                value,
            });
        }
    }
    None
}

/// The index (in `key_cols`) of the partition-key column `expr` references — unqualified `key`, or
/// `qual.key` where `qual` is the base table's effective qualifier (its alias, else its name) — or
/// `None` if `expr` is not one of the key columns.
fn key_column_index(expr: &ast::Expr, key_cols: &[String], base_qual: &str) -> Option<usize> {
    let name = match expr {
        ast::Expr::Column(name) => name.as_str(),
        ast::Expr::QualifiedColumn { table, column } if table == base_qual => column.as_str(),
        _ => return None,
    };
    key_cols.iter().position(|c| c == name)
}

/// A constant literal usable as a prune bound: a literal, or a negated numeric literal. `NULL` yields
/// `None` (a `= NULL` predicate matches nothing but is handled by the ordinary filter, not pruning).
fn prune_const(expr: &ast::Expr) -> Option<ast::Value> {
    crate::stack::grow_if_short(move || prune_const_step(expr))
}

/// [`prune_const`], with the stack to go on with.
fn prune_const_step(expr: &ast::Expr) -> Option<ast::Value> {
    match expr {
        ast::Expr::Literal(ast::Value::Null) => None,
        ast::Expr::Literal(v) => Some(v.clone()),
        ast::Expr::Unary {
            op: ast::UnaryOp::Negate,
            expr,
        } => match prune_const(expr)? {
            ast::Value::Int(n) => Some(ast::Value::Int(-n)),
            ast::Value::Float(f) => Some(ast::Value::Float(-f)),
            ast::Value::Numeric(d) => Some(ast::Value::Numeric(d.neg())),
            _ => None,
        },
        _ => None,
    }
}

/// Map a comparison operator to its prunable form; non-comparisons yield `None`.
const fn to_prune_op(op: ast::BinaryOp) -> Option<crate::PruneOp> {
    match op {
        ast::BinaryOp::Eq => Some(crate::PruneOp::Eq),
        ast::BinaryOp::Lt => Some(crate::PruneOp::Lt),
        ast::BinaryOp::LtEq => Some(crate::PruneOp::LtEq),
        ast::BinaryOp::Gt => Some(crate::PruneOp::Gt),
        ast::BinaryOp::GtEq => Some(crate::PruneOp::GtEq),
        _ => None,
    }
}

/// Flip a comparison so `const op key` becomes `key op' const`.
const fn flip_prune_op(op: crate::PruneOp) -> crate::PruneOp {
    match op {
        crate::PruneOp::Eq => crate::PruneOp::Eq,
        crate::PruneOp::Lt => crate::PruneOp::Gt,
        crate::PruneOp::LtEq => crate::PruneOp::GtEq,
        crate::PruneOp::Gt => crate::PruneOp::Lt,
        crate::PruneOp::GtEq => crate::PruneOp::LtEq,
    }
}

/// Resolve a join input (the right side of a `JOIN`): a derived table `JOIN (SELECT ...) AS x`
/// (analyzed standalone and inlined via `input_cte` like a CTE) or a named
/// catalog table. A `LATERAL` join input is analyzed with `left_scope` pushed as the enclosing scope
/// so its references to columns on its left resolve to `OuterColumn`s; a CTE
/// referenced in a `JOIN` is not yet supported.
/// Whether `table` is a `FROM` table function (`unnest(a)`, `generate_series(...)`, `jsonb_each(x)`,
/// etc.), which the parser desugars to a derived table wrapping a single set-returning projection
/// over no `FROM`. Such a relation is *implicitly* `LATERAL`: its arguments may reference columns
/// from FROM items to its left without the keyword, as the reference engine allows (`FROM t,
/// unnest(t.arr)`). A derived table with a real `FROM`, or one projecting anything else, is not a
/// table function and keeps ordinary (non-lateral) resolution.
fn is_table_function_ref(table: &ast::TableRef) -> bool {
    let Some(subquery) = &table.subquery else {
        return false;
    };
    subquery.from.is_none()
        && matches!(
            subquery.projection.as_slice(),
            [ast::SelectItem::Expr {
                expr: ast::Expr::SetReturning { .. },
                ..
            }]
        )
}

fn resolve_join_input(
    table: &ast::TableRef,
    catalog: &dyn Catalog,
    ctes: &[ResolvedCte],
    left_scope: &[ScopedColumn],
) -> Result<(TableSchema, Option<Box<SelectPlan>>), Error> {
    if let Some(set_op) = &table.set_op {
        // `JOIN (SELECT ... UNION ...) AS x`: inline the set-op plan like a derived-table join input.
        let plan = analyze_set_op_table((**set_op).clone(), catalog)?;
        let schema = cte_schema(&table.name, &table.column_aliases, &plan)?;
        return Ok((schema, Some(Box::new(plan))));
    }
    if let Some(values) = &table.values {
        // `JOIN (VALUES ...) AS x`: inline the rows plan like a derived-table join input.
        let plan = analyze_values_table(values, catalog)?;
        let schema = cte_schema(&table.name, &table.column_aliases, &plan)?;
        return Ok((schema, Some(Box::new(plan))));
    }
    if let Some(subquery) = &table.subquery {
        // For `LATERAL` (which a `FROM` table function carries implicitly — the parser marks it),
        // push the columns to this join's left as the enclosing scope so the subquery body can
        // correlate to them (resolved to `OuterColumn`s the executor binds per left row); the guard
        // pops the scope when this resolution returns.
        let _outer = table.lateral.then(|| push_outer_scope(left_scope));
        let plan = apply_ordinality(analyze_select((**subquery).clone(), catalog)?, table)?;
        let schema = cte_schema(&table.name, &table.column_aliases, &plan)?;
        return Ok((schema, Some(Box::new(plan))));
    }
    // A CTE only shadows an unqualified reference; an explicit schema qualifier always denotes
    // a real base table, never a CTE. A non-recursive CTE referenced in a JOIN is inlined like a
    // derived-table join input (its planned body flows through `input_cte`); the join's alias / column
    // aliases re-qualify it via `cte_schema`, exactly as for `JOIN (SELECT ...) AS x`.
    if table.schema.is_none()
        && let Some(cte) = ctes.iter().find(|c| c.name == table.name)
    {
        return match &cte.source {
            CteSource::Inline(plan) => {
                note_inlined(cte.inline_depth);
                let schema = cte_schema(&table.name, &table.column_aliases, plan)?;
                Ok((schema, Some(Box::new((**plan).clone()))))
            },
            // A materialized (volatile) CTE resolves to its synthetic table just like the FROM base:
            // the executor binds its run-once rows before the body, so this join input scans that
            // table (no inline plan). Positional column aliases rename the exposed columns.
            CteSource::Materialized => Ok((
                synthetic_cte_join_schema(&cte.schema, &table.column_aliases)?,
                None,
            )),
            CteSource::Recursive | CteSource::Modifying => Err(Error::Unsupported(
                "a recursive or data-modifying CTE referenced in a JOIN is not yet supported; \
                 reference it as the FROM base"
                    .to_owned(),
            )),
        };
    }
    // An `information_schema` view or a system catalog joined in is read as `(SELECT * FROM x)`,
    // whose FROM base produces the view's rows; qualified by its alias, or by the view's own name.
    // A plain view joined in is read the same way, so it is checked and inlined as it is as the
    // FROM base: SELECT on the view, its body read as the role the view runs as.
    let info_view =
        crate::planner::InfoSchemaView::from_table_ref(table.schema.as_deref(), &table.name);
    let plain_view = if info_view.is_none()
        && lookup_table_ref(table.schema.as_deref(), &table.name, catalog)?.is_none()
    {
        view_lookup_key(table.schema.as_deref(), &table.name, catalog)?
    } else {
        None
    };
    if table.subquery.is_none()
        && table.values.is_none()
        && (info_view.is_some() || plain_view.is_some())
    {
        let mut base = table.clone();
        base.alias = None;
        base.column_aliases = Vec::new();
        base.lateral = false;
        let select = ast::Select {
            with: Vec::new(),
            distinct: None,
            projection: vec![ast::SelectItem::Wildcard],
            from: Some(ast::FromClause {
                base,
                joins: Vec::new(),
            }),
            filter: None,
            group_by: ast::GroupBy::Expressions(Vec::new()),
            having: None,
            order_by: Vec::new(),
            limit: None,
            limit_with_ties: false,
            offset: None,
            limit_param: None,
            offset_param: None,
            lock: None,
        };
        let plan = analyze_select(select, catalog)?;
        let name = info_view.map_or(table.name.as_str(), |view| view.view_name());
        let schema = cte_schema(name, &table.column_aliases, &plan)?;
        return Ok((schema, Some(Box::new(plan))));
    }
    // The right side of a JOIN is read like any other source, so it needs SELECT in its own right —
    // otherwise joining to a table would be a way to read one the session may not read directly.
    let schema = resolve_table(table.schema.as_deref(), &table.name, catalog)?;
    super::dcl::require_read_access(catalog, &schema)?;
    // An inheritance parent joined in (without `ONLY`) must also contribute its descendants' rows,
    // exactly as when it is the FROM base — otherwise the join would silently see only the parent's
    // own rows. Inline the same parent+descendants union as a derived-table join input.
    if !table.only && catalog.any_inheritance()? {
        let descendants = catalog
            .inheritance_descendants(&super::qualified_display(&schema.schema, &schema.name))?;
        if !descendants.is_empty() {
            let plan = expand_inheritance(&schema, &descendants, None, false, catalog)?;
            return Ok((schema, Some(Box::new(plan))));
        }
    }
    Ok((schema, None))
}

/// Whether a `FROM`/JOIN source is a real catalog base table — not a derived source, a `VALUES`/
/// set-op inline, a CTE reference, or an `information_schema` view. Only a real base table gates its
/// columns by per-column `SELECT` privilege in [`super::base_scope`]; an inlined relation's column
/// reads were already authorized when its own body was analyzed, so re-gating them against a grant on
/// the view/CTE object itself would wrongly deny a role that may read the underlying table.
fn from_ref_is_real_table(
    base: &ast::TableRef,
    ctes: &[ResolvedCte],
    catalog: &dyn Catalog,
) -> Result<bool, Error> {
    if base.set_op.is_some() || base.values.is_some() || base.subquery.is_some() {
        return Ok(false);
    }
    if base.schema.is_none() && ctes.iter().any(|c| c.name == base.name) {
        return Ok(false);
    }
    if crate::planner::InfoSchemaView::from_table_ref(base.schema.as_deref(), &base.name).is_some()
    {
        return Ok(false);
    }
    Ok(lookup_table_ref(base.schema.as_deref(), &base.name, catalog)?.is_some())
}

/// A resolved auxiliary relation: its schema, the inlined plan of a derived source (`None` for a
/// named table, which the executor scans directly), and whether the session may read each of its
/// columns, parallel to the schema's columns.
pub(super) type AuxRelation = (TableSchema, Option<SelectPlan>, Vec<bool>);

/// Resolve a single auxiliary relation for `UPDATE ... FROM` / `DELETE ... USING` / `MERGE ...
/// USING`: a named table, or a `(VALUES ...)` / `(SELECT ...)` / set-operation derived table. A
/// `LATERAL` source is rejected, since there is no left-hand scope here for it to correlate to. The
/// named table is looked up without the `resolve_table` RLS refusal; the caller applies the
/// UPDATE/DELETE-FROM RLS guard against the returned schema.
///
/// A named table needs SELECT on some column to be read at all, and each of its columns is readable
/// only with SELECT on it, as in a `SELECT`'s `FROM`: the caller puts the returned per-column grants
/// on the columns it brings into scope, so a reference to a column the session may not read is
/// refused wherever the statement makes it. A derived source's columns were checked when its body
/// was analyzed.
pub(super) fn resolve_aux_relation(
    base: &ast::TableRef,
    catalog: &dyn Catalog,
) -> Result<AuxRelation, Error> {
    // A source table whose row-level security applies to the session is read as a derived table
    // over it, which applies its policies before the statement sees a row of it.
    if is_rls_protected_ref(base, catalog, &[])? {
        return resolve_aux_relation(&rls_isolated(base), catalog);
    }
    if base.lateral {
        return Err(Error::Unsupported(
            "a LATERAL source in UPDATE ... FROM / DELETE ... USING is not supported".to_owned(),
        ));
    }
    let derived = |schema: TableSchema, plan: SelectPlan| {
        let readable = vec![true; schema.columns.len()];
        (schema, Some(plan), readable)
    };
    if let Some(set_op) = &base.set_op {
        let plan = analyze_set_op_table((**set_op).clone(), catalog)?;
        let schema = cte_schema(&base.name, &base.column_aliases, &plan)?;
        Ok(derived(schema, plan))
    } else if let Some(values) = &base.values {
        let plan = analyze_values_table(values, catalog)?;
        let schema = cte_schema(&base.name, &base.column_aliases, &plan)?;
        Ok(derived(schema, plan))
    } else if let Some(subquery) = &base.subquery {
        let plan = apply_ordinality(analyze_select((**subquery).clone(), catalog)?, base)?;
        let schema = cte_schema(&base.name, &base.column_aliases, &plan)?;
        Ok(derived(schema, plan))
    } else if let Some(view) =
        crate::planner::InfoSchemaView::from_table_ref(base.schema.as_deref(), &base.name)
    {
        // An `information_schema` view or a system catalog is read as `(SELECT * FROM x)`.
        let mut source = base.clone();
        source.alias = None;
        source.column_aliases = Vec::new();
        source.only = false;
        let select = ast::Select {
            with: Vec::new(),
            distinct: None,
            projection: vec![ast::SelectItem::Wildcard],
            from: Some(ast::FromClause {
                base: source,
                joins: Vec::new(),
            }),
            filter: None,
            group_by: ast::GroupBy::Expressions(Vec::new()),
            having: None,
            order_by: Vec::new(),
            limit: None,
            limit_with_ties: false,
            offset: None,
            limit_param: None,
            offset_param: None,
            lock: None,
        };
        let plan = analyze_select(select, catalog)?;
        let schema = cte_schema(view.view_name(), &base.column_aliases, &plan)?;
        Ok(derived(schema, plan))
    } else {
        // A named aux table resolves through the search path / its explicit qualifier.
        let schema =
            lookup_table_ref(base.schema.as_deref(), &base.name, catalog)?.ok_or_else(|| {
                Error::TableNotFound {
                    name: qualified_display_opt(base.schema.as_deref(), &base.name),
                }
            })?;
        // An `UPDATE ... FROM` / `DELETE ... USING` source is read, so it needs SELECT — the write
        // privilege on the statement's target says nothing about the tables it reads to decide
        // what to write.
        super::dcl::require_read_access(catalog, &schema)?;
        let readable = super::column_select_grants(&schema, catalog)?;
        // Read the source as an inheritance parent too (unless `ONLY`): a parent used as an
        // UPDATE/DELETE source must contribute its descendants' rows, exactly like a FROM base or a
        // JOIN input — otherwise the write would silently see only the parent's own rows.
        if !base.only && catalog.any_inheritance()? {
            let descendants = catalog
                .inheritance_descendants(&super::qualified_display(&schema.schema, &schema.name))?;
            if !descendants.is_empty() {
                // The source's columns are checked against the parent where the statement reads
                // them, through `readable`.
                let plan = expand_inheritance(&schema, &descendants, None, false, catalog)?;
                return Ok((schema, Some(plan), readable));
            }
        }
        Ok((schema, None, readable))
    }
}

/// Resolve a `FROM` clause into its base source, join chain, and column scope
/// (against which the rest of the `SELECT` resolves). The base name resolves to a
/// `WITH` CTE first (shadowing a same-named table); otherwise to a catalog table.
/// Each join's `ON` predicate is type-checked against the scope built so far. `locks` says the
/// query locks the rows it reads, which narrows an expanded parent's row-level security.
#[allow(
    clippy::too_many_lines,
    reason = "flat FROM-base dispatch: derived table / CTE / information_schema / catalog table, \
              then the join-chain walk; length scales with the source taxonomy, not nesting"
)]
pub(super) fn resolve_from(
    from: Option<&ast::FromClause>,
    filter: Option<&ast::Expr>,
    locks: bool,
    catalog: &dyn Catalog,
    ctes: &[ResolvedCte],
) -> Result<ResolvedFrom, Error> {
    crate::stack::check()?;
    // In a join, each table whose row-level security applies to the session is read as a derived
    // table over it (see `rls_isolated`): its policies filter its own rows before the join, the
    // join condition or the WHERE see any of them. A single table keeps the direct path, where the
    // policies and the WHERE are combined into one security barrier (`apply_rls`).
    let isolated = match from {
        Some(clause) if !clause.joins.is_empty() => {
            isolate_rls_tables(clause, locks, catalog, ctes)?
        },
        _ => None,
    };
    let from = isolated.as_ref().or(from);
    // The joins of one FROM clause are planned and run one inside the other, as deep as the list
    // is long, so the list is bounded like any other nesting: a longer one is refused up front,
    // whatever it joins, rather than overflowing the stack as it runs.
    if from.is_some_and(|from| from.joins.len() >= MAX_JOINED_RELATIONS) {
        return Err(Error::JoinListTooLong {
            limit: MAX_JOINED_RELATIONS,
        });
    }
    let Some(from) = from else {
        return Ok(ResolvedFrom {
            table: None,
            base_cte: None,
            expanded_lock_tables: Vec::new(),
            base_is_real_table: false,
            joins: Vec::new(),
            scope: Vec::new(),
        });
    };
    // The lock targets recorded when the base turns out to be an expanded inheritance parent.
    let mut expanded_lock_tables: Vec<TableSchema> = Vec::new();
    // The base source: a CTE (shadows a same-named table) or a catalog table. A non-recursive CTE
    // is inlined via `base_cte`; a recursive one resolves to its synthetic table (scanned at
    // execution from the working-set registry), so it takes the plain-table path.
    // The plain view the FROM base reads, whose output columns the scope then names.
    let mut base_view: Option<String> = None;
    let (base, base_cte) = if let Some(set_op) = &from.base.set_op {
        // A `(SELECT ... UNION ...) AS x` base: build the set-op plan and inline it like a derived
        // table.
        let plan = analyze_set_op_table((**set_op).clone(), catalog)?;
        let schema = cte_schema(&from.base.name, &from.base.column_aliases, &plan)?;
        (schema, Some(plan))
    } else if let Some(values) = &from.base.values {
        // A `(VALUES ...) AS x` base: build the inline-rows plan and inline it like a derived table.
        let plan = analyze_values_table(values, catalog)?;
        let schema = cte_schema(&from.base.name, &from.base.column_aliases, &plan)?;
        (schema, Some(plan))
    } else if let Some(subquery) = &from.base.subquery {
        resolve_derived_base(&from.base, subquery, catalog)?
    } else if from.base.schema.is_none()
        && let Some(cte) = ctes.iter().find(|c| c.name == from.base.name)
    {
        // A CTE only shadows an unqualified reference.
        match &cte.source {
            CteSource::Inline(plan) => {
                note_inlined(cte.inline_depth);
                (cte.schema.clone(), Some((**plan).clone()))
            },
            // Recursive / data-modifying / materialized CTEs resolve to their synthetic table; the
            // executor binds the rows (the fixpoint working set / the RETURNING rows / the run-once
            // SELECT output) before the body runs.
            CteSource::Recursive | CteSource::Modifying | CteSource::Materialized => {
                (cte.schema.clone(), None)
            },
        }
    } else if let Some(view) =
        crate::planner::InfoSchemaView::from_table_ref(from.base.schema.as_deref(), &from.base.name)
    {
        // An `information_schema.{tables,columns,...}` reference or a system catalog resolves to a
        // synthetic table whose rows are produced by the executor. The alias (if any) overrides the
        // view's canonical name as the column qualifier.
        if view.is_system_catalog() {
            enforce_system_catalog(&from.base.name, catalog)?;
        }
        (view.table_schema(), None)
    } else {
        // The system-catalog namespace is reserved: a non-superuser SELECT on e.g.
        // `nusadb_policies` would leak every policy definition. (A CTE may shadow a `nusadb_*`
        // name — that is the user's own data, so the guard sits on the catalog path only.)
        enforce_system_catalog(&from.base.name, catalog)?;
        if let Some(schema) =
            lookup_table_ref(from.base.schema.as_deref(), &from.base.name, catalog)?
        {
            // Reading a table needs SELECT on it. This precedes row-level security, which narrows
            // *which rows* a permitted read returns — a session with no SELECT privilege never
            // gets as far as having rows filtered.
            super::dcl::require_read_access(catalog, &schema)?;
            // `INHERITS`: a query on a parent (without `ONLY`) also reads its descendants' rows.
            // Expand into a union over the parent + its descendants, each projected to the parent's
            // columns, inlined like a derived table. Each branch scans `ONLY` its table, so it does
            // not re-expand, and each branch applies its own table's row-level security. Gated on the
            // cheap `any_inheritance` probe so a database with no inheritance pays almost nothing.
            let inherited = if !from.base.only && catalog.any_inheritance()? {
                let descendants = catalog.inheritance_descendants(&super::qualified_display(
                    &schema.schema,
                    &schema.name,
                ))?;
                if descendants.is_empty() {
                    None
                } else {
                    // Partition pruning: if `schema` is a partitioned parent and the WHERE constrains
                    // its key with constants, drop the partitions whose bound provably cannot match.
                    // The parent branch is always kept (it holds no rows, so scanning it is empty and
                    // cheap); only provably-empty partition branches are removed, so results are
                    // unchanged. A non-partitioned inheritance parent prunes nothing.
                    let base_qual = from.base.alias.as_deref().unwrap_or(schema.name.as_str());
                    let kept = prune_partitions(
                        &super::qualified_display(&schema.schema, &schema.name),
                        &descendants,
                        filter,
                        base_qual,
                        catalog,
                    )?;
                    // Record the lock targets for a FOR UPDATE / FOR SHARE over this parent:
                    // the parent itself plus each kept descendant, resolved now (a descendant
                    // name is schema-qualified for a non-public schema, bare for public).
                    for name in
                        std::iter::once(super::qualified_display(&schema.schema, &schema.name))
                            .chain(kept.iter().cloned())
                    {
                        let (sch, tbl) = name
                            .split_once('.')
                            .map_or((nusadb_core::PUBLIC_SCHEMA, name.as_str()), |(s, t)| (s, t));
                        if let Some(resolved) = catalog.lookup_table_in(sch, tbl)? {
                            expanded_lock_tables.push(resolved);
                        }
                    }
                    // The WHERE's simple conditions on the parent's columns are repeated in each
                    // branch, so a partition's own indexes can serve them (the WHERE still applies
                    // above the union). Not under a join, where a condition copied below it could
                    // change which rows come out NULL-extended, nor under TABLESAMPLE, which samples
                    // the rows before the WHERE narrows them.
                    let pushed = if from.joins.is_empty() && from.base.sample.is_none() {
                        branch_filter(filter, base_qual, &schema)
                    } else {
                        None
                    };
                    Some(expand_inheritance(
                        &schema,
                        &kept,
                        pushed.as_ref(),
                        locks,
                        catalog,
                    )?)
                }
            } else {
                None
            };
            // Row-level security for the base table is applied by `apply_rls` once the WHERE
            // filter is built (single-table queries inject policy predicates; joins are refused) —
            // but an expanded parent carries `base_cte`, so its RLS rides each union branch instead.
            (schema, inherited)
        } else if let Some(view_key) =
            view_lookup_key(from.base.schema.as_deref(), &from.base.name, catalog)?
        {
            // Not a CTE or base table — a non-materialized view inlines its body like a CTE. A plain
            // view is keyed by name (the referenced schema qualifies the key, or the current schema
            // for a bare name), the same scheme `CREATE VIEW` stores it under. An explicit
            // `CREATE VIEW name (cols)` list renames the body's columns positionally.
            // Reading a view needs SELECT on it, as reading a table does; what its body reads is
            // checked as the role the view runs as (see `resolve_view`).
            super::dcl::require_view_read_access(catalog, &super::dcl::view_object(&view_key))?;
            let plan = resolve_view(&view_key, catalog)?;
            let explicit = catalog.lookup_view_columns(&view_key)?;
            let schema = cte_schema(&from.base.name, &explicit, &plan)?;
            super::note_inlined_view(&view_key, &schema);
            base_view = Some(view_key);
            (schema, Some(plan))
        } else {
            return Err(Error::TableNotFound {
                name: qualified_display_opt(from.base.schema.as_deref(), &from.base.name),
            });
        }
    };
    // An unaliased `information_schema` view is qualified by its own name (`tables.table_name`).
    let base_qualifier = from.base.alias.clone().unwrap_or_else(|| {
        crate::planner::InfoSchemaView::from_full_name(&base.name)
            .map_or_else(|| base.name.clone(), |view| view.view_name().to_owned())
    });
    // Only a real base table gates its columns by SELECT privilege; a view/CTE/derived source was
    // authorized (or not) when its own body was analyzed, so re-gating its columns here would deny a
    // role that may read the underlying table but was never granted the view.
    let base_gates = from_ref_is_real_table(&from.base, ctes, catalog)?;
    let mut scope: Vec<ScopedColumn> =
        super::base_scope(&base, &base_qualifier, catalog, base_gates)?;
    if let Some(key) = base_view {
        // A column of the view the session holds no SELECT on is refused where it is read.
        let names: Vec<&str> = base.columns.iter().map(|c| c.name.as_str()).collect();
        let grants = super::dcl::view_read_grants(catalog, &super::dcl::view_object(&key), &names)?;
        for (col, granted) in scope.iter_mut().zip(grants) {
            col.view = Some(key.clone());
            col.select_granted = granted;
        }
    }
    let mut joins = Vec::with_capacity(from.joins.len());
    // Each FROM item's qualifier names it once: a repeat would leave `name.col` and `name.*`
    // meaning either source.
    let mut qualifiers = vec![base_qualifier];
    for join in &from.joins {
        // A LATERAL join input correlates to the columns to its left, so resolve it against the
        // scope built so far. A right/full lateral join is meaningless (the right side depends on
        // the left), so only inner/left/cross lateral joins are allowed.
        if join.table.lateral && matches!(join.kind, ast::JoinKind::Right | ast::JoinKind::Full) {
            return Err(Error::Unsupported(
                "a RIGHT/FULL JOIN LATERAL is not supported".to_owned(),
            ));
        }
        let (joined, join_cte) = resolve_join_input(&join.table, catalog, ctes, &scope)?;
        let qualifier = join
            .table
            .alias
            .clone()
            .unwrap_or_else(|| joined.name.clone());
        if qualifiers.contains(&qualifier) {
            return Err(Error::Coded {
                message: format!(
                    "table name \"{qualifier}\" specified more than once; give one of them an alias"
                ),
                sqlstate: "42712", // duplicate_alias
            });
        }
        qualifiers.push(qualifier.clone());
        // Columns to the LEFT of this join (the running scope) end here; the joined table's
        // columns follow. `USING`/`NATURAL` reference both sides by this boundary.
        let left_width = scope.len();
        let join_gates = from_ref_is_real_table(&join.table, ctes, catalog)?;
        scope.extend(super::base_scope(&joined, &qualifier, catalog, join_gates)?);
        // Resolve the join predicate. `ON` analyzes the explicit boolean; `CROSS` (no
        // condition) is a Cartesian product (predicate `true`); `USING (cols)` and `NATURAL` build
        // an equality conjunction over the named / common columns. All lower to the same join
        // operator — the executor treats `Cross` like an inner join with the synthesized predicate.
        // `USING`/`NATURAL` coalesce their join columns into ONE output column, so the names they
        // join on are tracked here and the right side's copy is hidden below.
        let mut coalesced: Vec<String> = Vec::new();
        let mut coalesce_pairs: Vec<(usize, usize)> = Vec::new();
        let on = match &join.condition {
            ast::JoinCondition::On(expr) => {
                let on = analyze_expr(expr, &scope, catalog, Some(ColumnType::Bool))?;
                if on.ty != ColumnType::Bool {
                    return Err(Error::TypeMismatch {
                        context: "JOIN ON clause".to_owned(),
                        expected: ColumnType::Bool,
                        found: on.ty,
                    });
                }
                on
            },
            ast::JoinCondition::None => bool_literal(true),
            ast::JoinCondition::Using(cols) => {
                let (predicate, pairs) =
                    join_equality_predicate(cols, &scope, left_width, &joined)?;
                coalesced.clone_from(cols);
                coalesce_pairs = pairs;
                predicate
            },
            ast::JoinCondition::Natural => {
                // NATURAL joins on every column name common to both sides; none in common → CROSS.
                let left_cols = scope.get(..left_width).unwrap_or(&[]);
                let common: Vec<String> = joined
                    .columns
                    .iter()
                    .filter(|d| left_cols.iter().any(|c| c.def.name == d.name))
                    .map(|d| d.name.clone())
                    .collect();
                let (predicate, pairs) =
                    join_equality_predicate(&common, &scope, left_width, &joined)?;
                coalesced = common;
                coalesce_pairs = pairs;
                predicate
            },
        };
        // A `USING`/`NATURAL` join's shared column is the merge `coalesce(left, right)`: the right
        // copy is hidden (it stays in the row — a qualified `right.col` still resolves — but is
        // invisible to a bare reference and `SELECT *`, so the column appears once) and the kept-left
        // slot carries `coalesce(left, right)`. For INNER/LEFT that already equals the left value
        // (the left row is present and, under the equi-join, equal where matched), so the merge is a
        // no-op there; for RIGHT/FULL an unmatched row has a NULL left but a present right, so the
        // executor fills the left slot from the right via `coalesce_pairs`.
        if !coalesced.is_empty() {
            for col in scope.iter_mut().skip(left_width) {
                if coalesced.iter().any(|name| name == &col.def.name) {
                    col.qualified_only = true;
                }
            }
        }
        // A real table's indexes and statistics travel with the join so a conjunct pushed onto
        // this side can use one. A derived input has none, and a CTE resolved under its own
        // name must not borrow those of a table it shadows.
        let (indexes, table_stats) = if join_gates {
            (
                resolve_table_indexes(Some(&joined), catalog, None)?,
                catalog.table_stats_in(&joined.schema, &joined.name)?,
            )
        } else {
            (Vec::new(), None)
        };
        joins.push(JoinPlan {
            table: joined,
            kind: join.kind,
            on,
            coalesce: coalesce_pairs,
            indexes,
            table_stats,
            input_cte: join_cte,
            lateral: join.table.lateral,
        });
    }
    Ok(ResolvedFrom {
        // A CTE base is carried in `base_cte` and inlined by the planner, not scanned as a table.
        table: if base_cte.is_some() { None } else { Some(base) },
        expanded_lock_tables,
        base_cte,
        base_is_real_table: base_gates,
        joins,
        scope,
    })
}

/// Whether `table_ref` names a table (not a CTE, view, derived table or catalog view) whose
/// row-level security applies to the session.
fn is_rls_protected_ref(
    table_ref: &ast::TableRef,
    catalog: &dyn Catalog,
    ctes: &[ResolvedCte],
) -> Result<bool, Error> {
    if catalog.is_superuser()
        || table_ref.subquery.is_some()
        || table_ref.values.is_some()
        || table_ref.set_op.is_some()
        || table_ref.lateral
        || table_ref.with_ordinality
        || (table_ref.schema.is_none() && ctes.iter().any(|c| c.name == table_ref.name))
        || crate::planner::InfoSchemaView::from_table_ref(
            table_ref.schema.as_deref(),
            &table_ref.name,
        )
        .is_some()
    {
        return Ok(false);
    }
    match lookup_table_ref(table_ref.schema.as_deref(), &table_ref.name, catalog)? {
        Some(table) => catalog.rls_enabled(&table.schema, &table.name),
        None => Ok(false),
    }
}

/// `(SELECT * FROM [ONLY] <table> [TABLESAMPLE ...]) AS <qualifier>`: the FROM item `table_ref`
/// read as a derived table. The derived body is a single-table read, so the table's policies are
/// applied there as a security barrier, and everything outside it (a join condition, the WHERE, a
/// predicate the planner pushes onto this input) runs only on the rows they accept. The table is
/// named as it was written, so it resolves to the same table; the qualifier and any column
/// aliases are kept, so the rest of the statement reads it unchanged.
fn rls_isolated(table_ref: &ast::TableRef) -> ast::TableRef {
    let qualifier = table_ref
        .alias
        .clone()
        .unwrap_or_else(|| table_ref.name.clone());
    let inner = ast::TableRef {
        schema: table_ref.schema.clone(),
        name: table_ref.name.clone(),
        alias: None,
        subquery: None,
        values: None,
        set_op: None,
        lateral: false,
        column_aliases: Vec::new(),
        with_ordinality: false,
        only: table_ref.only,
        sample: table_ref.sample.clone(),
    };
    let body = ast::Select {
        with: Vec::new(),
        distinct: None,
        projection: vec![ast::SelectItem::Wildcard],
        from: Some(ast::FromClause {
            base: inner,
            joins: Vec::new(),
        }),
        filter: None,
        group_by: ast::GroupBy::Expressions(Vec::new()),
        having: None,
        order_by: Vec::new(),
        limit: None,
        limit_with_ties: false,
        offset: None,
        limit_param: None,
        offset_param: None,
        lock: None,
    };
    ast::TableRef {
        schema: None,
        name: qualifier.clone(),
        alias: Some(qualifier),
        subquery: Some(Box::new(body)),
        values: None,
        set_op: None,
        lateral: false,
        column_aliases: table_ref.column_aliases.clone(),
        with_ordinality: false,
        only: false,
        sample: None,
    }
}

/// `from` with each item [`is_rls_protected_ref`] read through [`rls_isolated`], or `None` when
/// no item needs it. A locking read (`FOR UPDATE` / `FOR SHARE`) over such a join is refused:
/// the rows of a derived table cannot be locked.
fn isolate_rls_tables(
    from: &ast::FromClause,
    locks: bool,
    catalog: &dyn Catalog,
    ctes: &[ResolvedCte],
) -> Result<Option<ast::FromClause>, Error> {
    let mut rewritten = from.clone();
    let mut any = false;
    let items = std::iter::once(&mut rewritten.base)
        .chain(rewritten.joins.iter_mut().map(|j| &mut j.table));
    for item in items {
        if is_rls_protected_ref(item, catalog, ctes)? {
            if locks {
                return Err(Error::Unsupported(format!(
                    "FOR UPDATE / FOR SHARE is not supported over a join with `{}`, whose \
                     row-level security applies to this role",
                    item.name
                )));
            }
            *item = rls_isolated(item);
            any = true;
        }
    }
    Ok(any.then_some(rewritten))
}

/// A `BOOL` literal typed expression (the predicate of a `CROSS JOIN`).
const fn bool_literal(value: bool) -> TypedExpr {
    TypedExpr {
        kind: TypedExprKind::Literal(ast::Value::Bool(value)),
        ty: ColumnType::Bool,
    }
}

/// The column scope of a single base table: every column qualified by the table name, at its
/// declaration ordinal. Used to type-check a policy predicate against the table it governs.
pub(super) fn single_table_scope(table: &TableSchema) -> Vec<ScopedColumn> {
    table
        .columns
        .iter()
        .map(|def| ScopedColumn {
            table: None,
            qualifier: table.name.clone(),
            def: def.clone(),
            qualified_only: false,
            // A policy predicate does not use composite field access.
            composite_type: None,
            enum_type: None,
            // A policy predicate / derived (VALUES, window) column, not a user read of a base
            // table — column-scoped SELECT never gates it.
            select_granted: true,
            whole_row_rank: super::IN_SCOPE_ORDER,
            view: None,
        })
        .collect()
}

/// `a AND b` over two boolean typed expressions.
pub(super) fn and_exprs(left: TypedExpr, right: TypedExpr) -> TypedExpr {
    TypedExpr {
        kind: TypedExprKind::Binary {
            left: Box::new(left),
            op: ast::BinaryOp::And,
            right: Box::new(right),
        },
        ty: ColumnType::Bool,
    }
}

/// Apply row-level security to a single base-table `SELECT`'s `WHERE` predicate.
///
/// For a superuser, an RLS-free table, or a non-base source (CTE / `SELECT` without `FROM`), the
/// filter is returned unchanged. For a non-superuser reading a single RLS-enabled base table, the
/// applicable permissive policies are folded into one predicate (default-deny `FALSE` when none
/// apply) and combined with the existing filter as a security barrier ([`security_barrier`]): the
/// statement's own predicate runs on no row the policies hide. In a join, `resolve_from` has already
/// put each such table behind a derived table, so a joined base never reaches here.
fn apply_rls(
    filter: Option<TypedExpr>,
    base_table: Option<&TableSchema>,
    has_joins: bool,
    locks: bool,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<Option<TypedExpr>, Error> {
    let Some(base) = base_table else {
        return Ok(filter);
    };
    if catalog.is_superuser() || !catalog.rls_enabled(&base.schema, &base.name)? {
        return Ok(filter);
    }
    if has_joins {
        // `resolve_from` reads every such table of a join through a derived table.
        return Err(Error::Internal(format!(
            "row-level security on `{}` reached a join unisolated",
            base.name
        )));
    }
    let policy_scope = super::target_named(scope, base.columns.len(), &base.name);
    let policy = build_rls_read_predicate(base, &policy_scope, locks, catalog)?;
    Ok(Some(super::security_barrier(policy, filter)?))
}

/// The rows of `table` a non-superuser's query may read: those its SELECT policies grant, and
/// when the query locks them (`FOR UPDATE` / `FOR SHARE`, a claim to change them) only those its
/// UPDATE policies grant as well.
fn build_rls_read_predicate(
    table: &TableSchema,
    scope: &[ScopedColumn],
    locks: bool,
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    let select = build_rls_predicate(
        &table.schema,
        &table.name,
        ast::PolicyCommand::Select,
        scope,
        catalog,
    )?;
    if !locks {
        return Ok(select);
    }
    let update = build_rls_predicate(
        &table.schema,
        &table.name,
        ast::PolicyCommand::Update,
        scope,
        catalog,
    )?;
    Ok(and_exprs(select, update))
}

/// Build the row predicate that selects which rows a non-superuser may touch on `table` for a
/// statement of `command`: the `OR` of every applicable permissive policy's `USING`
/// predicate, narrowed by the `AND` of every applicable restrictive policy's `USING`, or `FALSE`
/// (default-deny) when no permissive policy applies. See [`combine_rls_policies`].
pub(super) fn build_rls_predicate(
    schema: &str,
    table: &str,
    command: ast::PolicyCommand,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    // A policy grants row access through its USING predicate; a policy without one (e.g. an
    // INSERT-only WITH CHECK policy) grants no read/select access and is skipped.
    combine_rls_policies(schema, table, command, scope, catalog, |p| p.using.clone())
}

/// Build the `WITH CHECK` predicate a non-superuser's written row must satisfy on `table` for a
/// statement of `command`: the `OR` of every applicable permissive policy's `WITH CHECK`
/// (falling back to its `USING`), narrowed by the `AND` of every applicable restrictive policy's
/// `WITH CHECK`, or `FALSE` (default-deny) when no permissive policy applies. The executor rejects a
/// row that fails this. See [`combine_rls_policies`].
pub(super) fn build_rls_check_predicate(
    schema: &str,
    table: &str,
    command: ast::PolicyCommand,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    // The write predicate is the policy's WITH CHECK, or its USING when WITH CHECK is omitted (so a
    // single `USING` policy also constrains the rows the user may write).
    combine_rls_policies(schema, table, command, scope, catalog, |p| {
        p.check.clone().or_else(|| p.using.clone())
    })
}

/// Combine the row-level-security policies applicable to `table` for `command` into one predicate,
/// using `pick` to select each policy's relevant SQL text (`USING` for reads, `WITH CHECK`
/// for writes).
///
/// The result is `(OR of permissive predicates) AND (AND of restrictive predicates)`, following the
/// SQL-standard row-level-security model: permissive policies *grant* access (default-deny `FALSE` when
/// none apply, so a restrictive-only or policy-less table exposes no rows) and restrictive policies
/// *narrow* it (no further restriction when none apply). A policy applies when its command is `ALL`
/// or matches `command` and its role list is `PUBLIC` (empty) or names a role the session holds
/// the privileges of; its picked predicate is re-parsed and type-checked against `scope` so it
/// filters exactly like a `WHERE` clause. A policy whose `pick` yields no SQL is skipped.
fn combine_rls_policies(
    schema: &str,
    table: &str,
    command: ast::PolicyCommand,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
    pick: impl Fn(&PolicyDef) -> Option<String>,
) -> Result<TypedExpr, Error> {
    // A policy that reads its own table, directly or through a view, a function or the policies of
    // another table, would be expanded inside itself without end: refused once the table comes
    // round again.
    let _expanding = ExpandingPolicies::enter(schema, table)?;
    // A policy names catalog objects. The query it filters can name its own relations whatever it
    // likes, and none of them is in the policy's scope.
    let _no_query_names = push_visible_ctes(&[]);
    // Its names are its own, not those of a definition reading the table.
    let _not_the_readers = super::pause_bindings();
    let catalog = catalog.catalog_for_stored_sql();
    let roles = catalog.policy_roles()?;
    // A policy reads the row on the table's terms, not the session's: the session needs no SELECT
    // on the columns a policy predicate reads (it may hold a column grant that leaves them out).
    let scope: Vec<ScopedColumn> = scope
        .iter()
        .map(|col| ScopedColumn {
            select_granted: true,
            ..col.clone()
        })
        .collect();
    let scope = scope.as_slice();
    let mut permissive: Option<TypedExpr> = None;
    let mut restrictive: Option<TypedExpr> = None;
    for policy in catalog.lookup_policies(schema, table)? {
        let applies_to_command =
            policy.command == ast::PolicyCommand::All || policy.command == command;
        let applies_to_role = policy_applies_to(&policy, &roles);
        if !applies_to_command || !applies_to_role {
            continue;
        }
        let Some(sql) = pick(&policy) else {
            continue;
        };
        // A policy found reading a dropped object grants nothing and lets nothing through.
        let sql = if policy.dangling {
            "false".to_owned()
        } else {
            sql
        };
        let expr = crate::parser::parse_expression(&sql)?;
        // The policy's names mean what they resolved to when it was made; a policy made without a
        // record reads the default schema's objects, never ones the session's path puts first.
        let bound = catalog
            .lookup_policy_bindings(schema, table, &policy)?
            .map_or_else(
                || super::view_path::Bound::in_default_schema(catalog),
                |names| super::view_path::Bound::new(catalog, names),
            );
        // The policy answers for a sequence its predicate names by a computed value.
        let answerer = std::sync::Arc::new(super::RoutineNames {
            of: Some(super::RoutineOf::Policy {
                schema: schema.to_owned(),
                table: table.to_owned(),
                name: policy.name.clone(),
            }),
            ..super::RoutineNames::default()
        });
        let Some(typed) = super::reading_stored_text(true, || {
            super::answering_for_sequences(answerer, || {
                analyze_predicate(Some(expr), scope, &bound)
            })
        })?
        else {
            continue;
        };
        if policy.permissive {
            permissive = Some(fold_bool(permissive.take(), typed, ast::BinaryOp::Or));
        } else {
            restrictive = Some(fold_bool(restrictive.take(), typed, ast::BinaryOp::And));
        }
    }
    // No applicable permissive policy → default-deny; restrictive policies never grant access on
    // their own, they only narrow what a permissive policy already allows.
    let granted = permissive.unwrap_or_else(|| bool_literal(false));
    Ok(match restrictive {
        None => granted,
        Some(restr) => and_exprs(granted, restr),
    })
}

thread_local! {
    /// The tables whose policies are being expanded on this thread, outermost first.
    static EXPANDING_POLICIES: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A table's place on [`EXPANDING_POLICIES`] while its policies are expanded; taken off on drop.
struct ExpandingPolicies;

impl ExpandingPolicies {
    /// Put `schema.table` on the stack, or refuse with `42P17` when its policies are already being
    /// expanded further out: they read the table they guard.
    fn enter(schema: &str, table: &str) -> Result<Self, Error> {
        EXPANDING_POLICIES.with(|stack| {
            let mut stack = stack.borrow_mut();
            if stack.iter().any(|(s, t)| s == schema && t == table) {
                return Err(policy_recursion(table));
            }
            stack.push((schema.to_owned(), table.to_owned()));
            Ok(Self)
        })
    }
}

/// The error for policies of `table` that lead back to themselves (`42P17`).
pub(super) fn policy_recursion(table: &str) -> Error {
    Error::Coded {
        message: format!("infinite recursion detected in policy for relation \"{table}\""),
        sqlstate: "42P17",
    }
}

/// How many tables have their policies being expanded on this thread.
pub(super) fn policies_expanding() -> usize {
    EXPANDING_POLICIES.with(|stack| stack.borrow().len())
}

/// The table whose policies are expanded at `place` on the stack of those being expanded.
pub(super) fn policy_expanding_at(place: usize) -> Option<String> {
    EXPANDING_POLICIES.with(|stack| stack.borrow().get(place).map(|(_, table)| table.clone()))
}

impl Drop for ExpandingPolicies {
    fn drop(&mut self) {
        EXPANDING_POLICIES.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Whether the row-level security policy `policy` applies to a session holding the privileges of
/// `roles` (the session user and the roles it inherits): its role list is `PUBLIC` (empty) or names
/// one of them.
///
/// A list a role with a comma in its name (made by an earlier release) can be read in is read on
/// the safe side. A restrictive policy, which only narrows what a role sees, applies to every name
/// the list can be read as; a permissive one, which grants rows, applies to none of them.
///
/// A list that names `PUBLIC` (stored that way by an earlier release, which kept the name instead
/// of the empty list) applies to every role, as the empty list does.
fn policy_applies_to(policy: &PolicyDef, roles: &[String]) -> bool {
    if policy.roles.is_empty() {
        return true;
    }
    let names_public = policy.roles.iter().any(|r| r == ast::PUBLIC_GRANTEE);
    if policy.permissive {
        !policy.roles_ambiguous && (names_public || policy.roles.iter().any(|r| roles.contains(r)))
    } else {
        names_public
            || roles
                .iter()
                .any(|role| crate::rbac::role_list_may_name(&policy.roles, role))
    }
}

/// Fold `next` into the running boolean predicate `acc` with `op`, or return `next` when `acc` is
/// empty. Used to `OR`/`AND` row-level-security policy predicates together.
fn fold_bool(acc: Option<TypedExpr>, next: TypedExpr, op: ast::BinaryOp) -> TypedExpr {
    match acc {
        None => next,
        Some(acc) => TypedExpr {
            kind: TypedExprKind::Binary {
                left: Box::new(acc),
                op,
                right: Box::new(next),
            },
            ty: ColumnType::Bool,
        },
    }
}

/// Build the equality conjunction `left.c = right.c AND …` that a `USING (cols)` or `NATURAL` join
/// reduces to. `left_width` is the number of columns to the left of the joined table in
/// `scope`; each `c` must name a column on both sides. An empty `cols` (a `NATURAL` join with no
/// common column) yields `true` — a Cartesian product, per SQL.
fn join_equality_predicate(
    cols: &[String],
    scope: &[ScopedColumn],
    left_width: usize,
    joined: &TableSchema,
) -> Result<(TypedExpr, Vec<(usize, usize)>), Error> {
    let left_cols = scope.get(..left_width).unwrap_or(&[]);
    let mut predicate: Option<TypedExpr> = None;
    // The (kept-left, hidden-right) ordinal of each merged column, so the executor can surface the
    // merge as `coalesce(left, right)` (correct for RIGHT/FULL where the left side may be NULL).
    let mut coalesce_pairs: Vec<(usize, usize)> = Vec::with_capacity(cols.len());
    for name in cols {
        let (left_ord, left_col) = left_cols
            .iter()
            .enumerate()
            .find(|(_, c)| &c.def.name == name)
            .ok_or_else(|| {
                Error::UndefinedColumn(format!(
                    "join column `{name}` is not present on the left side"
                ))
            })?;
        let (right_pos, right_col) = joined
            .columns
            .iter()
            .enumerate()
            .find(|(_, d)| &d.name == name)
            .ok_or_else(|| {
                Error::UndefinedColumn(format!(
                    "join column `{name}` is not present on the right side"
                ))
            })?;
        // The join compares both copies and its output merges them, so each side is read.
        let right_scoped = scope.get(left_width + right_pos);
        for side in std::iter::once(left_col).chain(right_scoped) {
            super::note_column_read(side);
            if !side.select_granted {
                return Err(Error::PermissionDenied(format!(
                    "SELECT on column `{name}` of table `{}`",
                    side.qualifier
                )));
            }
        }
        // Compare physical types so a `VARCHAR(n)` USING/NATURAL-join column matches a `TEXT`
        // (or differently-sized character) column on the other side.
        let left_ty = left_col.def.ty.physical();
        let right_ty = right_col.ty.physical();
        if left_ty != right_ty {
            return Err(Error::TypeMismatch {
                context: format!("join column `{name}`"),
                expected: left_ty,
                found: right_ty,
            });
        }
        coalesce_pairs.push((left_ord, left_width + right_pos));
        let eq = TypedExpr {
            kind: TypedExprKind::Binary {
                left: Box::new(TypedExpr {
                    kind: TypedExprKind::Column(left_ord),
                    ty: left_ty,
                }),
                op: ast::BinaryOp::Eq,
                right: Box::new(TypedExpr {
                    kind: TypedExprKind::Column(left_width + right_pos),
                    ty: right_ty,
                }),
            },
            ty: ColumnType::Bool,
        };
        predicate = Some(match predicate {
            None => eq,
            Some(acc) => TypedExpr {
                kind: TypedExprKind::Binary {
                    left: Box::new(acc),
                    op: ast::BinaryOp::And,
                    right: Box::new(eq),
                },
                ty: ColumnType::Bool,
            },
        });
    }
    Ok((
        predicate.unwrap_or_else(|| bool_literal(true)),
        coalesce_pairs,
    ))
}

/// Reject parsed-but-unimplemented `SELECT`-level clauses before deeper analysis.
/// Resolve one `ORDER BY` key, supporting positional references and output-column aliases.
///
/// Resolution order follows SQL:
/// 1. A positional integer (`ORDER BY 2`) selects the Nth output column (1-based).
/// 2. A bare identifier naming an output column (`ORDER BY my_alias`) resolves to that output
///    column — output names take precedence over source columns of the same name.
/// 3. Anything else is analyzed as an ordinary expression against the row scope.
fn resolve_order_by_key(
    item_expr: &ast::Expr,
    projection: &[Projection],
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
    aggregated: bool,
    aggregates: &mut Vec<AggregateCall>,
) -> Result<TypedExpr, Error> {
    // 1. Positional: ORDER BY <1-based integer literal> → the Nth output column.
    if let ast::Expr::Literal(ast::Value::Int(n)) = item_expr {
        return usize::try_from(*n)
            .ok()
            .filter(|&p| p >= 1)
            .and_then(|p| projection.get(p - 1))
            .map(|p| p.expr.clone())
            .ok_or_else(|| {
                Error::InvalidColumnReference(format!(
                    "ORDER BY position {n} is out of range (1..={})",
                    projection.len()
                ))
            });
    }
    // 2. Alias: a bare identifier naming an output column.
    if let ast::Expr::Column(name) = item_expr
        && let Some(proj) = projection.iter().find(|p| p.name == *name)
    {
        return Ok(proj.expr.clone());
    }
    // 3. Otherwise analyze as an ordinary expression against the row scope.
    if aggregated {
        analyze_projection_expr(item_expr, scope, catalog, aggregates)
    } else {
        analyze_expr(item_expr, scope, catalog, None)
    }
}

/// Validate a `SELECT ... FOR UPDATE` / `FOR SHARE` clause and map it to a [`RowLockMode`] plus
/// the `SKIP LOCKED` flag (the job-queue pattern). Only the simple shape is supported — a
/// single base table with no join / aggregate / GROUP BY / DISTINCT / window and a subquery-free
/// `WHERE` — so the executor can lock exactly the matched base rows by re-scanning. A richer shape is
/// an honest `Unsupported`. `None` lock → `None`.
///
/// `OF <name>` is accepted when `<name>` is the query's single base table (its alias if aliased, else
/// its name), given as `base_qualifier` — it then locks the same rows as a bare `FOR UPDATE`, as the
/// reference engine does. An `OF` naming any other relation is rejected, since it is not in the FROM.
///
/// The returned booleans are `(skip_locked, nowait)`. `NOWAIT` is the natural fit for a no-wait lock
/// manager — it means "fail immediately on a held row", which is what the manager already does; the
/// executor maps that conflict to `lock_not_available` (`55P03`, non-retryable) so it is distinct
/// from the default `FOR UPDATE`'s retryable serialization conflict (`40001`) and matches how the
/// reference engine classifies a `NOWAIT` failure.
fn analyze_row_lock(
    lock: Option<&ast::RowLock>,
    simple_shape: bool,
    filter: Option<&TypedExpr>,
    base_qualifier: Option<&str>,
) -> Result<Option<(nusadb_core::engine::RowLockMode, bool, bool)>, Error> {
    let Some(lock) = lock else {
        return Ok(None);
    };
    // Check the single-table shape first, so a joined/aggregated query gets the accurate shape error
    // rather than a misleading "no such table" from the `OF` check below (which only makes sense once
    // there is exactly one base table to name).
    if !simple_shape {
        return Err(Error::Unsupported(
            "FOR UPDATE / FOR SHARE is supported only on a single base table without \
             join / aggregate / GROUP BY / DISTINCT / window"
                .to_owned(),
        ));
    }
    if let Some(of) = &lock.of
        && base_qualifier != Some(of.as_str())
    {
        return Err(Error::InvalidStatement(format!(
            "FOR UPDATE / FOR SHARE OF \"{of}\": no such table in the query's FROM clause"
        )));
    }
    if filter.is_some_and(crate::executor::ops::contains_subquery) {
        return Err(Error::Unsupported(
            "FOR UPDATE / FOR SHARE with a subquery in WHERE".to_owned(),
        ));
    }
    let mode = match lock.strength {
        ast::LockStrength::Update => nusadb_core::engine::RowLockMode::Exclusive,
        ast::LockStrength::Share => nusadb_core::engine::RowLockMode::Shared,
    };
    Ok(Some((
        mode,
        matches!(lock.wait, ast::LockWait::SkipLocked),
        matches!(lock.wait, ast::LockWait::NoWait),
    )))
}

/// A row lock is a claim to change the row, so beside reading the columns it selects it needs
/// `UPDATE` on the table it names, table-wide or on a column. A parent is checked as itself, like
/// any other statement on it.
fn require_lock_privilege(base: &ast::TableRef, catalog: &dyn Catalog) -> Result<(), Error> {
    if catalog.is_superuser() {
        return Ok(());
    }
    let Some(table) = lookup_table_ref(base.schema.as_deref(), &base.name, catalog)? else {
        return Ok(());
    };
    let object = format!("{}.{}", table.schema, table.name);
    let privilege = ast::Privilege::Update;
    if catalog.has_any_column_privilege(&object, privilege)? {
        return Ok(());
    }
    Err(crate::rbac::denied(
        ast::ObjectKind::Table,
        &object,
        privilege,
    ))
}

/// Resolve a `UNION`/`INTERSECT`/`EXCEPT` statement: analyze the operand tree, enforce
/// column compatibility, and resolve the combined `ORDER BY`/`LIMIT` against the output columns
/// (named after the leftmost branch).
pub(super) fn analyze_set_operation(
    so: ast::SetOperation,
    catalog: &dyn Catalog,
) -> Result<SetOpPlan, Error> {
    unbound_row_count(so.limit_param)?;
    // A `WITH` on a set operation scopes over every branch. Resolve it (against any enclosing visible
    // CTEs) and make it the visible frame while the body is analyzed, so each branch's `FROM` resolves
    // the CTE. A recursive / data-modifying CTE has no place to carry its def on the set-operation
    // envelope, so reject it loudly rather than drop it; a plain inline CTE inlines into each branch.
    let outer = visible_ctes();
    // A set operation has no single FROM to count CTE references against (each branch carries its
    // own), so volatile CTEs on it stay `Inline` — pass `None`.
    let (own_ctes, recursive, run_once) = analyze_ctes(
        &so.with,
        catalog,
        &outer,
        super::cte_refs::Body::SetOperation(&so),
    )?;
    let modifying = run_once
        .iter()
        .any(|def| !matches!(*def.plan, crate::planner::LogicalPlan::Select(_)));
    if !recursive.is_empty() || modifying {
        return Err(Error::Unsupported(
            "a recursive or data-modifying WITH on a UNION / INTERSECT / EXCEPT is not yet supported"
                .to_owned(),
        ));
    }
    let ctes = combine_ctes(own_ctes, &outer);
    let _cte_guard = push_visible_ctes(&ctes);
    // A branch may not reach the enclosing query, for the reason (and at the cost) recorded on
    // `hide_outer_scopes`. A branch's own subqueries still correlate normally: they push their own
    // scope, which sits above the barrier.
    let _no_outer = super::hide_outer_scopes();
    let (tree, cols) = analyze_set_body(so.body, catalog)?;
    // The combined result's scope: one (unqualified) column per output column, so ORDER BY can
    // reference output columns by name.
    let scope: Vec<ScopedColumn> = cols
        .iter()
        .map(|(name, ty)| ScopedColumn {
            table: None,
            qualifier: String::new(),
            def: ColumnDef {
                name: name.clone(),
                ty: *ty,
                nullable: true,
            },
            qualified_only: false,
            // A set-operation output column is derived, never a composite base-table column.
            composite_type: None,
            enum_type: None,
            // A policy predicate / derived (VALUES, window) column, not a user read of a base
            // table — column-scoped SELECT never gates it.
            select_granted: true,
            whole_row_rank: super::IN_SCOPE_ORDER,
            view: None,
        })
        .collect();
    let mut order_by = Vec::with_capacity(so.order_by.len());
    for item in &so.order_by {
        // Positional reference: ORDER BY <1-based integer literal> → the Nth output column.
        // Without this, an integer literal would sort by a constant (a silent no-op).
        let expr = if let ast::Expr::Literal(ast::Value::Int(n)) = &item.expr {
            let resolved = usize::try_from(*n)
                .ok()
                .filter(|&p| p >= 1)
                .and_then(|p| cols.get(p - 1).map(|(_, ty)| (p, *ty)));
            match resolved {
                Some((pos, ty)) => TypedExpr {
                    kind: TypedExprKind::Column(pos - 1),
                    ty,
                },
                None => {
                    return Err(Error::InvalidColumnReference(format!(
                        "ORDER BY position {n} is out of range (1..={})",
                        cols.len()
                    )));
                },
            }
        } else {
            // A bare alias resolves through `scope` (output columns are in scope by name).
            analyze_expr(&item.expr, &scope, catalog, None)?
        };
        order_by.push(OrderByKey {
            expr,
            ascending: item.ascending,
            nulls: item.nulls,
        });
    }

    let (columns, column_types) = cols.into_iter().unzip();
    Ok(SetOpPlan {
        tree,
        columns,
        column_types,
        order_by,
        limit: so.limit,
        run_once,
    })
}

/// A resolved set-operation tree plus its output columns `(name, type)`.
type SetBody = (SetOpTree<SelectPlan>, Vec<(String, ColumnType)>);

/// Recursively analyze a set-operation body into a resolved tree plus its output columns
/// `(name, type)`. A `Node` requires both operands to have the same column count and a unifiable
/// per-column type; the output column **names** come from the left operand and each **type** is the
/// two branches unified (numeric branches widen, like `CASE`).
pub(super) fn analyze_set_body(
    body: ast::SelectBody,
    catalog: &dyn Catalog,
) -> Result<SetBody, Error> {
    crate::stack::check()?;
    match body {
        ast::SelectBody::Select(select) => {
            let plan = analyze_select(*select, catalog)?;
            let cols = plan
                .projection
                .iter()
                .map(|p| (p.name.clone(), p.expr.ty))
                .collect();
            Ok((SetOpTree::Leaf(Box::new(plan)), cols))
        },
        ast::SelectBody::SetOp {
            op,
            all,
            left,
            right,
        } => {
            let (ltree, lcols) = analyze_set_body(*left, catalog)?;
            let (rtree, rcols) = analyze_set_body(*right, catalog)?;
            if lcols.len() != rcols.len() {
                return Err(Error::SetOpArityMismatch {
                    context: "set operation".to_owned(),
                    expected: lcols.len(),
                    found: rcols.len(),
                });
            }
            // Unify each column's type across the two branches (names come from the left), so mixed
            // numeric branches widen — `SELECT 1 UNION SELECT 2.5` yields a NUMERIC column rather than
            // a spurious type mismatch — matching the standard. Incompatible types still error.
            // A column that is a bare `NULL` in one branch has no type of its own and takes the
            // other branch's (`SELECT NULL UNION SELECT 5` is an integer column).
            let mut cols = lcols;
            for (idx, (l, r)) in cols.iter_mut().zip(&rcols).enumerate() {
                l.1 = match (
                    column_is_untyped(&ltree, idx),
                    column_is_untyped(&rtree, idx),
                ) {
                    (true, false) => r.1,
                    (false, true) => l.1,
                    _ => unify_result_ty(Some(l.1), r.1, "set operation column")?,
                };
            }
            let mut tree = SetOpTree::Node {
                op,
                all,
                left: Box::new(ltree),
                right: Box::new(rtree),
            };
            // A column whose branches mix date/time types is promoted to the unified type in every
            // branch, so the combined rows carry one value type (DATE and TIMESTAMP rows of a
            // TIMESTAMPTZ column all become instants).
            for (idx, (_, ty)) in cols.iter().enumerate() {
                promote_set_column(&mut tree, idx, *ty);
            }
            Ok((tree, cols))
        },
    }
}

/// Whether output column `idx` of a set-operation operand is untyped: a bare `NULL` in a single
/// `SELECT`. A nested set operation has resolved its columns already (two untyped branches give
/// `TEXT`), so it never is.
fn column_is_untyped(tree: &SetOpTree<SelectPlan>, idx: usize) -> bool {
    match tree {
        SetOpTree::Leaf(plan) => plan
            .projection
            .get(idx)
            .is_some_and(|p| super::typecheck::is_null_literal(&p.expr)),
        SetOpTree::Node { .. } => false,
    }
}

/// Promote output column `idx` of every leaf in a set-operation tree to the date/time type `ty`
/// (see [`promote_temporal`]); a leaf whose column already has that type is left as is, and a bare
/// `NULL` takes the type `ty`.
fn promote_set_column(tree: &mut SetOpTree<SelectPlan>, idx: usize, ty: ColumnType) {
    crate::stack::grow_if_short(move || promote_set_column_step(tree, idx, ty));
}

/// [`promote_set_column`], with the stack to go on with.
fn promote_set_column_step(tree: &mut SetOpTree<SelectPlan>, idx: usize, ty: ColumnType) {
    match tree {
        SetOpTree::Leaf(plan) => {
            if let Some(p) = plan.projection.get_mut(idx)
                && p.expr.ty != ty
            {
                if super::typecheck::is_null_literal(&p.expr) {
                    p.expr.ty = ty;
                    return;
                }
                let placeholder = TypedExpr {
                    kind: TypedExprKind::Literal(ast::Value::Null),
                    ty,
                };
                let expr = std::mem::replace(&mut p.expr, placeholder);
                p.expr = promote_temporal(expr, ty);
            }
        },
        SetOpTree::Node { left, right, .. } => {
            promote_set_column(left, idx, ty);
            promote_set_column(right, idx, ty);
        },
    }
}

thread_local! {
    /// The views being inlined on this thread, outermost first: a view met again inside its own
    /// body is a cycle (one `CREATE OR REPLACE` can make), refused rather than inlined forever. How
    /// deep a chain of distinct views goes is bounded by the stack check of the analysis.
    static VIEWS_INLINING: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Takes the view [`resolve_view`] is inlining off [`VIEWS_INLINING`] again, however it ends.
struct InliningView;

impl Drop for InliningView {
    fn drop(&mut self) {
        VIEWS_INLINING.with(|views| views.borrow_mut().pop());
    }
}

/// The catalog key a `FROM` base looks a plain view up under, the same scheme `CREATE VIEW` stores it
/// under. An explicit qualifier names that schema; a bare name resolves like a base table — the
/// current schema first, then the bare (`public`) name. Returns `Some(key)` only when a view actually
/// exists under the resolved key, so a non-view name falls through to the caller's `TableNotFound`.
pub(super) fn view_lookup_key(
    schema: Option<&str>,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<Option<String>, Error> {
    let qualified = schema.is_some();
    let found = |schema: &str, key: String, definition: &str| {
        super::note_resolved_view(schema, name, qualified, definition);
        Some(key)
    };
    if let Some(schema) = schema {
        let key = qualified_display(schema, name);
        if !view_filed_here(catalog, &key, schema)? {
            return Ok(None);
        }
        return Ok(catalog
            .lookup_view(&key)?
            .and_then(|definition| found(schema, key, &definition)));
    }
    // In a stored definition whose names are bound, or a routine body, the name means the view of
    // its schema and nothing else.
    if let Some(schema) = catalog.bound_relation(name) {
        let key = qualified_display(&schema, name);
        if !view_filed_here(catalog, &key, &schema)? {
            return Ok(None);
        }
        let key = catalog
            .lookup_view(&key)?
            .and_then(|definition| found(&schema, key, &definition));
        if key.is_some() {
            super::note_binding(|names| names.bind_relation(name, &schema));
        }
        return Ok(key);
    }
    // Bare: try the current schema, then fall back to the bare (`public`) name.
    let bound = |schema: &str, key: Option<String>| {
        if key.is_some() {
            super::note_binding(|names| names.bind_relation(name, schema));
        }
        key
    };
    let schema = catalog.current_schema();
    let current = qualified_display(&schema, name);
    if current != name
        && view_filed_here(catalog, &current, &schema)?
        && let Some(definition) = catalog.lookup_view(&current)?
    {
        return Ok(bound(&schema, found(&schema, current, &definition)));
    }
    if !view_filed_here(catalog, name, nusadb_core::PUBLIC_SCHEMA)? {
        return Ok(None);
    }
    let key = catalog
        .lookup_view(name)?
        .and_then(|definition| found(nusadb_core::PUBLIC_SCHEMA, name.to_owned(), &definition));
    Ok(bound(nusadb_core::PUBLIC_SCHEMA, key))
}

/// Whether the view catalog key `key`, made from a name in `schema`, is that schema's view. A
/// default-schema view may hold a dot in its own name (`"app.v"`), and its key then reads like view
/// `v` of schema `app`: a dotted key is the schema's it was recorded in. One an earlier release
/// filed without a record reads as either, as it always did.
///
/// # Errors
/// Propagates catalog errors.
pub(super) fn view_filed_here(
    catalog: &dyn Catalog,
    key: &str,
    schema: &str,
) -> Result<bool, Error> {
    if !key.contains('.') {
        return Ok(true);
    }
    Ok(catalog
        .view_filed_in(key)?
        .is_none_or(|filed| filed == schema))
}

/// The columns of the plain view `name` (in `schema`, or found through the search path), as
/// `SELECT *` from it reads them, each nullable; `None` when no view has that name.
///
/// The role needs some privilege on the view, as for a table's columns, and must be able to read
/// it, which reads the view's tables as the role.
///
/// # Errors
/// `42501` naming the view alone when the role may not see or read it.
pub(super) fn view_result_schema(
    schema: Option<&str>,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<Option<TableSchema>, Error> {
    let candidates: Vec<String> =
        schema.map_or_else(|| catalog.search_path(), |schema| vec![schema.to_owned()]);
    let mut found = None;
    for candidate in candidates {
        let key = super::qualified_display(&candidate, name);
        if catalog.lookup_view(&key)?.is_some() && view_filed_here(catalog, &key, &candidate)? {
            found = Some(candidate);
            break;
        }
    }
    let Some(view_schema) = found else {
        return Ok(None);
    };
    let mut view = TableSchema {
        schema: view_schema,
        id: nusadb_core::TableId(0),
        name: name.to_owned(),
        columns: Vec::new(),
    };
    super::dcl::require_table_metadata_access(catalog, &view)?;
    let refused = || {
        Error::PermissionDenied(format!(
            "may not read view `{}` to see its columns",
            super::qualified_display(&view.schema, &view.name)
        ))
    };
    let select = ast::Select {
        with: Vec::new(),
        distinct: None,
        projection: vec![ast::SelectItem::Wildcard],
        from: Some(ast::FromClause {
            base: ast::TableRef {
                schema: Some(view.schema.clone()),
                name: name.to_owned(),
                alias: None,
                subquery: None,
                values: None,
                set_op: None,
                lateral: false,
                column_aliases: Vec::new(),
                with_ordinality: false,
                only: false,
                sample: None,
            },
            joins: Vec::new(),
        }),
        filter: None,
        group_by: ast::GroupBy::Expressions(Vec::new()),
        having: None,
        order_by: Vec::new(),
        limit: None,
        limit_with_ties: false,
        offset: None,
        limit_param: None,
        offset_param: None,
        lock: None,
    };
    let plan = analyze_select(select, catalog).map_err(|e| match e {
        Error::PermissionDenied(_) => refused(),
        other => other,
    })?;
    view.columns = plan
        .projection
        .into_iter()
        .map(|p| nusadb_core::ColumnDef {
            name: p.name,
            ty: p.expr.ty,
            nullable: true,
        })
        .collect();
    Ok(Some(view))
}

/// What answers for a sequence the query of the view `key` names by a computed value (see
/// [`super::answering_for_sequences`]): the view, whose owner the sequence is checked against, and
/// the default schema, where a name without a schema is looked up. A view keeps no search path.
fn view_answerer(key: &str) -> std::sync::Arc<super::RoutineNames> {
    let (schema, name) = super::split_qualified(key);
    std::sync::Arc::new(super::RoutineNames {
        of: Some(super::RoutineOf::View {
            schema: schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned(),
            name: name.to_owned(),
        }),
        ..super::RoutineNames::default()
    })
}

/// Resolve a non-materialized view name to its analyzed body by parsing + analyzing its stored SQL,
/// so it can be inlined in place of a `FROM` base. Errors with `TableNotFound` if `name` is
/// neither a base table nor a view, or `42P17` if the view reads itself through its own body.
pub(super) fn resolve_view(name: &str, catalog: &dyn Catalog) -> Result<SelectPlan, Error> {
    let Some(sql) = catalog.lookup_view(name)? else {
        return Err(Error::TableNotFound {
            name: name.to_owned(),
        });
    };
    if VIEWS_INLINING.with(|views| views.borrow().iter().any(|v| v == name)) {
        return Err(Error::Coded {
            message: format!("infinite recursion detected in the definition of view \"{name}\""),
            sqlstate: "42P17",
        });
    }
    VIEWS_INLINING.with(|views| views.borrow_mut().push(name.to_owned()));
    let _inlining = InliningView;
    let _own_reads = super::inlining_view(name);
    // The body means what it meant at `CREATE VIEW`: a relation the querying statement declares is
    // not in its scope.
    let no_query_names = push_visible_ctes(&[]);
    // The body's names are the view's own, not those of a definition that reads it.
    let _not_the_readers = super::pause_bindings();
    // A view made with its names bound reads what they were bound to, whoever reads it; one made
    // without a record (by an earlier release) resolves through the reader's path, as it always did.
    let bindings = catalog.lookup_view_bindings(name, &sql)?;
    // The body reads its relations as the view's owner, for a view that runs with its owner's
    // rights, and otherwise as the session, also where a view that runs as its owner reads it.
    let role = catalog.view_definer(name)?;
    let result = super::answering_to(role, || match crate::parse(&sql) {
        // A view made without a record resolves its relation names through the reader's path, as
        // it always did, and calls the default schema's functions, the only ones there were when
        // it was made.
        Ok(ast::Statement::Select(sel)) => super::reading_stored_text(true, || {
            // The view answers for a sequence its query names by a computed value.
            super::answering_for_sequences(view_answerer(name), || {
                analyze_select(
                    sel,
                    &super::view_path::Bound::new(
                        catalog.catalog_for_stored_sql(),
                        bindings.unwrap_or_default(),
                    ),
                )
            })
        }),
        Ok(_) => Err(Error::Internal(format!(
            "view `{name}` definition is not a SELECT"
        ))),
        Err(e) => Err(e),
    });
    drop(no_query_names);
    result
}

thread_local! {
    /// The CTEs lexically visible at the current point, one frame per enclosing query block. A
    /// subquery (scalar / `IN` / `EXISTS` / quantified) or a set-operation branch has no `WITH` of its
    /// own, so it inherits the enclosing block's CTEs from the top frame here — making
    /// `WITH a AS (…) SELECT … WHERE x IN (SELECT … FROM a)` resolve `a`.
    static VISIBLE_CTES: std::cell::RefCell<Vec<Vec<ResolvedCte>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Make `ctes` the visible CTE frame for the duration of the returned guard, so any subquery /
/// set-operation branch analyzed within the current block inherits them. Popped on drop.
#[must_use]
fn push_visible_ctes(ctes: &[ResolvedCte]) -> VisibleCtesGuard {
    VISIBLE_CTES.with(|s| s.borrow_mut().push(ctes.to_vec()));
    VisibleCtesGuard
}

struct VisibleCtesGuard;

impl Drop for VisibleCtesGuard {
    fn drop(&mut self) {
        VISIBLE_CTES.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

/// The CTEs visible where a SQL function is called, for its arguments to read them again inside
/// the body inlined there ([`with_cte_frame`]).
pub(super) struct CteFrame(Vec<ResolvedCte>);

/// The CTEs visible here (see [`CteFrame`]).
pub(super) fn cte_frame_here() -> CteFrame {
    CteFrame(visible_ctes())
}

/// Run `analyze` with the CTEs of `frame` visible, and only those; an empty frame shows none (the
/// body of a SQL function names only relations of the database, as a view's does).
pub(super) fn with_cte_frame<T>(frame: &CteFrame, analyze: impl FnOnce() -> T) -> T {
    let _frame = push_visible_ctes(&frame.0);
    analyze()
}

/// A frame of no CTEs (see [`with_cte_frame`]).
pub(super) const fn no_cte_frame() -> CteFrame {
    CteFrame(Vec::new())
}

/// The CTEs lexically visible at the current point (the top [`VISIBLE_CTES`] frame); empty at the top
/// level. A nested `analyze_select` (a subquery, or a set-operation branch) inherits these.
fn visible_ctes() -> Vec<ResolvedCte> {
    VISIBLE_CTES.with(|s| s.borrow().last().cloned().unwrap_or_default())
}

pub(super) fn analyze_select(sel: ast::Select, catalog: &dyn Catalog) -> Result<SelectPlan, Error> {
    crate::stack::check()?;
    // A subquery inherits the enclosing block's visible CTEs (pushed by `analyze_select_scoped`); the
    // top-level call sees an empty frame.
    analyze_select_scoped(sel, catalog, &visible_ctes())
}

/// Like [`analyze_select`] but with `outer_ctes` — the CTEs of any enclosing `WITH` clause already
/// resolved — in scope, so a CTE body can reference an earlier sibling CTE (`WITH a AS (…), b AS
/// (SELECT … FROM a) …`). The top-level call passes an empty slice.
#[allow(
    clippy::too_many_lines,
    reason = "flat clause-by-clause SELECT resolution (FROM/GROUP/projection/DISTINCT/HAVING/ORDER); \
              its length tracks the SQL surface, not branching complexity"
)]
fn analyze_select_scoped(
    mut sel: ast::Select,
    catalog: &dyn Catalog,
    outer_ctes: &[ResolvedCte],
) -> Result<SelectPlan, Error> {
    let _nesting = SelectNesting::enter();
    // `FOR UPDATE` / `FOR SHARE` is validated against the resolved shape just before the
    // plan is returned (below), once joins/aggregation/etc. are known.
    // Plain DISTINCT de-dups all output columns; DISTINCT ON (keys) keeps the first source row per
    // key tuple. The ON keys are resolved against the column scope below, once it is built.
    let (distinct, distinct_on_exprs) = match sel.distinct.take() {
        None => (false, Vec::new()),
        Some(ast::Distinct::All) => (true, Vec::new()),
        // A bare name that names an output column means that column, as in `ORDER BY`.
        Some(ast::Distinct::On(exprs)) => (
            false,
            exprs
                .into_iter()
                .map(|expr| match &expr {
                    ast::Expr::Column(name) => output_column(name, &sel.projection)
                        .first()
                        .map_or_else(|| expr.clone(), |found| (*found).clone()),
                    _ => expr,
                })
                .collect(),
        ),
    };
    // A data-modifying CTE's target may not be read elsewhere in this statement: forbid
    // every such target for the rest of this block's analysis (CTE siblings and the body, including
    // their subqueries, which all resolve base tables through `resolve_table`). Each modifying CTE
    // lifts its own target while it is analyzed.
    let dml_targets: Vec<String> = sel
        .with
        .iter()
        .filter_map(|c| match &c.body {
            ast::CteBody::Modifying(stmt) => dml_target_name(stmt).map(str::to_owned),
            ast::CteBody::Query(_) => None,
        })
        .collect();
    let _forbid = (!dml_targets.is_empty()).then(|| super::forbid_dml_targets(&dml_targets));
    // Resolve `WITH` CTEs so the FROM base can reference them. Recursive CTEs also
    // yield fixpoint defs threaded into the plan and materialized at execution; data-modifying CTEs
    // yield run-once defs whose RETURNING rows are bound to the synthetic table.
    let (own_ctes, recursive_ctes, modifying_ctes) = analyze_ctes(
        &sel.with,
        catalog,
        outer_ctes,
        super::cte_refs::Body::Select(&sel),
    )?;
    // The CTEs visible to this block's FROM: its own (which shadow same-named enclosing ones), then
    // the enclosing `outer_ctes`.
    let ctes = combine_ctes(own_ctes, outer_ctes);
    // Make them the visible frame for any subquery in this block's projection / WHERE / HAVING /
    // ORDER BY (and FROM-derived tables), so a subquery with no `WITH` of its own still resolves them.
    let _cte_guard = push_visible_ctes(&ctes);
    // Resolve FROM (base + joins) and the column scope; ordinals throughout
    // index the concatenated joined row.
    let ResolvedFrom {
        table,
        base_cte,
        expanded_lock_tables,
        base_is_real_table,
        joins,
        scope: scope_vec,
    } = resolve_from(
        sel.from.as_ref(),
        sel.filter.as_ref(),
        sel.lock.is_some(),
        catalog,
        &ctes,
    )?;
    let scope: &[ScopedColumn] = &scope_vec;

    // Resolve `GROUP BY` (incl. ROLLUP/CUBE/GROUPING SETS). `group_keys` is the union of
    // every column mentioned by any grouping set, in first-seen declared order; each key also forms
    // a leading column of the synthesized post-aggregation row. `grouping_sets` records, for each
    // set, the indices into `group_keys` it activates (empty for a plain `GROUP BY`). v1: keys must
    // be column references.
    let mut group_keys: Vec<TypedExpr> = Vec::new();
    let mut grouping_sets: Vec<Vec<usize>> = Vec::new();
    match expand_grouping(&sel.group_by)? {
        GroupingSpec::Plain(keys) => {
            for key in &keys {
                intern_group_key(key, &sel.projection, scope, catalog, &mut group_keys)?;
            }
        },
        GroupingSpec::Sets(sets) => {
            for set in &sets {
                let mut indices: Vec<usize> = Vec::with_capacity(set.len());
                for col in set {
                    let slot =
                        intern_group_key(col, &sel.projection, scope, catalog, &mut group_keys)?;
                    if !indices.contains(&slot) {
                        indices.push(slot);
                    }
                }
                grouping_sets.push(indices);
            }
        },
    }

    // Aggregate sink — shared across the whole query block. Populated first by the window pass (a
    // grouping aggregate inside a window's PARTITION/ORDER, e.g. `rank() OVER (ORDER BY sum(x))`) and
    // then by the projection; both extract into the same sink so every aggregate has a stable slot.
    let mut aggregates: Vec<AggregateCall> = Vec::new();

    // Window functions: extract them from the projection, resolving each against the
    // source scope, and rewrite each occurrence to reference a synthetic appended column. The
    // executor's Window operator appends one column per window after the source (or, when the query
    // also aggregates, the post-aggregation) columns.
    let mut windows: Vec<WindowExpr> = Vec::new();
    let projection_items = rewrite_window_items(
        sel.projection,
        scope,
        catalog,
        &mut windows,
        Some(&mut aggregates),
    )?;
    // Project against the source scope extended with one synthetic column per window (so the
    // rewritten references resolve to the appended ordinals). `*` still expands source columns only.
    let source_len = scope.len();
    let projection_scope: Vec<ScopedColumn> = scope
        .iter()
        .cloned()
        .chain(windows.iter().enumerate().map(|(i, w)| ScopedColumn {
            table: None,
            qualifier: String::new(),
            def: ColumnDef {
                name: window_col_name(i),
                ty: w.result_ty,
                nullable: true,
            },
            qualified_only: false,
            // A window output column is derived, never a composite base-table column.
            composite_type: None,
            enum_type: None,
            // A policy predicate / derived (VALUES, window) column, not a user read of a base
            // table — column-scoped SELECT never gates it.
            select_granted: true,
            whole_row_rank: super::IN_SCOPE_ORDER,
            view: None,
        }))
        .collect();

    // Projection. As a side effect, aggregate calls are extracted into
    // `aggregates` (already seeded by the window pass above) and replaced with `AggregateRef(idx)`.
    let mut projection = analyze_projection(
        projection_items,
        &projection_scope,
        catalog,
        &mut aggregates,
        source_len,
    )?;
    let filter = analyze_predicate(sel.filter, scope, catalog)?;
    // Row-level security: fold the base table's applicable policies into the filter for a
    // non-superuser (single-table only; joins over an RLS table are refused). Runs per query block,
    // so subqueries enforce their own base independently.
    let filter = apply_rls(
        filter,
        table.as_ref(),
        !joins.is_empty(),
        sel.lock.is_some(),
        scope,
        catalog,
    )?;

    // Set-returning functions expand rows, so v1 supports exactly one per projection and not
    // combined with aggregation/grouping/windows/DISTINCT (each would need a second evaluation phase).
    let srf_count = projection
        .iter()
        .filter(|p| matches!(p.expr.kind, TypedExprKind::SetReturning { .. }))
        .count();
    if srf_count > 1 {
        return Err(Error::Unsupported(
            "more than one set-returning function in a SELECT list is not supported yet".to_owned(),
        ));
    }
    if srf_count == 1
        && (!group_keys.is_empty()
            || !aggregates.is_empty()
            || !grouping_sets.is_empty()
            || !windows.is_empty()
            || distinct)
    {
        return Err(Error::Unsupported(
            "a set-returning function with GROUP BY / aggregation / window / DISTINCT is not \
             supported yet"
                .to_owned(),
        ));
    }
    // Some set-returning functions produce more than one column per row: a *pair* function
    // (`jsonb_each`) yields `(key, value)`, and a multi-array `UNNEST(a, b, ...)` yields one column
    // per array. The primary column is this projection item; the rest `ProjectSet` appends after
    // every other column. They land side by side only when the function is the *last* item — which is
    // how the `FROM jsonb_each(doc)` / `FROM UNNEST(a, b)` desugaring builds it, and how
    // `SELECT id, jsonb_each(doc)` reads. Anywhere earlier the appended columns would be separated
    // from the primary by the items after it, so refuse rather than emit that shape.
    let extra_columns = srf_extra_columns(&projection);
    if !extra_columns.is_empty()
        && !matches!(projection.last(), Some(last)
            if matches!(last.expr.kind, TypedExprKind::SetReturning { .. }))
    {
        return Err(Error::Unsupported(
            "a set-returning function that produces more than one column (jsonb_each / \
             jsonb_each_text / multi-array unnest) must be the last item in its SELECT list; the \
             extra columns are appended after it"
                .to_owned(),
        ));
    }

    // A `SELECT` aggregates when it has `GROUP BY` keys (incl. grouping sets) or aggregate calls
    // (the sink may already hold aggregates a window's PARTITION/ORDER pulled in above).
    let aggregated = !group_keys.is_empty() || !aggregates.is_empty() || !grouping_sets.is_empty();
    // A window function over aggregated rows runs after the GROUP BY / scalar-aggregate stage
    // (`rank() OVER (ORDER BY sum(x)) … GROUP BY …`): the planner places the Window operator above
    // the aggregate and its expressions are rebased onto the post-aggregation row below. Grouping
    // sets (ROLLUP/CUBE/GROUPING SETS) grow the aggregate sink during rebase (each GROUPING(...)
    // appends a slot), which would shift the window-column base — so that rarer combination stays
    // unsupported for now.
    if !windows.is_empty() && !grouping_sets.is_empty() {
        return Err(Error::Unsupported(
            "window functions together with GROUPING SETS / ROLLUP / CUBE are not supported yet"
                .to_owned(),
        ));
    }

    // Resolve DISTINCT ON keys against the source scope. They keep the first source row per
    // key tuple, so they reference source columns — only meaningful for a non-aggregated SELECT.
    let distinct_on = if distinct_on_exprs.is_empty() {
        Vec::new()
    } else if aggregated {
        return Err(Error::Unsupported(
            "SELECT DISTINCT ON together with GROUP BY / aggregation is not supported".to_owned(),
        ));
    } else {
        distinct_on_exprs
            .iter()
            .map(|expr| analyze_expr(expr, scope, catalog, None))
            .collect::<Result<Vec<_>, _>>()?
    };

    // HAVING — post-aggregation predicate; only valid when aggregating, and may
    // introduce new aggregates (e.g. `HAVING COUNT(*) > 1`).
    let mut having = match sel.having {
        Some(expr) => {
            if !aggregated {
                return Err(Error::InvalidStatement(
                    "HAVING requires GROUP BY or an aggregate function".to_owned(),
                ));
            }
            let typed = analyze_projection_expr(&expr, scope, catalog, &mut aggregates)?;
            if typed.ty != ColumnType::Bool {
                return Err(Error::TypeMismatch {
                    context: "HAVING clause".to_owned(),
                    expected: ColumnType::Bool,
                    found: typed.ty,
                });
            }
            Some(typed)
        },
        None => None,
    };

    // ORDER BY. For an aggregated SELECT, keys reference the post-aggregation
    // row (and may introduce aggregates); otherwise they reference source rows.
    let mut order_by = Vec::with_capacity(sel.order_by.len());
    for item in &sel.order_by {
        let expr = resolve_order_by_key(
            &item.expr,
            &projection,
            scope,
            catalog,
            aggregated,
            &mut aggregates,
        )?;
        order_by.push(OrderByKey {
            expr,
            ascending: item.ascending,
            nulls: item.nulls,
        });
    }

    // A sort key that is (or contains) the set-returning SELECT item can only be ordered AFTER
    // `ProjectSet` expands it — its values do not exist on the source row. When any key is the SRF
    // item, rewrite EVERY key to the output column of the projection item it matches and mark the
    // plan to sort above the projection; a key matching no projected item would reference a source
    // row the post-projection sort no longer sees, so it is refused loudly.
    let sort_after_projection = order_by
        .iter()
        .any(|k| matches!(k.expr.kind, TypedExprKind::SetReturning { .. }));
    if sort_after_projection {
        for key in &mut order_by {
            let Some(pos) = projection.iter().position(|p| p.expr == key.expr) else {
                return Err(Error::Unsupported(
                    "ORDER BY beside a set-returning SELECT item may only reference the selected \
                     columns"
                        .to_owned(),
                ));
            };
            let ty = projection.get(pos).map_or(key.expr.ty, |p| p.expr.ty);
            key.expr = TypedExpr {
                kind: TypedExprKind::Column(pos),
                ty,
            };
        }
    }

    // Rebase output expressions onto the synthesized post-aggregation row
    // `[group keys ++ aggregate results]`: group-key columns become
    // `AggregateRef(k)`, aggregate refs shift past the group keys, and any
    // other bare column is rejected (it is neither grouped nor aggregated).
    if aggregated {
        // The post-aggregation row width `[group keys ++ aggregates]`. A plain GROUP BY / scalar
        // aggregate never grows the sink during rebase (only grouping sets do, and those are rejected
        // with windows), so this is the final width — the base at which the Window operator appends
        // its output columns.
        let post_agg_width = group_keys.len() + aggregates.len();
        let mut ctx = AggRebase {
            group_keys: &group_keys,
            num_group_keys: group_keys.len(),
            grouping_sets: &grouping_sets,
            aggregates: &mut aggregates,
            source_len,
            post_agg_width,
        };
        for proj in &mut projection {
            rebase_onto_aggregation(&mut proj.expr, &mut ctx)?;
        }
        if let Some(having) = having.as_mut() {
            rebase_onto_aggregation(having, &mut ctx)?;
        }
        for key in &mut order_by {
            rebase_onto_aggregation(&mut key.expr, &mut ctx)?;
        }
        // A window over aggregated rows runs on the post-aggregation row, so its PARTITION / ORDER /
        // argument / FILTER expressions rebase onto it too — a grouped column becomes its key slot
        // and a grouping aggregate its shifted `AggregateRef`, exactly as the projection's do.
        // Every sub-expression of the window must be listed here: one left out keeps its source
        // ordinals and is then read against a different row, which lands on a same-typed column and
        // answers wrongly in silence rather than failing.
        for window in &mut windows {
            for part in &mut window.partition {
                rebase_onto_aggregation(part, &mut ctx)?;
            }
            for key in &mut window.order {
                rebase_onto_aggregation(&mut key.expr, &mut ctx)?;
            }
            for arg in &mut window.args {
                rebase_onto_aggregation(arg, &mut ctx)?;
            }
            if let Some(filter) = window.filter.as_mut() {
                rebase_onto_aggregation(filter, &mut ctx)?;
            }
        }
    }

    // Resolve the base table's indexes so the planner can consider an index scan. Done here,
    // while the catalog is in hand; the planner is pure and only sees the resolved metadata.
    // Only a real catalog table has them: a CTE resolved under its own name would otherwise be
    // scanned through the index of a table it shadows.
    let catalog_table = table.as_ref().filter(|_| base_is_real_table);
    // The columns the `WHERE` and `ORDER BY` read, which bound which partial indexes are worth
    // resolving (the base table's columns lead the row, so their ordinals are the table's own).
    let mut referenced = Vec::new();
    if let Some(filter) = &filter {
        crate::planner::collect_columns(filter, &mut referenced);
    }
    for key in &order_by {
        crate::planner::collect_columns(&key.expr, &mut referenced);
    }
    let indexes = resolve_table_indexes(catalog_table, catalog, Some(&referenced))?;
    // Fetch the base table's ANALYZE stats for cost-based planning: the index-vs-scan choice
    // for the base scan, alone or under a join. `None` leaves planning heuristic.
    let table_stats = match catalog_table {
        Some(schema) => catalog.table_stats_in(&schema.schema, &schema.name)?,
        None => None,
    };
    // The `O(1)` approximate row count of the same single base table — the vectorized-routing
    // cardinality fallback the planner uses when there are no `ANALYZE` stats (so a large un-analyzed
    // table still vectorizes). `0` (the default / no cheap estimate) leaves the fallback off.
    let approx_scan_rows = match (catalog_table, joins.is_empty()) {
        (Some(schema), true) => match catalog.approx_row_count_in(&schema.schema, &schema.name)? {
            0 => None,
            n => Some(n),
        },
        _ => None,
    };

    // `FOR UPDATE` / `FOR SHARE`: allowed only on a single base table with no
    // join / aggregate / GROUP BY / DISTINCT / window and a subquery-free predicate, so the executor
    // can lock exactly the matched base rows.
    let plain_clauses = joins.is_empty()
        && !distinct
        && distinct_on.is_empty()
        && aggregates.is_empty()
        && group_keys.is_empty()
        && grouping_sets.is_empty()
        && windows.is_empty()
        && having.is_none()
        && recursive_ctes.is_empty()
        && modifying_ctes.is_empty();
    let simple_shape = table.is_some() && base_cte.is_none() && plain_clauses;
    // An inheritance parent's scan expands over its descendants (`base_cte` carries the union),
    // but the lock targets are still known base tables — the parent plus each kept descendant —
    // so `FOR UPDATE` stays supported: the executor locks the matched rows in every one.
    let lockable_shape = simple_shape || (!expanded_lock_tables.is_empty() && plain_clauses);
    // The single base table's exposed name (its alias if aliased, else the name as written) — what a
    // `FOR UPDATE OF <name>` must match. `None` when there is no FROM (then any OF is rejected).
    let base_qualifier = sel
        .from
        .as_ref()
        .map(|f| f.base.alias.clone().unwrap_or_else(|| f.base.name.clone()));
    // `TABLESAMPLE` applies to a real base table's scan. A CTE/view/derived base has no base scan
    // to sample, and an inheritance-expanded parent samples per branch — refused loudly until
    // built. A sampled JOIN input is likewise refused (the parser attaches the clause per factor).
    let sample = sel.from.as_ref().and_then(|f| f.base.sample.clone());
    if sample.is_some() && table.is_none() && expanded_lock_tables.is_empty() {
        return Err(Error::Unsupported(
            "TABLESAMPLE is supported on a base table only (not a CTE, view, or derived table)"
                .to_owned(),
        ));
    }
    if let Some(f) = sel.from.as_ref()
        && f.joins.iter().any(|j| j.table.sample.is_some())
    {
        return Err(Error::Unsupported(
            "TABLESAMPLE on a JOIN input is not supported".to_owned(),
        ));
    }
    // An information_schema view is computed, not stored: it has no rows to lock.
    if sel.lock.is_some()
        && sel.from.as_ref().is_some_and(|f| {
            crate::planner::InfoSchemaView::from_table_ref(f.base.schema.as_deref(), &f.base.name)
                .is_some()
        })
    {
        return Err(Error::Unsupported(
            "FOR UPDATE / FOR SHARE cannot lock the rows of an information_schema view".to_owned(),
        ));
    }
    let row_lock = analyze_row_lock(
        sel.lock.as_ref(),
        lockable_shape,
        filter.as_ref(),
        base_qualifier.as_deref(),
    )?;
    if row_lock.is_some()
        && let Some(base) = sel.from.as_ref().map(|f| &f.base)
    {
        require_lock_privilege(base, catalog)?;
    }
    // The lock targets for the expanded-parent case; empty when `table` itself is the one target.
    let lock_tables = if row_lock.is_some() && !simple_shape {
        expanded_lock_tables
    } else {
        Vec::new()
    };

    // `FETCH FIRST n ROWS WITH TIES`: the tie set is defined by the ORDER BY, and
    // the tie trim runs on the sorted, pre-projection rows. It therefore requires an ORDER BY and is
    // not yet supported alongside DISTINCT / DISTINCT ON or a set-returning projection, which change
    // row identity above the sort. (`WITH TIES` without a row count is the same as fetching all rows.)
    unbound_row_count(sel.limit_param)?;
    unbound_row_count(sel.offset_param)?;
    let limit_with_ties = sel.limit_with_ties && sel.limit.is_some();
    if limit_with_ties {
        if order_by.is_empty() {
            return Err(Error::InvalidStatement(
                "FETCH FIRST ... WITH TIES requires an ORDER BY clause".to_owned(),
            ));
        }
        if distinct || !distinct_on.is_empty() {
            return Err(Error::Unsupported(
                "FETCH FIRST ... WITH TIES is not yet supported with DISTINCT / DISTINCT ON"
                    .to_owned(),
            ));
        }
        if projection
            .iter()
            .any(|p| matches!(p.expr.kind, TypedExprKind::SetReturning { .. }))
        {
            return Err(Error::Unsupported(
                "FETCH FIRST ... WITH TIES is not yet supported with a set-returning projection"
                    .to_owned(),
            ));
        }
    }

    Ok(SelectPlan {
        table,
        values: Vec::new(),
        set_op_source: None,
        from_cte: base_cte.map(Box::new),
        joins,
        distinct,
        distinct_on,
        projection,
        filter,
        order_by,
        sort_after_projection,
        limit: sel.limit,
        limit_with_ties,
        offset: sel.offset,
        group_keys,
        grouping_sets,
        windows,
        having,
        aggregates,
        indexes,
        table_stats,
        approx_scan_rows,
        recursive_ctes,
        modifying_ctes,
        row_lock,
        lock_tables,
        sample,
        ordinality: false,
        extra_columns,
    })
}

/// The types of the extra columns a set-returning function in `projection` appends after its primary
/// output column, in order — empty for an ordinary single-column call. A *pair* function
/// (`jsonb_each`) appends its one value column; a multi-array `UNNEST(a, b, ...)` appends one column
/// per further array, each typed by that array's element type. The caller has already established
/// that at most one set-returning function is present.
fn srf_extra_columns(projection: &[Projection]) -> Vec<ColumnType> {
    projection
        .iter()
        .find_map(|p| match &p.expr.kind {
            TypedExprKind::SetReturning { func, args } => Some(match func.pair_value_type() {
                // A pair function (`jsonb_each`) appends its single value column.
                Some(vt) => vec![vt],
                // Columns 2..N of a multi-array unnest, each the further array's element type. A
                // single-array unnest has no further arrays, so this yields an empty vec.
                None if matches!(func, ast::SetReturningFunc::Unnest) => args
                    .iter()
                    .skip(1)
                    .map(|a| match a.ty {
                        ColumnType::Array(elem) => elem.column_type(),
                        other => other,
                    })
                    .collect(),
                None => Vec::new(),
            }),
            _ => None,
        })
        .unwrap_or_default()
}

/// The set-returning function in `projection`, if any — used to derive the default names of the
/// columns it appends. The caller has already established that at most one is present.
fn srf_projection_func(projection: &[Projection]) -> Option<ast::SetReturningFunc> {
    projection.iter().find_map(|p| match p.expr.kind {
        TypedExprKind::SetReturning { func, .. } => Some(func),
        _ => None,
    })
}

/// Resolve a base table's catalog indexes to planner [`IndexMeta`] — mapping each index's key
/// column names to ordinals into `schema.columns`. An index naming a column that does not
/// resolve is skipped (it cannot be matched safely). Returns empty for a CTE / no-`FROM` base.
///
/// A partial index carries its resolved predicate. `referenced`, when given, lists the columns the
/// query's `WHERE` and `ORDER BY` read: a partial index whose predicate reads a column not among
/// them cannot have it implied, so it is left out (that keeps a point query on a table with many
/// partial indexes cheap to plan). One whose leading column is not among them is kept, as a `WHERE`
/// that implies its predicate may read it whole.
fn resolve_table_indexes(
    table: Option<&TableSchema>,
    catalog: &dyn Catalog,
    referenced: Option<&[usize]>,
) -> Result<Vec<IndexMeta>, Error> {
    let Some(schema) = table else {
        return Ok(Vec::new());
    };
    let infos = catalog.list_indexes_in(&schema.schema, &schema.name)?;
    let mut out = Vec::with_capacity(infos.len());
    let mut predicates = None;
    for info in infos {
        let predicate = match &info.predicate {
            Some(sql) => match predicates
                .get_or_insert_with(|| crate::executor::partial_index_predicates(schema))
                .get(sql)
            {
                // Implying the predicate takes a condition on every column it reads.
                Some((_, columns))
                    if referenced.is_some_and(|r| !columns.iter().all(|c| r.contains(c))) =>
                {
                    continue;
                },
                Some((conjuncts, _)) => Some(conjuncts),
                // A predicate the write path cannot evaluate either: never scan the index.
                None => continue,
            },
            None => None,
        };
        if !info.key_exprs.is_empty() {
            // Keyed on expressions: resolve each against the table, exactly as writes compute the
            // key. One that no longer analyzes makes the index unusable for scans, and so does one
            // whose value depends on the session or the moment (`now()`, `random()`, the time
            // zone): the key a write stored would not be the one a lookup computes.
            let key_exprs: Result<Vec<TypedExpr>, Error> = info
                .key_exprs
                .iter()
                .map(|sql| super::analyze_index_key_expr(sql, schema, catalog))
                .collect();
            if let Ok(key_exprs) = key_exprs
                && key_exprs.iter().all(super::expr_is_index_immutable)
            {
                out.push(IndexMeta {
                    name: info.name,
                    columns: Vec::new(),
                    key_exprs,
                    unique: info.unique,
                    predicate,
                });
            }
            continue;
        }
        let mut columns = Vec::with_capacity(info.columns.len());
        let mut ok = true;
        for col in &info.columns {
            let Some(ord) = schema.columns.iter().position(|c| &c.name == col) else {
                ok = false;
                break;
            };
            columns.push(ord);
        }
        if ok && !columns.is_empty() {
            out.push(IndexMeta {
                name: info.name,
                columns,
                key_exprs: Vec::new(),
                unique: info.unique,
                predicate,
            });
        }
    }
    Ok(out)
}

/// The most relations one `FROM` clause may join (its base and its joins together). The joins are
/// built one inside the other without recursion, and later code (dropping the plan among it) walks
/// them with one recursive step per join where no stack check runs, so the list is bounded far
/// below what any stack would have to hold; planning and running the joins check the stack.
const MAX_JOINED_RELATIONS: usize = 4096;

/// A `WITH`-clause CTE resolved to its output schema + how the outer query consumes it.
#[derive(Clone)]
pub(super) struct ResolvedCte {
    /// CTE name; the `FROM` base matches against this.
    name: String,
    /// Synthetic output schema (column names + types) the CTE exposes to the outer query. For a
    /// recursive CTE the schema carries the synthetic table id it is bound to.
    schema: TableSchema,
    /// How the planner/executor sources the CTE's rows.
    source: CteSource,
    /// How many queries sit one inside the other where this CTE is inlined: its body's own
    /// derived tables and subqueries, and those of the inline CTEs it reads. Zero for a CTE that is
    /// not inlined. See [`MAX_INLINE_CTE_DEPTH`].
    inline_depth: usize,
}

/// How a [`ResolvedCte`]'s rows are produced.
#[derive(Clone)]
enum CteSource {
    /// Non-recursive: the planned body, inlined as the FROM base by the planner. Shared, not
    /// copied, between the frames of CTEs that see it (a `SelectPlan` is large, and a body is
    /// copied once more each time it is inlined).
    Inline(std::rc::Rc<SelectPlan>),
    /// Recursive: the CTE resolves to the synthetic table id in its `schema`, materialized
    /// to a fixpoint at execution; the def is carried separately in [`SelectPlan::recursive_ctes`].
    Recursive,
    /// Data-modifying: an `INSERT`/`UPDATE … RETURNING` run once at execution; the CTE
    /// resolves to the synthetic table id in its `schema`, bound to the statement's RETURNING rows.
    /// The def (the DML plan) is carried separately in [`SelectPlan::modifying_ctes`].
    Modifying,
    /// Computed once: a non-recursive CTE the query reads more than once. Its body is planned as a
    /// `SELECT` def carried in [`SelectPlan::modifying_ctes`], run a single time, and its rows bound
    /// to the synthetic table id in its `schema`, which every reference reads, as the reference
    /// engine computes such a CTE once: a volatile function in it hands every reference the same
    /// value, and a chain of CTEs each reading the one before several times costs one run per CTE
    /// instead of one copy of every earlier body per reference.
    ///
    /// A CTE read once whose inlining would nest deeper than [`MAX_INLINE_CTE_DEPTH`] queries is
    /// computed once the same way: the planner and the executor walk an inlined body inside the
    /// body that reads it, so a long chain of CTEs each reading the one before would otherwise be
    /// one tree as deep as the chain. Run once in order, the chain is run in pieces of bounded depth.
    Materialized,
}

/// How many queries an inlined CTE may hold one inside the other (its body's derived tables and
/// subqueries, and those of the CTEs inlined into it) before a CTE read once is computed once
/// instead (see [`CteSource::Materialized`]). Within it a CTE read once is inlined, so a filter on
/// it moves into its body, as the reference engine inlines one; past it a chain is run in pieces.
/// It keeps an inlined chain well inside the stack a statement has, and its copies few.
const MAX_INLINE_CTE_DEPTH: usize = 64;

thread_local! {
    /// The deepest nesting, counted from the start of the current CTE body's analysis (see
    /// [`inlining`]), of a query or an inlined CTE met so far; what the body's own depth is.
    static INLINED_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many `SELECT`s are being analyzed one inside the other on this thread.
    static SELECT_NESTING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// [`SELECT_NESTING`] where the current CTE body's analysis began.
    static BODY_BASE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The run-once CTE ids handed out on this thread, so no two CTEs of one statement share
    /// one, wherever in its nesting each `WITH` clause sits.
    static RUN_ONCE_IDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How deep the query being analyzed sits in the current CTE body.
fn nesting_in_body() -> usize {
    SELECT_NESTING
        .with(std::cell::Cell::get)
        .saturating_sub(BODY_BASE.with(std::cell::Cell::get))
}

/// Note that a CTE of `inline_depth` is inlined into the query being analyzed.
fn note_inlined(inline_depth: usize) {
    let depth = nesting_in_body() + inline_depth;
    INLINED_DEPTH.with(|deepest| deepest.set(deepest.get().max(depth)));
}

/// One `SELECT` being analyzed: counted in [`SELECT_NESTING`] until dropped.
struct SelectNesting;

impl SelectNesting {
    fn enter() -> Self {
        SELECT_NESTING.with(|n| n.set(n.get() + 1));
        note_inlined(0);
        Self
    }
}

impl Drop for SelectNesting {
    fn drop(&mut self) {
        SELECT_NESTING.with(|n| n.set(n.get().saturating_sub(1)));
    }
}

/// Analyze a CTE body with `analyze`, returning its plan with the `inline_depth` it has when it is
/// inlined: the deepest query in it, counting those of the inline CTEs it reads. The enclosing
/// body's count is kept aside meanwhile and restored after.
fn inlining<T>(analyze: impl FnOnce() -> Result<T, Error>) -> Result<(T, usize), Error> {
    let outer = INLINED_DEPTH.with(|deepest| deepest.replace(0));
    let base = BODY_BASE.with(|b| b.replace(SELECT_NESTING.with(std::cell::Cell::get)));
    let result = analyze();
    BODY_BASE.with(|b| b.set(base));
    let read = INLINED_DEPTH.with(|deepest| deepest.replace(outer));
    Ok((result?, read.max(1)))
}

/// A synthetic table id for a run-once CTE (data-modifying or materialized), unique within the
/// statement: the ids count down from the top of the band for every `WITH` clause analyzed on this
/// thread, so a `WITH` nested in another's body never takes an id the outer one bound. The band
/// wraps far above every engine id.
fn next_run_once_table_id() -> nusadb_core::TableId {
    let n = RUN_ONCE_IDS.with(|ids| {
        let n = ids.get();
        ids.set((n + 1) % (1 << 40));
        n
    });
    synthetic_modifying_table_id(usize::try_from(n).unwrap_or(0))
}

/// Combine a block's own resolved CTEs (`own`, which take precedence) with the enclosing `outer`
/// CTEs, dropping any `outer` whose name an `own` CTE shadows.
fn combine_ctes(mut own: Vec<ResolvedCte>, outer: &[ResolvedCte]) -> Vec<ResolvedCte> {
    for o in outer {
        if !own.iter().any(|c| c.name == o.name) {
            own.push(o.clone());
        }
    }
    own
}

/// Resolve the `WITH` clause's CTEs. Non-recursive CTEs inline a plain-`SELECT` body;
/// recursive CTEs yield a fixpoint def materialized at execution. A CTE body sees the earlier
/// siblings in this clause plus any enclosing `outer_ctes`, so `WITH a …, b AS (SELECT … FROM a)`
/// resolves (a set-operation / recursive body does not yet see siblings — a follow-up).
///
/// `body` is the query the clause is attached to: how many times it and the later CTEs read a CTE
/// decides how the CTE runs (see [`CteSource`]).
#[allow(
    clippy::type_complexity,
    reason = "the three CTE kinds (inline/recursive/modifying) are returned together; a named tuple \
              struct would not read more clearly at the single call site"
)]
fn analyze_ctes(
    with: &[ast::Cte],
    catalog: &dyn Catalog,
    outer_ctes: &[ResolvedCte],
    body: super::cte_refs::Body<'_>,
) -> Result<(Vec<ResolvedCte>, Vec<RecursiveCteDef>, Vec<ModifyingCteDef>), Error> {
    let mut resolved: Vec<ResolvedCte> = Vec::with_capacity(with.len());
    let mut recursive_defs: Vec<RecursiveCteDef> = Vec::new();
    let mut modifying_defs: Vec<ModifyingCteDef> = Vec::new();
    // How many times each CTE is read, counted over the text before anything is analyzed.
    let reads_of_each = super::cte_refs::reads_of_each(with, body);
    for (at, cte) in with.iter().enumerate() {
        if resolved.iter().any(|c| c.name == cte.name) {
            return Err(Error::InvalidStatement(format!(
                "duplicate CTE name `{}` in the same WITH clause",
                cte.name
            )));
        }
        // A data-modifying CTE: analyze its statement, exposing the RETURNING rows as the
        // synthetic relation. The caller has already forbidden the target everywhere else.
        let query = match &cte.body {
            ast::CteBody::Modifying(stmt) => {
                let (cte_resolved, def) = analyze_modifying_cte(cte, stmt, catalog)?;
                resolved.push(cte_resolved);
                modifying_defs.push(ModifyingCteDef { at, ..def });
                continue;
            },
            ast::CteBody::Query(q) => q,
        };
        // `WITH RECURSIVE` permits — but does not require — recursion. A recursive-flagged CTE whose
        // body is a set operation is the genuine recursive case (anchor UNION arm); one with a
        // plain `SELECT` body has no self-reference and is just an ordinary inline CTE.
        if cte.recursive && matches!(&**query, ast::SelectBody::SetOp { .. }) {
            // The synthetic table id is keyed by the CTE's position among the recursive ones.
            let (cte_resolved, def) = analyze_recursive_cte(cte, recursive_defs.len(), catalog)?;
            resolved.push(cte_resolved);
            recursive_defs.push(RecursiveCteDef { at, ..def });
            continue;
        }
        // A non-recursive CTE body is a plain SELECT or a set operation. The set-op
        // form is inlined exactly like a `(SELECT ... UNION ...) AS x` derived table — a CTE body
        // carries no envelope ORDER BY/LIMIT (rejected at the parser), so wrap it with empty ones.
        // This CTE body may reference any earlier sibling in this WITH plus any enclosing CTE.
        let visible = combine_ctes(resolved.clone(), outer_ctes);
        let (plan, inline_depth) = inlining(|| match &**query {
            ast::SelectBody::Select(select) => {
                analyze_select_scoped((**select).clone(), catalog, &visible)
            },
            set_op @ ast::SelectBody::SetOp { .. } => {
                let so = ast::SetOperation {
                    with: Vec::new(),
                    body: set_op.clone(),
                    order_by: Vec::new(),
                    limit: None,
                    limit_param: None,
                };
                analyze_set_op_table(so, catalog)
            },
        })?;
        let mut schema = cte_schema(&cte.name, &cte.columns, &plan)?;
        // How the CTE runs follows how many times it is read (see [`CteSource`]): read more than
        // once, it is computed once; read once, it is inlined, unless that would nest too deep;
        // never read, it stays inline and so never runs. Its body was analyzed all the same, so a
        // mistake in it is reported either way. `AS MATERIALIZED` computes a CTE that is read at
        // all once, and `AS NOT MATERIALIZED` inlines it however often it is read, unless its body
        // is volatile, which every reference must see the same of.
        let reads = reads_of_each.get(at).copied().unwrap_or(0);
        let computed_once = match cte.materialized {
            Some(true) => reads >= 1,
            Some(false) => reads >= 2 && cte_body_is_volatile(&plan),
            None => reads >= 2,
        };
        if computed_once || (reads == 1 && inline_depth > MAX_INLINE_CTE_DEPTH) {
            // Give it a synthetic table id from the run-once id space it shares with the
            // data-modifying CTEs, and carry the body as a `SELECT` def in `modifying_defs` so the
            // planner wraps it in the same run-once operator (see [`CteSource::Materialized`]).
            schema.id = next_run_once_table_id();
            modifying_defs.push(ModifyingCteDef {
                id: schema.id,
                plan: Box::new(crate::planner::LogicalPlan::Select(Box::new(plan))),
                at,
            });
            resolved.push(ResolvedCte {
                name: cte.name.clone(),
                schema,
                source: CteSource::Materialized,
                inline_depth: 0,
            });
        } else {
            resolved.push(ResolvedCte {
                name: cte.name.clone(),
                schema,
                source: CteSource::Inline(std::rc::Rc::new(plan)),
                inline_depth,
            });
        }
    }
    Ok((resolved, recursive_defs, modifying_defs))
}

/// Whether a CTE body contains a volatile scalar function, one whose value can differ between
/// evaluations (`random()`, `nextval()`, ...): such a CTE read more than once is computed once even
/// when written `AS NOT MATERIALIZED`.
fn cte_body_is_volatile(plan: &SelectPlan) -> bool {
    crate::executor::rendered_plan_is_volatile(&format!("{plan:?}"))
}

/// Re-expose a materialized CTE's synthetic schema for a `JOIN` reference: keep the synthetic table
/// id (so the join input scans the run-once rows) while applying any positional column aliases.
fn synthetic_cte_join_schema(
    schema: &TableSchema,
    column_aliases: &[String],
) -> Result<TableSchema, Error> {
    if column_aliases.is_empty() {
        return Ok(schema.clone());
    }
    if column_aliases.len() != schema.columns.len() {
        return Err(Error::InvalidColumnReference(format!(
            "CTE reference declares {} column alias(es) but the CTE exposes {}",
            column_aliases.len(),
            schema.columns.len()
        )));
    }
    let columns = schema
        .columns
        .iter()
        .zip(column_aliases)
        .map(|(def, alias)| ColumnDef {
            name: alias.clone(),
            ty: def.ty,
            nullable: def.nullable,
        })
        .collect();
    Ok(TableSchema {
        columns,
        ..schema.clone()
    })
}

/// The target table a data-modifying statement writes (guard / synthetic schema).
fn dml_target_name(stmt: &ast::Statement) -> Option<&str> {
    match stmt {
        ast::Statement::Insert(i) => Some(&i.table),
        ast::Statement::Update(u) => Some(&u.table),
        ast::Statement::Delete(d) => Some(&d.table),
        _ => None,
    }
}

/// Synthetic table id for the `index`-th data-modifying CTE. Reserved from the top of the
/// `u64` space, below the recursive-CTE band, so it collides with neither engine ids nor recursive ones.
const fn synthetic_modifying_table_id(index: usize) -> nusadb_core::TableId {
    nusadb_core::TableId(u64::MAX - 1_000_000 - index as u64)
}

/// Resolve a data-modifying CTE `WITH x AS (INSERT/UPDATE … RETURNING …)`: analyze the
/// statement (its own target temporarily un-forbidden, since it is the modification), expose the
/// `RETURNING` columns as the CTE's synthetic relation, and carry the plan for once-only execution.
fn analyze_modifying_cte(
    cte: &ast::Cte,
    stmt: &ast::Statement,
    catalog: &dyn Catalog,
) -> Result<(ResolvedCte, ModifyingCteDef), Error> {
    let target = dml_target_name(stmt).ok_or_else(|| {
        Error::InvalidStatement("a data-modifying CTE must be INSERT/UPDATE/DELETE".to_owned())
    })?;
    // The statement modifies (and may read) its own target; lift the forbid for just this analysis.
    let logical = {
        let _allow = super::allow_dml_target(target);
        super::analyze(stmt.clone(), catalog)?
    };
    let returning = match &logical {
        crate::planner::LogicalPlan::Insert(p) => &p.returning,
        crate::planner::LogicalPlan::Update(p) => &p.returning,
        crate::planner::LogicalPlan::Delete(p) => &p.returning,
        _ => {
            return Err(Error::InvalidStatement(
                "a data-modifying CTE must be INSERT/UPDATE/DELETE".to_owned(),
            ));
        },
    };
    if returning.is_empty() {
        return Err(Error::InvalidStatement(format!(
            "data-modifying CTE `{}` must have a RETURNING clause",
            cte.name
        )));
    }
    let width = returning.len();
    if !cte.columns.is_empty() && cte.columns.len() != width {
        return Err(Error::InvalidColumnReference(format!(
            "CTE `{}` declares {} column name(s) but its statement returns {width}",
            cte.name,
            cte.columns.len()
        )));
    }
    let columns: Vec<ColumnDef> = returning
        .iter()
        .enumerate()
        .map(|(i, proj)| ColumnDef {
            name: cte
                .columns
                .get(i)
                .cloned()
                .unwrap_or_else(|| proj.name.clone()),
            ty: proj.expr.ty,
            nullable: true,
        })
        .collect();
    let schema = TableSchema {
        schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
        id: next_run_once_table_id(),
        name: cte.name.clone(),
        columns,
    };
    let def = ModifyingCteDef {
        id: schema.id,
        plan: Box::new(logical),
        at: 0,
    };
    let resolved = ResolvedCte {
        name: cte.name.clone(),
        schema,
        source: CteSource::Modifying,
        inline_depth: 0,
    };
    Ok((resolved, def))
}

/// Check that each column of a recursive term has the base term's type. A BIGINT under an INTEGER
/// or SMALLINT column of the base term is converted to that width (a value out of its range is
/// `22003`), so a count or an integer sum, which is a BIGINT, still feeds the column it fed when it
/// was an INTEGER (or, for a sum of SMALLINT values, a SMALLINT). Any other difference is a
/// mismatch.
fn fit_recursive_columns(
    name: &str,
    base: &SelectPlan,
    recursive: &mut SelectPlan,
) -> Result<(), Error> {
    for (base_col, rec_col) in base.projection.iter().zip(&mut recursive.projection) {
        let base_ty = base_col.expr.ty;
        if matches!(base_ty, ColumnType::Int | ColumnType::SmallInt)
            && rec_col.expr.ty == ColumnType::BigInt
        {
            let placeholder = TypedExpr {
                kind: TypedExprKind::Literal(ast::Value::Null),
                ty: base_ty,
            };
            let value = std::mem::replace(&mut rec_col.expr, placeholder);
            rec_col.expr = TypedExpr {
                kind: TypedExprKind::Cast(Box::new(value), false, false),
                ty: base_ty,
            };
        }
        if base_ty != rec_col.expr.ty {
            return Err(Error::TypeMismatch {
                context: format!("recursive CTE `{name}` column"),
                expected: base_ty,
                found: rec_col.expr.ty,
            });
        }
    }
    Ok(())
}

/// Resolve a `WITH RECURSIVE` CTE of the form `<base> UNION [ALL] <recursive>`. The base
/// term fixes the CTE's column shape; the recursive term is resolved against a catalog that knows
/// the CTE's synthetic table (so its self-reference type-checks), and must produce the same shape.
fn analyze_recursive_cte(
    cte: &ast::Cte,
    recursive_index: usize,
    catalog: &dyn Catalog,
) -> Result<(ResolvedCte, RecursiveCteDef), Error> {
    let ast::CteBody::Query(query) = &cte.body else {
        return Err(Error::InvalidStatement(format!(
            "recursive CTE `{}` cannot be a data-modifying statement",
            cte.name
        )));
    };
    let ast::SelectBody::SetOp {
        op,
        all,
        left,
        right,
    } = &**query
    else {
        return Err(Error::InvalidStatement(format!(
            "recursive CTE `{}` must combine a base and a recursive term with UNION [ALL]",
            cte.name
        )));
    };
    if !matches!(op, ast::SetOp::Union) {
        return Err(Error::InvalidStatement(format!(
            "recursive CTE `{}` must use UNION [ALL], not INTERSECT/EXCEPT",
            cte.name
        )));
    }
    let (ast::SelectBody::Select(base_select), ast::SelectBody::Select(rec_select)) =
        (&**left, &**right)
    else {
        return Err(Error::Unsupported(format!(
            "recursive CTE `{}` supports a single base and single recursive SELECT term; nested set \
             operations in either term are not yet supported",
            cte.name
        )));
    };
    // `CYCLE c SET mark USING path`: rewrite both terms to carry the two cycle-tracking columns before
    // analysis (see `apply_cycle_rewrite`), and name them so the CTE schema exposes them.
    let mut base_owned = (**base_select).clone();
    let mut rec_owned = (**rec_select).clone();
    let schema_columns: Vec<String> = if let Some(spec) = &cte.cycle {
        if cte.columns.is_empty() {
            return Err(Error::Unsupported(format!(
                "recursive CTE `{}` with CYCLE needs an explicit column list (e.g. `{}(...)`)",
                cte.name, cte.name
            )));
        }
        let idx = cte
            .columns
            .iter()
            .position(|c| c == &spec.column)
            .ok_or_else(|| {
                Error::InvalidColumnReference(format!(
                    "CYCLE column `{}` is not one of recursive CTE `{}`'s columns",
                    spec.column, cte.name
                ))
            })?;
        apply_cycle_rewrite(&mut base_owned, &mut rec_owned, &cte.name, spec, idx)?;
        let mut cols = cte.columns.clone();
        cols.push(spec.mark_column.clone());
        cols.push(spec.path_column.clone());
        cols
    } else {
        cte.columns.clone()
    };
    // The base term must not reference the CTE: resolve it against the plain catalog. Its projection
    // fixes the CTE's column names and types.
    let base_plan = analyze_select(base_owned, catalog)?;
    let mut schema = cte_schema(&cte.name, &schema_columns, &base_plan)?;
    schema.id = synthetic_recursive_table_id(recursive_index);
    // The recursive term references the CTE by name; expose its synthetic schema so the
    // self-reference resolves to a scan of the synthetic table.
    let cte_catalog = CteCatalog {
        inner: catalog,
        name: &cte.name,
        schema: &schema,
        body: super::routine_body(),
    };
    let mut recursive_plan = analyze_select(rec_owned, &cte_catalog)?;
    if recursive_plan.projection.len() != base_plan.projection.len() {
        // The anchor and recursive terms are the two branches of the CTE's `UNION ALL`, so a width
        // disagreement here is the same malformed-query error as any other set operation's, and
        // carries the same class-42 code. The context still names the CTE.
        return Err(Error::SetOpArityMismatch {
            context: format!("recursive CTE `{}` term", cte.name),
            expected: base_plan.projection.len(),
            found: recursive_plan.projection.len(),
        });
    }
    fit_recursive_columns(&cte.name, &base_plan, &mut recursive_plan)?;
    let def = RecursiveCteDef {
        id: schema.id,
        base: Box::new(base_plan),
        recursive: Box::new(recursive_plan),
        union_all: *all,
        at: 0,
    };
    let resolved = ResolvedCte {
        name: cte.name.clone(),
        schema,
        source: CteSource::Recursive,
        inline_depth: 0,
    };
    Ok((resolved, def))
}

/// Rewrite a recursive CTE's base and recursive terms to carry the `CYCLE` clause's two extra
/// columns, mirroring the standard's expansion:
/// - base term appends `false AS mark`, `ARRAY[<base cycle value>] AS path`;
/// - recursive term appends `<rec cycle value> = ANY(t.path) AS mark`,
///   `array_append(t.path, <rec cycle value>) AS path`, and adds `AND NOT t.mark` to its `WHERE` so
///   recursion stops descending past a row that already closed a cycle.
///
/// `idx` is the cycle column's position in the CTE's declared column list; the cycle value is that
/// projection item's expression in each term. `t` is the CTE name (the recursive term references it).
fn apply_cycle_rewrite(
    base: &mut ast::Select,
    rec: &mut ast::Select,
    cte_name: &str,
    spec: &ast::CycleSpec,
    idx: usize,
) -> Result<(), Error> {
    // The cycle value in each term is the expression it projects for the cycle column — require an
    // explicit expression there (a `SELECT *` term has no addressable item at that position).
    let cycle_expr = |select: &ast::Select| -> Result<ast::Expr, Error> {
        match select.projection.get(idx) {
            Some(ast::SelectItem::Expr { expr, .. }) => Ok(expr.clone()),
            _ => Err(Error::Unsupported(format!(
                "a recursive CTE with CYCLE must project the cycle column `{}` as an explicit \
                 expression in both terms (not `*`)",
                spec.column
            ))),
        }
    };
    let path_ref = || ast::Expr::QualifiedColumn {
        table: cte_name.to_owned(),
        column: spec.path_column.clone(),
    };
    let named = |expr: ast::Expr, name: &str| ast::SelectItem::Expr {
        expr,
        alias: Some(name.to_owned()),
    };

    // Base term: `false AS mark`, `ARRAY[<base cycle value>] AS path`.
    let base_cycle = cycle_expr(base)?;
    base.projection.push(named(
        ast::Expr::Literal(ast::Value::Bool(false)),
        &spec.mark_column,
    ));
    base.projection.push(named(
        ast::Expr::ArrayLiteral(vec![base_cycle]),
        &spec.path_column,
    ));

    // Recursive term: mark = `<rec cycle value> = ANY(t.path)`, path = `array_append(t.path, <rec
    // cycle value>)`, and `WHERE ... AND NOT t.mark`.
    let rec_cycle = cycle_expr(rec)?;
    rec.projection.push(named(
        ast::Expr::QuantifiedArray {
            expr: Box::new(rec_cycle.clone()),
            op: ast::BinaryOp::Eq,
            all: false,
            array: Box::new(path_ref()),
        },
        &spec.mark_column,
    ));
    rec.projection.push(named(
        ast::Expr::ScalarFunction {
            func: ast::ScalarFunc::ArrayAppend,
            args: vec![path_ref(), rec_cycle],
        },
        &spec.path_column,
    ));
    let not_mark = ast::Expr::Unary {
        op: ast::UnaryOp::Not,
        expr: Box::new(ast::Expr::QualifiedColumn {
            table: cte_name.to_owned(),
            column: spec.mark_column.clone(),
        }),
    };
    rec.filter = Some(match rec.filter.take() {
        Some(existing) => ast::Expr::Binary {
            left: Box::new(existing),
            op: ast::BinaryOp::And,
            right: Box::new(not_mark),
        },
        None => not_mark,
    });
    Ok(())
}

/// Synthetic [`nusadb_core::TableId`] for the `index`-th recursive CTE of a query. Reserved
/// from the top of the `u64` space so it never collides with an engine-assigned table id; the
/// executor's working-set registry binds the CTE's rows under this id and a scan reads them back.
const fn synthetic_recursive_table_id(index: usize) -> nusadb_core::TableId {
    nusadb_core::TableId(u64::MAX - index as u64)
}

/// A [`Catalog`] that overlays one recursive CTE's synthetic table over an inner catalog, so the
/// CTE's recursive term resolves its self-reference. Every answer about anything else is the inner
/// catalog's, the access questions above all: the term is ordinary SQL run by the session, and
/// reads what the session may read. Each method of the trait is answered here, and a test holds
/// this overlay to that (see the analyzer tests).
struct CteCatalog<'a> {
    inner: &'a dyn Catalog,
    name: &'a str,
    schema: &'a TableSchema,
    /// The routine body the query declaring the CTE is in (see [`super::routine_body`]): the
    /// CTE's name means the working table only in that text, not in the body of a SQL function
    /// inlined into it, which names the database's relations.
    body: Option<u64>,
}

impl CteCatalog<'_> {
    /// Whether the text analyzed now is the query that declares the CTE.
    fn in_declaring_text(&self) -> bool {
        super::routine_body() == self.body
    }

    /// Whether `(schema, name)` denotes the synthetic recursive-CTE table rather than a real
    /// object: the CTE's unqualified name, reached through the `public` probe or the session's
    /// temp-schema probe. A genuine other-schema qualifier still denotes a real base table.
    fn shadows(&self, schema: &str, name: &str) -> bool {
        name == self.name
            && self.in_declaring_text()
            && (schema == nusadb_core::PUBLIC_SCHEMA
                || self.inner.temp_schema().as_deref() == Some(schema))
    }

    /// Whether `key`, in the form the metadata catalogs key a table by (`schema.name`, bare for
    /// `public`), is the synthetic table's.
    fn shadows_key(&self, key: &str) -> bool {
        let (schema, name) = super::split_qualified(key);
        self.shadows(schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA), name)
    }

    /// Whether `object`, in the form the privilege catalog keys a table by, is the synthetic table.
    /// Its schema is always `public` however the reference reached it, so this is one exact key,
    /// and a table of the same name in another schema is not it.
    fn is_working_table(&self, object: &str) -> bool {
        object
            .strip_prefix(self.schema.schema.as_str())
            .and_then(|rest| rest.strip_prefix('.'))
            == Some(self.schema.name.as_str())
    }
}

impl Catalog for CteCatalog<'_> {
    fn catalog_for_stored_sql(&self) -> &dyn Catalog {
        // The CTE's name means something only in the text of the query that declares it.
        self.inner.catalog_for_stored_sql()
    }

    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        if name == self.name && self.in_declaring_text() {
            return Ok(Some(self.schema.clone()));
        }
        self.inner.lookup_table(name)
    }

    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        // The synthetic recursive-CTE table shadows any real object of the same unqualified name.
        // Unqualified resolution reaches this via the `public` probe (the search-path loop) and the
        // temp-schema probe (`lookup_table_ref` tries the session temp schema first) — so the CTE
        // name must win for BOTH, or a session temp table of the same name would hijack the CTE's
        // self-reference. A genuine other-schema qualifier still denotes a real base table.
        if self.shadows(schema, name) {
            return Ok(Some(self.schema.clone()));
        }
        self.inner.lookup_table_in(schema, name)
    }

    fn search_path(&self) -> Vec<String> {
        // Forward the session search path: a recursive CTE term that references an unqualified
        // base table must resolve it under the real session path, not the default `public`.
        self.inner.search_path()
    }
    fn routine_path(&self) -> Option<Vec<String>> {
        self.inner.routine_path()
    }

    fn current_schema(&self) -> String {
        self.inner.current_schema()
    }

    fn temp_schema(&self) -> Option<String> {
        // Forward the session temp schema from the inner (real) catalog. Without this the default
        // reads the executor thread-local, which during wire analysis holds the PREVIOUS statement's
        // context — on a reused thread that is another connection's temp schema (a cross-session
        // leak). The inner catalog carries this connection's own temp schema from its settings.
        self.inner.temp_schema()
    }

    fn session_timezone(&self) -> Option<String> {
        self.inner.session_timezone()
    }

    fn list_indexes(&self, table: &str) -> Result<Vec<IndexInfo>, Error> {
        // The synthetic CTE table carries no indexes; everything else delegates.
        if table == self.name && self.in_declaring_text() {
            return Ok(Vec::new());
        }
        self.inner.list_indexes(table)
    }

    fn table_stats(&self, table: &str) -> Result<Option<nusadb_core::TableStats>, Error> {
        if table == self.name && self.in_declaring_text() {
            return Ok(None);
        }
        self.inner.table_stats(table)
    }

    fn approx_row_count(&self, table: &str) -> Result<u64, Error> {
        if table == self.name && self.in_declaring_text() {
            return Ok(0);
        }
        self.inner.approx_row_count(table)
    }

    fn list_indexes_in(&self, schema: &str, name: &str) -> Result<Vec<IndexInfo>, Error> {
        // The same shadowing as `lookup_table_in`: the CTE has no indexes, and a real table of
        // its name in another schema keeps its own.
        if self.shadows(schema, name) {
            return Ok(Vec::new());
        }
        self.inner.list_indexes_in(schema, name)
    }

    fn table_stats_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<nusadb_core::TableStats>, Error> {
        if self.shadows(schema, name) {
            return Ok(None);
        }
        self.inner.table_stats_in(schema, name)
    }

    fn approx_row_count_in(&self, schema: &str, name: &str) -> Result<u64, Error> {
        if self.shadows(schema, name) {
            return Ok(0);
        }
        self.inner.approx_row_count_in(schema, name)
    }

    fn has_instead_of_trigger(&self, name: &str, event: ast::TriggerEvent) -> Result<bool, Error> {
        self.inner.has_instead_of_trigger(name, event)
    }

    fn lookup_view(&self, name: &str) -> Result<Option<String>, Error> {
        self.inner.lookup_view(name)
    }

    fn view_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.view_filed_in(key)
    }
    fn sequence_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.sequence_filed_in(key)
    }

    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, Error> {
        self.inner.lookup_view_columns(name)
    }

    fn lookup_view_check_option(&self, name: &str) -> Result<bool, Error> {
        self.inner.lookup_view_check_option(name)
    }

    fn lookup_view_bindings(
        &self,
        key: &str,
        definition: &str,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        self.inner.lookup_view_bindings(key, definition)
    }
    fn lookup_policy_bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &crate::PolicyDef,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        self.inner.lookup_policy_bindings(schema, table, policy)
    }
    // The CTE's own name is never bound elsewhere: it means the working table, which the probes
    // of an unqualified name reach (see `shadows`).
    fn bound_relation(&self, name: &str) -> Option<String> {
        if name == self.name && self.in_declaring_text() {
            return None;
        }
        self.inner.bound_relation(name)
    }
    fn bound_sequence(&self, name: &str) -> Option<String> {
        self.inner.bound_sequence(name)
    }
    fn sequence_in(&self, schema: &str, name: &str) -> Result<bool, Error> {
        self.inner.sequence_in(schema, name)
    }
    fn sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<crate::analyzer::SequenceMark>, Error> {
        self.inner.sequence_id(schema, name)
    }
    fn recorded_sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Option<crate::analyzer::SequenceMark> {
        self.inner.recorded_sequence_id(schema, name)
    }
    fn notes_sequences(&self) -> bool {
        self.inner.notes_sequences()
    }

    fn lookup_function(&self, name: &str) -> Result<Option<super::FunctionDef>, Error> {
        self.inner.lookup_function(name)
    }
    fn lookup_function_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<super::FunctionDef>, Error> {
        self.inner.lookup_function_in(schema, name)
    }
    fn bound_function(&self, name: &str) -> Option<String> {
        self.inner.bound_function(name)
    }
    fn bound_type(&self, name: &str) -> Option<String> {
        self.inner.bound_type(name)
    }
    fn lookup_procedure(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<Option<super::ProcedureDef>, Error> {
        self.inner.lookup_procedure(schema, name)
    }

    fn any_inheritance(&self) -> Result<bool, Error> {
        self.inner.any_inheritance()
    }

    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, Error> {
        // The synthetic table is nobody's parent, whatever a real table of its name is.
        if self.shadows_key(table) {
            return Ok(Vec::new());
        }
        self.inner.inheritance_descendants(table)
    }

    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, Error> {
        if self.shadows_key(table) {
            return Ok(None);
        }
        self.inner.partition_key_columns(table)
    }

    fn inheritance_fingerprint(&self) -> Result<u64, Error> {
        self.inner.inheritance_fingerprint()
    }

    fn partitions_to_prune(
        &self,
        parent: &str,
        constraints: &[super::PruneConstraint],
    ) -> Result<Vec<String>, Error> {
        if self.shadows_key(parent) {
            return Ok(Vec::new());
        }
        self.inner.partitions_to_prune(parent, constraints)
    }

    fn lookup_composite(
        &self,
        name: &str,
    ) -> Result<Option<Vec<(String, crate::composite::FieldType)>>, Error> {
        // Composite types are engine-global; delegate so a CTE term resolves them.
        self.inner.lookup_composite(name)
    }

    fn lookup_composite_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        // The synthetic CTE table has no composite columns; a real base table's delegate.
        if self.shadows(schema, table) {
            return Ok(None);
        }
        self.inner.lookup_composite_column(schema, table, column)
    }

    fn lookup_enum_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        // The synthetic CTE table has no enum columns; a real base table's delegate.
        if self.shadows(schema, table) {
            return Ok(None);
        }
        self.inner.lookup_enum_column(schema, table, column)
    }

    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        // Enum types are engine-global; delegate.
        self.inner.enum_labels(name)
    }
    fn domain_base_type(&self, name: &str) -> Result<Option<ColumnType>, Error> {
        self.inner.domain_base_type(name)
    }
    fn type_schema(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.type_schema(key)
    }
    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, Error> {
        self.inner.type_identity(key)
    }

    fn prepared_transactions(&self) -> Result<Vec<nusadb_core::PreparedTransaction>, Error> {
        self.inner.prepared_transactions()
    }
    fn sessions(&self) -> Result<Vec<crate::sessions::SessionRow>, Error> {
        self.inner.sessions()
    }
    fn note_session_signal(&self) {
        self.inner.note_session_signal();
    }

    // The security context is the inner catalog's, with one exception: the synthetic table is the
    // term's own working set, which the statement computed itself. Reading it takes no grant, and
    // only reading it, only under its exact key.
    fn is_superuser(&self) -> bool {
        self.inner.is_superuser()
    }
    fn view_definer(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.view_definer(key)
    }

    fn current_user(&self) -> String {
        self.inner.current_user()
    }
    fn policy_roles(&self) -> Result<Vec<String>, Error> {
        self.inner.policy_roles()
    }

    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, Error> {
        // The synthetic CTE table is derived, never a base table, so it carries no RLS flag — but
        // only where it actually shadows. Matching the bare name alone made this a bypass rather
        // than a guard: a qualified reference resolves to the real protected table, and a CTE named
        // after it then answered "no row-level security" for it.
        if self.shadows(schema, name) {
            return Ok(false);
        }
        self.inner.rls_enabled(schema, name)
    }

    fn lookup_policies(&self, schema: &str, name: &str) -> Result<Vec<super::PolicyDef>, Error> {
        if self.shadows(schema, name) {
            return Ok(Vec::new());
        }
        self.inner.lookup_policies(schema, name)
    }

    fn has_privilege(
        &self,
        kind: ast::ObjectKind,
        object: &str,
        privilege: ast::Privilege,
    ) -> Result<bool, Error> {
        if kind == ast::ObjectKind::Table
            && privilege == ast::Privilege::Select
            && self.is_working_table(object)
        {
            return Ok(true);
        }
        self.inner.has_privilege(kind, object, privilege)
    }

    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: ast::Privilege,
    ) -> Result<bool, Error> {
        if privilege == ast::Privilege::Select && self.is_working_table(object) {
            return Ok(true);
        }
        self.inner.has_column_privilege(object, column, privilege)
    }

    fn has_any_column_privilege(
        &self,
        object: &str,
        privilege: ast::Privilege,
    ) -> Result<bool, Error> {
        if privilege == ast::Privilege::Select && self.is_working_table(object) {
            return Ok(true);
        }
        self.inner.has_any_column_privilege(object, privilege)
    }

    fn may_grant_object(
        &self,
        kind: ast::ObjectKind,
        object: &str,
        privilege: ast::Privilege,
    ) -> Result<bool, Error> {
        self.inner.may_grant_object(kind, object, privilege)
    }

    fn may_create_role(&self) -> Result<bool, Error> {
        self.inner.may_create_role()
    }

    fn may_create_database(&self) -> Result<bool, Error> {
        self.inner.may_create_database()
    }

    fn may_administer_role(&self, role: &str) -> Result<bool, Error> {
        self.inner.may_administer_role(role)
    }

    fn may_assume_role(&self, role: &str) -> Result<bool, Error> {
        self.inner.may_assume_role(role)
    }

    fn role_exists(&self, name: &str) -> Result<bool, Error> {
        self.inner.role_exists(name)
    }

    fn owns_object(&self, kind: ast::ObjectKind, object: &str) -> Result<bool, Error> {
        self.inner.owns_object(kind, object)
    }
    fn object_owner(
        &self,
        kind: ast::ObjectKind,
        schema: &str,
        name: &str,
    ) -> Result<String, Error> {
        self.inner.object_owner(kind, schema, name)
    }
    fn role_is_superuser(&self, role: &str) -> Result<bool, Error> {
        self.inner.role_is_superuser(role)
    }
}

/// Build a CTE's output [`TableSchema`] from its planned projection plus an optional explicit
/// column-name list. CTE columns are conservatively typed as nullable.
pub(super) fn cte_schema(
    name: &str,
    explicit: &[String],
    plan: &SelectPlan,
) -> Result<TableSchema, Error> {
    let base_width = plan.projection.len();
    // A set-returning function may append extra columns (a pair function's value column, or a
    // multi-array unnest's further arrays), then `WITH ORDINALITY` adds the counter — in that order,
    // so `FROM jsonb_each(doc) WITH ORDINALITY` reads `(key, value, ordinality)` and
    // `FROM unnest(a, b) WITH ORDINALITY` reads `(a, b, ordinality)`.
    let extra = plan.extra_columns.len();
    let width = base_width + extra + usize::from(plan.ordinality);
    if !explicit.is_empty() && explicit.len() != width {
        return Err(Error::InvalidColumnReference(format!(
            "CTE `{name}` declares {} column name(s) but its query returns {width}",
            explicit.len()
        )));
    }
    let mut columns: Vec<ColumnDef> = plan
        .projection
        .iter()
        .enumerate()
        .map(|(i, proj)| ColumnDef {
            name: explicit
                .get(i)
                .cloned()
                .unwrap_or_else(|| proj.name.clone()),
            ty: proj.expr.ty,
            nullable: true,
        })
        .collect();
    // The appended columns come next, before any ordinality counter. Each takes its default name
    // (the pair value column's `value`, or a further unnest array's `unnest`) unless the alias list
    // renames it positionally.
    if extra > 0 {
        let default = srf_projection_func(&plan.projection)
            .map_or(ast::SetReturningFunc::PAIR_COLUMN, |f| {
                f.appended_column_name()
            });
        for (j, ty) in plan.extra_columns.iter().enumerate() {
            columns.push(ColumnDef {
                name: explicit
                    .get(base_width + j)
                    .cloned()
                    .unwrap_or_else(|| default.to_owned()),
                ty: *ty,
                nullable: true,
            });
        }
    }
    // The appended `WITH ORDINALITY` column is a 1-based row number (a non-null BIGINT, named
    // `ordinality` unless the alias list renames it).
    if plan.ordinality {
        columns.push(ColumnDef {
            name: explicit
                .get(base_width + extra)
                .cloned()
                .unwrap_or_else(|| "ordinality".to_owned()),
            ty: ColumnType::BigInt,
            nullable: false,
        });
    }
    Ok(TableSchema {
        schema: "public".to_owned(),
        id: nusadb_core::TableId(0),
        name: name.to_owned(),
        columns,
    })
}

/// How a `GROUP BY` clause groups its input: a single implicit set over all keys,
/// or an explicit list of grouping sets expanded from ROLLUP/CUBE/GROUPING SETS.
pub(super) enum GroupingSpec {
    /// Plain `GROUP BY a, b` — one grouping set over every key.
    Plain(Vec<ast::Expr>),
    /// `ROLLUP`/`CUBE`/`GROUPING SETS` expanded to explicit grouping sets, each a
    /// (possibly empty) list of key columns.
    Sets(Vec<Vec<ast::Expr>>),
}

/// Largest `CUBE` width allowed. `CUBE(e₁ … eₙ)` expands to `2ⁿ` grouping sets,
/// so an unbounded `n` would overflow the shift and explode memory; cap it.
const MAX_CUBE_ELEMENTS: usize = 16;

/// Expand a `GROUP BY` clause into its grouping sets. `ROLLUP(a, b)`
/// yields the prefixes `(a, b), (a), ()`; `CUBE(a, b)` yields every subset
/// `(a, b), (b), (a), ()`; `GROUPING SETS(...)` is taken verbatim.
pub(super) fn expand_grouping(group_by: &ast::GroupBy) -> Result<GroupingSpec, Error> {
    Ok(match group_by {
        ast::GroupBy::Expressions(keys) => GroupingSpec::Plain(keys.clone()),
        ast::GroupBy::GroupingSets(sets) => GroupingSpec::Sets(sets.clone()),
        ast::GroupBy::Rollup(elements) => {
            // Prefixes of the element list, from the full set down to the empty (grand-total) set.
            let sets = (0..=elements.len())
                .rev()
                .map(|len| elements.iter().take(len).flatten().cloned().collect())
                .collect();
            GroupingSpec::Sets(sets)
        },
        ast::GroupBy::Cube(elements) => {
            // Every subset of the elements (2^n), highest bitmask first so the full set leads.
            let n = elements.len();
            if n > MAX_CUBE_ELEMENTS {
                return Err(Error::LimitExceeded(format!(
                    "CUBE with {n} elements is too large (max {MAX_CUBE_ELEMENTS}; it expands to 2^n grouping sets)"
                )));
            }
            let sets = (0..(1usize << n))
                .rev()
                .map(|mask| {
                    elements
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| mask & (1 << i) != 0)
                        .flat_map(|(_, element)| element.iter().cloned())
                        .collect()
                })
                .collect();
            GroupingSpec::Sets(sets)
        },
    })
}

/// Resolve one `GROUP BY` key expression and return its slot in `group_keys`, appending it on first
/// sight. A grouped column is the common case, but any scalar expression (`GROUP BY a + b`,
/// `GROUP BY lower(name)`) is accepted — the aggregation operator evaluates each key per row, and
/// the projection's matching sub-expression collapses to the key via [`rebase_onto_aggregation`].
/// A bare integer literal is a **positional** reference to the Nth output column (`GROUP BY 1`, like
/// `ORDER BY 1`), resolved to that projection expression before analysis. A bare name that is not a
/// column of the `FROM` clause names an output column ([`output_column_group_key`]). Any other bare
/// constant is rejected: it is not a meaningful grouping.
pub(super) fn intern_group_key(
    expr: &ast::Expr,
    projection: &[ast::SelectItem],
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
    group_keys: &mut Vec<TypedExpr>,
) -> Result<usize, Error> {
    // Resolve a positional reference once, then analyze the underlying expression (never as another
    // position — so `SELECT 5, count(*) ... GROUP BY 1` still reports grouping by a constant).
    let effective = match expr {
        ast::Expr::Literal(ast::Value::Int(n)) => positional_group_key(*n, projection)?,
        ast::Expr::Column(name) => {
            output_column_group_key(name, projection, scope)?.unwrap_or(expr)
        },
        other => other,
    };
    let typed = analyze_expr(effective, scope, catalog, None)?;
    // A name inside the body of a SQL function that no column answers is the argument of the
    // parameter of that name: grouping by it groups by its value, whatever the argument is.
    let parameter =
        matches!(effective, ast::Expr::Column(name) if super::body_parameter(name).is_some());
    if matches!(typed.kind, TypedExprKind::Literal(_)) && !parameter {
        return Err(Error::InvalidColumnReference(
            "GROUP BY on a constant; group by a column or expression".to_owned(),
        ));
    }
    // De-duplicate by structural equality so `GROUP BY a, a` and a repeated expression share a slot.
    if let Some(slot) = group_keys.iter().position(|key| *key == typed) {
        return Ok(slot);
    }
    group_keys.push(typed);
    Ok(group_keys.len() - 1)
}

/// The expressions of the output columns named `name`: each select-list item's alias, or for an
/// item without one the name it reports ([`projection_name`]). A wildcard's columns are the
/// `FROM` clause's own, so they are not looked at.
fn output_column<'a>(name: &str, projection: &'a [ast::SelectItem]) -> Vec<&'a ast::Expr> {
    projection
        .iter()
        .filter_map(|item| match item {
            ast::SelectItem::Expr { expr, alias } => {
                let named = alias
                    .as_deref()
                    .map_or_else(|| projection_name(expr) == name, |alias| alias == name);
                named.then_some(expr)
            },
            _ => None,
        })
        .collect()
}

/// The output column a bare `GROUP BY name` means, as the reference engine reads it: a column of
/// the `FROM` clause of that name wins, so `None` then; otherwise the select-list expression of the
/// output column named `name`. Two output columns of that name with different expressions are
/// ambiguous (`42702`). A name inside an expression (`GROUP BY b + 1`) is never an output column.
fn output_column_group_key<'a>(
    name: &str,
    projection: &'a [ast::SelectItem],
    scope: &[ScopedColumn],
) -> Result<Option<&'a ast::Expr>, Error> {
    if scope
        .iter()
        .any(|c| c.def.name == name && !c.qualified_only)
    {
        return Ok(None);
    }
    let found = output_column(name, projection);
    let Some(first) = found.first() else {
        return Ok(None);
    };
    if found.iter().any(|other| other != first) {
        return Err(Error::AmbiguousColumn(format!(
            "GROUP BY \"{name}\" is ambiguous"
        )));
    }
    Ok(Some(first))
}

/// Resolve a positional `GROUP BY <n>` to the expression of the Nth (1-based) output column. A
/// position over a `*` / `table.*` wildcard, or out of range, is a loud error rather than a
/// silently-ignored grouping.
fn positional_group_key(n: i64, projection: &[ast::SelectItem]) -> Result<&ast::Expr, Error> {
    let item = usize::try_from(n)
        .ok()
        .filter(|&p| p >= 1)
        .and_then(|p| projection.get(p - 1));
    match item {
        Some(ast::SelectItem::Expr { expr, .. }) => Ok(expr),
        // The arm below reports an out-of-range position as an invalid column reference; a position
        // that lands on a wildcard is the same kind of mistake and reports the same class.
        Some(_) => Err(Error::InvalidColumnReference(
            "positional GROUP BY over a `*` / `table.*` wildcard; name the column".to_owned(),
        )),
        None => Err(Error::InvalidColumnReference(format!(
            "GROUP BY position {n} is out of range (1..={})",
            projection.len()
        ))),
    }
}

/// Rewrite a type-checked output expression so its column references point at
/// the aggregation operator's output row `[group keys ++ aggregate results]`:
/// a group-key column becomes `AggregateRef(k)`, an existing `AggregateRef`
/// shifts past the `num_group_keys` leading key columns, and any other bare
/// column is rejected (it must appear in `GROUP BY` or inside an aggregate).
/// Context threaded through [`rebase_onto_aggregation`]: the resolved `group_keys` (and their count,
/// the post-aggregation row's leading width), the query's `grouping_sets` (empty for a plain
/// `GROUP BY`), and the mutable aggregate sink — the last two only so a `GROUPING(...)` node can be
/// rewritten into a synthetic [`ast::AggregateFunc::Grouping`] slot (or a constant `0`).
pub(super) struct AggRebase<'a> {
    /// The resolved `GROUP BY` key expressions, in post-aggregation-row column order.
    pub group_keys: &'a [TypedExpr],
    /// `group_keys.len()` — how far aggregate-result slots shift to clear the leading key columns.
    pub num_group_keys: usize,
    /// The query's grouping sets (each a list of active `group_keys` indices); empty for a plain
    /// `GROUP BY`, where every `GROUPING(...)` is the constant `0`.
    pub grouping_sets: &'a [Vec<usize>],
    /// The aggregate sink; a `GROUPING(...)` call appends one synthetic [`AggregateCall`] here.
    pub aggregates: &'a mut Vec<AggregateCall>,
    /// The source-row width. A projection column reference at or above this ordinal is a synthetic
    /// window-output column (not a base column), remapped onto the post-aggregation row rather than
    /// rejected. `0` when there are no windows.
    pub source_len: usize,
    /// The post-aggregation row width `[group keys ++ aggregates]` — the base at which the Window
    /// operator appends its output columns, so window-column references remap to `post_agg_width + i`.
    pub post_agg_width: usize,
}

/// Remap, in a correlated subquery reached from a just-aggregated query's projection/HAVING, every
/// `OuterColumn` that refers to THAT query — its `level` equals `depth`, the number of subquery
/// boundaries crossed — whose source ordinal is one of the `group_keys`, onto that key's
/// post-aggregation slot (group keys lead the `[group keys ++ aggregates]` row).
///
/// Safe by construction: under aggregation such an `OuterColumn` currently indexes the post-aggregation
/// row by the *source* ordinal, which is wrong, so rewriting it to the correct slot only ever fixes a
/// broken read; every other reference (a different level, or an ordinal that is not a group key) is
/// left exactly as it was, so an arm this walker does not descend into simply stays as today.
fn remap_grouped_outer_refs(expr: &mut TypedExpr, depth: usize, group_keys: &[TypedExpr]) {
    crate::stack::grow_if_short(move || remap_grouped_outer_refs_step(expr, depth, group_keys));
}

/// [`remap_grouped_outer_refs`], with the stack to go on with.
fn remap_grouped_outer_refs_step(expr: &mut TypedExpr, depth: usize, group_keys: &[TypedExpr]) {
    use TypedExprKind as K;
    match &mut expr.kind {
        K::OuterColumn { level, ordinal } => {
            if *level == depth
                && let Some(slot) = group_keys
                    .iter()
                    .position(|k| matches!(&k.kind, K::Column(o) if o == ordinal))
            {
                *ordinal = slot;
            }
        },
        K::Binary { left, right, .. } | K::IsDistinctFrom { left, right, .. } => {
            remap_grouped_outer_refs(left, depth, group_keys);
            remap_grouped_outer_refs(right, depth, group_keys);
        },
        K::Unary { expr: inner, .. }
        | K::IsNull { expr: inner, .. }
        | K::IsJson { operand: inner, .. }
        | K::IsBool { expr: inner, .. }
        | K::Cast(inner, ..) => remap_grouped_outer_refs(inner, depth, group_keys),
        K::InList {
            expr: inner, list, ..
        } => {
            remap_grouped_outer_refs(inner, depth, group_keys);
            for item in list {
                remap_grouped_outer_refs(item, depth, group_keys);
            }
        },
        K::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            remap_grouped_outer_refs(inner, depth, group_keys);
            remap_grouped_outer_refs(low, depth, group_keys);
            remap_grouped_outer_refs(high, depth, group_keys);
        },
        K::Like {
            expr: inner,
            pattern,
            ..
        }
        | K::RegexMatch {
            expr: inner,
            pattern,
            ..
        }
        | K::SimilarTo {
            expr: inner,
            pattern,
            ..
        } => {
            remap_grouped_outer_refs(inner, depth, group_keys);
            remap_grouped_outer_refs(pattern, depth, group_keys);
        },
        K::Case {
            operand,
            branches,
            default,
        } => {
            if let Some(o) = operand.as_deref_mut() {
                remap_grouped_outer_refs(o, depth, group_keys);
            }
            for b in branches.iter_mut() {
                remap_grouped_outer_refs(&mut b.when, depth, group_keys);
                remap_grouped_outer_refs(&mut b.then, depth, group_keys);
            }
            if let Some(d) = default.as_deref_mut() {
                remap_grouped_outer_refs(d, depth, group_keys);
            }
        },
        K::Coalesce(args)
        | K::ScalarFunction { args, .. }
        | K::ScalarUdf { args, .. }
        | K::NusaCall { args, .. }
        | K::ArrayLiteral(args) => {
            for a in args {
                remap_grouped_outer_refs(a, depth, group_keys);
            }
        },
        // A subquery boundary: references to the aggregated query are one level further out inside it.
        K::ScalarSubquery(plan) | K::Exists { plan, .. } => {
            remap_grouped_outer_refs_in_plan(plan, depth + 1, group_keys);
        },
        K::InSubquery {
            expr: probe, plan, ..
        }
        | K::QuantifiedSubquery {
            expr: probe, plan, ..
        } => {
            remap_grouped_outer_refs(probe, depth, group_keys);
            remap_grouped_outer_refs_in_plan(plan, depth + 1, group_keys);
        },
        // Every remaining arm carries no correlated reference in practice, or one this walker leaves
        // as-is (safe: it stays today's behavior, never a wrong rewrite).
        _ => {},
    }
}

/// Walk every per-row expression of `plan` — its projection/filter/having/group keys/distinct-on/
/// order-by, join conditions, and aggregate + window sub-expressions — applying
/// [`remap_grouped_outer_refs`]. `depth` is how many subquery boundaries separate `plan` from the
/// aggregated query whose `group_keys` these ordinals resolve against.
///
/// CTE-carried subplans (`from_cte`, a join's `input_cte`, `recursive_ctes`) are intentionally NOT
/// descended: a subquery body cannot carry a `WITH` today (the parser rejects it), so none arises
/// here in practice, and leaving one un-remapped is safe — it merely keeps today's behavior (a
/// missed fix, never a wrong rewrite; see [`remap_grouped_outer_refs`]).
fn remap_grouped_outer_refs_in_plan(
    plan: &mut crate::planner::SelectPlan,
    depth: usize,
    group_keys: &[TypedExpr],
) {
    for p in &mut plan.projection {
        remap_grouped_outer_refs(&mut p.expr, depth, group_keys);
    }
    if let Some(f) = plan.filter.as_mut() {
        remap_grouped_outer_refs(f, depth, group_keys);
    }
    if let Some(h) = plan.having.as_mut() {
        remap_grouped_outer_refs(h, depth, group_keys);
    }
    for k in &mut plan.group_keys {
        remap_grouped_outer_refs(k, depth, group_keys);
    }
    for e in &mut plan.distinct_on {
        remap_grouped_outer_refs(e, depth, group_keys);
    }
    for k in &mut plan.order_by {
        remap_grouped_outer_refs(&mut k.expr, depth, group_keys);
    }
    for j in &mut plan.joins {
        remap_grouped_outer_refs(&mut j.on, depth, group_keys);
    }
    for a in &mut plan.aggregates {
        if let Some(arg) = a.arg.as_mut() {
            remap_grouped_outer_refs(arg, depth, group_keys);
        }
        if let Some(arg2) = a.arg2.as_mut() {
            remap_grouped_outer_refs(arg2, depth, group_keys);
        }
        for r in &mut a.row_args {
            remap_grouped_outer_refs(r, depth, group_keys);
        }
        for k in &mut a.order_by {
            remap_grouped_outer_refs(&mut k.expr, depth, group_keys);
        }
        if let Some(fil) = a.filter.as_mut() {
            remap_grouped_outer_refs(fil, depth, group_keys);
        }
    }
    for w in &mut plan.windows {
        for arg in &mut w.args {
            remap_grouped_outer_refs(arg, depth, group_keys);
        }
        for part in &mut w.partition {
            remap_grouped_outer_refs(part, depth, group_keys);
        }
        for k in &mut w.order {
            remap_grouped_outer_refs(&mut k.expr, depth, group_keys);
        }
        if let Some(fil) = w.filter.as_mut() {
            remap_grouped_outer_refs(fil, depth, group_keys);
        }
    }
}

pub(super) fn rebase_onto_aggregation(
    expr: &mut TypedExpr,
    ctx: &mut AggRebase<'_>,
) -> Result<(), Error> {
    crate::stack::grow_if_short(move || rebase_onto_aggregation_step(expr, ctx))
}

/// [`rebase_onto_aggregation`], with the stack to go on with.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per TypedExprKind variant; length tracks the expression grammar"
)]
fn rebase_onto_aggregation_step(
    expr: &mut TypedExpr,
    ctx: &mut AggRebase<'_>,
) -> Result<(), Error> {
    // `GROUPING(key, ...)` (carried as a `ScalarFunction { Grouping, .. }` from analysis): resolve
    // each argument to its `group_keys` index and rewrite into the runtime bitmask reference, *before*
    // the whole-key match below (a `GROUPING` node is never itself a group key). A plain `GROUP BY`
    // (no grouping sets) folds to the constant `0` — every key is always present.
    if let TypedExprKind::ScalarFunction {
        func: ast::ScalarFunc::Grouping,
        args,
    } = &mut expr.kind
    {
        // Move the args out first so the mutable borrow on `expr.kind` ends before we hand `expr` to
        // the resolver (which overwrites `expr.kind`).
        let args = std::mem::take(args);
        return rebase_grouping_call(expr, &args, ctx);
    }

    // A whole sub-expression that *is* a GROUP BY key collapses to that key's slot in the
    // post-aggregation row. This covers a grouped column (`GROUP BY a`, then `SELECT a`) and a
    // grouped expression alike (`GROUP BY a + b`, then `SELECT a + b`). Checked at every level, so
    // it fires on the largest matching sub-expression before recursing into its children.
    if let Some(slot) = ctx.group_keys.iter().position(|key| key == &*expr) {
        expr.kind = TypedExprKind::AggregateRef(slot);
        return Ok(());
    }

    match &mut expr.kind {
        TypedExprKind::AggregateRef(idx) => *idx += ctx.num_group_keys,
        // A synthetic window-output column (ordinal at or above the source width): the Window operator
        // runs above the aggregate and appends its columns after `[group keys ++ aggregates]`, so
        // remap the reference from its source-relative ordinal onto the post-aggregation base.
        TypedExprKind::Column(ord) if *ord >= ctx.source_len => {
            *ord = ctx.post_agg_width + (*ord - ctx.source_len);
        },
        // A bare (base) column that is not (part of) a GROUP BY key is neither grouped nor aggregated.
        TypedExprKind::Column(_) => {
            return Err(Error::InvalidGrouping(
                "column must appear in GROUP BY or inside an aggregate function".to_owned(),
            ));
        },
        // Literals carry no references. An `OuterColumn` resolves from an enclosing query's row, so
        // it is constant w.r.t. this query's aggregation and is not rebased.
        TypedExprKind::Literal(_)
        | TypedExprKind::OuterColumn { .. }
        // A set-returning function never coexists with aggregation (rejected in `analyze_select`), so
        // it is unreachable here; nothing to rebase.
        | TypedExprKind::SetReturning { .. } => {},
        // A scalar/EXISTS subquery body has its own scope, so no *this-level* column ref to rebase —
        // but a correlated reference to one of THIS query's GROUP BY keys is an `OuterColumn` inside
        // it that now indexes the post-aggregation row, so remap those onto their key slots.
        TypedExprKind::ScalarSubquery(plan) | TypedExprKind::Exists { plan, .. } => {
            remap_grouped_outer_refs_in_plan(plan, 1, ctx.group_keys);
        },
        TypedExprKind::Binary { left, right, .. }
        | TypedExprKind::IsDistinctFrom { left, right, .. } => {
            rebase_onto_aggregation(left, ctx)?;
            rebase_onto_aggregation(right, ctx)?;
        },
        // `IN (subquery)` / quantified subquery: rebase the outer-referencing probe, and remap the
        // subquery body's references to this query's group keys (as for a scalar subquery).
        TypedExprKind::InSubquery { expr, plan, .. }
        | TypedExprKind::QuantifiedSubquery { expr, plan, .. } => {
            rebase_onto_aggregation(expr, ctx)?;
            remap_grouped_outer_refs_in_plan(plan, 1, ctx.group_keys);
        },
        // The single-child unary/cast forms rebase their lone operand.
        TypedExprKind::Unary { expr, .. }
        | TypedExprKind::IsNull { expr, .. }
        | TypedExprKind::IsJson { operand: expr, .. }
        | TypedExprKind::IsBool { expr, .. }
        | TypedExprKind::Cast(expr, ..) => {
            rebase_onto_aggregation(expr, ctx)?;
        },
        TypedExprKind::QuantifiedArray { expr, array, .. } => {
            rebase_onto_aggregation(expr, ctx)?;
            rebase_onto_aggregation(array, ctx)?;
        },
        TypedExprKind::InList { expr, list, .. } => {
            rebase_onto_aggregation(expr, ctx)?;
            for item in list {
                rebase_onto_aggregation(item, ctx)?;
            }
        },
        TypedExprKind::Between {
            expr, low, high, ..
        } => {
            rebase_onto_aggregation(expr, ctx)?;
            rebase_onto_aggregation(low, ctx)?;
            rebase_onto_aggregation(high, ctx)?;
        },
        TypedExprKind::Overlaps { s1, e1, s2, e2 } => {
            rebase_onto_aggregation(s1, ctx)?;
            rebase_onto_aggregation(e1, ctx)?;
            rebase_onto_aggregation(s2, ctx)?;
            rebase_onto_aggregation(e2, ctx)?;
        },
        TypedExprKind::Like { expr, pattern, .. }
        | TypedExprKind::RegexMatch { expr, pattern, .. }
        | TypedExprKind::SimilarTo { expr, pattern, .. } => {
            rebase_onto_aggregation(expr, ctx)?;
            rebase_onto_aggregation(pattern, ctx)?;
        },
        TypedExprKind::Case {
            operand,
            branches,
            default,
        } => {
            if let Some(operand) = operand.as_mut() {
                rebase_onto_aggregation(operand, ctx)?;
            }
            for branch in branches.iter_mut() {
                rebase_onto_aggregation(&mut branch.when, ctx)?;
                rebase_onto_aggregation(&mut branch.then, ctx)?;
            }
            if let Some(default) = default.as_mut() {
                rebase_onto_aggregation(default, ctx)?;
            }
        },
        TypedExprKind::Coalesce(items) => {
            for item in items {
                rebase_onto_aggregation(item, ctx)?;
            }
        },
        TypedExprKind::Crypto { value, key, .. } => {
            rebase_onto_aggregation(value, ctx)?;
            rebase_onto_aggregation(key, ctx)?;
        },
        TypedExprKind::ScalarFunction { args, .. }
        | TypedExprKind::ScalarUdf { args, .. }
        | TypedExprKind::NusaCall { args, .. }
        | TypedExprKind::ArrayLiteral(args) => {
            for arg in args {
                rebase_onto_aggregation(arg, ctx)?;
            }
        },
        TypedExprKind::Subscript { base, index } => {
            rebase_onto_aggregation(base, ctx)?;
            rebase_onto_aggregation(index, ctx)?;
        },
        TypedExprKind::ArraySlice { base, lower, upper } => {
            rebase_onto_aggregation(base, ctx)?;
            for bound in [lower, upper].into_iter().flatten() {
                rebase_onto_aggregation(bound, ctx)?;
            }
        },
        TypedExprKind::Composite(op) => {
            for child in op.children_mut() {
                rebase_onto_aggregation(child, ctx)?;
            }
        },
    }
    Ok(())
}

/// Rewrite a `GROUPING(arg, ...)` call into its runtime form. Each argument must name a
/// `GROUP BY` key (matched structurally against `group_keys`); otherwise it is an error. With no
/// grouping sets (plain `GROUP BY`) every key is always present, so the result is the constant `0`.
/// Otherwise a synthetic [`ast::AggregateFunc::Grouping`] call is appended to the sink carrying the
/// resolved key indices (leftmost argument = most-significant bit), and the node becomes an
/// [`TypedExprKind::AggregateRef`] to that slot — shifted past the leading key columns like any
/// aggregate ref.
fn rebase_grouping_call(
    expr: &mut TypedExpr,
    args: &[TypedExpr],
    ctx: &mut AggRebase<'_>,
) -> Result<(), Error> {
    let mut grouping_args = Vec::with_capacity(args.len());
    for arg in args {
        let slot = ctx
            .group_keys
            .iter()
            .position(|key| key == arg)
            .ok_or_else(|| {
                Error::InvalidGrouping(
                    "GROUPING arguments must be expressions that appear in GROUP BY".to_owned(),
                )
            })?;
        grouping_args.push(slot);
    }
    if ctx.grouping_sets.is_empty() {
        // Plain GROUP BY: nothing is ever grouped away, so GROUPING(...) is a constant 0.
        expr.kind = TypedExprKind::Literal(ast::Value::Int(0));
        return Ok(());
    }
    let idx = ctx.aggregates.len();
    ctx.aggregates.push(AggregateCall {
        func: ast::AggregateFunc::Grouping,
        arg: None,
        result_ty: ColumnType::Int,
        distinct: false,
        fraction: None,
        ordered_set_descending: false,
        hypothetical_args: Vec::new(),
        ordered_set_keys: Vec::new(),
        filter: None,
        separator: None,
        arg2: None,
        order_by: Vec::new(),
        row_args: Vec::new(),
        grouping_args,
    });
    // The ref is relative to the aggregate sink; shift it past the leading key columns, exactly as
    // the `AggregateRef` arm does for ordinary aggregates.
    expr.kind = TypedExprKind::AggregateRef(idx + ctx.num_group_keys);
    Ok(())
}

pub(super) fn analyze_projection(
    items: Vec<ast::SelectItem>,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
    aggregates: &mut Vec<AggregateCall>,
    source_len: usize,
) -> Result<Vec<Projection>, Error> {
    // `*` / `table.*` expand only the `source_len` real source columns, never the synthetic
    // window-result columns the caller may have appended to `scope`.
    let visible = scope.get(..source_len).unwrap_or(scope);
    let mut projection = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ast::SelectItem::Wildcard => {
                if visible.is_empty() {
                    return Err(Error::InvalidStatement(
                        "SELECT * requires a FROM clause".to_owned(),
                    ));
                }
                // `*` expands to every column of every table in scope, in order, except a column
                // hidden by a `USING`/`NATURAL` merge (the right side's coalesced copy) — it appears
                // once, via the visible left column. It reads every column, so a column-restricted
                // session must hold SELECT on all of them.
                for (index, col) in super::whole_row_columns(visible, |c| !c.qualified_only)? {
                    projection.push(Projection {
                        expr: TypedExpr {
                            kind: TypedExprKind::Column(index),
                            // The type a reference to the column has: VARCHAR/CHAR project as
                            // TEXT (the declared length is catalog metadata only) and an integer
                            // keeps its width.
                            ty: super::expr_type(col.def.ty),
                        },
                        name: col.def.name.clone(),
                    });
                }
            },
            ast::SelectItem::QualifiedWildcard(table) => {
                // `table.*` expands to every column owned by that table/alias, in order.
                let columns = super::whole_row_columns(visible, |c| c.qualifier == table)?;
                if columns.is_empty() {
                    return Err(Error::InvalidStatement(format!(
                        "`{table}.*` refers to a table not in the FROM clause"
                    )));
                }
                for (index, col) in columns {
                    projection.push(Projection {
                        expr: TypedExpr {
                            kind: TypedExprKind::Column(index),
                            // The type a reference to the column has: VARCHAR/CHAR project as
                            // TEXT (the declared length is catalog metadata only) and an integer
                            // keeps its width.
                            ty: super::expr_type(col.def.ty),
                        },
                        name: col.def.name.clone(),
                    });
                }
            },
            // A set-returning function is valid only at the top of a SELECT-list item, so it
            // is resolved here rather than through the general expression path (which rejects it).
            ast::SelectItem::Expr {
                expr: ast::Expr::SetReturning { func, args },
                alias,
            } => {
                let typed = analyze_set_returning(func, &args, scope, catalog)?;
                // An unaliased column takes the function's name — except for a pair function, whose
                // two columns are `key` and `value` (the value half is appended by `ProjectSet`).
                let default_name = if func.pair_value_type().is_some() {
                    ast::SetReturningFunc::PAIR_KEY_COLUMN
                } else {
                    func.name()
                };
                projection.push(Projection {
                    expr: typed,
                    name: alias.unwrap_or_else(|| default_name.to_owned()),
                });
            },
            // `(expr).*` expands to one column per field of the composite value, each named after
            // its field, exactly as if every `(expr).field` had been written out.
            ast::SelectItem::Expr {
                expr: ast::Expr::AllFields(base),
                alias,
            } => {
                if alias.is_some() {
                    return Err(Error::InvalidStatement(
                        "`(expr).*` expands to several columns and cannot take an alias".to_owned(),
                    ));
                }
                for name in composite_field_names(&base, scope, catalog)? {
                    let access = ast::Expr::FieldAccess {
                        base: base.clone(),
                        field: name.clone(),
                    };
                    let typed = analyze_projection_expr(&access, scope, catalog, aggregates)?;
                    projection.push(Projection { expr: typed, name });
                }
            },
            ast::SelectItem::Expr { expr, alias } => {
                let typed = analyze_projection_expr(&expr, scope, catalog, aggregates)?;
                projection.push(Projection {
                    expr: typed,
                    name: alias.unwrap_or_else(|| projection_name(&expr)),
                });
            },
        }
    }
    Ok(projection)
}

/// Analyze one projection-list expression with aggregate capture enabled.
/// An aggregate appearing anywhere inside — at the top level or nested within
/// any composite (`CAST(SUM(x) AS FLOAT)`, `COALESCE(MAX(x), 0)`,
/// `COUNT(*) > 0`, `SUM(x) IS NULL`, ...) — is registered in `aggregates` and
/// replaced with an [`TypedExprKind::AggregateRef`] so the surrounding
/// expression composes freely. Type-checking is shared with [`analyze_expr`]
/// via [`analyze_expr_agg`]; there is no separate projection-only type rule.
pub(super) fn analyze_projection_expr(
    expr: &ast::Expr,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
    aggregates: &mut Vec<AggregateCall>,
) -> Result<TypedExpr, Error> {
    // A bare `SELECT NULL` has no type context; default its column to `TEXT` (the standard "unknown"
    // resolution) rather than rejecting it. Any composite NULL (`NULL + NULL`, etc.) still gets no
    // hint and is rejected if genuinely untypable.
    let hint = matches!(expr, ast::Expr::Literal(ast::Value::Null)).then_some(ColumnType::Text);
    analyze_expr_agg(expr, scope, catalog, hint, Some(aggregates))
}

/// Resolve a set-returning function at the top of a `SELECT`-list item. `UNNEST(arr)` takes
/// one array argument and produces that array's element type per output row; the
/// [`PhysicalOperator::ProjectSet`] operator performs the row expansion at execution.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-set-returning-function dispatch; length tracks the function set"
)]
fn analyze_set_returning(
    func: ast::SetReturningFunc,
    args: &[ast::Expr],
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    use ast::SetReturningFunc as Srf;
    // Each set-returning built-in has a fixed argument shape and per-row element type.
    let (expected, element_ty): (&[ColumnType], ColumnType) = match func {
        // UNNEST(a [, b, ...]): one or more array arguments. The projection column takes the first
        // array's element type; any further arrays each contribute one more output column (see
        // `srf_extra_columns`), which `ProjectSet` zips in column-wise with NULL padding. Every
        // argument must be an array.
        Srf::Unnest => {
            let Some((first_expr, rest_exprs)) = args.split_first() else {
                return Err(srf_arity_error(func, 1, args.len()));
            };
            let first = analyze_expr(first_expr, scope, catalog, None)?;
            let ColumnType::Array(elem) = first.ty else {
                return Err(Error::FunctionArgs(format!(
                    "unnest() expects an array argument, got {:?}",
                    first.ty
                )));
            };
            let element_ty = elem.column_type();
            let mut typed_args = Vec::with_capacity(args.len());
            typed_args.push(first);
            for arg_expr in rest_exprs {
                let arg = analyze_expr(arg_expr, scope, catalog, None)?;
                if !matches!(arg.ty, ColumnType::Array(_)) {
                    return Err(Error::FunctionArgs(format!(
                        "unnest() expects an array argument, got {:?}",
                        arg.ty
                    )));
                }
                typed_args.push(arg);
            }
            return Ok(TypedExpr {
                kind: TypedExprKind::SetReturning {
                    func,
                    args: typed_args,
                },
                ty: element_ty,
            });
        },
        // GENERATE_SERIES(start, stop [, step]): the integer form takes two or three INT args → one
        // INT per row; the temporal form takes (start, stop, interval step) over DATE/TIMESTAMP[TZ] →
        // one timestamp per row. The first argument's type selects the form.
        Srf::GenerateSeries => {
            use ColumnType::{Date, Int, Interval, Timestamp, TimestampTz};
            let Some((first_arg, rest)) = args.split_first() else {
                return Err(srf_arity_error(func, 2, args.len()));
            };
            if rest.is_empty() || rest.len() > 2 {
                return Err(srf_arity_error(func, 2, args.len()));
            }
            let start = analyze_expr(first_arg, scope, catalog, None)?;
            if matches!(start.ty, Date | Timestamp | TimestampTz) {
                let [stop_e, step_e] = rest else {
                    return Err(Error::InvalidStatement(
                        "generate_series over a temporal range requires (start, stop, interval step)"
                            .to_owned(),
                    ));
                };
                let stop = analyze_expr(stop_e, scope, catalog, Some(start.ty))?;
                if !matches!(stop.ty, Date | Timestamp | TimestampTz) && !is_null_literal(&stop) {
                    return Err(Error::TypeMismatch {
                        context: "generate_series stop".to_owned(),
                        expected: start.ty,
                        found: stop.ty,
                    });
                }
                let step = analyze_expr(step_e, scope, catalog, Some(Interval))?;
                if step.ty != Interval && !is_null_literal(&step) {
                    return Err(Error::TypeMismatch {
                        context: "generate_series step".to_owned(),
                        expected: Interval,
                        found: step.ty,
                    });
                }
                // A timestamptz range yields timestamptz; a date or timestamp range yields timestamp.
                let element_ty = if start.ty == TimestampTz {
                    TimestampTz
                } else {
                    Timestamp
                };
                return Ok(TypedExpr {
                    kind: TypedExprKind::SetReturning {
                        func,
                        args: vec![start, stop, step],
                    },
                    ty: element_ty,
                });
            }
            // Integer form: integers of any width; the elements take the widest of them.
            if !super::expr::is_integer_type(start.ty) && !is_null_literal(&start) {
                return Err(Error::TypeMismatch {
                    context: format!("{}() argument", func.name()),
                    expected: Int,
                    found: start.ty,
                });
            }
            // At least INTEGER, as the reference has no SMALLINT series.
            let mut element_ty = if is_null_literal(&start) {
                Int
            } else {
                super::wider_int(Int, start.ty)
            };
            let mut typed_args = vec![start];
            for arg in rest {
                let typed = analyze_expr(arg, scope, catalog, Some(Int))?;
                if !super::expr::is_integer_type(typed.ty) && !is_null_literal(&typed) {
                    return Err(Error::TypeMismatch {
                        context: format!("{}() argument", func.name()),
                        expected: Int,
                        found: typed.ty,
                    });
                }
                if !is_null_literal(&typed) {
                    element_ty = super::wider_int(element_ty, typed.ty);
                }
                typed_args.push(typed);
            }
            return Ok(TypedExpr {
                kind: TypedExprKind::SetReturning {
                    func,
                    args: typed_args,
                },
                ty: element_ty,
            });
        },
        // REGEXP_SPLIT_TO_TABLE(s, pattern [, flags]): two or three TEXT arguments → one TEXT per
        // split piece.
        Srf::RegexpSplitToTable => {
            if args.len() != 2 && args.len() != 3 {
                return Err(srf_arity_error(func, 2, args.len()));
            }
            let mut typed_args = Vec::with_capacity(args.len());
            for arg in args {
                let typed = analyze_expr(arg, scope, catalog, Some(ColumnType::Text))?;
                if typed.ty != ColumnType::Text && !is_null_literal(&typed) {
                    return Err(Error::TypeMismatch {
                        context: format!("{}() argument", func.name()),
                        expected: ColumnType::Text,
                        found: typed.ty,
                    });
                }
                typed_args.push(typed);
            }
            return Ok(TypedExpr {
                kind: TypedExprKind::SetReturning {
                    func,
                    args: typed_args,
                },
                ty: ColumnType::Text,
            });
        },
        // REGEXP_MATCHES(s, pattern [, flags]) → one TEXT[] row per match's capture groups. Same
        // (variadic) argument shape as REGEXP_SPLIT_TO_TABLE, but each output row is a TEXT[].
        Srf::RegexpMatches => {
            if args.len() != 2 && args.len() != 3 {
                return Err(srf_arity_error(func, 2, args.len()));
            }
            let mut typed_args = Vec::with_capacity(args.len());
            for arg in args {
                let typed = analyze_expr(arg, scope, catalog, Some(ColumnType::Text))?;
                if typed.ty != ColumnType::Text && !is_null_literal(&typed) {
                    return Err(Error::TypeMismatch {
                        context: format!("{}() argument", func.name()),
                        expected: ColumnType::Text,
                        found: typed.ty,
                    });
                }
                typed_args.push(typed);
            }
            return Ok(TypedExpr {
                kind: TypedExprKind::SetReturning {
                    func,
                    args: typed_args,
                },
                ty: ColumnType::Array(nusadb_core::engine::ArrayElem::Text),
            });
        },
        // JSON_ARRAY_ELEMENTS(json) → JSON per element.
        Srf::JsonArrayElements | Srf::JsonbArrayElements => (&[ColumnType::Json], ColumnType::Json),
        // JSONB_PATH_QUERY(json, path) → JSON per match.
        Srf::JsonPathQuery => (&[ColumnType::Json, ColumnType::Text], ColumnType::Json),
        // JSONB_OBJECT_KEYS(json) → TEXT per top-level key; JSONB_ARRAY_ELEMENTS_TEXT(json) →
        // TEXT per array element. JSONB_EACH(json) / JSONB_EACH_TEXT(json) → one row per object
        // member, this element type being the *key* column — their value column rides along as the
        // plan's pair column (see `SetReturningFunc::pair_value_type`).
        Srf::JsonObjectKeys
        | Srf::JsonbObjectKeys
        | Srf::JsonArrayElementsText
        | Srf::JsonbArrayElementsText
        | Srf::JsonEach
        | Srf::JsonbEach
        | Srf::JsonEachText
        | Srf::JsonbEachText => (&[ColumnType::Json], ColumnType::Text),
        // STRING_TO_TABLE(s, sep) → TEXT per split piece.
        Srf::StringToTable => (&[ColumnType::Text, ColumnType::Text], ColumnType::Text),
    };
    if args.len() != expected.len() {
        return Err(srf_arity_error(func, expected.len(), args.len()));
    }
    let mut typed_args = Vec::with_capacity(args.len());
    for (arg, want) in args.iter().zip(expected) {
        let typed = analyze_expr(arg, scope, catalog, Some(*want))?;
        // A bare string literal for a JSON argument is coerced to that type (the unknown-literal
        // rule), so `jsonb_object_keys('{...}')` type-checks like `'...'::json`.
        let typed = coerce_text_literal_to(typed, *want);
        if typed.ty != *want && !is_null_literal(&typed) {
            return Err(Error::TypeMismatch {
                context: format!("{}() argument", func.name()),
                expected: *want,
                found: typed.ty,
            });
        }
        typed_args.push(typed);
    }
    Ok(TypedExpr {
        kind: TypedExprKind::SetReturning {
            func,
            args: typed_args,
        },
        ty: element_ty,
    })
}

/// Arity error for a set-returning function call.
fn srf_arity_error(func: ast::SetReturningFunc, expected: usize, got: usize) -> Error {
    Error::FunctionArgs(format!(
        "{}() expects {expected} argument(s), got {got}",
        func.name()
    ))
}

/// Type-check one aggregate call and return `(typed_arg, result_ty)`.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-aggregate dispatch; grows with the aggregate surface, not complexity"
)]
pub(super) fn analyze_aggregate(
    func: ast::AggregateFunc,
    arg: Option<&ast::Expr>,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
    mut aggregates: Option<&mut Vec<AggregateCall>>,
) -> Result<(Option<TypedExpr>, ColumnType), Error> {
    // The aggregate's argument is analyzed with `aggregates` as its aggregate sink. A plain aggregate
    // passes `None`, so a nested aggregate argument (`sum(count(*))` with no window) is rejected. A
    // window aggregate (`sum(count(*)) OVER ()`) passes the sink, so its argument may itself be an
    // aggregate — the inner aggregate is computed at the group level and the window runs over the
    // grouped rows (double aggregation).
    match (func, arg) {
        // COUNT(*): no arg; counts every input row. A count is a BIGINT, as in the reference.
        (ast::AggregateFunc::Count, None) => Ok((None, ColumnType::BigInt)),
        // COUNT(expr) — counts non-NULL `expr`.
        (ast::AggregateFunc::Count, Some(arg)) => {
            let typed = analyze_expr_agg(arg, scope, catalog, None, aggregates.as_deref_mut())?;
            Ok((Some(typed), ColumnType::BigInt))
        },
        // SUM(expr) / AVG(expr) over a numeric or INTERVAL argument. SUM(Int)→Int, SUM(Float)→Float.
        (ast::AggregateFunc::Sum | ast::AggregateFunc::Avg, Some(arg)) => {
            let typed = analyze_expr_agg(arg, scope, catalog, None, aggregates.as_deref_mut())?;
            // SUM and AVG over INTERVAL yield an INTERVAL: the sum adds each field (months, days,
            // microseconds) separately, and the average divides that sum by the count with the
            // carry rule of `interval / number`.
            if typed.ty == ColumnType::Interval {
                return Ok((Some(typed), ColumnType::Interval));
            }
            if !is_numeric(typed.ty) {
                return Err(Error::TypeMismatch {
                    context: format!("{func:?} requires a numeric argument"),
                    expected: ColumnType::Int,
                    found: typed.ty,
                });
            }
            // SUM of SMALLINT or INT is a BIGINT, and SUM(BIGINT) a NUMERIC: a total can exceed
            // the range of its arguments' type, so it takes a wider one, as in the reference. SUM
            // of FLOAT stays FLOAT and SUM of NUMERIC is a NUMERIC without the argument's
            // precision and scale (the total may need more digits). AVG over an exact type (Int /
            // NUMERIC) is exact NUMERIC — `AVG(int)` must not lose precision in f64; only AVG of
            // FLOAT stays FLOAT.
            let unconstrained_numeric = ColumnType::Numeric {
                precision: 0,
                scale: 0,
            };
            let result_ty = match func {
                ast::AggregateFunc::Avg => {
                    if typed.ty == ColumnType::Float {
                        ColumnType::Float
                    } else {
                        unconstrained_numeric
                    }
                },
                // Only SUM reaches these arms (AVG is handled above).
                ast::AggregateFunc::Sum if typed.ty == ColumnType::BigInt => unconstrained_numeric,
                ast::AggregateFunc::Sum if matches!(typed.ty, ColumnType::Numeric { .. }) => {
                    unconstrained_numeric
                },
                ast::AggregateFunc::Sum
                    if matches!(typed.ty, ColumnType::SmallInt | ColumnType::Int) =>
                {
                    ColumnType::BigInt
                },
                _ => typed.ty,
            };
            Ok((Some(typed), result_ty))
        },
        // MIN(expr) / MAX(expr): any comparable type; result keeps the type, a NUMERIC without
        // the argument's precision and scale (an aggregate's result has none, as in the reference).
        (ast::AggregateFunc::Min | ast::AggregateFunc::Max, Some(arg)) => {
            let typed = analyze_expr_agg(arg, scope, catalog, None, aggregates.as_deref_mut())?;
            let ty = if matches!(typed.ty, ColumnType::Numeric { .. }) {
                ColumnType::Numeric {
                    precision: 0,
                    scale: 0,
                }
            } else {
                typed.ty
            };
            Ok((Some(typed), ty))
        },
        // ARRAY_AGG(expr) — collect values into an array; the element type is `expr`'s type, which
        // must be array-able (a scalar; not NUMERIC/JSON/nested-array).
        (ast::AggregateFunc::ArrayAgg, Some(arg)) => {
            let typed = analyze_expr_agg(arg, scope, catalog, None, aggregates.as_deref_mut())?;
            // A NUMERIC argument (e.g. `array_agg(0.5)` — a decimal literal now types as NUMERIC)
            // falls back to a FLOAT element, the same as `ARRAY[…]` literals: NUMERIC[] is
            // not a supported element type yet, so this preserves the earlier behavior.
            let elem = nusadb_core::engine::ArrayElem::from_column_type(typed.ty)
                .or_else(|| {
                    matches!(typed.ty, ColumnType::Numeric { .. })
                        .then(|| {
                            nusadb_core::engine::ArrayElem::from_column_type(ColumnType::Float)
                        })
                        .flatten()
                })
                .ok_or_else(|| {
                    Error::Unsupported(format!(
                        "array_agg() does not support an argument of type {:?}",
                        typed.ty
                    ))
                })?;
            Ok((Some(typed), ColumnType::Array(elem)))
        },
        // JSONB_AGG(expr) — collect every value (NULLs become JSON null) into a JSON array. The
        // argument may be any type (the executor serializes each element to JSON), so no element-type
        // restriction applies; result is JSON.
        // JSON_AGG(expr) collects any-typed values into a JSON array. JSON_OBJECT_AGG(key, value)'s
        // first argument is the key — any type, coerced to a text object key at execution; its value
        // is the second argument, resolved in the aggregate analysis arm. Both yield JSON.
        (
            ast::AggregateFunc::JsonAgg
            | ast::AggregateFunc::JsonbAgg
            | ast::AggregateFunc::JsonObjectAgg
            | ast::AggregateFunc::JsonbObjectAgg,
            Some(arg),
        ) => {
            let typed = analyze_expr_agg(arg, scope, catalog, None, aggregates.as_deref_mut())?;
            Ok((Some(typed), ColumnType::Json))
        },
        // BOOL_AND(expr) / BOOL_OR(expr) — boolean argument; result BOOL. A bare NULL argument types
        // as BOOL via the hint, so the empty/NULL-only group still yields a BOOL NULL.
        (ast::AggregateFunc::BoolAnd | ast::AggregateFunc::BoolOr, Some(arg)) => {
            let typed = analyze_expr_agg(
                arg,
                scope,
                catalog,
                Some(ColumnType::Bool),
                aggregates.as_deref_mut(),
            )?;
            if typed.ty != ColumnType::Bool {
                return Err(Error::TypeMismatch {
                    context: format!("{func:?} requires a boolean argument"),
                    expected: ColumnType::Bool,
                    found: typed.ty,
                });
            }
            Ok((Some(typed), ColumnType::Bool))
        },
        // BIT_AND(expr) / BIT_OR(expr) / BIT_XOR(expr) — bitwise fold; INT argument, INT result.
        (
            ast::AggregateFunc::BitAnd | ast::AggregateFunc::BitOr | ast::AggregateFunc::BitXor,
            Some(arg),
        ) => {
            let typed = analyze_expr_agg(
                arg,
                scope,
                catalog,
                Some(ColumnType::Int),
                aggregates.as_deref_mut(),
            )?;
            if !super::expr::is_integer_type(typed.ty) {
                return Err(Error::TypeMismatch {
                    context: format!("{func:?} requires an integer argument"),
                    expected: ColumnType::Int,
                    found: typed.ty,
                });
            }
            // The result has the argument's width, as in the reference.
            let ty = typed.ty;
            Ok((Some(typed), ty))
        },
        // STRING_AGG(expr, sep) — concatenate TEXT inputs; TEXT argument, TEXT result. The separator
        // is resolved in the aggregate analysis arm (it is a constant, not a per-row value).
        (ast::AggregateFunc::StringAgg, Some(arg)) => {
            let typed = analyze_expr_agg(
                arg,
                scope,
                catalog,
                Some(ColumnType::Text),
                aggregates.as_deref_mut(),
            )?;
            if typed.ty != ColumnType::Text {
                return Err(Error::TypeMismatch {
                    context: "STRING_AGG requires a text argument".to_owned(),
                    expected: ColumnType::Text,
                    found: typed.ty,
                });
            }
            Ok((Some(typed), ColumnType::Text))
        },
        // STDDEV / VARIANCE (sample) and STDDEV_POP / VAR_POP (population) — numeric argument.
        // Integer / NUMERIC input yields an exact NUMERIC statistic (matching the reference engine,
        // which computes these in numeric); FLOAT input stays FLOAT. (The two-argument statistics
        // below stay FLOAT for every numeric input, exactly as the reference engine's `float8`
        // covariance/correlation/regression do.)
        (
            ast::AggregateFunc::Stddev
            | ast::AggregateFunc::Variance
            | ast::AggregateFunc::StddevPop
            | ast::AggregateFunc::VarPop,
            Some(arg),
        ) => {
            let typed = analyze_expr_agg(arg, scope, catalog, None, aggregates.as_deref_mut())?;
            if !is_numeric(typed.ty) {
                return Err(Error::TypeMismatch {
                    context: format!("{func:?} requires a numeric argument"),
                    expected: ColumnType::Float,
                    found: typed.ty,
                });
            }
            let result_ty = if typed.ty == ColumnType::Float {
                ColumnType::Float
            } else {
                ColumnType::Numeric {
                    precision: 0,
                    scale: 0,
                }
            };
            Ok((Some(typed), result_ty))
        },
        // The first argument of the two-argument CORR / COVAR_* / REGR_* — numeric argument, FLOAT
        // result, except REGR_COUNT which is an INT pair count. (The second argument of the
        // two-argument forms is resolved by the caller in `analyze_expr`.)
        (
            ast::AggregateFunc::Corr
            | ast::AggregateFunc::CovarPop
            | ast::AggregateFunc::CovarSamp
            | ast::AggregateFunc::RegrCount
            | ast::AggregateFunc::RegrAvgx
            | ast::AggregateFunc::RegrAvgy
            | ast::AggregateFunc::RegrSxx
            | ast::AggregateFunc::RegrSyy
            | ast::AggregateFunc::RegrSxy
            | ast::AggregateFunc::RegrSlope
            | ast::AggregateFunc::RegrIntercept
            | ast::AggregateFunc::RegrR2,
            Some(arg),
        ) => {
            let typed = analyze_expr_agg(arg, scope, catalog, None, aggregates)?;
            if !is_numeric(typed.ty) {
                return Err(Error::TypeMismatch {
                    context: format!("{func:?} requires a numeric argument"),
                    expected: ColumnType::Float,
                    found: typed.ty,
                });
            }
            // REGR_COUNT yields the BIGINT pair count; every other two-argument statistic is FLOAT.
            let result_ty = if func == ast::AggregateFunc::RegrCount {
                ColumnType::BigInt
            } else {
                ColumnType::Float
            };
            Ok((Some(typed), result_ty))
        },
        // Ordered-set and hypothetical-set aggregates are resolved by `analyze_within_group`, never
        // here — a plain (non-WITHIN-GROUP) call is a loud error.
        (
            ast::AggregateFunc::PercentileCont
            | ast::AggregateFunc::PercentileDisc
            | ast::AggregateFunc::Mode
            | ast::AggregateFunc::Rank
            | ast::AggregateFunc::DenseRank
            | ast::AggregateFunc::PercentRank
            | ast::AggregateFunc::CumeDist,
            _,
        ) => Err(Error::InvalidStatement(
            "PERCENTILE_CONT / PERCENTILE_DISC / MODE / RANK / DENSE_RANK / PERCENT_RANK / \
             CUME_DIST require WITHIN GROUP syntax"
                .to_owned(),
        )),
        // GROUPING is a synthetic aggregate created by `rebase_onto_aggregation` from a scalar
        // `GROUPING(...)` call, never type-checked through this path; reject defensively.
        (ast::AggregateFunc::Grouping, _) => Err(Error::InvalidStatement(
            "GROUPING is resolved against the query's grouping sets, not as an aggregate"
                .to_owned(),
        )),
        // SUM/AVG/MIN/MAX without an argument is a parser error in practice,
        // but defensively reject here.
        (_, None) => Err(Error::FunctionArgs(format!(
            "{func:?} requires an argument"
        ))),
    }
}

/// The name an un-aliased select-list expression reports as its output column.
///
/// A call names its column after the function, which is what tools reading result-set metadata —
/// object mappers, reporting front-ends — key on; `count(*)` reporting `?column?` leaves them with
/// nothing to bind to. A cast keeps the name of what it converts, and anything with no name of its
/// own falls back to the placeholder.
pub(super) fn projection_name(expr: &ast::Expr) -> String {
    crate::stack::grow_if_short(move || projection_name_step(expr))
}

/// [`projection_name`], with the stack to go on with.
fn projection_name_step(expr: &ast::Expr) -> String {
    match expr {
        // A call to a function this engine does not know by name carries the name as written,
        // in the same shape a column does.
        ast::Expr::Column(name) | ast::Expr::FunctionCall { name, .. } => name.clone(),
        ast::Expr::QualifiedColumn { column, .. } => column.clone(),
        ast::Expr::Aggregate { func, .. } => func.name().to_owned(),
        // A cast to a narrower array keeps the name of what it converts, as any cast does.
        ast::Expr::ScalarFunction {
            func: ast::ScalarFunc::ArrayNarrow | ast::ScalarFunc::TimeNarrow,
            args,
        } => args
            .first()
            .map_or_else(|| "?column?".to_owned(), projection_name),
        ast::Expr::ScalarFunction { func, .. } => func.name().to_owned(),
        ast::Expr::Cast { expr, .. } => projection_name(expr),
        ast::Expr::Case { .. } => "case".to_owned(),
        ast::Expr::Coalesce(_) => "coalesce".to_owned(),
        // An anonymous composite constructor names its column `row`, as the reference engine does.
        ast::Expr::Row(_) => "row".to_owned(),
        // `(expr).field` names its column after the extracted field, as the reference engine does.
        ast::Expr::FieldAccess { field, .. } => field.clone(),
        _ => "?column?".to_owned(),
    }
}

/// A `LIMIT $n` or `OFFSET $n` whose parameter has no value yet: in a statement being described
/// the parameter is a `BIGINT` and the clause caps nothing, and anywhere else it was never bound.
fn unbound_row_count(param: Option<usize>) -> Result<(), Error> {
    let Some(n) = param else {
        return Ok(());
    };
    super::describe_mode::parameter_type(n, Some(ColumnType::BigInt))
        .map(|_| ())
        .ok_or_else(|| {
            Error::UndefinedParameter(format!(
                "parameter ${} was not bound (use a prepared statement with Bind)",
                n + 1
            ))
        })
}
