//! Per-connection plan cache.
//!
//! Re-planning every statement re-parses, re-analyzes, and re-lowers it from scratch. A client that
//! issues the same query repeatedly (dashboards, ORMs, prepared-statement-style loops) pays that cost
//! each time even though the plan is identical. [`plan_cached`] caches the planned form of a read
//! statement, keyed by its SQL text, and reuses it until the schema it was planned against changes.
//!
//! ## Correctness
//!
//! A stale plan is a wrong answer, so caching is gated by three rules, all enforced here:
//!
//! 1. **Read-only statements only.** Only `SELECT` / set-operations are cached; DDL and DML are
//!    cheap to plan and must never be served from a snapshot of an earlier schema.
//! 2. **No unversioned dependency.** A plan can bake things that change *without* bumping any table's
//!    schema version: an inlined view/UDF body, a row-level-security policy predicate, or an index
//!    choice (`CREATE`/`DROP INDEX` is unversioned). The recording catalog flags these during
//!    analysis, and such plans are not cached at all (conservative, always safe). One index
//!    dependency is re-checkable instead: for a table whose only indexes are partial, the entry
//!    keeps the indexes the analysis listed and a hit lists them again, so any `CREATE` or
//!    `DROP INDEX` on that table discards it.
//! 4. **Privilege decisions are re-checked on reuse.** A privilege gate (`has_privilege` /
//!    `owns_object`) is not baked into the plan's *shape* — it only decides whether the plan is
//!    built at all — and it can change without any table's schema version moving (a `REVOKE` from
//!    another session). So the recording catalog captures every privilege decision the analysis made
//!    and its result, and a cache hit re-runs each against the *current* catalog snapshot before the
//!    plan is served: if any decision now differs (a privilege was revoked), the entry is discarded
//!    and the statement re-analyzed, which then denies it. The re-check is the cheap part (the RBAC
//!    lookup) without the expensive part (parse/analyze/plan), and — being read from the same live
//!    snapshot the re-analysis would use — it has no cross-transaction staleness. Row-level security,
//!    whose *predicate* is baked into the plan, is not re-checkable this way and stays uncached
//!    (rule 2). Whether row-level security is on at all is re-checked like a privilege: a plan made
//!    while it was off for a table it read records that, and `ENABLE ROW LEVEL SECURITY` from any
//!    session discards the plan, which bakes no policy predicate.
//!    The schema and the definition of the type filed under each type key the analysis looked up
//!    are re-checked the same way, so a type created, dropped, moved or made again with another
//!    definition, which moves no table's version, discards a plan that named it.
//! 3. **Schema-version fingerprint.** Each entry records the schema version of *every* base table the
//!    analyzer resolved (captured by a recording catalog, which is complete by construction — the
//!    analyzer cannot resolve a table without looking it up). The entry is reused only while every one
//!    of those versions is unchanged, so any `ALTER`/`DROP`/recreate of a referenced table discards it.
//!
//! The cache must be **per connection** (hence per user): a plan bakes row-level-security predicates
//! for the analyzing user, so the wire server holds one `PlanCache` per connection and never shares it
//! across users.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use nusadb_core::{StorageEngine, TableId, TableSchema, TableStats};

use crate::analyzer::{Catalog, FunctionDef, IndexInfo, PolicyDef};
use crate::ast;
use crate::error::Error;
use crate::planner::PhysicalPlan;

/// Most entries the cache holds before it is cleared (a memory bound). Clearing on overflow stays
/// correct — a later query simply re-analyzes and repopulates it; a true LRU is a follow-up.
const MAX_PLAN_CACHE_ENTRIES: usize = 256;

/// One privilege decision the analysis made: `(kind, object, privilege)` and the boolean the
/// catalog returned. On reuse the same question is asked of the current catalog and the answer must
/// still match, or the plan is discarded (a `REVOKE` changed it).
type PrivilegeCheck = (ast::ObjectKind, String, ast::Privilege, bool);

/// One ownership decision the analysis made: `(kind, object)` and the boolean returned. Re-checked
/// on reuse exactly like a [`PrivilegeCheck`].
type OwnershipCheck = (ast::ObjectKind, String, bool);

/// One row-level-security question the analysis asked: `(schema, table)` and whether it was on.
/// Re-checked on reuse exactly like a [`PrivilegeCheck`].
type RlsCheck = (String, String, bool);

/// One type-key question the analysis asked: the key and the schema and definition of the type
/// filed under it, if any ([`Catalog::type_identity`]). Re-checked on reuse exactly like a
/// [`PrivilegeCheck`]: a type created, dropped, moved or made again with another definition moves no
/// table's schema version, and changes which type a bare name resolves to or what the plan read of
/// it.
type TypeCheck = (String, Option<(String, String)>);

/// A planned read statement plus the schema fingerprint it was planned under.
struct CachedPlan {
    /// `(table, schema version)` for every base table the plan references, sorted. The plan is reused
    /// only while each table still reports this exact version.
    fingerprint: Vec<(TableId, u32)>,
    /// Every privilege decision the analysis consulted, re-verified against the live catalog before
    /// the plan is served (see module rule 4). Empty for a plan that consulted none (e.g. a
    /// superuser plan, which short-circuits before any privilege check).
    privilege_checks: Vec<PrivilegeCheck>,
    /// Every ownership decision the analysis consulted, re-verified the same way.
    ownership_checks: Vec<OwnershipCheck>,
    /// Every row-level-security state the analysis consulted, re-verified the same way: the plan
    /// bakes in no policy predicate for a table whose security was off.
    rls_checks: Vec<RlsCheck>,
    /// Every type key the analysis looked up, with what it found, re-verified the same way.
    type_checks: Vec<TypeCheck>,
    /// The inheritance/partition metadata fingerprint at plan time, `Some` when the analysis
    /// consulted that metadata (a parent expansion, a partition prune, or merely probing a database
    /// that has edges). Re-checked on reuse: any new edge, attach/detach, or bound change moves the
    /// fingerprint and discards the entry. `None` for a plan that never consulted it.
    inheritance_fingerprint: Option<u64>,
    /// The partial indexes the analysis listed for a table that has no other index (see
    /// [`IndexListing`]), each listed again on reuse: any `CREATE` or `DROP INDEX` on such a table
    /// changes its listing and discards the entry.
    index_listings: Vec<IndexListing>,
    plan: PhysicalPlan,
}

/// One table's index listing a plan was made with: the table as the analysis named it (its schema
/// when it gave one) and the indexes the catalog listed. Recorded only when every one of them is
/// partial, so a hit can list them again and compare, instead of leaving the plan uncached as it
/// does for a table with an index over every row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexListing {
    schema: Option<String>,
    table: String,
    indexes: Vec<IndexInfo>,
}

impl IndexListing {
    /// Whether the catalog still lists exactly these indexes for the table.
    fn still_holds(&self, catalog: &dyn Catalog) -> Result<bool, Error> {
        let now = match &self.schema {
            Some(schema) => catalog.list_indexes_in(schema, &self.table)?,
            None => catalog.list_indexes(&self.table)?,
        };
        Ok(now == self.indexes)
    }
}

/// A per-(connection, user) cache of planned read statements. See the module docs for the
/// correctness rules.
#[derive(Default)]
pub struct PlanCache {
    entries: HashMap<String, CachedPlan>,
    hits: u64,
    misses: u64,
}

impl std::fmt::Debug for PlanCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanCache")
            .field("entries", &self.entries.len())
            .field("hits", &self.hits)
            .field("misses", &self.misses)
            .finish()
    }
}

impl PlanCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many cacheable reads were served from the cache (for tests/metrics).
    #[must_use]
    pub const fn hits(&self) -> u64 {
        self.hits
    }

    /// How many cacheable reads had to be planned (cache miss or stale entry).
    #[must_use]
    pub const fn misses(&self) -> u64 {
        self.misses
    }
}

/// Wraps a catalog to record which base tables a statement resolves and whether it inlines a view or
/// SQL function. The recorded set is complete because the analyzer resolves every referenced table
/// through [`Catalog::lookup_table`]; views and functions are flagged so their plans are never cached.
struct RecordingCatalog<'a> {
    inner: &'a dyn Catalog,
    /// Every base table the analysis resolved, as the catalog showed it to this transaction.
    tables: RefCell<Vec<TableSchema>>,
    saw_view: Cell<bool>,
    saw_function: Cell<bool>,
    /// Set if the plan may bake an index choice or a row-level-security predicate. Index DDL
    /// (`CREATE`/`DROP INDEX`) and policy changes do **not** bump a table's schema version, so a plan
    /// that depends on either cannot be safely invalidated by the fingerprint — such plans are not
    /// cached at all (conservative: it also skips index-bearing tables whose plan chose a seq scan).
    saw_unversioned_dep: Cell<bool>,
    /// Set if the analysis consulted inheritance/partition metadata (which changes without bumping any
    /// table's schema version). Unlike an unversioned dependency this does **not** bar caching: the
    /// entry records [`Catalog::inheritance_fingerprint`] and a cache hit re-checks it, so the plan is
    /// reusable until any edge or bound changes.
    saw_inheritance: Cell<bool>,
    /// Every privilege decision the analysis asked for, captured with its result so a cache hit can
    /// re-verify it against the live catalog (module rule 4). These do **not** bar caching.
    privilege_checks: RefCell<Vec<PrivilegeCheck>>,
    /// Every ownership decision the analysis asked for, captured the same way.
    ownership_checks: RefCell<Vec<OwnershipCheck>>,
    /// Every row-level-security state the analysis asked for, captured the same way.
    rls_checks: RefCell<Vec<RlsCheck>>,
    /// Every type key the analysis looked up, captured the same way.
    type_checks: RefCell<Vec<TypeCheck>>,
    /// The listings of tables whose only indexes are partial, re-checked on reuse.
    index_listings: RefCell<Vec<IndexListing>>,
}

impl<'a> RecordingCatalog<'a> {
    fn new(inner: &'a dyn Catalog) -> Self {
        Self {
            inner,
            tables: RefCell::new(Vec::new()),
            saw_view: Cell::new(false),
            saw_function: Cell::new(false),
            saw_unversioned_dep: Cell::new(false),
            saw_inheritance: Cell::new(false),
            privilege_checks: RefCell::new(Vec::new()),
            ownership_checks: RefCell::new(Vec::new()),
            rls_checks: RefCell::new(Vec::new()),
            type_checks: RefCell::new(Vec::new()),
            index_listings: RefCell::new(Vec::new()),
        }
    }

    /// Note that the analysis listed `indexes` for `table`. A plan that can see an index may lower
    /// to an `IndexScan`, and index DDL bumps no schema version. When every listed index is
    /// partial the listing is kept and compared again on reuse; any other index makes the plan
    /// uncached (conservative: it fires even when the planner ultimately picks a seq scan).
    fn note_indexes(&self, schema: Option<&str>, table: &str, indexes: &[IndexInfo]) {
        if indexes.is_empty() {
            return;
        }
        if indexes.iter().all(|i| i.predicate.is_some()) {
            self.index_listings.borrow_mut().push(IndexListing {
                schema: schema.map(str::to_owned),
                table: table.to_owned(),
                indexes: indexes.to_vec(),
            });
        } else {
            self.saw_unversioned_dep.set(true);
        }
    }
}

impl Catalog for RecordingCatalog<'_> {
    fn catalog_for_stored_sql(&self) -> &dyn Catalog {
        // Itself, not the wrapped catalog: what a stored definition reads is recorded like the rest.
        self
    }

    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error> {
        let schema = self.inner.lookup_table(name)?;
        if let Some(s) = &schema {
            self.tables.borrow_mut().push(s.clone());
        }
        Ok(schema)
    }

    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        let resolved = self.inner.lookup_table_in(schema, name)?;
        if let Some(s) = &resolved {
            self.tables.borrow_mut().push(s.clone());
        }
        Ok(resolved)
    }

    fn routine_path(&self) -> Option<Vec<String>> {
        self.inner.routine_path()
    }

    fn search_path(&self) -> Vec<String> {
        // Forward the session search path: an unqualified name must resolve under the real
        // session path during cached-plan analysis, not the default `public`, or the wire's read
        // path would bind bare names to the wrong schema.
        self.inner.search_path()
    }

    fn current_schema(&self) -> String {
        self.inner.current_schema()
    }

    fn temp_schema(&self) -> Option<String> {
        // Forward the session's temp schema: it must come from the wrapped catalog (the wire reads
        // it from the connection's settings), NOT the default, which reads the thread-local session
        // context — stale on a reused pool thread, so an unqualified name would bind to another
        // connection's temp table.
        self.inner.temp_schema()
    }

    fn has_instead_of_trigger(
        &self,
        name: &str,
        event: crate::ast::TriggerEvent,
    ) -> Result<bool, Error> {
        // Forward: the wrapped catalog holds the real trigger store. The plan is already
        // non-cacheable (any view DML consulted `lookup_view` first).
        self.inner.has_instead_of_trigger(name, event)
    }

    fn session_timezone(&self) -> Option<String> {
        // Forward the session time zone for the same reason as `temp_schema`: the default reads
        // the thread-local session context, which is stale on a reused pool thread — the analyzer
        // must pin THIS connection's zone before folding temporal constants.
        self.inner.session_timezone()
    }

    fn lookup_view(&self, name: &str) -> Result<Option<String>, Error> {
        let view = self.inner.lookup_view(name)?;
        if view.is_some() {
            self.saw_view.set(true);
        }
        Ok(view)
    }

    fn lookup_function(&self, name: &str) -> Result<Option<FunctionDef>, Error> {
        let func = self.inner.lookup_function(name)?;
        if func.is_some() {
            self.saw_function.set(true);
        }
        Ok(func)
    }

    fn lookup_function_in(&self, schema: &str, name: &str) -> Result<Option<FunctionDef>, Error> {
        let func = self.inner.lookup_function_in(schema, name)?;
        if func.is_some() {
            self.saw_function.set(true);
        }
        Ok(func)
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
    ) -> Result<Option<crate::analyzer::ProcedureDef>, Error> {
        self.inner.lookup_procedure(schema, name)
    }

    fn any_inheritance(&self) -> Result<bool, Error> {
        // A query's shape can depend on the current inheritance/partition edges (which parent expands
        // to which descendants, which partitions prune), and those change without bumping any table's
        // schema version. Rather than bar caching, remember that this metadata was consulted: the
        // entry then records the metadata fingerprint and a cache hit re-checks it, so the plan is
        // reused until any edge or bound changes. Recorded even when the answer is `false` — the
        // empty state fingerprints as 0, so creating the *first* edge also invalidates plans built
        // when there was none (they would otherwise skip an expansion they now need).
        self.saw_inheritance.set(true);
        self.inner.any_inheritance()
    }

    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, Error> {
        self.saw_inheritance.set(true);
        self.inner.inheritance_descendants(table)
    }

    // Partition pruning bakes the expansion's branch set from the WHERE constants (part of the cache
    // key, the SQL text) and the partition bounds/edges (covered by the metadata fingerprint) — so a
    // pruned plan is safely reusable while the fingerprint holds.
    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, Error> {
        self.saw_inheritance.set(true);
        self.inner.partition_key_columns(table)
    }
    fn partitions_to_prune(
        &self,
        parent: &str,
        constraints: &[crate::PruneConstraint],
    ) -> Result<Vec<String>, Error> {
        self.saw_inheritance.set(true);
        self.inner.partitions_to_prune(parent, constraints)
    }
    fn inheritance_fingerprint(&self) -> Result<u64, Error> {
        self.inner.inheritance_fingerprint()
    }

    fn list_indexes(&self, table: &str) -> Result<Vec<IndexInfo>, Error> {
        let indexes = self.inner.list_indexes(table)?;
        self.note_indexes(None, table, &indexes);
        Ok(indexes)
    }
    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, Error> {
        let enabled = self.inner.rls_enabled(schema, name)?;
        // An RLS-enabled table bakes a policy predicate into the plan; policy changes are unversioned,
        // so the plan cannot be safely reused: do not cache it. A table whose security is off bakes
        // no predicate, and turning it on moves no schema version: record the answer so a hit
        // re-checks it (module rule 4).
        if enabled {
            self.saw_unversioned_dep.set(true);
        }
        self.rls_checks
            .borrow_mut()
            .push((schema.to_owned(), name.to_owned(), enabled));
        Ok(enabled)
    }

    fn list_indexes_in(&self, schema: &str, name: &str) -> Result<Vec<IndexInfo>, Error> {
        let indexes = self.inner.list_indexes_in(schema, name)?;
        self.note_indexes(Some(schema), name, &indexes);
        Ok(indexes)
    }

    // Everything else delegates unchanged.
    fn table_stats(&self, table: &str) -> Result<Option<TableStats>, Error> {
        self.inner.table_stats(table)
    }
    fn approx_row_count(&self, table: &str) -> Result<u64, Error> {
        self.inner.approx_row_count(table)
    }
    fn table_stats_in(&self, schema: &str, name: &str) -> Result<Option<TableStats>, Error> {
        self.inner.table_stats_in(schema, name)
    }
    fn approx_row_count_in(&self, schema: &str, name: &str) -> Result<u64, Error> {
        self.inner.approx_row_count_in(schema, name)
    }
    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, Error> {
        self.inner.lookup_view_columns(name)
    }
    fn view_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.view_filed_in(key)
    }
    fn sequence_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.sequence_filed_in(key)
    }
    fn lookup_view_check_option(&self, name: &str) -> Result<bool, Error> {
        // Delegation is enough: any write through a view already went through `lookup_view`, which
        // sets `saw_view` and makes the plan non-cacheable.
        self.inner.lookup_view_check_option(name)
    }

    fn lookup_view_bindings(
        &self,
        key: &str,
        definition: &str,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        // Delegation is enough, as for the check option: a view read made the plan non-cacheable.
        self.inner.lookup_view_bindings(key, definition)
    }
    fn lookup_policy_bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &crate::PolicyDef,
    ) -> Result<Option<crate::analyzer::NameBindings>, Error> {
        // A policy changes only with its table's policies, which every plan reading the table
        // depends on already.
        self.inner.lookup_policy_bindings(schema, table, policy)
    }
    fn bound_relation(&self, name: &str) -> Option<String> {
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
    fn lookup_composite(
        &self,
        name: &str,
    ) -> Result<Option<Vec<(String, crate::composite::FieldType)>>, Error> {
        self.inner.lookup_composite(name)
    }
    fn lookup_composite_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        self.inner.lookup_composite_column(schema, table, column)
    }
    fn lookup_enum_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        self.inner.lookup_enum_column(schema, table, column)
    }
    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        self.inner.enum_labels(name)
    }
    fn domain_base_type(&self, name: &str) -> Result<Option<nusadb_core::ColumnType>, Error> {
        self.inner.domain_base_type(name)
    }
    fn type_schema(&self, key: &str) -> Result<Option<String>, Error> {
        // A type name resolves through the search path, and a type created, dropped or made again
        // moves no table's version: record the type found, with its definition, so a hit asks
        // again.
        let identity = self.inner.type_identity(key)?;
        let schema = identity.as_ref().map(|(schema, _)| schema.clone());
        let mut checks = self.type_checks.borrow_mut();
        if !checks.iter().any(|(seen, _)| seen == key) {
            checks.push((key.to_owned(), identity));
        }
        Ok(schema)
    }
    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, Error> {
        self.inner.type_identity(key)
    }
    fn is_superuser(&self) -> bool {
        self.inner.is_superuser()
    }
    fn view_definer(&self, key: &str) -> Result<Option<String>, Error> {
        self.inner.view_definer(key)
    }
    fn has_privilege(
        &self,
        kind: crate::ast::ObjectKind,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        // A privilege decision is not baked into the plan's shape — it only gates whether the plan
        // is built — and it changes without any table's schema version moving (a `REVOKE` from
        // another session). Rather than bar caching, capture the decision and its result; a cache
        // hit re-verifies it against the live catalog before serving (module rule 4). (A superuser
        // short-circuits before reaching here, so its plan records nothing and is simply cached.)
        let allowed = self.inner.has_privilege(kind, object, privilege)?;
        self.privilege_checks
            .borrow_mut()
            .push((kind, object.to_owned(), privilege, allowed));
        Ok(allowed)
    }

    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        // A column-scoped decision is not version-tracked (a `REVOKE SELECT (col)` moves no schema
        // version), and the per-column check is only reached by a column-restricted session — the
        // uncommon case. Rather than record and re-verify each column, mark the plan uncached so a
        // later run re-enforces from the live grants. A session with table-wide access never reaches
        // here, so the common path keeps full caching.
        self.saw_unversioned_dep.set(true);
        self.inner.has_column_privilege(object, column, privilege)
    }

    fn has_any_column_privilege(
        &self,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error> {
        self.saw_unversioned_dep.set(true);
        self.inner.has_any_column_privilege(object, privilege)
    }

    fn owns_object(&self, kind: crate::ast::ObjectKind, object: &str) -> Result<bool, Error> {
        // Ownership gates DROP/ALTER (never cached), but a cacheable read can consult it too;
        // capture it and re-verify on reuse, like `has_privilege`.
        let owns = self.inner.owns_object(kind, object)?;
        self.ownership_checks
            .borrow_mut()
            .push((kind, object.to_owned(), owns));
        Ok(owns)
    }
    fn object_owner(
        &self,
        kind: crate::ast::ObjectKind,
        schema: &str,
        name: &str,
    ) -> Result<String, Error> {
        self.inner.object_owner(kind, schema, name)
    }
    fn role_is_superuser(&self, role: &str) -> Result<bool, Error> {
        self.inner.role_is_superuser(role)
    }
    fn may_grant_object(
        &self,
        kind: crate::ast::ObjectKind,
        object: &str,
        privilege: crate::ast::Privilege,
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
    fn current_user(&self) -> String {
        self.inner.current_user()
    }
    fn policy_roles(&self) -> Result<Vec<String>, Error> {
        self.inner.policy_roles()
    }
    fn prepared_transactions(&self) -> Result<Vec<nusadb_core::PreparedTransaction>, Error> {
        // The view is read into the plan as it stands now, which no schema version tracks: a plan
        // that read it is never cached.
        self.saw_unversioned_dep.set(true);
        self.inner.prepared_transactions()
    }
    fn sessions(&self) -> Result<Vec<crate::sessions::SessionRow>, Error> {
        // The sessions are read into the plan as they stand now: never cached, like the
        // prepared-transaction view.
        self.saw_unversioned_dep.set(true);
        self.inner.sessions()
    }

    fn note_session_signal(&self) {
        // The call acts on another session each time it runs: a plan that makes it is not kept.
        self.saw_unversioned_dep.set(true);
        self.inner.note_session_signal();
    }
    fn lookup_policies(&self, schema: &str, name: &str) -> Result<Vec<PolicyDef>, Error> {
        self.inner.lookup_policies(schema, name)
    }
}

/// Whether `stmt` is a pure read whose plan is safe to cache. DDL/DML and session-control statements
/// are excluded — they are cheap to plan and must never run against a stale schema snapshot.
const fn is_cacheable(stmt: &ast::Statement) -> bool {
    matches!(
        stmt,
        ast::Statement::Select(_) | ast::Statement::SetOperation(_)
    )
}

/// Whether every table in `fingerprint` still reports the recorded schema version. A table whose
/// version is unknown (dropped, or untracked) counts as changed, so the plan is rebuilt.
/// Whether every privilege and ownership decision the cached plan's analysis made still holds when
/// asked of the live `catalog` (the current per-statement snapshot). A `REVOKE` since the plan was
/// cached flips one of these, so the plan must not be served. A catalog error is propagated (the
/// caller then treats the entry as stale and re-analyzes, surfacing the error properly).
fn access_checks_still_hold(catalog: &dyn Catalog, entry: &CachedPlan) -> Result<bool, Error> {
    for (kind, object, privilege, expected) in &entry.privilege_checks {
        if catalog.has_privilege(*kind, object, *privilege)? != *expected {
            return Ok(false);
        }
    }
    for (kind, object, expected) in &entry.ownership_checks {
        if catalog.owns_object(*kind, object)? != *expected {
            return Ok(false);
        }
    }
    for (schema, name, expected) in &entry.rls_checks {
        if catalog.rls_enabled(schema, name)? != *expected {
            return Ok(false);
        }
    }
    for (key, expected) in &entry.type_checks {
        if catalog.type_identity(key)? != *expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether every table whose partial indexes the plan was made with still has exactly those.
fn index_listings_still_hold(catalog: &dyn Catalog, entry: &CachedPlan) -> Result<bool, Error> {
    for listing in &entry.index_listings {
        if !listing.still_holds(catalog)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn fingerprint_unchanged(engine: &dyn StorageEngine, fingerprint: &[(TableId, u32)]) -> bool {
    fingerprint
        .iter()
        .all(|&(id, version)| matches!(engine.current_schema_version(id), Ok(Some(cur)) if cur == version))
}

/// A fingerprint from the recorded tables, or `None` if any table has no tracked version — then the
/// plan cannot be safely invalidated and must not be cached (e.g. an engine that does not version
/// schemas, which keeps the cache disabled rather than risking a stale plan).
///
/// The version is the engine's current one, which includes a change another transaction has not
/// committed, while the analysis saw the committed schema. A plan whose tables do not match the
/// schema their current version names was planned against a schema that version does not describe,
/// so it is not cached: recording that version would serve the plan unchanged once the other
/// transaction commits.
fn build_fingerprint(
    engine: &dyn StorageEngine,
    tables: &[TableSchema],
) -> Option<Vec<(TableId, u32)>> {
    let mut fingerprint = Vec::with_capacity(tables.len());
    for seen in tables {
        let version = engine.current_schema_version(seen.id).ok()??;
        if engine.schema_for_version(seen.id, version).ok()?.as_ref() != Some(seen) {
            return None;
        }
        fingerprint.push((seen.id, version));
    }
    fingerprint.sort_unstable();
    fingerprint.dedup();
    Some(fingerprint)
}

/// Whether `sql` contains a positional parameter placeholder (`$1`, `$2`, …): a `$` immediately
/// followed by an ASCII digit. Used to keep parameter-substituted plans out of the by-SQL-text
/// cache, whose key still carries the placeholders while the planned statement carries the bound
/// literals. Conservative: a `$<digit>` inside a string literal reads as a placeholder here and only
/// forces a fresh plan, which is harmless.
fn sql_has_parameter_placeholder(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'$' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
}

/// Analyze and lower `stmt`, reusing a cached plan when the same `sql` was planned before and none of
/// the tables it references have changed schema.
///
/// `sql` is the cache key; `catalog` analyzes the statement and **must be scoped to the same user**
/// across calls on one `cache` (the wire server holds one cache per connection). `engine` supplies the
/// per-table schema versions used to validate and invalidate entries.
///
/// Non-read statements, and reads that inline a view or SQL function, bypass the cache entirely (they
/// are always planned fresh), so caching can never serve a stale or user-crossed plan.
///
/// # Errors
/// Propagates any analysis or planning error.
pub fn plan_cached(
    cache: &mut PlanCache,
    sql: &str,
    stmt: ast::Statement,
    catalog: &dyn Catalog,
    engine: &dyn StorageEngine,
) -> Result<PhysicalPlan, Error> {
    if !is_cacheable(&stmt) {
        return Ok(crate::plan(crate::analyze(stmt, catalog)?));
    }
    // A prepared / extended-query statement reaches here already parameter-substituted (its `$n`
    // placeholders replaced with the bound literals), but `sql` — the cache key — still holds the
    // placeholders. Caching this substituted plan under the placeholder key would serve one
    // execution's literals to a later reuse of the *same* prepared statement with *different*
    // parameters, i.e. a stale, wrong result. Plan such statements fresh every time. (A `$<digit>`
    // that only appears inside a string literal costs a cache bypass, never a wrong answer.)
    if sql_has_parameter_placeholder(sql) {
        return Ok(crate::plan(crate::analyze(stmt, catalog)?));
    }
    // The session search path is part of a plan's identity: the same SQL text
    // resolves an unqualified name to a different table under a different `search_path`, so it must
    // key the cache — otherwise a plan resolved under one path is served stale after `SET
    // search_path` changes which schema a bare name binds to.
    let key = cache_key(catalog, sql);
    if let Some(entry) = cache.entries.get(&key) {
        // Reuse only while every referenced table is at its recorded schema version, the
        // inheritance/partition metadata fingerprint (when the plan consulted it) is unmoved, AND
        // every privilege/ownership decision the analysis made still holds against the live catalog —
        // the latter re-checked from the current snapshot, so a committed `REVOKE` (even one made in
        // another session's transaction) is seen and the plan is not served.
        let inheritance_unchanged = match entry.inheritance_fingerprint {
            None => true,
            Some(recorded) => catalog.inheritance_fingerprint()? == recorded,
        };
        if fingerprint_unchanged(engine, &entry.fingerprint)
            && inheritance_unchanged
            && access_checks_still_hold(catalog, entry)?
            && index_listings_still_hold(catalog, entry)?
        {
            cache.hits += 1;
            return Ok(clone_plan(&entry.plan, sql));
        }
        // Stale: a referenced table changed schema, an inheritance/partition edge or bound moved,
        // or a privilege was revoked since this was planned.
        cache.entries.remove(&key);
    }
    cache.misses += 1;
    let recorder = RecordingCatalog::new(catalog);
    let physical = crate::plan(crate::analyze(stmt, &recorder)?);
    let cacheable = !recorder.saw_view.get()
        && !recorder.saw_function.get()
        && !recorder.saw_unversioned_dep.get();
    // A plan that consulted inheritance/partition metadata records its fingerprint (from the same
    // snapshot the analysis used) so reuse can detect any later edge or bound change.
    let inheritance_fingerprint = if recorder.saw_inheritance.get() {
        Some(catalog.inheritance_fingerprint()?)
    } else {
        None
    };
    let tables = recorder.tables.into_inner();
    if cacheable
        && !tables.is_empty()
        && let Some(fingerprint) = build_fingerprint(engine, &tables)
    {
        if cache.entries.len() >= MAX_PLAN_CACHE_ENTRIES {
            cache.entries.clear();
        }
        cache.entries.insert(
            key,
            CachedPlan {
                fingerprint,
                privilege_checks: recorder.privilege_checks.into_inner(),
                ownership_checks: recorder.ownership_checks.into_inner(),
                rls_checks: recorder.rls_checks.into_inner(),
                type_checks: recorder.type_checks.into_inner(),
                inheritance_fingerprint,
                index_listings: recorder.index_listings.into_inner(),
                plan: clone_plan(&physical, sql),
            },
        );
    }
    Ok(physical)
}

/// The stack one level of a plan takes, at most, when the plan is cloned.
const CLONE_LEVEL: usize = if cfg!(debug_assertions) {
    4 << 10
} else {
    1 << 10
};

/// The most stack a clone of a plan is given.
const MAX_CLONE_ROOM: usize = 1 << 30;

/// A copy of `plan`, made from the statement `sql`, on a stack it has room on.
///
/// The compiler derives the clone, so it checks no stack as it goes, and a plan can be thousands
/// of levels deep (a relation joined to the next, one level each). A plan reaches at most one level
/// deeper for every two bytes of its statement's text, so that bounds the stack the clone takes.
fn clone_plan(plan: &PhysicalPlan, sql: &str) -> PhysicalPlan {
    let room = (sql.len() / 2 + 64)
        .saturating_mul(CLONE_LEVEL)
        .min(MAX_CLONE_ROOM);
    crate::stack::with_room(room, || plan.clone())
}

/// The plan-cache key: the session `search_path` followed by the SQL text. Two
/// otherwise-identical queries planned under different search paths get distinct entries, so an
/// unqualified name is never served a plan that bound it to a different schema. A `\u{1}` separates
/// path entries and a `\u{0}` separates the path from the SQL — neither can appear in a schema name
/// or in normal SQL, so the key is unambiguous.
fn cache_key(catalog: &dyn Catalog, sql: &str) -> String {
    let mut key = String::new();
    // The superuser attribute leads the key. A superuser plan skips the privilege and row-level
    // security checks a non-superuser plan bakes in, and `ALTER ROLE ... NOSUPERUSER` strips that
    // attribute without changing the SQL, the role, or the search path. Keying on it means a
    // session that loses the attribute gets a cache miss — and a freshly-analyzed, checked plan —
    // instead of being served the superuser plan whose skipped checks no longer hold. (A
    // superuser short-circuits before `has_privilege`, so nothing else would mark such a plan
    // uncacheable.)
    key.push(if catalog.is_superuser() { 'S' } else { 'n' });
    key.push('\u{3}');
    // The acting role leads the key. A plan bakes the privilege decisions made when it was
    // analyzed, and `SET ROLE` changes those decisions without changing the SQL or the search path
    // — so without this a session could plan a query as a privileged role, switch to a weaker one,
    // and be served the cached plan with no check re-run.
    key.push_str(&catalog.current_user());
    key.push('\u{2}');
    for schema in catalog.search_path() {
        key.push_str(&schema);
        key.push('\u{1}');
    }
    // The session time zone joins the key: a plan may fold a zone-dependent temporal constant
    // (`TIMESTAMPTZ '…'` with no offset, a `timestamptz` wall-clock cast), so a session that ran
    // `SET TIME ZONE` must miss and re-plan under the new zone rather than be served instants
    // interpreted under the old one.
    if let Some(tz) = catalog.session_timezone() {
        key.push_str(&tz);
    }
    key.push('\u{0}');
    key.push_str(sql);
    key
}
