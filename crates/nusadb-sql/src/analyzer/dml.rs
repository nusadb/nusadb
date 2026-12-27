//! DML analyzers: INSERT (+RETURNING, CREATE INDEX/SEQUENCE), UPDATE, DELETE.
//!
//! Split verbatim out of `analyzer/mod.rs` (ADR 007). Siblings resolve via `use super::*`.
#![allow(clippy::wildcard_imports)]

use std::collections::HashMap;

use super::*;

// === INSERT ===============================================================

pub(super) fn analyze_insert(ins: ast::Insert, catalog: &dyn Catalog) -> Result<InsertPlan, Error> {
    analyze_insert_named(ins, None, None, catalog)
}

/// [`analyze_insert`], with `RETURNING` naming the target `name` when the statement wrote a name
/// other than the table's: a view it was rewritten from, whose `rights` the table is written with.
#[allow(
    clippy::too_many_lines,
    reason = "flat INSERT analysis: column resolution, per-cell typing, RETURNING, ON CONFLICT, RLS"
)]
fn analyze_insert_named(
    ins: ast::Insert,
    name: Option<&str>,
    rights: Option<&ViewRights>,
    catalog: &dyn Catalog,
) -> Result<InsertPlan, Error> {
    let overriding = ins.overriding;
    // The system-catalog namespace is reserved: a user INSERT into e.g. `nusadb_policies`
    // would forge a policy and bypass RLS entirely.
    enforce_system_catalog(&ins.table, catalog)?;
    // Resolve without the RLS refusal `resolve_table` applies: a non-superuser may INSERT rows its
    // policies' WITH CHECK admit, so RLS is enforced by the `rls_check` predicate below.
    // Not a base table: an auto-updatable view rewrites onto its base table; anything else is an
    // unknown relation.
    let Some(table) = super::lookup_table_ref(ins.schema.as_deref(), &ins.table, catalog)? else {
        if let Some(view) = resolve_updatable_view(ins.schema.as_deref(), &ins.table, catalog)? {
            return insert_through_view(ins, view, catalog);
        }
        return Err(Error::TableNotFound {
            name: super::qualified_display_opt(ins.schema.as_deref(), &ins.table),
        });
    };
    // `DEFAULT VALUES` names no target columns — every column is omitted and takes its DEFAULT.
    let targets = if matches!(ins.source, ast::InsertSource::DefaultValues) {
        Vec::new()
    } else {
        resolve_insert_columns(&ins, &table)?
    };
    // INSERT needs the privilege on the table, or a column-scoped INSERT grant on each target column.
    // (`DEFAULT VALUES` names no column, so it can only be satisfied table-wide.)
    let insert_columns: Vec<&str> = targets
        .iter()
        .filter_map(|&i| table.columns.get(i).map(|c| c.name.as_str()))
        .collect();
    on_base(rights, || {
        super::dcl::require_column_privilege(
            catalog,
            &table,
            &insert_columns,
            ast::Privilege::Insert,
        )
    })?;
    // A column the statement reads back needs SELECT on it: RETURNING hands back stored values (a
    // default, a trigger's change, or the existing row an upsert updated), and `DO UPDATE` reads the
    // existing row. An arbiter reads the existing rows too, but it asks for the columns it compares
    // itself (see `resolve_conflict_target`), which is all a `DO NOTHING` reads.
    let reads_target = !ins.returning.is_empty()
        || ins
            .on_conflict
            .as_ref()
            .is_some_and(|c| matches!(c.action, ast::ConflictAction::DoUpdate { .. }));
    let mut target_cols = on_base(rights, || {
        target_columns(&table, None, reads_target, catalog)
    })?;
    if let Some(rights) = rights {
        rights.limit(&table, &mut target_cols);
    }
    // Under row-level security a statement that reads rows back sees them through the SELECT
    // policies: RETURNING reads each written row, and a conflict target reads the existing rows it
    // compares, so the rows it writes must be ones the role may read (refused, not skipped).
    let reads_rows =
        !ins.returning.is_empty() || ins.on_conflict.as_ref().is_some_and(|c| c.target.is_some());
    // RETURNING projects the inserted rows: resolve it against the table's columns.
    // An alias stands for the target in every clause that names it.
    let alias = ins.alias.clone();
    let target_name = alias.as_deref().or(name).unwrap_or(&table.name);
    let returning = analyze_returning(&ins.returning, &table, target_name, &target_cols, catalog)?;
    // `ON CONFLICT`: `DO NOTHING` skips conflicting rows; `DO UPDATE` upserts the existing
    // row. Resolved against the target table (DO UPDATE also resolves the arbiter + EXCLUDED scope).
    let on_conflict = match ins.on_conflict {
        None => None,
        Some(conflict) => Some(analyze_on_conflict(
            conflict,
            &table,
            alias.as_deref(),
            &target_cols,
            catalog,
        )?),
    };
    let target_columns: Vec<ColumnDef> = targets
        .iter()
        .filter_map(|&index| table.columns.get(index).cloned())
        .collect();
    // For each target column, the reference naming its user-defined composite type (if it is a
    // composite column). A composite column stores as `TEXT`, so a `ROW(...)` / text value is
    // coerced to its type here.
    let mut composite_targets: Vec<Option<String>> = Vec::with_capacity(target_columns.len());
    for column in &target_columns {
        let key = catalog.lookup_composite_column(&table.schema, &table.name, &column.name)?;
        composite_targets.push(
            key.map(|key| super::type_key_reference(catalog, &key))
                .transpose()?,
        );
    }

    let source = match ins.source {
        ast::InsertSource::Values(rows_vec) => {
            let mut rows = Vec::with_capacity(rows_vec.len());
            for row in rows_vec {
                if row.len() != target_columns.len() {
                    return Err(Error::ArityMismatch {
                        context: "INSERT VALUES".to_owned(),
                        expected: target_columns.len(),
                        found: row.len(),
                    });
                }
                let mut typed_row = Vec::with_capacity(row.len());
                for ((value, column), composite) in
                    row.iter().zip(&target_columns).zip(&composite_targets)
                {
                    // A `None` cell is an explicit `DEFAULT`: leave it unresolved so the executor
                    // fills it from the column's default/serial/NULL, exactly like an omitted column.
                    let typed = match value {
                        // A composite column takes a `ROW(...)` / text value as its composite type;
                        // wrap it in a named cast so the composite construction/parse path types it.
                        // A bare `NULL` whole value is left alone so the ordinary NOT NULL check and
                        // NULL storage apply.
                        Some(expr) => match composite {
                            Some(type_name) if !super::typecheck::is_bare_null(expr) => {
                                let wrapped = ast::Expr::CastNamed {
                                    expr: Box::new(expr.clone()),
                                    type_name: type_name.clone(),
                                    try_cast: false,
                                };
                                Some(analyze_insert_value(&wrapped, column, catalog)?)
                            },
                            _ => Some(analyze_insert_value(expr, column, catalog)?),
                        },
                        None => None,
                    };
                    typed_row.push(typed);
                }
                rows.push(typed_row);
            }
            InsertSource::Values(rows)
        },
        // INSERT ... SELECT: analyze the subquery, then check that its output columns match
        // the target columns one-for-one (arity + per-column assignability).
        ast::InsertSource::Select(select) => {
            let mut plan = analyze_select(*select, catalog)?;
            if plan.projection.len() != target_columns.len() {
                return Err(Error::ArityMismatch {
                    context: "INSERT ... SELECT".to_owned(),
                    expected: target_columns.len(),
                    found: plan.projection.len(),
                });
            }
            for (proj, column) in plan.projection.iter_mut().zip(&target_columns) {
                // A bare `NULL` in the select list has no type of its own: it takes the target
                // column's, as it does in `INSERT ... VALUES`. A `NULL` inside an expression
                // (`CASE`, `COALESCE`, a subquery) has already been typed by that expression.
                if is_null_literal(&proj.expr) {
                    proj.expr.ty = column.ty;
                }
                if !super::typecheck::assignable_value(column.ty, &proj.expr) {
                    return Err(Error::TypeMismatch {
                        context: format!("INSERT ... SELECT into column `{}`", column.name),
                        expected: column.ty,
                        found: proj.expr.ty,
                    });
                }
            }
            InsertSource::Select(Box::new(plan))
        },
        // `DEFAULT VALUES` → a single empty row; with no target columns, the executor fills every
        // column from its DEFAULT (or NULL / NOT-NULL error when there is none).
        ast::InsertSource::DefaultValues => InsertSource::Values(vec![Vec::new()]),
    };

    // Row-level security: a non-superuser's inserted rows must satisfy the INSERT/ALL policies'
    // WITH CHECK (falling back to USING). Default-deny FALSE when no policy grants the insert, so an
    // RLS-enabled table with no INSERT policy rejects every non-superuser row. A statement that
    // reads rows back (`reads_rows`) also needs each proposed row to pass the SELECT/ALL policies'
    // USING. Through a view, the policies are those of the role the view runs as.
    let rls_check = on_base(rights, || -> Result<Option<TypedExpr>, Error> {
        if catalog.is_superuser() || !catalog.rls_enabled(&table.schema, &table.name)? {
            return Ok(None);
        }
        let scope = single_table_scope(&table);
        let check = build_rls_check_predicate(
            &table.schema,
            &table.name,
            ast::PolicyCommand::Insert,
            &scope,
            catalog,
        )?;
        Ok(Some(if reads_rows {
            let select = build_rls_predicate(
                &table.schema,
                &table.name,
                ast::PolicyCommand::Select,
                &scope,
                catalog,
            )?;
            and_exprs(check, select)
        } else {
            check
        }))
    })?;
    Ok(InsertPlan {
        table,
        columns: targets,
        source,
        returning,
        rls_check,
        // Set by `insert_through_view` when the target is a view WITH CHECK OPTION; a direct INSERT
        // has no view check.
        view_check: None,
        overriding,
        on_conflict,
    })
}

/// Resolve an `ON CONFLICT` clause against the target `table`. `DO NOTHING` needs no further
/// resolution (the executor checks every `PRIMARY KEY`/`UNIQUE` constraint); `DO UPDATE` resolves
/// the conflict arbiter and type-checks the `SET` assignments + optional `WHERE` against the combined
/// `[target ++ EXCLUDED]` scope.
fn analyze_on_conflict(
    conflict: ast::OnConflict,
    table: &TableSchema,
    alias: Option<&str>,
    target_cols: &[TargetColumn],
    catalog: &dyn Catalog,
) -> Result<OnConflictPlan, Error> {
    let ast::ConflictAction::DoUpdate {
        assignments,
        filter,
    } = conflict.action
    else {
        // DO NOTHING applies to any unique conflict, so a target is optional — but a stated one is
        // resolved and validated (a bad arbiter is rejected even when no row collides, as the
        // reference engine does).
        return Ok(OnConflictPlan::DoNothing {
            target: resolve_conflict_target(conflict.target, table, catalog)?,
        });
    };
    let Some(target) = resolve_conflict_target(conflict.target, table, catalog)? else {
        return Err(Error::InvalidStatement(
            "ON CONFLICT DO UPDATE requires a conflict target; \
             `ON CONFLICT (columns)` or `ON CONFLICT ON CONSTRAINT name`"
                .to_owned(),
        ));
    };
    // `DO UPDATE` updates the existing row: it needs UPDATE on the table, or on each column it sets.
    let set_columns: Vec<&str> = assignments.iter().map(|a| a.column.as_str()).collect();
    super::dcl::require_column_privilege(catalog, table, &set_columns, ast::Privilege::Update)?;
    // The combined scope: the existing row's columns (ordinals `[0, n)`) plus the proposed row as
    // `EXCLUDED` (ordinals `[n, 2n)`). `EXCLUDED` is reachable only via its qualifier, so a bare
    // column in the SET/WHERE refers to the existing (target) row. Both copies of a column are
    // readable only with SELECT on it.
    let mut scope = upsert_scope(table, alias);
    let both: Vec<TargetColumn> = target_cols.iter().chain(target_cols).copied().collect();
    gate_target_scope(&mut scope, &both);
    let mut typed = Vec::with_capacity(assignments.len());
    let mut seen = HashSet::new();
    for assignment in assignments {
        let (index, column) = find_column(&table.columns, &assignment.column, &table.name)?;
        if !seen.insert(index) {
            return Err(Error::DuplicateColumn {
                name: assignment.column.clone(),
            });
        }
        let Some(expr) = &assignment.value else {
            return Err(Error::Unsupported(
                "DEFAULT in ON CONFLICT DO UPDATE SET".to_owned(),
            ));
        };
        let value = super::expr::coerce_assigned_literal(
            analyze_expr(expr, &scope, catalog, Some(column.ty))?,
            column.ty,
        )?;
        check_assignable(column, &value)?;
        reject_conflict_subquery(&value)?;
        typed.push((index, value));
    }
    let filter = match filter {
        None => None,
        Some(predicate) => {
            let typed = analyze_expr(&predicate, &scope, catalog, Some(ColumnType::Bool))?;
            if typed.ty != ColumnType::Bool {
                return Err(Error::TypeMismatch {
                    context: "ON CONFLICT ... WHERE".to_owned(),
                    expected: ColumnType::Bool,
                    found: typed.ty,
                });
            }
            reject_conflict_subquery(&typed)?;
            Some(typed)
        },
    };
    let (rls_using, rls_update_check) = upsert_rls(table, &scope, catalog)?;
    Ok(OnConflictPlan::DoUpdate {
        target,
        assignments: typed,
        filter,
        rls_using,
        rls_update_check,
    })
}

/// The row-level security checks of an upsert on `table` for a non-superuser: the predicate the
/// conflicting row must pass over the combined `scope` (existing row then `EXCLUDED`), and the one
/// the row it writes must pass. `(None, None)` for a superuser or a table without row-level
/// security.
#[allow(
    clippy::type_complexity,
    reason = "the two checks of one upsert, built together from the same policies"
)]
fn upsert_rls(
    table: &TableSchema,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<(Option<Box<TypedExpr>>, Option<Box<TypedExpr>>), Error> {
    if catalog.is_superuser() || !catalog.rls_enabled(&table.schema, &table.name)? {
        return Ok((None, None));
    }
    // The existing row an upsert would update must be one the UPDATE policies' USING grant and, as
    // the conflict target reads it, one the SELECT policies' USING grant; the executor refuses any
    // other before evaluating anything of the statement's on it. The row it writes must pass the
    // UPDATE policies' WITH CHECK and stay readable through the SELECT policies. (A `DO UPDATE`
    // always names its target, so it always reads.)
    let policy = |command, check: bool, scope: &[ScopedColumn]| {
        if check {
            build_rls_check_predicate(&table.schema, &table.name, command, scope, catalog)
        } else {
            build_rls_predicate(&table.schema, &table.name, command, scope, catalog)
        }
    };
    let conflict_scope = super::target_named(scope, table.columns.len(), &table.name);
    let row_scope = single_table_scope(table);
    let using = and_exprs(
        policy(ast::PolicyCommand::Update, false, &conflict_scope)?,
        policy(ast::PolicyCommand::Select, false, &conflict_scope)?,
    );
    let check = and_exprs(
        policy(ast::PolicyCommand::Update, true, &row_scope)?,
        policy(ast::PolicyCommand::Select, false, &row_scope)?,
    );
    Ok((Some(Box::new(using)), Some(Box::new(check))))
}

/// Resolve an `ON CONFLICT` conflict target to a [`ConflictArbiter`]. `ON CONFLICT (cols)` maps each
/// column name to its ordinal (the executor still checks those ordinals form a declared key); `ON
/// CONFLICT ON CONSTRAINT name` carries the name through (the executor looks it up). `None` (no
/// target) yields `None` — valid only for `DO NOTHING`.
///
/// The arbiter reads the existing rows to find a conflict, so it needs SELECT on the columns it
/// compares: the target's columns and the columns its `WHERE` reads, or the key of the named
/// constraint. A name that is not a key the catalog lists must pass the check for every column of
/// the table to reach the executor, which decides whether it names a constraint; a session that
/// cannot is told the name does not exist. This is the whole of what a `DO NOTHING` reads of the
/// table.
fn resolve_conflict_target(
    target: Option<ast::ConflictTarget>,
    table: &TableSchema,
    catalog: &dyn Catalog,
) -> Result<Option<ConflictArbiter>, Error> {
    let require_read = |ordinals: &[usize]| {
        let names: Vec<&str> = ordinals
            .iter()
            .filter_map(|&i| table.columns.get(i).map(|c| c.name.as_str()))
            .collect();
        super::dcl::require_column_privilege(catalog, table, &names, ast::Privilege::Select)
    };
    match target {
        None => Ok(None),
        Some(ast::ConflictTarget::Columns(cols)) => {
            let mut ordinals = Vec::with_capacity(cols.len());
            for name in &cols {
                let (index, _) = find_column(&table.columns, name, &table.name)?;
                ordinals.push(index);
            }
            require_read(&ordinals)?;
            Ok(Some(ConflictArbiter::Columns(ordinals)))
        },
        Some(ast::ConflictTarget::ColumnsWhere { columns, predicate }) => {
            let mut ordinals = Vec::with_capacity(columns.len());
            for name in &columns {
                let (index, _) = find_column(&table.columns, name, &table.name)?;
                ordinals.push(index);
            }
            // One complete expression, nothing after it.
            crate::parser::predicate_conjuncts(&predicate)?;
            require_read(&ordinals)?;
            // The inference predicate reads only the target row: a boolean over its columns, each
            // needing SELECT wherever the predicate refers to it.
            let expr = crate::parser::parse_expression(&predicate)?;
            let mut scope = single_table_scope(table);
            gate_target_scope(&mut scope, &target_columns(table, None, true, catalog)?);
            let typed = analyze_expr(&expr, &scope, &EmptyCatalog, Some(ColumnType::Bool))?;
            if typed.ty != ColumnType::Bool {
                return Err(Error::TypeMismatch {
                    context: "ON CONFLICT (columns) WHERE".to_owned(),
                    expected: ColumnType::Bool,
                    found: typed.ty,
                });
            }
            Ok(Some(ConflictArbiter::ColumnsWhere(ordinals, predicate)))
        },
        Some(ast::ConflictTarget::Constraint(name)) => {
            // A key constraint is backed by an index of its name; an expression key, or a name the
            // catalog does not list, reads every column as far as this check knows.
            let key = catalog
                .list_indexes_in(&table.schema, &table.name)?
                .into_iter()
                .find(|index| index.name == name && index.key_exprs.is_empty());
            let read: Vec<usize> = table
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| key.as_ref().is_none_or(|k| k.columns.contains(&c.name)))
                .map(|(i, _)| i)
                .collect();
            match require_read(&read) {
                // A name that is no key of this table names nothing a privilege could be missing
                // on, so the session hears what any other session hears from the executor. The
                // statement is refused either way.
                Err(Error::PermissionDenied(_)) if key.is_none() => {
                    return Err(Error::Coded {
                        message: format!(
                            "constraint \"{name}\" for table \"{}\" does not exist",
                            table.name
                        ),
                        sqlstate: "42704", // undefined_object
                    });
                },
                checked => checked?,
            }
            Ok(Some(ConflictArbiter::Constraint(name)))
        },
    }
}

/// The combined `[target ++ EXCLUDED]` scope for an `ON CONFLICT DO UPDATE`: the target
/// table's columns at ordinals `[0, n)` and a second copy qualified `excluded` (reachable only as
/// `excluded.col`) at `[n, 2n)`, matching the row the executor evaluates assignments against. The
/// target's columns are qualified by `alias` when the statement gives one, else by the table name.
fn upsert_scope(table: &TableSchema, alias: Option<&str>) -> Vec<ScopedColumn> {
    let mut scope = alias.map_or_else(
        || single_table_scope(table),
        |alias| scope_of_aliased(table, alias),
    );
    scope.extend(table.columns.iter().map(|def| ScopedColumn {
        table: None,
        qualifier: "excluded".to_owned(),
        def: def.clone(),
        qualified_only: true,
        composite_type: None,
        enum_type: None,
        // The `EXCLUDED` pseudo-relation of `ON CONFLICT` is the proposed row, not a base-table read.
        select_granted: true,
        whole_row_rank: IN_SCOPE_ORDER,
        view: None,
    }));
    scope
}

/// Reject a subquery in a `DO UPDATE` assignment/predicate: the executor evaluates them
/// against an in-memory combined row, with no correlated-subquery machinery.
fn reject_conflict_subquery(expr: &TypedExpr) -> Result<(), Error> {
    if crate::executor::ops::contains_subquery(expr) {
        return Err(Error::Unsupported(
            "a subquery in ON CONFLICT DO UPDATE is not supported".to_owned(),
        ));
    }
    Ok(())
}

/// Resolve a `RETURNING` clause against the affected table's columns. The scope is the
/// affected row (every column of `table`, in table order), so `RETURNING *` and `RETURNING col`
/// resolve like a single-table projection; `target_cols` (parallel to the columns) says which of
/// them the session may `SELECT`, and a reference to any other is refused. Aggregates are not
/// meaningful over a per-row `RETURNING` and are rejected. An empty clause yields an empty
/// projection (the caller returns a row count).
pub(super) fn analyze_returning(
    returning: &[ast::SelectItem],
    table: &TableSchema,
    qualifier: &str,
    target_cols: &[TargetColumn],
    catalog: &dyn Catalog,
) -> Result<Vec<Projection>, Error> {
    if returning.is_empty() {
        return Ok(Vec::new());
    }
    let mut scope = scope_of_aliased(table, qualifier);
    gate_target_scope(&mut scope, target_cols);
    let mut aggregates = Vec::new();
    let source_len = scope.len();
    let projection = analyze_projection(
        returning.to_vec(),
        &scope,
        catalog,
        &mut aggregates,
        source_len,
    )?;
    if !aggregates.is_empty() {
        return Err(Error::InvalidGrouping(
            "aggregate functions are not allowed in RETURNING".to_owned(),
        ));
    }
    Ok(projection)
}

/// Resolve a `CREATE INDEX` against the catalog: the target table must exist, and every key
/// and `INCLUDE` column must be a column of it. The access method defaults to `BTree`; `USING hnsw`
/// builds a vector index over a single `VECTOR(n)` column instead. Builds an [`IndexDef`]
/// (and, for `hnsw`, a [`VectorIndexSpec`]) for the executor.
pub(super) fn analyze_create_index(
    ci: ast::CreateIndex,
    catalog: &dyn Catalog,
) -> Result<CreateIndexPlan, Error> {
    use nusadb_core::engine::{IndexDef, IndexKind};

    enforce_system_catalog(&ci.table, catalog)?;
    super::enforce_system_index_name(&ci.name, catalog)?;
    let table = super::lookup_table_ref(ci.table_schema.as_deref(), &ci.table, catalog)?
        .ok_or_else(|| Error::TableNotFound {
            name: super::qualified_display_opt(ci.table_schema.as_deref(), &ci.table),
        })?;
    // Adding an index restructures the table — the owner's right, like ALTER and DROP.
    super::dcl::require_table_ownership(catalog, &table, "create an index on")?;
    // A unique index lives on one table, and a partitioned parent holds no rows of its own, so it
    // could not see a duplicate across partitions. Refuse it rather than accept an index that never
    // rejects anything.
    if ci.unique
        && catalog
            .partition_key_columns(&super::qualified_display(&table.schema, &table.name))?
            .is_some()
    {
        return Err(Error::Coded {
            message: format!(
                "a unique index cannot be created on partitioned table \"{}\"; declare a UNIQUE \
                 constraint on it (enforced across its partitions) or create the unique index on \
                 each partition",
                table.name
            ),
            sqlstate: "0A000",
        });
    }
    // Every plain key column and every INCLUDE column must exist (find_column reports
    // ColumnNotFound). Expression keys are validated below by type-checking them against the table.
    for column in ci.columns.iter().chain(&ci.include) {
        find_column(&table.columns, column, &table.name)?;
    }
    // Functional/expression keys and the partial predicate are re-parsed and evaluated per row on
    // the write path against a MINIMAL catalog (no function/table lookup) — so they are validated
    // here against that same empty catalog, not the real one. This keeps CREATE and maintenance
    // consistent: a key/predicate the write path cannot resolve (e.g. a SQL `CREATE FUNCTION` UDF,
    // whose lookup the write path lacks) is rejected LOUDLY now rather than silently producing an
    // index that maintenance can never populate. Built-in functions
    // and Rust UDFs resolve without a catalog, so they still pass.
    let index_catalog = EmptyCatalog;
    for expr_sql in &ci.key_exprs {
        validate_index_key_expr(expr_sql, &table, &index_catalog)
            .map_err(|e| super::explain_unresolved_function(e, "index expression", catalog))?;
    }
    // Partial-index predicate: must be a boolean, subquery-free expression over the table's columns
    // (same contract as a CHECK predicate).
    if let Some(pred) = &ci.predicate {
        let expr = crate::parser::parse_expression(pred)?;
        let calls = super::UserCalls::open();
        let typed = analyze_expr(
            &expr,
            &single_table_scope(&table),
            &index_catalog,
            Some(ColumnType::Bool),
        )
        .map_err(|e| super::explain_unresolved_function(e, "index predicate", catalog))?;
        if typed.ty != ColumnType::Bool {
            return Err(Error::TypeMismatch {
                context: "partial index predicate".to_owned(),
                expected: ColumnType::Bool,
                found: typed.ty,
            });
        }
        if crate::executor::ops::contains_subquery(&typed) {
            return Err(Error::Unsupported(
                "a partial index predicate may not contain a subquery".to_owned(),
            ));
        }
        // Only new DDL is checked: an index already in the catalog keeps loading and working.
        super::require_immutable(&typed, "index predicate", &calls)?;
    }
    let vector = if ci.using.as_deref() == Some("hnsw") {
        Some(analyze_hnsw_index(&ci, &table)?)
    } else {
        // A VECTOR column is indexed by the `hnsw` vector index; a scalar method over the
        // opaque vector bytes would index nothing a query can use, so it stays refused.
        if let Some(col) = ci.columns.iter().find(|c| {
            table
                .columns
                .iter()
                .any(|tc| tc.name == **c && matches!(tc.ty, ColumnType::Vector(_)))
        }) {
            return Err(Error::Unsupported(format!(
                "an index on VECTOR column \"{col}\" requires USING hnsw"
            )));
        }
        None
    };
    // The declared access method: `hash` and `brin` are recorded as the index's kind; `gin`,
    // `gist`, and `spgist` have no distinct structure here, so they back onto the default tree.
    // Either way the same B-tree answers the scans, which covers at least what each method
    // promises — results are identical, only the physical layout differs from the reference.
    let kind = match ci.using.as_deref() {
        Some("hash") => IndexKind::Hash,
        Some("brin") => IndexKind::Brin,
        _ => IndexKind::BTree,
    };
    let method = ci.using.clone();
    Ok(CreateIndexPlan {
        def: IndexDef {
            name: ci.name,
            table: table.id,
            columns: ci.columns,
            key_exprs: ci.key_exprs,
            // `NULLS NOT DISTINCT` rides in the stored predicate (the index catalog has no field
            // for it); see `parser::tag_index_predicate`.
            predicate: crate::parser::tag_index_predicate(
                ci.predicate,
                ci.unique && ci.nulls_not_distinct,
            ),
            include: ci.include,
            kind,
            unique: ci.unique,
        },
        vector,
        if_not_exists: ci.if_not_exists,
        name_parts: ci.name_parts,
        method,
        key_orders: ci.key_orders,
    })
}

/// Validate a functional/expression index key: it must parse, type-check against `table`'s columns,
/// and contain no aggregate (rejected by the `None` aggregate sink) or subquery — the executor
/// re-parses and evaluates it per row against a row-only scope where neither resolves.
fn validate_index_key_expr(
    expr_sql: &str,
    table: &TableSchema,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    let expr = crate::parser::parse_expression(expr_sql)?;
    let calls = super::UserCalls::open();
    let typed = analyze_expr(&expr, &single_table_scope(table), catalog, None)?;
    if crate::executor::ops::contains_subquery(&typed) {
        return Err(Error::Unsupported(
            "a functional index key may not contain a subquery".to_owned(),
        ));
    }
    // A key must map a row to the same value whenever it is computed, or a lookup misses the entry
    // written for it. Checked only here, at `CREATE INDEX`: an index already in the catalog keeps
    // loading and being maintained.
    super::require_immutable(&typed, "index expression", &calls)
}

/// Validate a `USING hnsw` vector index: exactly one `VECTOR(n)` key column, no `UNIQUE`,
/// no `INCLUDE`. Returns the resolved [`VectorIndexSpec`] the executor records in the vector-index
/// catalog.
fn analyze_hnsw_index(
    ci: &ast::CreateIndex,
    table: &TableSchema,
) -> Result<VectorIndexSpec, Error> {
    if ci.unique {
        return Err(Error::Unsupported("a UNIQUE hnsw vector index".to_owned()));
    }
    if !ci.include.is_empty() {
        return Err(Error::Unsupported(
            "INCLUDE columns on an hnsw vector index".to_owned(),
        ));
    }
    let [column] = ci.columns.as_slice() else {
        return Err(Error::InvalidStatement(
            "an hnsw vector index must be over exactly one VECTOR column".to_owned(),
        ));
    };
    let (column_ordinal, def) = find_column(&table.columns, column, &table.name)?;
    let ColumnType::Vector(dim) = def.ty else {
        return Err(Error::InvalidStatement(
            "an hnsw index requires a VECTOR(n) column".to_owned(),
        ));
    };
    // The operator class picks the distance metric the graph is built under. Defaulting to cosine
    // keeps every index written before this was settable meaning what it already meant.
    let metric = match &ci.operator_class {
        None => crate::hnsw::Metric::Cosine,
        Some(name) => crate::hnsw::Metric::from_operator_class(name).ok_or_else(|| {
            Error::ObjectNotFound(format!(
                "operator class `{name}` on an hnsw index (expected one of `vector_l2_ops`, \
                 `vector_cosine_ops`, `vector_ip_ops`, `vector_l1_ops`)"
            ))
        })?,
    };
    Ok(VectorIndexSpec {
        name: ci.name.clone(),
        schema: table.schema.clone(),
        table: table.name.clone(),
        column: column.clone(),
        column_ordinal,
        dim: dim as usize,
        metric,
    })
}

/// Fold a `CREATE SEQUENCE` statement's options into a [`SequenceDef`].
///
/// Options must be integer constants (the realistic surface); a non-constant is rejected. Unspecified
/// bounds default to `MINVALUE 1` and `MAXVALUE` of `i64::MAX` for an ascending sequence and to
/// `MINVALUE` of `i64::MIN` and `MAXVALUE -1` for a descending one; `START` defaults to the bound the
/// sequence starts from (the minimum ascending, the maximum descending), `INCREMENT` to 1, no cycle.
/// A zero increment, `MINVALUE` not below `MAXVALUE` and a `START` outside the bounds are refused
/// (`22023`). `CACHE` is accepted and ignored (the engine has no cache concept).
pub(super) fn analyze_create_sequence(
    cs: ast::CreateSequence,
) -> Result<CreateSequencePlan, Error> {
    use nusadb_core::engine::SequenceDef;

    let mut increment = 1i64;
    let mut min_value: Option<i64> = None;
    let mut max_value: Option<i64> = None;
    let mut start: Option<i64> = None;
    let mut cycle = false;
    for option in &cs.options {
        match option {
            ast::SequenceOption::Increment(e) => increment = const_i64(e)?,
            ast::SequenceOption::MinValue(Some(e)) => min_value = Some(const_i64(e)?),
            ast::SequenceOption::MaxValue(Some(e)) => max_value = Some(const_i64(e)?),
            ast::SequenceOption::Start(e) => start = Some(const_i64(e)?),
            ast::SequenceOption::Cycle(b) => cycle = *b,
            // NO MINVALUE / NO MAXVALUE → fall back to the default bound; CACHE is a no-op.
            ast::SequenceOption::MinValue(None)
            | ast::SequenceOption::MaxValue(None)
            | ast::SequenceOption::Cache(_) => {},
            // RESTART repositions an existing counter — it belongs to `ALTER SEQUENCE`, not `CREATE`.
            ast::SequenceOption::Restart(_) => {
                return Err(Error::InvalidStatement(
                    "RESTART is not valid in CREATE SEQUENCE".to_owned(),
                ));
            },
        }
    }
    if increment == 0 {
        return Err(Error::InvalidParameterValue(
            "INCREMENT must not be zero".to_owned(),
        ));
    }
    // A descending sequence runs from -1 down to the smallest BIGINT unless told otherwise.
    let descending = increment < 0;
    let min_value = min_value.unwrap_or(if descending { i64::MIN } else { 1 });
    let max_value = max_value.unwrap_or(if descending { -1 } else { i64::MAX });
    if min_value >= max_value {
        return Err(Error::InvalidParameterValue(format!(
            "MINVALUE ({min_value}) must be less than MAXVALUE ({max_value})"
        )));
    }
    let start = start.unwrap_or(if descending { max_value } else { min_value });
    if start < min_value {
        return Err(Error::InvalidParameterValue(format!(
            "START value ({start}) cannot be less than MINVALUE ({min_value})"
        )));
    }
    if start > max_value {
        return Err(Error::InvalidParameterValue(format!(
            "START value ({start}) cannot be greater than MAXVALUE ({max_value})"
        )));
    }
    let schema = cs
        .schema
        .unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned());
    Ok(CreateSequencePlan {
        schema,
        def: SequenceDef {
            name: cs.name,
            start,
            increment,
            min_value,
            max_value,
            cycle,
        },
        if_not_exists: cs.if_not_exists,
        reserved_name: None,
    })
}

/// Lower `ALTER SEQUENCE [IF EXISTS] name <options>` to a partial [`SequenceChange`]. `NO MINVALUE`
/// / `NO MAXVALUE` reset to the same defaults `CREATE` uses; `CACHE` is a no-op; `RESTART` becomes
/// the counter reposition the engine applies.
pub(super) fn analyze_alter_sequence(a: ast::AlterSequence) -> Result<AlterSequencePlan, Error> {
    use nusadb_core::engine::{SequenceChange, SequenceRestart};

    let mut change = SequenceChange::default();
    for option in &a.options {
        match option {
            ast::SequenceOption::Increment(e) => change.increment = Some(const_i64(e)?),
            ast::SequenceOption::MinValue(Some(e)) => change.min_value = Some(const_i64(e)?),
            ast::SequenceOption::MaxValue(Some(e)) => change.max_value = Some(const_i64(e)?),
            ast::SequenceOption::Start(e) => change.start = Some(const_i64(e)?),
            ast::SequenceOption::Cycle(b) => change.cycle = Some(*b),
            ast::SequenceOption::Restart(Some(e)) => {
                change.restart = Some(SequenceRestart::To(const_i64(e)?));
            },
            ast::SequenceOption::Restart(None) => change.restart = Some(SequenceRestart::ToStart),
            // `NO MINVALUE` / `NO MAXVALUE` reset to the engine's default bounds (as `CREATE` does);
            // `CACHE` has no effect.
            ast::SequenceOption::MinValue(None) => change.min_value = Some(1),
            ast::SequenceOption::MaxValue(None) => change.max_value = Some(i64::MAX),
            ast::SequenceOption::Cache(_) => {},
        }
    }
    Ok(AlterSequencePlan {
        name: a.name,
        schema: a.schema,
        if_exists: a.if_exists,
        change,
    })
}

/// Evaluate a sequence-option expression to a constant `i64` — an integer literal or its negation.
pub(super) fn const_i64(expr: &ast::Expr) -> Result<i64, Error> {
    match expr {
        ast::Expr::Literal(ast::Value::Int(n)) => Ok(*n),
        ast::Expr::Unary {
            op: ast::UnaryOp::Negate,
            expr,
        } => match expr.as_ref() {
            ast::Expr::Literal(ast::Value::Int(n)) => n.checked_neg().ok_or_else(|| {
                Error::InvalidParameterValue("sequence option value out of range".to_owned())
            }),
            _ => Err(Error::InvalidStatement(
                "sequence option must be an integer constant".to_owned(),
            )),
        },
        _ => Err(Error::InvalidStatement(
            "sequence option must be an integer constant".to_owned(),
        )),
    }
}

pub(super) fn resolve_insert_columns(
    ins: &ast::Insert,
    table: &TableSchema,
) -> Result<Vec<usize>, Error> {
    if ins.columns.is_empty() {
        return Ok((0..table.columns.len()).collect());
    }
    let mut seen = HashSet::new();
    let mut indices = Vec::with_capacity(ins.columns.len());
    for name in &ins.columns {
        if !seen.insert(name.as_str()) {
            return Err(Error::DuplicateColumn { name: name.clone() });
        }
        let (index, _) = find_column(&table.columns, name, &table.name)?;
        indices.push(index);
    }
    Ok(indices)
}

pub(super) fn analyze_insert_value(
    value: &ast::Expr,
    column: &ColumnDef,
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    // `INSERT ... VALUES` expressions cannot reference columns: empty scope.
    let typed = analyze_expr(value, &[], catalog, Some(column.ty))?;
    // A `NULL` for a `NOT NULL` column is refused by the executor, after the row's `BEFORE`
    // triggers, which may replace it.
    // A bare string literal is "unknown"-typed and adopts an integer / float / boolean target, so
    // `INSERT INTO t(int_col) VALUES ('123')` stores `123` and `VALUES ('xyz')` loud-rejects at
    // evaluation. (A genuinely TEXT-typed value into a non-text column still stays a real mismatch;
    // bit / temporal / … columns already accept a text literal through their own length-checked
    // assignment path, so they are left untouched here.)
    let typed = super::expr::coerce_assigned_literal(typed, column.ty)?;
    check_assignable(column, &typed)?;
    Ok(typed)
}

// === UPDATE / DELETE ======================================================

/// The transitive inheritance/partition descendants an `UPDATE`/`DELETE` on `table` must also touch,
/// or empty when it targets nothing extra: an `ONLY` write, a database with no inheritance, or a
/// non-parent table (including a view). Gated on the cheap `any_inheritance` probe so an ordinary
/// write pays almost nothing.
fn write_descendants(
    only: bool,
    schema: Option<&str>,
    table: &str,
    catalog: &dyn Catalog,
) -> Result<Vec<String>, Error> {
    if only || !catalog.any_inheritance()? {
        return Ok(Vec::new());
    }
    // Only a real base table can be an inheritance/partition parent; a view resolves to `None` here.
    let Some(resolved) = super::lookup_table_ref(schema, table, catalog)? else {
        return Ok(Vec::new());
    };
    // Edges are keyed by the schema-qualified name (bare = `public`); the returned descendants are
    // such keys too.
    catalog.inheritance_descendants(&super::qualified_display(&resolved.schema, &resolved.name))
}

/// Defensive guard: `analyze_update`/`analyze_delete` must only ever be handed a single-table write —
/// either an `ONLY` write or one on a non-parent. A non-`ONLY` write on a parent-with-descendants is
/// routed through [`analyze_update_stmt`]/[`analyze_delete_stmt`], which build the per-descendant
/// sub-plans; if one reaches here directly it would silently touch only the parent, so refuse it.
fn reject_inheritance_write(
    table: &str,
    only: bool,
    verb: &str,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    if !only && catalog.any_inheritance()? && !catalog.inheritance_descendants(table)?.is_empty() {
        return Err(Error::Internal(format!(
            "{verb} on inheritance parent \"{table}\" reached single-table analysis without \
             propagation (should route through analyze_{}_stmt)",
            verb.to_ascii_lowercase()
        )));
    }
    Ok(())
}

/// Analyze an `UPDATE`, propagating to inheritance/partition descendants when the target is a parent
/// and `ONLY` was not given: the write becomes the parent's own (`ONLY`) update plus one
/// `UPDATE ONLY <descendant>` sub-plan per transitive descendant. Each sub-plan's target is reached
/// through the parent, so its privileges and row-level security are the parent's; every other
/// table the statement reads (a subquery, a `FROM` source, a policy), including the same
/// descendant named again, is checked as itself. An ordinary/`ONLY`/non-parent update analyzes as a
/// single table.
pub(super) fn analyze_update_stmt(
    upd: ast::Update,
    catalog: &dyn Catalog,
) -> Result<UpdatePlan, Error> {
    update_with_descendants(upd, None, catalog)
}

/// [`analyze_update_stmt`], for a statement rewritten from the view `view` when it has one.
fn update_with_descendants(
    upd: ast::Update,
    view: Option<&ViewWrite>,
    catalog: &dyn Catalog,
) -> Result<UpdatePlan, Error> {
    let descendants = write_descendants(upd.only, upd.schema.as_deref(), &upd.table, catalog)?;
    if descendants.is_empty() {
        return analyze_update(upd, catalog, None, view);
    }
    let mut parent = upd.clone();
    parent.only = true;
    let mut plan = analyze_update(parent, catalog, None, view)?;
    // Each descendant is reached through the parent: its target takes the parent's privileges and
    // row-level security, so all of them share one lookup of the parent's grants.
    let UpdatePlan {
        table: parent_table,
        propagate,
        ..
    } = &mut plan;
    let reads_target = update_reads_target(&upd) || view.is_some_and(ViewWrite::reads_target);
    let via = on_base(view.map(|v| &v.rights), || {
        Via::new(parent_table, reads_target, catalog)
    })?;
    for descendant in descendants {
        // The descendant is a schema-qualified edge key, bare for `public`; split it and name the
        // schema explicitly so the sub-plan targets exactly the recorded table. A bare name would
        // resolve through the session's search path and could reach a lookalike in another schema,
        // which would then be written with the parent's privileges.
        let (sub_schema, sub_name) = super::split_qualified(&descendant);
        let mut sub = upd.clone();
        sub.only = true;
        sub.schema = Some(sub_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned());
        sub_name.clone_into(&mut sub.table);
        let mut sub_plan = analyze_update(sub, catalog, Some(&via), view)?;
        // Reached through the parent: a bound-leaving new image moves to its sibling partition.
        sub_plan.partition_via_parent = true;
        propagate.push(sub_plan);
    }
    Ok(plan)
}

/// Analyze a `DELETE`, propagating to inheritance/partition descendants — the `DELETE` counterpart of
/// [`analyze_update_stmt`].
pub(super) fn analyze_delete_stmt(
    del: ast::Delete,
    catalog: &dyn Catalog,
) -> Result<DeletePlan, Error> {
    delete_with_descendants(del, None, catalog)
}

/// [`analyze_delete_stmt`], for a statement rewritten from the view `view` when it has one.
fn delete_with_descendants(
    del: ast::Delete,
    view: Option<&ViewWrite>,
    catalog: &dyn Catalog,
) -> Result<DeletePlan, Error> {
    let descendants = write_descendants(del.only, del.schema.as_deref(), &del.table, catalog)?;
    if descendants.is_empty() {
        return analyze_delete(del, catalog, None, view);
    }
    let mut parent = del.clone();
    parent.only = true;
    let mut plan = analyze_delete(parent, catalog, None, view)?;
    // As in `analyze_update_stmt`: each descendant's target is reached through the parent.
    let DeletePlan {
        table: parent_table,
        propagate,
        ..
    } = &mut plan;
    let reads_target = delete_reads_target(&del) || view.is_some_and(ViewWrite::reads_target);
    let via = on_base(view.map(|v| &v.rights), || {
        Via::new(parent_table, reads_target, catalog)
    })?;
    for descendant in descendants {
        // As in `analyze_update_stmt`: split the qualified edge key into the sub-plan's target.
        let (sub_schema, sub_name) = super::split_qualified(&descendant);
        let mut sub = del.clone();
        sub.only = true;
        sub.schema = Some(sub_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned());
        sub_name.clone_into(&mut sub.table);
        propagate.push(analyze_delete(sub, catalog, Some(&via), view)?);
    }
    Ok(plan)
}

/// The parent a write's target is reached through, for a sub-plan of a statement on that parent.
pub(super) struct Via<'a> {
    /// The table the statement names.
    parent: &'a TableSchema,
    /// The session's SELECT on the parent's columns, parallel to them.
    select_grants: Vec<bool>,
    /// Each column of the parent by name, as its position there. A target holds the parent's
    /// columns under the same names, wherever it holds them.
    positions: HashMap<&'a str, usize>,
}

impl<'a> Via<'a> {
    /// One lookup of the session's grants on `parent`, for all the targets reached through it.
    fn new(
        parent: &'a TableSchema,
        reads_target: bool,
        catalog: &dyn Catalog,
    ) -> Result<Self, Error> {
        Ok(Self {
            parent,
            select_grants: target_grants(parent, reads_target, catalog)?,
            positions: parent
                .columns
                .iter()
                .enumerate()
                .map(|(position, c)| (c.name.as_str(), position))
                .collect(),
        })
    }
}

/// What a statement on a write target may do with one of the target's columns.
#[derive(Clone, Copy)]
pub(super) struct TargetColumn {
    /// Whether the session may read it.
    readable: bool,
    /// Its [`ScopedColumn::whole_row_rank`].
    whole_row_rank: Option<usize>,
}

impl TargetColumn {
    /// A column the session may read, for a target whose reads were authorized elsewhere.
    const READABLE: Self = Self {
        readable: true,
        whole_row_rank: IN_SCOPE_ORDER,
    };
}

/// Whether a statement can read a column of its target: only a `WHERE`, a `RETURNING` or a `SET`
/// value that is not a constant can.
fn update_reads_target(upd: &ast::Update) -> bool {
    upd.filter.is_some()
        || !upd.returning.is_empty()
        || !upd
            .assignments
            .iter()
            .all(|a| matches!(a.value, None | Some(ast::Expr::Literal(_))))
}

/// [`update_reads_target`] for a `DELETE`.
const fn delete_reads_target(del: &ast::Delete) -> bool {
    del.filter.is_some() || !del.returning.is_empty()
}

/// The session's SELECT on each column of `table`, parallel to its columns. A statement that
/// `reads_target` needs them looked up; any other reaches no check that consults them, so it pays
/// for no lookup and they say unreadable in case one ever does.
fn target_grants(
    table: &TableSchema,
    reads_target: bool,
    catalog: &dyn Catalog,
) -> Result<Vec<bool>, Error> {
    if reads_target {
        super::column_select_grants(table, catalog)
    } else {
        Ok(vec![false; table.columns.len()])
    }
}

/// What the statement may do with each column of `table`, the target of a write, parallel to
/// `table.columns`. Without `via` the columns are read on the grants on `table`. A target reached
/// through a parent stands for the row of the table the statement names: a column is readable with
/// SELECT on the parent's column of the same name, a whole row takes the parent's columns in the
/// parent's order, and a column the parent does not have is neither.
fn target_columns(
    table: &TableSchema,
    via: Option<&Via<'_>>,
    reads_target: bool,
    catalog: &dyn Catalog,
) -> Result<Vec<TargetColumn>, Error> {
    let Some(via) = via else {
        let grants = target_grants(table, reads_target, catalog)?;
        return Ok(grants
            .into_iter()
            .map(|readable| TargetColumn {
                readable,
                whole_row_rank: IN_SCOPE_ORDER,
            })
            .collect());
    };
    Ok(table
        .columns
        .iter()
        .map(|c| {
            let position = via.positions.get(c.name.as_str()).copied();
            TargetColumn {
                readable: position.is_some_and(|p| via.select_grants.get(p) == Some(&true)),
                whole_row_rank: position,
            }
        })
        .collect())
}

/// Mark each column of a write target's scope as `target_cols` (parallel to the target's columns,
/// which lead the scope) says, so a reference to a column the session may not `SELECT` is refused
/// wherever the statement reads it: a `SET` expression, the `WHERE`, `RETURNING` or a subquery
/// correlated to the target row, alone or as part of a whole row.
fn gate_target_scope(scope: &mut [ScopedColumn], target_cols: &[TargetColumn]) {
    for (col, target) in scope.iter_mut().zip(target_cols) {
        col.select_granted = target.readable;
        col.whole_row_rank = target.whole_row_rank;
    }
}

/// What a write rewritten from an auto-updatable view keeps of the view: the rows it exposes. The
/// statement itself names the view, so this is resolved apart from it, under the name the view's
/// definition gives its base table.
pub(super) struct ViewWrite {
    /// The name of the base table in the view's definition.
    qualifier: String,
    /// The view's row filter.
    filter: Option<ast::Expr>,
    /// What the names of the view's definition were bound to (see [`view_text`]).
    bindings: Option<NameBindings>,
    /// Whose rights the base table is written with.
    rights: ViewRights,
}

impl ViewWrite {
    /// Whether the view's filter reads a column of the target.
    const fn reads_target(&self) -> bool {
        self.filter.is_some()
    }

    /// `filter` narrowed to the rows the view exposes. `scope` leads with the `width` columns of the
    /// target.
    fn narrow(
        &self,
        filter: Option<TypedExpr>,
        scope: &[ScopedColumn],
        width: usize,
        catalog: &dyn Catalog,
    ) -> Result<Option<TypedExpr>, Error> {
        let scope = super::target_named(scope, width, &self.qualifier);
        let exposed = self.rights.on_base(|| {
            view_text(self.bindings.as_ref(), catalog, |text| {
                analyze_predicate(self.filter.clone(), &scope, text)
            })
        })?;
        Ok(match (filter, exposed) {
            (Some(filter), Some(exposed)) => Some(and_exprs(filter, exposed)),
            (filter, exposed) => filter.or(exposed),
        })
    }
}

/// Refuse a secondary UPDATE/DELETE source that has the target's name: `name.col` would then mean
/// either table. One of them needs an alias, as in a SELECT's FROM.
fn reject_repeated_qualifier(target: &str, source: &str) -> Result<(), Error> {
    if target == source {
        return Err(Error::Coded {
            message: format!(
                "table name \"{source}\" specified more than once; give one of them an alias"
            ),
            sqlstate: "42712", // duplicate_alias
        });
    }
    Ok(())
}

/// Analyze a single-table `UPDATE`. `via` is the parent the target is reached through, for a
/// sub-plan of an `UPDATE` on that parent: the target then takes the parent's privileges and
/// row-level security, and nothing else in the statement does.
#[allow(
    clippy::too_many_lines,
    reason = "flat UPDATE analysis: RLS, assignment typing, FROM sources, RETURNING"
)]
pub(super) fn analyze_update(
    upd: ast::Update,
    catalog: &dyn Catalog,
    via: Option<&Via<'_>>,
    view: Option<&ViewWrite>,
) -> Result<UpdatePlan, Error> {
    // The system-catalog namespace is reserved: a user UPDATE of e.g. `nusadb_policies`
    // could widen a policy's USING predicate and bypass RLS.
    enforce_system_catalog(&upd.table, catalog)?;
    // Resolve without the RLS refusal `resolve_table` applies: a non-superuser may UPDATE the rows
    // its policies' USING grant (folded into `filter`) to values its WITH CHECK admit (`rls_check`).
    let Some(table) = super::lookup_table_ref(upd.schema.as_deref(), &upd.table, catalog)? else {
        if let Some(view) = resolve_updatable_view(upd.schema.as_deref(), &upd.table, catalog)? {
            let view_name = upd.table.clone();
            return update_through_view(upd, view, &view_name, catalog);
        }
        return Err(Error::TableNotFound {
            name: super::qualified_display_opt(upd.schema.as_deref(), &upd.table),
        });
    };
    reject_inheritance_write(
        &super::qualified_display(&table.schema, &table.name),
        upd.only,
        "UPDATE",
        catalog,
    )?;
    // The table whose privileges and row-level security govern the target.
    let access = via.map_or(&table, |v| v.parent);
    // Through a view, the table is written with the rights the view runs with.
    let rights = view.map(|v| &v.rights);
    // UPDATE needs the privilege on the table, or a column-scoped UPDATE grant on each SET column.
    let update_columns: Vec<&str> = upd.assignments.iter().map(|a| a.column.as_str()).collect();
    on_base(rights, || {
        super::dcl::require_column_privilege(
            catalog,
            access,
            &update_columns,
            ast::Privilege::Update,
        )
    })?;
    // Every column of the target the statement reads, in a SET expression, the WHERE, RETURNING or a
    // correlated subquery, needs SELECT on it (table-wide or on the column). An unconditional
    // `UPDATE t SET c = 1` reads nothing and needs only UPDATE, which keeps a write-only role
    // write-only. Through a view, the session needs SELECT on the view's column as well.
    let reads_target = update_reads_target(&upd) || view.is_some_and(ViewWrite::reads_target);
    let base_cols = on_base(rights, || {
        target_columns(&table, via, reads_target, catalog)
    })?;
    let mut target_cols = base_cols.clone();
    if let Some(rights) = rights {
        rights.limit(&table, &mut target_cols);
    }
    // The statement names the target by its alias, else by the table it names: the parent, for a
    // sub-plan reached through it.
    let target_qual = upd.alias.clone().unwrap_or_else(|| access.name.clone());
    // RETURNING projects the updated rows, resolved against the table's (post-update) columns.
    let returning = analyze_returning(&upd.returning, &table, &target_qual, &target_cols, catalog)?;
    // UPDATE ... FROM: resolve a single named FROM table and extend the scope with it, so the
    // SET values and WHERE may reference its columns (at ordinals `target_width + j` of the
    // concatenated `target ++ from` row the executor evaluates against).
    let from = upd
        .from
        .map(|f| resolve_update_from(f, catalog))
        .transpose()?;
    // When the target is aliased (`UPDATE t AS x`), the SET values and WHERE reference it by the
    // alias (which shadows the table name), so build the scope under the alias qualifier. Built via
    // `base_scope` (ungated) so composite/enum columns carry their type names — `(col).field` in the
    // WHERE / SET expressions resolves exactly as it does in a SELECT.
    let mut scope = base_scope(&table, &target_qual, catalog, false)?;
    gate_target_scope(&mut scope, &target_cols);
    let mut from_table: Option<TableSchema> = None;
    let mut from_plan: Option<Box<SelectPlan>> = None;
    if let Some((qualifier, (schema, plan, readable))) = from {
        // A FROM source is a de-facto join: a source table whose row-level security applies to the
        // session comes back as a derived table over it (`resolve_aux_relation`), its policies
        // applied before the SET values or the WHERE see a row. A named source without a plan
        // that the policies still bind would leak; refuse it (fail closed).
        if plan.is_none()
            && !catalog.is_superuser()
            && catalog.rls_enabled(&schema.schema, &schema.name)?
        {
            return Err(Error::Unsupported(format!(
                "row-level security on `{}` combined with UPDATE ... FROM is not yet supported",
                schema.name
            )));
        }
        reject_repeated_qualifier(&target_qual, &qualifier)?;
        scope.extend(aux_scope(&schema, &qualifier, &readable));
        from_plan = plan.map(Box::new);
        from_table = Some(schema);
    }
    let mut assignments = Vec::with_capacity(upd.assignments.len());
    let mut seen = HashSet::new();
    for assignment in upd.assignments {
        let (index, column) = find_column(&table.columns, &assignment.column, &table.name)?;
        if !seen.insert(index) {
            return Err(Error::DuplicateColumn {
                name: assignment.column.clone(),
            });
        }
        // `SET column = DEFAULT`: the executor assigns the column's default for each row.
        let Some(expr) = &assignment.value else {
            assignments.push(Assignment::default_of(index, column.ty));
            continue;
        };
        // A `NULL` for a `NOT NULL` column is refused by the executor, after the row's `BEFORE`
        // triggers, which may replace it. A bare string literal takes the column's type, as in
        // `INSERT`.
        let value = super::expr::coerce_assigned_literal(
            analyze_expr(expr, &scope, catalog, Some(column.ty))?,
            column.ty,
        )?;
        check_assignable(column, &value)?;
        assignments.push(Assignment {
            column: index,
            value,
            default: false,
        });
    }
    let mut filter = analyze_predicate(upd.filter, &scope, catalog)?;
    if let Some(view) = view {
        // The view's filter is the view's, and reads the target on the view's rights.
        let mut view_scope = scope.clone();
        gate_target_scope(&mut view_scope, &base_cols);
        filter = view.narrow(filter, &view_scope, table.columns.len(), catalog)?;
    }
    // Row-level security: a non-superuser may update only the rows the UPDATE/ALL policies'
    // USING grant (a security barrier over the filter, like DELETE), and only to values their WITH CHECK
    // admit (`rls_check`, evaluated against each post-update row by the executor). Default-deny
    // FALSE on both sides when no policy applies. A statement that reads the target (its WHERE,
    // RETURNING or a SET value) reads rows, so the SELECT/ALL policies' USING applies too: to the
    // rows it may match and, as a check, to the rows it writes back, which it would return.
    // Through a view, the policies are those of the role the view runs as.
    let rls_check = on_base(rights, || -> Result<Option<TypedExpr>, Error> {
        Ok(
            if !catalog.is_superuser() && catalog.rls_enabled(&access.schema, &access.name)? {
                let policy_scope = super::target_named(&scope, table.columns.len(), &access.name);
                let mut using = build_rls_predicate(
                    &access.schema,
                    &access.name,
                    ast::PolicyCommand::Update,
                    &policy_scope,
                    catalog,
                )?;
                let mut check = build_rls_check_predicate(
                    &access.schema,
                    &access.name,
                    ast::PolicyCommand::Update,
                    &policy_scope,
                    catalog,
                )?;
                if reads_target {
                    let select = build_rls_predicate(
                        &access.schema,
                        &access.name,
                        ast::PolicyCommand::Select,
                        &policy_scope,
                        catalog,
                    )?;
                    using = and_exprs(select.clone(), using);
                    check = and_exprs(check, select);
                }
                filter = Some(security_barrier(using, filter.take())?);
                Some(check)
            } else {
                None
            },
        )
    })?;
    Ok(UpdatePlan {
        table,
        from: from_table,
        from_plan,
        assignments,
        filter,
        returning,
        rls_check,
        // Set by `update_through_view` when the target is a view WITH CHECK OPTION; a direct UPDATE
        // has no view check.
        view_check: None,
        // Populated by `analyze_update_stmt` for a non-`ONLY` update on an inheritance/partition
        // parent; a single-table analysis carries none.
        propagate: Vec::new(),
        partition_via_parent: false,
    })
}

/// Resolve an `UPDATE ... FROM` / `DELETE ... USING` clause to its single source relation: the
/// qualifier (alias, else table name) its columns are referenced by, and the relation as
/// [`resolve_aux_relation`] resolves it. A join (multiple comma sources) is rejected.
fn resolve_update_from(
    from: ast::FromClause,
    catalog: &dyn Catalog,
) -> Result<(String, super::select::AuxRelation), Error> {
    if !from.joins.is_empty() {
        return Err(Error::Unsupported(
            "UPDATE ... FROM / DELETE ... USING with a join is not yet supported (use a single \
             source)"
                .to_owned(),
        ));
    }
    let base = from.base;
    let qualifier = base.alias.clone().unwrap_or_else(|| base.name.clone());
    Ok((qualifier, resolve_aux_relation(&base, catalog)?))
}

/// The scope of an `UPDATE ... FROM` / `DELETE ... USING` / `MERGE ... USING` source under
/// `qualifier`: each column readable as far as the session may `SELECT` it (`readable`, parallel to
/// the columns).
fn aux_scope(table: &TableSchema, qualifier: &str, readable: &[bool]) -> Vec<ScopedColumn> {
    table
        .columns
        .iter()
        .zip(readable)
        .map(|(def, &select_granted)| ScopedColumn {
            table: None,
            qualifier: qualifier.to_owned(),
            def: def.clone(),
            qualified_only: false,
            // Composite field access on a secondary UPDATE/DELETE source is out of first-cut scope.
            composite_type: None,
            select_granted,
            whole_row_rank: IN_SCOPE_ORDER,
            view: None,
            enum_type: None,
        })
        .collect()
}

/// Analyze a single-table `DELETE`. `via` is the parent the target is reached through, as for
/// [`analyze_update`].
pub(super) fn analyze_delete(
    del: ast::Delete,
    catalog: &dyn Catalog,
    via: Option<&Via<'_>>,
    view: Option<&ViewWrite>,
) -> Result<DeletePlan, Error> {
    // The system-catalog namespace is reserved: a user DELETE on e.g. `nusadb_rls` would
    // switch row-level security off for the affected tables.
    enforce_system_catalog(&del.table, catalog)?;
    // Resolve the target without the RLS refusal `resolve_table` applies: a non-superuser may
    // DELETE the rows its policies grant, so RLS is enforced by injecting a predicate below rather
    // than refusing.
    let Some(table) = super::lookup_table_ref(del.schema.as_deref(), &del.table, catalog)? else {
        if let Some(view) = resolve_updatable_view(del.schema.as_deref(), &del.table, catalog)? {
            let view_name = del.table.clone();
            return delete_through_view(del, view, &view_name, catalog);
        }
        return Err(Error::TableNotFound {
            name: super::qualified_display_opt(del.schema.as_deref(), &del.table),
        });
    };
    reject_inheritance_write(
        &super::qualified_display(&table.schema, &table.name),
        del.only,
        "DELETE",
        catalog,
    )?;
    // The table whose privileges and row-level security govern the target.
    let access = via.map_or(&table, |v| v.parent);
    // Through a view, the table is written with the rights the view runs with.
    let rights = view.map(|v| &v.rights);
    on_base(rights, || {
        super::dcl::require_table_privilege(catalog, access, ast::Privilege::Delete)
    })?;
    // As for UPDATE: every column of the target the statement reads needs SELECT on it.
    let reads_target = delete_reads_target(&del) || view.is_some_and(ViewWrite::reads_target);
    let base_cols = on_base(rights, || {
        target_columns(&table, via, reads_target, catalog)
    })?;
    let mut target_cols = base_cols.clone();
    if let Some(rights) = rights {
        rights.limit(&table, &mut target_cols);
    }
    // As for UPDATE: the target goes by its alias, else by the table the statement names.
    let target_qual = del.alias.clone().unwrap_or_else(|| access.name.clone());
    // RETURNING projects the deleted rows, resolved against the table's columns.
    let returning = analyze_returning(&del.returning, &table, &target_qual, &target_cols, catalog)?;
    // DELETE ... USING: resolve a single named source table and extend the scope, so the
    // WHERE may reference its columns (at ordinals `target_width + j` of `target ++ using`). Reuses
    // the same single-named-table resolution as UPDATE ... FROM.
    let using = del
        .using
        .map(|u| resolve_update_from(u, catalog))
        .transpose()?;
    // When the target is aliased (`DELETE FROM t AS x`), the WHERE (and USING join) reference it by
    // the alias, which shadows the table name — so build the target scope under the alias qualifier,
    // exactly as `UPDATE t AS x` does. Built via `base_scope` (ungated) so composite/enum columns
    // carry their type names — `(col).field` in the WHERE resolves exactly as in a SELECT.
    let mut scope = base_scope(&table, &target_qual, catalog, false)?;
    gate_target_scope(&mut scope, &target_cols);
    let mut using_table: Option<TableSchema> = None;
    let mut using_plan: Option<Box<SelectPlan>> = None;
    if let Some((qualifier, (schema, plan, readable))) = using {
        // A USING source is a de-facto join: a source table whose row-level security applies to
        // the session comes back as a derived table over it (`resolve_aux_relation`), its policies
        // applied before the WHERE sees a row. A named source without a plan that the policies
        // still bind would leak; refuse it (fail closed).
        if plan.is_none()
            && !catalog.is_superuser()
            && catalog.rls_enabled(&schema.schema, &schema.name)?
        {
            return Err(Error::Unsupported(format!(
                "row-level security on `{}` combined with DELETE ... USING is not yet supported",
                schema.name
            )));
        }
        reject_repeated_qualifier(&target_qual, &qualifier)?;
        scope.extend(aux_scope(&schema, &qualifier, &readable));
        using_plan = plan.map(Box::new);
        using_table = Some(schema);
    }
    let mut filter = analyze_predicate(del.filter, &scope, catalog)?;
    if let Some(view) = view {
        // As for UPDATE: the view's filter reads the target on the view's rights.
        let mut view_scope = scope.clone();
        gate_target_scope(&mut view_scope, &base_cols);
        filter = view.narrow(filter, &view_scope, table.columns.len(), catalog)?;
    }
    // Row-level security: a non-superuser may only delete rows the DELETE/ALL policies grant.
    // DELETE has no WITH CHECK, so injecting the USING predicate is complete (default-deny FALSE
    // when no policy applies, like SELECT). A statement that reads the target (its WHERE or
    // RETURNING) may also match only the rows the SELECT/ALL policies let it read. Through a view,
    // the policies are those of the role the view runs as.
    let policy = on_base(rights, || -> Result<Option<TypedExpr>, Error> {
        if catalog.is_superuser() || !catalog.rls_enabled(&access.schema, &access.name)? {
            return Ok(None);
        }
        let policy_scope = super::target_named(&scope, table.columns.len(), &access.name);
        let mut policy = build_rls_predicate(
            &access.schema,
            &access.name,
            ast::PolicyCommand::Delete,
            &policy_scope,
            catalog,
        )?;
        if reads_target {
            let select = build_rls_predicate(
                &access.schema,
                &access.name,
                ast::PolicyCommand::Select,
                &policy_scope,
                catalog,
            )?;
            policy = and_exprs(select, policy);
        }
        Ok(Some(policy))
    })?;
    if let Some(policy) = policy {
        filter = Some(security_barrier(policy, filter)?);
    }
    Ok(DeletePlan {
        table,
        using: using_table,
        using_plan,
        filter,
        returning,
        // Populated by `analyze_delete_stmt` for a non-`ONLY` delete on an inheritance/partition
        // parent; a single-table analysis carries none.
        propagate: Vec::new(),
    })
}

/// Analyze `MERGE INTO target USING source ON ... WHEN [NOT] MATCHED ...`. The target must be a plain
/// named table; the source may be a plain table OR a derived relation (`VALUES` / subquery / set
/// operation), resolved like `UPDATE ... FROM` / `DELETE ... USING` (a `LATERAL` source is rejected).
/// Every clause expression is type-checked against the combined `target ++ source` scope; a `WHEN
/// MATCHED` UPDATE assigns target columns, a `WHEN NOT MATCHED` INSERT fills target columns from
/// source values.
pub(super) fn analyze_merge(m: ast::Merge, catalog: &dyn Catalog) -> Result<MergePlan, Error> {
    enforce_system_catalog(&m.target.name, catalog)?;
    if m.target.subquery.is_some()
        || m.target.values.is_some()
        || m.target.set_op.is_some()
        || m.target.lateral
    {
        return Err(Error::InvalidStatement(
            "MERGE target must be a plain table".to_owned(),
        ));
    }
    let table = super::lookup_table_ref(m.target.schema.as_deref(), &m.target.name, catalog)?
        .ok_or_else(|| Error::TableNotFound {
            name: super::qualified_display_opt(m.target.schema.as_deref(), &m.target.name),
        })?;
    // The USING source may be a plain table OR a derived relation (`VALUES` / subquery / set
    // operation) — resolved uniformly, exactly as `UPDATE ... FROM` / `DELETE ... USING` do. A
    // derived source carries an inlined plan the executor materializes; a plain table has `None` and
    // is scanned. `LATERAL` stays unsupported (rejected inside `resolve_aux_relation`).
    let (source, source_plan, source_readable) = resolve_aux_relation(&m.source, catalog)?;
    // MERGE always reads the target — the `ON` condition matches against its rows — and then writes
    // it in whichever ways its WHEN arms name. Require exactly those: SELECT unconditionally, plus
    // INSERT / UPDATE / DELETE per the arms present. Without this a role with no privileges at all
    // on the target could read it through the match and rewrite it through the actions.
    super::dcl::require_table_privilege(catalog, &table, ast::Privilege::Select)?;
    for when in &m.whens {
        match when {
            ast::MergeWhen::NotMatched { .. } => {
                super::dcl::require_table_privilege(catalog, &table, ast::Privilege::Insert)?;
            },
            ast::MergeWhen::Matched { action, .. }
            | ast::MergeWhen::NotMatchedBySource { action, .. } => {
                let privilege = match action {
                    ast::MatchedAction::Delete => ast::Privilege::Delete,
                    ast::MatchedAction::Update { .. } => ast::Privilege::Update,
                };
                super::dcl::require_table_privilege(catalog, &table, privilege)?;
            },
        }
    }
    // Row-level security on the MERGE target is not yet wired (the matched UPDATE/DELETE side would
    // not enforce the policies' USING / WITH CHECK that a plain UPDATE/DELETE does). Reject rather
    // than silently bypass RLS for a non-superuser; a superuser bypasses RLS anyway.
    if !catalog.is_superuser() && catalog.rls_enabled(&table.schema, &table.name)? {
        return Err(Error::Unsupported(
            "MERGE on a row-level-security protected table is not yet supported".to_owned(),
        ));
    }
    // A source table whose row-level security applies to the session comes back as a derived
    // table over it (`resolve_aux_relation`), its policies applied before the match reads a row. A
    // named source without a plan that the policies still bind would leak; refuse it.
    if source_plan.is_none()
        && !catalog.is_superuser()
        && catalog.rls_enabled(&source.schema, &source.name)?
    {
        return Err(Error::Unsupported(
            "MERGE USING a row-level security protected source table is not yet supported"
                .to_owned(),
        ));
    }
    let target_qual = m.target.alias.clone().unwrap_or_else(|| table.name.clone());
    let source_qual = m
        .source
        .alias
        .clone()
        .unwrap_or_else(|| source.name.clone());
    let mut scope = scope_of_aliased(&table, &target_qual);
    scope.extend(aux_scope(&source, &source_qual, &source_readable));

    let on = analyze_expr(&m.on, &scope, catalog, Some(ColumnType::Bool))?;
    if on.ty != ColumnType::Bool {
        return Err(Error::TypeMismatch {
            context: "MERGE ON condition".to_owned(),
            expected: ColumnType::Bool,
            found: on.ty,
        });
    }

    let mut whens = Vec::with_capacity(m.whens.len());
    for when in m.whens {
        whens.push(analyze_merge_when(when, &table, &scope, catalog)?);
    }
    Ok(MergePlan {
        table,
        source,
        source_plan: source_plan.map(Box::new),
        on,
        whens,
    })
}

/// Analyze one `WHEN [NOT] MATCHED` clause of a `MERGE` against the combined `target ++ source` scope.
fn analyze_merge_when(
    when: ast::MergeWhen,
    table: &TableSchema,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<MergeWhen, Error> {
    match when {
        ast::MergeWhen::Matched { pred, action } => Ok(MergeWhen::Matched {
            pred: analyze_predicate(pred, scope, catalog)?,
            action: analyze_merge_matched_action(action, table, scope, catalog)?,
        }),
        ast::MergeWhen::NotMatchedBySource { pred, action } => Ok(MergeWhen::NotMatchedBySource {
            pred: analyze_predicate(pred, scope, catalog)?,
            action: analyze_merge_matched_action(action, table, scope, catalog)?,
        }),
        ast::MergeWhen::NotMatched { pred, insert } => {
            let pred = analyze_predicate(pred, scope, catalog)?;
            let columns: Vec<usize> = if insert.columns.is_empty() {
                (0..table.columns.len()).collect()
            } else {
                insert
                    .columns
                    .iter()
                    .map(|name| find_column(&table.columns, name, &table.name).map(|(i, _)| i))
                    .collect::<Result<_, _>>()?
            };
            if insert.values.len() != columns.len() {
                return Err(Error::ArityMismatch {
                    context: "MERGE WHEN NOT MATCHED INSERT".to_owned(),
                    expected: columns.len(),
                    found: insert.values.len(),
                });
            }
            let mut values = Vec::with_capacity(insert.values.len());
            for (val, &col_idx) in insert.values.iter().zip(&columns) {
                let column = table
                    .columns
                    .get(col_idx)
                    .ok_or_else(|| Error::ColumnNotFound {
                        table: table.name.clone(),
                        column: col_idx.to_string(),
                    })?;
                let value = super::expr::coerce_assigned_literal(
                    analyze_expr(val, scope, catalog, Some(column.ty))?,
                    column.ty,
                )?;
                check_assignable(column, &value)?;
                values.push(value);
            }
            Ok(MergeWhen::NotMatched {
                pred,
                columns,
                values,
            })
        },
    }
}

/// Analyze the `THEN {UPDATE SET ... | DELETE}` action of a clause that acts on an existing target
/// row (`WHEN MATCHED` / `WHEN NOT MATCHED BY SOURCE`). Assignments name target columns and are
/// type-checked against the combined `target ++ source` scope; a column may be assigned once.
fn analyze_merge_matched_action(
    action: ast::MatchedAction,
    table: &TableSchema,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<MergeMatchedAction, Error> {
    match action {
        ast::MatchedAction::Update { assignments } => {
            let mut typed = Vec::with_capacity(assignments.len());
            let mut seen = HashSet::new();
            for a in assignments {
                let (index, column) = find_column(&table.columns, &a.column, &table.name)?;
                if !seen.insert(index) {
                    return Err(Error::DuplicateColumn { name: a.column });
                }
                let Some(expr) = &a.value else {
                    typed.push(Assignment::default_of(index, column.ty));
                    continue;
                };
                let value = super::expr::coerce_assigned_literal(
                    analyze_expr(expr, scope, catalog, Some(column.ty))?,
                    column.ty,
                )?;
                check_assignable(column, &value)?;
                typed.push(Assignment {
                    column: index,
                    value,
                    default: false,
                });
            }
            Ok(MergeMatchedAction::Update { assignments: typed })
        },
        ast::MatchedAction::Delete => Ok(MergeMatchedAction::Delete),
    }
}

// === INSTEAD OF triggers ==================================================
//
// DML on a view with an `INSTEAD OF` trigger plans as trigger firings: the statement itself
// writes nothing. The analyzer resolves everything against the view's OUTPUT columns (the
// trigger's `NEW`/`OLD` row shape).

/// The view's synthetic schema (its output columns) plus its body plan, for the instead-of path.
fn instead_of_view(
    view_name: &str,
    key: &str,
    catalog: &dyn Catalog,
) -> Result<(TableSchema, SelectPlan), Error> {
    let body = super::select::resolve_view(key, catalog)?;
    let explicit = catalog.lookup_view_columns(key)?;
    let mut schema = super::select::cte_schema(view_name, &explicit, &body)?;
    // The view's own schema, read from its key as the trigger gate reads it, so the firing looks
    // up the triggers of this view and not those of a namesake in the default schema.
    super::split_qualified(key)
        .0
        .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
        .clone_into(&mut schema.schema);
    Ok((schema, body))
}

/// The output columns of the view `key` (named `view_name`), the row shape its `INSTEAD OF`
/// triggers see as `NEW` and `OLD`.
///
/// # Errors
/// The view does not resolve; propagates catalog errors.
pub(super) fn view_output_schema(
    view_name: &str,
    key: &str,
    catalog: &dyn Catalog,
) -> Result<TableSchema, Error> {
    instead_of_view(view_name, key, catalog).map(|(schema, _)| schema)
}

/// The session's privileges for a write on the view `key` (with output columns `schema`) that its
/// `INSTEAD OF` trigger carries out: `privilege` on the view's `columns` it writes (table-wide for
/// `DELETE`, or when it names none), and, when the statement `reads` the view's rows, SELECT on
/// every column of the view.
fn require_instead_of_privileges(
    key: &str,
    schema: &TableSchema,
    privilege: ast::Privilege,
    columns: &[&str],
    reads: bool,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    let object = super::dcl::view_object(key);
    if privilege == ast::Privilege::Delete {
        if !catalog.is_superuser() {
            super::dcl::require_privilege(catalog, ast::ObjectKind::Table, &object, privilege)?;
        }
    } else {
        super::dcl::require_relation_column_privilege(catalog, &object, columns, privilege)?;
    }
    if reads {
        let all: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        super::dcl::require_relation_column_privilege(
            catalog,
            &object,
            &all,
            ast::Privilege::Select,
        )?;
    }
    Ok(())
}

/// The view ordinals an `INSERT` column list names; an empty list is every column in view order.
fn view_ordinals(columns: &[String], schema: &TableSchema) -> Result<Vec<usize>, Error> {
    if columns.is_empty() {
        return Ok((0..schema.columns.len()).collect());
    }
    columns
        .iter()
        .map(|name| {
            schema
                .columns
                .iter()
                .position(|c| &c.name == name)
                .ok_or_else(|| Error::ColumnNotFound {
                    column: name.clone(),
                    table: schema.name.clone(),
                })
        })
        .collect()
}

/// `INSERT` into a view with an `INSTEAD OF INSERT` trigger: normalize the rows to the full view
/// width (a column the statement does not name is a typed NULL — views carry no defaults), or
/// carry the SELECT source with its column mapping.
pub(super) fn analyze_instead_of_insert(
    ins: ast::Insert,
    key: &str,
    catalog: &dyn Catalog,
) -> Result<LogicalPlan, Error> {
    let (schema, _body) = instead_of_view(&ins.table, key, catalog)?;
    if ins.on_conflict.is_some() {
        return Err(Error::Unsupported(
            "ON CONFLICT on a view with an INSTEAD OF trigger".to_owned(),
        ));
    }
    let written: Vec<&str> = match &ins.source {
        ast::InsertSource::DefaultValues => Vec::new(),
        _ if ins.columns.is_empty() => schema.columns.iter().map(|c| c.name.as_str()).collect(),
        _ => ins.columns.iter().map(String::as_str).collect(),
    };
    require_instead_of_privileges(
        key,
        &schema,
        ast::Privilege::Insert,
        &written,
        !ins.returning.is_empty(),
        catalog,
    )?;
    let targets = view_ordinals(&ins.columns, &schema)?;
    let returning = analyze_returning(
        &ins.returning,
        &schema,
        &schema.name,
        &vec![TargetColumn::READABLE; schema.columns.len()],
        catalog,
    )?;
    let null_for = |ty| TypedExpr {
        kind: crate::planner::TypedExprKind::Literal(ast::Value::Null),
        ty,
    };
    let mut rows: Vec<Vec<TypedExpr>> = Vec::new();
    let mut source: Option<Box<SelectPlan>> = None;
    match ins.source {
        ast::InsertSource::Values(value_rows) => {
            for value_row in value_rows {
                if value_row.len() != targets.len() {
                    return Err(Error::InvalidStatement(format!(
                        "INSERT has {} expressions but {} target columns",
                        value_row.len(),
                        targets.len()
                    )));
                }
                let mut full: Vec<TypedExpr> =
                    schema.columns.iter().map(|c| null_for(c.ty)).collect();
                for (cell, &pos) in value_row.into_iter().zip(&targets) {
                    let ty = schema.columns.get(pos).map_or(ColumnType::Text, |c| c.ty);
                    let typed = match cell {
                        // A per-cell DEFAULT on a view is a NULL (views carry no defaults).
                        None => null_for(ty),
                        Some(expr) => super::expr::coerce_assigned_literal(
                            super::analyze_expr(&expr, &[], catalog, Some(ty))?,
                            ty,
                        )?,
                    };
                    if let Some(slot) = full.get_mut(pos) {
                        *slot = typed;
                    }
                }
                rows.push(full);
            }
        },
        ast::InsertSource::Select(select) => {
            let plan = super::select::analyze_select((*select).clone(), catalog)?;
            if plan.projection.len() != targets.len() {
                return Err(Error::InvalidStatement(format!(
                    "INSERT source has {} columns but {} target columns",
                    plan.projection.len(),
                    targets.len()
                )));
            }
            source = Some(Box::new(plan));
        },
        ast::InsertSource::DefaultValues => {
            rows.push(schema.columns.iter().map(|c| null_for(c.ty)).collect());
        },
    }
    Ok(LogicalPlan::InsteadOfDml(Box::new(
        crate::planner::InsteadOfDmlPlan {
            view: schema,
            event: ast::TriggerEvent::Insert,
            rows,
            source,
            source_columns: targets,
            view_body: None,
            filter: None,
            assignments: Vec::new(),
            returning,
        },
    )))
}

/// `UPDATE` on a view with an `INSTEAD OF UPDATE` trigger: `OLD` rows come from the view body
/// narrowed by the statement's `WHERE`; `NEW` applies the `SET` over each `OLD` row.
pub(super) fn analyze_instead_of_update(
    upd: &ast::Update,
    key: &str,
    catalog: &dyn Catalog,
) -> Result<LogicalPlan, Error> {
    if upd.from.is_some() {
        return Err(Error::Unsupported(
            "UPDATE ... FROM on a view with an INSTEAD OF trigger".to_owned(),
        ));
    }
    let (schema, body) = instead_of_view(&upd.table, key, catalog)?;
    let set: Vec<&str> = upd.assignments.iter().map(|a| a.column.as_str()).collect();
    require_instead_of_privileges(
        key,
        &schema,
        ast::Privilege::Update,
        &set,
        update_reads_target(upd),
        catalog,
    )?;
    let scope = super::scope_of_aliased(&schema, upd.alias.as_deref().unwrap_or(&upd.table));
    let filter = upd
        .filter
        .as_ref()
        .map(|f| super::analyze_expr(f, &scope, catalog, Some(ColumnType::Bool)))
        .transpose()?;
    let mut assignments = Vec::with_capacity(upd.assignments.len());
    for assignment in &upd.assignments {
        let Some(pos) = schema
            .columns
            .iter()
            .position(|c| c.name == assignment.column)
        else {
            return Err(Error::ColumnNotFound {
                column: assignment.column.clone(),
                table: schema.name,
            });
        };
        let ty = schema.columns.get(pos).map_or(ColumnType::Text, |c| c.ty);
        let Some(expr) = &assignment.value else {
            return Err(Error::Unsupported(
                "DEFAULT in an UPDATE of a view with an INSTEAD OF trigger".to_owned(),
            ));
        };
        let value = super::expr::coerce_assigned_literal(
            super::analyze_expr(expr, &scope, catalog, Some(ty))?,
            ty,
        )?;
        assignments.push((pos, value));
    }
    let returning = analyze_returning(
        &upd.returning,
        &schema,
        &schema.name,
        &vec![TargetColumn::READABLE; schema.columns.len()],
        catalog,
    )?;
    Ok(LogicalPlan::InsteadOfDml(Box::new(
        crate::planner::InsteadOfDmlPlan {
            view: schema,
            event: ast::TriggerEvent::Update,
            rows: Vec::new(),
            source: None,
            source_columns: Vec::new(),
            view_body: Some(Box::new(body)),
            filter,
            assignments,
            returning,
        },
    )))
}

/// `DELETE` on a view with an `INSTEAD OF DELETE` trigger: `OLD` rows come from the view body
/// narrowed by the statement's `WHERE`.
pub(super) fn analyze_instead_of_delete(
    del: &ast::Delete,
    key: &str,
    catalog: &dyn Catalog,
) -> Result<LogicalPlan, Error> {
    if del.using.is_some() {
        return Err(Error::Unsupported(
            "DELETE ... USING on a view with an INSTEAD OF trigger".to_owned(),
        ));
    }
    let (schema, body) = instead_of_view(&del.table, key, catalog)?;
    require_instead_of_privileges(
        key,
        &schema,
        ast::Privilege::Delete,
        &[],
        delete_reads_target(del),
        catalog,
    )?;
    let scope = super::scope_of_aliased(&schema, &del.table);
    let filter = del
        .filter
        .as_ref()
        .map(|f| super::analyze_expr(f, &scope, catalog, Some(ColumnType::Bool)))
        .transpose()?;
    let returning = analyze_returning(
        &del.returning,
        &schema,
        &schema.name,
        &vec![TargetColumn::READABLE; schema.columns.len()],
        catalog,
    )?;
    Ok(LogicalPlan::InsteadOfDml(Box::new(
        crate::planner::InsteadOfDmlPlan {
            view: schema,
            event: ast::TriggerEvent::Delete,
            rows: Vec::new(),
            source: None,
            source_columns: Vec::new(),
            view_body: Some(Box::new(body)),
            filter,
            assignments: Vec::new(),
            returning,
        },
    )))
}

// === Updatable views =====================================================
//
// An INSERT/UPDATE/DELETE whose target is an *auto-updatable* view rewrites onto the view's base
// table. A view is auto-updatable when its body is a single-table projection of plain (optionally
// aliased) columns, optionally row-filtered, with none of the machinery — DISTINCT, GROUP BY,
// HAVING, LIMIT/OFFSET, WITH, joins, set operations, derived tables — that makes a view read-only in
// the reference engine.

/// An auto-updatable view resolved to its base table.
pub(super) struct UpdatableView {
    /// The base table's schema: the one the view body names it in, or the one its unqualified name
    /// was bound to when the view was made.
    base_schema: Option<String>,
    /// The base table's name.
    base_table: String,
    /// The base table's name in the view's definition: its alias there, else its name.
    base_qualifier: String,
    /// Whether the view reads `FROM ONLY` its base: an UPDATE or DELETE through it then leaves the
    /// rows of the tables that inherit from the base, or of its partitions, alone.
    base_only: bool,
    /// The view's own row filter (its `WHERE`, written in terms of base columns), combined under
    /// `AND` into an UPDATE/DELETE so the statement only affects the rows the view exposes.
    filter: Option<ast::Expr>,
    /// `(view output column, base column)` pairs, in projection order.
    col_map: Vec<(String, String)>,
    /// Whether the view was created `WITH CHECK OPTION` — a row written through it must still satisfy
    /// [`filter`](Self::filter), enforced by a `view_check` predicate on the rewritten INSERT/UPDATE.
    check_option: bool,
    /// The view's catalog key.
    key: String,
    /// What the names of the view's definition were bound to when it was made; `None` for a view
    /// an earlier release made without a record.
    bindings: Option<NameBindings>,
}

/// Whose rights a write through an auto-updatable view is checked with. The statement's own text
/// (its values, `WHERE`, `RETURNING` and subqueries) is the session's and is checked as the session;
/// the session needs the privilege it uses on the view itself. The view stands for its base table,
/// whose privileges and row-level security are the view owner's for a view that runs with its
/// owner's rights, and the session's otherwise; the view's own filter and check option are the
/// view's text and are read as the same role.
pub(super) struct ViewRights {
    /// The owner of a view that runs with its owner's rights; `None` for one that runs with its
    /// reader's.
    owner: Option<String>,
    /// For each base column the view shows, whether the session may `SELECT` the view column
    /// showing it. Looked up only for a statement that reads its target.
    reads: HashMap<String, bool>,
}

impl ViewRights {
    /// The rights of a write through `view` by the session, which reads its target when
    /// `reads_target`.
    fn of(view: &UpdatableView, reads_target: bool, catalog: &dyn Catalog) -> Result<Self, Error> {
        let reads = if reads_target {
            let names: Vec<&str> = view.col_map.iter().map(|(out, _)| out.as_str()).collect();
            let grants =
                super::dcl::view_read_grants(catalog, &super::dcl::view_object(&view.key), &names)?;
            view.col_map
                .iter()
                .zip(grants)
                .map(|((_, base), granted)| (base.clone(), granted))
                .collect()
        } else {
            HashMap::new()
        };
        Ok(Self {
            owner: catalog.view_definer(&view.key)?,
            reads,
        })
    }

    /// Run `work`, a question about the base table, as the role the base is written as.
    fn on_base<R>(&self, work: impl FnOnce() -> R) -> R {
        match &self.owner {
            Some(owner) => super::answering_to(Some(owner.clone()), work),
            None => work(),
        }
    }

    /// Narrow what the statement may read of the target (`cols`, parallel to `table.columns`) to the
    /// columns the session may read through the view.
    fn limit(&self, table: &TableSchema, cols: &mut [TargetColumn]) {
        for (column, target) in table.columns.iter().zip(cols) {
            target.readable &= self.reads.get(&column.name).copied().unwrap_or(false);
        }
    }
}

/// Run `work`, the analysis of a view's own text for a write through it (its base table, its filter
/// and check option), as a read of the view analyzes it ([`super::resolve_view`]): with the catalog
/// it hands `work`, a name means what `bindings`, the view's record, bound it to when the view was
/// made, whatever the writer's `search_path`; and protected (see [`super::protected_context`]), so
/// a function the text calls decides for the writer as it decides for a reader of the view, and the
/// writer's temporary tables do not steer it. A view made without a record (by an earlier release)
/// resolves its names through the writer's path, as a read of it does.
fn view_text<R>(
    bindings: Option<&NameBindings>,
    catalog: &dyn Catalog,
    work: impl FnOnce(&dyn Catalog) -> R,
) -> R {
    // The text's names are the view's own, not those of a definition that writes through it.
    let _not_the_writers = super::pause_bindings();
    super::reading_stored_text(true, || {
        work(&super::view_path::Bound::new(
            catalog.catalog_for_stored_sql(),
            bindings.cloned().unwrap_or_default(),
        ))
    })
}

/// Run `work` as the role `rights` check the base table of a write through a view with, or as the
/// session for a write on a table.
fn on_base<R>(rights: Option<&ViewRights>, work: impl FnOnce() -> R) -> R {
    match rights {
        Some(rights) => rights.on_base(work),
        None => work(),
    }
}

/// If `name` (optionally schema-qualified) names a non-materialized view, decide whether it is
/// auto-updatable and, if so, return its base table + column mapping + filter. `Ok(None)` when `name`
/// is not a view at all (the caller then reports the ordinary "table not found"). `Err` when it *is* a
/// view but its shape is not auto-updatable.
pub(super) fn resolve_updatable_view(
    schema: Option<&str>,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<Option<UpdatableView>, Error> {
    let Some(key) = super::view_lookup_key(schema, name, catalog)? else {
        return Ok(None); // not a view
    };
    let Some(sql) = catalog.lookup_view(&key)? else {
        return Ok(None);
    };
    let non_updatable = |why: &str| {
        Error::Unsupported(format!(
            "view `{name}` is not auto-updatable ({why}); modify its base table instead"
        ))
    };
    let Ok(ast::Statement::Select(select)) = crate::parse(&sql) else {
        return Err(non_updatable("its definition is not a plain SELECT"));
    };
    if select.distinct.is_some() {
        return Err(non_updatable("it uses DISTINCT"));
    }
    if !matches!(&select.group_by, ast::GroupBy::Expressions(keys) if keys.is_empty()) {
        return Err(non_updatable("it uses GROUP BY"));
    }
    if select.having.is_some() {
        return Err(non_updatable("it has a HAVING clause"));
    }
    if select.limit.is_some() || select.offset.is_some() {
        return Err(non_updatable("it uses LIMIT/OFFSET"));
    }
    if !select.with.is_empty() {
        return Err(non_updatable("it has a WITH clause"));
    }
    let Some(from) = &select.from else {
        return Err(non_updatable("it selects from no table"));
    };
    if !from.joins.is_empty() {
        return Err(non_updatable("it joins more than one table"));
    }
    let base = &from.base;
    if base.subquery.is_some() || base.values.is_some() || base.set_op.is_some() {
        return Err(non_updatable(
            "its FROM item is a derived table, not a base table",
        ));
    }
    // The base must be a real table — a view over another view is not auto-updatable in this version.
    let (Some(base_table), bindings) = view_base(&key, &sql, base, catalog)? else {
        return Err(non_updatable("its base is not a plain table"));
    };
    // Every projection item must be a plain (optionally aliased) column reference; a wildcard expands
    // to the base table's columns in order. Anything computed makes the view read-only.
    let mut base_cols: Vec<String> = Vec::new();
    let mut inferred_names: Vec<String> = Vec::new();
    for item in &select.projection {
        match item {
            ast::SelectItem::Expr {
                expr: ast::Expr::Column(column),
                alias,
            } => {
                inferred_names.push(alias.clone().unwrap_or_else(|| column.clone()));
                base_cols.push(column.clone());
            },
            ast::SelectItem::Expr {
                expr: ast::Expr::QualifiedColumn { column, .. },
                alias,
            } => {
                inferred_names.push(alias.clone().unwrap_or_else(|| column.clone()));
                base_cols.push(column.clone());
            },
            ast::SelectItem::Wildcard | ast::SelectItem::QualifiedWildcard(_) => {
                for col in &base_table.columns {
                    inferred_names.push(col.name.clone());
                    base_cols.push(col.name.clone());
                }
            },
            ast::SelectItem::Expr { .. } => {
                return Err(non_updatable(
                    "a projected column is an expression, not a plain column",
                ));
            },
        }
    }
    // An explicit `CREATE VIEW v (a, b) AS ...` column list overrides the inferred output names.
    let declared = catalog.lookup_view_columns(&key)?;
    let out_names = if declared.is_empty() {
        inferred_names
    } else if declared.len() == base_cols.len() {
        declared
    } else {
        return Err(Error::Internal(format!(
            "view `{name}` declares {} output column(s) but its body projects {}",
            declared.len(),
            base_cols.len()
        )));
    };
    Ok(Some(UpdatableView {
        base_schema: Some(base_table.schema),
        base_table: base.name.clone(),
        base_qualifier: base.alias.clone().unwrap_or_else(|| base.name.clone()),
        base_only: base.only,
        filter: select.filter.clone(),
        col_map: out_names.into_iter().zip(base_cols).collect(),
        check_option: catalog.lookup_view_check_option(&key)?,
        key,
        bindings,
    }))
}

/// The table `base`, the `FROM` item of the view `key` whose definition is `sql`, names: the one a
/// read of the view reads, looked up with the bindings the view keeps (see [`view_text`]), not one
/// the writer's path finds. With it, those bindings. A write through the view names the table with
/// its schema from then on.
///
/// # Errors
/// Propagates catalog errors.
fn view_base(
    key: &str,
    sql: &str,
    base: &ast::TableRef,
    catalog: &dyn Catalog,
) -> Result<(Option<TableSchema>, Option<NameBindings>), Error> {
    let bindings = catalog.lookup_view_bindings(key, sql)?;
    let table = view_text(bindings.as_ref(), catalog, |text| {
        super::lookup_table_ref(base.schema.as_deref(), &base.name, text)
    })?;
    Ok((table, bindings))
}

/// INSERT through an auto-updatable view: map the (view) target columns to base columns and re-run
/// the INSERT against the base table. Column renames and column subsets are fine here — an omitted
/// base column simply takes its default, exactly as a partial-column INSERT into the base would.
fn insert_through_view(
    mut ins: ast::Insert,
    view: UpdatableView,
    catalog: &dyn Catalog,
) -> Result<InsertPlan, Error> {
    if ins.on_conflict.is_some() {
        return Err(Error::Unsupported(
            "ON CONFLICT through a view is not supported yet".to_owned(),
        ));
    }
    if !ins.returning.is_empty() {
        // RETURNING names the view's columns; it can be projected only when the view exposes every
        // base column under its own name, so the retargeted base INSERT resolves those same names.
        // A renaming or subsetting view is refused, as its RETURNING could not be resolved.
        require_full_identity_view(&view, &ins.table, catalog)?;
    }
    let base_columns = if ins.columns.is_empty() {
        // No column list: the target is every view column, in view order.
        view.col_map.iter().map(|(_, base)| base.clone()).collect()
    } else {
        let mut mapped = Vec::with_capacity(ins.columns.len());
        for column in &ins.columns {
            match view.col_map.iter().find(|(view_col, _)| view_col == column) {
                Some((_, base)) => mapped.push(base.clone()),
                None => {
                    return Err(Error::ColumnNotFound {
                        table: ins.table.clone(),
                        column: column.clone(),
                    });
                },
            }
        }
        mapped
    };
    // The session needs INSERT on the view's columns it names (on the view, for `DEFAULT VALUES`
    // or no column list, which name every column), and SELECT on the view to read rows back.
    let view_columns: Vec<&str> = if ins.columns.is_empty() {
        view.col_map.iter().map(|(out, _)| out.as_str()).collect()
    } else {
        ins.columns.iter().map(String::as_str).collect()
    };
    let view_columns = if matches!(ins.source, ast::InsertSource::DefaultValues) {
        Vec::new()
    } else {
        view_columns
    };
    super::dcl::require_relation_column_privilege(
        catalog,
        &super::dcl::view_object(&view.key),
        &view_columns,
        ast::Privilege::Insert,
    )?;
    let rights = ViewRights::of(&view, !ins.returning.is_empty(), catalog)?;
    let check_option = view.check_option;
    let view_filter = view.filter.clone();
    let view_bindings = view.bindings.clone();
    let view_name = ins.table.clone();
    ins.schema = view.base_schema;
    ins.table = view.base_table;
    ins.columns = base_columns;
    let mut plan = analyze_insert_named(ins, Some(&view_name), Some(&rights), catalog)?;
    // WITH CHECK OPTION: every row inserted through the view must satisfy the view's `WHERE` (in base
    // columns), enforced against the fully-defaulted row at execution.
    if check_option {
        let scope = super::single_table_scope(&plan.table);
        plan.view_check = rights
            .on_base(|| {
                view_text(view_bindings.as_ref(), catalog, |text| {
                    super::analyze_predicate(view_filter, &scope, text)
                })
            })?
            .map(|predicate| crate::planner::ViewCheck {
                predicate,
                view: view_name,
            });
    }
    Ok(plan)
}

/// A view usable as an UPDATE/DELETE target must expose *every* base column under its own name (no
/// rename, no subset). Then the statement's own column references — which this version does not
/// rewrite — resolve unchanged against the base table, and a reference to a column the view omits is
/// rejected exactly as the reference engine rejects it.
fn require_full_identity_view(
    view: &UpdatableView,
    view_name: &str,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    if view.col_map.iter().any(|(out, base)| out != base) {
        return Err(Error::Unsupported(format!(
            "a write through view `{view_name}` that renames a column is not supported yet"
        )));
    }
    let base = super::lookup_table_ref(view.base_schema.as_deref(), &view.base_table, catalog)?
        .ok_or_else(|| Error::TableNotFound {
            name: view.base_table.clone(),
        })?;
    let exposed: HashSet<&str> = view.col_map.iter().map(|(_, base)| base.as_str()).collect();
    if base
        .columns
        .iter()
        .any(|col| !exposed.contains(col.name.as_str()))
    {
        return Err(Error::Unsupported(format!(
            "a write through view `{view_name}` that exposes only some base columns is not \
             supported yet"
        )));
    }
    Ok(())
}

/// UPDATE through an auto-updatable view: retarget the base table, keep the statement on the name
/// it gave the view, and narrow it to the rows the view exposes.
fn update_through_view(
    mut upd: ast::Update,
    view: UpdatableView,
    view_name: &str,
    catalog: &dyn Catalog,
) -> Result<UpdatePlan, Error> {
    // RETURNING flows through unchanged: the identity check below guarantees the view exposes every
    // base column under its own name, so RETURNING (which names view columns) resolves against the
    // retargeted base table.
    require_full_identity_view(&view, view_name, catalog)?;
    let check_option = view.check_option;
    // `SET v = DEFAULT` assigns the view column's default, and a view column has none: the value
    // is NULL, as for a column an INSERT through the view leaves out, not the base column's default.
    for assignment in &mut upd.assignments {
        if assignment.value.is_none() {
            assignment.value = Some(ast::Expr::Literal(ast::Value::Null));
        }
    }
    // The session needs UPDATE on the view's columns it sets, and SELECT on those it reads.
    let set_columns: Vec<&str> = upd.assignments.iter().map(|a| a.column.as_str()).collect();
    super::dcl::require_relation_column_privilege(
        catalog,
        &super::dcl::view_object(&view.key),
        &set_columns,
        ast::Privilege::Update,
    )?;
    let rights = ViewRights::of(&view, update_reads_target(&upd), catalog)?;
    let write = ViewWrite {
        qualifier: view.base_qualifier,
        filter: view.filter,
        bindings: view.bindings,
        rights,
    };
    upd.alias.get_or_insert_with(|| view_name.to_owned());
    upd.schema = view.base_schema;
    upd.table = view.base_table;
    // The view decides which tables it covers: an `ONLY` written on the view itself does not.
    upd.only = view.base_only;
    let mut plan = update_with_descendants(upd, Some(&write), catalog)?;
    // WITH CHECK OPTION: each post-update row must still be visible through the view (satisfy its
    // `WHERE`), enforced against the post-update row at execution, wherever the row lives.
    if check_option {
        attach_view_check(&mut plan, &write, view_name, catalog)?;
    }
    Ok(plan)
}

/// Give `plan` and the sub-plans of the tables below it the check of a view `WITH CHECK OPTION`.
fn attach_view_check(
    plan: &mut UpdatePlan,
    write: &ViewWrite,
    view_name: &str,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    let scope = super::scope_of_aliased(&plan.table, &write.qualifier);
    plan.view_check = write
        .rights
        .on_base(|| {
            view_text(write.bindings.as_ref(), catalog, |text| {
                analyze_predicate(write.filter.clone(), &scope, text)
            })
        })?
        .map(|predicate| crate::planner::ViewCheck {
            predicate,
            view: view_name.to_owned(),
        });
    for sub_plan in &mut plan.propagate {
        attach_view_check(sub_plan, write, view_name, catalog)?;
    }
    Ok(())
}

/// DELETE through an auto-updatable view: retarget the base table, keep the statement on the name
/// it gave the view, and narrow it to the rows the view exposes.
fn delete_through_view(
    mut del: ast::Delete,
    view: UpdatableView,
    view_name: &str,
    catalog: &dyn Catalog,
) -> Result<DeletePlan, Error> {
    // RETURNING flows through: the identity check guarantees every base column is exposed under its
    // own name, so RETURNING resolves against the retargeted base table.
    require_full_identity_view(&view, view_name, catalog)?;
    // The session needs DELETE on the view, and SELECT on the columns it reads.
    if !catalog.is_superuser() {
        super::dcl::require_privilege(
            catalog,
            ast::ObjectKind::Table,
            &super::dcl::view_object(&view.key),
            ast::Privilege::Delete,
        )?;
    }
    let rights = ViewRights::of(&view, delete_reads_target(&del), catalog)?;
    let write = ViewWrite {
        qualifier: view.base_qualifier,
        filter: view.filter,
        bindings: view.bindings,
        rights,
    };
    del.alias.get_or_insert_with(|| view_name.to_owned());
    del.schema = view.base_schema;
    del.table = view.base_table;
    // The view decides which tables it covers: an `ONLY` written on the view itself does not.
    del.only = view.base_only;
    delete_with_descendants(del, Some(&write), catalog)
}
