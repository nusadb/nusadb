//! DDL analyzers: CREATE TABLE, DROP TABLE, ALTER TABLE, ANALYZE.
//!
//! Split verbatim out of `analyzer/mod.rs` (ADR 007). Siblings resolve via `use super::*`.
#![allow(clippy::wildcard_imports)]

use super::*;

// === DDL ==================================================================

#[allow(
    clippy::too_many_lines,
    reason = "flat CREATE TABLE analysis: LIKE/INHERITS merge, partitioning, schema, constraints"
)]
pub(super) fn analyze_create_table(
    mut ct: ast::CreateTable,
    catalog: &dyn Catalog,
) -> Result<CreateTablePlan, Error> {
    // A non-superuser must not squat a system-catalog name (e.g. pre-create `nusadb_policies`
    // before the engine does, forging what later reads as the policy catalog).
    enforce_system_catalog(&ct.name, catalog)?;
    for constraint in &ct.constraints {
        super::enforce_system_constraint_index(constraint, catalog)?;
    }
    for column in &mut ct.columns {
        resolve_column_type(column, catalog)?;
    }
    // `ON COMMIT {DELETE ROWS | DROP}` only means anything for a temporary table (its rows/lifetime
    // are tied to the transaction). On an ordinary table it is meaningless, so reject it loudly rather
    // than create a persistent table that silently ignores the clause.
    if !ct.temporary
        && matches!(
            ct.on_commit,
            ast::OnCommit::DeleteRows | ast::OnCommit::Drop
        )
    {
        return Err(Error::InvalidTableDefinition(
            "ON COMMIT can only be used on temporary tables".to_owned(),
        ));
    }
    // `CREATE TABLE ... (LIKE src)`: copy `src`'s columns (type + `NOT NULL`) ahead of any columns
    // written after the LIKE clause, as the reference engine does. Only name/type/nullable are copied
    // (the basic LIKE form); the executor additionally copies `src`'s synthetic width/length checks,
    // since the declared width is not recoverable from the runtime `ColumnType`.
    if let Some(source) = &ct.like_source {
        let src = catalog
            .lookup_table(source)?
            .ok_or_else(|| Error::TableNotFound {
                name: source.clone(),
            })?;
        // Copying a table's definition reads all of it, so a grant on some columns does not reach.
        super::dcl::require_table_privilege(catalog, &src, ast::Privilege::Select)?;
        let mut merged: Vec<ast::ColumnDef> = src
            .columns
            .iter()
            .map(|c| ast::ColumnDef {
                name: c.name.clone(),
                ty: c.ty,
                udt_name: None,
                nullable: c.nullable,
                primary_key: false,
                unique: false,
                default: None,
                default_sql: None,
                generated: None,
                serial: false,
                identity_always: false,
                identity_by_default: false,
            })
            .collect();
        merged.append(&mut ct.columns);
        ct.columns = merged;
    }
    {
        let mut seen = HashSet::new();
        for column in &ct.columns {
            if !seen.insert(column.name.as_str()) {
                return Err(Error::DuplicateColumn {
                    name: column.name.clone(),
                });
            }
        }
    }
    // `INHERITS (parent, ...)`: prepend the parents' columns (in order, deduped across parents),
    // then merge the child's own columns by name. A query on a parent later expands to this table's
    // rows (see the inheritance catalog + the analyzer's scan expansion).
    let inherited_parents = merge_inherited_columns(&mut ct, catalog)?;
    // `PARTITION OF parent`: a range partition takes the parent's columns and a `[from, to)` bound.
    // `PARTITION BY RANGE (col)`: a partitioned parent, keyed on an existing column.
    // Both may be present: `PARTITION OF top ... PARTITION BY RANGE (col)` declares a sub-partitioned
    // mid-level parent (it is a partition of `top` and itself partitions on `col`).
    let partition_of = resolve_partition_of(&mut ct, catalog)?;
    let partition_by = resolve_partition_by(&ct, catalog)?;
    // An unqualified CREATE targets the session's current schema; an explicit qualifier wins. A
    // temporary table instead targets the session's non-durable temp schema — which does NOT change
    // `current_schema`, so a plain CREATE alongside it still lands in the search-path schema.
    let target_schema = if ct.temporary {
        if ct.schema.is_some() {
            // A temp table lives in the session's own temp schema; naming another schema is a
            // contradiction, not a silent override.
            return Err(Error::Unsupported(
                "CREATE TEMPORARY TABLE with an explicit schema qualifier".to_owned(),
            ));
        }
        catalog.temp_schema().ok_or_else(|| {
            Error::Unsupported(
                "temporary tables require a session (no temp schema available)".to_owned(),
            )
        })?
    } else {
        let schema = ct
            .schema
            .clone()
            .unwrap_or_else(|| catalog.current_schema());
        // The session's own temp schema needs no grant, named or not: a table made there is one
        // of its temporary tables. Every other schema does.
        if catalog.temp_schema().as_ref() != Some(&schema) {
            super::dcl::require_schema_create(catalog, &schema)?;
        }
        schema
    };
    if !ct.if_not_exists
        && catalog
            .lookup_table_in(&target_schema, &ct.name)
            .map_err(crate::executor::temp_schemas::as_create_refusal)?
            .is_some()
    {
        return Err(Error::TableExists {
            name: super::qualified_display(&target_schema, &ct.name),
        });
    }
    // The base for auto-generated constraint / index / sequence names. A primary key or unique
    // constraint is named after the bare table name (`users_pkey` in schema `app`): its name is an
    // index name, which is kept per schema. The other generated names stay schema-qualified for a
    // non-public schema (`app.users`), as a foreign key's name is one name in the whole database.
    // A `public` table keeps the bare name throughout. Names a user supplies (e.g. `CONSTRAINT pk
    // PRIMARY KEY`) are honoured as-is.
    let name_base = super::qualified_display(&target_schema, &ct.name);
    let unique_constraints = resolve_unique_constraints(&ct, &ct.name)?;
    let foreign_keys = resolve_foreign_keys(&ct, &name_base)?;
    let mut check_constraints = resolve_check_constraints(&ct, &name_base, catalog)?;
    let exclusions = resolve_exclusion_constraints(&ct, &name_base, catalog)?;
    if !exclusions.is_empty() && partition_by.is_some() {
        return Err(Error::Unsupported(
            "an EXCLUDE constraint on a partitioned table is not supported (declare it on each \
             partition)"
                .to_owned(),
        ));
    }
    // An exclusion constraint is persisted like a CHECK, its stored form telling it apart.
    check_constraints.extend(exclusions);
    let defaults = resolve_column_defaults(&ct, &name_base, catalog)?;
    // A CHECK / FOREIGN KEY on a partitioned parent is declared on the parent and copied onto each
    // partition as it joins (the executor), where the rows live.
    // A PRIMARY KEY / UNIQUE on the parent that includes every partition-key column is enforced
    // by each partition's copy alone (equal keys route to the same partition); one that leaves a
    // partitioning column out is enforced across the partitions (the executor's
    // `global_unique`, which also refuses the key types it cannot check soundly).
    Ok(CreateTablePlan {
        schema: target_schema,
        table: ct.name,
        columns: ct.columns,
        unique_constraints,
        foreign_keys,
        check_constraints,
        defaults,
        if_not_exists: ct.if_not_exists,
        temporary: ct.temporary,
        like_source: ct.like_source,
        like_options: ct.like_options,
        on_commit: ct.on_commit,
        inherits: inherited_parents,
        partition_by,
        partition_of,
    })
}

/// Validate a `PARTITION BY {RANGE|LIST|HASH} (part, ...)` key: a column part must be one of the
/// table's declared columns; an expression part must type-check against them and be stable —
/// a volatile key would route the same row differently on every evaluation. Returns the strategy
/// + key parts (or `None` for a non-partitioned table).
fn resolve_partition_by(
    ct: &ast::CreateTable,
    catalog: &dyn Catalog,
) -> Result<Option<ast::PartitionBy>, Error> {
    let Some(pb) = &ct.partition_by else {
        return Ok(None);
    };
    // A list-partitioned table has a single key column (the reference engine's rule).
    if pb.strategy == ast::PartitionStrategy::List && pb.keys.len() != 1 {
        return Err(Error::Unsupported(
            "LIST partitioning supports a single key column".to_owned(),
        ));
    }
    let scope = create_table_scope(ct);
    for key in &pb.keys {
        match key {
            ast::PartitionKey::Column(column) => {
                if !ct.columns.iter().any(|c| &c.name == column) {
                    return Err(Error::ColumnNotFound {
                        table: ct.name.clone(),
                        column: column.clone(),
                    });
                }
            },
            ast::PartitionKey::Expression { expr, .. } => {
                let typed = analyze_expr(expr, &scope, catalog, None)?;
                if !super::expr_is_ivm_stable(&typed) {
                    return Err(Error::Coded {
                        message: "functions in partition key expression must be marked IMMUTABLE"
                            .to_owned(),
                        sqlstate: "42P17", // invalid_object_definition
                    });
                }
            },
        }
    }
    Ok(Some(pb.clone()))
}

/// Resolve a `PARTITION OF parent FOR VALUES ...`: the parent must exist and be the session's own (a
/// partition takes the rows routed to its range, and the parent's readers read it), the partition
/// declares no columns of its own (it takes the parent's), and range/list bound values must be
/// constant literals.
/// Sets `ct.columns` to the parent's columns and returns the resolved bound (its kind is checked
/// against the parent's strategy by the executor, which reads the recorded strategy).
fn resolve_partition_of(
    ct: &mut ast::CreateTable,
    catalog: &dyn Catalog,
) -> Result<Option<crate::planner::PartitionOfPlan>, Error> {
    let Some(po) = ct.partition_of.clone() else {
        return Ok(None);
    };
    if !ct.columns.is_empty() {
        return Err(Error::Unsupported(
            "a partition takes its parent's columns and cannot declare its own".to_owned(),
        ));
    }
    // An explicit qualifier (`PARTITION OF app.m`) wins; a bare name walks the search path.
    let parent =
        super::lookup_table_ref(po.schema.as_deref(), &po.parent, catalog)?.ok_or_else(|| {
            Error::TableNotFound {
                name: super::qualified_display_opt(po.schema.as_deref(), &po.parent),
            }
        })?;
    super::dcl::require_table_ownership(catalog, &parent, "create a partition of")?;
    ct.columns = parent
        .columns
        .iter()
        .map(|c| ast::ColumnDef {
            name: c.name.clone(),
            ty: c.ty,
            udt_name: None,
            nullable: c.nullable,
            primary_key: false,
            unique: false,
            default: None,
            default_sql: None,
            generated: None,
            serial: false,
            identity_always: false,
            identity_by_default: false,
        })
        .collect();
    let bound = convert_partition_bound(&po.bound)?;
    Ok(Some(crate::planner::PartitionOfPlan {
        parent: parent.name,
        parent_schema: parent.schema,
        bound,
    }))
}

/// Convert a partition bound's AST (whose operands are expressions) into a plan bound (constants),
/// evaluating each range/list operand to a literal. Shared by `PARTITION OF` and `ATTACH PARTITION`.
fn convert_partition_bound(
    bound: &ast::PartitionBound,
) -> Result<crate::planner::PartitionBoundPlan, Error> {
    use crate::planner::PartitionBoundPlan;
    let edge = |b: &ast::RangeBoundValue| -> Result<crate::planner::RangeEdgePlan, Error> {
        Ok(match b {
            ast::RangeBoundValue::Expr(expr) => {
                crate::planner::RangeEdgePlan::Value(const_bound_value(expr)?)
            },
            ast::RangeBoundValue::MinValue => crate::planner::RangeEdgePlan::MinValue,
            ast::RangeBoundValue::MaxValue => crate::planner::RangeEdgePlan::MaxValue,
        })
    };
    Ok(match bound {
        ast::PartitionBound::Range { from, to } => PartitionBoundPlan::Range {
            from: from.iter().map(edge).collect::<Result<_, _>>()?,
            to: to.iter().map(edge).collect::<Result<_, _>>()?,
        },
        ast::PartitionBound::List(values) => PartitionBoundPlan::List(
            values
                .iter()
                .map(const_bound_value)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        ast::PartitionBound::Hash { modulus, remainder } => PartitionBoundPlan::Hash {
            modulus: *modulus,
            remainder: *remainder,
        },
        ast::PartitionBound::Default => PartitionBoundPlan::Default,
    })
}

/// Extract the literal value of a partition bound expression. Only a literal (optionally negated for
/// a number) is supported; a non-constant bound is refused rather than silently mishandled.
fn const_bound_value(expr: &ast::Expr) -> Result<ast::Value, Error> {
    crate::stack::grow_if_short(move || const_bound_value_step(expr))
}

/// [`const_bound_value`], with the stack to go on with.
fn const_bound_value_step(expr: &ast::Expr) -> Result<ast::Value, Error> {
    match expr {
        ast::Expr::Literal(v) => Ok(v.clone()),
        ast::Expr::Unary {
            op: ast::UnaryOp::Negate,
            expr,
        } => match const_bound_value(expr)? {
            ast::Value::Int(n) => Ok(ast::Value::Int(-n)),
            ast::Value::Float(f) => Ok(ast::Value::Float(-f)),
            ast::Value::Numeric(d) => Ok(ast::Value::Numeric(d.neg())),
            _ => Err(Error::Unsupported(
                "a partition bound must be a constant literal".to_owned(),
            )),
        },
        _ => Err(Error::Unsupported(
            "a partition bound must be a constant literal (an expression bound is not supported)"
                .to_owned(),
        )),
    }
}

/// Apply `INHERITS (parent, ...)`: prepend the parents' columns (in written order, deduped across
/// parents by name) ahead of the child's own, then merge the child's own columns by name — a
/// redeclared inherited column merges (its type must match) and the child's own definition wins,
/// while a new column is appended. Each parent must be the session's own: a child adds its rows to
/// what the parent's readers read. Returns the resolved parent table names (empty for a
/// non-inheriting table) for the executor to record as inheritance edges. `NOT NULL` is the OR of the
/// merged columns (a column is nullable only if every merged copy is).
fn merge_inherited_columns(
    ct: &mut ast::CreateTable,
    catalog: &dyn Catalog,
) -> Result<Vec<String>, Error> {
    if ct.inherits.is_empty() {
        return Ok(Vec::new());
    }
    let inherited_col = |c: &ColumnDef| ast::ColumnDef {
        name: c.name.clone(),
        ty: c.ty,
        udt_name: None,
        nullable: c.nullable,
        primary_key: false,
        unique: false,
        default: None,
        default_sql: None,
        generated: None,
        serial: false,
        identity_always: false,
        identity_by_default: false,
    };
    // Column counts are small, so a linear find-by-name (rather than a side index) keeps this simple
    // and avoids any fallible indexing.
    let mut merged: Vec<ast::ColumnDef> = Vec::new();
    let mut parents = Vec::with_capacity(ct.inherits.len());
    for parent_name in &ct.inherits {
        let parent = catalog
            .lookup_table(parent_name)?
            .ok_or_else(|| Error::TableNotFound {
                name: parent_name.clone(),
            })?;
        super::dcl::require_table_ownership(catalog, &parent, "inherit from")?;
        for col in &parent.columns {
            if let Some(slot) = merged.iter_mut().find(|c| c.name == col.name) {
                if slot.ty != col.ty {
                    return Err(Error::InvalidTableDefinition(format!(
                        "inherited column \"{}\" has a type conflict between parents",
                        col.name
                    )));
                }
                slot.nullable = slot.nullable && col.nullable;
            } else {
                merged.push(inherited_col(col));
            }
        }
        // The recorded edge key is schema-qualified (bare for `public`) so same-named parents in
        // different schemas keep separate descendant sets.
        parents.push(super::qualified_display(&parent.schema, &parent.name));
    }
    for col in std::mem::take(&mut ct.columns) {
        if let Some(slot) = merged.iter_mut().find(|c| c.name == col.name) {
            if slot.ty != col.ty {
                return Err(Error::InvalidTableDefinition(format!(
                    "column \"{}\" conflicts with the type of the inherited column",
                    col.name
                )));
            }
            // The child's own definition (its NOT NULL / DEFAULT / constraints) wins; the type is
            // already checked to match the inherited one.
            *slot = col;
        } else {
            merged.push(col);
        }
    }
    ct.columns = merged;
    Ok(parents)
}

/// Build the column scope for a not-yet-created table (its declared columns, qualified by the table
/// name) so a `CHECK` predicate can be type-checked at `CREATE TABLE` time.
fn create_table_scope(ct: &ast::CreateTable) -> Vec<ScopedColumn> {
    ct.columns
        .iter()
        .map(|c| ScopedColumn {
            table: None,
            qualifier: ct.name.clone(),
            def: ColumnDef {
                name: c.name.clone(),
                ty: c.ty,
                nullable: c.nullable,
            },
            qualified_only: false,
            // A `CHECK` predicate is type-checked at CREATE TABLE, before any composite catalog row
            // for this column exists, so field access is not resolved here.
            composite_type: None,
            enum_type: None,
            // Not a user `SELECT` read of a base table, so column-scoped SELECT never gates it.
            select_granted: true,
            whole_row_rank: super::IN_SCOPE_ORDER,
            view: None,
        })
        .collect()
}

/// Resolve the `CHECK` constraints of a `CREATE TABLE`, from column-level (lifted by the
/// parser) and table-level declarations. Each predicate is type-checked (boolean, columns exist)
/// against the new table's columns and must be subquery-free (a CHECK references only its own row);
/// the predicate's SQL text is carried for the executor to persist and re-enforce per row.
fn resolve_check_constraints(
    ct: &ast::CreateTable,
    name_base: &str,
    catalog: &dyn Catalog,
) -> Result<Vec<CheckSpec>, Error> {
    let scope = create_table_scope(ct);
    let mut specs = Vec::new();
    let mut seq = 0;
    for constraint in &ct.constraints {
        let ast::TableConstraint::Check {
            name,
            expr,
            predicate_sql,
        } = constraint
        else {
            continue;
        };
        validate_check_predicate(expr, &scope, catalog)?;
        // Only auto-named (unnamed) checks consume a sequence number, so a named check — including a
        // synthetic type-bound one — does not shift the `t_checkN` numbering of the user's checks.
        let name = name.clone().unwrap_or_else(|| {
            seq += 1;
            format!("{name_base}_check{seq}")
        });
        specs.push(CheckSpec {
            name,
            predicate_sql: predicate_sql.clone(),
            deferral: ast::Deferral::IMMEDIATE,
        });
    }
    Ok(specs)
}

/// Resolve the `EXCLUDE` constraints of a `CREATE TABLE` (see [`validate_exclusion`]). Each one is
/// carried as a [`CheckSpec`] whose text is the constraint's tagged stored form: the constraint
/// catalog holds both kinds, and only the tag (which no SQL text can carry) tells them apart.
fn resolve_exclusion_constraints(
    ct: &ast::CreateTable,
    name_base: &str,
    catalog: &dyn Catalog,
) -> Result<Vec<CheckSpec>, Error> {
    let scope = create_table_scope(ct);
    let mut specs = Vec::new();
    let mut seq = 0;
    for constraint in &ct.constraints {
        let ast::TableConstraint::Exclusion {
            name,
            decl,
            deferral,
        } = constraint
        else {
            continue;
        };
        validate_exclusion(decl, &scope, catalog)?;
        let name = name.clone().unwrap_or_else(|| {
            seq += 1;
            if seq == 1 {
                format!("{name_base}_excl")
            } else {
                format!("{name_base}_excl{seq}")
            }
        });
        specs.push(CheckSpec {
            name,
            // Tagged: the executor registers it as an exclusion constraint, never as a CHECK.
            predicate_sql: crate::parser::tag_exclusion_spec(&decl.spec_sql),
            deferral: *deferral,
        });
    }
    Ok(specs)
}

/// Type-check an exclusion constraint against `scope`: every `&&` element must be a range, every
/// element and the `WHERE` predicate must be free of subqueries and call only immutable functions
/// (they are re-evaluated on every write), and the predicate must be boolean.
pub(super) fn validate_exclusion(
    decl: &ast::ExclusionDecl,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    for element in &decl.elements {
        let calls = super::UserCalls::open();
        let typed = analyze_expr(&element.expr, scope, catalog, None)?;
        if element.op == ast::ExclusionOp::Overlap && !matches!(typed.ty, ColumnType::Range(_)) {
            return Err(Error::Coded {
                message: format!(
                    "EXCLUDE element {} WITH && needs a range value, found {:?}",
                    element.sql, typed.ty
                ),
                sqlstate: "42804",
            });
        }
        if crate::executor::ops::contains_subquery(&typed) {
            return Err(Error::Unsupported(
                "an exclusion constraint element may not contain a subquery".to_owned(),
            ));
        }
        // Each write re-evaluates the elements of the existing rows it compares with, so their
        // value must never change: immutable functions only (42P17), as for an index key.
        super::require_immutable(&typed, "an exclusion constraint", &calls)?;
    }
    if let Some(predicate) = &decl.predicate {
        let calls = super::UserCalls::open();
        let typed = analyze_expr(predicate, scope, catalog, Some(ColumnType::Bool))?;
        if typed.ty != ColumnType::Bool {
            return Err(Error::TypeMismatch {
                context: "exclusion constraint WHERE predicate".to_owned(),
                expected: ColumnType::Bool,
                found: typed.ty,
            });
        }
        if crate::executor::ops::contains_subquery(&typed) {
            return Err(Error::Unsupported(
                "an exclusion constraint WHERE predicate may not contain a subquery".to_owned(),
            ));
        }
        super::require_immutable(&typed, "an exclusion constraint WHERE predicate", &calls)?;
    }
    Ok(())
}

/// Type-check a `CHECK` predicate against `scope`: it must be boolean and subquery-free (the
/// executor re-checks it against a row-only scope on every write, where a subquery cannot resolve).
fn validate_check_predicate(
    expr: &ast::Expr,
    scope: &[ScopedColumn],
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    let typed = analyze_expr(expr, scope, catalog, Some(ColumnType::Bool))?;
    if typed.ty != ColumnType::Bool {
        return Err(Error::TypeMismatch {
            context: "CHECK constraint".to_owned(),
            expected: ColumnType::Bool,
            found: typed.ty,
        });
    }
    if crate::executor::ops::contains_subquery(&typed) {
        return Err(Error::Unsupported(
            "a CHECK constraint may not contain a subquery".to_owned(),
        ));
    }
    // Checked only for new DDL: a CHECK already in the catalog is re-read without this analysis,
    // so an existing table keeps loading and enforcing it.
    super::require_not_volatile_in_check(&typed)
}

/// Refuse a `CREATE DOMAIN` whose `CHECK` calls a volatile built-in (`42P17`), the rule a table's
/// `CHECK` follows: each column of the domain enforces the predicate on every write, so a value it
/// accepts must stay accepted. A stable function such as `now()` is allowed.
///
/// Each predicate is analyzed with `VALUE` bound to a column of the base type. One that does not
/// analyze yet (an unknown base type, a type error) is left to the existing check when a column of
/// the domain is created. A domain already in the catalog is never re-checked, so it keeps loading.
pub(super) fn refuse_volatile_domain_checks(
    cd: &ast::CreateDomain,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    const VALUE_COLUMN: &str = "value";
    let Ok(ty) = crate::parser::parse_column_type(&cd.base_type_sql) else {
        return Ok(());
    };
    let table = TableSchema {
        id: nusadb_core::TableId(0),
        schema: nusadb_core::PUBLIC_SCHEMA.to_owned(),
        name: cd.name.clone(),
        columns: vec![ColumnDef {
            name: VALUE_COLUMN.to_owned(),
            ty,
            nullable: true,
        }],
    };
    let scope = single_table_scope(&table);
    for check in &cd.checks {
        let Ok(sql) = crate::parser::substitute_check_value(check, VALUE_COLUMN) else {
            continue;
        };
        let Ok(expr) = crate::parser::parse_expression(&sql) else {
            continue;
        };
        let Ok(typed) = analyze_expr(&expr, &scope, catalog, Some(ColumnType::Bool)) else {
            continue;
        };
        super::require_not_volatile_in_check(&typed)?;
    }
    Ok(())
}

/// Resolve the column `DEFAULT` expressions of a `CREATE TABLE`. Each default is type-checked
/// against an **empty** scope — a default references no other column — must be assignable to its
/// column's type, and must be subquery-free. Its canonical SQL text is carried `(column, sql)` for the
/// executor to persist in the column-default catalog and re-evaluate per write.
fn resolve_column_defaults(
    ct: &ast::CreateTable,
    name_base: &str,
    catalog: &dyn Catalog,
) -> Result<Vec<(String, String)>, Error> {
    // Scope of only the non-generated columns: a `GENERATED` expression is analyzed against this, so
    // one that references another generated column fails with column-not-found (the reference engine forbids a
    // generated column referencing another generated column). Defaults/serials use the empty scope.
    let non_generated_scope: Vec<ScopedColumn> = ct
        .columns
        .iter()
        .filter(|c| c.generated.is_none())
        .map(|c| ScopedColumn {
            table: None,
            qualifier: ct.name.clone(),
            def: ColumnDef {
                name: c.name.clone(),
                ty: c.ty,
                nullable: c.nullable,
            },
            qualified_only: false,
            // A `CHECK` predicate is type-checked at CREATE TABLE, before any composite catalog row
            // for this column exists, so field access is not resolved here.
            composite_type: None,
            enum_type: None,
            // Not a user `SELECT` read of a base table, so column-scoped SELECT never gates it.
            select_granted: true,
            whole_row_rank: super::IN_SCOPE_ORDER,
            view: None,
        })
        .collect();
    let mut defaults = Vec::new();
    for column in &ct.columns {
        // A GENERATED ALWAYS AS (<expr>) STORED column is a computed column: its expression
        // (referencing the row's other, non-generated columns) is stored as a sentinel "default" the
        // executor re-evaluates per row. VIRTUAL is not supported (it would need read-time evaluation).
        if let Some(generated) = &column.generated {
            if !generated.stored {
                return Err(Error::Unsupported(
                    "VIRTUAL generated columns are not supported; declare the column STORED"
                        .to_owned(),
                ));
            }
            if column.default.is_some() {
                // `42P16` rather than the plain syntax error `42601`: the statement parses and the
                // column definition contradicts itself, which is what invalid_table_definition
                // names. This is a deliberate divergence — the widely-deployed engine reports
                // `42601` here and keeps `42P16` for the `ON COMMIT` family — taken because the two
                // sit in the same class and no client branches between them, so matching the
                // standard's meaning costs nothing and reads truer.
                return Err(Error::InvalidTableDefinition(
                    "a GENERATED column may not also have a DEFAULT".to_owned(),
                ));
            }
            let ty = checked_column_type(column, catalog)?;
            let calls = super::UserCalls::open();
            // A bare type name is stored with the schema it is found in, as where the expression
            // is evaluated.
            let (typed, generated_sql) = super::binding_stored_types(&generated.sql, || {
                analyze_expr(&generated.expr, &non_generated_scope, catalog, Some(ty))
            })?;
            if crate::executor::ops::contains_subquery(&typed) {
                return Err(Error::Unsupported(
                    "a GENERATED column expression may not contain a subquery".to_owned(),
                ));
            }
            super::require_immutable(&typed, "generation expression", &calls)?;
            let col = ColumnDef {
                name: column.name.clone(),
                ty,
                nullable: column.nullable,
            };
            super::typecheck::check_assignable(&col, &typed)?;
            defaults.push((
                column.name.clone(),
                crate::executor::coldefault::generated_default_sql(&generated_sql),
            ));
            continue;
        }
        // A SERIAL column is an auto-increment INT backed by a per-column sequence; it is
        // recorded as a sentinel "default" the executor resolves to `nextval`. It cannot also carry
        // an explicit DEFAULT.
        if column.serial {
            if column.default.is_some() {
                return Err(Error::InvalidTableDefinition(
                    "a SERIAL column may not also have a DEFAULT".to_owned(),
                ));
            }
            let seq = crate::executor::coldefault::sequence_name(name_base, &column.name);
            let sentinel = if column.identity_always {
                crate::executor::coldefault::identity_always_default_sql(&seq)
            } else if column.identity_by_default {
                crate::executor::coldefault::identity_by_default_sql(&seq)
            } else {
                crate::executor::coldefault::serial_default_sql(&seq)
            };
            defaults.push((column.name.clone(), sentinel));
            continue;
        }
        let (Some(expr), Some(sql)) = (&column.default, &column.default_sql) else {
            continue;
        };
        let ((), sql) =
            super::binding_stored_types(sql, || check_column_default(column, expr, catalog))?;
        defaults.push((column.name.clone(), sql));
    }
    Ok(defaults)
}

/// Resolve the user-defined type a column names to its type key, as a table name is resolved:
/// `schema.name` names that schema's type, a bare name the first one on the search path.
///
/// # Errors
/// `42704` when no type has the name; propagates catalog errors.
fn resolve_column_type(column: &mut ast::ColumnDef, catalog: &dyn Catalog) -> Result<(), Error> {
    if let Some(udt) = &mut column.udt_name {
        *udt = super::require_type_ref(catalog, udt)?;
    }
    Ok(())
}

/// The type the values of `column` are checked as: an enum column's `ENUM`, a domain column's base
/// type, else its declared type. (The parser holds a user-defined type as text until the executor
/// resolves it, too late for the column's default.)
fn checked_column_type(
    column: &ast::ColumnDef,
    catalog: &dyn Catalog,
) -> Result<ColumnType, Error> {
    let Some(udt) = &column.udt_name else {
        return Ok(column.ty);
    };
    if catalog.enum_labels(udt)?.is_some() {
        return Ok(ColumnType::Enum);
    }
    Ok(catalog.domain_base_type(udt)?.unwrap_or(column.ty))
}

/// Check the `DEFAULT expr` of `column` as a value written to the column is checked: the value's
/// type must be one the column takes, and a label for an enum column must be one of the enum's. A
/// quoted literal that reads as the column's type is one of that type (`INT DEFAULT '0'`).
///
/// # Errors
/// `0A000` for a subquery; `42804` for a value of a type the column does not take; `22003` for a
/// quoted integer out of a `SMALLINT` or `INTEGER` column's range; `22P02` for a label the enum
/// does not have.
fn check_column_default(
    column: &ast::ColumnDef,
    expr: &ast::Expr,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    let ty = checked_column_type(column, catalog)?;
    let typed = analyze_expr(expr, &[], catalog, Some(ty))?;
    // A quoted integer read as a `SMALLINT` or `INTEGER` is held to the column's width here, as the
    // value is when a row takes it.
    if let TypedExprKind::Literal(ast::Value::Text(text)) = &typed.kind
        && let Some(error) = super::quoted_integer_range_error(text, ty)
    {
        return Err(error);
    }
    let typed = super::expr::coerce_default_literal(typed, ty);
    if crate::executor::ops::contains_subquery(&typed) {
        return Err(Error::Unsupported(
            "a column DEFAULT may not contain a subquery".to_owned(),
        ));
    }
    let col = ColumnDef {
        name: column.name.clone(),
        ty,
        nullable: column.nullable,
    };
    super::typecheck::check_assignable(&col, &typed)?;
    if ty == ColumnType::Enum
        && let Some(udt) = &column.udt_name
    {
        super::expr::coerce_text_literal_to_enum(typed, udt, catalog)?;
    }
    Ok(())
}

/// Resolve the `FOREIGN KEY` constraints of a `CREATE TABLE`. Child columns must exist on
/// the new table; the parent table/key is validated at registration time. An explicit
/// `REFERENCES parent (cols)` list references those columns (which must form a `PRIMARY KEY` or
/// `UNIQUE` constraint on the parent); an unqualified `REFERENCES parent` references the parent's
/// `PRIMARY KEY`. The `referred_columns` are carried through to the executor, which validates them.
fn resolve_foreign_keys(
    ct: &ast::CreateTable,
    name_base: &str,
) -> Result<Vec<ForeignKeySpec>, Error> {
    let mut specs: Vec<ForeignKeySpec> = Vec::new();
    let mut seq = 0;
    for constraint in &ct.constraints {
        let ast::TableConstraint::ForeignKey {
            name,
            columns,
            foreign_table,
            referred_columns,
            on_delete,
            on_delete_set_columns,
            on_update,
            deferral,
        } = constraint
        else {
            continue;
        };
        for column in columns {
            if !ct.columns.iter().any(|c| &c.name == column) {
                return Err(Error::ColumnNotFound {
                    table: ct.name.clone(),
                    column: column.clone(),
                });
            }
        }
        let set_columns = validate_set_columns(
            &ct.name,
            &|name| ct.columns.iter().any(|c| c.name == name),
            columns,
            *on_delete,
            on_delete_set_columns,
        )?;
        seq += 1;
        specs.push(ForeignKeySpec {
            name: name
                .clone()
                .unwrap_or_else(|| format!("{name_base}_fkey{seq}")),
            columns: columns.clone(),
            parent_table: foreign_table.clone(),
            referred_columns: referred_columns.clone(),
            on_delete: referential_action(*on_delete),
            on_delete_set_columns: set_columns,
            on_update: referential_action(*on_update),
            deferral: *deferral,
        });
    }
    Ok(specs)
}

/// Validate the column list of an `ON DELETE SET NULL (cols)` action: every column must exist on
/// the table (`42703`), be one of the foreign key's referencing `columns` (`42P10`) and be named
/// once (`42701`). The list goes with `SET NULL` only: `ON DELETE SET DEFAULT (cols)` is refused
/// (`0A000`) like the plain `SET DEFAULT` action's delete. Returns the list, empty for none.
fn validate_set_columns(
    table: &str,
    exists: &dyn Fn(&str) -> bool,
    columns: &[String],
    on_delete: Option<ast::ReferentialAction>,
    set_columns: &[String],
) -> Result<Vec<String>, Error> {
    if set_columns.is_empty() {
        return Ok(Vec::new());
    }
    if on_delete == Some(ast::ReferentialAction::SetDefault) {
        return Err(Error::Coded {
            message: "ON DELETE SET DEFAULT with a column list is not supported (ON DELETE SET \
                      DEFAULT is not supported yet); use ON DELETE SET NULL (columns)"
                .to_owned(),
            sqlstate: "0A000",
        });
    }
    let mut seen: Vec<&String> = Vec::with_capacity(set_columns.len());
    for column in set_columns {
        if !exists(column) {
            return Err(Error::ColumnNotFound {
                table: table.to_owned(),
                column: column.clone(),
            });
        }
        if !columns.contains(column) {
            return Err(Error::Coded {
                message: format!(
                    "column \"{column}\" referenced in ON DELETE SET action must be part of the \
                     foreign key"
                ),
                sqlstate: "42P10",
            });
        }
        if seen.contains(&column) {
            return Err(Error::DuplicateColumn {
                name: column.clone(),
            });
        }
        seen.push(column);
    }
    Ok(set_columns.to_vec())
}

/// Map a parsed [`ast::ReferentialAction`] (or its absence) to the engine's [`FkAction`]. An
/// unspecified action defaults to `NO ACTION` (the SQL default).
const fn referential_action(action: Option<ast::ReferentialAction>) -> nusadb_core::FkAction {
    use nusadb_core::FkAction as F;
    match action {
        None | Some(ast::ReferentialAction::NoAction) => F::NoAction,
        Some(ast::ReferentialAction::Restrict) => F::Restrict,
        Some(ast::ReferentialAction::Cascade) => F::Cascade,
        Some(ast::ReferentialAction::SetNull) => F::SetNull,
        Some(ast::ReferentialAction::SetDefault) => F::SetDefault,
    }
}

/// Resolve the `PRIMARY KEY` / `UNIQUE` constraints of a `CREATE TABLE`, from both
/// column-level (`id INT PRIMARY KEY`, `email TEXT UNIQUE`) and table-level (`PRIMARY KEY (a, b)`,
/// `UNIQUE (x)`) declarations. Every constraint column must exist; at most one `PRIMARY KEY` is
/// allowed. `FOREIGN KEY` / `CHECK` table constraints are out of scope here (FK enforcement is a
/// separate task; CHECK is not yet wired) and are rejected to keep the surface honest.
fn resolve_unique_constraints(
    ct: &ast::CreateTable,
    name_base: &str,
) -> Result<Vec<UniqueConstraintSpec>, Error> {
    let column_exists = |name: &str| ct.columns.iter().any(|c| c.name == name);
    let mut specs: Vec<UniqueConstraintSpec> = Vec::new();

    // Column-level PRIMARY KEY / UNIQUE.
    for column in &ct.columns {
        if column.primary_key {
            specs.push(UniqueConstraintSpec {
                name: format!("{name_base}_pkey"),
                columns: vec![column.name.clone()],
                primary: true,
                nulls_not_distinct: false,
                deferral: ast::Deferral::IMMEDIATE,
            });
        }
        if column.unique {
            // A column-level `UNIQUE NULLS NOT DISTINCT` is not modelled at the surface (sqlparser has
            // no grammar for it on a column); the table-level `UNIQUE NULLS NOT DISTINCT (col)` form is.
            specs.push(UniqueConstraintSpec {
                name: format!("{name_base}_{}_key", column.name),
                columns: vec![column.name.clone()],
                primary: false,
                nulls_not_distinct: false,
                deferral: ast::Deferral::IMMEDIATE,
            });
        }
    }

    // Table-level constraints.
    for constraint in &ct.constraints {
        match constraint {
            ast::TableConstraint::PrimaryKey {
                name,
                columns,
                deferral,
            }
            | ast::TableConstraint::Unique {
                name,
                columns,
                deferral,
                ..
            } => {
                let (primary, nulls_not_distinct) = match constraint {
                    ast::TableConstraint::PrimaryKey { .. } => (true, false),
                    ast::TableConstraint::Unique {
                        nulls_not_distinct, ..
                    } => (false, *nulls_not_distinct),
                    _ => unreachable!("outer match binds only PrimaryKey / Unique"),
                };
                for column in columns {
                    if !column_exists(column) {
                        return Err(Error::ColumnNotFound {
                            table: ct.name.clone(),
                            column: column.clone(),
                        });
                    }
                }
                let default = if primary {
                    format!("{name_base}_pkey")
                } else {
                    format!("{name_base}_{}_key", columns.join("_"))
                };
                specs.push(UniqueConstraintSpec {
                    name: name.clone().unwrap_or(default),
                    columns: columns.clone(),
                    primary,
                    nulls_not_distinct,
                    deferral: *deferral,
                });
            },
            // Foreign keys / CHECK / EXCLUDE are resolved separately (`resolve_foreign_keys` /
            // `resolve_check_constraints` / `resolve_exclusion_constraints`).
            ast::TableConstraint::ForeignKey { .. }
            | ast::TableConstraint::Check { .. }
            | ast::TableConstraint::Exclusion { .. } => {},
        }
    }

    if specs.iter().filter(|s| s.primary).count() > 1 {
        return Err(Error::InvalidTableDefinition(
            "a table may have at most one PRIMARY KEY".to_owned(),
        ));
    }
    Ok(specs)
}

pub(super) fn analyze_drop_table(
    dt: ast::DropTable,
    catalog: &dyn Catalog,
) -> Result<DropTablePlan, Error> {
    enforce_system_catalog(&dt.name, catalog)?;
    // Resolve through the search path (an explicit qualifier wins) so the plan drops the exact table
    // a bare name resolves to.
    let resolved = super::lookup_table_ref(dt.schema.as_deref(), &dt.name, catalog)?;
    if !dt.if_exists && resolved.is_none() {
        return Err(Error::TableNotFound {
            name: super::qualified_display_opt(dt.schema.as_deref(), &dt.name),
        });
    }
    // Destroying a table is the owner's right, not a grantable privilege — otherwise a role given
    // INSERT could drop the table out from under everyone else granted access to it.
    if let Some(table) = &resolved {
        super::dcl::require_table_ownership(catalog, table, "drop")?;
    }
    // Drop where it actually resolved; under IF EXISTS on a missing table fall back to the explicit
    // (or current) schema — the executor then finds nothing and no-ops.
    let schema = resolved
        .map(|t| t.schema)
        .or_else(|| dt.schema.clone())
        .unwrap_or_else(|| catalog.current_schema());
    Ok(DropTablePlan {
        cascade: dt.cascade,
        schema,
        table: dt.name,
        if_exists: dt.if_exists,
    })
}

/// Resolve and validate a single `ALTER TABLE` action against the catalog.
///
/// Column references become ordinals into the pre-alter schema so the executor
/// never re-consults the catalog. `IF [NOT] EXISTS` guards (missing table,
/// already-present added column, missing dropped column) collapse to
/// [`AlterTablePlan::Noop`]. Operations the [`AlterOp`](nusadb_core::AlterOp)
/// treaty does not model — column `DEFAULT` and `ADD`/`DROP CONSTRAINT` — are
/// rejected with [`Error::Unsupported`] so the surface stays honest.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-action dispatch over the full ALTER TABLE surface"
)]
pub(super) fn analyze_alter_table(
    at: ast::AlterTable,
    catalog: &dyn Catalog,
) -> Result<AlterTablePlan, Error> {
    enforce_system_catalog(&at.name, catalog)?;
    // Resolve the target through the search path (an explicit qualifier wins) so `ALTER TABLE` reaches
    // a non-public table exactly like the bare name would in a SELECT. The qualified form is
    // used in error messages and as the auto-name base for generated constraints.
    let display = super::qualified_display_opt(at.schema.as_deref(), &at.name);
    let Some(table) = super::lookup_table_ref(at.schema.as_deref(), &at.name, catalog)? else {
        // A rename may name a view, a sequence or an index, which the executor finds.
        if let ast::AlterTableAction::RenameTable { name, written } = &at.action
            && *written != ast::RenamedAs::MaterializedView
        {
            enforce_system_catalog(name, catalog)?;
            return Ok(AlterTablePlan::RenameRelation(
                crate::planner::RenameRelationPlan {
                    schema: rename_target_schema(
                        at.schema.as_deref(),
                        &at.name,
                        *written,
                        catalog,
                    )?,
                    qualified: at.schema.is_some(),
                    name: at.name,
                    new_name: name.clone(),
                    written: *written,
                    if_exists: at.if_exists,
                },
            ));
        }
        if matches!(
            at.action,
            ast::AlterTableAction::RenameTable {
                written: ast::RenamedAs::MaterializedView,
                ..
            }
        ) {
            return Ok(AlterTablePlan::RenameMissingMaterializedView {
                schema: at
                    .schema
                    .unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned()),
                name: at.name,
                if_exists: at.if_exists,
            });
        }
        if at.if_exists {
            return Ok(AlterTablePlan::Noop {
                code: crate::notice::SUCCESSFUL_COMPLETION,
                message: format!("relation \"{}\" does not exist, skipping", at.name),
            });
        }
        return Err(Error::TableNotFound { name: display });
    };
    // Restructuring a table is likewise the owner's right: an ALTER can drop a column, change a
    // type, or add a constraint that silently invalidates other roles' access.
    super::dcl::require_table_ownership(catalog, &table, "alter")?;
    let op = match at.action {
        // Row-level-security toggles are SQL-layer catalog changes, not column rewrites — they
        // produce a `SetRls` / `SetRlsForce` plan rather than an `AlterColumnOp`. Like the rest of
        // ALTER TABLE they are the owner's (checked above): the policies never bind the owner of a
        // table that is not forced, so the owner lifts nothing it was held to.
        ast::AlterTableAction::EnableRowLevelSecurity
        | ast::AlterTableAction::DisableRowLevelSecurity => {
            return Ok(AlterTablePlan::SetRls {
                schema: table.schema,
                table: table.name,
                enabled: matches!(at.action, ast::AlterTableAction::EnableRowLevelSecurity),
            });
        },
        ast::AlterTableAction::ForceRowLevelSecurity
        | ast::AlterTableAction::NoForceRowLevelSecurity => {
            return Ok(AlterTablePlan::SetRlsForce {
                schema: table.schema,
                table: table.name,
                force: matches!(at.action, ast::AlterTableAction::ForceRowLevelSecurity),
            });
        },
        // Trigger toggles are SQL-layer trigger-catalog changes, not column rewrites. The named
        // trigger's existence is checked by the executor against the trigger catalog (like
        // DROP TRIGGER); the table itself was resolved above.
        // The constraint's existence and kind are checked by the executor, which holds the table.
        ast::AlterTableAction::AlterConstraint { name, deferral } => {
            return Ok(AlterTablePlan::AlterConstraint {
                table,
                name,
                deferral,
            });
        },
        ast::AlterTableAction::EnableTrigger { name } => {
            return Ok(AlterTablePlan::SetTriggerEnabled {
                schema: table.schema.clone(),
                table: table.name,
                name,
                enabled: true,
            });
        },
        ast::AlterTableAction::DisableTrigger { name } => {
            return Ok(AlterTablePlan::SetTriggerEnabled {
                schema: table.schema.clone(),
                table: table.name,
                name,
                enabled: false,
            });
        },
        ast::AlterTableAction::AddColumn {
            mut column,
            if_not_exists,
            constraints,
        } => {
            resolve_column_type(&mut column, catalog)?;
            for constraint in &constraints {
                super::enforce_system_constraint_index(constraint, catalog)?;
            }
            if column.primary_key
                || constraints
                    .iter()
                    .any(|c| matches!(c, ast::TableConstraint::PrimaryKey { .. }))
            {
                return Err(Error::Unsupported(
                    "ALTER TABLE ADD COLUMN ... PRIMARY KEY is not supported \
                     (no analysis-time constraint catalog hook yet)"
                        .to_owned(),
                ));
            }
            if table.columns.iter().any(|c| c.name == column.name) {
                if if_not_exists {
                    return Ok(AlterTablePlan::Noop {
                        code: "42701",
                        message: format!(
                            "column \"{}\" of relation \"{}\" already exists, skipping",
                            column.name, table.name
                        ),
                    });
                }
                return Err(Error::DuplicateColumn { name: column.name });
            }
            // A SERIAL or identity column needs a sequence created and drawn for every existing
            // row; the ADD COLUMN rewrite does neither, so it is refused rather than leaving a
            // column that rejects every later insert.
            if column.serial {
                return Err(Error::Unsupported(
                    "ALTER TABLE ADD COLUMN with SERIAL or GENERATED AS IDENTITY".to_owned(),
                ));
            }
            if let Some(generated) = &column.generated {
                if !generated.stored {
                    return Err(Error::Unsupported(
                        "VIRTUAL generated columns are not supported; declare the column STORED"
                            .to_owned(),
                    ));
                }
                if column.default.is_some() {
                    return Err(Error::InvalidTableDefinition(
                        "a GENERATED column may not also have a DEFAULT".to_owned(),
                    ));
                }
                let ty = checked_column_type(&column, catalog)?;
                let calls = super::UserCalls::open();
                let (typed, generated_sql) = super::binding_stored_types(&generated.sql, || {
                    analyze_expr(
                        &generated.expr,
                        &super::select::single_table_scope(&table),
                        catalog,
                        Some(ty),
                    )
                })?;
                if crate::executor::ops::contains_subquery(&typed) {
                    return Err(Error::Unsupported(
                        "a GENERATED column expression may not contain a subquery".to_owned(),
                    ));
                }
                let col = ColumnDef {
                    name: column.name.clone(),
                    ty,
                    nullable: column.nullable,
                };
                super::typecheck::check_assignable(&col, &typed)?;
                super::require_immutable(&typed, "generation expression", &calls)?;
                if let Some(generated) = &mut column.generated {
                    generated.sql = generated_sql;
                }
            }
            // The default of a column of an enum or a domain is checked as `CREATE TABLE` checks
            // it. The type names of any default are stored with the schema they are found in.
            if let (Some(default), Some(sql)) = (&column.default, &column.default_sql) {
                let bound = if column.udt_name.is_some() {
                    super::binding_stored_types(sql, || {
                        check_column_default(&column, default, catalog)
                    })?
                    .1
                } else {
                    // Checked where the column is added; one this cannot analyze is kept as written.
                    super::binding_stored_types(sql, || {
                        analyze_expr(default, &[], catalog, Some(column.ty)).map(drop)
                    })
                    .map_or_else(|_| sql.clone(), |((), bound)| bound)
                };
                column.default_sql = Some(bound);
            }
            if constraints.is_empty() && !column.unique {
                AlterColumnOp::AddColumn(column)
            } else {
                return analyze_add_column_with_constraints(table, column, constraints, catalog);
            }
        },
        ast::AlterTableAction::DropColumn {
            name,
            if_exists,
            cascade,
        } => {
            let Some(index) = table.columns.iter().position(|c| c.name == name) else {
                if if_exists {
                    return Ok(AlterTablePlan::Noop {
                        code: crate::notice::SUCCESSFUL_COMPLETION,
                        message: format!(
                            "column \"{name}\" of relation \"{}\" does not exist, skipping",
                            table.name
                        ),
                    });
                }
                return Err(Error::ColumnNotFound {
                    table: display,
                    column: name,
                });
            };
            if table.columns.len() == 1 {
                return Err(Error::InvalidTableDefinition(
                    "ALTER TABLE DROP COLUMN would leave the table with no columns".to_owned(),
                ));
            }
            AlterColumnOp::DropColumn { index, cascade }
        },
        ast::AlterTableAction::RenameColumn { from, to } => {
            let (index, _) = find_column(&table.columns, &from, &display)?;
            if table.columns.iter().any(|c| c.name == to) {
                return Err(Error::DuplicateColumn { name: to });
            }
            AlterColumnOp::RenameColumn { index, to }
        },
        ast::AlterTableAction::AlterColumn { column, change } => {
            let (index, _) = find_column(&table.columns, &column, &display)?;
            match change {
                ast::ColumnChange::SetType { ty, checks } => AlterColumnOp::SetType {
                    index,
                    ty,
                    checks: checks
                        .into_iter()
                        .filter_map(|(c, sqlstate)| match c {
                            ast::TableConstraint::Check {
                                name: Some(name),
                                predicate_sql,
                                ..
                            } => Some(crate::planner::TypeCheck {
                                name,
                                predicate_sql,
                                sqlstate,
                            }),
                            _ => None,
                        })
                        .collect(),
                },
                ast::ColumnChange::SetNotNull => AlterColumnOp::SetNotNull { index },
                ast::ColumnChange::DropNotNull => AlterColumnOp::DropNotNull { index },
                // `SET DEFAULT <expr>`: type-check the default against an empty scope (it
                // references no column), require it assignable to the column type and subquery-free,
                // then persist it. The column ordinal is unused — defaults are keyed by name.
                ast::ColumnChange::SetDefault { expr, sql } => {
                    let col = find_column(&table.columns, &column, &display)?.1;
                    let (typed, sql) = super::binding_stored_types(&sql, || {
                        analyze_expr(&expr, &[], catalog, Some(col.ty.physical()))
                    })?;
                    // A string literal reads as the column's type, as in CREATE TABLE.
                    let typed = super::expr::coerce_default_literal(typed, col.ty);
                    if crate::executor::ops::contains_subquery(&typed) {
                        return Err(Error::Unsupported(
                            "a column DEFAULT may not contain a subquery".to_owned(),
                        ));
                    }
                    super::typecheck::check_assignable(col, &typed)?;
                    AlterColumnOp::SetDefault {
                        column,
                        default_sql: sql,
                    }
                },
                ast::ColumnChange::DropDefault => AlterColumnOp::DropDefault { column },
            }
        },
        ast::AlterTableAction::AddConstraint(constraint) => {
            super::enforce_system_constraint_index(&constraint, catalog)?;
            return analyze_add_constraint(table, constraint, catalog);
        },
        ast::AlterTableAction::DropConstraint { name, if_exists } => {
            return Ok(AlterTablePlan::DropConstraint {
                table: table.id,
                name,
                if_exists,
            });
        },
        // `ALTER TABLE` and `ALTER INDEX` rename a relation of any kind; `ALTER VIEW` and `ALTER
        // SEQUENCE` only their own, which a table is not: its owner is told so, anyone else 42501.
        ast::AlterTableAction::RenameTable { name, written } => {
            let wrong = match written {
                ast::RenamedAs::View => Some("a view"),
                ast::RenamedAs::Sequence => Some("a sequence"),
                _ => None,
            };
            if let Some(what) = wrong {
                return Err(Error::WrongObjectType(format!(
                    "\"{display}\" is not {what}"
                )));
            }
            return analyze_rename_table(
                table.id,
                &table.schema,
                &table.name,
                name,
                written,
                catalog,
            );
        },
        ast::AlterTableAction::AttachPartition {
            partition_schema,
            partition,
            bound,
        } => {
            return analyze_attach_partition(
                table,
                partition_schema.as_deref(),
                &partition,
                &bound,
                catalog,
            );
        },
        ast::AlterTableAction::DetachPartition {
            partition_schema,
            partition,
        } => {
            return analyze_detach_partition(
                table,
                partition_schema.as_deref(),
                &partition,
                catalog,
            );
        },
    };
    Ok(AlterTablePlan::Apply { table, op })
}

/// Resolve `ALTER TABLE parent ATTACH PARTITION child FOR VALUES <bound>`. The parent must be a
/// partitioned parent (the caller checked it is the session's own) and the child an existing table of
/// the session's own, since the parent's readers then read its rows, whose columns match the
/// parent's (name + type + order); the executor then validates the bound against the parent's
/// strategy and that every existing child row falls within it.
fn analyze_attach_partition(
    parent: TableSchema,
    partition_schema: Option<&str>,
    partition: &str,
    bound: &ast::PartitionBound,
    catalog: &dyn Catalog,
) -> Result<AlterTablePlan, Error> {
    if catalog
        .partition_key_columns(&super::qualified_display(&parent.schema, &parent.name))?
        .is_none()
    {
        return Err(Error::Unsupported(format!(
            "table \"{}\" is not partitioned, so a partition cannot be attached to it",
            parent.name
        )));
    }
    // An explicit qualifier (`ATTACH PARTITION app.p`) wins; a bare name walks the search path.
    let child =
        super::lookup_table_ref(partition_schema, partition, catalog)?.ok_or_else(|| {
            Error::TableNotFound {
                name: super::qualified_display_opt(partition_schema, partition),
            }
        })?;
    super::dcl::require_table_ownership(catalog, &child, "attach")?;
    // The child's columns must line up with the parent's (same names, types, and order).
    let columns_match = child.columns.len() == parent.columns.len()
        && child
            .columns
            .iter()
            .zip(&parent.columns)
            .all(|(c, p)| c.name == p.name && c.ty == p.ty);
    if !columns_match {
        return Err(Error::Unsupported(format!(
            "table \"{}\" cannot be attached to \"{}\": its columns must match the parent's",
            child.name, parent.name
        )));
    }
    let bound = convert_partition_bound(bound)?;
    Ok(AlterTablePlan::AttachPartition {
        parent,
        partition: child,
        bound,
    })
}

/// Resolve `ALTER TABLE parent DETACH PARTITION child`. The parent must be partitioned and the child
/// an existing table; the executor confirms the child is actually a partition of this parent before
/// severing the link.
fn analyze_detach_partition(
    parent: TableSchema,
    partition_schema: Option<&str>,
    partition: &str,
    catalog: &dyn Catalog,
) -> Result<AlterTablePlan, Error> {
    if catalog
        .partition_key_columns(&super::qualified_display(&parent.schema, &parent.name))?
        .is_none()
    {
        return Err(Error::Unsupported(format!(
            "table \"{}\" is not partitioned, so no partition can be detached from it",
            parent.name
        )));
    }
    // An explicit qualifier (`DETACH PARTITION app.p`) wins; a bare name walks the search path.
    let child =
        super::lookup_table_ref(partition_schema, partition, catalog)?.ok_or_else(|| {
            Error::TableNotFound {
                name: super::qualified_display_opt(partition_schema, partition),
            }
        })?;
    Ok(AlterTablePlan::DetachPartition {
        parent: parent.name,
        parent_schema: parent.schema,
        partition: child.name,
        partition_schema: child.schema,
    })
}

/// The schema of the relation a rename names when no table holds the name: the one a qualifier
/// names; for a bare name, the schema of the view it finds (as a query finds it), else the current
/// schema, where a bare sequence name is made and found.
///
/// # Errors
/// Propagates catalog errors.
fn rename_target_schema(
    schema: Option<&str>,
    name: &str,
    written: ast::RenamedAs,
    catalog: &dyn Catalog,
) -> Result<String, Error> {
    if let Some(schema) = schema {
        return Ok(schema.to_owned());
    }
    if written != ast::RenamedAs::Sequence
        && let Some(key) = super::select::view_lookup_key(None, name, catalog)?
    {
        // A key that is the name itself is a default-schema view's, whatever dot the name holds
        // (`"x.v"`); any other key is `schema.name`.
        if key == name {
            return Ok(nusadb_core::PUBLIC_SCHEMA.to_owned());
        }
        return Ok(super::split_qualified(&key)
            .0
            .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
            .to_owned());
    }
    Ok(catalog.current_schema())
}

/// Resolve `ALTER TABLE ... RENAME TO name`: the new name must be free and not collide with a system
/// catalog (which a rename would otherwise shadow), exactly as `CREATE TABLE` checks its name. The
/// rename stays within the table's own schema — `RENAME TO` never moves a table across schemas — so
/// the collision check looks in `schema`, not the search-path default.
fn analyze_rename_table(
    table_id: nusadb_core::TableId,
    schema: &str,
    current_name: &str,
    name: String,
    written: ast::RenamedAs,
    catalog: &dyn Catalog,
) -> Result<AlterTablePlan, Error> {
    enforce_system_catalog(&name, catalog)?;
    if catalog.lookup_table_in(schema, &name)?.is_some() {
        return Err(Error::TableExists {
            name: super::qualified_display(schema, &name),
        });
    }
    Ok(AlterTablePlan::RenameTable {
        table: table_id,
        from: format!("{schema}.{current_name}"),
        schema: schema.to_owned(),
        name,
        old: current_name.to_owned(),
        written,
    })
}

/// `ADD COLUMN` with constraints of its own (an inline `CHECK`, `REFERENCES` or `UNIQUE`, and the
/// column type's range check): each is analyzed as `ADD CONSTRAINT` against the table as it will be
/// once the column exists. An unnamed one is named after the table and the column:
/// `<table>_<column>_check[n]`, `_fkey`, `_key`.
fn analyze_add_column_with_constraints(
    table: TableSchema,
    column: ast::ColumnDef,
    mut constraints: Vec<ast::TableConstraint>,
    catalog: &dyn Catalog,
) -> Result<AlterTablePlan, Error> {
    let name_base = super::qualified_display(&table.schema, &table.name);
    let base = format!("{name_base}_{}", column.name);
    if column.unique {
        constraints.push(ast::TableConstraint::Unique {
            // An index name, kept per schema: the bare table name.
            name: Some(format!("{}_{}_key", table.name, column.name)),
            columns: vec![column.name.clone()],
            nulls_not_distinct: false,
            deferral: ast::Deferral::IMMEDIATE,
        });
    }
    let mut with_column = table.clone();
    with_column.columns.push(nusadb_core::ColumnDef {
        name: column.name.clone(),
        ty: column.ty,
        nullable: column.nullable,
    });
    let mut checks = 0;
    let mut plans = Vec::with_capacity(constraints.len());
    for constraint in constraints {
        let constraint = match constraint {
            ast::TableConstraint::Check {
                name: None,
                expr,
                predicate_sql,
            } => {
                checks += 1;
                let suffix = if checks == 1 {
                    String::new()
                } else {
                    checks.to_string()
                };
                ast::TableConstraint::Check {
                    name: Some(format!("{base}_check{suffix}")),
                    expr,
                    predicate_sql,
                }
            },
            ast::TableConstraint::ForeignKey {
                name: None,
                columns,
                foreign_table,
                referred_columns,
                on_delete,
                on_delete_set_columns,
                on_update,
                deferral,
            } => ast::TableConstraint::ForeignKey {
                name: Some(format!("{base}_fkey")),
                columns,
                foreign_table,
                referred_columns,
                on_delete,
                on_delete_set_columns,
                on_update,
                deferral,
            },
            other => other,
        };
        plans.push(analyze_add_constraint(
            with_column.clone(),
            constraint,
            catalog,
        )?);
    }
    Ok(AlterTablePlan::AddColumnWithConstraints {
        add: Box::new(AlterTablePlan::Apply {
            table,
            op: AlterColumnOp::AddColumn(column),
        }),
        constraints: plans,
    })
}

/// Resolve `ALTER TABLE ... ADD [CONSTRAINT name] <constraint>`. Only `PRIMARY KEY`/`UNIQUE`
/// are wired; `FOREIGN KEY` and `CHECK` (which need referential / predicate validation of the whole
/// table) are a follow-up. Every key column must exist; an unnamed constraint gets a generated name.
fn analyze_add_constraint(
    table: TableSchema,
    constraint: ast::TableConstraint,
    catalog: &dyn Catalog,
) -> Result<AlterTablePlan, Error> {
    // Generated names of a foreign key, check or exclusion constraint are keyed by the
    // schema-qualified table name (bare for the public schema, `schema.name` otherwise), as
    // `CREATE TABLE` names them; a primary key or unique constraint by the bare table name.
    let name_base = super::qualified_display(&table.schema, &table.name);
    let (name, columns, primary, nulls_not_distinct, deferral) = match constraint {
        ast::TableConstraint::PrimaryKey {
            name,
            columns,
            deferral,
        } => (name, columns, true, false, deferral),
        ast::TableConstraint::Unique {
            name,
            columns,
            nulls_not_distinct,
            deferral,
        } => (name, columns, false, nulls_not_distinct, deferral),
        ast::TableConstraint::ForeignKey {
            name,
            columns,
            foreign_table,
            referred_columns,
            on_delete,
            on_delete_set_columns,
            on_update,
            deferral,
        } => {
            for column in &columns {
                find_column(&table.columns, column, &name_base)?;
            }
            let set_columns = validate_set_columns(
                &name_base,
                &|name| table.columns.iter().any(|c| c.name == name),
                &columns,
                on_delete,
                &on_delete_set_columns,
            )?;
            let fk = ForeignKeySpec {
                name: name.unwrap_or_else(|| format!("{name_base}_fkey")),
                columns,
                parent_table: foreign_table,
                referred_columns,
                on_delete: referential_action(on_delete),
                on_delete_set_columns: set_columns,
                on_update: referential_action(on_update),
                deferral,
            };
            return Ok(AlterTablePlan::AddForeignKey { table, fk });
        },
        ast::TableConstraint::Check {
            name,
            expr,
            predicate_sql,
        } => {
            let scope = single_table_scope(&table);
            validate_check_predicate(&expr, &scope, catalog)?;
            let predicate = analyze_expr(&expr, &scope, catalog, Some(ColumnType::Bool))?;
            return Ok(AlterTablePlan::AddCheck {
                name: name.unwrap_or_else(|| format!("{name_base}_check")),
                predicate_sql,
                predicate,
                table,
            });
        },
        ast::TableConstraint::Exclusion {
            name,
            decl,
            deferral,
        } => {
            let scope = single_table_scope(&table);
            validate_exclusion(&decl, &scope, catalog)?;
            return Ok(AlterTablePlan::AddExclusion {
                name: name.unwrap_or_else(|| format!("{name_base}_excl")),
                spec_sql: decl.spec_sql,
                table,
                deferral,
            });
        },
    };
    for column in &columns {
        find_column(&table.columns, column, &name_base)?;
    }
    // An index name, kept per schema: named after the bare table name.
    let name = name.unwrap_or_else(|| {
        let suffix = if primary {
            "pkey".to_owned()
        } else {
            columns.join("_")
        };
        format!("{}_{suffix}", table.name)
    });
    Ok(AlterTablePlan::AddUniqueConstraint {
        table,
        name,
        columns,
        primary,
        nulls_not_distinct,
        deferral,
    })
}

/// Resolve `ANALYZE [TABLE] name [(columns)]`: the table must exist; a column
/// list resolves to ordinals (rejecting duplicates and unknown names). A bare
/// `ANALYZE t` expands to every column.
pub(super) fn analyze_analyze(
    an: ast::Analyze,
    catalog: &dyn Catalog,
) -> Result<LogicalPlan, Error> {
    let ast::Analyze {
        schema,
        table: table_name,
        columns: requested,
    } = an;
    // Bare `ANALYZE` (no table) refreshes every user table, exactly like the `ANALYZE` clause of
    // `VACUUM ANALYZE` — same all-tables maintenance operation, so it carries no per-table resolution
    // or column list here (the executor enumerates the live tables under its snapshot).
    let Some(table_name) = table_name else {
        return Ok(LogicalPlan::AnalyzeAll);
    };
    let table = resolve_table(schema.as_deref(), &table_name, catalog)?;
    // ANALYZE reads every row and persists column values (MCV lists, histogram bounds), so it
    // needs the same SELECT privilege a plain read of the table would.
    super::dcl::require_table_privilege(catalog, &table, ast::Privilege::Select)?;
    let columns = if requested.is_empty() {
        (0..table.columns.len()).collect()
    } else {
        let mut seen = HashSet::new();
        let mut indices = Vec::with_capacity(requested.len());
        for name in &requested {
            if !seen.insert(name.as_str()) {
                return Err(Error::DuplicateColumn { name: name.clone() });
            }
            let (index, _) = find_column(&table.columns, name, &table_name)?;
            indices.push(index);
        }
        indices
    };
    Ok(LogicalPlan::Analyze(AnalyzePlan { table, columns }))
}
