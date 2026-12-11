//! The parts of `information_schema.columns` and `information_schema.parameters` that name a
//! column's or a parameter's type and tell an identity column, and the rows of a view's columns.
//!
//! # Visibility
//!
//! The reference shows a column to a role that is a member of its table's owner or holds
//! `SELECT`, `INSERT`, `UPDATE` or `REFERENCES` on it (on the table or on the column). This engine
//! has listed every table's columns to every role, with their name, position, type and default.
//! It keeps doing so, but the columns added since (the type's `udt_*` names and the identity
//! flags) are `NULL` on a row the reference would not show the role, and a view's columns are
//! listed only to a role the reference would show them to.

use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use super::*;
use crate::rbac::ResolvedSession;

/// The privileges any of which shows a column to a role.
const COLUMN_PRIVILEGES: [crate::ast::Privilege; 4] = [
    crate::ast::Privilege::Select,
    crate::ast::Privilege::Insert,
    crate::ast::Privilege::Update,
    crate::ast::Privilege::References,
];

/// Whether the reference shows `column` of the table or view `object` (`schema.name`) to the
/// session: it owns it (through a role it is a member of), is a superuser, or holds one of
/// [`COLUMN_PRIVILEGES`] on the table or on the column.
pub(super) fn column_visible(
    session: &ResolvedSession,
    engine: &dyn StorageEngine,
    txn: TxnId,
    object: &str,
    column: &str,
) -> Result<bool, Error> {
    for privilege in COLUMN_PRIVILEGES {
        if session.has_column_privilege(engine, txn, object, column, privilege)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The reference's name of a built-in type (`udt_name`); `None` for an enum, which is named by
/// its own type.
pub(super) const fn udt_name(ty: ColumnType) -> Option<&'static str> {
    use nusadb_core::engine::ArrayElem as E;
    Some(match ty {
        ColumnType::Bool => "bool",
        ColumnType::Int => "int4",
        ColumnType::SmallInt => "int2",
        ColumnType::BigInt => "int8",
        ColumnType::Float => "float8",
        ColumnType::Real => "float4",
        ColumnType::Text => "text",
        ColumnType::VarChar(_) => "varchar",
        ColumnType::Char(_) => "bpchar",
        ColumnType::Bytes => "bytea",
        ColumnType::Timestamp => "timestamp",
        ColumnType::TimestampTz => "timestamptz",
        ColumnType::Date => "date",
        ColumnType::Time => "time",
        ColumnType::TimeTz => "timetz",
        ColumnType::Uuid => "uuid",
        ColumnType::Macaddr => "macaddr",
        ColumnType::Macaddr8 => "macaddr8",
        ColumnType::Inet => "inet",
        ColumnType::Cidr => "cidr",
        ColumnType::Bit(_) => "bit",
        ColumnType::VarBit(_) => "varbit",
        ColumnType::Range(kind) => kind.name(),
        ColumnType::Numeric { .. } => "numeric",
        ColumnType::Json => "json",
        ColumnType::Jsonb => "jsonb",
        ColumnType::Interval => "interval",
        ColumnType::Array(elem) => match elem {
            E::Bool => "_bool",
            E::Int => "_int4",
            E::Float => "_float8",
            E::Numeric => "_numeric",
            E::Text => "_text",
            E::Date => "_date",
            E::Time => "_time",
            E::Timestamp => "_timestamp",
            E::TimestampTz => "_timestamptz",
            E::Uuid => "_uuid",
        },
        ColumnType::Vector(_) => "vector",
        ColumnType::Geometry(kind) => kind.name(),
        ColumnType::Tsvector => "tsvector",
        ColumnType::Tsquery => "tsquery",
        ColumnType::Xml => "xml",
        ColumnType::Enum => return None,
    })
}

/// `udt_catalog`, `udt_schema` and `udt_name` of a value of type `ty`, whose enum type (for an
/// enum) is `enum_type`, a name that may carry its schema (`schema.name`). A built-in type lives
/// in no schema of this engine, so its `udt_schema` is `NULL`.
pub(super) fn udt_columns(ty: ColumnType, enum_type: Option<&str>) -> [ast::Value; 3] {
    let catalog = ast::Value::Text(super::session_ctx::current_database());
    if let Some(name) = udt_name(ty) {
        return [catalog, ast::Value::Null, ast::Value::Text(name.to_owned())];
    }
    match enum_type {
        Some(full) => {
            let (schema, name) = full
                .split_once('.')
                .unwrap_or((nusadb_core::PUBLIC_SCHEMA, full));
            [
                catalog,
                ast::Value::Text(schema.to_owned()),
                ast::Value::Text(name.to_owned()),
            ]
        },
        None => [catalog, ast::Value::Null, ast::Value::Null],
    }
}

/// `is_identity` and `identity_generation` of a column whose stored default is `default_sql`:
/// `YES` and `ALWAYS` or `BY DEFAULT` for an identity column, `NO` and `NULL` otherwise (a
/// `SERIAL` column included).
pub(super) fn identity_columns(
    default_sql: Option<&str>,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> Result<[ast::Value; 2], Error> {
    let yes = |generation: &str| {
        [
            ast::Value::Text("YES".to_owned()),
            ast::Value::Text(generation.to_owned()),
        ]
    };
    let Some(sql) = default_sql else {
        return Ok([ast::Value::Text("NO".to_owned()), ast::Value::Null]);
    };
    if coldefault::identity_always_sequence(sql).is_some() {
        return Ok(yes("ALWAYS"));
    }
    if coldefault::identity_by_default_sequence(sql).is_some() {
        return Ok(yes("BY DEFAULT"));
    }
    if let Some(sequence) = coldefault::serial_prefixed_sequence(sql)
        && seqcatalog::is_identity(engine, txn, sequence)?
    {
        return Ok(yes("BY DEFAULT"));
    }
    Ok([ast::Value::Text("NO".to_owned()), ast::Value::Null])
}

/// The rows `information_schema.columns` lists for the columns of every plain view the session may
/// see a column of, in the order of [`crate::planner::InfoSchemaView::Columns`]: each column's
/// result type (a column read straight from a table keeps that column's declared type, its length
/// and its enum type), nullable, with no default and not an identity column.
pub(super) fn view_column_rows(
    scope: &crate::planner::InfoSchemaScope,
    engine: &dyn StorageEngine,
    txn: TxnId,
    session: &ResolvedSession,
) -> Result<Vec<Row>, Error> {
    let mut views = super::ops::all_plain_views(engine, txn)?;
    views.retain(|(schema, name)| scope.admits(schema, name));
    if !session.is_superuser() {
        let objects: Vec<(crate::ast::ObjectKind, String)> = views
            .iter()
            .map(|(schema, name)| (crate::ast::ObjectKind::Table, format!("{schema}.{name}")))
            .collect();
        session.read_ahead(engine, txn, &objects)?;
    }
    let mut rows = Vec::new();
    if views.is_empty() {
        return Ok(rows);
    }
    let resolver = Resolver::new(engine, txn, Some(catalog_fingerprint(engine, txn)?));
    for (schema, name) in views {
        let object = format!("{schema}.{name}");
        let Some(columns) = resolver.listed(&schema, &name) else {
            continue;
        };
        for (pos, column) in columns.iter().enumerate() {
            if !column_visible(session, engine, txn, &object, &column.name)? {
                continue;
            }
            let enum_type = match (&column.origin, column.ty) {
                (Some(origin), ColumnType::Enum) => super::lookup_enum_column(
                    engine,
                    txn,
                    &origin.schema,
                    &origin.table,
                    &origin.column,
                )?,
                _ => None,
            };
            let mut row =
                super::ops::column_row(&schema, &name, &column.name, pos, column.ty, true, None);
            row.extend(udt_columns(column.ty, enum_type.as_deref()));
            row.extend([ast::Value::Text("NO".to_owned()), ast::Value::Null]);
            rows.push(row);
        }
    }
    Ok(rows)
}

/// One result column of a view.
#[derive(Debug, Clone)]
pub(super) struct ViewColumn {
    /// The column's name.
    pub(super) name: String,
    /// Its type: the declared type of the table column it reads straight from, else the type a
    /// `CAST` computing it names, else the type of the expression computing it.
    pub(super) ty: ColumnType,
    /// The table column it reads straight from, if any.
    origin: Option<describe::ColumnOrigin>,
}

/// The result columns of the view `schema.name`, as a query of `SELECT *` from it reads them;
/// `None` when its definition no longer analyzes (it reads something dropped since).
pub(super) fn view_columns(
    engine: &dyn StorageEngine,
    txn: TxnId,
    schema: &str,
    name: &str,
) -> Option<Vec<ViewColumn>> {
    Resolver::new(engine, txn, None)
        .listed(schema, name)
        .map(|columns| columns.to_vec())
}

/// The most views whose result columns [`VIEW_COLUMNS`] keeps.
const MAX_CACHED_VIEWS: usize = 4096;

/// The result columns of views as last worked out, shared by every session of the process.
static VIEW_COLUMNS: LazyLock<Mutex<HashMap<ViewKey, CachedView>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The two hashers [`catalog_fingerprint`] combines, keyed once per process.
static FINGERPRINT_HASHERS: LazyLock<(std::hash::RandomState, std::hash::RandomState)> =
    LazyLock::new(|| (std::hash::RandomState::new(), std::hash::RandomState::new()));

/// What the result columns of a view are worked out from besides the catalog: the database, the
/// view, and the session's names (its search path, current schema and temporary schema), which a
/// view made without a record of its names resolves them through.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ViewKey {
    database: String,
    schema: String,
    name: String,
    search_path: Vec<String>,
    current_schema: String,
    temp_schema: Option<String>,
}

/// A view's result columns and the catalog they were worked out under.
struct CachedView {
    fingerprint: u128,
    columns: Arc<[ViewColumn]>,
}

/// The catalogs a view's result columns cannot depend on: who owns or may use what, the comments,
/// the column defaults, and the state of sequences and indexes. Leaving them out keeps a grant, a
/// comment or a `nextval` from making every view's columns be worked out again.
const UNTYPED_CATALOGS: &[&str] = &[
    crate::rbac::OWNER_CATALOG,
    crate::rbac::PRIVILEGE_CATALOG,
    crate::rbac::COLUMN_PRIVILEGE_CATALOG,
    crate::rbac::REVOKED_DEFAULT_CATALOG,
    crate::rbac::ROLE_CATALOG,
    crate::rbac::ROLE_MEMBER_CATALOG,
    crate::rbac::LEGACY_SEQUENCE_CATALOG,
    super::comment::COMMENT_CATALOG,
    super::seqcatalog::SEQUENCE_CATALOG,
    super::coldefault::DEFAULT_CATALOG,
    super::char_canon::CANON_CATALOG,
    super::ops::VECTOR_GRAPH_CATALOG,
];

/// A digest of everything in the catalog, as `txn` sees it, that the result columns of a view can
/// depend on: the name, id and columns of every table, and every row of each other catalog but
/// those in [`UNTYPED_CATALOGS`]. Two transactions that see the same digest work out the same
/// columns for a view.
///
/// # Errors
/// Propagates storage errors.
fn catalog_fingerprint(engine: &dyn StorageEngine, txn: TxnId) -> Result<u128, Error> {
    /// Feeds formatted text to both hashers.
    struct Both<'h>(&'h mut dyn Hasher, &'h mut dyn Hasher);
    impl std::fmt::Write for Both<'_> {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0.write(text.as_bytes());
            self.1.write(text.as_bytes());
            Ok(())
        }
    }
    let (first, second) = &*FINGERPRINT_HASHERS;
    let mut a = first.build_hasher();
    let mut b = second.build_hasher();
    for (schema, name) in engine.list_tables_qualified_as_of(txn)? {
        if UNTYPED_CATALOGS.contains(&name.as_str()) {
            continue;
        }
        let Some(table) = engine.lookup_table_as_of_in(txn, &schema, &name)? else {
            continue;
        };
        let mut both = Both(&mut a, &mut b);
        std::fmt::Write::write_fmt(
            &mut both,
            format_args!("{schema}\0{name}\0{}\0{:?}\0", table.id.0, table.columns),
        )
        .map_err(|e| Error::Internal(e.to_string()))?;
        if name.starts_with(crate::SYSTEM_TABLE_PREFIX) {
            let mut scan = engine.scan(txn, table.id)?;
            while let Some((_, bytes)) = scan.try_next()? {
                bytes.len().hash(&mut a);
                bytes.len().hash(&mut b);
                a.write(&bytes);
                b.write(&bytes);
            }
        }
    }
    Ok(u128::from(a.finish()) << 64 | u128::from(b.finish()))
}

/// The result columns of a relation or query: each with the name it is listed under, if it has
/// one, and the type [`defined_types`] gives it, if it gives one.
type NamedTypes = Vec<(Option<String>, Option<ColumnType>)>;

/// Whether `defined`, the type a definition's text gives a column, says more of a column of type
/// `found` than `found` does: the length of a text, the precision and scale of a `NUMERIC`, or
/// `REAL` for a double.
const fn refines(found: ColumnType, defined: ColumnType) -> bool {
    matches!(
        (found, defined),
        (
            ColumnType::Text,
            ColumnType::VarChar(_) | ColumnType::Char(_)
        ) | (ColumnType::Float, ColumnType::Real)
            | (ColumnType::Numeric { .. }, ColumnType::Numeric { .. })
    )
}

/// Works out the result columns of views for one listing (a read of `information_schema.columns`,
/// a `SHOW COLUMNS`), so that the work grows with the number of views and not with how deep they
/// read one another: each view listed is analyzed once, the analysis of one view gives the result
/// columns of every view it reads at any depth, and the text of each view's and materialized view's
/// definition is read for the types it names at most once.
struct Resolver<'e> {
    engine: &'e dyn StorageEngine,
    txn: TxnId,
    /// The catalog digest (see [`catalog_fingerprint`]) the listed views' columns are kept under in
    /// [`VIEW_COLUMNS`] between listings, when the listing keeps them there.
    fingerprint: Option<u128>,
    found: std::cell::RefCell<Found>,
}

/// What a [`Resolver`] has found so far, by the key of a view or materialized view
/// (`schema.name`, or the bare name in `public`).
#[derive(Default)]
struct Found {
    /// The result columns of each plain view an analysis inlined, by name and by the type of the
    /// expression computing each.
    inlined: crate::analyzer::InlinedViews,
    /// The views analyzed on their own because no analysis had inlined them yet.
    analyzed: HashSet<String>,
    /// The types the text of each view's definition gives its result columns, by position.
    defined: HashMap<String, Vec<Option<ColumnType>>>,
    /// The same for each materialized view.
    matview_defined: HashMap<String, Vec<Option<ColumnType>>>,
    /// The views and materialized views whose text is being read, outermost first: one met again
    /// reads itself, and says nothing of its columns.
    open: Vec<String>,
}

impl<'e> Resolver<'e> {
    fn new(engine: &'e dyn StorageEngine, txn: TxnId, fingerprint: Option<u128>) -> Self {
        Self {
            engine,
            txn,
            fingerprint,
            found: std::cell::RefCell::new(Found::default()),
        }
    }

    /// The result columns of the view `schema.name` as `information_schema.columns` lists them,
    /// as last worked out under this listing's catalog digest when [`VIEW_COLUMNS`] holds them, and
    /// worked out (and kept there) otherwise. `None` when its definition no longer analyzes.
    fn listed(&self, schema: &str, name: &str) -> Option<Arc<[ViewColumn]>> {
        let Some(fingerprint) = self.fingerprint else {
            return self.work_out(schema, name).map(Into::into);
        };
        let catalog = ExecCatalog::new(self.engine, self.txn);
        let key = ViewKey {
            database: super::session_ctx::current_database(),
            schema: schema.to_owned(),
            name: name.to_owned(),
            search_path: crate::Catalog::search_path(&catalog),
            current_schema: crate::Catalog::current_schema(&catalog),
            temp_schema: crate::Catalog::temp_schema(&catalog),
        };
        let held = VIEW_COLUMNS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .filter(|cached| cached.fingerprint == fingerprint)
            .map(|cached| Arc::clone(&cached.columns));
        if held.is_some() {
            return held;
        }
        let columns: Arc<[ViewColumn]> = self.work_out(schema, name)?.into();
        let mut cache = VIEW_COLUMNS.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= MAX_CACHED_VIEWS && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(
            key,
            CachedView {
                fingerprint,
                columns: Arc::clone(&columns),
            },
        );
        drop(cache);
        Some(columns)
    }

    /// Analyze `SELECT * FROM schema.name` as the bootstrap superuser, keeping the result columns
    /// of every view the analysis inlines.
    fn analyze(&self, schema: &str, name: &str) -> Option<crate::planner::LogicalPlan> {
        let catalog = ExecCatalog {
            user: crate::BOOTSTRAP_SUPERUSER.to_owned(),
            ..ExecCatalog::new(self.engine, self.txn)
        };
        let sql = format!(
            "SELECT * FROM {}.{}",
            crate::analyzer::quote_identifier(schema),
            crate::analyzer::quote_identifier(name)
        );
        let statement = crate::parse(&sql).ok()?;
        let (logical, inlined) = crate::analyzer::collecting_inlined_views(|| {
            crate::analyzer::analyze(statement, &catalog)
        });
        let mut found = self.found.borrow_mut();
        for (key, columns) in inlined {
            found.inlined.entry(key).or_insert(columns);
        }
        drop(found);
        logical.ok()
    }

    /// The result columns of the view `schema.name`: each column's name, and its type, which is
    /// the declared type of the table column it reads straight from, else the type its expression
    /// computes, refined by the type the view's definition names for it ([`refines`]).
    fn work_out(&self, schema: &str, name: &str) -> Option<Vec<ViewColumn>> {
        let logical = self.analyze(schema, name)?;
        let physical = crate::planner::plan(logical.clone());
        let crate::planner::LogicalPlan::Select(plan) = logical else {
            return None;
        };
        let origins =
            describe::plan_column_origins(&physical, self.engine, self.txn).unwrap_or_default();
        // Only a text, a double or a `NUMERIC` column can say less than the definition does.
        let refinable = plan.projection.iter().enumerate().any(|(at, p)| {
            let found = origins
                .get(at)
                .and_then(Option::as_ref)
                .map_or(p.expr.ty, |o| o.declared);
            matches!(
                found,
                ColumnType::Text | ColumnType::Float | ColumnType::Numeric { .. }
            )
        });
        let defined = if refinable {
            self.view_defined(&crate::analyzer::qualified_display(schema, name))
        } else {
            Vec::new()
        };
        let defined = if defined.len() == plan.projection.len() {
            defined
        } else {
            Vec::new()
        };
        Some(
            plan.projection
                .into_iter()
                .enumerate()
                .map(|(at, p)| {
                    let origin = origins.get(at).cloned().flatten();
                    let found = origin.as_ref().map_or(p.expr.ty, |o| o.declared);
                    let ty = defined
                        .get(at)
                        .copied()
                        .flatten()
                        .filter(|defined| refines(found, *defined))
                        .unwrap_or(found);
                    ViewColumn {
                        name: p.name,
                        ty,
                        origin,
                    }
                })
                .collect(),
        )
    }

    /// The columns of the view `schema.name` as another view's definition reads them: each name,
    /// and the type its expression computes, refined by the type the view's definition names for
    /// it. `None` when it does not analyze.
    fn read_view(&self, schema: &str, name: &str) -> Option<NamedTypes> {
        let key = crate::analyzer::qualified_display(schema, name);
        let inlined = |found: &Found| found.inlined.get(&key).cloned();
        let mut columns = inlined(&self.found.borrow());
        if columns.is_none() && self.found.borrow_mut().analyzed.insert(key.clone()) {
            self.analyze(schema, name)?;
            columns = inlined(&self.found.borrow());
        }
        let columns = columns?;
        let defined = self.view_defined(&key);
        let defined = if defined.len() == columns.len() {
            defined
        } else {
            Vec::new()
        };
        Some(
            columns
                .into_iter()
                .enumerate()
                .map(|(at, (name, found))| {
                    let ty = defined
                        .get(at)
                        .copied()
                        .flatten()
                        .filter(|defined| refines(found, *defined))
                        .unwrap_or(found);
                    (Some(name), Some(ty))
                })
                .collect(),
        )
    }

    /// [`Self::defined_types`] of the definition of the view `key`, read through the names it
    /// was bound to (through the search path for one made without a record of them).
    fn view_defined(&self, key: &str) -> Vec<Option<ColumnType>> {
        if let Some(defined) = self.found.borrow().defined.get(key) {
            return defined.clone();
        }
        let defined = self.reading(key, || {
            let Ok(Some(sql)) = lookup_view_definition(self.engine, self.txn, key) else {
                return Vec::new();
            };
            let bindings = lookup_view_bindings(self.engine, self.txn, key, &sql)
                .ok()
                .flatten();
            let search_path = crate::Catalog::search_path(&ExecCatalog::new(self.engine, self.txn));
            let path = |relation: &str| {
                bindings
                    .as_ref()
                    .and_then(|b| b.relation_schema(relation))
                    .map_or_else(|| search_path.clone(), |schema| vec![schema.to_owned()])
            };
            self.defined_types(&sql, &path)
        });
        if let Some(defined) = &defined {
            self.found
                .borrow_mut()
                .defined
                .insert(key.to_owned(), defined.clone());
        }
        defined.unwrap_or_default()
    }

    /// [`Self::defined_types`] of the stored definition of the materialized view `key`, read
    /// through the search path it was made under.
    fn matview_defined(&self, key: &str, sql: &str) -> Vec<Option<ColumnType>> {
        if let Some(defined) = self.found.borrow().matview_defined.get(key) {
            return defined.clone();
        }
        let defined = self.reading(key, || {
            let stored = matview_search_path(self.engine, self.txn, key).unwrap_or_default();
            self.defined_types(sql, &|_| stored.clone())
        });
        if let Some(defined) = &defined {
            self.found
                .borrow_mut()
                .matview_defined
                .insert(key.to_owned(), defined.clone());
        }
        defined.unwrap_or_default()
    }

    /// Run `read`, the reading of the definition of `key`, unless that definition is being read
    /// already (it reads itself): `None` then.
    fn reading<R>(&self, key: &str, read: impl FnOnce() -> R) -> Option<R> {
        if self.found.borrow().open.iter().any(|open| open == key) {
            return None;
        }
        self.found.borrow_mut().open.push(key.to_owned());
        let result = crate::stack::grow_if_short(read);
        self.found.borrow_mut().open.pop();
        Some(result)
    }

    /// The type the text of the stored query `sql` gives each of its result columns, by
    /// position: the type a `CAST` making the whole column names, or the type of the column of a
    /// view, a materialized view or a table it reads straight from (a view's or a materialized
    /// view's own column typed the same way, through any depth of them). `None` for a column the
    /// text says nothing of; empty when the query is not one plain `SELECT` or its `*` cannot be
    /// listed.
    ///
    /// `path` gives the schemas an unqualified relation name of the query is looked for in, in
    /// order.
    fn defined_types(
        &self,
        sql: &str,
        path: &dyn Fn(&str) -> Vec<String>,
    ) -> Vec<Option<ColumnType>> {
        crate::parser::query_shape(sql)
            .and_then(|shape| self.shape_types(&shape, path))
            .map(|columns| columns.into_iter().map(|(_, ty)| ty).collect())
            .unwrap_or_default()
    }

    /// The result columns of a query of `shape`, each with the name it is listed under and the
    /// type [`Self::defined_types`] gives it; `None` when its `*` cannot be listed.
    fn shape_types(
        &self,
        shape: &crate::parser::QueryShape,
        path: &dyn Fn(&str) -> Vec<String>,
    ) -> Option<NamedTypes> {
        use crate::parser::ColumnSource;
        let mut read: Vec<Option<NamedTypes>> = vec![None; shape.relations.len()];
        let mut relation = |at: usize| -> Option<NamedTypes> {
            if let Some(columns) = read.get(at).cloned().flatten() {
                return Some(columns);
            }
            let columns = self.relation_types(shape.relations.get(at)?, path)?;
            if let Some(slot) = read.get_mut(at) {
                *slot = Some(columns.clone());
            }
            Some(columns)
        };
        let named = |at: usize, qualifier: &str| {
            shape.relations.get(at).is_some_and(|r| {
                r.alias
                    .as_deref()
                    .map_or(r.name == qualifier, |a| a == qualifier)
            })
        };
        let mut out = Vec::with_capacity(shape.columns.len());
        for (name, source) in &shape.columns {
            match source {
                ColumnSource::Cast(ty) => out.push((name.clone(), Some(*ty))),
                ColumnSource::Other => out.push((name.clone(), None)),
                ColumnSource::Column { qualifier, column } => {
                    let candidates: Vec<usize> = qualifier.as_ref().map_or_else(
                        || (0..shape.relations.len()).collect(),
                        |q| {
                            (0..shape.relations.len())
                                .filter(|&at| named(at, q))
                                .collect()
                        },
                    );
                    let mut found = Vec::new();
                    for at in candidates {
                        if shape.relations.get(at).is_some_and(|r| r.renamed) {
                            found.push(None);
                            continue;
                        }
                        if let Some(columns) = relation(at)
                            && let Some((_, ty)) =
                                columns.iter().find(|(n, _)| n.as_deref() == Some(column))
                        {
                            found.push(*ty);
                        }
                    }
                    let ty = match found.as_slice() {
                        [only] => *only,
                        _ => None,
                    };
                    out.push((name.clone(), ty));
                },
                ColumnSource::All(qualifier) => {
                    if shape.merges {
                        return None;
                    }
                    for at in 0..shape.relations.len() {
                        if qualifier.as_deref().is_some_and(|q| !named(at, q)) {
                            continue;
                        }
                        if shape.relations.get(at).is_some_and(|r| r.renamed) {
                            return None;
                        }
                        out.extend(relation(at)?);
                    }
                },
            }
        }
        Some(out)
    }

    /// The columns of the relation `relation` of a query's `FROM` list, each with its name and the
    /// type [`Self::defined_types`] gives it: a table's declared types, a view's as
    /// [`Self::read_view`] reads them, a materialized view's refined by its definition, a derived
    /// table's from its text. `None` when no relation of that name is found.
    fn relation_types(
        &self,
        relation: &crate::parser::FromRelation,
        path: &dyn Fn(&str) -> Vec<String>,
    ) -> Option<NamedTypes> {
        if let Some(derived) = &relation.derived {
            return self.shape_types(derived, path);
        }
        let schemas = relation
            .schema
            .as_ref()
            .map_or_else(|| path(&relation.name), |schema| vec![schema.clone()]);
        for schema in schemas {
            let key = crate::analyzer::qualified_display(&schema, &relation.name);
            if let Ok(Some(table)) =
                self.engine
                    .lookup_table_as_of_in(self.txn, &schema, &relation.name)
            {
                let mut columns: NamedTypes = table
                    .columns
                    .iter()
                    .map(|c| (Some(c.name.clone()), Some(c.ty)))
                    .collect();
                if let Ok(Some(sql)) = load_view_def(self.engine, self.txn, MATVIEW_CATALOG, &key) {
                    let defined = self.matview_defined(&key, &sql);
                    if defined.len() == columns.len() {
                        for ((_, ty), defined) in columns.iter_mut().zip(defined) {
                            if let (Some(found), Some(defined)) = (*ty, defined)
                                && refines(found, defined)
                            {
                                *ty = Some(defined);
                            }
                        }
                    }
                }
                return Some(columns);
            }
            if let Ok(Some(_)) = lookup_view_definition(self.engine, self.txn, &key) {
                return self.read_view(&schema, &relation.name);
            }
        }
        None
    }
}

/// `schema` with each column typed as `information_schema.columns` types it when `schema` is the
/// result of a plain view (see [`view_columns`]), and unchanged otherwise.
pub(super) fn with_view_column_types(
    mut schema: TableSchema,
    engine: &dyn StorageEngine,
    txn: TxnId,
) -> TableSchema {
    if schema.id != nusadb_core::TableId(0) {
        return schema;
    }
    if let Some(columns) = view_columns(engine, txn, &schema.schema, &schema.name)
        && columns.len() == schema.columns.len()
    {
        for (column, typed) in schema.columns.iter_mut().zip(columns) {
            column.ty = typed.ty;
        }
    }
    schema
}

/// `information_schema.parameters`: one row per parameter of every function and procedure the
/// session may call (`EXECUTE`, which every role holds unless it was revoked from `PUBLIC`) or
/// owns, as the reference shows them. `specific_name` is the routine's name, which is unique in its
/// schema. A parameter of a routine an earlier release stored without types has no type (`NULL`).
pub(super) fn parameters(engine: &dyn StorageEngine, txn: TxnId) -> Result<Vec<Row>, Error> {
    let user = super::session_ctx::current_user();
    let session = ResolvedSession::resolve(engine, txn, &user)?;
    let mut rows = Vec::new();
    let mut push =
        |schema: &str, name: &str, params: Vec<(String, Option<String>, Option<ColumnType>)>| {
            for (pos, (mode, param, ty)) in params.into_iter().enumerate() {
                let nullable_int =
                    |v: Option<u32>| v.map_or(ast::Value::Null, |n| ast::Value::Int(i64::from(n)));
                let udt = ty.map_or_else(
                    || {
                        [
                            ast::Value::Text(super::session_ctx::current_database()),
                            ast::Value::Null,
                            ast::Value::Null,
                        ]
                    },
                    |ty| udt_columns(ty, None),
                );
                let mut row = vec![
                    ast::Value::Text(super::session_ctx::current_database()),
                    ast::Value::Text(schema.to_owned()),
                    ast::Value::Text(name.to_owned()),
                    ast::Value::Int(i64::try_from(pos + 1).unwrap_or(0)),
                    ast::Value::Text(mode),
                    ast::Value::Text("NO".to_owned()),
                    ast::Value::Text("NO".to_owned()),
                    param.map_or(ast::Value::Null, ast::Value::Text),
                    ty.map_or(ast::Value::Null, |ty| {
                        ast::Value::Text(super::ops::info_schema_data_type(ty).to_owned())
                    }),
                    nullable_int(ty.and_then(super::ops::char_max_length)),
                    nullable_int(ty.and_then(super::ops::numeric_precision)),
                    nullable_int(ty.and_then(super::ops::numeric_scale)),
                ];
                row.extend(udt);
                row.push(ast::Value::Null);
                rows.push(row);
            }
        };
    let execute = crate::ast::Privilege::Execute;
    for f in function::all_functions(engine, txn)? {
        let key = function::routine_key(&f.schema, &f.name);
        if !session.has_privilege(engine, txn, crate::ast::ObjectKind::Function, &key, execute)? {
            continue;
        }
        let names = f.param_names();
        let params = (0..f.param_count)
            .map(|at| {
                (
                    "IN".to_owned(),
                    names.get(at).cloned(),
                    f.param_types.get(at).copied().flatten(),
                )
            })
            .collect();
        push(&f.schema, &f.name, params);
    }
    for p in procedure::all_procedures(engine, txn)? {
        let key = function::routine_key(&p.schema, &p.name);
        if !session.has_privilege(
            engine,
            txn,
            crate::ast::ObjectKind::Procedure,
            &key,
            execute,
        )? {
            continue;
        }
        let params = p
            .params
            .iter()
            .map(|param| {
                let mode = match param.mode {
                    ast::ParamMode::In => "IN",
                    ast::ParamMode::Out => "OUT",
                    ast::ParamMode::InOut => "INOUT",
                };
                (mode.to_owned(), Some(param.name.clone()), param.ty)
            })
            .collect();
        push(&p.schema, &p.name, params);
    }
    Ok(rows)
}
