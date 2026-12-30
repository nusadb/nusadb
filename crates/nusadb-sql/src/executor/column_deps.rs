//! What a column change does to the objects that name the column.
//!
//! A column is named in more places than its table's schema: the table's own indexes and
//! constraints, foreign keys on either side, views, policies and triggers that keep SQL text, the
//! column grants, the enum and composite type tags and the vector indexes. `DROP COLUMN` takes
//! the table's own objects with the column and, unless `CASCADE` is given, refuses while an object
//! outside the table still needs it. `RENAME COLUMN` takes the table's own objects off the old name
//! before the rename and puts them back under the new one after it, in the same transaction, so a
//! rollback undoes all of it.
//!
//! An object outside the table needs the column only when it reads this table: a definition that
//! names a same-named table of another schema does not. A view resolves its text through the
//! search path recorded when it was made (the default path for a view an earlier release made,
//! which recorded none, as a session on the default path reads it); a materialized view reads the
//! relations recorded for it when it was created; a policy, a trigger or a routine keeps only its
//! text, whose names are resolved the way the engine resolves them when the text runs, an
//! unqualified name through the schema the definition belongs to and then the default schema.
//!
//! Whether a view or a materialized view that reads the table reads the column is told by analyzing
//! its text the way the engine reads it and recording the columns it resolves, each to the relation
//! that owns it: a column of another relation of the same name, read through an alias or a join,
//! decides nothing by its spelling.
#![allow(clippy::wildcard_imports)]

use super::*;
use nusadb_core::engine::{Constraint, ConstraintKind, ForeignKeyDef, IndexDef};

/// An object outside the table whose stored SQL names a column of it.
struct SqlDependent {
    /// What it is, for the error message: `view`, `materialized view`, `policy`, `trigger`,
    /// `function` or `procedure`.
    kind: &'static str,
    name: String,
    /// For a policy or trigger, the `(schema, table)` it is attached to, which need not be the
    /// table whose column is dropped.
    on: Option<(String, String)>,
}

impl SqlDependent {
    /// A function or procedure body is not dropped by `CASCADE`: it is the user's code, and
    /// replacing it is theirs to decide. It refuses the drop either way.
    fn cascades(&self) -> bool {
        !matches!(self.kind, "function" | "procedure")
    }
}

/// A relation a stored definition reads, resolved to the one it denotes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Relation {
    /// A table, or a materialized view through its backing table, by id.
    Table(nusadb_core::TableId),
    /// A plain view, by its catalog key.
    View(String),
}

/// A view or materialized view with its definition and what it reads, as far as that can be told.
struct Definition {
    kind: &'static str,
    /// Its catalog key: `schema.name`, bare in the default schema.
    key: String,
    /// The schema it is in, and its bare name: how another definition spells it.
    schema: String,
    name: String,
    /// What it is, for another definition that reads it; a materialized view whose backing table
    /// is gone is nothing another definition can read.
    identity: Option<Relation>,
    def: String,
    /// The schemas an unqualified name in the text resolves through: the search path recorded
    /// when it was made, or the default one for a view an earlier release made.
    path: Vec<String>,
    /// For a plain view, what the unqualified names of its text were bound to when it was made: a
    /// name it holds means that schema's relation alone.
    names: Option<crate::analyzer::NameBindings>,
    /// For a materialized view, the relations recorded for it when it was created.
    bound: Option<matview_tables::Bindings>,
}

/// Resolves the names a definition's text spells, remembering each answer for the statement.
struct Resolver<'a> {
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    resolved: std::collections::HashMap<(String, Vec<String>), Option<Relation>>,
}

impl Resolver<'_> {
    /// What the bare name `name` denotes when resolved through `path` and then the default schema:
    /// the first schema holding a table or a view of the name.
    fn bare(&mut self, name: &str, path: &[String]) -> Result<Option<Relation>, Error> {
        let key = (name.to_owned(), path.to_vec());
        if let Some(found) = self.resolved.get(&key) {
            return Ok(found.clone());
        }
        let public = nusadb_core::PUBLIC_SCHEMA.to_owned();
        let mut found = None;
        for schema in path
            .iter()
            .chain((!path.contains(&public)).then_some(&public))
        {
            if let Some(table) = self.engine.lookup_table_as_of_in(self.txn, schema, name)? {
                found = Some(Relation::Table(table.id));
                break;
            }
            let view_key = crate::analyzer::qualified_display(schema, name);
            if super::load_view_def(self.engine, self.txn, VIEW_CATALOG, &view_key)?.is_some()
                && super::object_schema::filed_in(
                    self.engine,
                    self.txn,
                    super::object_schema::VIEW,
                    &view_key,
                )?
                .is_none_or(|filed| filed == *schema)
            {
                found = Some(Relation::View(view_key));
                break;
            }
        }
        self.resolved.insert(key, found.clone());
        Ok(found)
    }

    /// Whether the text `def`, whose unqualified names resolve through `path` unless `names` binds
    /// them, reads `relation`, which is `schema.name`: it spells the name qualified with that
    /// schema, or spells it bare and the bare name resolves to it.
    fn text_reads(
        &mut self,
        def: &str,
        path: &[String],
        names: Option<&crate::analyzer::NameBindings>,
        relation: &Relation,
        schema: &str,
        name: &str,
    ) -> Result<bool, Error> {
        // A text that does not spell the name anywhere reads nothing of it.
        if !def.to_lowercase().contains(&name.to_lowercase()) {
            return Ok(false);
        }
        let (qualified, unqualified) = super::ddl::sql_mentions_table(def, schema, name);
        if qualified {
            return Ok(true);
        }
        if !unqualified {
            return Ok(false);
        }
        // A bound name means the relation of the schema it was bound to and nothing else.
        if let Some(bound) = names.and_then(|names| names.relation_schema(name)) {
            return Ok(bound == schema);
        }
        Ok(self.bare(name, path)?.as_ref() == Some(relation))
    }

    /// Whether `definition` reads `relation` (`schema.name`): by its record for a materialized view
    /// that has one, by its text otherwise.
    fn reads(
        &mut self,
        definition: &Definition,
        relation: &Relation,
        schema: &str,
        name: &str,
    ) -> Result<bool, Error> {
        if let Some(bound) = &definition.bound {
            return Ok(match relation {
                Relation::Table(id) => bound.tables.iter().any(|table| table.id == *id),
                Relation::View(key) => bound.views.iter().any(|view| view.key() == *key),
            });
        }
        self.text_reads(
            &definition.def,
            &definition.path,
            definition.names.as_ref(),
            relation,
            schema,
            name,
        )
    }
}

/// Every view and materialized view whose text can reach the relation `name`, with what it reads:
/// the ones whose text spells the name, then the ones whose text spells one of those, and so on. A
/// definition whose text spells none of them reads none of them, so it is not loaded further. An
/// empty `name` reaches every one.
fn definitions(
    engine: &dyn StorageEngine,
    txn: TxnId,
    name: &str,
) -> Result<Vec<Definition>, Error> {
    // (is a view, catalog key, bare name, text, text in lower case)
    let mut texts: Vec<(bool, String, String, String, String)> = Vec::new();
    for (is_view, catalog) in [(true, VIEW_CATALOG), (false, MATVIEW_CATALOG)] {
        for row in super::ddl::scan_text_catalog(engine, txn, catalog, &[2])? {
            let mut row = row.into_iter();
            let (Some(key), Some(def)) = (row.next(), row.next()) else {
                continue;
            };
            let bare = crate::analyzer::split_qualified(&key).1.to_owned();
            let lower = def.to_lowercase();
            texts.push((is_view, key, bare, def, lower));
        }
    }
    let mut spelled: Vec<String> = vec![name.to_lowercase()];
    let mut reached = vec![name.is_empty(); texts.len()];
    loop {
        if name.is_empty() {
            break;
        }
        let mut grew = false;
        for ((_, _, bare, _, lower), reached) in texts.iter().zip(reached.iter_mut()) {
            if !*reached && spelled.iter().any(|name| lower.contains(name.as_str())) {
                *reached = true;
                spelled.push(bare.to_lowercase());
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let mut out = Vec::new();
    // What the names of the views were bound to, read once for all of them when any view is
    // reached.
    let mut view_bindings = None;
    for ((is_view, key, name, def, _), _) in texts.into_iter().zip(reached).filter(|(_, r)| *r) {
        if is_view {
            let written = crate::analyzer::split_qualified(&key).0.map(str::to_owned);
            let schema =
                super::object_schema::filed_in(engine, txn, super::object_schema::VIEW, &key)?
                    .unwrap_or_else(|| {
                        written.unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned())
                    });
            // How the engine reads the view: by what its names were bound to, or, for one an
            // earlier release made, through the reader's path, here the default one.
            if view_bindings.is_none() {
                view_bindings = Some(super::view_bindings(engine, txn)?);
            }
            let names = view_bindings
                .as_ref()
                .and_then(|all| all.get(&key).cloned());
            out.push(Definition {
                kind: "view",
                identity: Some(Relation::View(key.clone())),
                schema,
                name,
                key,
                def,
                path: vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
                names,
                bound: None,
            });
        } else {
            let (schema, name) = super::matview_parts(engine, txn, &key)?;
            let table = engine.lookup_table_as_of_in(txn, &schema, &name)?;
            let bound = match &table {
                Some(table) => matview_tables::load(engine, txn, table.id)?,
                None => None,
            };
            // Its functions are the ones recorded for it, as its refresh reads them.
            let functions = super::routine_deps::recorded_names(
                engine,
                txn,
                super::routine_deps::Kind::MaterializedView,
                "",
                "",
                &key,
            )?;
            out.push(Definition {
                kind: "materialized view",
                identity: table.map(|table| Relation::Table(table.id)),
                schema,
                path: super::matview_search_path(engine, txn, &key)?,
                names: Some(functions),
                name,
                key,
                def,
                bound,
            });
        }
    }
    Ok(out)
}

/// What the dependents are wanted for: `DROP COLUMN` takes every object that cannot do without
/// the column, `RENAME COLUMN` refuses for every object whose text names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Drop,
    Rename,
}

/// The views, materialized views, policies, triggers, functions and procedures whose stored SQL
/// needs `column` of `table`.
///
/// A definition needs the column when it names it and reads the table, directly or through views
/// that do, or (for a drop) when it reads the table itself through a `*` / `t.*` or a `NATURAL`
/// join, whose columns are every column the table has. For a drop, a view built on a view that
/// needs the column needs it too. A policy or trigger attached to the table needs it when its text
/// names the column at all; one attached to another table counts by the same rules as a view.
///
/// Reading is judged by identity (see the module documentation), so a definition over another
/// table of the same name is never counted, and every definition over this one is.
fn sql_dependents(
    table: &TableSchema,
    column: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
    purpose: Purpose,
) -> Result<Vec<SqlDependent>, Error> {
    let definitions = definitions(engine, txn, &table.name)?;
    let mut resolver = Resolver {
        engine,
        txn,
        resolved: std::collections::HashMap::new(),
    };
    let target = Relation::Table(table.id);
    // The definitions that reach the table: they read it, or a view that does, transitively.
    let mut reaches = vec![false; definitions.len()];
    loop {
        let mut grew = false;
        for i in 0..definitions.len() {
            if reaches.get(i).copied().unwrap_or(true) {
                continue;
            }
            let Some(definition) = definitions.get(i) else {
                break;
            };
            if reads_target_or_reaching(
                &mut resolver,
                &definition.def,
                &definition.path,
                Some(definition),
                table,
                &definitions,
                &reaches,
            )? {
                if let Some(reached) = reaches.get_mut(i) {
                    *reached = true;
                }
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let mut out: Vec<SqlDependent> = Vec::new();
    for (i, definition) in definitions.iter().enumerate() {
        if !reaches.get(i).copied().unwrap_or(false) {
            continue;
        }
        let names_column = crate::parser::sql_references_column(&definition.def, column);
        let reads_all = crate::parser::sql_reads_all_columns(&definition.def);
        // A text that neither spells the column nor takes every column reads none of it.
        if !names_column && !reads_all {
            continue;
        }
        // Its own text reads the column of this table, resolved as the engine resolves it; a text
        // that no longer analyzes is judged by its text, as far as that can tell.
        let needs = if let Some(reads) = analyzed_reads(definition, engine, txn) {
            reads.columns.contains(&(table.id, column.to_owned()))
        } else {
            let direct = resolver.reads(definition, &target, &table.schema, &table.name)?;
            names_column || (purpose == Purpose::Drop && direct && reads_all)
        };
        if needs {
            out.push(SqlDependent {
                kind: definition.kind,
                name: definition.key.clone(),
                on: None,
            });
        }
    }
    // A view over a dependent view stops resolving with it.
    if purpose == Purpose::Drop {
        add_views_over_dependents(&mut resolver, &definitions, &mut out)?;
    }
    routine_and_attached_dependents(
        table,
        column,
        &mut resolver,
        &definitions,
        &reaches,
        engine,
        txn,
        &mut out,
    )?;
    Ok(out)
}

/// What `definition`'s own text reads, as the engine resolves it (see the module documentation),
/// or `None` when its text no longer analyzes.
fn analyzed_reads(
    definition: &Definition,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Option<crate::analyzer::DefinitionReads> {
    // Analyzed for what it reads, never run: as the superuser, so no privilege or policy of the
    // role altering the table changes what the text is found to read.
    let catalog = ExecCatalog::for_stored_definition(
        engine,
        txn,
        crate::BOOTSTRAP_SUPERUSER.to_owned(),
        definition.path.clone(),
    );
    let catalog = match &definition.bound {
        Some(bound) => catalog.reading(bound.clone()),
        None => catalog,
    };
    let catalog = match &definition.names {
        Some(names) => catalog.binding(names.clone()),
        None => catalog,
    };
    let (analyzed, reads) = crate::analyzer::recording_reads(|| {
        session_ctx::acting_as(crate::BOOTSTRAP_SUPERUSER, || {
            crate::analyze(crate::parse(&definition.def)?, &catalog).map(drop)
        })
    });
    analyzed.ok().map(|()| reads)
}

/// Add to `out` every definition that reads one already in `out`, until none is left: a view over
/// a dependent view stops resolving with it.
fn add_views_over_dependents(
    resolver: &mut Resolver<'_>,
    definitions: &[Definition],
    out: &mut Vec<SqlDependent>,
) -> Result<(), Error> {
    loop {
        let mut grew = false;
        for definition in definitions {
            if out.iter().any(|d| d.name == definition.key) {
                continue;
            }
            let mut over_dependent = false;
            for dependent in definitions {
                if let Some(identity) = &dependent.identity
                    && out.iter().any(|d| d.name == dependent.key)
                    && resolver.reads(definition, identity, &dependent.schema, &dependent.name)?
                {
                    over_dependent = true;
                    break;
                }
            }
            if over_dependent {
                out.push(SqlDependent {
                    kind: definition.kind,
                    name: definition.key.clone(),
                    on: None,
                });
                grew = true;
            }
        }
        if !grew {
            return Ok(());
        }
    }
}

/// Whether the text `def` (resolving unqualified names through `path`; the definition it is, if
/// it is one of `definitions`) reads `table` or one of the `definitions` marked in `reaches`.
fn reads_target_or_reaching(
    resolver: &mut Resolver<'_>,
    def: &str,
    path: &[String],
    definition: Option<&Definition>,
    table: &TableSchema,
    definitions: &[Definition],
    reaches: &[bool],
) -> Result<bool, Error> {
    let target = Relation::Table(table.id);
    let reads = |resolver: &mut Resolver<'_>, relation: &Relation, schema: &str, name: &str| {
        match definition {
            Some(definition) => resolver.reads(definition, relation, schema, name),
            None => resolver.text_reads(def, path, None, relation, schema, name),
        }
    };
    if reads(resolver, &target, &table.schema, &table.name)? {
        return Ok(true);
    }
    for (other, reached) in definitions.iter().zip(reaches) {
        if !reached {
            continue;
        }
        if let Some(identity) = &other.identity
            && definition.is_none_or(|d| d.key != other.key)
            && reads(resolver, identity, &other.schema, &other.name)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The policies, triggers, functions and procedures of [`sql_dependents`], appended to `out`. A
/// text is judged the way a view's is, resolving its unqualified names through the schema of the
/// table it is attached to (a routine's through the default schema alone).
#[allow(
    clippy::too_many_arguments,
    reason = "the judgement over the views found so far is handed on whole, as the drop built it"
)]
fn routine_and_attached_dependents(
    table: &TableSchema,
    column: &str,
    resolver: &mut Resolver<'_>,
    definitions: &[Definition],
    reaches: &[bool],
    engine: &dyn StorageEngine,
    txn: TxnId,
    out: &mut Vec<SqlDependent>,
) -> Result<(), Error> {
    let qualified = format!("{}.{}", table.schema, table.name);
    let owns = |t: &str, s: &str| (t == table.name || t == qualified) && s == table.schema;
    let attached = |t: &str, s: Option<&String>| {
        let schema = s.map_or(nusadb_core::PUBLIC_SCHEMA, String::as_str);
        (schema.to_owned(), t.to_owned())
    };
    let target = Relation::Table(table.id);
    let mut needs = |sql: &str, path: &[String]| -> Result<bool, Error> {
        let names_column = crate::parser::sql_references_column(sql, column);
        if names_column
            && reads_target_or_reaching(resolver, sql, path, None, table, definitions, reaches)?
        {
            return Ok(true);
        }
        Ok(crate::parser::sql_reads_all_columns(sql)
            && resolver.text_reads(sql, path, None, &target, &table.schema, &table.name)?)
    };
    // (table, name, command, roles, using, check, permissive, schema)
    for row in super::ddl::scan_text_catalog(engine, txn, POLICY_CATALOG, &[8, 7])? {
        if let [tbl, name, _, _, using, check, _, rest @ ..] = row.as_slice() {
            let on = attached(tbl, rest.first());
            let path = vec![on.0.clone()];
            let mut needed = false;
            for sql in [using, check] {
                if needs(sql, &path)?
                    || (owns(&on.1, &on.0) && crate::parser::sql_references_column(sql, column))
                {
                    needed = true;
                    break;
                }
            }
            if needed {
                out.push(SqlDependent {
                    kind: "policy",
                    name: name.clone(),
                    on: Some(on),
                });
            }
        }
    }
    // (name, table, timing, events, for_each, when, action, enabled, schema)
    for row in
        super::ddl::scan_text_catalog(engine, txn, super::trigger::TRIGGER_CATALOG, &[9, 8, 7])?
    {
        if let [name, tbl, _, _, _, when, action, rest @ ..] = row.as_slice() {
            let on = attached(tbl, rest.get(1));
            let path = vec![on.0.clone()];
            let mut needed = false;
            for sql in [when, action] {
                if needs(sql, &path)?
                    || (owns(&on.1, &on.0) && crate::parser::sql_references_column(sql, column))
                {
                    needed = true;
                    break;
                }
            }
            if needed {
                out.push(SqlDependent {
                    kind: "trigger",
                    name: name.clone(),
                    on: Some(on),
                });
            }
        }
    }
    // A function or procedure body is re-analyzed when called, through the caller's search path,
    // which is the default one as far as this can tell.
    let default_path = vec![nusadb_core::PUBLIC_SCHEMA.to_owned()];
    for (kind, name, body) in super::ddl::routine_bodies(engine, txn)? {
        if needs(&body, &default_path)? {
            out.push(SqlDependent {
                kind,
                name,
                on: None,
            });
        }
    }
    Ok(())
}

/// The first object whose stored SQL names `column` of `table` and reads the table, as
/// `(kind, name)`: what `RENAME COLUMN` refuses for, since the text would stop resolving.
///
/// # Errors
/// Storage errors.
pub(super) fn first_dependent_naming(
    table: &TableSchema,
    column: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Option<(&'static str, String)>, Error> {
    Ok(sql_dependents(table, column, engine, txn, Purpose::Rename)?
        .into_iter()
        .next()
        .map(|dependent| (dependent.kind, dependent.name)))
}

/// The refusal for a `DROP COLUMN` without `CASCADE` that `kind` `name` still depends on.
fn dependent_error(table: &TableSchema, column: &str, kind: &str, name: &str) -> Error {
    Error::DependentObjects(format!(
        "cannot drop column \"{column}\" of table \"{}\" because {kind} \"{name}\" depends on it; \
         use DROP COLUMN ... CASCADE to drop it as well",
        table.name
    ))
}

/// Whether the index `def` cannot outlive `column`: it keys on, carries, or filters by it.
fn index_names_column(def: &IndexDef, column: &str) -> bool {
    def.columns.iter().chain(&def.include).any(|c| c == column)
        || def
            .key_exprs
            .iter()
            .any(|e| crate::parser::sql_references_column(e, column))
        || super::unique_index::split_predicate(def)
            .0
            .is_some_and(|p| crate::parser::sql_references_column(p, column))
}

/// Whether the `CHECK` constraint `c` refers to `column` in its predicate.
fn check_names_column(c: &Constraint, column: &str) -> bool {
    c.expr
        .as_deref()
        .and_then(|bytes| {
            // An exclusion constraint's text is its stored form behind a tag.
            crate::parser::untag_exclusion_spec(bytes).or_else(|| std::str::from_utf8(bytes).ok())
        })
        .is_some_and(|sql| crate::parser::sql_references_column(sql, column))
}

/// The indexes of the table that back one of its constraints; they go with the constraint.
fn backing_indexes(constraints: &[Constraint]) -> std::collections::HashSet<nusadb_core::IndexId> {
    constraints.iter().filter_map(|c| c.index).collect()
}

/// The names of `table`'s generated columns whose expression reads `column`. They cannot be
/// computed without it, so dropping the column drops them too.
pub(super) fn generated_dependents(
    table: &TableSchema,
    column: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<String>, Error> {
    let key = super::coldefault::catalog_key(&table.schema, &table.name);
    Ok(super::coldefault::load_defaults(&key, engine, txn)?
        .into_iter()
        .filter(|(owner, sql)| {
            owner != column
                && super::coldefault::generated_expr(sql)
                    .is_some_and(|expr| crate::parser::sql_references_column(expr, column))
        })
        .map(|(owner, _)| owner)
        .collect())
}

/// Drop `dep`, which needs a column being dropped with `CASCADE`, with a notice naming it. A view the
/// drop of another one took with it (a materialized view reading it) is gone already, and was named
/// then.
fn drop_text_dependent(
    dep: &SqlDependent,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    if let ("policy" | "trigger", Some((schema, on))) = (dep.kind, &dep.on) {
        crate::notice::notice(format!(
            "drop cascades to {} \"{}\" on table \"{}\"",
            dep.kind,
            dep.name,
            crate::analyzer::qualified_display(schema, on)
        ));
        if dep.kind == "policy" {
            super::delete_policy_row(engine, txn, schema, on, &dep.name)?;
        } else {
            super::trigger::delete_trigger_row(engine, txn, schema, on, &dep.name)?;
        }
        return Ok(());
    }
    let catalog = if dep.kind == "view" {
        VIEW_CATALOG
    } else {
        MATVIEW_CATALOG
    };
    if super::load_view_def(engine, txn, catalog, &dep.name)?.is_none() {
        return Ok(());
    }
    crate::notice::notice(format!("drop cascades to {} \"{}\"", dep.kind, dep.name));
    super::run_drop_view(
        &crate::planner::DropViewPlan {
            name: dep.name.clone(),
            schema: None,
            if_exists: true,
            materialized: None,
            cascade: true,
        },
        engine,
        txn,
    )?;
    Ok(())
}

/// Before the column at `index` is dropped from `table`: refuse (without `cascade`) or drop (with
/// it) what depends on the column from outside the table, then drop the table's own objects that
/// involve the column, whether they involve it alone or with other columns: its indexes, its
/// `PRIMARY KEY`, `UNIQUE` and `CHECK` constraints, its foreign keys, its vector indexes, its
/// column grants and its type tags. The type-range check and the default are the caller's.
pub(super) fn drop_column_dependents(
    table: &TableSchema,
    index: usize,
    cascade: bool,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let column = column_name(table, index)?;
    let fks = engine.list_foreign_keys_as_of(txn, table.id)?;
    // A key on this table whose own columns include this one goes with it below. Any other key
    // referencing the column, from another table or this one, is a dependent from outside.
    let own_fk =
        |fk: &ForeignKeyDef| fk.child_table == table.id && fk.child_columns.contains(&column);
    let referencing: Vec<&ForeignKeyDef> = fks
        .iter()
        .filter(|fk| {
            fk.parent_table == table.id && fk.parent_columns.contains(&column) && !own_fk(fk)
        })
        .collect();
    let text = sql_dependents(table, &column, engine, txn, Purpose::Drop)?;
    if let Some(dep) = text.iter().find(|d| !d.cascades()) {
        return Err(Error::DependentObjects(format!(
            "cannot drop column \"{column}\" of table \"{}\" because the body of {} \"{}\" \
             reads it; replace or drop the {} first",
            table.name, dep.kind, dep.name, dep.kind
        )));
    }
    if !cascade {
        if let Some(fk) = referencing.first() {
            return Err(dependent_error(table, &column, "foreign key", &fk.name));
        }
        if let Some(dep) = text.first() {
            return Err(dependent_error(table, &column, dep.kind, &dep.name));
        }
    }
    for fk in &referencing {
        engine.drop_constraint(txn, fk.child_table, &fk.name)?;
        super::fk_set_columns::forget(engine, txn, &fk.name)?;
    }
    for dep in &text {
        drop_text_dependent(dep, engine, txn)?;
    }
    for fk in fks.iter().filter(|fk| own_fk(fk)) {
        engine.drop_constraint(txn, table.id, &fk.name)?;
        super::fk_set_columns::forget(engine, txn, &fk.name)?;
    }
    // Secondary indexes before constraints: the set of backing indexes is read while every
    // remaining constraint still has its own.
    let constraints = engine.list_constraints_as_of(txn, table.id)?;
    let backing = backing_indexes(&constraints);
    for def in engine.list_indexes(table.id)? {
        if let Some(id) = engine.lookup_table_index(def.table, &def.name)?
            && !backing.contains(&id)
            && index_names_column(&def, &column)
        {
            engine.drop_index(txn, id)?;
            super::partition_index::forget(engine, txn, &def.name)?;
            super::index_defs::forget(engine, txn, id)?;
        }
    }
    for c in &constraints {
        let goes = match c.kind {
            ConstraintKind::PrimaryKey | ConstraintKind::Unique => c.columns.contains(&column),
            ConstraintKind::Check => {
                !c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
                    && check_names_column(c, &column)
            },
            ConstraintKind::ForeignKey => false,
        };
        if goes {
            engine.drop_constraint(txn, table.id, &c.name)?;
            // An exclusion constraint's backing index goes with it (unless it already went with
            // the column above).
            if let Some(spec) = super::exclusion::stored_spec(c) {
                super::exclusion::drop_owned_index(table, spec, engine, txn)?;
            }
        }
    }
    super::shift_vector_indexes_for_drop(engine, txn, &table.schema, &table.name, index)?;
    crate::rbac::move_column_grants(
        engine,
        txn,
        &format!("{}.{}", table.schema, table.name),
        &column,
        None,
    )?;
    super::move_column_type_tags(engine, txn, &table.schema, &table.name, &column, None)?;
    Ok(())
}

/// The objects of a table taken off a column's old name for a rename, to be put back under the
/// new name once the column is renamed.
#[derive(Default)]
pub(super) struct Detached {
    /// `PRIMARY KEY` and `UNIQUE` constraints over the column.
    uniques: Vec<Constraint>,
    /// `CHECK` constraints naming the column, as `(name, predicate SQL)`.
    checks: Vec<(String, String)>,
    /// Secondary indexes keying on, carrying or filtering by the column, each with the id it had.
    indexes: Vec<(IndexDef, nusadb_core::IndexId)>,
    /// Foreign keys with the column on either side.
    fks: Vec<ForeignKeyDef>,
}

/// Take the objects of `table` that name `column` off it ahead of a rename: foreign keys on either
/// side, `CHECK` constraints, secondary indexes, and `PRIMARY KEY` / `UNIQUE` constraints, in an
/// order that never drops a key another object still references. [`reattach_after_rename`] puts
/// them back.
pub(super) fn detach_for_rename(
    table: &TableSchema,
    column: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Detached, Error> {
    // Each key and foreign key over the column is declared again under its name.
    super::char_canon::require_free_names(engine, txn, table, &|c| {
        c.columns.iter().any(|k| k == column)
    })?;
    for fk in engine.list_foreign_keys_as_of(txn, table.id)? {
        if fk.child_table != table.id
            && fk.parent_columns.iter().any(|c| c == column)
            && let Some(child) = engine.lookup_table_by_id_as_of(txn, fk.child_table)?
        {
            super::char_canon::require_free_names(engine, txn, &child, &|c| c.name == fk.name)?;
        }
    }
    let mut detached = Detached::default();
    for fk in engine.list_foreign_keys_as_of(txn, table.id)? {
        let child_side = fk.child_table == table.id && fk.child_columns.iter().any(|c| c == column);
        let parent_side =
            fk.parent_table == table.id && fk.parent_columns.iter().any(|c| c == column);
        if child_side || parent_side {
            engine.drop_constraint(txn, fk.child_table, &fk.name)?;
            detached.fks.push(fk);
        }
    }
    let constraints = engine.list_constraints_as_of(txn, table.id)?;
    for c in &constraints {
        if matches!(c.kind, ConstraintKind::Check)
            && !c.name.starts_with(crate::SYNTHETIC_TYPE_CHECK_PREFIX)
            && check_names_column(c, column)
            && let Some(sql) = c.expr.as_deref().and_then(|b| std::str::from_utf8(b).ok())
        {
            detached.checks.push((c.name.clone(), sql.to_owned()));
            engine.drop_constraint(txn, table.id, &c.name)?;
        }
    }
    let backing = backing_indexes(&constraints);
    for def in engine.list_indexes(table.id)? {
        if let Some(id) = engine.lookup_table_index(def.table, &def.name)?
            && !backing.contains(&id)
            && index_names_column(&def, column)
        {
            engine.drop_index(txn, id)?;
            detached.indexes.push((def, id));
        }
    }
    for c in constraints {
        if matches!(c.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique)
            && c.columns.iter().any(|k| k == column)
        {
            engine.drop_constraint(txn, table.id, &c.name)?;
            detached.uniques.push(c);
        }
    }
    Ok(detached)
}

/// Fill the index `name` of `table` (just created over existing rows) with every live row.
fn backfill_named_index(
    table: &TableSchema,
    name: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let Some(id) = engine.lookup_table_index(table.id, name)? else {
        return Ok(());
    };
    let Some(def) = engine
        .list_indexes(table.id)?
        .into_iter()
        .find(|d| d.name == name)
    else {
        return Ok(());
    };
    if let Some(target) = dml::build_index_target(id, table, &def) {
        let backing = super::unique_index::backing_index_ids(table, engine)?;
        let guard = super::unique_index::guard_for(&def, id, table, &backing, engine, txn)?;
        dml::backfill_index(&target.with_guard(guard), table, engine, txn)?;
    }
    Ok(())
}

/// Put back what [`detach_for_rename`] took off, now naming the column `to` instead of `from`:
/// `PRIMARY KEY` / `UNIQUE` first (a foreign key needs its referenced key), then the indexes, the
/// `CHECK` constraints and the foreign keys. Every recreated index is filled from the table's rows,
/// which the rename left as they were.
pub(super) fn reattach_after_rename(
    detached: Detached,
    table: &TableSchema,
    from: &str,
    to: &str,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<(), Error> {
    let rename = |cols: &[String]| -> Vec<String> {
        cols.iter()
            .map(|c| if c == from { to.to_owned() } else { c.clone() })
            .collect()
    };
    let renamed = super::ddl::reread_table(table, engine, txn)?;
    for c in detached.uniques {
        let columns = rename(&c.columns);
        engine.add_unique_constraint(
            txn,
            table.id,
            &c.name,
            &columns,
            matches!(c.kind, ConstraintKind::PrimaryKey),
            c.nulls_not_distinct,
        )?;
        backfill_named_index(&renamed, &c.name, engine, txn)?;
        // A key whose own index was gone may hold a key twice, which its new index must not take.
        if c.index.is_none() {
            super::char_canon::verify_key(
                engine,
                txn,
                &renamed,
                &c.name,
                &columns,
                c.nulls_not_distinct,
            )?;
        }
    }
    for (mut def, old) in detached.indexes {
        def.columns = rename(&def.columns);
        def.include = rename(&def.include);
        def.key_exprs = def
            .key_exprs
            .iter()
            .map(|e| crate::parser::rename_column_in_sql(e, from, to))
            .collect::<Result<_, _>>()?;
        let (predicate, nulls_not_distinct) = super::unique_index::split_predicate(&def);
        def.predicate = crate::parser::tag_index_predicate(
            predicate
                .map(|p| crate::parser::rename_column_in_sql(p, from, to))
                .transpose()?,
            nulls_not_distinct,
        );
        let new = engine.create_index(txn, &def)?;
        // The index keeps its key order and method.
        super::index_defs::carry(engine, txn, &def.name, old, new)?;
        backfill_named_index(&renamed, &def.name, engine, txn)?;
    }
    for (name, sql) in detached.checks {
        // An exclusion constraint's stored form is renamed inside its tag.
        let sql = match crate::parser::untag_exclusion_spec(sql.as_bytes()) {
            Some(spec) => crate::parser::tag_exclusion_spec(&crate::parser::rename_column_in_sql(
                spec, from, to,
            )?),
            None => crate::parser::rename_column_in_sql(&sql, from, to)?,
        };
        engine.add_check_constraint(txn, table.id, &name, sql.as_bytes())?;
    }
    for mut fk in detached.fks {
        if fk.child_table == table.id {
            fk.child_columns = rename(&fk.child_columns);
            super::fk_set_columns::rename_column(engine, txn, &fk.name, from, to)?;
        }
        if fk.parent_table == table.id {
            fk.parent_columns = rename(&fk.parent_columns);
        }
        engine.add_foreign_key(txn, &fk)?;
        let child = if fk.child_table == table.id {
            Some(renamed.clone())
        } else {
            dml::schema_by_id(engine, txn, fk.child_table)?
        };
        if let Some(child) = child {
            backfill_named_index(&child, &fk.name, engine, txn)?;
        }
    }
    // The rest of what files the column under its name: generated expressions reading it, its
    // column grants and its type tags.
    let key = super::coldefault::catalog_key(&table.schema, &table.name);
    for (owner, sql) in super::coldefault::load_defaults(&key, engine, txn)? {
        if let Some(expr) = super::coldefault::generated_expr(&sql)
            && crate::parser::sql_references_column(expr, from)
        {
            let expr = crate::parser::rename_column_in_sql(expr, from, to)?;
            super::coldefault::set_default(
                &key,
                &owner,
                &super::coldefault::generated_default_sql(&expr),
                engine,
                txn,
            )?;
        }
    }
    crate::rbac::move_column_grants(
        engine,
        txn,
        &format!("{}.{}", table.schema, table.name),
        from,
        Some(to),
    )?;
    super::move_column_type_tags(engine, txn, &table.schema, &table.name, from, Some(to))?;
    Ok(())
}

/// What each plain view's own text reads, as the engine resolves it: its schema, its name and the
/// reads (see [`crate::analyzer::recording_reads`]). A view whose text no longer analyzes is left
/// out.
///
/// # Errors
/// Storage errors.
pub(super) fn view_reads(
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<Vec<(String, String, crate::analyzer::DefinitionReads)>, Error> {
    let mut out = Vec::new();
    for definition in definitions(engine, txn, "")? {
        if definition.kind != "view" {
            continue;
        }
        if let Some(reads) = analyzed_reads(&definition, engine, txn) {
            out.push((definition.schema, definition.name, reads));
        }
    }
    Ok(out)
}

/// A relation a `DROP` takes away, for [`relation_dependents`].
#[derive(Debug, Clone, Copy)]
pub(super) enum Dropped<'a> {
    /// A table, or the backing table of a materialized view: by id, schema and name.
    Table(nusadb_core::TableId, &'a str, &'a str),
    /// A plain view: by catalog key, schema and bare name.
    View(&'a str, &'a str, &'a str),
}

/// A view or materialized view that reads a dropped relation, directly or through other views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ViewDependent {
    /// `view` or `materialized view`.
    pub(super) kind: &'static str,
    /// Its catalog key.
    pub(super) key: String,
}

/// Every view and materialized view that reads `dropped`, directly or through views that do, in
/// the order found: a definition comes after one it was found through.
///
/// What a definition reads is told by analyzing its text the way the engine reads it (see the
/// module documentation), so a view that merely spells the name, as a column or a string, or reads
/// a same-named relation of another schema, is not counted. A definition whose text no longer
/// analyzes (it reads something an earlier release let be dropped) is judged by its text, and a
/// materialized view by the relations recorded for it. Nothing is stored for this: a view made by
/// any release is found the same way.
///
/// # Errors
/// Storage errors.
pub(super) fn relation_dependents(
    engine: &dyn StorageEngine,
    txn: TxnId,
    dropped: Dropped<'_>,
) -> Result<Vec<ViewDependent>, Error> {
    let (target, schema, name) = match dropped {
        Dropped::Table(id, schema, name) => (Relation::Table(id), schema, name),
        Dropped::View(key, schema, name) => (Relation::View(key.to_owned()), schema, name),
    };
    // A materialized view an earlier release made without a record of its relations is left to
    // the materialized view's own check, which reads that record (made as the database opens).
    let definitions: Vec<Definition> = definitions(engine, txn, name)?
        .into_iter()
        .filter(|d| d.identity.as_ref() != Some(&target))
        .filter(|d| d.kind == "view" || d.bound.is_some())
        .collect();
    let mut resolver = Resolver {
        engine,
        txn,
        resolved: std::collections::HashMap::new(),
    };
    let mut analyzed: Vec<Option<Option<crate::analyzer::DefinitionReads>>> =
        definitions.iter().map(|_| None).collect();
    // What is gone so far: the dropped relation, then each definition found to read it.
    let mut gone: Vec<(Relation, String, String)> =
        vec![(target, schema.to_owned(), name.to_owned())];
    let mut found: Vec<usize> = Vec::new();
    loop {
        let mut grew = false;
        for (i, definition) in definitions.iter().enumerate() {
            if found.contains(&i) {
                continue;
            }
            let Some(slot) = analyzed.get_mut(i) else {
                break;
            };
            let reads = slot.get_or_insert_with(|| {
                // A materialized view reads what was recorded for it.
                definition
                    .bound
                    .is_none()
                    .then(|| analyzed_reads(definition, engine, txn))
                    .flatten()
            });
            let mut hit = false;
            for (relation, schema, name) in &gone {
                hit = match (reads.as_ref(), relation) {
                    (Some(reads), Relation::Table(id)) => reads.tables.contains(id),
                    (Some(reads), Relation::View(key)) => reads.views.contains(key),
                    (None, _) => resolver.reads(definition, relation, schema, name)?,
                };
                if hit {
                    break;
                }
            }
            if hit {
                found.push(i);
                if let Some(identity) = &definition.identity {
                    gone.push((
                        identity.clone(),
                        definition.schema.clone(),
                        definition.name.clone(),
                    ));
                }
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    Ok(found
        .into_iter()
        .filter_map(|i| definitions.get(i))
        .map(|d| ViewDependent {
            kind: d.kind,
            key: d.key.clone(),
        })
        .collect())
}

/// What the plain view `key` reads, as the engine resolves its stored text, or `None` when it has
/// no definition or its text does not analyze.
///
/// # Errors
/// Storage errors.
pub(super) fn reads_of_view(
    engine: &dyn StorageEngine,
    txn: TxnId,
    key: &str,
) -> Result<Option<crate::analyzer::DefinitionReads>, Error> {
    let Some(def) = super::load_view_def(engine, txn, VIEW_CATALOG, key)? else {
        return Ok(None);
    };
    let (written, name) = crate::analyzer::split_qualified(key);
    let schema = super::object_schema::filed_in(engine, txn, super::object_schema::VIEW, key)?
        .unwrap_or_else(|| written.unwrap_or(nusadb_core::PUBLIC_SCHEMA).to_owned());
    let names = super::lookup_view_bindings(engine, txn, key, &def)?;
    let definition = Definition {
        kind: "view",
        identity: Some(Relation::View(key.to_owned())),
        schema,
        name: name.to_owned(),
        key: key.to_owned(),
        def,
        path: vec![nusadb_core::PUBLIC_SCHEMA.to_owned()],
        names,
        bound: None,
    };
    Ok(analyzed_reads(&definition, engine, txn))
}
