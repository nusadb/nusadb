//! DDL execution: CREATE/DROP TABLE, SCHEMA, SEQUENCE, INDEX, ALTER TABLE, ANALYZE.
//!
//! Split verbatim out of `executor/mod.rs` (ADR 007). Siblings resolve via `use super::*`.
#![allow(clippy::wildcard_imports)]

use super::*;

// === Catalog introspection =======================================

/// `SHOW TABLES` — one row per visible table, in a single `table` column (sorted by the engine).
///
/// Enumerates under the statement's transaction snapshot so a table created by an earlier statement
/// on the same connection is reliably listed (the non-transactional `list_tables` can lag a
/// just-committed write).
pub(super) fn run_show_tables(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let own = super::session_ctx::current_temp_schema();
    let mut names: Vec<String> = engine
        .list_tables_qualified_as_of(txn)?
        .into_iter()
        // Hide the engine's own catalogs, matching `information_schema.tables`. This listing had no
        // such filter, so any feature whose catalog had been created — a policy, a view, a trigger —
        // already leaked its `nusadb_*` table here; the ownership catalog, which exists as soon as
        // any table does, only made it unconditional. Another session's temporary tables are
        // hidden too, as `information_schema` hides them.
        .filter(|(schema, name)| {
            !name.starts_with(crate::SYSTEM_TABLE_PREFIX)
                && !super::temp_schemas::is_other_sessions(engine, schema, own.as_deref())
        })
        .map(|(_, name)| name)
        .collect();
    names.sort();
    let rows = names
        .into_iter()
        .map(|name| vec![ast::Value::Text(name)])
        .collect();
    Ok(ExecutionResult::Rows {
        columns: vec!["table".to_owned()],
        rows,
        command: RowsCommand::Select,
    })
}

/// `SHOW COLUMNS FROM t` — one row per column: `(column, type, nullable)`.
pub(super) fn run_show_columns(
    schema: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let declared = super::dml::declared_array_elements(engine, txn, schema)?;
    let rows = schema
        .columns
        .iter()
        .map(|col| {
            let ty = declared.get(&col.name).map_or_else(
                || type_name(col.ty),
                |elem| format!("{}[]", type_name(*elem)),
            );
            vec![
                ast::Value::Text(col.name.clone()),
                ast::Value::Text(ty),
                ast::Value::Bool(col.nullable),
            ]
        })
        .collect();
    Ok(ExecutionResult::Rows {
        columns: vec![
            "column".to_owned(),
            "type".to_owned(),
            "nullable".to_owned(),
        ],
        rows,
        command: RowsCommand::Select,
    })
}

/// Render a [`ColumnType`] as its SQL type name (for `SHOW COLUMNS` and `information_schema`).
pub(super) fn type_name(ty: ColumnType) -> String {
    match ty {
        ColumnType::Bool => "BOOLEAN".to_owned(),
        ColumnType::Int => "INT".to_owned(),
        ColumnType::SmallInt => "SMALLINT".to_owned(),
        ColumnType::BigInt => "BIGINT".to_owned(),
        ColumnType::Float => "FLOAT".to_owned(),
        ColumnType::Real => "REAL".to_owned(),
        ColumnType::Text => "TEXT".to_owned(),
        ColumnType::VarChar(n) => format!("VARCHAR({n})"),
        ColumnType::Char(n) => format!("CHAR({n})"),
        ColumnType::Bytes => "BYTES".to_owned(),
        ColumnType::Timestamp => "TIMESTAMP".to_owned(),
        ColumnType::Date => "DATE".to_owned(),
        ColumnType::Time => "TIME".to_owned(),
        ColumnType::TimestampTz => "TIMESTAMPTZ".to_owned(),
        ColumnType::TimeTz => "TIMETZ".to_owned(),
        ColumnType::Uuid => "UUID".to_owned(),
        ColumnType::Macaddr => "MACADDR".to_owned(),
        ColumnType::Macaddr8 => "MACADDR8".to_owned(),
        ColumnType::Inet => "INET".to_owned(),
        ColumnType::Cidr => "CIDR".to_owned(),
        ColumnType::Bit(n) => format!("BIT({n})"),
        ColumnType::VarBit(Some(n)) => format!("BIT VARYING({n})"),
        ColumnType::VarBit(None) => "BIT VARYING".to_owned(),
        ColumnType::Range(kind) => kind.name().to_owned(),
        ColumnType::Numeric { precision: 0, .. } => "NUMERIC".to_owned(),
        ColumnType::Numeric { precision, scale } => format!("NUMERIC({precision},{scale})"),
        ColumnType::Json => "JSON".to_owned(),
        ColumnType::Jsonb => "JSONB".to_owned(),
        ColumnType::Interval => "INTERVAL".to_owned(),
        ColumnType::Array(elem) => format!("{}[]", type_name(elem.column_type())),
        ColumnType::Vector(dim) => format!("VECTOR({dim})"),
        ColumnType::Geometry(kind) => kind.name().to_uppercase(),
        ColumnType::Tsvector => "TSVECTOR".to_owned(),
        ColumnType::Tsquery => "TSQUERY".to_owned(),
        ColumnType::Xml => "XML".to_owned(),
        // A bare enum type renders its generic keyword here; callers that know the column's enum type
        // name (SHOW COLUMNS / information_schema) render that name instead.
        ColumnType::Enum => "ENUM".to_owned(),
    }
}

// === DDL ==================================================================

#[allow(
    clippy::too_many_lines,
    reason = "flat CREATE TABLE: udt resolution, constraints, defaults, composite columns, ownership"
)]
pub(super) fn run_create_table(
    mut plan: CreateTablePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    if let Some(existing) = engine.lookup_table_as_of_in(txn, &plan.schema, &plan.table)? {
        if plan.if_not_exists {
            crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", plan.table));
            return Ok(ExecutionResult::Created(existing.id));
        }
        return Err(Error::TableExists {
            name: crate::analyzer::qualified_display(&plan.schema, &plan.table),
        });
    }
    // A temporary table lives in the session's non-durable temp schema (`nusadb_temp_<id>`), which is
    // created lazily on the first temp CREATE and reused by later ones. It is made before the name
    // is checked (by `IF NOT EXISTS` too), held as `CREATE SCHEMA` holds a schema it makes, so the
    // checks below find it as they find any other schema. Only mint it when absent: a second
    // `CREATE TEMP TABLE` in the same session must not fail on "schema already exists".
    if plan.temporary && engine.lookup_schema(&plan.schema)?.is_none() {
        super::claim_schema_exclusively(engine, txn, &plan.schema)?;
        engine.create_temp_schema(txn, &plan.schema)?;
        super::temp_schemas::note_made(engine, txn, &plan.schema);
        // Recorded on disk with the schema, so that what its tables leave in the catalogs when the
        // process stops without ending the session is known to be theirs at the next open.
        super::temp_leftovers::record(engine, txn, &plan.schema)?;
    }
    // A view, a sequence or an index of the name holds it as surely as a table does.
    if plan.if_not_exists && super::relation_name_held(engine, txn, &plan.schema, &plan.table)? {
        crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", plan.table));
        return Ok(ExecutionResult::Created(nusadb_core::TableId(0)));
    }
    super::require_relation_name_free(
        engine,
        txn,
        &plan.schema,
        &plan.table,
        super::Relation::Table,
    )?;
    // Resolve any deferred user-defined column type: it must name a registered ENUM, which
    // is stored as its `TEXT` placeholder. An unresolved name is a loud error (caught here, not at
    // parse time, because only the executor can read the type catalog). The enum's label set is
    // captured so a membership CHECK can be registered below (the column stores as TEXT, so without
    // it any string would be accepted).
    let mut columns = Vec::with_capacity(plan.columns.len());
    let mut domain_checks: Vec<(String, String)> = Vec::new();
    // Composite-typed columns to register in the per-column catalog once the table exists:
    // `(column, type_name)`. The physical column type is `TEXT` (it holds the canonical form).
    let mut composite_columns: Vec<(String, String)> = Vec::new();
    // Enum-typed columns to register in the per-column enum catalog once the table exists:
    // `(column, enum_type_name)`. The physical column type is `Enum`; membership is enforced on
    // write by resolving the value to a declaration-order ordinal (an unknown label is rejected).
    let mut enum_columns: Vec<(String, String)> = Vec::new();
    for c in plan.columns {
        let mut ty = c.ty;
        let mut nullable = c.nullable;
        if let Some(udt) = &c.udt_name {
            if super::lookup_enum(engine, txn, udt)?.is_some() {
                // A native enum column: each value stores its own ordinal + label; the enum type name
                // is recorded per-column so writes resolve labels and DDL renders the declared type.
                ty = ColumnType::Enum;
                enum_columns.push((c.name.clone(), udt.clone()));
            } else if super::lookup_composite(engine, txn, udt)?.is_some() {
                // A composite column stores as its TEXT placeholder (the canonical `(f1,f2,…)` form);
                // its composite type name is recorded per-column so reads know it is composite.
                ty = ColumnType::Text;
                composite_columns.push((c.name.clone(), udt.clone()));
            } else if let Some(domain) = super::lookup_domain(engine, txn, udt)? {
                // A DOMAIN column takes the domain's base type; its NOT NULL and CHECKs are applied
                // to this column (the CHECK's `VALUE` placeholder rewritten to the column name).
                ty = crate::parser::parse_column_type(&domain.base_type_sql)?;
                nullable = nullable && !domain.not_null;
                // A domain over `SMALLINT` or `INTEGER` holds its column to that range, as a
                // column declared of the base type is.
                domain_checks.extend(super::int_width_check(&c.name, ty));
                // A domain over a narrow array holds its column to the element type, as a column
                // declared of the base type is held.
                domain_checks.extend(crate::parser::array_element_type_check(
                    &c.name,
                    &domain.base_type_sql,
                )?);
                for (i, check) in domain.checks.iter().enumerate() {
                    let predicate = crate::parser::substitute_check_value(check, &c.name)?;
                    let name = format!("{}{}_{i}", crate::SYNTHETIC_TYPE_CHECK_PREFIX, c.name);
                    domain_checks.push((name, predicate));
                }
            } else {
                return Err(Error::ObjectNotFound(format!(
                    "type \"{udt}\" does not exist"
                )));
            }
        }
        columns.push(ColumnDef {
            name: c.name,
            ty,
            nullable,
        });
    }
    let def = TableDef {
        schema: plan.schema,
        name: plan.table,
        columns,
    };
    let id = engine.create_table(txn, &def)?;
    // A key of a partitioned table that leaves out a partitioning column is enforced across the
    // partitions; the key types its checks cannot handle are refused.
    if let Some(pb) = &plan.partition_by {
        let created = reread_table_by_id(id, &def, engine, txn)?;
        for constraint in &plan.unique_constraints {
            let covered = pb.keys.iter().all(|k| match k {
                ast::PartitionKey::Column(name) => constraint.columns.contains(name),
                ast::PartitionKey::Expression { .. } => false,
            });
            if !covered {
                super::global_unique::refuse_unsupported(
                    &created,
                    &constraint.name,
                    &constraint.columns,
                    constraint.nulls_not_distinct,
                )?;
                super::global_unique::notice_created(&constraint.name, &def.name);
            }
        }
    }
    // Register each resolved PRIMARY KEY / UNIQUE constraint so INSERT/UPDATE enforce its
    // uniqueness (the analyzer collected them from column-level + table-level declarations).
    if !plan.unique_constraints.is_empty() {
        let schema = reread_table_by_id(id, &def, engine, txn)?;
        for constraint in &plan.unique_constraints {
            index_key::require_key_types(&schema, &constraint.columns, &[])?;
        }
    }
    for constraint in &plan.unique_constraints {
        engine.add_unique_constraint(
            txn,
            id,
            &constraint.name,
            &constraint.columns,
            constraint.primary,
            constraint.nulls_not_distinct,
        )?;
        if constraint.deferral.deferrable {
            super::deferred::declare(
                engine,
                txn,
                super::deferred::Kind::Unique,
                id,
                &constraint.name,
                None,
                constraint.deferral,
            )?;
        }
    }
    // Register each FOREIGN KEY.
    for fk in &plan.foreign_keys {
        register_foreign_key(id, &def.schema, fk, engine, txn)?;
    }
    // Register each CHECK constraint: the canonical predicate SQL is persisted opaquely so
    // INSERT/UPDATE/COPY can re-parse and evaluate it per row.
    for chk in &plan.check_constraints {
        if let Some(spec) = crate::parser::untag_exclusion_spec(chk.predicate_sql.as_bytes()) {
            // An EXCLUDE constraint: cataloged the same way, plus its backing index.
            let schema = reread_table_by_id(id, &def, engine, txn)?;
            super::exclusion::register(&schema, &chk.name, spec, engine, txn)?;
            if chk.deferral.deferrable {
                super::deferred::declare(
                    engine,
                    txn,
                    super::deferred::Kind::Exclusion,
                    id,
                    &chk.name,
                    None,
                    chk.deferral,
                )?;
            }
        } else {
            engine.add_check_constraint(txn, id, &chk.name, chk.predicate_sql.as_bytes())?;
        }
    }
    // A DOMAIN column's CHECKs (already rewritten from `VALUE` to the column name) enforce on write
    // through the same machinery; the synthetic prefix hides them from introspection.
    for (name, predicate_sql) in &domain_checks {
        engine.add_check_constraint(txn, id, name, predicate_sql.as_bytes())?;
    }
    // Clear any per-column composite rows left by a prior table of this exact `(schema, name)` — a
    // dropped/recreated table would otherwise mis-tag a same-named non-composite column as composite.
    // Done unconditionally (even when this table has no composite column) so stale rows never linger.
    super::delete_composite_columns_for_table(engine, txn, &def.schema, &def.name)?;
    // Record each composite column's type name so reads (field access, comparison, output) know the
    // TEXT-stored column actually holds a composite value.
    for (column, type_name) in &composite_columns {
        super::store_composite_column(engine, txn, &def.schema, &def.name, column, type_name)?;
    }
    // Likewise clear then record per-column enum rows (same stale-row reasoning as composites), so a
    // write can resolve a label to its ordinal and DDL introspection can render the declared type.
    super::delete_enum_columns_for_table(engine, txn, &def.schema, &def.name)?;
    for (column, type_name) in &enum_columns {
        super::store_enum_column(engine, txn, &def.schema, &def.name, column, type_name)?;
    }
    // Create the backing sequence for each SERIAL column before persisting its sentinel
    // default, so INSERT's `lookup_sequence` resolves.
    for (_, sql) in &mut plan.defaults {
        if let Some(wanted) = super::coldefault::serial_sequence(sql) {
            // A name another relation holds is not taken over: the sequence gets the first free
            // name with a number appended, and the column's default draws from it.
            let chosen = free_sequence_name(engine, txn, wanted)?;
            if chosen != wanted {
                *sql = super::coldefault::with_sequence(sql, &chosen);
            }
            let seq = chosen.as_str();
            let seq_def = nusadb_core::engine::SequenceDef {
                name: seq.to_owned(),
                start: 1,
                increment: 1,
                min_value: 1,
                max_value: i64::MAX,
                cycle: false,
            };
            create_sequence_named(engine, txn, &def.schema, &seq_def)?;
            // Mirror it so `information_schema.sequences` lists serial-backing sequences too.
            super::seqcatalog::record(engine, txn, &seq_def)?;
            // A by-default identity column is stored with a `SERIAL` sentinel, which every release
            // reads, and its sequence is recorded as an identity column's.
            if super::coldefault::identity_by_default_sequence(sql).is_some() {
                super::seqcatalog::record_identity(engine, txn, seq)?;
                *sql = super::coldefault::serial_default_sql(seq);
            } else {
                super::seqcatalog::forget_identity(engine, txn, seq)?;
            }
            super::object_schema::record(
                engine,
                txn,
                super::object_schema::SEQUENCE,
                seq,
                &def.schema,
            )?;
        }
    }
    // Each sequence a default names is bound now, by this session's rules, and stored qualified.
    for (column, sql) in &mut plan.defaults {
        let ty = def
            .columns
            .iter()
            .find(|c| c.name == *column)
            .map_or(ColumnType::BigInt, |c| c.ty);
        *sql = super::coldefault::bind_default_sequences(sql, ty, &def.schema, engine, txn)?;
    }
    // Persist column DEFAULTs / SERIAL sentinels in the SQL-layer catalog so INSERT can fill
    // an omitted column.
    super::coldefault::store_defaults(
        &super::coldefault::catalog_key(&def.schema, &def.name),
        &plan.defaults,
        engine,
        txn,
    )?;
    // Record who owns the new table. Without this the table would fall back to the "no recorded
    // owner" reading — owned by the bootstrap superuser — and the role that just created it would
    // be unable to read its own table. A grant left under the name by a table that is gone does
    // not pass to this one.
    let object = format!("{}.{}", def.schema, def.name);
    super::ownership::require_key_free(engine, txn, crate::ast::ObjectKind::Table, &object)?;
    crate::rbac::forget_grants_left_under(engine, txn, crate::ast::ObjectKind::Table, &object)?;
    crate::rbac::set_owner(
        engine,
        txn,
        crate::ast::ObjectKind::Table,
        &object,
        &super::session_ctx::current_user(),
    )?;
    copy_like_metadata(
        plan.like_source.as_deref(),
        plan.like_options,
        id,
        &def,
        engine,
        txn,
    )?;
    // Record the child→parent inheritance edges so a later query on a parent expands to this table.
    // A prior same-named table's edges are cleared on DROP, so there is nothing stale to purge here.
    // Both endpoints use the schema-qualified key (bare for `public`; the parents in `plan.inherits`
    // were qualified at analysis) so same-named tables across schemas keep separate edges.
    super::inheritance::record_inheritance(
        engine,
        txn,
        &crate::analyzer::qualified_display(&def.schema, &def.name),
        &plan.inherits,
    )?;
    // Partitioning: a `PARTITION BY` parent records its strategy + key; a `PARTITION OF` partition
    // validates + records its bound and joins the parent's inheritance set (so a query on the parent
    // expands over its partitions).
    if let Some(pb) = &plan.partition_by {
        let parts: Vec<super::partition::KeyPart> = pb
            .keys
            .iter()
            .map(|k| match k {
                ast::PartitionKey::Column(name) => super::partition::KeyPart::Column(name.clone()),
                ast::PartitionKey::Expression { sql, .. } => {
                    super::partition::KeyPart::Expression(sql.clone())
                },
            })
            .collect();
        super::partition::record_parent(
            engine,
            txn,
            &crate::analyzer::qualified_display(&def.schema, &def.name),
            &parts,
            pb.strategy,
        )?;
    }
    if let Some(part) = &plan.partition_of {
        register_partition(&def, part, engine, txn)?;
        copy_parent_column_metadata(&def, id, &part.parent_schema, &part.parent, engine, txn)?;
        propagate_parent_constraints(
            &def,
            id,
            &part.parent_schema,
            &part.parent,
            false,
            engine,
            txn,
        )?;
        // The partitioned table's indexes are built on the new partition.
        if let (Some(parent), Some(partition)) = (
            engine.lookup_table_as_of_in(txn, &part.parent_schema, &part.parent)?,
            engine.lookup_table_as_of_in(txn, &def.schema, &def.name)?,
        ) {
            super::partition_index::joined(&parent, &partition, engine, txn)?;
        }
    }
    Ok(ExecutionResult::Created(id))
}

/// Refuse attaching `partition` to `parent` when a column is generated in one and not in the
/// other (`42804`): a row written through the parent is built under the parent's rules, so the two
/// must agree on which columns are computed. A partition may compute a generated column from an
/// expression of its own, as in the reference engine; its rows, however written, use it.
fn check_attach_generated_columns(
    parent: &TableSchema,
    partition: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let generated_of = |table: &TableSchema| -> Result<HashMap<String, String>, Error> {
        Ok(super::coldefault::load_defaults(
            &super::coldefault::catalog_key(&table.schema, &table.name),
            engine,
            txn,
        )?
        .into_iter()
        .filter_map(|(column, sql)| {
            super::coldefault::generated_expr(&sql).map(|expr| (column, expr.to_owned()))
        })
        .collect())
    };
    let in_parent = generated_of(parent)?;
    let in_partition = generated_of(partition)?;
    for column in &parent.columns {
        let message = match (in_parent.get(&column.name), in_partition.get(&column.name)) {
            (Some(_), None) => "must be a generated column",
            (None, Some(_)) => "must not be a generated column",
            _ => continue,
        };
        return Err(Error::Coded {
            message: format!(
                "column \"{}\" in child table \"{}\" {message}",
                column.name, partition.name
            ),
            sqlstate: "42804", // datatype_mismatch
        });
    }
    Ok(())
}

/// Give a partition created by `CREATE TABLE ... PARTITION OF` everything its parent declares
/// about each column beyond the physical type: the defaults (a `SERIAL` or identity column shares
/// the parent's sequence, so the whole table draws one series), the generated-column expressions,
/// the enum and composite type tags, and the checks that come with a column's declared type (an
/// integer width, a `VARCHAR(n)` length, a domain's `CHECK`s). The partition then takes a row
/// written to it directly exactly as its parent takes one, and a write through the parent finds
/// the same rules on the leaf it lands in. A table that joins by `ATTACH PARTITION` keeps its own,
/// as in the reference engine.
fn copy_parent_column_metadata(
    def: &nusadb_core::TableDef,
    id: nusadb_core::TableId,
    parent_schema: &str,
    parent_name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(parent) = engine.lookup_table_as_of_in(txn, parent_schema, parent_name)? else {
        return Ok(());
    };
    let own_key = super::coldefault::catalog_key(&def.schema, &def.name);
    for (column, sql) in super::coldefault::load_defaults(
        &super::coldefault::catalog_key(&parent.schema, &parent.name),
        engine,
        txn,
    )? {
        super::coldefault::set_default(&own_key, &column, &sql, engine, txn)?;
    }
    for column in &parent.columns {
        if let Some(type_name) =
            super::lookup_enum_column(engine, txn, &parent.schema, &parent.name, &column.name)?
        {
            super::store_enum_column(
                engine,
                txn,
                &def.schema,
                &def.name,
                &column.name,
                &type_name,
            )?;
        }
        if let Some(type_name) =
            super::lookup_composite_column(engine, txn, &parent.schema, &parent.name, &column.name)?
        {
            super::store_composite_column(
                engine,
                txn,
                &def.schema,
                &def.name,
                &column.name,
                &type_name,
            )?;
        }
    }
    for c in engine.list_constraints_as_of(txn, parent.id)? {
        if c.kind == nusadb_core::ConstraintKind::Check
            && c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
            && let Some(expr) = &c.expr
        {
            engine.add_check_constraint(txn, id, &c.name, expr)?;
        }
    }
    Ok(())
}

/// Copy a partitioned parent's constraints onto a partition joining it (at `CREATE TABLE ...
/// PARTITION OF` or `ATTACH PARTITION`), or onto an existing partition when the parent gains one
/// (`ALTER TABLE parent ADD CONSTRAINT`): `PRIMARY KEY` / `UNIQUE`, `CHECK` and `FOREIGN KEY`. A
/// constraint on a partitioned table holds for every row, and its rows live in the partitions.
///
/// A `PRIMARY KEY` / `UNIQUE` that includes every partition-key column is enforced by each leaf's
/// copy alone; one that leaves a partition-key column out (of the parent or, when the partition is
/// itself partitioned, of the partition) is enforced across the partitions as well
/// (`global_unique`), from the same copies. A copy takes the partition's name prefix
/// (`orders_pkey` on parent `orders` becomes `orders_q1_pkey` on partition `orders_q1`; see
/// [`partition_constraint_name`]).
/// `validate` is set when the partition may already hold rows: they must satisfy the constraint
/// before it is declared. A partition that already declares an equivalent constraint keeps its own.
/// The synthetic type-range checks are not copied: each partition regenerates them from its own
/// columns.
#[allow(
    clippy::too_many_lines,
    reason = "one pass per constraint kind over the parent's keys, each validated, copied and timed"
)]
fn propagate_parent_constraints(
    def: &nusadb_core::TableDef,
    id: nusadb_core::TableId,
    parent_schema: &str,
    parent_name: &str,
    validate: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(parent) = engine.lookup_table_as_of_in(txn, parent_schema, parent_name)? else {
        return Ok(());
    };
    // The partition's rows are validated below: held (again, re-entrantly) and read fresh.
    let _fresh = validate.then(|| hold_fresh(id, engine, txn)).transpose()?;
    let existing = engine.list_constraints_as_of(txn, id)?;
    for c in engine.list_constraints_as_of(txn, parent.id)? {
        let primary = matches!(c.kind, nusadb_core::ConstraintKind::PrimaryKey);
        if !(primary || matches!(c.kind, nusadb_core::ConstraintKind::Unique)) {
            continue;
        }
        // A partition that is itself partitioned by a column the key leaves out spreads equal
        // keys over its own partitions: the key is enforced across them.
        let partition_schema = engine
            .lookup_table_as_of_in(txn, &def.schema, &def.name)?
            .ok_or_else(|| Error::TableNotFound {
                name: def.name.clone(),
            })?;
        let global = unique_is_global_on(
            &partition_schema,
            &c.name,
            &c.columns,
            c.nulls_not_distinct,
            engine,
            txn,
        )?;
        let already = existing.iter().any(|e| {
            e.kind == c.kind
                && e.columns == c.columns
                && e.nulls_not_distinct == c.nulls_not_distinct
        });
        if already {
            continue;
        }
        index_key::require_key_types(&partition_schema, &c.columns, &[])?;
        if global {
            super::global_unique::notice_created(&c.name, &def.name);
        }
        if validate {
            let schema = engine
                .lookup_table_as_of_in(txn, &def.schema, &def.name)?
                .ok_or_else(|| Error::TableNotFound {
                    name: def.name.clone(),
                })?;
            // A parent PRIMARY KEY lands on the attached table too, so its key columns must be
            // declared NOT NULL there — the reference engine's requirement and error class.
            if primary {
                for key_col in &c.columns {
                    if schema
                        .columns
                        .iter()
                        .any(|col| &col.name == key_col && col.nullable)
                    {
                        return Err(Error::Coded {
                            message: format!(
                                "column \"{key_col}\" in child table must be marked NOT NULL"
                            ),
                            sqlstate: "42804", // datatype_mismatch
                        });
                    }
                }
            }
            validate_add_unique_constraint(
                &schema,
                &c.columns,
                primary,
                c.nulls_not_distinct,
                engine,
                txn,
            )?;
        }
        let renamed = partition_constraint_name(
            &crate::analyzer::qualified_display(&def.schema, &def.name),
            &crate::analyzer::qualified_display(&parent.schema, &parent.name),
            &c.name,
        );
        let index = engine.add_unique_constraint(
            txn,
            id,
            &renamed,
            &c.columns,
            primary,
            c.nulls_not_distinct,
        )?;
        // The copy is checked when its parent's constraint is, and `SET CONSTRAINTS` naming the
        // parent's reaches it.
        let (deferral, origin) = super::deferred::declared(engine, txn, parent.id, &c.name)?;
        super::deferred::declare(
            engine,
            txn,
            super::deferred::Kind::Unique,
            id,
            &renamed,
            Some(&origin),
            deferral,
        )?;
        // Backfill the backing index with the partition's existing rows (ATTACH may bring a
        // populated table), exactly like ALTER TABLE ADD CONSTRAINT: the index is the uniqueness
        // probe's access path, so a pre-existing key it does not cover would let a later
        // duplicate insert sail past the probe. A fresh `PARTITION OF` table is empty, so the
        // scan is a no-op there.
        if let Some(schema) = engine.lookup_table_as_of_in(txn, &def.schema, &def.name)? {
            let backing = nusadb_core::engine::IndexDef {
                name: renamed,
                table: id,
                columns: c.columns.clone(),
                key_exprs: Vec::new(),
                predicate: None,
                include: Vec::new(),
                kind: nusadb_core::engine::IndexKind::BTree,
                unique: true,
            };
            if let Some(target) = dml::build_index_target(index, &schema, &backing) {
                for (tid, row) in scan_table(&schema, engine, txn)? {
                    dml::insert_into_indexes(
                        std::slice::from_ref(&target),
                        &row,
                        tid,
                        engine,
                        txn,
                    )?;
                }
            }
        }
    }
    propagate_parent_checks(def, id, &parent, validate, engine, txn)?;
    propagate_parent_foreign_keys(def, id, &parent, validate, engine, txn)
}

/// The name a partition's copy of its parent's constraint `name` takes: the parent's name prefix
/// replaced by the partition's (`orders_pkey` on `orders` → `orders_q1_pkey` on `orders_q1`), or
/// the partition's name prepended when the constraint does not start with the parent's. Both are
/// given as schema-qualified keys (bare in `public`), the base `CREATE TABLE` names constraints by,
/// so same-named partitions in two schemas do not collide.
fn partition_constraint_name(partition: &str, parent: &str, name: &str) -> String {
    name.strip_prefix(&format!("{parent}_")).map_or_else(
        || format!("{partition}_{name}"),
        |rest| format!("{partition}_{rest}"),
    )
}

/// Which kind of constraint [`declared_constraint_name`] traces.
#[derive(Clone, Copy)]
pub(super) enum CopiedConstraint {
    /// A `CHECK` constraint.
    Check,
    /// A `FOREIGN KEY` the table declares as the referencing side.
    ForeignKey,
}

/// The name a violation of `table`'s constraint `name` reports. A partition enforces each `CHECK`
/// and `FOREIGN KEY` of its partitioned parent through a copy named after the partition
/// ([`partition_constraint_name`]), but the constraint is the one the parent declares, so a
/// violation names it as declared: the copy is traced up the partition chain, through every level
/// whose copy it is, to the table that declared it. A constraint the table declares itself (or
/// one that only stands in for a parent's) keeps its own name. Read only when a violation is
/// reported, so a write that passes pays nothing.
pub(super) fn declared_constraint_name(
    table: &TableSchema,
    name: &str,
    kind: CopiedConstraint,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<String, Error> {
    const MAX_DEPTH: usize = 64;
    let mut declared = name.to_owned();
    if !super::partition::has_any(engine, txn)? {
        return Ok(declared);
    }
    let mut key = crate::analyzer::qualified_display(&table.schema, &table.name);
    for _ in 0..MAX_DEPTH {
        let Some(parent_key) = super::partition::partition_parent(engine, txn, &key)? else {
            break;
        };
        let (parent_schema, parent_name) = crate::analyzer::split_qualified(&parent_key);
        let Some(parent) = engine.lookup_table_as_of_in(
            txn,
            parent_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
            parent_name,
        )?
        else {
            break;
        };
        let names: Vec<String> = match kind {
            CopiedConstraint::Check => engine
                .list_constraints_as_of(txn, parent.id)?
                .into_iter()
                .filter(|c| c.kind == nusadb_core::ConstraintKind::Check)
                .map(|c| c.name)
                .collect(),
            CopiedConstraint::ForeignKey => engine
                .list_foreign_keys_as_of(txn, parent.id)?
                .into_iter()
                .filter(|fk| fk.child_table == parent.id)
                .map(|fk| fk.name)
                .collect(),
        };
        let Some(source) = names
            .into_iter()
            .find(|source| partition_constraint_name(&key, &parent_key, source) == declared)
        else {
            break;
        };
        declared = source;
        key = parent_key;
    }
    Ok(declared)
}

/// The `CHECK` half of [`propagate_parent_constraints`].
fn propagate_parent_checks(
    def: &nusadb_core::TableDef,
    id: nusadb_core::TableId,
    parent: &TableSchema,
    validate: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let existing = engine.list_constraints_as_of(txn, id)?;
    let partition_key = crate::analyzer::qualified_display(&def.schema, &def.name);
    let parent_key = crate::analyzer::qualified_display(&parent.schema, &parent.name);
    let schema = if validate {
        Some(
            engine
                .lookup_table_as_of_in(txn, &def.schema, &def.name)?
                .ok_or_else(|| Error::TableNotFound {
                    name: def.name.clone(),
                })?,
        )
    } else {
        None
    };
    for c in engine.list_constraints_as_of(txn, parent.id)? {
        if c.kind != nusadb_core::ConstraintKind::Check
            || c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
            || super::exclusion::is_exclusion(&c)
        {
            continue;
        }
        let Some(expr) = c.expr else { continue };
        if existing
            .iter()
            .any(|e| e.kind == nusadb_core::ConstraintKind::Check && e.expr.as_ref() == Some(&expr))
        {
            continue;
        }
        let renamed = partition_constraint_name(&partition_key, &parent_key, &c.name);
        if let Some(schema) = &schema {
            let sql = String::from_utf8(expr.clone()).map_err(|_| {
                nusadb_core::Error::ConstraintViolation(format!(
                    "check constraint \"{}\" has a corrupt (non-UTF-8) predicate",
                    c.name
                ))
            })?;
            let predicate =
                crate::analyzer::analyze_check_predicate(&sql, schema, &dml::EmptyCatalog)?;
            for row in &scan_rows(schema, engine, txn)? {
                if matches!(eval::eval(&predicate, row)?, ast::Value::Bool(false)) {
                    return Err(nusadb_core::Error::ConstraintViolation(format!(
                        "check constraint \"{}\" is violated by an existing row in \"{}\"",
                        c.name, def.name
                    ))
                    .into());
                }
            }
        }
        engine.add_check_constraint(txn, id, &renamed, &expr)?;
    }
    Ok(())
}

/// The `FOREIGN KEY` half of [`propagate_parent_constraints`]: the keys the parent declares as the
/// referencing side.
fn propagate_parent_foreign_keys(
    def: &nusadb_core::TableDef,
    id: nusadb_core::TableId,
    parent: &TableSchema,
    validate: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let existing = engine.list_foreign_keys_as_of(txn, id)?;
    for fk in engine.list_foreign_keys_as_of(txn, parent.id)? {
        if fk.child_table != parent.id {
            continue;
        }
        let already = existing.iter().any(|e| {
            e.child_table == id
                && e.child_columns == fk.child_columns
                && e.parent_table == fk.parent_table
                && e.parent_columns == fk.parent_columns
        });
        if already {
            continue;
        }
        let renamed = partition_constraint_name(
            &crate::analyzer::qualified_display(&def.schema, &def.name),
            &crate::analyzer::qualified_display(&parent.schema, &parent.name),
            &fk.name,
        );
        let (deferral, origin) = super::deferred::declared(engine, txn, parent.id, &fk.name)?;
        let fk_name = fk.name.clone();
        engine.add_foreign_key(
            txn,
            &nusadb_core::ForeignKeyDef {
                name: renamed.clone(),
                child_table: id,
                ..fk
            },
        )?;
        super::deferred::declare(
            engine,
            txn,
            super::deferred::Kind::ForeignKey,
            id,
            &renamed,
            Some(&origin),
            deferral,
        )?;
        super::fk_set_columns::copy(engine, txn, &fk_name, &renamed)?;
        if validate {
            let schema = engine
                .lookup_table_as_of_in(txn, &def.schema, &def.name)?
                .ok_or_else(|| Error::TableNotFound {
                    name: def.name.clone(),
                })?;
            let rows = scan_rows(&schema, engine, txn)?;
            dml::validate_fk_child_rows(&schema, &rows, engine, txn)?;
        }
    }
    Ok(())
}

/// Whether a `PRIMARY KEY` / `UNIQUE` over `columns` on `table` leaves out a partition-key column
/// of `table` (or `table` is partitioned by an expression): equal keys can then land in different
/// partitions, so the key is enforced across them (`global_unique`). Such a key is refused
/// (`0A000`) where its checks cannot run soundly.
fn unique_is_global_on(
    table: &TableSchema,
    name: &str,
    columns: &[String],
    nulls_not_distinct: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<bool, Error> {
    if !super::partition::has_any(engine, txn)? {
        return Ok(false);
    }
    let key = crate::analyzer::qualified_display(&table.schema, &table.name);
    let Some(parts) = super::partition::parent_key_parts(engine, txn, &key)? else {
        return Ok(false);
    };
    if super::global_unique::covers(&parts, columns) {
        return Ok(false);
    }
    super::global_unique::refuse_unsupported(table, name, columns, nulls_not_distinct)?;
    Ok(true)
}

/// The partitions below `table` (nearest first) as `(schema, name, direct parent key)`, the key
/// schema-qualified (bare in `public`).
fn partitions_below(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, String, String)>, Error> {
    let mut out = Vec::new();
    if !super::partition::has_any(engine, txn)? {
        return Ok(out);
    }
    let edges = super::partition::partition_edges(engine, txn)?;
    let mut level = vec![crate::analyzer::qualified_display(
        &table.schema,
        &table.name,
    )];
    while !level.is_empty() && out.len() <= edges.len() {
        let mut next = Vec::new();
        for above in &level {
            for (child, _) in edges.iter().filter(|(_, p)| p == above) {
                let (child_schema, child_name) = crate::analyzer::split_qualified(child);
                out.push((
                    child_schema
                        .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
                        .to_owned(),
                    child_name.to_owned(),
                    above.clone(),
                ));
                next.push(child.clone());
            }
        }
        level = next;
    }
    Ok(out)
}

/// Drop the partitions' copies of the constraint `name` being dropped from the partitioned table
/// `table`: a constraint on a partitioned table exists only as those copies' source.
fn drop_partition_copies(
    table: nusadb_core::TableId,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for (child_table, copy) in partition_copies(table, name, engine, txn)? {
        engine.drop_constraint(txn, child_table, &copy)?;
    }
    Ok(())
}

/// The copies the partitions below `table` hold of its constraint `name`, as `(partition, copy
/// name)`, top-down. Each level's copy is named after its own parent's.
pub(super) fn partition_copies(
    table: nusadb_core::TableId,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(nusadb_core::TableId, String)>, Error> {
    let mut out = Vec::new();
    let Some(schema) = schema_by_id(engine, txn, table)? else {
        return Ok(out);
    };
    let mut names: Vec<(String, String)> = vec![(
        crate::analyzer::qualified_display(&schema.schema, &schema.name),
        name.to_owned(),
    )];
    for (child_schema, child, parent) in partitions_below(&schema, engine, txn)? {
        let Some(parent_copy) = names
            .iter()
            .find(|(t, _)| *t == parent)
            .map(|(_, n)| n.clone())
        else {
            continue;
        };
        let child_key = crate::analyzer::qualified_display(&child_schema, &child);
        let copy = partition_constraint_name(&child_key, &parent, &parent_copy);
        if let Some(child_table) = engine.lookup_table_as_of_in(txn, &child_schema, &child)? {
            let has = engine
                .list_constraints_as_of(txn, child_table.id)?
                .iter()
                .any(|c| c.name == copy)
                || engine
                    .list_foreign_keys_as_of(txn, child_table.id)?
                    .iter()
                    .any(|fk| fk.name == copy && fk.child_table == child_table.id);
            if has {
                out.push((child_table.id, copy.clone()));
            }
        }
        names.push((child_key, copy));
    }
    Ok(out)
}

/// `ALTER TABLE t ALTER CONSTRAINT name [NOT] DEFERRABLE [INITIALLY ...]`: record the new timing
/// of a `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY` or `EXCLUDE` constraint of `table`, and of the
/// copies its partitions hold. The caller holds the table. A transaction that already queued keys
/// for it still checks them at its commit; the change governs the writes after it.
///
/// # Errors
/// `42704` for a constraint the table does not have, `42809` for a `CHECK` (which is never
/// deferrable).
fn alter_constraint(
    table: &TableSchema,
    name: &str,
    deferral: ast::Deferral,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let kind = if engine
        .list_foreign_keys_as_of(txn, table.id)?
        .iter()
        .any(|fk| fk.name == name && fk.child_table == table.id)
    {
        super::deferred::Kind::ForeignKey
    } else {
        match engine
            .list_constraints_as_of(txn, table.id)?
            .iter()
            .find(|c| c.name == name)
        {
            Some(c) if super::exclusion::is_exclusion(c) => super::deferred::Kind::Exclusion,
            Some(c)
                if matches!(
                    c.kind,
                    nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
                ) =>
            {
                super::deferred::Kind::Unique
            },
            Some(c) if !c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX) => {
                return Err(Error::Coded {
                    message: format!(
                        "constraint \"{name}\" of relation \"{}\" is a CHECK constraint, which \
                         cannot be deferrable",
                        table.name
                    ),
                    sqlstate: "42809", // wrong_object_type
                });
            },
            _ => {
                return Err(Error::ObjectNotFound(format!(
                    "constraint \"{name}\" of relation \"{}\" does not exist",
                    table.name
                )));
            },
        }
    };
    let (_, origin) = super::deferred::declared(engine, txn, table.id, name)?;
    let origin = (origin != name).then_some(origin);
    super::deferred::declare(
        engine,
        txn,
        kind,
        table.id,
        name,
        origin.as_deref(),
        deferral,
    )?;
    for (copy_table, copy) in partition_copies(table.id, name, engine, txn)? {
        lock_one_for_validation(copy_table, engine, txn)?;
        super::deferred::declare(
            engine,
            txn,
            kind,
            copy_table,
            &copy,
            Some(origin.as_deref().unwrap_or(name)),
            deferral,
        )?;
    }
    Ok(())
}

/// Refuse dropping, on a partition, the copy of a constraint its partitioned parent declares: the
/// parent's constraint holds for every partition (drop it on the parent instead).
fn refuse_dropping_inherited_constraint(
    table: nusadb_core::TableId,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    refuse_changing_inherited_constraint(table, name, InheritedChange::Drop, engine, txn)
}

/// What a statement tries to do to a partition's copy of its parent's constraint.
#[derive(Clone, Copy)]
enum InheritedChange {
    /// `DROP CONSTRAINT`.
    Drop,
    /// `ALTER CONSTRAINT`: the copy is checked when the parent's is, so its timing cannot
    /// diverge from the parent's.
    Alter,
}

/// Refuse a `change` to the constraint `name` of `table` when `table` is a partition and the
/// constraint is its copy of (or stands in for) one its partitioned parent declares.
fn refuse_changing_inherited_constraint(
    table: nusadb_core::TableId,
    name: &str,
    change: InheritedChange,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if !super::partition::has_any(engine, txn)? {
        return Ok(());
    }
    let Some(schema) = schema_by_id(engine, txn, table)? else {
        return Ok(());
    };
    let key = crate::analyzer::qualified_display(&schema.schema, &schema.name);
    let Some(parent_key) = super::partition::partition_parent(engine, txn, &key)? else {
        return Ok(());
    };
    let (parent_schema, parent_name) = crate::analyzer::split_qualified(&parent_key);
    let Some(parent) = engine.lookup_table_as_of_in(
        txn,
        parent_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
        parent_name,
    )?
    else {
        return Ok(());
    };
    let parent_key = crate::analyzer::qualified_display(&parent.schema, &parent.name);
    let parent_constraints = engine.list_constraints_as_of(txn, parent.id)?;
    let parent_fks: Vec<_> = engine
        .list_foreign_keys_as_of(txn, parent.id)?
        .into_iter()
        .filter(|fk| fk.child_table == parent.id)
        .collect();
    // The partition's copy of a parent constraint, by name.
    let copy = parent_constraints
        .iter()
        .map(|c| c.name.as_str())
        .chain(parent_fks.iter().map(|fk| fk.name.as_str()))
        .any(|parent_constraint| {
            partition_constraint_name(&key, &parent_key, parent_constraint) == name
        });
    // Or a constraint of the partition's own that stands in for one: the copy is not made when
    // the partition already declares the same rule, so this one is what enforces the parent's.
    let own = engine.list_constraints_as_of(txn, table)?;
    let standing_in = own.iter().filter(|c| c.name == name).any(|c| {
        parent_constraints.iter().any(|p| {
            p.kind == c.kind
                && match c.kind {
                    nusadb_core::ConstraintKind::Check => {
                        p.expr == c.expr && !p.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
                    },
                    _ => p.columns == c.columns && p.nulls_not_distinct == c.nulls_not_distinct,
                }
        })
    }) || engine
        .list_foreign_keys_as_of(txn, table)?
        .iter()
        .filter(|fk| fk.name == name && fk.child_table == table)
        .any(|fk| {
            parent_fks.iter().any(|p| {
                p.child_columns == fk.child_columns
                    && p.parent_table == fk.parent_table
                    && p.parent_columns == fk.parent_columns
            })
        });
    let inherited = copy || standing_in;
    if inherited {
        return Err(match change {
            InheritedChange::Drop => Error::Coded {
                message: format!(
                    "cannot drop inherited constraint \"{name}\" of relation \"{}\"; drop it \
                     on \"{}\" instead",
                    schema.name, parent.name
                ),
                sqlstate: "42P16", // invalid_table_definition
            },
            InheritedChange::Alter => Error::Coded {
                message: format!(
                    "cannot alter constraint \"{name}\" of relation \"{}\": it is inherited \
                     from partitioned table \"{}\"; alter the constraint on \"{}\" instead",
                    schema.name, parent.name, parent.name
                ),
                sqlstate: "42809", // wrong_object_type
            },
        });
    }
    Ok(())
}

/// Apply the constraints of the partitioned table `parent` to every partition below it, nearest
/// first, validating their rows: `ALTER TABLE parent ADD CONSTRAINT` on a table whose rows already
/// live in partitions.
fn propagate_to_existing_partitions(
    parent: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for (schema, name, above) in partitions_below(parent, engine, txn)? {
        let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name)? else {
            continue;
        };
        let def = TableDef {
            schema: table.schema.clone(),
            name: table.name.clone(),
            columns: table.columns.clone(),
        };
        let (above_schema, above_name) = crate::analyzer::split_qualified(&above);
        propagate_parent_constraints(
            &def,
            table.id,
            above_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
            above_name,
            true,
            engine,
            txn,
        )?;
    }
    Ok(())
}

/// Register a `PARTITION OF parent FOR VALUES ...` partition: the parent must be partitioned, the
/// bound's kind must match the parent's strategy, its values are coerced to the key column's type and
/// validated (range `lo < hi` + non-overlap; list values not already claimed; hash modulus/remainder
/// consistent), and the partition joins the parent's inheritance set so a query on the parent reads
/// its rows.
#[allow(
    clippy::too_many_lines,
    reason = "one cohesive per-strategy validation match (range/list/hash); splitting would scatter \
              the bound checks that belong together"
)]
fn register_partition(
    def: &TableDef,
    part: &crate::planner::PartitionOfPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    use std::cmp::Ordering;

    use crate::planner::PartitionBoundPlan;

    use super::partition::{self, PartitionBound};
    // Partition metadata is keyed by the schema-qualified name (bare = `public`) so same-named
    // tables across schemas keep separate partition sets.
    super::temp_schemas::require_partition_like_parent(
        engine,
        &def.schema,
        &part.parent_schema,
        &part.parent,
    )?;
    let parent_key = crate::analyzer::qualified_display(&part.parent_schema, &part.parent);
    let key_parts = partition::parent_key_parts(engine, txn, &parent_key)?.ok_or_else(|| {
        Error::InvalidStatement(format!(
            "table \"{}\" is not partitioned, so \"{}\" cannot be a partition of it",
            part.parent, def.name
        ))
    })?;
    let strategy = partition::parent_strategy(engine, txn, &parent_key)?.unwrap_or_default();
    // Resolve each key part's type against the new partition's (parent-derived) columns — the
    // table exists by now on both the CREATE and ATTACH paths, so an expression key analyzes
    // against its real schema.
    let part_schema = engine
        .lookup_table_as_of_in(txn, &def.schema, &def.name)?
        .ok_or_else(|| Error::TableNotFound {
            name: def.name.clone(),
        })?;
    let key_tys = match partition::compile_key_for_row(&key_parts, &part_schema)? {
        Some(slots) => partition::slot_types(&slots),
        None => return Err(internal_index(0)),
    };
    let mismatch = |want: &str| {
        Error::InvalidStatement(format!(
            "partition \"{}\" bound does not match parent \"{}\"'s {want} strategy",
            def.name, part.parent
        ))
    };
    let existing = partition::partitions_of(engine, txn, &parent_key, &key_tys)?;
    let bound = match &part.bound {
        PartitionBoundPlan::Range { from, to } => {
            if strategy != "range" {
                return Err(mismatch("non-range"));
            }
            if from.len() != key_tys.len() || to.len() != key_tys.len() {
                return Err(Error::InvalidStatement(format!(
                    "partition \"{}\" range bound needs one value per key column ({})",
                    def.name,
                    key_tys.len()
                )));
            }
            let cast_edges =
                |edges: &[crate::planner::RangeEdgePlan]| -> Result<Vec<partition::RangeEdge>, Error> {
                    edges
                        .iter()
                        .zip(&key_tys)
                        .map(|(e, ty)| {
                            Ok(match e {
                                crate::planner::RangeEdgePlan::Value(v) => partition::RangeEdge::Value(
                                    super::eval::cast_value(v.clone(), *ty)?,
                                ),
                                crate::planner::RangeEdgePlan::MinValue => partition::RangeEdge::Min,
                                crate::planner::RangeEdgePlan::MaxValue => partition::RangeEdge::Max,
                            })
                        })
                        .collect()
                };
            let lo = cast_edges(from)?;
            let hi = cast_edges(to)?;
            if partition::compare_edge_tuples(&lo, &hi) != Ordering::Less {
                // The reference engine's shape: an empty `[lo, hi)` is `42P17`.
                return Err(Error::Coded {
                    message: format!("empty range bound specified for partition \"{}\"", def.name),
                    sqlstate: "42P17", // invalid_object_definition
                });
            }
            for e in &existing {
                if let PartitionBound::Range { lo: elo, hi: ehi } = &e.bound {
                    let disjoint = partition::compare_edge_tuples(&hi, elo) != Ordering::Greater
                        || partition::compare_edge_tuples(&lo, ehi) != Ordering::Less;
                    if !disjoint {
                        return Err(overlap_err(&def.name, &e.table));
                    }
                }
            }
            PartitionBound::Range { lo, hi }
        },
        PartitionBoundPlan::List(values) => {
            if strategy != "list" {
                return Err(mismatch("non-list"));
            }
            let one = key_tys.first().copied().ok_or_else(|| internal_index(0))?;
            let coerced = values
                .iter()
                .map(|v| super::eval::cast_value(v.clone(), one))
                .collect::<Result<Vec<_>, _>>()?;
            for e in &existing {
                if let PartitionBound::List(evals) = &e.bound {
                    for v in &coerced {
                        if evals
                            .iter()
                            .any(|x| super::eval::compare(v, x) == Ordering::Equal)
                        {
                            return Err(overlap_err(&def.name, &e.table));
                        }
                    }
                }
            }
            PartitionBound::List(coerced)
        },
        PartitionBoundPlan::Hash { modulus, remainder } => {
            if strategy != "hash" {
                return Err(mismatch("non-hash"));
            }
            if *modulus == 0 || *remainder >= *modulus {
                return Err(Error::InvalidStatement(format!(
                    "partition \"{}\": hash MODULUS must be > 0 and REMAINDER must be < MODULUS",
                    def.name
                )));
            }
            for e in &existing {
                if let PartitionBound::Hash {
                    modulus: em,
                    remainder: er,
                } = &e.bound
                {
                    if em != modulus {
                        return Err(Error::InvalidStatement(format!(
                            "partition \"{}\": every hash partition of \"{}\" must share MODULUS {em}",
                            def.name, part.parent
                        )));
                    }
                    if er == remainder {
                        return Err(overlap_err(&def.name, &e.table));
                    }
                }
            }
            PartitionBound::Hash {
                modulus: *modulus,
                remainder: *remainder,
            }
        },
        PartitionBoundPlan::Default => {
            // A hash-partitioned parent has no catch-all — every key hashes to some partition.
            if strategy == "hash" {
                return Err(Error::InvalidStatement(format!(
                    "a DEFAULT partition is not allowed under the hash-partitioned parent \"{}\"",
                    part.parent
                )));
            }
            // At most one catch-all per parent.
            if existing.iter().any(|e| partition::is_default(&e.bound)) {
                return Err(Error::InvalidStatement(format!(
                    "partition \"{}\" conflicts with the existing default partition of \"{}\"",
                    def.name, part.parent
                )));
            }
            PartitionBound::Default
        },
    };
    let def_key = crate::analyzer::qualified_display(&def.schema, &def.name);
    partition::record_partition(engine, txn, &def_key, &parent_key, &key_tys, &bound)?;
    // The partition reads through the parent via the shared inheritance-expansion machinery. The
    // edge endpoints use the same schema-qualified keys.
    super::inheritance::record_inheritance(
        engine,
        txn,
        &def_key,
        std::slice::from_ref(&parent_key),
    )?;
    Ok(())
}

/// Confirm every existing row of a freshly-attached `partition` falls within the bound just recorded
/// for it — and, when the parent is itself a partition (sub-partitioning), within every ancestor's
/// bound — the `ATTACH PARTITION` analogue of the reference engine's partition-constraint scan. A row
/// whose key lies outside a bound errors with `23514`, and the rollback-aware DDL unwinds the attach.
/// Each bound is read back from the catalog so the exact recorded/coerced form is used. The depth cap
/// mirrors the routing backstop (DDL cannot create a cycle; a hand-edited catalog could).
fn validate_attach_rows(
    parent: &TableSchema,
    partition: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    const MAX_DEPTH: usize = 64;
    let rows = scan_rows(partition, engine, txn)?;
    // Walk upward: at each level `current` is the partition whose bound (under `level_parent`) the
    // rows must satisfy. Level 0 is the freshly-attached table itself. All partition metadata is
    // keyed by the schema-qualified name, so the walk stays in key space.
    let mut current = crate::analyzer::qualified_display(&partition.schema, &partition.name);
    let mut level_parent = crate::analyzer::qualified_display(&parent.schema, &parent.name);
    for _ in 0..MAX_DEPTH {
        let Some(key_parts) = super::partition::parent_key_parts(engine, txn, &level_parent)?
        else {
            return Ok(());
        };
        // Compile against the attached table (all levels share its columns).
        let Some(slots) = super::partition::compile_key_for_row(&key_parts, partition)? else {
            return Ok(());
        };
        let key_tys = super::partition::slot_types(&slots);
        let Some((_, bound)) = super::partition::partition_bound(engine, txn, &current, &key_tys)?
        else {
            return Ok(());
        };
        // A catch-all accepts a row only if no sibling's bound does; a normal partition accepts a
        // row that falls within its own bound.
        let siblings = if super::partition::is_default(&bound) {
            super::partition::partitions_of(engine, txn, &level_parent, &key_tys)?
        } else {
            Vec::new()
        };
        for row in &rows {
            let key = super::partition::key_of_row(&slots, row)?;
            let ok = if super::partition::is_default(&bound) {
                !siblings
                    .iter()
                    .any(|s| super::partition::accepts(&key, &s.bound, &key_tys))
            } else {
                super::partition::accepts(&key, &bound, &key_tys)
            };
            if !ok {
                return Err(Error::Coded {
                    message: format!(
                        "an existing row of \"{}\" does not fall within the bound for partition \
                         \"{}\"",
                        partition.name, current
                    ),
                    sqlstate: "23514",
                });
            }
        }
        // Ascend: the parent may itself be a partition whose bound also applies.
        match super::partition::partition_parent(engine, txn, &level_parent)? {
            Some(next) => {
                current = level_parent;
                level_parent = next;
            },
            None => return Ok(()),
        }
    }
    Err(Error::Internal(format!(
        "partition ancestry exceeded {MAX_DEPTH} levels above \"{}\" (cyclic partition metadata?)",
        partition.name
    )))
}

/// A "partition would overlap an existing one" error.
fn overlap_err(partition: &str, existing: &str) -> Error {
    Error::InvalidStatement(format!(
        "partition \"{partition}\" would overlap existing partition \"{existing}\""
    ))
}

/// For `CREATE TABLE ... (LIKE src [INCLUDING ...])`, copy `src`'s metadata onto the new table.
///
/// Always copied: `src`'s synthetic width / length checks — the analyzer already copied the
/// columns, but the declared width of a narrow integer or bounded string lives only in these
/// generated checks (every integer stores as i64), not in the runtime type, so without this the
/// copy would silently accept values the source rejects. The copied columns keep `src`'s names, so
/// each predicate is valid as-is, and the constraint names are per-table, so reusing them cannot
/// collide.
///
/// Per [`ast::LikeOptions`]: user `CHECK` constraints are copied (`CONSTRAINTS`), one the engine
/// named for the source renamed after the new table and one the user named keeping its name
/// ([`LikeNames::after_new_table`]); `PRIMARY KEY`, `UNIQUE` and `EXCLUDE` constraints
/// and secondary indexes are re-declared under names chosen for the new table ([`LikeNames`]),
/// never the source's, whatever the source is called now (`INDEXES`); column defaults are copied
/// per class: a plain `DEFAULT` and a
/// `SERIAL` sentinel under `DEFAULTS` (the serial keeps pointing at the SOURCE's sequence, exactly
/// like the reference engine), a `GENERATED ... AS IDENTITY` column under `IDENTITY` with a FRESH
/// backing sequence, and a `GENERATED ALWAYS AS (...) STORED` expression under `GENERATED` (it
/// references this table's own columns, so the text is valid verbatim).
#[allow(
    clippy::too_many_lines,
    reason = "one pass per LIKE option over the source's constraints, indexes and defaults"
)]
fn copy_like_metadata(
    like_source: Option<&str>,
    options: ast::LikeOptions,
    id: nusadb_core::TableId,
    def: &nusadb_core::TableDef,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(source) = like_source else {
        return Ok(());
    };
    let Some(src) = engine.lookup_table_as_of(txn, source)? else {
        return Ok(());
    };
    let mut names = LikeNames::new(def, engine, txn)?;
    let source_constraints = engine.list_constraints_as_of(txn, src.id)?;
    names.reserve_kept_checks(&source_constraints, &src, options.constraints);
    let mut backing = std::collections::HashSet::new();
    // The indexes the source's exclusion constraints own; the copied constraints make their own.
    let mut exclusion_indexes = std::collections::HashSet::new();
    // The exclusion constraints to copy, as the labels of their elements and their stored form,
    // registered (and named) after the indexes are copied.
    let mut exclusions: Vec<(Vec<String>, String)> = Vec::new();
    for c in source_constraints {
        if let Some(index) = c.index {
            backing.insert(index);
        }
        if let Some(index) = super::exclusion::owned_index(&c) {
            exclusion_indexes.insert(index);
        }
        match c.kind {
            // An exclusion constraint is index-backed, so it is copied with the indexes (like a
            // UNIQUE constraint), under the new table's name.
            nusadb_core::ConstraintKind::Check if super::exclusion::is_exclusion(&c) => {
                if options.indexes
                    && let Some(spec) = super::exclusion::stored_spec(&c)
                {
                    let decl = crate::parser::parse_exclusion_spec(spec)?;
                    let labels: Vec<String> = decl
                        .elements
                        .iter()
                        .map(|element| index_key_label(&element.expr))
                        .collect();
                    exclusions.push((labels, spec.to_owned()));
                }
            },
            nusadb_core::ConstraintKind::Check => {
                let synthetic = c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX);
                if (synthetic || options.constraints)
                    && let Some(bytes) = &c.expr
                {
                    let name = if synthetic {
                        c.name.clone()
                    } else {
                        names.after_new_table(&c.name, &src)
                    };
                    engine.add_check_constraint(txn, id, &name, bytes)?;
                    names.taken.insert(name);
                }
            },
            nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
                if options.indexes =>
            {
                index_key::require_key_types(&src, &c.columns, &[])?;
                let name = if c.kind == nusadb_core::ConstraintKind::PrimaryKey {
                    names.choose(&[], "pkey")?
                } else {
                    names.choose(&c.columns, "key")?
                };
                engine.add_unique_constraint(
                    txn,
                    id,
                    &name,
                    &c.columns,
                    c.kind == nusadb_core::ConstraintKind::PrimaryKey,
                    c.nulls_not_distinct,
                )?;
            },
            // FOREIGN KEYs are never copied by LIKE (the reference engine's rule).
            _ => {},
        }
    }
    if options.indexes {
        for index in engine.list_indexes_as_of(txn, src.id)? {
            // Constraint-backing indexes were re-created by the PK/UNIQUE/EXCLUDE declarations
            // above.
            if exclusion_indexes.contains(&index.name)
                || engine
                    .lookup_table_index(index.table, &index.name)?
                    .is_some_and(|iid| backing.contains(&iid))
            {
                continue;
            }
            index_key::require_key_types(&src, &index.columns, &index.key_exprs)?;
            let labels: Vec<String> = if index.key_exprs.is_empty() {
                index.columns.clone()
            } else {
                index
                    .key_exprs
                    .iter()
                    .map(|sql| {
                        crate::parser::parse_expression(sql)
                            .map_or_else(|_| "expr".to_owned(), |expr| index_key_label(&expr))
                    })
                    .collect()
            };
            let name = names.choose(&labels, "idx")?;
            engine.create_index(
                txn,
                &nusadb_core::engine::IndexDef {
                    name,
                    table: id,
                    ..index
                },
            )?;
        }
    }
    if !exclusions.is_empty() {
        let schema = reread_table_by_id(id, def, engine, txn)?;
        for (labels, spec) in &exclusions {
            let name = names.choose(labels, "excl")?;
            super::exclusion::register(&schema, &name, spec, engine, txn)?;
        }
    }
    if options.defaults || options.identity || options.generated {
        let src_key = super::coldefault::catalog_key(&src.schema, &src.name);
        let new_key = super::coldefault::catalog_key(&def.schema, &def.name);
        for (column, sql) in super::coldefault::load_defaults(&src_key, engine, txn)? {
            let always = super::coldefault::identity_always_sequence(&sql).is_some();
            let by_default = match super::coldefault::serial_prefixed_sequence(&sql) {
                Some(seq) => super::seqcatalog::is_identity(engine, txn, seq)?,
                None => super::coldefault::identity_by_default_sequence(&sql).is_some(),
            };
            if always || by_default {
                // An identity column is copied only under INCLUDING IDENTITY, with a fresh
                // sequence of its own: the reference engine never shares an identity sequence, and
                // INCLUDING DEFAULTS does not copy it, since an identity is not a default.
                if options.identity {
                    // Named in the new table's schema, as a SERIAL column of it would be.
                    let fresh = free_sequence_name(
                        engine,
                        txn,
                        &super::coldefault::sequence_name(
                            &super::coldefault::catalog_key(&def.schema, &def.name),
                            &column,
                        ),
                    )?;
                    let seq_def = nusadb_core::engine::SequenceDef {
                        name: fresh.clone(),
                        start: 1,
                        increment: 1,
                        min_value: 1,
                        max_value: i64::MAX,
                        cycle: false,
                    };
                    create_sequence_named(engine, txn, &def.schema, &seq_def)?;
                    super::seqcatalog::record(engine, txn, &seq_def)?;
                    super::object_schema::record(
                        engine,
                        txn,
                        super::object_schema::SEQUENCE,
                        &fresh,
                        &def.schema,
                    )?;
                    let copied = if always {
                        super::coldefault::identity_always_default_sql(&fresh)
                    } else {
                        super::seqcatalog::record_identity(engine, txn, &fresh)?;
                        super::coldefault::serial_default_sql(&fresh)
                    };
                    super::coldefault::set_default(&new_key, &column, &copied, engine, txn)?;
                }
            } else if super::coldefault::generated_expr(&sql).is_some() {
                // `GENERATED ALWAYS AS (...) STORED`: the expression references this table's own
                // columns (same names), so the stored text is valid verbatim.
                if options.generated {
                    super::coldefault::set_default(&new_key, &column, &sql, engine, txn)?;
                }
            } else if options.defaults {
                // A plain DEFAULT, or a SERIAL sentinel: the serial's default keeps drawing from the
                // SOURCE table's sequence, the reference engine's documented INCLUDING DEFAULTS
                // behavior, with the inserting role's privileges on it.
                super::coldefault::set_default(&new_key, &column, &sql, engine, txn)?;
            }
        }
    }
    Ok(())
}

/// The names a `CREATE TABLE ... (LIKE src INCLUDING ...)` gives the indexes and the index-backed
/// constraints it copies, chosen for the new table as the reference engine chooses them:
/// `<table>_pkey`, `<table>_<columns>_key`, `<table>_<columns>_idx` and `<table>_<columns>_excl`,
/// with a number after the label (`<table>_pkey1`, `_pkey2`, ...) when the name is taken by an
/// index or constraint already. `<table>` is the base `CREATE TABLE` gives its own constraints
/// (schema-qualified outside the default schema), and `<columns>` the key's columns joined by `_`,
/// an expression standing for its function's name, or `expr` ([`index_key_label`]). Names are not
/// shortened, as no identifier is.
struct LikeNames<'a> {
    /// The base the names start with.
    base: String,
    /// The names this table has been given so far.
    taken: std::collections::HashSet<String>,
    engine: &'a dyn StorageEngine,
}

impl<'a> LikeNames<'a> {
    /// The chooser for the table `def` being created.
    fn new(
        def: &nusadb_core::TableDef,
        engine: &'a dyn StorageEngine,
        txn: TxnId,
    ) -> Result<Self, Error> {
        let table = engine.lookup_table_as_of_in(txn, &def.schema, &def.name)?;
        let mut taken = std::collections::HashSet::new();
        if let Some(table) = table {
            for c in engine.list_constraints_as_of(txn, table.id)? {
                taken.insert(c.name);
            }
        }
        Ok(Self {
            base: crate::analyzer::qualified_display(&def.schema, &def.name),
            taken,
            engine,
        })
    }

    /// Take, before any name is chosen, the name of every `CHECK` constraint of `src` that the copy
    /// keeps: an engine width check, and, when `user_checks` are copied, every check the user named
    /// ([`Self::after_new_table`]). A name chosen for the new table then never takes one of them,
    /// whatever order the source lists its constraints in.
    fn reserve_kept_checks(
        &mut self,
        constraints: &[nusadb_core::Constraint],
        src: &TableSchema,
        user_checks: bool,
    ) {
        for c in constraints {
            if c.kind != nusadb_core::ConstraintKind::Check
                || c.expr.is_none()
                || super::exclusion::is_exclusion(c)
            {
                continue;
            }
            let width_check = c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX);
            if width_check || (user_checks && generated_check_rest(&c.name, src).is_none()) {
                self.taken.insert(c.name.clone());
            }
        }
    }

    /// The name for a copied `CHECK` constraint of `src` named `name`: one of the shape the engine
    /// gives a check it names itself (`<src>_check`, `<src>_check<N>`) is named after the new table
    /// instead, with a number added when the name is taken, by this table or by a name the copy
    /// keeps; any other name is the user's own and is kept, whatever it starts with. Now taken.
    fn after_new_table(&mut self, name: &str, src: &TableSchema) -> String {
        let Some(rest) = generated_check_rest(name, src) else {
            return name.to_owned();
        };
        let stem = format!("{}_{rest}", self.base);
        let mut candidate = stem.clone();
        let mut pass = 0u32;
        while self.taken.contains(&candidate) {
            pass += 1;
            candidate = format!("{stem}{pass}");
        }
        self.taken.insert(candidate.clone());
        candidate
    }

    /// A free name for a key over `labels` with the suffix `label`, now taken.
    fn choose(&mut self, labels: &[String], label: &str) -> Result<String, Error> {
        let mut parts = Vec::with_capacity(labels.len());
        for name in labels {
            // A label repeated within one key is told apart by a number, as the reference does.
            let mut part = name.clone();
            let mut n = 0;
            while parts.contains(&part) {
                n += 1;
                part = format!("{name}{n}");
            }
            parts.push(part);
        }
        let stem = if parts.is_empty() {
            self.base.clone()
        } else {
            format!("{}_{}", self.base, parts.join("_"))
        };
        let mut pass = 0u32;
        loop {
            let candidate = if pass == 0 {
                format!("{stem}_{label}")
            } else {
                format!("{stem}_{label}{pass}")
            };
            if !self.taken.contains(&candidate) && self.engine.lookup_index(&candidate)?.is_none() {
                self.taken.insert(candidate.clone());
                return Ok(candidate);
            }
            pass += 1;
        }
    }
}

/// What follows `<src>_` in `name`, the name of a `CHECK` constraint of `src`, when the name has the
/// shape the engine gives a check it names itself ([`is_generated_check_suffix`]); `None` for a name
/// the user chose.
fn generated_check_rest<'n>(name: &'n str, src: &TableSchema) -> Option<&'n str> {
    let source = format!(
        "{}_",
        crate::analyzer::qualified_display(&src.schema, &src.name)
    );
    name.strip_prefix(&source)
        .filter(|rest| is_generated_check_suffix(rest))
}

/// Whether `rest`, what follows `<table>_` in a `CHECK` constraint's name, is the part the engine
/// writes when it names a check itself: `check`, then the number that tells it from the table's
/// other checks, if any.
fn is_generated_check_suffix(rest: &str) -> bool {
    rest.strip_prefix("check")
        .is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()))
}

/// The word an index key stands for in a name chosen for it: a column's name, the name of the
/// function an expression calls (through any cast), or `expr` for any other expression.
fn index_key_label(expr: &ast::Expr) -> String {
    match expr {
        ast::Expr::Column(name) | ast::Expr::FunctionCall { name, .. } => name.clone(),
        ast::Expr::QualifiedColumn { column, .. } => column.clone(),
        ast::Expr::ScalarFunction { func, .. } => func.name().to_owned(),
        ast::Expr::Aggregate { func, .. } => func.name().to_owned(),
        ast::Expr::Cast { expr, .. } => index_key_label(expr),
        _ => "expr".to_owned(),
    }
}

/// `ALTER TABLE … RENAME TO` is refused while an object that can only find the table by re-reading
/// its own SQL text would be left pointing at the old name — the shape `RENAME COLUMN` uses. The
/// catalogs keyed by a structured `(schema, table)` pair are not judged here: their rows travel with
/// the rename. What blocks is a view, materialized view, function, procedure, policy predicate or
/// trigger body that spells the table's name, an incrementally maintained view built on it, a
/// vector index declared on it, partition or inheritance metadata naming it, and a row-security
/// marker recorded before namespaces were, which covers every schema's table of this name and so
/// cannot be moved for one of them.
///
/// A text names the table when it qualifies the name with the table's schema, or spells the name
/// without a schema and could resolve it to this table: any table of a permanent schema, but a
/// session's temporary table only from a policy or trigger of that same schema. No other stored
/// definition is written over a temporary table (a materialized view over one is refused, and a
/// view or routine reads whatever its reader's names resolve to), so a view over `public.t` does not
/// hold up the rename of a session's own temporary `t`, nor one that names `app.t` the rename of
/// `public.t`.
///
/// `view` is the catalog key of the relation when it is a plain view, renamed by `ALTER VIEW`: the
/// same texts hold it up, its own definition aside, and so does a materialized view recorded as
/// reading it; the checks that only a table can meet are left out.
pub(super) fn refuse_relation_rename_with_dependents(
    schema: &str,
    old: &str,
    view: Option<&str>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let refuse = |what: &str, name: &str| {
        if let Some(view) = view {
            return Error::DependentObjects(format!(
                "cannot rename view \"{view}\": {what} \"{name}\" refers to it by name and would \
                 stop resolving; drop it, rename the view, then declare it again"
            ));
        }
        Error::DependentObjects(format!(
            "cannot rename table \"{old}\": {what} \"{name}\" refers to it by name and would stop \
             resolving; drop it, rename the table, then declare it again"
        ))
    };
    // The caller holds the table exclusively; a definition over it committed since this
    // transaction's snapshot (a materialized view, whose creation held the table shared) is read
    // too, so the two never both commit.
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    let display = crate::analyzer::qualified_display(schema, old);
    let temporary = super::temp_schemas::is_temporary(engine, schema);
    // `home`: the schema the definition belongs to, when it lives with a table (a policy or a
    // trigger); an unqualified name in it may mean a temporary table of that schema.
    let names = |sql: &str, home: Option<&str>| {
        let (qualified_here, unqualified) = sql_mentions_table(sql, schema, old);
        qualified_here || (unqualified && (!temporary || home == Some(schema)))
    };
    let mentions = |sql: &str| names(sql, None);
    if view.is_none() && super::covered_by_unrecorded_namespace(engine, txn, old)? {
        return Err(Error::DependentObjects(format!(
            "cannot rename table \"{old}\": its row-security marker was recorded without a \
             namespace and covers every schema's table of this name; disable and re-enable row \
             level security on it first"
        )));
    }
    for (catalog, what) in [
        (VIEW_CATALOG, "view"),
        (MATVIEW_CATALOG, "materialized view"),
    ] {
        for row in scan_text_catalog(engine, txn, catalog, &[2])? {
            if let [name, def] = row.as_slice()
                && !(catalog == VIEW_CATALOG && view == Some(name.as_str()))
                && mentions(def)
            {
                return Err(refuse(what, name));
            }
        }
    }
    for (what, name, body) in routine_bodies(engine, txn)? {
        if mentions(&body) {
            return Err(refuse(what, &name));
        }
    }
    // A predicate or body that spells the table's name breaks whether the policy or trigger is on
    // this table (its row moves, its text does not) or on another.
    for row in scan_text_catalog(engine, txn, POLICY_CATALOG, &[8, 7])? {
        if let [_, name, _, _, using, check, rest @ ..] = row.as_slice() {
            let home = rest.get(1).map(String::as_str);
            if names(using, home) || names(check, home) {
                return Err(refuse("policy", name));
            }
        }
    }
    for row in scan_text_catalog(engine, txn, super::trigger::TRIGGER_CATALOG, &[9, 8, 7])? {
        if let [name, _, _, _, _, when, action, rest @ ..] = row.as_slice() {
            let home = rest.get(1).map(String::as_str);
            if names(when, home) || names(action, home) {
                return Err(refuse("trigger", name));
            }
        }
    }
    if let Some(view) = view {
        let read = super::matview_tables::Read::View(view);
        if let Some(reader) = super::matview_tables::dependents(engine, txn, read)?
            .into_iter()
            .next()
        {
            return Err(refuse("materialized view", &reader.name));
        }
        return Ok(());
    }
    for index in super::list_vector_indexes(engine, txn)? {
        if index.schema == schema && index.table == old {
            return Err(refuse("vector index", &index.name));
        }
    }
    if let Some(table) = engine.lookup_table_as_of_in(txn, schema, old)?
        && super::ivm::has_views_for_base(engine, txn, &table)?
    {
        return Err(Error::DependentObjects(format!(
            "cannot rename table \"{old}\": a materialized view is incrementally maintained from \
             it and would stop following it; drop the view, rename the table, then declare it again"
        )));
    }
    for row in scan_text_catalog(engine, txn, super::partition::PARTITION_CATALOG, &[5])? {
        if let [role, table, aux, ..] = row.as_slice()
            && (table == &display || (role == "part" && aux == &display))
        {
            return Err(refuse("partition metadata", table));
        }
    }
    for row in scan_text_catalog(engine, txn, super::inheritance::INHERITANCE_CATALOG, &[3])? {
        if let [child, parent, _] = row.as_slice()
            && (child == &display || parent == &display)
        {
            return Err(refuse("inheritance link", child));
        }
    }
    Ok(())
}

/// Refuse to rename a column that an object outside the table's own catalog reads by name.
///
/// The table's own indexes and constraints, foreign keys on either side, generated expressions,
/// defaults, column grants and type tags are carried across to the new name by the rename itself.
/// What remains is SQL text kept elsewhere and re-analyzed later: a view, materialized view,
/// policy, trigger, function or procedure. Its text is not rewritten, so the rename is refused
/// and the error names what is in the way.
///
/// # Errors
/// [`Error::DependentObjects`] naming the first dependent found.
fn refuse_rename_with_dependents(
    table: &TableSchema,
    column: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if let Some((what, name)) =
        super::column_deps::first_dependent_naming(table, column, engine, txn)?
    {
        return Err(Error::DependentObjects(format!(
            "cannot rename column \"{column}\" of \"{}\": {what} \"{name}\" refers to it by name \
             and would stop resolving; drop it, rename the column, then declare it again",
            table.name
        )));
    }
    Ok(())
}

/// The engine's synthetic type-check constraints whose predicate names `column`, as
/// `(constraint name, predicate SQL)`. These are the width / length checks the engine generates for a
/// typed column (`INT` range, `VARCHAR`/`CHAR` length); their predicate references the column by name,
/// so `ALTER TABLE ... RENAME COLUMN` collects them here to drop and re-add rewritten for the new
/// name — they cannot be regenerated from the runtime type, since the declared width is stored only in
/// the predicate.
fn synthetic_type_checks_on_column(
    table: &TableSchema,
    column: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, String)>, Error> {
    let mut out = Vec::new();
    for c in engine.list_constraints_as_of(txn, table.id)? {
        if !c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX) {
            continue;
        }
        if let Some(bytes) = &c.expr
            && let Ok(sql) = std::str::from_utf8(bytes)
            && sql_mentions_column(sql, column)
        {
            out.push((c.name.clone(), sql.to_owned()));
        }
    }
    Ok(out)
}

/// Every function and procedure body, as `(kind, name, body)`. The function catalog's rows are
/// `(name, param_count, param_names, body, language, return_type)`, with older rows stopping after
/// `body` or `language`, and the oldest being `(name, param_count, body)`; the procedure catalog's
/// are `(name, in_param_count, out_params, param_names, body)`, older ones lacking `param_names`.
pub(super) fn routine_bodies(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(&'static str, String, String)>, Error> {
    let mut out = Vec::new();
    for row in scan_text_catalog(
        engine,
        txn,
        super::function::FUNCTION_CATALOG,
        &[6, 5, 4, 3],
    )? {
        let body = if row.len() == 3 {
            row.get(2)
        } else {
            row.get(3)
        };
        if let (Some(name), Some(body)) = (row.first(), body) {
            out.push(("function", name.clone(), body.clone()));
        }
    }
    for row in scan_text_catalog(engine, txn, super::procedure::PROCEDURE_CATALOG, &[5, 4])? {
        if let (Some(name), Some(body)) = (row.first(), row.last()) {
            out.push(("procedure", name.clone(), body.clone()));
        }
    }
    Ok(out)
}

/// Scan an engine-scoped all-`TEXT` system catalog, yielding each row's columns as strings. A
/// catalog that was never created yields nothing. `widths` lists the accepted column counts,
/// current first, so a catalog with a legacy narrower layout still decodes; a row that decodes at
/// no accepted width is reported rather than skipped — skipping would silently disarm a guard.
pub(super) fn scan_text_catalog(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
    widths: &[usize],
) -> Result<Vec<Vec<String>>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let schemas: Vec<Vec<ColumnType>> = widths.iter().map(|&w| vec![ColumnType::Text; w]).collect();
    let malformed = || Error::Coded {
        message: format!(
            "system catalog {catalog} holds a row this build cannot decode; the statement is \
             refused rather than judged against a partial catalog"
        ),
        sqlstate: crate::error::INTERNAL_ERROR,
    };
    let mut scan = engine.scan(txn, cat.id)?;
    'rows: while let Some((_, bytes)) = scan.try_next()? {
        for schema in &schemas {
            if let Ok(row) = row::decode(&bytes, schema) {
                let mut cols = Vec::with_capacity(row.len());
                for value in row {
                    match value {
                        ast::Value::Text(s) => cols.push(s),
                        _ => return Err(malformed()),
                    }
                }
                out.push(cols);
                continue 'rows;
            }
        }
        return Err(malformed());
    }
    Ok(out)
}

/// Every row of the system catalog `catalog` visible to `txn`, as stored, or none when the catalog
/// has never been written to.
///
/// # Errors
/// Propagates the engine's lookup and scan errors.
pub(super) fn scan_catalog_tuples(
    engine: &dyn StorageEngine,
    txn: TxnId,
    catalog: &str,
) -> Result<Vec<nusadb_core::engine::SharedTuple>, Error> {
    let Some(cat) = engine.lookup_table_as_of(txn, catalog)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = engine.scan(txn, cat.id)?;
    while let Some((_, bytes)) = scan.try_next()? {
        out.push(bytes);
    }
    Ok(out)
}

/// The first column of a stored row of the text catalog `catalog`, read in place: the name the row
/// is about.
///
/// # Errors
/// A row whose first column is not a present text value, which no catalog this build writes holds:
/// the statement is refused rather than judged against a partial catalog, as
/// [`scan_text_catalog`] refuses it.
pub(super) fn catalog_key<'a>(tuple: &'a [u8], catalog: &str) -> Result<&'a str, Error> {
    row::leading_text(tuple).ok_or_else(|| Error::Coded {
        message: format!(
            "system catalog {catalog} holds a row this build cannot decode; the statement is \
             refused rather than judged against a partial catalog"
        ),
        sqlstate: crate::error::INTERNAL_ERROR,
    })
}

/// Whether a stored SQL fragment refers to `column` as a whole identifier, rather than as part of a
/// longer name.
///
/// The comparison ignores case: a predicate is kept as the text it was written in, while a column
/// name is folded, so `CHECK (B > 0)` refers to column `b`. Missing that would let the rename
/// through and leave the table unwritable, which is the whole thing being prevented — so this errs
/// toward matching, and a name that merely appears inside a string literal blocks the rename too.
pub(super) fn sql_mentions_column(sql: &str, column: &str) -> bool {
    let is_part = |c: char| c.is_alphanumeric() || c == '_';
    // Fold the full character set, not just ASCII: the identifier boundary test is Unicode-aware,
    // so a non-ASCII name stored in another capitalisation would otherwise slip through — a miss
    // here is the unsafe direction.
    let (sql, column) = (sql.to_lowercase(), column.to_lowercase());
    let mut from = 0;
    while let Some(offset) = sql[from..].find(&column) {
        let at = from + offset;
        let end = at + column.len();
        let before = sql[..at].chars().next_back();
        let after = sql[end..].chars().next();
        if !before.is_some_and(is_part) && !after.is_some_and(is_part) {
            return true;
        }
        // Resume past the whole identifier this sat inside, so a longer name starting with the
        // column (`bb` for `b`) cannot match on its own tail.
        from = end + sql[end..].find(|c| !is_part(c)).unwrap_or(sql.len() - end);
    }
    false
}

/// How `sql` spells the table `table` of `schema`: whether it qualifies the name with that schema
/// (`schema.table`, either part quoted or not), and whether it spells the name without a schema.
/// Matched on whole identifiers, folded, and erring toward a match as [`sql_mentions_column`] does.
pub(super) fn sql_mentions_table(sql: &str, schema: &str, table: &str) -> (bool, bool) {
    let is_part = |c: char| c.is_alphanumeric() || c == '_';
    let (sql, schema, table) = (
        sql.to_lowercase(),
        schema.to_lowercase(),
        table.to_lowercase(),
    );
    let (mut qualified, mut unqualified) = (false, false);
    let mut from = 0;
    while let Some(offset) = sql[from..].find(&table) {
        let at = from + offset;
        let end = at + table.len();
        let before = sql[..at].chars().next_back();
        let after = sql[end..].chars().next();
        if !before.is_some_and(is_part) && !after.is_some_and(is_part) {
            // Step back over a closing quote of this name, then look for the dot of a qualifier.
            let head = sql[..at].strip_suffix('"').unwrap_or(&sql[..at]);
            let head = head.trim_end();
            match head.strip_suffix('.') {
                Some(rest) => {
                    let rest = rest.trim_end();
                    let rest = rest.strip_suffix('"').unwrap_or(rest);
                    let start = rest
                        .char_indices()
                        .rev()
                        .find(|&(_, c)| !is_part(c))
                        .map_or(0, |(i, c)| i + c.len_utf8());
                    if rest[start..] == schema || rest.ends_with(&format!("\"{schema}")) {
                        qualified = true;
                    }
                },
                None => unqualified = true,
            }
        }
        from = end + sql[end..].find(|c| !is_part(c)).unwrap_or(sql.len() - end);
    }
    (qualified, unqualified)
}

/// Resolve the table a foreign key points at.
///
/// The name is tried whole first, so every target that resolved before resolves to the same table —
/// a key already pointing at the default schema keeps pointing there, and a table whose own name
/// contains a dot is still found. Only a name that would otherwise have been reported missing takes
/// the two further steps: read a qualifier out of it, then look in the referencing table's own
/// schema, so a table can reference a sibling without repeating the schema they share.
fn resolve_parent_table(
    child_schema: &str,
    parent: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<TableSchema, Error> {
    let parent = resolve_parent_table_named(child_schema, parent, engine, txn)?;
    super::temp_schemas::check_reference_target(engine, txn, child_schema, &parent.schema)?;
    Ok(parent)
}

/// [`resolve_parent_table`], before the parent's schema is checked.
fn resolve_parent_table_named(
    child_schema: &str,
    parent: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<TableSchema, Error> {
    if let Some(t) = engine.lookup_table_as_of(txn, parent)? {
        return Ok(t);
    }
    if let Some((schema, name)) = parent.split_once('.')
        && let Some(t) = engine.lookup_table_as_of_in(txn, schema, name)?
    {
        return Ok(t);
    }
    engine
        .lookup_table_as_of_in(txn, child_schema, parent)?
        .ok_or_else(|| Error::TableNotFound {
            name: parent.to_owned(),
        })
}

/// Register one `FOREIGN KEY` on child table `child_id` (shared by CREATE TABLE and
/// ALTER TABLE ADD CONSTRAINT). Resolves the parent table against the live catalog and declares the
/// constraint — the engine validates the parent has a `PRIMARY KEY`. v1 references the parent's
/// `PRIMARY KEY` only: an explicit `REFERENCES parent(cols)` that is not exactly the parent's PK, or
/// any arity mismatch, is rejected (silently redirecting to the PK would mis-enforce). This does NOT
/// validate existing child rows — `ALTER TABLE ADD` does that separately.
pub(super) fn register_foreign_key(
    child_id: nusadb_core::TableId,
    child_schema: &str,
    fk: &crate::planner::ForeignKeySpec,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let parent = resolve_parent_table(child_schema, &fk.parent_table, engine, txn)?;
    super::temp_schemas::require_reference_like_table(engine, child_schema, &parent.schema)?;
    // A partitioned table holds no rows of its own (they live in its partitions), and the key's
    // checks read the referenced table itself: refuse rather than reject every reference.
    if super::partition::has_any(engine, txn)?
        && super::partition::parent_key_parts(
            engine,
            txn,
            &crate::analyzer::qualified_display(&parent.schema, &parent.name),
        )?
        .is_some()
    {
        return Err(Error::Unsupported(format!(
            "foreign key \"{}\" references the partitioned table \"{}\"; a foreign key can \
             reference one of its partitions, not the partitioned table itself",
            fk.name, parent.name
        )));
    }
    let parent_constraints = engine.list_constraints_as_of(txn, parent.id)?;
    // The referenced parent columns: an explicit `REFERENCES parent (cols)` list, else the parent's
    // PRIMARY KEY (the unqualified `REFERENCES parent` form).
    let parent_columns: Vec<String> = if fk.referred_columns.is_empty() {
        parent_constraints
            .iter()
            .find(|c| matches!(c.kind, nusadb_core::ConstraintKind::PrimaryKey))
            .map(|c| c.columns.clone())
            .unwrap_or_default()
    } else {
        fk.referred_columns.clone()
    };
    if parent_columns.is_empty() {
        return Err(Error::InvalidStatement(format!(
            "foreign key \"{}\" references \"{}\", which has no PRIMARY KEY; name the referenced \
             UNIQUE columns explicitly with REFERENCES \"{}\" (columns)",
            fk.name, fk.parent_table, fk.parent_table
        )));
    }
    // The referenced columns must form a PRIMARY KEY or UNIQUE constraint on the parent (a FK may
    // reference a non-PK UNIQUE key, not only the PRIMARY KEY).
    let references_unique_key = parent_constraints.iter().any(|c| {
        matches!(
            c.kind,
            nusadb_core::ConstraintKind::PrimaryKey | nusadb_core::ConstraintKind::Unique
        ) && c.columns == parent_columns
    });
    if !references_unique_key {
        return Err(Error::InvalidStatement(format!(
            "foreign key \"{}\" references columns of \"{}\" that are not a PRIMARY KEY or UNIQUE \
             constraint",
            fk.name, fk.parent_table
        )));
    }
    if fk.columns.len() != parent_columns.len() {
        return Err(Error::InvalidStatement(format!(
            "foreign key \"{}\" column count does not match the referenced key of \"{}\"",
            fk.name, fk.parent_table
        )));
    }
    engine.add_foreign_key(
        txn,
        &nusadb_core::ForeignKeyDef {
            name: fk.name.clone(),
            child_table: child_id,
            child_columns: fk.columns.clone(),
            parent_table: parent.id,
            parent_columns,
            on_delete: fk.on_delete,
            on_update: fk.on_update,
        },
    )?;
    super::deferred::declare(
        engine,
        txn,
        super::deferred::Kind::ForeignKey,
        child_id,
        &fk.name,
        None,
        fk.deferral,
    )?;
    super::fk_set_columns::declare(engine, txn, &fk.name, &fk.on_delete_set_columns)?;
    Ok(())
}

pub(super) fn run_drop_table(
    plan: &DropTablePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    drop_table_with(plan, engine, txn, false)
}

/// [`run_drop_table`], skipping the ownership and grant cleanup of the table itself when
/// `rbac_cleared` (the caller removed them for many tables in one pass). The tables dropped with
/// it (partitions, inheritance children) are always cleaned in full.
#[allow(
    clippy::too_many_lines,
    reason = "one teardown sequence: dependents, foreign keys, indexes, the table, its catalog rows"
)]
fn drop_table_with(
    plan: &DropTablePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    rbac_cleared: bool,
) -> Result<ExecutionResult, Error> {
    match engine.lookup_table_as_of_in(txn, &plan.schema, &plan.table)? {
        // A materialized view's backing table goes only with the view: dropped on its own, it would
        // leave the definition behind under a name no statement could free again. The record says
        // through its index whether the table can be one, so the definitions are read only for a
        // table it records as a view's, or when there is no record.
        Some(found)
            if super::matview_tables::records_as_view(engine, txn, found.id)? != Some(false)
                && super::is_materialized_view(engine, txn, &plan.schema, &plan.table)? =>
        {
            return Err(Error::WrongObjectType(format!(
                "\"{}\" is not a table; use DROP MATERIALIZED VIEW to remove a materialized view",
                plan.table
            )));
        },
        Some(schema) => {
            // Child tables (partitions and INHERITS children), checked before any teardown so a
            // refusal is a no-op. Dropping a *partitioned* parent drops its partitions with it —
            // they exist only as parts of the parent (the reference engine does the same without
            // CASCADE). An *INHERITS* parent still refuses a plain drop (the children are
            // independent tables that would be orphaned); `CASCADE` drops them, transitively.
            let table_key = crate::analyzer::qualified_display(&plan.schema, &plan.table);
            let children = super::inheritance::direct_children(engine, txn, &table_key)?;
            // Every table below it, at any depth, each once and after the tables below it: the drop
            // takes them all with it.
            let below = if children.is_empty() {
                Vec::new()
            } else {
                super::inheritance::descendants_deepest_first(engine, txn, &table_key)?
            };
            // Held before what depends on them is read: a materialized view being created over
            // one of them holds it shared until it commits, and then is read below.
            engine.lock_table(
                txn,
                schema.id,
                nusadb_core::engine::TableLockMode::AccessExclusive,
            )?;
            super::refuse_if_dropped_since_read(engine, txn, &plan.schema, &plan.table, schema.id)?;
            for table in &below {
                let (table_schema, table_name) = crate::analyzer::split_qualified(table);
                if let Some(found) = engine.lookup_table_as_of_in(
                    txn,
                    table_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
                    table_name,
                )? {
                    engine.lock_table(
                        txn,
                        found.id,
                        nusadb_core::engine::TableLockMode::AccessExclusive,
                    )?;
                }
            }
            // A routine, or a policy or a trigger of another table, reading the table or one of
            // the tables or views that go with it refuses the drop; CASCADE drops the policies and
            // triggers.
            let mut below_ids = Vec::with_capacity(below.len());
            for table in &below {
                let (table_schema, table_name) = crate::analyzer::split_qualified(table);
                if let Some(found) = engine.lookup_table_as_of_in(
                    txn,
                    table_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
                    table_name,
                )? {
                    below_ids.push(found.id);
                }
            }
            super::drop_deps::drop_definitions_over(
                engine,
                txn,
                super::column_deps::Dropped::Table(schema.id, &plan.schema, &plan.table),
                &below_ids,
                &format!("table \"{}\"", plan.table),
                plan.cascade,
            )?;
            // A materialized view reading the table, or without CASCADE one of the tables the
            // drop takes with it, refuses the drop; CASCADE drops the view first.
            if !plan.cascade {
                for table in &below {
                    let (table_schema, table_name) = crate::analyzer::split_qualified(table);
                    let table_schema = table_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA);
                    if let Some(found) =
                        engine.lookup_table_as_of_in(txn, table_schema, table_name)?
                    {
                        super::drop_dependent_materialized_views(
                            engine,
                            txn,
                            super::matview_tables::Read::Table(found.id),
                            &format!("table \"{}\" with its table \"{table_name}\"", plan.table),
                            false,
                        )?;
                    }
                }
            }
            super::drop_dependent_materialized_views(
                engine,
                txn,
                super::matview_tables::Read::Table(schema.id),
                &format!("table \"{}\"", plan.table),
                plan.cascade,
            )?;
            // So does a plain view that reads one of them; CASCADE drops it.
            if !plan.cascade {
                for table in &below {
                    let (table_schema, table_name) = crate::analyzer::split_qualified(table);
                    let table_schema = table_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA);
                    if let Some(found) =
                        engine.lookup_table_as_of_in(txn, table_schema, table_name)?
                    {
                        super::drop_dependent_views(
                            engine,
                            txn,
                            super::column_deps::Dropped::Table(found.id, table_schema, table_name),
                            &format!("table \"{}\" with its table \"{table_name}\"", plan.table),
                            false,
                        )?;
                    }
                }
            }
            super::drop_dependent_views(
                engine,
                txn,
                super::column_deps::Dropped::Table(schema.id, &plan.schema, &plan.table),
                &format!("table \"{}\"", plan.table),
                plan.cascade,
            )?;
            if !children.is_empty() {
                let is_partitioned_parent =
                    super::partition::parent_key_columns(engine, txn, &table_key)?.is_some();
                if !is_partitioned_parent && !plan.cascade {
                    return Err(Error::DependentObjects(format!(
                        "cannot drop table \"{}\": {} table(s) inherit from it (drop them first or \
                         use DROP ... CASCADE)",
                        plan.table,
                        children.len()
                    )));
                }
                // The deepest first, so each table's own drop finds no child left to take, and the
                // drops never nest, however deep the tables are. Each is dropped with CASCADE,
                // which takes the materialized views reading it (without CASCADE there are none, as
                // checked above). The edge key is schema-qualified (bare = `public`); a stale edge
                // may name a table that no longer exists, which `if_exists` skips.
                for table in &below {
                    let (table_schema, table_name) = crate::analyzer::split_qualified(table);
                    run_drop_table(
                        &DropTablePlan {
                            schema: table_schema
                                .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
                                .to_owned(),
                            table: table_name.to_owned(),
                            if_exists: true,
                            cascade: true,
                        },
                        engine,
                        txn,
                    )?;
                }
            }
            // RESTRICT: refuse to drop a table that another table's FOREIGN KEY references,
            // so the FK is not left silently dangling (standard SQL rejects this without CASCADE). A
            // self-referencing FK (child == parent) does not block — it drops with the table.
            // CASCADE drops those referencing constraints instead — the standard's
            // semantics: the dependent CONSTRAINT goes, never the child table or its rows.
            let table_fks = engine.list_foreign_keys_as_of(txn, schema.id)?;
            for fk in &table_fks {
                if fk.parent_table == schema.id && fk.child_table != schema.id {
                    if plan.cascade {
                        engine.drop_constraint(txn, fk.child_table, &fk.name)?;
                        super::deferred::forget_constraint(engine, txn, fk.child_table, &fk.name)?;
                        super::fk_set_columns::forget(engine, txn, &fk.name)?;
                        if let Some(child) = engine.lookup_table_by_id_as_of(txn, fk.child_table)? {
                            super::comment::forget(
                                engine,
                                txn,
                                &super::comment::constraint_key(
                                    &child.schema,
                                    &child.name,
                                    &fk.name,
                                ),
                            )?;
                        }
                        continue;
                    }
                    return Err(Error::DependentObjects(format!(
                        "cannot drop table \"{}\": foreign key \"{}\" on another table depends on it",
                        plan.table, fk.name
                    )));
                }
            }
            // Drop the table's own foreign keys first (those it declares, including a self-referencing
            // one). This frees their child-side index and, crucially, removes the FK record before the
            // constraint loop below drops the PRIMARY KEY / UNIQUE it references — otherwise the
            // DROP CONSTRAINT FK-RESTRICT guard would (wrongly) block this table's own teardown.
            for fk in &table_fks {
                if fk.child_table == schema.id {
                    engine.drop_constraint(txn, schema.id, &fk.name)?;
                    super::fk_set_columns::forget(engine, txn, &fk.name)?;
                }
            }
            // Drop the table's indexes and constraints so the global index/constraint namespace is
            // freed: otherwise a later same-named table fails to recreate its PRIMARY KEY
            // ("index `<t>_pkey` already exists"), breaking idempotent migrations / redeploys. A
            // PRIMARY KEY/UNIQUE/FK constraint's drop also drops its backing index, so only the
            // *secondary* (non-backing) indexes are dropped directly here — avoiding a double drop.
            super::index_defs::forget_table(engine, txn, schema.id)?;
            let constraints = engine.list_constraints_as_of(txn, schema.id)?;
            let backing: std::collections::HashSet<_> =
                constraints.iter().filter_map(|c| c.index).collect();
            for def in engine.list_indexes(schema.id)? {
                if let Some(id) = engine.lookup_table_index(def.table, &def.name)?
                    && !backing.contains(&id)
                {
                    engine.drop_index(txn, id)?;
                    super::partition_index::forget(engine, txn, &def.name)?;
                }
            }
            for constraint in &constraints {
                engine.drop_constraint(txn, schema.id, &constraint.name)?;
            }
            engine.drop_table(txn, schema.id)?;
            super::deferred::forget_table(engine, txn, schema.id)?;
            // Drop the table's column DEFAULTs and the backing sequence of each SERIAL / identity
            // column no other table's default still draws from, so a later same-named table
            // starts clean. The default catalog is keyed by the schema-qualified name so a
            // non-public table's defaults are isolated.
            let default_key = super::coldefault::catalog_key(&plan.schema, &plan.table);
            super::coldefault::drop_defaults_and_sequences(&default_key, engine, txn)?;
            // Drop any `USING hnsw` vector index declared on the table, which
            // lives in the SQL-layer catalog rather than the engine's index namespace.
            super::delete_vector_indexes_for_table(engine, txn, &plan.schema, &plan.table)?;
            // A materialized view maintained from the table stops following it; it keeps its rows,
            // and a later table of the same name never feeds it.
            super::ivm::forget_base(engine, txn, schema.id)?;
            // Scrub the table's per-column composite-type rows so a later same-named table cannot
            // inherit them (a non-composite column would otherwise be mis-tagged as composite).
            super::delete_composite_columns_for_table(engine, txn, &plan.schema, &plan.table)?;
            // Same for per-column enum rows, so a later same-named table's non-enum column of the
            // same name is not mis-tagged as an enum.
            super::delete_enum_columns_for_table(engine, txn, &plan.schema, &plan.table)?;
            // Cascade-drop the table's row-level-security policies and its RLS-enabled marker (
            // ): otherwise they orphan the catalog, and a later same-named table cannot
            // re-create a policy of the same name ("policy already exists").
            super::delete_policies_for_table(engine, txn, &plan.schema, &plan.table)?;
            super::set_table_rls(engine, txn, &plan.schema, &plan.table, false)?;
            super::set_table_rls_force(engine, txn, &plan.schema, &plan.table, false)?;
            // Triggers were not cascaded at all, so their rows outlived the table and a later
            // same-named one inherited them.
            super::trigger::delete_triggers_for_table(engine, txn, &plan.schema, &plan.table)?;
            // The comments on the table and on everything that belonged to it.
            super::comment::forget_table(engine, txn, &plan.schema, &plan.table)?;
            // Ownership and grants go with the table. Leaving them behind would hand a later table
            // that reused the name the old one's permissions.
            if !rbac_cleared {
                let owned = format!("{}.{}", plan.schema, plan.table);
                crate::rbac::clear_owner(engine, txn, crate::ast::ObjectKind::Table, &owned)?;
                crate::rbac::delete_grants_on(engine, txn, crate::ast::ObjectKind::Table, &owned)?;
            }
            // Remove this table's inheritance edges (as a child of its own parents) so a later
            // same-named table does not inherit stale parent links. Edges are keyed by the
            // schema-qualified name (`table_key`, computed above).
            super::inheritance::remove_edges_for(engine, txn, &table_key)?;
            // Same for any partition metadata (parent key or partition bound).
            super::partition::remove_for(engine, txn, &table_key)?;
        },
        None => skip_missing(plan.if_exists, &format!("table \"{}\"", plan.table), || {
            Error::TableNotFound {
                name: crate::analyzer::qualified_display(&plan.schema, &plan.table),
            }
        })?,
    }
    Ok(ExecutionResult::Dropped)
}

/// Take `table`, and every partition below it at any depth, exclusively before any of their
/// existing rows are validated for a new constraint, a column change or a partition bound: the
/// validation reads committed rows only, so another transaction's unfinished write could otherwise
/// commit a row that breaks what was just validated. All of them are taken before any row is read,
/// since the rows of a partitioned table are its partitions' rows. A running writer refuses it with
/// the no-wait `40001`, a prepared transaction with `55006`. The returned guard keeps the reads
/// fresh ([`FreshReads`]) for as long as the statement validates.
fn lock_for_validation<'e>(
    table: &TableSchema,
    engine: &'e dyn StorageEngine,
    txn: TxnId,
) -> Result<FreshReads<'e>, Error> {
    lock_one_for_validation(table.id, engine, txn)?;
    for (schema, name, _) in partitions_below(table, engine, txn)? {
        if let Some(partition) = engine.lookup_table_as_of_in(txn, &schema, &name)? {
            lock_one_for_validation(partition.id, engine, txn)?;
        }
    }
    fresh_reads(engine, txn)
}

/// While it lives, `txn` reads the latest committed rows plus its own writes, not its statement
/// snapshot (see [`StorageEngine::begin_fresh_reads`]). Taken once a DDL statement holds its
/// exclusive locks: the snapshot predates them, so a writer that committed in between, which the
/// lock no longer conflicts with, would be missing from the rows the statement validates, rewrites
/// or indexes.
pub(super) struct FreshReads<'e> {
    engine: &'e dyn StorageEngine,
    txn: TxnId,
}

impl Drop for FreshReads<'_> {
    fn drop(&mut self) {
        let _ = self.engine.end_fresh_reads(self.txn);
    }
}

/// [`lock_one_for_validation`] then [`fresh_reads`]: one table held and read fresh.
pub(super) fn hold_fresh(
    table: nusadb_core::TableId,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<FreshReads<'_>, Error> {
    lock_one_for_validation(table, engine, txn)?;
    fresh_reads(engine, txn)
}

/// Start [`FreshReads`] for `txn`. The caller holds the locks of every table it will read.
fn fresh_reads(engine: &dyn StorageEngine, txn: TxnId) -> Result<FreshReads<'_>, Error> {
    engine.begin_fresh_reads(txn)?;
    Ok(FreshReads { engine, txn })
}

/// The exclusive lock [`lock_for_validation`] takes on one table.
fn lock_one_for_validation(
    table: nusadb_core::TableId,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    engine
        .lock_table(
            txn,
            table,
            nusadb_core::engine::TableLockMode::AccessExclusive,
        )
        .map_err(Into::into)
}

/// The `IF EXISTS` outcome for an object that is not there: its notice (`what` names it) when
/// `if_exists`, else the error `missing` builds.
fn skip_missing(if_exists: bool, what: &str, missing: impl FnOnce() -> Error) -> Result<(), Error> {
    if !if_exists {
        return Err(missing());
    }
    crate::notice::skipped_missing(what);
    Ok(())
}

// === CREATE / DROP SCHEMA =========================================

pub(super) fn run_create_schema(
    plan: &CreateSchemaPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    super::ambiguous_keys::refuse_dotted_name("schema", None, &plan.name)?;
    // `IF NOT EXISTS` makes a pre-existing schema a no-op; otherwise a duplicate is refused. The
    // default schema always exists.
    if plan.name == nusadb_core::PUBLIC_SCHEMA || engine.lookup_schema(&plan.name)?.is_some() {
        // A schema another transaction is still creating or dropping holds its name exclusively,
        // and may yet roll back: that is a conflict to retry (`40001`), not a schema that exists.
        if plan.name != nusadb_core::PUBLIC_SCHEMA {
            super::lock_schema(
                engine,
                txn,
                &plan.name,
                nusadb_core::engine::RowLockMode::Shared,
            )?;
        }
        if plan.if_not_exists {
            crate::notice::skipped_existing("42P06", &format!("schema \"{}\"", plan.name));
            return Ok(ExecutionResult::SchemaCreated);
        }
        return Err(Error::Coded {
            message: format!("schema \"{}\" already exists", plan.name),
            sqlstate: "42P06",
        });
    }
    // Held until the schema commits, so nothing is created in it by a transaction that would
    // outlive a rollback of this one. A name already taken is left for the engine to refuse.
    if engine.lookup_schema(&plan.name)?.is_none() {
        super::claim_schema_exclusively(engine, txn, &plan.name)?;
    }
    engine.create_schema(txn, &plan.name)?;
    // Own the schema under its creator so its owner (not only a superuser) can later drop it. A
    // grant left under the name by a schema that is gone does not pass to this one.
    crate::rbac::forget_grants_left_under(engine, txn, crate::ast::ObjectKind::Schema, &plan.name)?;
    crate::rbac::set_owner(
        engine,
        txn,
        crate::ast::ObjectKind::Schema,
        &plan.name,
        &super::session_ctx::current_user(),
    )?;
    Ok(ExecutionResult::SchemaCreated)
}

pub(super) fn run_drop_schema(
    plan: &DropSchemaPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    match engine.lookup_schema(&plan.name)? {
        Some(id) => drop_schema_with(engine, txn, &plan.name, id, plan.cascade)?,
        None => skip_missing(plan.if_exists, &format!("schema \"{}\"", plan.name), || {
            Error::SchemaNotFound {
                name: plan.name.clone(),
            }
        })?,
    }
    Ok(ExecutionResult::SchemaDropped)
}

/// Drop the schema `name` and everything in it, as `DROP SCHEMA name CASCADE` does.
///
/// Runs inside `txn`. A schema that does not exist is a no-op. This is also how a session's
/// temporary schema is torn down when the session ends.
///
/// # Errors
/// Propagates storage errors and the errors dropping a member raises (a concurrent writer's
/// `40001`, say); the caller rolls `txn` back, which restores everything.
pub fn drop_schema_cascade(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<(), Error> {
    engine
        .lookup_schema(name)?
        .map_or(Ok(()), |id| drop_schema_with(engine, txn, name, id, true))
}

/// Drop the temporary schema `name` in a transaction of its own, as a session ends.
///
/// A no-op when it does not exist. A temporary table's foreign key into a permanent table is
/// dropped with it, and that takes the permanent table's lock without waiting; a writer holding it
/// refuses the drop with `40001`, so the teardown is retried with a growing pause, for about four
/// seconds in all, before it gives up and reports the error. A temporary schema that still could
/// not be dropped is never written to disk, so it is gone after the next restart.
///
/// # Errors
/// The last attempt's error; its transaction is rolled back, so nothing changed.
pub fn drop_temp_schema(engine: &dyn StorageEngine, name: &str) -> Result<(), Error> {
    super::temp_schemas::as_server_work(|| drop_temp_schema_now(engine, name))
}

/// [`drop_temp_schema`], run as the server's own work.
fn drop_temp_schema_now(engine: &dyn StorageEngine, name: &str) -> Result<(), Error> {
    const ATTEMPTS: u32 = 20;
    let mut attempt = 0;
    loop {
        attempt += 1;
        if engine.lookup_schema(name)?.is_none() {
            super::temp_schemas::note_gone(engine, name);
            return Ok(());
        }
        let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
        let dropped = drop_schema_cascade(engine, txn, name)
            .and_then(|()| super::temp_leftovers::forget_sequences(engine, txn, name));
        let result = match dropped {
            Ok(()) => super::deferred::commit(engine, txn),
            Err(e) => {
                let _ = super::deferred::rollback(engine, txn);
                Err(e)
            },
        };
        match result {
            Err(e) if e.sqlstate() == "40001" && attempt < ATTEMPTS => {
                let pause = (25 * u64::from(attempt)).min(250);
                std::thread::sleep(std::time::Duration::from_millis(pause));
            },
            Ok(()) => {
                super::temp_schemas::note_gone(engine, name);
                return Ok(());
            },
            other => return other,
        }
    }
}

/// A view or sequence filed under a schema that does not exist (see [`orphaned_schema_objects`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanedSchemaObject {
    /// `VIEW` or `SEQUENCE`: the keyword its `DROP` takes.
    pub kind: &'static str,
    /// Its catalog key, `schema.name`, which is also what its `DROP` takes.
    pub name: String,
}

/// The name of the temporary schema of the session numbered `id`.
///
/// It is `nusadb_temp_<id>`, unless a schema of that name exists. A session's temporary schema
/// never outlives the server process, and live sessions are numbered apart, so such a schema is one
/// an earlier release let a user create under the reserved prefix. The session then takes
/// `nusadb_temp_<id>_<n>` with the first `n` that names no schema, so its temporary tables never
/// land in that schema, its unqualified names never resolve there, and its end never drops it. A
/// name the catalogs still keep entries under, which the database's open left in place (see
/// [`purge_dead_temporary_schemas`](super::purge_dead_temporary_schemas)), is passed over the same
/// way, so a session never finds what another left there. A name the engine cannot look up counts
/// as taken.
#[must_use]
pub fn session_temp_schema_name(engine: &dyn StorageEngine, id: impl std::fmt::Display) -> String {
    let base = format!("{}{id}", crate::TEMP_SCHEMA_PREFIX);
    let free = |name: &str| {
        matches!(engine.lookup_schema(name), Ok(None))
            && !super::temp_leftovers::is_held(engine, name)
    };
    if free(&base) {
        return base;
    }
    (1..=1024)
        .map(|n| format!("{base}_{n}"))
        .find(|name| free(name))
        .unwrap_or(base)
}

/// The schemas whose names start with the reserved prefix [`crate::RESERVED_SCHEMA_PREFIX`].
///
/// A session's temporary schema is one, but none outlives the server process, so as a database
/// opens every schema listed is one an earlier release let a user create under the prefix. Its
/// tables stay readable and writable, but one named like a temporary schema takes no new objects
/// (only its session creates in a temporary schema), and none of them can be created again.
///
/// # Errors
/// Propagates storage errors.
pub fn reserved_prefix_schemas(engine: &dyn StorageEngine) -> Result<Vec<String>, Error> {
    let mut names: Vec<String> = engine
        .list_schemas()?
        .into_iter()
        .map(|(_, name)| name)
        .filter(|name| name.starts_with(crate::RESERVED_SCHEMA_PREFIX))
        .collect();
    names.sort();
    Ok(names)
}

/// The views and sequences filed under a schema that does not exist.
///
/// An earlier release's `DROP SCHEMA ... CASCADE` dropped a schema's tables and left its views and
/// standalone sequences behind, so re-creating the schema found their names taken. They are
/// reported, never dropped: a view or sequence of the default schema may itself be named with a
/// dot (`CREATE VIEW "a.b"`), and an earlier release recorded nothing that tells its key apart from
/// one left behind in a dropped schema `a`. An object whose schema is recorded as the default one
/// is never reported. Each is removed with `DROP VIEW` / `DROP SEQUENCE` and the reported name. This reads
/// the view and sequence catalogs only, so it is cheap enough to run as a database opens.
///
/// # Errors
/// Propagates storage errors.
pub fn orphaned_schema_objects(
    engine: &dyn StorageEngine,
) -> Result<Vec<OrphanedSchemaObject>, Error> {
    let txn = engine.begin(nusadb_core::IsolationLevel::default())?;
    let result = (|| -> Result<Vec<OrphanedSchemaObject>, Error> {
        let live: std::collections::HashSet<String> = engine
            .list_schemas()?
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        let attributed = super::object_schema::load(engine, txn)?;
        // A recorded schema is the object's own; a dotted key with none (an earlier release's)
        // is reported when no schema that exists is spelled before one of its dots. A schema's
        // name may hold a dot itself (an earlier release accepted `nusadb_temp_1.x`), so the key
        // `nusadb_temp_1.x.t_id_seq` is that schema's, whether or not `nusadb_temp_1` exists.
        let orphaned = |kind: &str, key: &str| {
            super::object_schema::schema_of(&attributed, kind, key).map_or_else(
                || {
                    key.contains('.')
                        && !live.iter().any(|schema| {
                            key.strip_prefix(schema.as_str())
                                .is_some_and(|rest| rest.starts_with('.'))
                        })
                },
                |schema| schema != nusadb_core::PUBLIC_SCHEMA && !live.contains(schema),
            )
        };
        let mut views = Vec::new();
        if let Some(cat) = engine.lookup_table_as_of(txn, super::VIEW_CATALOG)? {
            let mut scan = engine.scan(txn, cat.id)?;
            while let Some((_, bytes)) = scan.try_next()? {
                let row = row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?;
                if let Some(ast::Value::Text(name)) = row.first()
                    && orphaned(super::object_schema::VIEW, name)
                {
                    views.push(name.clone());
                }
            }
        }
        views.sort();
        views.dedup();
        let mut sequences: Vec<String> = super::seqcatalog::list(engine, txn)?
            .into_iter()
            .map(|def| def.name)
            .filter(|name| orphaned(super::object_schema::SEQUENCE, name))
            .collect();
        sequences.sort();
        sequences.dedup();
        Ok(views
            .into_iter()
            .map(|name| OrphanedSchemaObject { kind: "VIEW", name })
            .chain(sequences.into_iter().map(|name| OrphanedSchemaObject {
                kind: "SEQUENCE",
                name,
            }))
            .collect())
    })();
    // Read-only: ending the transaction either way changes nothing.
    let _ = super::deferred::rollback(engine, txn);
    result
}

/// The objects filed under one schema, by the names their own `DROP` takes.
struct SchemaMembers {
    /// Table names, unqualified.
    tables: Vec<String>,
    /// View keys (`schema.view`).
    views: Vec<String>,
    /// Sequence keys (`schema.sequence`).
    sequences: Vec<String>,
    /// Function names, unqualified.
    functions: Vec<String>,
    /// Procedure names, unqualified.
    procedures: Vec<String>,
    /// Materialized view keys (`schema.view`); their backing tables are not among `tables`.
    matviews: Vec<String>,
    /// Enum and composite type keys (`schema.type`).
    types: Vec<String>,
    /// Domain keys (`schema.domain`).
    domains: Vec<String>,
}

impl SchemaMembers {
    const fn is_empty(&self) -> bool {
        self.tables.is_empty()
            && self.views.is_empty()
            && self.sequences.is_empty()
            && self.functions.is_empty()
            && self.procedures.is_empty()
            && self.matviews.is_empty()
            && self.types.is_empty()
            && self.domains.is_empty()
    }

    /// `3 table(s), 1 view(s)`, naming only the kinds present.
    fn describe(&self) -> String {
        [
            (self.tables.len(), "table(s)"),
            (self.matviews.len(), "materialized view(s)"),
            (self.views.len(), "view(s)"),
            (self.sequences.len(), "sequence(s)"),
            (self.functions.len(), "function(s)"),
            (self.procedures.len(), "procedure(s)"),
            (self.types.len(), "type(s)"),
            (self.domains.len(), "domain(s)"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, kind)| format!("{n} {kind}"))
        .collect::<Vec<_>>()
        .join(", ")
    }
}

/// What `schema` holds under `txn`'s snapshot.
///
/// A view or sequence is a member when its recorded schema is `schema` (see
/// [`super::object_schema`]); the dot in its key is never taken as a schema qualifier on its own,
/// so a default-schema `"a.b"` is not a member of `a`. A dotted key an earlier release filed has no
/// recorded schema: it is not counted and not dropped, and the server names it when the database
/// opens if its schema is gone. A sequence is found through the sequence catalog that backs
/// `information_schema.sequences`.
fn schema_members(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
) -> Result<SchemaMembers, Error> {
    let mut tables: Vec<String> = engine
        .list_tables_qualified_as_of(txn)?
        .into_iter()
        .filter(|(s, _)| s == schema)
        .map(|(_, name)| name)
        .collect();
    tables.sort();
    // Nothing outside the default schema is filed under a key without a dot, so only the
    // recorded dotted keys can be members of any other schema.
    let attributed = super::object_schema::load(engine, txn)?;
    let member = |kind: &str, key: &str| {
        super::object_schema::schema_of(&attributed, kind, key) == Some(schema)
    };
    let mut views = Vec::new();
    if let Some(cat) = engine.lookup_table_as_of(txn, super::VIEW_CATALOG)? {
        let mut scan = engine.scan(txn, cat.id)?;
        while let Some((_, bytes)) = scan.try_next()? {
            let row = row::decode(&bytes, &super::VIEW_CATALOG_SCHEMA)?;
            if let Some(ast::Value::Text(name)) = row.first()
                && member(super::object_schema::VIEW, name)
            {
                views.push(name.clone());
            }
        }
    }
    views.sort();
    views.dedup();
    let mut sequences: Vec<String> = super::seqcatalog::list(engine, txn)?
        .into_iter()
        .map(|def| def.name)
        .filter(|name| member(super::object_schema::SEQUENCE, name))
        .collect();
    sequences.sort();
    sequences.dedup();
    let mut functions: Vec<String> = super::function::all_functions(engine, txn)?
        .into_iter()
        .filter(|f| f.schema == schema)
        .map(|f| f.name)
        .collect();
    functions.sort();
    let mut procedures: Vec<String> = super::procedure::all_procedures(engine, txn)?
        .into_iter()
        .filter(|p| p.schema == schema)
        .map(|p| p.name)
        .collect();
    procedures.sort();
    // A materialized view's rows are held in a table of its name, which goes with the view.
    let mut matviews = Vec::new();
    for tuple in scan_catalog_tuples(engine, txn, super::MATVIEW_CATALOG)? {
        let key = catalog_key(&tuple, super::MATVIEW_CATALOG)?;
        let (view_schema, name) = super::object_schema::default_schema_split(
            &attributed,
            super::object_schema::MATVIEW,
            key,
        );
        if view_schema == schema {
            tables.retain(|table| *table != name);
            matviews.push(key.to_owned());
        }
    }
    matviews.sort();
    let keys_in = |catalog: &str| -> Result<Vec<String>, Error> {
        let mut keys = Vec::new();
        for tuple in scan_catalog_tuples(engine, txn, catalog)? {
            let key = catalog_key(&tuple, catalog)?;
            if member(super::object_schema::TYPE, key) {
                keys.push(key.to_owned());
            }
        }
        Ok(keys)
    };
    let mut types = keys_in(super::ENUM_CATALOG)?;
    types.extend(keys_in(super::COMPOSITE_CATALOG)?);
    types.sort();
    let mut domains = keys_in(super::DOMAIN_CATALOG)?;
    domains.sort();
    Ok(SchemaMembers {
        tables,
        views,
        sequences,
        functions,
        procedures,
        matviews,
        types,
        domains,
    })
}

/// The keys of the sequences of `schema`, as `GRANT ... ON ALL SEQUENCES IN SCHEMA` reaches them.
pub(super) fn schema_sequences(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
) -> Result<Vec<String>, Error> {
    let mut sequences = schema_members(engine, txn, schema)?.sequences;
    // A column's sequence is in its table's schema, which an earlier release did not record for
    // the sequence itself. The defaults are read in one pass, not once per table.
    let tables: std::collections::HashSet<String> = engine
        .list_tables_qualified_as_of(txn)?
        .into_iter()
        .filter(|(table_schema, _)| table_schema == schema)
        .map(|(table_schema, table)| super::coldefault::catalog_key(&table_schema, &table))
        .collect();
    for (table, seq) in super::coldefault::all_serial_defaults(engine, txn)? {
        if tables.contains(&table) && engine.lookup_sequence(&seq)?.is_some() {
            sequences.push(seq);
        }
    }
    sequences.sort();
    sequences.dedup();
    Ok(sequences)
}

/// How many times `DROP SCHEMA ... CASCADE` lists the schema again for members another session
/// committed while it was dropping the first ones.
const MEMBER_RELISTS: usize = 8;

/// Drop the sequence `sequence` of a schema `DROP SCHEMA ... CASCADE` removes, with the column
/// defaults elsewhere that draw from it. A SERIAL or identity column's sequence went with its
/// table already.
fn drop_member_sequence(
    engine: &dyn StorageEngine,
    txn: TxnId,
    sequence: &str,
) -> Result<(), Error> {
    if engine.lookup_sequence(sequence)?.is_none() {
        return Ok(());
    }
    crate::notice::notice(format!("drop cascades to sequence \"{sequence}\""));
    run_drop_sequence(
        &DropSequencePlan {
            name: sequence.to_owned(),
            schema: None,
            if_exists: true,
            cascade: true,
        },
        engine,
        txn,
    )?;
    Ok(())
}

/// Drop `members` of `schema`, each the way its own `DROP ... CASCADE` would.
fn drop_members(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    members: &SchemaMembers,
) -> Result<(), Error> {
    // The ownership and grants of every member table in one pass over each catalog, rather than
    // one pass per table: they hold a row per table, so the per-table cleanup grew with the
    // square of the schema's size.
    let owned: std::collections::HashSet<String> = members
        .tables
        .iter()
        .map(|t| format!("{schema}.{t}"))
        .collect();
    if !owned.is_empty() {
        let kind = crate::ast::ObjectKind::Table;
        crate::rbac::clear_owners_where(engine, txn, kind, |o| owned.contains(o))?;
        crate::rbac::delete_grants_on_each(engine, txn, kind, &owned)?;
    }
    // A partition or child of another member goes with its parent, which is dropped first and
    // named alone, as the reference engine names it; a child whose parent is outside the schema
    // is a member on its own.
    let mut with_parent: std::collections::HashSet<&String> = std::collections::HashSet::new();
    if super::inheritance::has_any(engine, txn)? {
        for table in &members.tables {
            let key = crate::analyzer::qualified_display(schema, table);
            for child in super::inheritance::direct_children(engine, txn, &key)? {
                let (child_schema, child_name) = crate::analyzer::split_qualified(&child);
                if child_schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA) == schema
                    && let Some(member) = members.tables.iter().find(|t| *t == child_name)
                {
                    with_parent.insert(member);
                }
            }
        }
    }
    drop_member_matviews(engine, txn, schema, members)?;
    let parents_first = members
        .tables
        .iter()
        .filter(|t| !with_parent.contains(t))
        .chain(members.tables.iter().filter(|t| with_parent.contains(t)));
    for table in parents_first {
        // A member may already be gone, dropped with a partitioned or inherited parent before it.
        if engine.lookup_table_as_of_in(txn, schema, table)?.is_none() {
            continue;
        }
        crate::notice::notice(format!(
            "drop cascades to table \"{}\"",
            crate::analyzer::qualified_display(schema, table)
        ));
        drop_table_with(
            &DropTablePlan {
                schema: schema.to_owned(),
                table: table.clone(),
                if_exists: true,
                cascade: true,
            },
            engine,
            txn,
            true,
        )?;
    }
    for view in &members.views {
        // A view that read a member table went with it.
        if super::load_view_def(engine, txn, super::VIEW_CATALOG, view)?.is_none() {
            continue;
        }
        crate::notice::notice(format!("drop cascades to view \"{view}\""));
        super::run_drop_view(
            &DropViewPlan {
                name: view.clone(),
                schema: None,
                if_exists: true,
                materialized: None,
                cascade: true,
            },
            engine,
            txn,
        )?;
    }
    for sequence in &members.sequences {
        drop_member_sequence(engine, txn, sequence)?;
    }
    for function in &members.functions {
        let param_types =
            super::function::lookup_function_definition_in(engine, txn, schema, function)?
                .map(|def| def.param_types)
                .unwrap_or_default();
        super::routine_deps::refuse_if_called(engine, txn, schema, function, &param_types)?;
        super::drop_deps::refuse_member_routine(engine, txn, "function", schema, function)?;
        crate::notice::notice(format!("drop cascades to function {schema}.{function}()"));
        super::function::delete_function_row(engine, txn, schema, function)?;
        let key = super::function::routine_key(schema, function);
        super::comment::forget(engine, txn, &super::comment::function_key(&key))?;
        super::ownership::forget(engine, txn, crate::ast::ObjectKind::Function, &key)?;
    }
    for procedure in &members.procedures {
        super::drop_deps::refuse_member_routine(engine, txn, "procedure", schema, procedure)?;
        crate::notice::notice(format!("drop cascades to procedure {schema}.{procedure}()"));
        super::procedure::delete_procedure_row(engine, txn, schema, procedure)?;
        let key = super::function::routine_key(schema, procedure);
        super::comment::forget(engine, txn, &super::comment::procedure_key(&key))?;
        super::ownership::forget(engine, txn, crate::ast::ObjectKind::Procedure, &key)?;
    }
    drop_member_types(engine, txn, members)
}

/// Drop the materialized views of a schema being dropped with `CASCADE`, before its tables, so
/// none of them is left reading a table that is gone.
fn drop_member_matviews(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    members: &SchemaMembers,
) -> Result<(), Error> {
    for view in &members.matviews {
        if super::load_view_def(engine, txn, super::MATVIEW_CATALOG, view)?.is_none() {
            continue;
        }
        crate::notice::notice(format!("drop cascades to materialized view \"{view}\""));
        super::run_drop_view(
            &DropViewPlan {
                name: view.clone(),
                schema: Some(schema.to_owned()),
                if_exists: true,
                materialized: Some(true),
                cascade: true,
            },
            engine,
            txn,
        )?;
    }
    Ok(())
}

/// Drop the domains and types of a schema being dropped with `CASCADE`, after its tables.
fn drop_member_types(
    engine: &dyn StorageEngine,
    txn: TxnId,
    members: &SchemaMembers,
) -> Result<(), Error> {
    for domain in &members.domains {
        crate::notice::notice(format!("drop cascades to type {domain}"));
        super::drop_domain_now(engine, txn, domain)?;
    }
    // A composite type another one of the schema is built from goes after it; a column or a type
    // of another schema still using one refuses the drop (`2BP01`).
    let mut types: Vec<&String> = members.types.iter().collect();
    while !types.is_empty() {
        let composites = super::all_composites(engine, txn)?;
        let (free, held): (Vec<&String>, Vec<&String>) = types.iter().partition(|key| {
            !composites.iter().any(|(owner, fields)| {
                owner != **key && types.contains(&owner) && fields.iter().any(|(_, ty)| ty == **key)
            })
        });
        // A cycle cannot be made; should a damaged catalog hold one, the drop reports it.
        let stuck = free.is_empty();
        for key in if stuck { &held } else { &free } {
            crate::notice::notice(format!("drop cascades to type {key}"));
            super::drop_type_now(engine, txn, key)?;
        }
        if stuck {
            break;
        }
        types = held;
    }
    Ok(())
}

/// The body of `DROP SCHEMA`: RESTRICT refuses a schema that holds anything; CASCADE drops each
/// member the way its own `DROP ... CASCADE` would, so the foreign keys between a member and a
/// table outside the schema (either direction), partitions and inheritance children, column
/// defaults and their sequences, triggers, comments, ownership and grants all go with it. Then the
/// namespace itself and the SQL-layer catalog rows still filed under its name.
fn drop_schema_with(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
    id: nusadb_core::SchemaId,
    cascade: bool,
) -> Result<(), Error> {
    super::temp_schemas::check_pinned(engine, txn, name)?;
    // No object is created in the schema while this holds it, nor is one being created now.
    super::claim_schema_exclusively(engine, txn, name)?;
    let members = schema_members(engine, txn, name)?;
    if !cascade && !members.is_empty() {
        return Err(Error::DependentObjects(format!(
            "cannot drop schema \"{name}\": it holds {} (drop them first or use DROP SCHEMA ... \
             CASCADE)",
            members.describe()
        )));
    }
    // What is in the schema goes with it, so it holds up the drop of none of its other members.
    let _dropping = super::drop_deps::DroppingSchema::enter(name);
    if cascade {
        drop_members(engine, txn, name, &members)?;
        // Another session may have committed a table into the schema since it was listed. Drop
        // those the same way, until a listing comes back empty; the namespace removal below
        // refuses anything still there rather than dropping it bare.
        for _ in 0..MEMBER_RELISTS {
            let late = schema_members(engine, txn, name)?;
            if late.is_empty() {
                break;
            }
            drop_members(engine, txn, name, &late)?;
        }
    }
    // A view or sequence another transaction committed into the schema after this one's snapshot
    // is not among the members read above, and its row cannot be dropped under that snapshot.
    // Nothing can be added since the claim, so what is still there as last committed is what the
    // snapshot missed: retry with a fresh one rather than leave it under a schema that is gone.
    let left = {
        let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
        schema_members(engine, txn, name)?
    };
    if !left.is_empty() {
        return Err(Error::Coded {
            message: format!(
                "could not drop schema \"{name}\": another transaction created {} in it after \
                 this transaction began; retry the statement",
                left.describe()
            ),
            sqlstate: "40001",
        });
    }
    // Always RESTRICT at the engine: every member was dropped above with its foreign keys and
    // catalog rows, and an engine cascade would drop a member that appeared since (one another
    // transaction has not committed yet, say) without them.
    match engine.drop_schema(txn, id, false) {
        Err(e) if cascade && matches!(e, nusadb_core::Error::DependentObjectsExist(_)) => {
            return Err(Error::Coded {
                message: format!(
                    "could not drop schema \"{name}\": another transaction is creating objects \
                     in it; retry the statement"
                ),
                sqlstate: "40001",
            });
        },
        other => other?,
    }
    // The policies, RLS markers and triggers still filed under the schema's name (a temporary
    // schema's, say), and the schema's own comment.
    super::purge_schema_catalogs(engine, txn, name)?;
    crate::rbac::clear_owner(engine, txn, crate::ast::ObjectKind::Schema, name)?;
    crate::rbac::delete_grants_on(engine, txn, crate::ast::ObjectKind::Schema, name)?;
    // A temporary schema dropped with its session leaves nothing to clear at the next open.
    super::temp_leftovers::forget(engine, txn, name)
}

/// The name a sequence created for a column takes: `wanted` (a sequence key) when no relation holds
/// it, else the first of `wanted1`, `wanted2`, ... that is free.
///
/// A key is taken when a relation of any schema is filed under it (see
/// [`super::relation_key_taken`]), as last committed, so the name chosen is one the create can take.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn free_sequence_name(
    engine: &dyn StorageEngine,
    txn: TxnId,
    wanted: &str,
) -> Result<String, Error> {
    let _latest = crate::rbac::LatestReads::begin(engine, txn)?;
    let taken = |key: &str| super::relation_key_taken(engine, txn, key);
    if !taken(wanted)? {
        return Ok(wanted.to_owned());
    }
    let mut suffix = 1u64;
    loop {
        let candidate = format!("{wanted}{suffix}");
        if !taken(&candidate)? {
            return Ok(candidate);
        }
        suffix += 1;
    }
}

// === CREATE / DROP SEQUENCE =======================================

/// Create the sequence `def` in `schema`, reporting a name already taken as `42P07`
/// (`duplicate_table`, the class a sequence shares with tables) rather than as the engine's
/// internal error.
fn create_sequence_named(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    def: &nusadb_core::engine::SequenceDef,
) -> Result<(), Error> {
    if engine.lookup_sequence(&def.name)?.is_some() {
        return Err(Error::Coded {
            message: format!("sequence \"{}\" already exists", def.name),
            sqlstate: "42P07",
        });
    }
    // The key alone cannot tell a sequence of another schema from a default-schema one whose name
    // holds a dot.
    let (home, name) = super::ownership::relation_in(schema, &def.name);
    super::require_relation_name_free(engine, txn, home, name, super::Relation::Sequence)?;
    // The engine logs the creation at once, outside `txn`: a sequence made in a temporary schema
    // is noted first, so that the next open knows it for this creation's if `txn` never commits.
    let temporary = super::temp_schemas::is_temporary(engine, schema);
    if temporary {
        super::temp_leftovers::note_sequence(engine, txn, schema, &def.name);
    }
    if !temporary {
        // Held until `txn` ends: a definition noting the sequence before its making commits fails
        // with `40001` ([`super::seq_identity::hold`]), rather than noting it without its maker.
        super::lock_sequence(
            engine,
            txn,
            home,
            name,
            nusadb_core::engine::RowLockMode::Exclusive,
        )?;
    }
    let id = engine.create_sequence(txn, def)?;
    // A definition that outlives the session never notes a temporary sequence.
    if !temporary {
        super::seq_identity::record_maker(engine, txn, &def.name, id.0)?;
    }
    super::ownership::record(engine, txn, crate::ast::ObjectKind::Sequence, &def.name)
}

pub(super) fn run_create_sequence(
    plan: &CreateSequencePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let (schema, name) = super::ownership::relation_in(&plan.schema, &plan.def.name);
    if (plan.if_not_exists || plan.reserved_name.is_some())
        && super::relation_name_held(engine, txn, schema, name)?
    {
        if plan.if_not_exists {
            crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", plan.def.name));
            return Ok(ExecutionResult::SequenceCreated);
        }
    } else if let Some(reason) = &plan.reserved_name {
        return Err(Error::PermissionDenied(reason.clone()));
    }
    create_sequence_named(engine, txn, &plan.schema, &plan.def)?;
    // Mirror the definition so `information_schema.sequences` can enumerate it.
    super::seqcatalog::record(engine, txn, &plan.def)?;
    super::object_schema::record(
        engine,
        txn,
        super::object_schema::SEQUENCE,
        &plan.def.name,
        &plan.schema,
    )?;
    Ok(ExecutionResult::SequenceCreated)
}

/// The sequence filed under the key `key`, when it is the one of `schema` (any, when `None`): a
/// default-schema sequence whose own name holds a dot shares its key with a sequence of another
/// schema.
///
/// # Errors
/// Propagates storage errors.
pub(super) fn sequence_named(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    schema: Option<&str>,
) -> Result<Option<nusadb_core::SequenceId>, Error> {
    match schema {
        Some(schema) => super::temp_schemas::check_pinned(engine, txn, schema)?,
        None => super::temp_schemas::check_key_pinned(engine, txn, key)?,
    }
    if let Some(schema) = schema
        && !super::filed_key_is(engine, txn, super::object_schema::SEQUENCE, key, schema)?
    {
        return Ok(None);
    }
    Ok(engine.lookup_sequence(key)?)
}

pub(super) fn run_drop_sequence(
    plan: &DropSequencePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    match sequence_named(engine, txn, &plan.name, plan.schema.as_deref())? {
        Some(id) => {
            let (home, bare) = super::object_schema::default_schema_parts(
                engine,
                txn,
                super::object_schema::SEQUENCE,
                &plan.name,
            )?;
            // Held before anything that reads it is looked for (see `drop_sequence_object`).
            super::lock_sequence(
                engine,
                txn,
                &home,
                &bare,
                nusadb_core::engine::RowLockMode::Exclusive,
            )?;
            // A column default draws from it: a `SERIAL` or identity column's, or one that calls
            // `nextval` on it. Dropping it would leave the column nothing to draw from, so the
            // drop is refused, or with CASCADE takes those defaults with it. (A drop that follows
            // a dependency, with no schema, is a `DROP SCHEMA ... CASCADE`: the tables of the
            // schema are gone by now, and a default of a table elsewhere goes as with CASCADE.)
            drop_sequence_dependents(&plan.name, plan.cascade, engine, txn)?;
            drop_sequence_object(engine, txn, &plan.name, id)?;
        },
        None => skip_missing(
            plan.if_exists,
            &format!("sequence \"{}\"", plan.name),
            || Error::SequenceNotFound {
                name: plan.name.clone(),
            },
        )?,
    }
    Ok(ExecutionResult::SequenceDropped)
}

/// Drop the sequence filed under `key`, to which the engine gave `id`, once no column default
/// draws from it, with what the catalogs record of it. A view, a materialized view, a policy, a
/// trigger or a routine that reads it refuses the drop (`2BP01`), `CASCADE` or not, whatever drops
/// it: `DROP SEQUENCE`, or the drop of the table or column whose `SERIAL` or identity default
/// owned it.
///
/// The sequence is held exclusively first ([`super::lock_sequence`]), and what reads it is looked
/// for in the latest committed catalogs: a transaction keeping a definition that notes it holds it
/// shared, so of the two, the one that comes second fails with `40001`.
///
/// # Errors
/// `2BP01` naming a definition that reads it; `40001` as above; storage errors.
pub(super) fn drop_sequence_object(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
    id: nusadb_core::SequenceId,
) -> Result<(), Error> {
    let (home, bare) = super::object_schema::default_schema_parts(
        engine,
        txn,
        super::object_schema::SEQUENCE,
        key,
    )?;
    super::lock_sequence(
        engine,
        txn,
        &home,
        &bare,
        nusadb_core::engine::RowLockMode::Exclusive,
    )?;
    super::drop_deps::refuse_if_named(
        engine,
        txn,
        super::drop_deps::Kind::Sequence,
        &home,
        &bare,
        &format!("sequence \"{key}\""),
    )?;
    engine.drop_sequence(txn, id)?;
    super::seq_identity::forget_maker(engine, txn, id.0)?;
    super::seqcatalog::remove(engine, txn, key)?;
    super::object_schema::forget(engine, txn, super::object_schema::SEQUENCE, key)?;
    super::comment::forget(engine, txn, &super::comment::sequence_key(key))?;
    super::ownership::forget(engine, txn, crate::ast::ObjectKind::Sequence, key)
}

/// The column defaults that draw from the sequence `key`: refused (`2BP01`) unless `cascade`,
/// which drops each of them, with a notice, and leaves the columns and their values. A default
/// draws from the sequence its bound name finds, whoever drops it and whatever their search path.
fn drop_sequence_dependents(
    key: &str,
    cascade: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let mut dependents: Vec<(String, String)> = Vec::new();
    for table in super::coldefault::tables_drawing_from(key, engine, txn)? {
        for (column, sql) in super::coldefault::load_defaults(&table, engine, txn)? {
            if super::coldefault::serial_sequence(&sql) == Some(key) {
                dependents.push((table.clone(), column));
            }
        }
    }
    dependents.extend(super::coldefault::columns_naming_sequence(
        key, engine, txn,
    )?);
    let Some((table, _)) = dependents.first() else {
        return Ok(());
    };
    if !cascade {
        return Err(Error::DependentObjects(format!(
            "cannot drop sequence \"{key}\" because column default of table \"{table}\" depends \
             on it"
        )));
    }
    for (table, column) in &dependents {
        crate::notice::notice(format!(
            "drop cascades to default value for column \"{column}\" of table \"{table}\""
        ));
        super::coldefault::drop_default(table, column, engine, txn)?;
    }
    Ok(())
}

pub(super) fn run_alter_sequence(
    plan: &AlterSequencePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    match sequence_named(engine, txn, &plan.name, plan.schema.as_deref())? {
        Some(id) => {
            super::ownership::require(
                engine,
                txn,
                crate::ast::ObjectKind::Sequence,
                &plan.name,
                "alter",
            )?;
            engine.alter_sequence(txn, id, &plan.change)?;
            super::seqcatalog::apply_change(engine, txn, &plan.name, &plan.change)?;
        },
        None => skip_missing(
            plan.if_exists,
            &format!("relation \"{}\"", plan.name),
            || Error::SequenceNotFound {
                name: plan.name.clone(),
            },
        )?,
    }
    Ok(ExecutionResult::SequenceAltered)
}

// === CREATE / DROP INDEX ==================================

/// Register the index in the catalog, then **backfill** the rows already present so the index is
/// complete the moment it exists. The SQL layer owns the key encoding (shared with the
/// index-scan executor), so we scan the table and insert one entry per visible row; subsequent
/// `INSERT`/`UPDATE`/`DELETE` keep it in sync (see `executor::dml`).
pub(super) fn run_create_index(
    plan: &CreateIndexPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // An index the statement names none for is named after its table and key now.
    let named;
    let plan = match &plan.name_parts {
        Some(parts) => {
            named = with_generated_name(plan, parts, engine, txn)?;
            &named
        },
        None => plan,
    };
    // A `USING hnsw` vector index is recorded in the SQL-layer vector-index catalog rather
    // than created as an engine B-tree index; its graph is built on demand at query time.
    if let Some(spec) = &plan.vector {
        // A name already taken — by another vector index OR a B-tree index — must be refused, the
        // same as a B-tree `CREATE INDEX` does, rather than silently overwriting (and rebuilding
        // the expensive HNSW graph over) the existing one. `IF NOT EXISTS` makes it a no-op instead.
        let name_taken = super::vector_index_exists(engine, txn, &spec.name)?
            || engine.lookup_index(&spec.name)?.is_some();
        if name_taken {
            if plan.if_not_exists {
                crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", spec.name));
                return Ok(ExecutionResult::IndexCreated);
            }
            return Err(Error::Coded {
                message: format!("relation \"{}\" already exists", spec.name),
                sqlstate: "42P07",
            });
        }
        super::store_vector_index(engine, txn, spec)?;
        // Eager build: build the HNSW graph now, so the cost lands at `CREATE INDEX`
        // (like a B-tree backfill) rather than on the first query, and a failed/cancelled build
        // fails this statement instead of leaving a half-built graph for a query to hit. The graph
        // is cached in-process; a fresh process still rebuilds on first use (persistence is separate).
        if let Some(table) = engine.lookup_table_as_of_in(txn, &spec.schema, &spec.table)? {
            ops::warm_vector_index(
                &spec.name,
                &table,
                spec.column_ordinal,
                spec.dim,
                spec.metric,
                engine,
                txn,
            )?;
        }
        return Ok(ExecutionResult::IndexCreated);
    }
    // An index takes its name in its table's schema, where a table, view or sequence may hold it.
    // The table was found when the statement was planned; another transaction may have dropped it
    // since, with its schema or on its own.
    let gone = || Error::Coded {
        message: format!("the table of index \"{}\" no longer exists", plan.def.name),
        sqlstate: "42P01",
    };
    let Some(table) = dml::schema_by_id(engine, txn, plan.def.table)? else {
        return Err(gone());
    };
    if plan.if_not_exists && super::relation_name_held(engine, txn, &table.schema, &plan.def.name)?
    {
        crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", plan.def.name));
        return Ok(ExecutionResult::IndexCreated);
    }
    super::require_relation_name_free(
        engine,
        txn,
        &table.schema,
        &plan.def.name,
        super::Relation::Index,
    )?;
    // A `USING hnsw` index takes a name no other index of the database holds.
    if super::vector_index_exists(engine, txn, &plan.def.name)? {
        if plan.if_not_exists {
            crate::notice::skipped_existing("42P07", &format!("relation \"{}\"", plan.def.name));
            return Ok(ExecutionResult::IndexCreated);
        }
        return Err(Error::Coded {
            message: format!("relation \"{}\" already exists", plan.def.name),
            sqlstate: "42P07",
        });
    }
    build_index(&plan.def, engine, txn).map_err(|e| match e {
        Error::Core(nusadb_core::Error::TableNotFound { .. }) => gone(),
        other => other,
    })?;
    super::index_defs::record(
        engine,
        txn,
        &plan.def,
        plan.method.as_deref(),
        &plan.key_orders,
    )?;
    // These methods are recorded but built as the B-tree, which serves equality, ranges and order
    // on the whole key value: say so, rather than let the index look like it serves containment.
    if let Some(method) = plan
        .method
        .as_deref()
        .filter(|m| matches!(*m, "gin" | "gist" | "spgist"))
    {
        crate::notice::notice(format!(
            "index \"{}\" is built as a btree index: USING {method} is recorded, but the index \
             serves only equality, range and order comparisons on the whole key, not @>, <@, ?, \
             &&, @@ or other operators of that method",
            plan.def.name
        ));
    }
    // An index on a partitioned table is built on each of its partitions too.
    if let Some(table) = dml::schema_by_id(engine, txn, plan.def.table)? {
        super::partition_index::created_on(&table, &plan.def, engine, txn)?;
    }
    Ok(ExecutionResult::IndexCreated)
}

/// `plan` with the name an index of its table over `parts` is given (see
/// [`crate::parser::choose_index_name`]).
fn with_generated_name(
    plan: &CreateIndexPlan,
    parts: &[String],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<CreateIndexPlan, Error> {
    let Some(table) = dml::schema_by_id(engine, txn, plan.def.table)? else {
        return Err(Error::Coded {
            message: "the table of the index no longer exists".to_owned(),
            sqlstate: "42P01",
        });
    };
    let name = crate::parser::choose_index_name(&table.name, parts, |name| {
        index_name_taken(engine, txn, &table.schema, name)
    })?;
    let mut plan = plan.clone();
    plan.def.name.clone_from(&name);
    if let Some(vector) = &mut plan.vector {
        vector.name = name;
    }
    plan.name_parts = None;
    Ok(plan)
}

/// Whether an index, a vector index, or a table, view or sequence of `schema` holds `name`.
pub(super) fn index_name_taken(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Result<bool, Error> {
    Ok(engine.lookup_index_in(schema, name)?.is_some()
        || super::vector_index_exists(engine, txn, name)?
        || super::relation_named(engine, txn, schema, name)?.is_some())
}

/// Create the B-tree index `def` and fill it with the rows its table already holds.
///
/// # Errors
/// A key type the index cannot hold, a name already taken, and the build's own errors (a
/// duplicate for a unique index).
pub(super) fn build_index(
    def: &nusadb_core::IndexDef,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if let Some(table) = dml::schema_by_id(engine, txn, def.table)? {
        index_key::require_key_types(&table, &def.columns, &def.key_exprs)?;
    }
    engine.create_index(txn, def)?;
    // The index holds the table now: the backfill reads every committed row, not the snapshot
    // taken before the lock, which would miss a writer that committed in between.
    let _fresh = fresh_reads(engine, txn)?;
    // Backfill existing rows so an index created on a populated table is not missing them (which
    // would make a later index scan return wrong results).
    if let (Some(id), Some(table)) = (
        engine.lookup_table_index(def.table, &def.name)?,
        dml::schema_by_id(engine, txn, def.table)?,
    ) && let Some(target) = dml::build_index_target(id, &table, def)
    {
        // A new index backs no constraint: a unique one is guarded like on any later write.
        let target = target.with_guard(super::unique_index::guard_for(
            def,
            id,
            &table,
            &std::collections::HashSet::new(),
            engine,
            txn,
        )?);
        // Backfill through the same maintenance path DML writes take (a functional/expression key
        // is evaluated and a partial predicate skips non-matching rows exactly as on later inserts).
        // The build streams the table and applies key-sorted entries — via an external merge sort
        // when spill is configured (one global key order), else in bounded in-memory chunks — without
        // materializing the whole table's rows or entries at once.
        dml::backfill_index(&target, &table, engine, txn)?;
    }
    Ok(())
}

pub(super) fn run_drop_index(
    plan: &DropIndexPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let display = plan.schema.as_deref().map_or_else(
        || plan.name.clone(),
        |s| crate::analyzer::qualified_display(s, &plan.name),
    );
    let missing = || -> Result<ExecutionResult, Error> {
        if plan.if_exists {
            crate::notice::skipped_missing(&format!("index \"{display}\""));
            return Ok(ExecutionResult::IndexDropped);
        }
        Err(Error::IndexNotFound {
            name: display.clone(),
        })
    };
    // The table the index is on, whose comments are re-checked once the index is gone.
    let Some((schema, table)) =
        super::comment::resolve_index(engine, txn, plan.schema.as_deref(), &plan.name)?
    else {
        // An index with no user table behind it is a system catalog's, which nobody drops.
        let default_schema = plan
            .schema
            .as_deref()
            .is_none_or(|s| s == nusadb_core::PUBLIC_SCHEMA);
        if default_schema
            && engine
                .lookup_index_in(nusadb_core::PUBLIC_SCHEMA, &plan.name)?
                .is_some()
        {
            return Err(Error::PermissionDenied(format!(
                "index \"{}\" belongs to a system catalog and cannot be dropped",
                plan.name
            )));
        }
        return missing();
    };
    super::temp_schemas::check_pinned(engine, txn, &schema)?;
    super::ownership::require_relation(engine, txn, &schema, &table, "drop an index on")?;
    let owners = [(schema.clone(), table.clone())];
    let found = engine.lookup_table_as_of_in(txn, &schema, &table)?;
    let id = match &found {
        Some(found) => engine.lookup_table_index(found.id, &plan.name)?,
        None => None,
    };
    if let (Some(id), Some(found)) = (id, &found) {
        // An index a constraint holds goes only with the constraint.
        refuse_constraint_index(engine, txn, &owners, &plan.name, id)?;
        // An index on a partitioned table takes its partitions' indexes with it, and a partition's
        // index stays while the partitioned table's index needs it.
        super::partition_index::dropping(found, &plan.name, engine, txn)?;
        engine.drop_index(txn, id)?;
        super::index_defs::forget(engine, txn, id)?;
    } else {
        // Not an engine B-tree index: it is a `USING hnsw` vector index, recorded in the
        // SQL-layer catalog.
        if !super::delete_vector_index(engine, txn, &plan.name)? {
            return missing();
        }
    }
    super::comment::prune_table(engine, txn, &schema, &table)?;
    Ok(ExecutionResult::IndexDropped)
}

/// Refuse to drop index `name` (id `id`) on one of the `owners` tables while a constraint holds it:
/// the primary key, unique or foreign key constraint it backs, or the exclusion constraint that
/// created it. The constraint is what is dropped instead, and takes its index with it.
///
/// # Errors
/// `2BP01` naming the constraint and its table; storage errors.
fn refuse_constraint_index(
    engine: &dyn StorageEngine,
    txn: TxnId,
    owners: &[(String, String)],
    name: &str,
    id: nusadb_core::IndexId,
) -> Result<(), Error> {
    for (schema, table) in owners {
        let Some(found) = engine.lookup_table_as_of_in(txn, schema, table)? else {
            continue;
        };
        for c in engine.list_constraints_as_of(txn, found.id)? {
            let holds = c.index == Some(id)
                || super::exclusion::owned_index(&c).is_some_and(|owned| owned == name);
            if holds {
                let table = crate::analyzer::qualified_display(schema, table);
                return Err(Error::DependentObjects(format!(
                    "cannot drop index \"{name}\" because constraint \"{c}\" on table \"{table}\" \
                     requires it; drop constraint \"{c}\" on table \"{table}\" instead",
                    c = c.name
                )));
            }
        }
    }
    Ok(())
}

// === ALTER TABLE ==========================================================

/// Apply one `ALTER TABLE` action: rewrite the stored rows when the physical
/// layout changes, then flip the catalog schema via
/// [`StorageEngine::alter_table`].
///
/// Operations split into two kinds:
///
/// - **Layout-changing** (`ADD`/`DROP COLUMN`, `SET DATA TYPE`) — every visible
///   row is decoded under the old schema, transformed, and re-encoded under the
///   new layout before the catalog flips. Tuples are opaque to the engine, so
///   rewriting the bytes first and updating the catalog second is consistent.
/// - **Catalog-only** (`RENAME COLUMN`, `SET`/`DROP NOT NULL`) — no row bytes
///   change. `SET NOT NULL` still scans to reject a column that holds `NULL`s.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-action dispatch over the full ALTER TABLE surface"
)]
pub(super) fn run_alter_table(
    plan: AlterTablePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    let (table, op) = match plan {
        AlterTablePlan::Noop { code, message } => {
            crate::notice::raise(crate::notice::Severity::Notice, code, message);
            return Ok(ExecutionResult::Altered);
        },
        AlterTablePlan::RenameRelation(rename) => {
            return super::rename::run_rename_relation(&rename, engine, txn);
        },
        AlterTablePlan::RenameMissingMaterializedView {
            schema,
            name,
            if_exists,
        } => {
            // No materialized view holds the name: any other relation of it is the wrong kind of
            // object, whether or not `IF EXISTS` was written.
            let (schema, bare) = super::ownership::relation_in(&schema, &name);
            if super::relation_named(engine, txn, schema, bare)?.is_some() {
                return Err(Error::WrongObjectType(format!(
                    "\"{name}\" is not a materialized view"
                )));
            }
            skip_missing(if_exists, &format!("relation \"{name}\""), || {
                Error::TableNotFound {
                    name: crate::analyzer::qualified_display(schema, bare),
                }
            })?;
            return Ok(ExecutionResult::RelationRenamed(
                crate::ast::RenamedAs::MaterializedView,
            ));
        },
        // The column first, then its constraints, each validating the rows (with the column's
        // DEFAULT backfilled). An error leaves nothing of the statement: the column goes with it.
        AlterTablePlan::AddColumnWithConstraints { add, constraints } => {
            // A column declared as an array narrower than an array keeps (`NUMERIC(p, s)[]`,
            // `INTEGER[]`) fills its rows with a default whose elements are brought to the declared
            // element, as an `INSERT` brings them.
            let element = added_array_element(&add, &constraints)?;
            let precision = added_time_precision(&add, &constraints)?;
            let previous = ADDED_ARRAY_ELEMENT.with(|cell| cell.replace(element));
            let previous_precision = ADDED_TIME_PRECISION.with(|cell| cell.replace(precision));
            let added = run_alter_table(*add, engine, txn);
            ADDED_ARRAY_ELEMENT.with(|cell| cell.set(previous));
            ADDED_TIME_PRECISION.with(|cell| cell.set(previous_precision));
            added?;
            for constraint in constraints {
                // The column's type-range check: the partitions and children that just gained
                // the column take it too (constraint propagation leaves these out, since each
                // table derives them from its own columns when it is created).
                let type_check = match &constraint {
                    AlterTablePlan::AddCheck {
                        table,
                        name,
                        predicate_sql,
                        ..
                    } if name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX) => {
                        Some((table.clone(), name.clone(), predicate_sql.clone()))
                    },
                    _ => None,
                };
                run_alter_table(constraint, engine, txn)?;
                if let Some((table, name, predicate_sql)) = type_check {
                    copy_type_check_below(&table, &name, &predicate_sql, engine, txn)?;
                }
            }
            return Ok(ExecutionResult::Altered);
        },
        // Row-level-security toggle: a SQL-layer catalog change, not a row rewrite.
        AlterTablePlan::SetRls {
            schema,
            table,
            enabled,
        } => {
            // Refused here rather than inside `set_table_rls`, which the `DROP TABLE` cascade also
            // calls: a marker recorded before namespaces covers every same-named table, so
            // toggling it for one of them cannot be answered — but dropping the table must still
            // be able to retire it, or the state has no way out.
            if super::covered_by_unrecorded_namespace(engine, txn, &table)? {
                return Err(Error::Unsupported(format!(
                    concat!(
                        "row-level security on `{0}` was recorded before namespaces were, so it ",
                        "covers every `{0}` in this engine and cannot be changed for one of them; ",
                        "drop or recreate `{0}` in the default namespace to retire it"
                    ),
                    table
                )));
            }
            super::set_table_rls(engine, txn, &schema, &table, enabled)?;
            if enabled {
                // A view maintained from the table on behalf of an owner the policies now apply to
                // is refreshed instead from here on.
                super::ivm::stop_where_policies_apply(engine, txn, &schema, &table)?;
            }
            return Ok(ExecutionResult::Altered);
        },
        AlterTablePlan::SetRlsForce {
            schema,
            table,
            force,
        } => {
            super::set_table_rls_force(engine, txn, &schema, &table, force)?;
            return Ok(ExecutionResult::Altered);
        },
        // Trigger toggle: a SQL-layer trigger-catalog change, not a row rewrite.
        AlterTablePlan::SetTriggerEnabled {
            schema,
            table,
            name,
            enabled,
        } => {
            super::trigger::set_triggers_enabled(
                engine,
                txn,
                &schema,
                &table,
                name.as_deref(),
                enabled,
            )?;
            return Ok(ExecutionResult::Altered);
        },
        // ADD PRIMARY KEY / UNIQUE: validate the existing rows satisfy it, then register it.
        AlterTablePlan::AddUniqueConstraint {
            table,
            name,
            columns,
            primary,
            nulls_not_distinct,
            deferral,
        } => {
            // Taken before the rows are validated, so no other transaction's unfinished write can
            // slip a duplicate past the check (a prepared one refuses it with 55006).
            let _fresh = lock_for_validation(&table, engine, txn)?;
            if unique_is_global_on(&table, &name, &columns, nulls_not_distinct, engine, txn)? {
                super::global_unique::notice_created(&name, &table.name);
            }
            // The schema as it is now: `ADD COLUMN ... UNIQUE` added the column after analysis.
            index_key::require_key_types(&reread_table(&table, engine, txn)?, &columns, &[])?;
            let added = name.clone();
            validate_add_unique_constraint(
                &table,
                &columns,
                primary,
                nulls_not_distinct,
                engine,
                txn,
            )?;
            // A primary key's columns are NOT NULL from now on, here and on every partition. A
            // partitioned table's rows live in its partitions: they are checked for NULLs here,
            // with the message a table holding its own rows gives.
            if primary {
                for (schema, name, _) in partitions_below(&table, engine, txn)? {
                    let Some(partition) = engine.lookup_table_as_of_in(txn, &schema, &name)? else {
                        continue;
                    };
                    let ordinals = dml::constraint_ordinals(&partition, &columns)?;
                    for row in scan_rows(&partition, engine, txn)? {
                        for (&ordinal, column) in ordinals.iter().zip(&columns) {
                            if matches!(row.get(ordinal), Some(ast::Value::Null) | None) {
                                return Err(nusadb_core::Error::ConstraintViolation(format!(
                                    "column \"{column}\" contains NULL values; cannot add PRIMARY KEY"
                                ))
                                .into());
                            }
                        }
                    }
                }
                for column in &columns {
                    if let Some(index) = table
                        .columns
                        .iter()
                        .position(|c| &c.name == column && c.nullable)
                    {
                        run_column_change(
                            &table,
                            &AlterColumnOp::SetNotNull { index },
                            engine,
                            txn,
                        )?;
                    }
                }
            }
            let index = engine.add_unique_constraint(
                txn,
                table.id,
                &name,
                &columns,
                primary,
                nulls_not_distinct,
            )?;
            // Recorded (or a stale row of an earlier same-named constraint cleared) before the
            // partitions below copy it.
            super::deferred::declare(
                engine,
                txn,
                super::deferred::Kind::Unique,
                table.id,
                &name,
                None,
                deferral,
            )?;
            // Backfill the constraint's backing index with the existing rows: the backing
            // index is a scannable access path now, so on a populated table it must cover every
            // live row from the moment it exists — like `CREATE INDEX`'s backfill. Uniqueness was
            // already validated above (the backing index skips the engine's byte-level check).
            // A constraint-backing index is always plain-column, full, and ascending.
            let backing = nusadb_core::engine::IndexDef {
                name,
                table: table.id,
                columns,
                key_exprs: Vec::new(),
                predicate: None,
                include: Vec::new(),
                kind: nusadb_core::engine::IndexKind::BTree,
                unique: true,
            };
            if let Some(target) = dml::build_index_target(index, &table, &backing) {
                for (tid, row) in scan_table(&table, engine, txn)? {
                    dml::insert_into_indexes(
                        std::slice::from_ref(&target),
                        &row,
                        tid,
                        engine,
                        txn,
                    )?;
                }
            }
            propagate_to_existing_partitions(&table, engine, txn)?;
            // A key enforced across partitions holds over all of their rows together.
            super::global_unique::validate_added(&table, &added, engine, txn)?;
            return Ok(ExecutionResult::Altered);
        },
        // ADD FOREIGN KEY: register it, then validate the table's existing rows reference
        // live parent rows. A violation errors and the rollback-aware DDL unwinds the registration.
        AlterTablePlan::AddForeignKey { table, fk } => {
            let _held = lock_for_validation(&table, engine, txn)?;
            // Registering takes the parent too; the reads are refreshed once both are held.
            register_foreign_key(table.id, &table.schema, &fk, engine, txn)?;
            let _fresh = fresh_reads(engine, txn)?;
            let existing = scan_rows(&table, engine, txn)?;
            // Validating rows already in the table when a key is added: nothing is pending, and the
            // check is immediate whatever the key's timing.
            dml::validate_fk_child_rows(&table, &existing, engine, txn)?;
            propagate_to_existing_partitions(&table, engine, txn)?;
            return Ok(ExecutionResult::Altered);
        },
        // RENAME TO: a catalog-only rename, no row rewrite — but the engine's catalog is not the
        // only one that knows the table. Every SQL-layer catalog keyed by the table's name either
        // travels with it below or, when it can only find the table by re-reading SQL text, blocks
        // the rename first. Nothing may stay attached to the old name: a later table created with
        // that name would inherit it, and the renamed table would lose it.
        AlterTablePlan::RenameTable {
            table,
            name,
            from,
            schema,
            old,
            written,
        } => {
            let to = format!("{schema}.{name}");
            // A materialized view's definition and the records kept for it travel with its
            // backing table.
            let matview = super::is_materialized_view(engine, txn, &schema, &old)?;
            if written == crate::ast::RenamedAs::MaterializedView && !matview {
                return Err(Error::WrongObjectType(format!(
                    "\"{old}\" is not a materialized view"
                )));
            }
            super::require_renamed_name_free(engine, txn, &schema, &name)?;
            super::ownership::require_key_free(engine, txn, crate::ast::ObjectKind::Table, &to)?;
            super::hold_renamed_table(engine, txn, table, &schema, &old)?;
            refuse_relation_rename_with_dependents(&schema, &old, None, engine, txn)?;
            engine.alter_table(txn, table, &AlterOp::RenameTable { name: name.clone() })?;
            if matview {
                super::rename_materialized_view(
                    engine,
                    txn,
                    table,
                    &crate::analyzer::qualified_display(&schema, &old),
                    &crate::analyzer::qualified_display(&schema, &name),
                    &schema,
                )?;
            }
            // Ownership and grants (table- and column-level): without this the renamed table
            // reads as unowned — which resolves to the bootstrap superuser — locking its owner
            // out, and the stale rows would be inherited by whatever next takes the old name.
            crate::rbac::rename_owned_object(
                engine,
                txn,
                crate::ast::ObjectKind::Table,
                &from,
                &to,
            )?;
            // Row-level security: the policies and the enabled marker. Leaving them behind would
            // fail the renamed table open (every row visible) and arm the old name.
            super::rename_policies_for_table(engine, txn, &schema, &old, &name)?;
            if super::rls_table_enabled(engine, txn, &schema, &old)? {
                super::set_table_rls(engine, txn, &schema, &old, false)?;
                super::set_table_rls(engine, txn, &schema, &name, true)?;
            }
            if super::rls_table_forced(engine, txn, &schema, &old)? {
                super::set_table_rls_force(engine, txn, &schema, &old, false)?;
                super::set_table_rls_force(engine, txn, &schema, &name, true)?;
            }
            super::trigger::rename_triggers_for_table(engine, txn, &schema, &old, &name)?;
            // What its definitions call is recorded under its new name, as it was resolved.
            super::routine_deps::rename_table(engine, txn, &schema, &old, &name)?;
            // Column defaults (DEFAULT / SERIAL / IDENTITY / GENERATED) and the enum and composite
            // type tags of columns, both filed under the table's name.
            super::coldefault::rename_defaults_for_table(
                &super::coldefault::catalog_key(&schema, &old),
                &super::coldefault::catalog_key(&schema, &name),
                engine,
                txn,
            )?;
            super::rename_column_type_tags(engine, txn, &schema, &old, &name)?;
            // The comments on the table and on its columns, constraints, indexes and triggers.
            super::comment::rename_table(engine, txn, &schema, &old, &name)?;
            // The result names the statement as written (`ALTER INDEX` and `ALTER MATERIALIZED
            // VIEW` may rename a table too), which is what the command tag reports.
            if written == crate::ast::RenamedAs::Table {
                return Ok(ExecutionResult::Altered);
            }
            return Ok(ExecutionResult::RelationRenamed(written));
        },
        // DROP CONSTRAINT [IF EXISTS]. A missing constraint is a no-op only with IF EXISTS;
        // otherwise it is `undefined_object`, the user's mistake rather than the engine's.
        AlterTablePlan::DropConstraint {
            table,
            name,
            if_exists,
        } => {
            let present = engine
                .list_constraints_as_of(txn, table)?
                .iter()
                .any(|c| c.name == name);
            if !present {
                let relation = dml::schema_by_id(engine, txn, table)?
                    .map_or_else(|| format!("#{}", table.0), |t| t.name);
                if if_exists {
                    crate::notice::skipped_missing(&format!(
                        "constraint \"{name}\" of relation \"{relation}\""
                    ));
                    return Ok(ExecutionResult::Altered);
                }
                return Err(Error::ObjectNotFound(format!(
                    "constraint \"{name}\" of relation \"{relation}\" does not exist"
                )));
            }
            refuse_dropping_inherited_constraint(table, &name, engine, txn)?;
            for (copy_table, copy) in partition_copies(table, &name, engine, txn)? {
                super::deferred::forget_constraint(engine, txn, copy_table, &copy)?;
                super::fk_set_columns::forget(engine, txn, &copy)?;
            }
            drop_partition_copies(table, &name, engine, txn)?;
            super::deferred::forget_constraint(engine, txn, table, &name)?;
            super::fk_set_columns::forget(engine, txn, &name)?;
            // An exclusion constraint's backing index goes with it.
            let exclusion_spec = engine
                .list_constraints_as_of(txn, table)?
                .iter()
                .find(|c| c.name == name)
                .and_then(super::exclusion::stored_spec)
                .map(str::to_owned);
            engine.drop_constraint(txn, table, &name)?;
            if let Some(spec) = exclusion_spec
                && let Some(schema) = dml::schema_by_id(engine, txn, table)?
            {
                super::exclusion::drop_owned_index(&schema, &spec, engine, txn)?;
            }
            // The comment of the constraint (and of an index it owned), and of its copies on the
            // partitions below.
            if let Some(owner) = dml::schema_by_id(engine, txn, table)? {
                super::comment::prune_table(engine, txn, &owner.schema, &owner.name)?;
                for (schema, name, _) in partitions_below(&owner, engine, txn)? {
                    super::comment::prune_table(engine, txn, &schema, &name)?;
                }
            }
            return Ok(ExecutionResult::Altered);
        },
        // ADD CHECK: validate the existing rows satisfy the predicate (NULL/TRUE pass,
        // only FALSE fails), then persist the canonical predicate SQL so every later write enforces
        // it. The analyzer already type-checked `predicate` against this table's columns.
        AlterTablePlan::AddCheck {
            table,
            name,
            predicate_sql,
            predicate,
        } => {
            let _fresh = lock_for_validation(&table, engine, txn)?;
            for row in &scan_rows(&table, engine, txn)? {
                if matches!(eval::eval(&predicate, row)?, ast::Value::Bool(false)) {
                    return Err(nusadb_core::Error::ConstraintViolation(format!(
                        "check constraint \"{}\" is violated by an existing row in \"{}\"",
                        name, table.name
                    ))
                    .into());
                }
            }
            engine.add_check_constraint(txn, table.id, &name, predicate_sql.as_bytes())?;
            propagate_to_existing_partitions(&table, engine, txn)?;
            return Ok(ExecutionResult::Altered);
        },
        // ADD EXCLUDE: hold the table, check that no two existing rows conflict (23P01), then
        // persist the constraint and build its backing index.
        AlterTablePlan::AddExclusion {
            table,
            name,
            spec_sql,
            deferral,
        } => {
            let key = crate::analyzer::qualified_display(&table.schema, &table.name);
            if super::partition::has_any(engine, txn)?
                && super::partition::parent_key_parts(engine, txn, &key)?.is_some()
            {
                return Err(Error::Unsupported(
                    "an EXCLUDE constraint on a partitioned table is not supported (declare it \
                     on each partition)"
                        .to_owned(),
                ));
            }
            let _fresh = lock_for_validation(&table, engine, txn)?;
            super::exclusion::add_to_existing(&table, &name, &spec_sql, engine, txn)?;
            super::deferred::declare(
                engine,
                txn,
                super::deferred::Kind::Exclusion,
                table.id,
                &name,
                None,
                deferral,
            )?;
            return Ok(ExecutionResult::Altered);
        },
        AlterTablePlan::AlterConstraint {
            table,
            name,
            deferral,
        } => {
            let _held = lock_for_validation(&table, engine, txn)?;
            refuse_changing_inherited_constraint(
                table.id,
                &name,
                InheritedChange::Alter,
                engine,
                txn,
            )?;
            alter_constraint(&table, &name, deferral, engine, txn)?;
            return Ok(ExecutionResult::Altered);
        },
        // ATTACH PARTITION: validate + record the bound and the child→parent edge (via the same
        // registration path CREATE ... PARTITION OF uses), then confirm every existing child row falls
        // within the bound. A stray row errors and the rollback-aware DDL unwinds the registration.
        AlterTablePlan::AttachPartition {
            parent,
            partition,
            bound,
        } => {
            // Partition metadata is keyed by the schema-qualified name (bare = `public`).
            let partition_key =
                crate::analyzer::qualified_display(&partition.schema, &partition.name);
            let parent_key = crate::analyzer::qualified_display(&parent.schema, &parent.name);
            if let Some(existing) = super::partition::partition_parent(engine, txn, &partition_key)?
            {
                return Err(Error::InvalidStatement(format!(
                    "table \"{}\" is already a partition of \"{existing}\"",
                    partition.name
                )));
            }
            if partition_key == parent_key {
                return Err(Error::InvalidStatement(
                    "a table cannot be attached as a partition of itself".to_owned(),
                ));
            }
            // Under sub-partitioning the child may itself be a partitioned parent, so attaching a
            // table above its own subtree would close a cycle (routing/expansion would never
            // terminate). Walk the parent's ancestor chain; finding the child there is a cycle.
            let mut ancestor = Some(parent_key);
            while let Some(current) = ancestor {
                if current == partition_key {
                    return Err(Error::InvalidStatement(format!(
                        "attaching \"{}\" under \"{}\" would create a partition cycle",
                        partition.name, parent.name
                    )));
                }
                ancestor = super::partition::partition_parent(engine, txn, &current)?;
            }
            let def = TableDef {
                schema: partition.schema.clone(),
                name: partition.name.clone(),
                columns: partition.columns.clone(),
            };
            let part = crate::planner::PartitionOfPlan {
                parent: parent.name.clone(),
                parent_schema: parent.schema.clone(),
                bound,
            };
            super::trigger::check_attach_trigger_names(
                &parent.schema,
                &parent.name,
                &partition.schema,
                &partition.name,
                engine,
                txn,
            )?;
            check_attach_generated_columns(&parent, &partition, engine, txn)?;
            register_partition(&def, &part, engine, txn)?;
            let _fresh = lock_for_validation(&partition, engine, txn)?;
            validate_attach_rows(&parent, &partition, engine, txn)?;
            propagate_parent_constraints(
                &def,
                partition.id,
                &part.parent_schema,
                &part.parent,
                true,
                engine,
                txn,
            )?;
            // An attached table that is itself partitioned holds no rows: its partitions do, and
            // they take the constraints (checked against their rows) from it in turn.
            propagate_to_existing_partitions(&partition, engine, txn)?;
            // A key the parent enforces across its partitions: the attached rows' keys must not
            // meet an equal key in another partition.
            super::global_unique::validate_attached(&partition, engine, txn)?;
            // The partitioned table's indexes: an equivalent index of the attached table is
            // adopted, a missing one is built over its rows.
            super::partition_index::joined(&parent, &partition, engine, txn)?;
            return Ok(ExecutionResult::Altered);
        },
        // DETACH PARTITION: confirm the child really is a partition of this parent, then sever just
        // that link (its partition-catalog row and its child→parent edge). The table and its rows
        // survive as an independent table.
        AlterTablePlan::DetachPartition {
            parent,
            parent_schema,
            partition,
            partition_schema,
        } => {
            // Partition metadata and edges are keyed by the schema-qualified name.
            let partition_key = crate::analyzer::qualified_display(&partition_schema, &partition);
            let parent_key = crate::analyzer::qualified_display(&parent_schema, &parent);
            match super::partition::partition_parent(engine, txn, &partition_key)? {
                Some(actual) if actual == parent_key => {},
                _ => {
                    return Err(Error::InvalidStatement(format!(
                        "table \"{partition}\" is not a partition of \"{parent}\""
                    )));
                },
            }
            // Leaving the parent changes which rows the parent holds, so the partition is taken
            // exclusively like any change to its shape (a prepared transaction's refuses it).
            if let Some(detached) =
                engine.lookup_table_as_of_in(txn, &partition_schema, &partition)?
            {
                lock_one_for_validation(detached.id, engine, txn)?;
                // The detached table keeps its indexes as its own.
                if let Some(parent) = engine.lookup_table_as_of_in(txn, &parent_schema, &parent)? {
                    super::partition_index::detached(&parent, &detached, engine, txn)?;
                }
            }
            super::partition::remove_partition_entry(engine, txn, &partition_key)?;
            super::inheritance::remove_edge(engine, txn, &partition_key, &parent_key)?;
            return Ok(ExecutionResult::Altered);
        },
        AlterTablePlan::Apply { table, op } => (table, op),
    };
    run_column_change(&table, &op, engine, txn)?;
    Ok(ExecutionResult::Altered)
}

/// Apply one column change to `table` and to the partitions and inheritance children below it.
///
/// A dropped column takes the generated columns computed from it along: each is dropped first,
/// the way its own `DROP COLUMN` would drop it, and then the column itself.
fn run_column_change(
    table: &TableSchema,
    op: &AlterColumnOp,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if let AlterColumnOp::DropColumn { index, cascade } = op {
        let name = column_name(table, *index)?;
        let generated = super::column_deps::generated_dependents(table, &name, engine, txn)?;
        if !generated.is_empty() {
            if generated.len() + 1 >= table.columns.len() {
                return Err(Error::InvalidTableDefinition(format!(
                    "dropping column \"{name}\" would also drop every generated column computed \
                     from it and leave \"{}\" with no columns",
                    table.name
                )));
            }
            for column in generated.iter().chain(std::iter::once(&name)) {
                let now = reread_table(table, engine, txn)?;
                if let Some(index) = now.columns.iter().position(|c| &c.name == column) {
                    let drop = AlterColumnOp::DropColumn {
                        index,
                        cascade: *cascade,
                    };
                    apply_column_change(&now, &drop, engine, txn)?;
                }
            }
            return Ok(());
        }
    }
    apply_column_change(table, op, engine, txn)
}

/// [`run_column_change`] for one column, with no generated columns to take along.
fn apply_column_change(
    table: &TableSchema,
    op: &AlterColumnOp,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    // A column change on a table with partitions or inheritance children applies to each of
    // them too: their rows are read through it, so their columns must stay its columns.
    refuse_inherited_column_change(table, op, engine, txn)?;
    let below = column_change_descendants(table, op, engine, txn)?;
    // Every table the change reaches is held before any of their rows is checked or rewritten
    // (`SET NOT NULL`, a type change): a writer's row committed between the check and the change
    // would otherwise escape it.
    lock_one_for_validation(table.id, engine, txn)?;
    for (child, _) in &below {
        lock_one_for_validation(child.id, engine, txn)?;
    }
    let _fresh = fresh_reads(engine, txn)?;
    let renamed = match op {
        AlterColumnOp::RenameColumn { index, to } => {
            Some((column_name(table, *index)?, to.clone()))
        },
        _ => None,
    };
    apply_column_op(table, op, engine, txn)?;
    for (child, child_op) in &below {
        apply_column_op(child, child_op, engine, txn)?;
    }
    // A dropped column takes its comment, and those of the indexes and constraints on it.
    if matches!(op, AlterColumnOp::DropColumn { .. }) {
        for t in std::iter::once(table).chain(below.iter().map(|(child, _)| child)) {
            super::comment::prune_table(engine, txn, &t.schema, &t.name)?;
        }
    }
    // A renamed partition-key column keeps partitioning its tables under the new name.
    if let Some((from, to)) = renamed
        && super::partition::has_any(engine, txn)?
    {
        for tree_table in std::iter::once(table).chain(below.iter().map(|(child, _)| child)) {
            let key = crate::analyzer::qualified_display(&tree_table.schema, &tree_table.name);
            super::partition::rename_key_column(engine, txn, &key, &from, &to)?;
        }
    }
    Ok(())
}

/// Apply one column change to `table` alone.
fn apply_column_op(
    table: &TableSchema,
    op: &AlterColumnOp,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    // SET/DROP DEFAULT are SQL-layer column-default catalog edits — no engine layout change.
    match op {
        AlterColumnOp::SetDefault {
            column,
            default_sql,
        } => {
            super::coldefault::set_bound_default(table, column, default_sql, engine, txn)?;
            return Ok(());
        },
        // Dropping the default of a SERIAL or identity column drops the sequence it drew from:
        // nothing else records that the column owns it.
        AlterColumnOp::DropDefault { column } => {
            let key = super::coldefault::catalog_key(&table.schema, &table.name);
            super::coldefault::drop_default_and_sequence(&key, column, engine, txn)?;
            return Ok(());
        },
        _ => {},
    }

    if let AlterColumnOp::AddColumn(column) = op
        && let Some(udt) = &column.udt_name
        && super::lookup_composite(engine, txn, udt)?.is_none()
    {
        return add_enum_or_domain_column(table, column, udt, engine, txn);
    }
    let old_types = column_types(table);
    let core_op = match op {
        AlterColumnOp::AddColumn(column) => {
            let element = ADDED_ARRAY_ELEMENT.with(std::cell::Cell::get);
            rewrite_add_column(table, column, &old_types, element, engine, txn)?;
            AlterOp::AddColumn(ColumnDef {
                name: column.name.clone(),
                ty: column.ty,
                nullable: column.nullable,
            })
        },
        AlterColumnOp::DropColumn { index, cascade } => {
            let name = column_name(table, *index)?;
            // What depends on the column: refused or dropped from outside the table, dropped
            // from inside it.
            super::column_deps::drop_column_dependents(table, *index, *cascade, engine, txn)?;
            // The column's type-range checks go with it; left behind, they would name a column the
            // next write cannot find.
            for (check, _) in synthetic_type_checks_on_column(table, &name, engine, txn)? {
                engine.drop_constraint(txn, table.id, &check)?;
            }
            rewrite_drop_column(table, *index, &old_types, engine, txn)?;
            // Clear any persisted default for the dropped column, so a later re-add of the same
            // name does not inherit the stale default (the catalog keys by column name), and the
            // sequence of a SERIAL or identity column with it.
            let key = super::coldefault::catalog_key(&table.schema, &table.name);
            super::coldefault::drop_default_and_sequence(&key, &name, engine, txn)?;
            AlterOp::DropColumn { name }
        },
        AlterColumnOp::SetType { index, ty, checks } => {
            let column = column_name(table, *index)?;
            require_key_types_after_set_type(table, *index, *ty, engine, txn)?;
            // The old type's width or length check goes; the new type's (if any) replaces it once
            // the rows hold the new type.
            for (check, _) in synthetic_type_checks_on_column(table, &column, engine, txn)? {
                engine.drop_constraint(txn, table.id, &check)?;
            }
            // A temporal type with fewer than six fractional digits rounds the rows to them.
            let mut precision = None;
            for check in checks {
                if let Some((_, p)) = dml::time_precision_check(&check.predicate_sql)? {
                    precision = Some(p);
                }
            }
            rewrite_set_type(table, *index, *ty, precision, &old_types, engine, txn)?;
            engine.alter_table(
                txn,
                table.id,
                &AlterOp::AlterColumnType {
                    column: column.clone(),
                    ty: *ty,
                },
            )?;
            add_type_checks(table, &column, checks, engine, txn)?;
            // A sequence-backed column follows its type: its sequence stops at the new type's
            // maximum (read from the range check just added), so a narrower type is refused when
            // the sequence has already gone past it.
            super::coldefault::check_sequence_fits_type(table, &column, engine, txn)?;
            // The new type can make distinct values equal (`1.4` and `1.2` as `int`, `'ab'` and
            // `'ac'` as `char(1)`), so the exclusion constraints are checked again over the
            // rewritten rows (the caller holds the table and reads fresh): 23P01 refuses the change.
            let altered = reread_table(table, engine, txn)?;
            super::exclusion::revalidate_table(&altered, engine, txn)?;
            return Ok(());
        },
        AlterColumnOp::RenameColumn { index, to } => {
            return rename_column(table, *index, to, engine, txn);
        },
        AlterColumnOp::SetNotNull { index } => {
            ensure_no_nulls(table, *index, engine, txn)?;
            AlterOp::SetNotNull {
                column: column_name(table, *index)?,
            }
        },
        AlterColumnOp::DropNotNull { index } => AlterOp::DropNotNull {
            column: column_name(table, *index)?,
        },
        // Handled (and returned) above — they touch only the SQL-layer default catalog.
        AlterColumnOp::SetDefault { .. } | AlterColumnOp::DropDefault { .. } => {
            unreachable!("SET/DROP DEFAULT is handled before the engine-op match")
        },
    };

    engine.alter_table(txn, table.id, &core_op)?;
    Ok(())
}

/// Refuse `ALTER COLUMN ... TYPE ty` on column `index` of `table` when it would give an index of
/// the table a key type [`index_key::encode_index_key`] cannot encode. An index whose key could not
/// be encoded before the change is left alone.
fn require_key_types_after_set_type(
    table: &TableSchema,
    index: usize,
    ty: ColumnType,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let mut altered = table.clone();
    let Some(column) = altered.columns.get_mut(index) else {
        return Ok(());
    };
    column.ty = ty;
    for def in engine.list_indexes_as_of(txn, table.id)? {
        if index_key::require_key_types(table, &def.columns, &def.key_exprs).is_ok() {
            index_key::require_key_types(&altered, &def.columns, &def.key_exprs)?;
        }
    }
    Ok(())
}

/// The schema of the table `def` just created as `id`.
fn reread_table_by_id(
    id: nusadb_core::TableId,
    def: &nusadb_core::TableDef,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<TableSchema, Error> {
    engine
        .lookup_table_as_of_in(txn, &def.schema, &def.name)?
        .filter(|t| t.id == id)
        .ok_or_else(|| Error::Internal(format!("table \"{}\" vanished mid-create", def.name)))
}

/// `table` as the catalog has it now, after an earlier step of the same statement changed it.
pub(super) fn reread_table(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<TableSchema, Error> {
    engine
        .lookup_table_as_of_in(txn, &table.schema, &table.name)?
        .ok_or_else(|| Error::Internal(format!("table \"{}\" vanished mid-alter", table.name)))
}

/// Add the width or length checks `checks` (`(name, predicate SQL)`) of `column`'s new type to
/// `table` after an `ALTER COLUMN ... TYPE`, once every row holds the new type. A row already
/// holding a value the new type cannot hold refuses the change: `22003` for an integer out of the
/// new range, `22001` for a string longer than the new length.
fn add_type_checks(
    table: &TableSchema,
    column: &str,
    checks: &[crate::planner::TypeCheck],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if checks.is_empty() {
        return Ok(());
    }
    let current = reread_table(table, engine, txn)?;
    let rows = scan_rows(&current, engine, txn)?;
    for check in checks {
        let predicate = crate::analyzer::analyze_check_predicate(
            &check.predicate_sql,
            &current,
            &dml::EmptyCatalog,
        )?;
        for row in &rows {
            if matches!(eval::eval(&predicate, row)?, ast::Value::Bool(false)) {
                let sqlstate = check.sqlstate;
                let what = if sqlstate == "22001" {
                    "is too long"
                } else {
                    "is out of range"
                };
                return Err(Error::Coded {
                    message: format!(
                        "a value in column \"{column}\" of \"{}\" {what} for its new type",
                        table.name
                    ),
                    sqlstate,
                });
            }
        }
        engine.add_check_constraint(txn, table.id, &check.name, check.predicate_sql.as_bytes())?;
    }
    Ok(())
}

/// `RENAME COLUMN`: the column at `index` of `table` takes the name `to`, and everything the table
/// files under the old name follows it.
fn rename_column(
    table: &TableSchema,
    index: usize,
    to: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let from = column_name(table, index)?;
    refuse_rename_with_dependents(table, &from, engine, txn)?;
    // The table's own indexes and constraints naming the column come off it here and go
    // back on under the new name below.
    let detached = super::column_deps::detach_for_rename(table, &from, engine, txn)?;
    // The engine's synthetic type-check(s) on this column name it in their predicate, so they
    // must move with the rename. They cannot be regenerated from the column's runtime type
    // (the declared width lives only in the predicate; every integer stores as i64), so the
    // stored predicate is rewritten by re-quoting the new name. Drop before the rename, re-add
    // after, all in this txn: drop clears the old dependency, the rename lands, the rewritten
    // check re-enforces the same bound under the new name.
    let synthetic = synthetic_type_checks_on_column(table, &from, engine, txn)?;
    for c in &synthetic {
        engine.drop_constraint(txn, table.id, &c.0)?;
    }
    engine.alter_table(
        txn,
        table.id,
        &AlterOp::RenameColumn {
            from: from.clone(),
            to: to.to_owned(),
        },
    )?;
    for (old_name, predicate) in &synthetic {
        // Re-name by replacing only the column stem, so a per-check disambiguator suffix
        // (`…_0`, `…_1` on a multi-CHECK DOMAIN column) is preserved and two checks on one
        // renamed column cannot collide on the same new name.
        let old_stem = format!("{}{from}", crate::SYNTHETIC_TYPE_CHECK_PREFIX);
        let new_stem = format!("{}{to}", crate::SYNTHETIC_TYPE_CHECK_PREFIX);
        let new_name = old_name.replacen(&old_stem, &new_stem, 1);
        let new_predicate = predicate.replace(&format!("\"{from}\""), &format!("\"{to}\""));
        engine.add_check_constraint(txn, table.id, &new_name, new_predicate.as_bytes())?;
    }
    // The column's own DEFAULT (or SERIAL / identity / generated sentinel) is filed under
    // the column name; re-file it under the new name so an INSERT keeps filling it. A
    // serial's backing sequence keeps its old name.
    let key = super::coldefault::catalog_key(&table.schema, &table.name);
    for (owner, sql) in super::coldefault::load_defaults(&key, engine, txn)? {
        if owner == from {
            super::coldefault::drop_default(&key, &from, engine, txn)?;
            super::coldefault::set_default(&key, to, &sql, engine, txn)?;
        }
    }
    super::comment::rename_column(engine, txn, &table.schema, &table.name, &from, to)?;
    super::column_deps::reattach_after_rename(detached, table, &from, to, engine, txn)
}

/// Add the type-range check `name` (`predicate_sql`) of a column just added to `table` to every
/// partition and inheritance child below it that does not have it, validating their rows.
fn copy_type_check_below(
    table: &TableSchema,
    name: &str,
    predicate_sql: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if !super::inheritance::has_any(engine, txn)? {
        return Ok(());
    }
    let key = crate::analyzer::qualified_display(&table.schema, &table.name);
    for child_key in super::inheritance::descendants(engine, txn, &key)? {
        super::temp_schemas::check_key_pinned(engine, txn, &child_key)?;
        let (schema, child_name) = crate::analyzer::split_qualified(&child_key);
        let Some(child) = engine.lookup_table_as_of_in(
            txn,
            schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
            child_name,
        )?
        else {
            continue;
        };
        if engine
            .list_constraints_as_of(txn, child.id)?
            .iter()
            .any(|c| c.name == name)
        {
            continue;
        }
        let predicate =
            crate::analyzer::analyze_check_predicate(predicate_sql, &child, &dml::EmptyCatalog)?;
        for row in &scan_rows(&child, engine, txn)? {
            if matches!(eval::eval(&predicate, row)?, ast::Value::Bool(false)) {
                return Err(nusadb_core::Error::ConstraintViolation(format!(
                    "check constraint \"{name}\" is violated by an existing row in \"{}\"",
                    child.name
                ))
                .into());
            }
        }
        engine.add_check_constraint(txn, child.id, name, predicate_sql.as_bytes())?;
    }
    Ok(())
}

/// The column a column change names, by name (`None` for `ADD COLUMN`, which names a new one).
fn changed_column(table: &TableSchema, op: &AlterColumnOp) -> Result<Option<String>, Error> {
    Ok(match op {
        AlterColumnOp::AddColumn(_) => None,
        AlterColumnOp::DropColumn { index, .. }
        | AlterColumnOp::RenameColumn { index, .. }
        | AlterColumnOp::SetType { index, .. }
        | AlterColumnOp::SetNotNull { index }
        | AlterColumnOp::DropNotNull { index } => Some(column_name(table, *index)?),
        AlterColumnOp::SetDefault { column, .. } | AlterColumnOp::DropDefault { column } => {
            Some(column.clone())
        },
    })
}

/// Refuse a column change made directly on a partition or an inheritance child that would part
/// it from its parent: a partition takes every column from its parent, so it cannot add, drop,
/// rename or retype one; an inheritance child may add its own columns, but not drop, rename or
/// retype one its parent has; and neither may drop a `NOT NULL` its parent declares.
fn refuse_inherited_column_change(
    table: &TableSchema,
    op: &AlterColumnOp,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if !super::inheritance::has_any(engine, txn)? {
        return Ok(());
    }
    let key = crate::analyzer::qualified_display(&table.schema, &table.name);
    let parents = super::inheritance::direct_parents(engine, txn, &key)?;
    if parents.is_empty() {
        return Ok(());
    }
    let refused = |message: String| {
        Err(Error::Coded {
            message,
            sqlstate: "42P16", // invalid_table_definition
        })
    };
    if let AlterColumnOp::AddColumn(column) = op {
        if super::partition::partition_parent(engine, txn, &key)?.is_some() {
            return refused(format!(
                "cannot add column \"{}\" to partition \"{}\"; add it to the partitioned table",
                column.name, table.name
            ));
        }
        return Ok(());
    }
    let Some(name) = changed_column(table, op)? else {
        return Ok(());
    };
    for parent_key in parents {
        let (schema, parent_name) = crate::analyzer::split_qualified(&parent_key);
        let Some(parent) = engine.lookup_table_as_of_in(
            txn,
            schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
            parent_name,
        )?
        else {
            continue;
        };
        let Some(inherited) = parent.columns.iter().find(|c| c.name == name) else {
            continue;
        };
        let what = match op {
            AlterColumnOp::DropColumn { .. } => "drop",
            AlterColumnOp::RenameColumn { .. } => "rename",
            AlterColumnOp::SetType { .. } => "change the type of",
            AlterColumnOp::DropNotNull { .. } if !inherited.nullable => {
                return refused(format!(
                    "column \"{name}\" of \"{}\" is NOT NULL in its parent \"{}\"",
                    table.name, parent.name
                ));
            },
            _ => continue,
        };
        return refused(format!(
            "cannot {what} inherited column \"{name}\" of \"{}\"; change it on \"{}\"",
            table.name, parent.name
        ));
    }
    Ok(())
}

/// The partitions and inheritance children below `table`, each with the column change `op` as it
/// applies to it: the same change, naming the column by its position there. A child that lacks the
/// column is left alone, and so is one that already has a column `ADD COLUMN` adds, with the same
/// type (an inheritance child may declare it itself). A column in the partition key of the table
/// or of a partitioned table below it cannot be dropped, renamed or retyped.
fn column_change_descendants(
    table: &TableSchema,
    op: &AlterColumnOp,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(TableSchema, AlterColumnOp)>, Error> {
    let key = crate::analyzer::qualified_display(&table.schema, &table.name);
    let name = changed_column(table, op)?;
    let reshapes = matches!(
        op,
        AlterColumnOp::DropColumn { .. }
            | AlterColumnOp::RenameColumn { .. }
            | AlterColumnOp::SetType { .. }
    );
    // The table's own partition key, even before it has partitions.
    let renaming = matches!(op, AlterColumnOp::RenameColumn { .. });
    if reshapes && let Some(name) = &name {
        refuse_partition_key_column(&key, name, renaming, engine, txn)?;
    }
    if !super::inheritance::has_any(engine, txn)? {
        return Ok(Vec::new());
    }
    let below = super::inheritance::descendants(engine, txn, &key)?;
    if below.is_empty() {
        return Ok(Vec::new());
    }
    // The change would reach another session's temporary table below this one.
    for child_key in &below {
        super::temp_schemas::check_key_pinned(engine, txn, child_key)?;
    }
    if reshapes && let Some(name) = &name {
        for partitioned in &below {
            refuse_partition_key_column(partitioned, name, renaming, engine, txn)?;
        }
    }
    let mut out = Vec::with_capacity(below.len());
    for child_key in below {
        let (schema, child_name) = crate::analyzer::split_qualified(&child_key);
        let Some(child) = engine.lookup_table_as_of_in(
            txn,
            schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA),
            child_name,
        )?
        else {
            continue;
        };
        let position = |name: &str| child.columns.iter().position(|c| c.name == name);
        let child_op = match (op, name.as_deref().and_then(position)) {
            (AlterColumnOp::AddColumn(column), _) => {
                match child.columns.iter().find(|c| c.name == column.name) {
                    Some(existing) if existing.ty == column.ty => continue,
                    Some(_) => {
                        return Err(Error::Coded {
                            message: format!(
                                "child table \"{}\" has a column \"{}\" of a different type",
                                child.name, column.name
                            ),
                            sqlstate: "42804", // datatype_mismatch
                        });
                    },
                    None => AlterColumnOp::AddColumn(column.clone()),
                }
            },
            (_, None) => continue,
            (AlterColumnOp::DropColumn { cascade, .. }, Some(index)) => AlterColumnOp::DropColumn {
                index,
                cascade: *cascade,
            },
            (AlterColumnOp::RenameColumn { to, .. }, Some(index)) => AlterColumnOp::RenameColumn {
                index,
                to: to.clone(),
            },
            (AlterColumnOp::SetType { ty, checks, .. }, Some(index)) => AlterColumnOp::SetType {
                index,
                ty: *ty,
                checks: checks.clone(),
            },
            (AlterColumnOp::SetNotNull { .. }, Some(index)) => AlterColumnOp::SetNotNull { index },
            (AlterColumnOp::DropNotNull { .. }, Some(index)) => {
                AlterColumnOp::DropNotNull { index }
            },
            (
                AlterColumnOp::SetDefault {
                    column,
                    default_sql,
                },
                Some(_),
            ) => AlterColumnOp::SetDefault {
                column: column.clone(),
                default_sql: default_sql.clone(),
            },
            (AlterColumnOp::DropDefault { column }, Some(_)) => AlterColumnOp::DropDefault {
                column: column.clone(),
            },
        };
        out.push((child, child_op));
    }
    Ok(out)
}

/// Refuse dropping, renaming or retyping `column` when the partitioned table at `key` (if it is
/// one) partitions by it: its partitions' bounds are written in that column.
fn refuse_partition_key_column(
    key: &str,
    column: &str,
    renaming: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(parts) = super::partition::parent_key_parts(engine, txn, key)? else {
        return Ok(());
    };
    // A rename carries a plain key column along (the recorded key is renamed with it); only an
    // expression key, whose stored SQL names the column, stands in its way.
    let named = parts.iter().any(|part| match part {
        super::partition::KeyPart::Column(c) => !renaming && c == column,
        super::partition::KeyPart::Expression(sql) => sql_mentions_column(sql, column),
    });
    if named {
        return Err(Error::Coded {
            message: format!(
                "column \"{column}\" is part of the partition key of \"{key}\" and cannot be \
                 dropped, renamed or have its type changed"
            ),
            sqlstate: "42P16", // invalid_table_definition
        });
    }
    Ok(())
}

/// Validate that `table`'s existing rows satisfy a `PRIMARY KEY`/`UNIQUE` constraint about to be
/// added over `columns`. `PRIMARY KEY` additionally requires every key column to be
/// non-`NULL`. Uniqueness is checked with the same total order (`unique_key_cmp`) the runtime
/// enforcement uses, so a constraint added here behaves identically on later writes.
fn validate_add_unique_constraint(
    table: &TableSchema,
    columns: &[String],
    primary: bool,
    nulls_not_distinct: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let ordinals = dml::constraint_ordinals(table, columns)?;
    let rows = scan_rows(table, engine, txn)?;
    if primary {
        for row in &rows {
            for (&ordinal, name) in ordinals.iter().zip(columns) {
                if matches!(row.get(ordinal), Some(ast::Value::Null) | None) {
                    return Err(nusadb_core::Error::ConstraintViolation(format!(
                        "column \"{name}\" contains NULL values; cannot add PRIMARY KEY"
                    ))
                    .into());
                }
            }
        }
    }
    let mut keys: Vec<Vec<ast::Value>> = rows
        .iter()
        .filter_map(|row| dml::unique_key(row, &ordinals, nulls_not_distinct))
        .collect();
    keys.sort_by(|a, b| dml::unique_key_cmp(a, b));
    if keys.windows(2).any(
        |pair| matches!(pair, [a, b] if dml::unique_key_cmp(a, b) == std::cmp::Ordering::Equal),
    ) {
        let kind = if primary { "primary key" } else { "unique" };
        return Err(nusadb_core::Error::ConstraintViolation(format!(
            "existing rows violate the {kind} constraint on ({})",
            columns.join(", ")
        ))
        .into());
    }
    Ok(())
}

/// Append the new column's slot to every stored row. A `DEFAULT
/// <expr>` backfills every existing row with the default's (constant) value and is persisted so
/// later inserts fill it too; a column with no default is backfilled with `NULL`. A `NOT NULL`
/// column is allowed only with a default (which fills the rows) or on an empty table — a
/// `NOT NULL` add with no default on a non-empty table is rejected (parity with the reference engine).
/// `ADD COLUMN` of a column of an enum or a domain: the column `CREATE TABLE` declares of it. An
/// enum column holds the enum's values; a domain column holds the domain's base type under the
/// domain's `NOT NULL` and checks. The rows already there take the column's default, checked as a
/// write of it is.
///
/// # Errors
/// `42704` when `udt` names no type; `22P02` for a default that is no label of the enum; `22003`
/// for a default outside the range of a domain over `SMALLINT` or `INTEGER`; `23514` for a default
/// the domain's checks refuse; storage errors.
fn add_enum_or_domain_column(
    table: &TableSchema,
    column: &ast::ColumnDef,
    udt: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let mut column = column.clone();
    let mut domain_checks = Vec::new();
    let mut array_element = None;
    let is_enum = super::lookup_enum(engine, txn, udt)?.is_some();
    if is_enum {
        column.ty = ColumnType::Enum;
    } else if let Some(domain) = super::lookup_domain(engine, txn, udt)? {
        column.ty = crate::parser::parse_column_type(&domain.base_type_sql)?;
        column.nullable = column.nullable && !domain.not_null;
        domain_checks.extend(super::int_width_check(&column.name, column.ty));
        if let Some((name, predicate)) =
            crate::parser::array_element_type_check(&column.name, &domain.base_type_sql)?
        {
            array_element = dml::narrowed_array_check(&predicate)?.map(|(_, elem)| elem);
            domain_checks.push((name, predicate));
        }
        for (i, check) in domain.checks.iter().enumerate() {
            domain_checks.push((
                format!("{}{}_{i}", crate::SYNTHETIC_TYPE_CHECK_PREFIX, column.name),
                crate::parser::substitute_check_value(check, &column.name)?,
            ));
        }
    } else {
        return Err(Error::ObjectNotFound(format!(
            "type \"{udt}\" does not exist"
        )));
    }
    rewrite_add_column(
        table,
        &column,
        &column_types(table),
        array_element,
        engine,
        txn,
    )?;
    engine.alter_table(
        txn,
        table.id,
        &AlterOp::AddColumn(ColumnDef {
            name: column.name.clone(),
            ty: column.ty,
            nullable: column.nullable,
        }),
    )?;
    if is_enum {
        super::store_enum_column(engine, txn, &table.schema, &table.name, &column.name, udt)?;
    }
    if domain_checks.is_empty() {
        return Ok(());
    }
    let current = reread_table(table, engine, txn)?;
    let rows = scan_rows(&current, engine, txn)?;
    for (name, predicate_sql) in &domain_checks {
        let predicate =
            crate::analyzer::analyze_check_predicate(predicate_sql, &current, &dml::EmptyCatalog)?;
        let width_check = *name == format!("{}{}", crate::SYNTHETIC_TYPE_CHECK_PREFIX, column.name);
        for row in &rows {
            if matches!(eval::eval(&predicate, row)?, ast::Value::Bool(false)) {
                if width_check {
                    return Err(Error::Coded {
                        message: if column.ty == ColumnType::SmallInt {
                            "smallint out of range"
                        } else {
                            "integer out of range"
                        }
                        .to_owned(),
                        sqlstate: "22003",
                    });
                }
                return Err(nusadb_core::Error::ConstraintViolation(format!(
                    "value for domain {udt} violates check constraint \"{name}\" in a row of \"{}\"",
                    table.name
                ))
                .into());
            }
        }
        engine.add_check_constraint(txn, table.id, name, predicate_sql.as_bytes())?;
    }
    Ok(())
}

/// Add `column` to every row of `table`.
///
/// Each row takes the column's default, or its generated value, brought to the column's type as a
/// write brings it. A value longer than a `VARCHAR(n)` or
/// `CHAR(n)` column takes is refused (`22001`), one out of a `NUMERIC(p, s)` column's range or of
/// `array_element`, the declared element of an array column, is refused (`22003`), and so is one a
/// `BIT(n)` column does not fit. The default is checked this way even when the table has no rows,
/// unless it is volatile (a row would take a value of its own) or it does not read as the column's
/// type; such a default is checked when a row takes it.
pub(super) fn rewrite_add_column(
    table: &TableSchema,
    column: &ast::ColumnDef,
    old_types: &[ColumnType],
    array_element: Option<ColumnType>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let mut new_types = old_types.to_vec();
    new_types.push(column.ty);
    let key = super::coldefault::catalog_key(&table.schema, &table.name);
    // A STORED generated column is computed from each row's other columns, so existing rows are
    // backfilled row by row; every later write recomputes it from the sentinel persisted below.
    if let Some(generated) = &column.generated {
        let expr = generated_add_column_expr(table, column, &generated.sql, engine, txn)?;
        let labels = enum_labels_of(column, engine, txn)?;
        super::coldefault::set_default(
            &key,
            &column.name,
            &super::coldefault::generated_default_sql(&generated.sql),
            engine,
            txn,
        )?;
        let index_targets = dml::secondary_index_targets(table, engine, txn)?;
        for (tid, mut row) in scan_table(table, engine, txn)? {
            row.push(ast::Value::Null);
            let mut value = eval::eval(&expr, &row)?;
            // Stored as the column's type, as a write stores it (an array into a TEXT column is
            // its text form).
            row::adopt_column_type(&mut value, column.ty)?;
            fit_added_value(&mut value, column.ty, array_element, labels.as_ref())?;
            if !column.nullable && matches!(value, ast::Value::Null) {
                return Err(Error::NotNullViolation {
                    column: column.name.clone(),
                });
            }
            if let Some(slot) = row.last_mut() {
                *slot = value;
            }
            let bytes = row::encode(&row, &new_types)?;
            let new_tid = engine.update(txn, table.id, tid, &bytes)?;
            dml::insert_into_indexes(&index_targets, &row, new_tid, engine, txn)?;
        }
        return Ok(());
    }
    // The value existing rows get for the new column: its `DEFAULT <expr>` evaluated once (a
    // default references no other column, so it is a constant across rows), else `NULL`
    // (the reference engine backfills existing rows with the default, e.g.
    // `ADD COLUMN b INT DEFAULT 9` fills every old row with 9, not NULL). SERIAL columns are
    // refused by the analyzer and never reach here.
    // Whether the table has a row, read at most once (short-circuit: the table is not
    // materialized just to test non-emptiness).
    let mut rows_seen = None;
    let mut has_rows = || -> Result<bool, Error> {
        if let Some(seen) = rows_seen {
            return Ok(seen);
        }
        let seen = engine.scan(txn, table.id)?.try_next()?.is_some();
        rows_seen = Some(seen);
        Ok(seen)
    };
    // Each sequence the default names is bound now and stored qualified.
    let bound_default = super::coldefault::bind_added_default(table, column, engine, txn)?;
    let backfill = match &bound_default {
        Some(sql) => {
            let typed = crate::analyzer::analyze_default_expr(
                sql,
                column.ty,
                &super::coldefault::StoredExprCatalog { engine, txn },
            )?;
            if super::ops::contains_sequence_function(&typed) {
                return backfill_drawing_default(
                    table,
                    column,
                    sql,
                    &new_types,
                    array_element,
                    engine,
                    txn,
                );
            }
            let mut value = eval::eval(&typed, &Vec::new())?;
            // Stored as the column's type, as an `INSERT` taking the default stores it (an array
            // into a TEXT column is its text form, a label into an enum column its value).
            row::adopt_column_type(&mut value, column.ty)?;
            // A quoted integer out of a `SMALLINT` or `INTEGER` column's range is refused, rows or
            // not, as it is when the column is declared by `CREATE TABLE`.
            if let ast::Value::Text(text) = &value
                && let Some(error) = crate::analyzer::quoted_integer_range_error(text, column.ty)
            {
                return Err(error);
            }
            // With no row to fill, a volatile default is not one value (each row would take its
            // own), and one that does not read as the column's type is refused when a row takes it.
            if has_rows()?
                || (!crate::analyzer::expr_is_volatile(&typed)
                    && reads_as_column_type(&value, column.ty))
            {
                let labels = enum_labels_of(column, engine, txn)?;
                fit_added_value(&mut value, column.ty, array_element, labels.as_ref())?;
            }
            value
        },
        None => ast::Value::Null,
    };
    // A `NOT NULL` column with no default cannot backfill non-empty rows (the reference engine rejects it too); a
    // `NOT NULL DEFAULT <expr>` is fine — every row gets the default.
    if !column.nullable && matches!(backfill, ast::Value::Null) && has_rows()? {
        return Err(Error::NotNullViolation {
            column: column.name.clone(),
        });
    }
    // Persist the default so a later `INSERT` that omits the column also gets it (parity with the
    // reference engine), under the same schema-qualified key the insert path reads.
    if let Some(sql) = &bound_default {
        super::coldefault::set_default(&key, &column.name, sql, engine, txn)?;
    }
    // Re-index every rewritten row version: the rewrite supersedes each row under a new
    // tid, so without fresh entries every index of the table would lose all its rows to the
    // visibility filter. Ordinals are stable — the new column appends after the indexed ones.
    let index_targets = dml::secondary_index_targets(table, engine, txn)?;
    for (tid, mut row) in scan_table(table, engine, txn)? {
        row.push(backfill.clone());
        let bytes = row::encode(&row, &new_types)?;
        let new_tid = engine.update(txn, table.id, tid, &bytes)?;
        dml::insert_into_indexes(&index_targets, &row, new_tid, engine, txn)?;
    }
    Ok(())
}

/// Fill the column `ADD COLUMN` adds to `table` from a default that calls a sequence function
/// (`nextval('s')`), evaluated once for each existing row so that every row takes a value of its
/// own, as a row inserted later does, and persist the default.
fn backfill_drawing_default(
    table: &TableSchema,
    column: &ast::ColumnDef,
    sql: &str,
    new_types: &[ColumnType],
    array_element: Option<ColumnType>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let key = super::coldefault::catalog_key(&table.schema, &table.name);
    super::coldefault::set_default(&key, &column.name, sql, engine, txn)?;
    let labels = enum_labels_of(column, engine, txn)?;
    let index_targets = dml::secondary_index_targets(table, engine, txn)?;
    // Each row takes the default as an `INSERT` that omits the column takes it.
    let fill = super::coldefault::added_column_fill(table, column, sql, engine, txn)?;
    for (tid, mut row) in scan_table(table, engine, txn)? {
        crate::cancel::check()?;
        let mut value = fill.value(engine)?;
        row::adopt_column_type(&mut value, column.ty)?;
        fit_added_value(&mut value, column.ty, array_element, labels.as_ref())?;
        if !column.nullable && matches!(value, ast::Value::Null) {
            return Err(Error::NotNullViolation {
                column: column.name.clone(),
            });
        }
        row.push(value);
        let bytes = row::encode(&row, new_types)?;
        let new_tid = engine.update(txn, table.id, tid, &bytes)?;
        dml::insert_into_indexes(&index_targets, &row, new_tid, engine, txn)?;
    }
    Ok(())
}

thread_local! {
    /// The declared element of the array column the running `ADD COLUMN` adds, when that array is
    /// narrower than an array keeps; read where the column's default fills the rows.
    static ADDED_ARRAY_ELEMENT: std::cell::Cell<Option<ColumnType>> =
        const { std::cell::Cell::new(None) };
    /// The fractional digits of the temporal column the running `ADD COLUMN` adds, when it keeps
    /// fewer than six (`TIMESTAMP(0)`); read where the column's default fills the rows.
    static ADDED_TIME_PRECISION: std::cell::Cell<Option<u8>> =
        const { std::cell::Cell::new(None) };
}

/// The precision named by the synthetic precision check that `constraints` give the column `add`
/// adds, if any.
fn added_time_precision(
    add: &AlterTablePlan,
    constraints: &[AlterTablePlan],
) -> Result<Option<u8>, Error> {
    let AlterTablePlan::Apply {
        op: AlterColumnOp::AddColumn(column),
        ..
    } = add
    else {
        return Ok(None);
    };
    for constraint in constraints {
        if let AlterTablePlan::AddCheck {
            name,
            predicate_sql,
            ..
        } = constraint
            && name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
            && let Some((checked, precision)) = dml::time_precision_check(predicate_sql)?
            && checked == column.name
        {
            return Ok(Some(precision));
        }
    }
    Ok(None)
}

/// The element type named by the synthetic element check that `constraints` give the column `add`
/// adds, if any.
fn added_array_element(
    add: &AlterTablePlan,
    constraints: &[AlterTablePlan],
) -> Result<Option<ColumnType>, Error> {
    let AlterTablePlan::Apply {
        op: AlterColumnOp::AddColumn(column),
        ..
    } = add
    else {
        return Ok(None);
    };
    for constraint in constraints {
        if let AlterTablePlan::AddCheck {
            name,
            predicate_sql,
            ..
        } = constraint
            && name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
            && let Some((checked, element)) = dml::narrowed_array_check(predicate_sql)?
            && checked == column.name
        {
            return Ok(Some(element));
        }
    }
    Ok(None)
}

/// Whether `value`, a default evaluated for a column of type `ty`, reads as a value of the type with
/// no length, precision or range of its own: text the type parses (`'2026-01-02'` for a `DATE`),
/// or a value that is not text. A text value for a text, `VARCHAR`, `CHAR` or enum column reads as
/// one; its length or label is the column's to check.
fn reads_as_column_type(value: &ast::Value, ty: ColumnType) -> bool {
    let ast::Value::Text(text) = value else {
        return true;
    };
    let unbounded = match ty {
        ColumnType::Text | ColumnType::VarChar(_) | ColumnType::Char(_) | ColumnType::Enum => {
            return true;
        },
        ColumnType::Vector(_) => return crate::vector::parse(text).is_some(),
        ColumnType::Numeric { .. } => ColumnType::Numeric {
            precision: 0,
            scale: 0,
        },
        ColumnType::Bit(_) | ColumnType::VarBit(_) => ColumnType::VarBit(None),
        other => other,
    };
    row::encode(std::slice::from_ref(value), &[unbounded]).is_ok()
}

/// Bring a value about to fill an added column of type `ty` to the column's declared length, array
/// element and enum `labels` (the type's name and labels), and check that the column can store
/// it, as an `INSERT` does.
fn fit_added_value(
    value: &mut ast::Value,
    ty: ColumnType,
    array_element: Option<ColumnType>,
    labels: Option<&(String, Vec<String>)>,
) -> Result<(), Error> {
    row::coerce_char_length(value, ty)?;
    if let Some(elem) = array_element {
        row::fit_array_elements(value, elem)?;
    }
    if let Some((udt, labels)) = labels {
        row::coerce_enum(value, labels, udt)?;
    }
    if let Some(precision) = ADDED_TIME_PRECISION.with(std::cell::Cell::get) {
        dml::round_to_precision(value, ty, precision)?;
    }
    row::encode(std::slice::from_ref(value), &[ty])?;
    Ok(())
}

/// The typed generation expression of a STORED generated column being added to `table`, analyzed
/// against the table with the new column appended (so it evaluates over a row of the new width).
/// As at `CREATE TABLE`, it may read only the table's ordinary columns: neither another generated
/// column nor the new column itself.
/// The enum type of `column` and its labels, when it is an enum column.
fn enum_labels_of(
    column: &ast::ColumnDef,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<(String, Vec<String>)>, Error> {
    match &column.udt_name {
        Some(udt) if column.ty == ColumnType::Enum => {
            Ok(super::lookup_enum(engine, txn, udt)?.map(|labels| (udt.clone(), labels)))
        },
        _ => Ok(None),
    }
}

fn generated_add_column_expr(
    table: &TableSchema,
    column: &ast::ColumnDef,
    expr_sql: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<crate::planner::TypedExpr, Error> {
    let mut widened = table.clone();
    widened.columns.push(ColumnDef {
        name: column.name.clone(),
        ty: column.ty,
        nullable: column.nullable,
    });
    let expr = crate::analyzer::analyze_generated_expr(
        expr_sql,
        &widened,
        column.ty,
        &super::coldefault::StoredExprCatalog { engine, txn },
    )?;
    let generated = super::coldefault::generated_column_ordinals(table, engine, txn)?;
    let mut reads = Vec::new();
    crate::planner::collect_columns(&expr, &mut reads);
    if let Some(&bad) = reads
        .iter()
        .find(|&&ordinal| ordinal >= table.columns.len() || generated.contains(&ordinal))
    {
        return Err(Error::ColumnNotFound {
            table: table.name.clone(),
            column: widened
                .columns
                .get(bad)
                .map_or_else(String::new, |c| c.name.clone()),
        });
    }
    Ok(expr)
}

/// Drop the column at `index` from every stored row and re-encode under the
/// shortened layout.
pub(super) fn rewrite_drop_column(
    table: &TableSchema,
    index: usize,
    old_types: &[ColumnType],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let mut new_types = old_types.to_vec();
    new_types.remove(index);
    // Re-index against the POST-drop layout: ordinals shift past the removed column, and an
    // index on the dropped column itself no longer resolves — `secondary_index_targets` skips it
    // (the analyzer's plan-time skip keeps it from ever being scanned).
    let mut new_schema = table.clone();
    new_schema.columns.remove(index);
    let index_targets = dml::secondary_index_targets(&new_schema, engine, txn)?;
    for (tid, mut row) in scan_table(table, engine, txn)? {
        row.remove(index);
        let bytes = row::encode(&row, &new_types)?;
        let new_tid = engine.update(txn, table.id, tid, &bytes)?;
        dml::insert_into_indexes(&index_targets, &row, new_tid, engine, txn)?;
    }
    Ok(())
}

/// Cast the value at `index` in every stored row to the new column type and
/// re-encode. A value that cannot be converted surfaces the cast's typed error.
pub(super) fn rewrite_set_type(
    table: &TableSchema,
    index: usize,
    ty: ColumnType,
    precision: Option<u8>,
    old_types: &[ColumnType],
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let mut new_types = old_types.to_vec();
    *new_types
        .get_mut(index)
        .ok_or_else(|| internal_index(index))? = ty;
    // Re-index every rewritten row version against the table as it will be: an index over the
    // retyped column gets keys encoded from the cast values, matching what later query literals
    // of the new type probe with, and a partial index whose predicate reads the column decides
    // membership by the predicate under the new type (`v > '5'` compares text before a TEXT to INT
    // change and numbers after it). A row the new predicate leaves out has its entry dead-stamped,
    // as an UPDATE does; the old targets tell which rows the index held.
    let mut retyped = table.clone();
    retyped
        .columns
        .get_mut(index)
        .ok_or_else(|| internal_index(index))?
        .ty = ty;
    let old_targets = dml::secondary_index_targets(table, engine, txn)?;
    let new_targets = dml::secondary_index_targets(&retyped, engine, txn)?;
    for (tid, old_row) in scan_table(table, engine, txn)? {
        let mut row = old_row.clone();
        let old = row.get(index).ok_or_else(|| internal_index(index))?.clone();
        let mut cast = eval::cast_value(old, ty)?;
        if let Some(precision) = precision {
            dml::round_to_precision(&mut cast, ty, precision)?;
        }
        set_at(&mut row, index, cast)?;
        let bytes = row::encode(&row, &new_types)?;
        let new_tid = engine.update(txn, table.id, tid, &bytes)?;
        dml::resync_index_entries(
            &new_targets,
            Some((&old_targets, &old_row)),
            &row,
            new_tid,
            engine,
            txn,
        )?;
    }
    Ok(())
}

/// Reject `SET NOT NULL` when any visible row holds a `NULL` in the column.
pub(super) fn ensure_no_nulls(
    table: &TableSchema,
    index: usize,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    for (_, row) in scan_table(table, engine, txn)? {
        let value = row.get(index).ok_or_else(|| internal_index(index))?;
        if matches!(value, ast::Value::Null) {
            return Err(Error::NotNullViolation {
                column: column_name(table, index)?,
            });
        }
    }
    Ok(())
}

/// The catalog name of the column at `index`, or an internal error if the
/// analyzer produced an out-of-range ordinal.
pub(super) fn column_name(table: &TableSchema, index: usize) -> Result<String, Error> {
    Ok(column_at(table, index)?.name.clone())
}

/// One-line `EXPLAIN` summary of an `ALTER TABLE` plan.
pub(super) fn format_alter(plan: &AlterTablePlan) -> String {
    let plan = match plan {
        AlterTablePlan::AddColumnWithConstraints { add, .. } => add,
        plan => plan,
    };
    let AlterTablePlan::Apply { table, op } = plan else {
        return ": no-op".to_owned();
    };
    let detail = match op {
        AlterColumnOp::AddColumn(c) => format!("ADD COLUMN {}", c.name),
        AlterColumnOp::DropColumn { index, cascade } => {
            let behavior = if *cascade { " CASCADE" } else { "" };
            format!("DROP COLUMN {}{behavior}", column_label(table, *index))
        },
        AlterColumnOp::RenameColumn { index, to } => {
            format!("RENAME COLUMN {} TO {to}", column_label(table, *index))
        },
        AlterColumnOp::SetType { index, ty, .. } => {
            format!("ALTER COLUMN {} TYPE {ty:?}", column_label(table, *index))
        },
        AlterColumnOp::SetNotNull { index } => {
            format!("ALTER COLUMN {} SET NOT NULL", column_label(table, *index))
        },
        AlterColumnOp::DropNotNull { index } => {
            format!("ALTER COLUMN {} DROP NOT NULL", column_label(table, *index))
        },
        AlterColumnOp::SetDefault { column, .. } => format!("ALTER COLUMN {column} SET DEFAULT"),
        AlterColumnOp::DropDefault { column } => format!("ALTER COLUMN {column} DROP DEFAULT"),
    };
    format!(" {}: {detail}", table.name)
}

/// Best-effort column name for `EXPLAIN` output; falls back to the ordinal.
pub(super) fn column_label(table: &TableSchema, index: usize) -> String {
    table
        .columns
        .get(index)
        .map_or_else(|| format!("#{index}"), |c| c.name.clone())
}

// === ANALYZE ==============================================================

/// Recompute statistics for the planned columns and persist them via
/// [`StorageEngine::analyze_table`]. Scans the table once, computes per-column
/// sketch statistics ([`stats::column_stats`]), and pairs them with the
/// engine's authoritative [`row_count`](StorageEngine::row_count).
pub(super) fn run_analyze(
    plan: AnalyzePlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<ExecutionResult, Error> {
    // Another session's temporary table is its own to analyze: a superuser who names one is not
    // refused, and its rows are not read.
    if super::temp_schemas::is_other_sessions_pinned(engine, &plan.table.schema) {
        return Ok(ExecutionResult::Analyzed {
            table: plan.table.name,
            columns: 0,
        });
    }
    let read = analyze_read(&plan.table, engine, txn, false)?.ok_or(Error::Cancelled)?;
    let table_stats = analyze_stats(&plan.table, &plan.columns, read, engine)?;
    engine.analyze_table(txn, plan.table.id, &table_stats)?;
    Ok(ExecutionResult::Analyzed {
        table: plan.table.name,
        columns: plan.columns.len(),
    })
}

/// The rows `ANALYZE` read, decoded.
struct AnalyzedRows {
    rows: Vec<Vec<ast::Value>>,
    /// The bytes the rows take as stored, which give the table's size in pages.
    bytes: u64,
}

/// The decoded rows of `table` as `txn` sees them, and the bytes they take as stored. With
/// `gives_way` the read stops and returns `None` as soon as the engine holds new transactions back
/// for a checkpoint ([`StorageEngine::admission_paused`]), so the checkpoint need not wait for it.
fn analyze_read(
    table: &TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
    gives_way: bool,
) -> Result<Option<AnalyzedRows>, Error> {
    let types = column_types(table);
    let mut rows = Vec::new();
    let mut bytes: u64 = 0;
    let mut scan = engine.scan(txn, table.id)?;
    while let Some((_, tuple)) = scan.try_next()? {
        crate::cancel::check()?;
        if gives_way && engine.admission_paused() {
            return Ok(None);
        }
        bytes = bytes.saturating_add(u64::try_from(tuple.len()).unwrap_or(u64::MAX));
        rows.push(row::decode(&tuple, &types)?);
    }
    Ok(Some(AnalyzedRows { rows, bytes }))
}

/// The statistics of `columns` of `table` computed from `rows` (read by [`analyze_read`]), with
/// the engine's row count. Reads no rows and needs no transaction.
fn analyze_stats(
    table: &TableSchema,
    columns: &[usize],
    read: AnalyzedRows,
    engine: &dyn StorageEngine,
) -> Result<TableStats, Error> {
    let AnalyzedRows { rows, bytes } = read;
    let mut column_stats = Vec::with_capacity(columns.len());
    for &index in columns {
        let column = column_at(table, index)?;
        let values: Vec<ast::Value> = rows
            .iter()
            .map(|row| row.get(index).cloned().unwrap_or(ast::Value::Null))
            .collect();
        column_stats.push(stats::column_stats(&column.name, &values, column.ty)?);
    }
    let page = u64::try_from(nusadb_core::PAGE_SIZE).unwrap_or(u64::MAX);
    Ok(TableStats {
        row_count: engine.row_count(table.id)?,
        page_count: bytes.div_ceil(page),
        columns: column_stats,
    })
}

/// What a background `ANALYZE` ([`sweep_analyze`]) did.
pub(super) enum SweepAnalyze {
    /// The statistics are stored.
    Analyzed,
    /// It stopped reading to let a checkpoint run; nothing is stored.
    GaveWay,
    /// The table was dropped or altered while its statistics were computed; nothing is stored.
    Changed,
}

/// `ANALYZE` for the background statistics sweep, in two short transactions instead of one long
/// one: the first reads the rows (and, with `gives_way`, stops as soon as a checkpoint waits for
/// it), the statistics are computed with no transaction open, and the second stores them only if
/// the table still has the schema the rows were read with. A checkpoint waits for every running
/// transaction, and computing the statistics of a large table takes seconds, longer than a
/// checkpoint holds new transactions back for; outside a transaction it holds nothing up.
/// Statistics are a planning hint: rows written between the two transactions only make them a
/// little stale, as any later write does.
pub(super) fn sweep_analyze(
    plan: &AnalyzePlan,
    engine: &dyn StorageEngine,
    gives_way: bool,
) -> Result<SweepAnalyze, Error> {
    // Another session's temporary table is its own: its rows are not read.
    if super::temp_schemas::is_other_sessions_pinned(engine, &plan.table.schema) {
        return Ok(SweepAnalyze::Analyzed);
    }
    let txn = engine.begin(IsolationLevel::default())?;
    let read = analyze_read(&plan.table, engine, txn, gives_way)
        .and_then(|read| super::deferred::commit(engine, txn).map(|()| read));
    let read = match read {
        Ok(read) => read,
        Err(e) => {
            let _ = super::deferred::rollback(engine, txn);
            return Err(e);
        },
    };
    let Some(read) = read else {
        return Ok(SweepAnalyze::GaveWay);
    };
    let table_stats = analyze_stats(&plan.table, &plan.columns, read, engine)?;
    let txn = engine.begin(IsolationLevel::default())?;
    let stored = (|| {
        if engine
            .lookup_table_by_id_as_of(txn, plan.table.id)?
            .as_ref()
            != Some(&plan.table)
        {
            return Ok(SweepAnalyze::Changed);
        }
        engine.analyze_table(txn, plan.table.id, &table_stats)?;
        Ok(SweepAnalyze::Analyzed)
    })()
    .and_then(|outcome| super::deferred::commit(engine, txn).map(|()| outcome));
    if stored.is_err() {
        let _ = super::deferred::rollback(engine, txn);
    }
    stored
}
