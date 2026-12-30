//! Semantic analysis: resolve names against the catalog, type-check
//! expressions, and lower the parser's [`ast`] into a typed
//! [`LogicalPlan`].
//!
//! The analyzer is the gate that rejects unknown tables/columns, arity errors,
//! and type mismatches *before* the planner runs. Its only outside dependency
//! is the [`Catalog`] port, so it can be tested against a trivial in-memory
//! catalog with no real storage engine.
//!
//! # NULL typing
//!
//! A bare `NULL` literal has no intrinsic type. The analyzer types it from
//! context: the target column of an `INSERT`/`UPDATE`, the other operand of a
//! binary operator, or the boolean a `WHERE` clause expects. Where no context
//! supplies a type (`SELECT NULL`, `NULL = NULL`) it is rejected with
//! [`Error::AmbiguousNull`].

// The analyzer is one tightly-connected web of free functions split across per-concern submodules
// (ADR 007); each resolves its siblings + shared helpers through a glob re-export.
#![allow(clippy::wildcard_imports)]

use std::collections::HashSet;

use nusadb_core::{ColumnDef, ColumnType, TableSchema};

use crate::ast;
use crate::error::Error;
use crate::planner::{
    AggregateCall, AlterColumnOp, AlterDatabasePlan, AlterSequencePlan, AlterTablePlan,
    AlterTriggerPlan, AlterViewSecurityPlan, AnalyzePlan, Assignment, CallPlan, CheckSpec,
    CommentObject, CommentPlan, CompositeExpr, ConflictArbiter, CreateDatabasePlan,
    CreateFunctionPlan, CreateIndexPlan, CreatePlainViewPlan, CreatePolicyPlan,
    CreateProcedurePlan, CreateSchemaPlan, CreateSequencePlan, CreateTableAsPlan, CreateTablePlan,
    CreateTriggerPlan, CryptoOp, DeletePlan, DropDatabasePlan, DropFunctionPlan, DropIndexPlan,
    DropPolicyPlan, DropProcedurePlan, DropSchemaPlan, DropSequencePlan, DropTablePlan,
    DropTriggerPlan, DropViewPlan, ForeignKeySpec, FrameBound, IndexMeta, InsertPlan, InsertSource,
    IvmBase, JoinPlan, LogicalPlan, MaterializedViewPlan, MergeMatchedAction, MergePlan, MergeWhen,
    ModifyingCteDef, OnConflictPlan, OrderByKey, OrderedSetKey, Projection, RecursiveCteDef,
    RenamePolicyPlan, SelectPlan, SetOpPlan, SetOpTree, TruncateCascadePlan, TxnCharacteristics,
    TypedCaseBranch, TypedExpr, TypedExprKind, UniqueConstraintSpec, UpdatePlan, VectorIndexSpec,
    WindowExpr, WindowFrame,
};

mod body_names;
mod body_relations;
mod cte_refs;
mod dcl;
mod ddl;
mod describe_mode;
mod dml;
mod expr;
mod select;
mod sql_function_body;
mod typecheck;
mod via_parent;
mod view_path;
mod window;
use ddl::*;
use dml::*;
use expr::*;
use select::*;
pub(crate) use sql_function_body::{
    SqlFunctionBody, name_outside_subqueries, query_call, sql_function_body,
};
use typecheck::*;
pub use view_path::{
    ABSENT_OWNER, Frozen, NameBindings, RoutineNames, RoutineOf, SequenceIdentity, SequenceMark,
    Temporary, decode_identities, distrusted_schema, encode_identities,
};
use window::*;

/// The message refusing (`42501`) a call of the routine `of` that found the object `name` of
/// `schema` of `kind`, which `object_owner` owns, under a name its record does not hold.
pub(crate) fn late_refusal(
    of: &RoutineOf,
    kind: ReadKind,
    schema: &str,
    name: &str,
    object_owner: &str,
) -> String {
    let label = of.label();
    let whose = if of.answers_for_its_table() {
        "the owner of its table"
    } else {
        "its owner"
    };
    let whose = if kind == ReadKind::Sequence {
        format!("{whose}, a superuser or the role calling it")
    } else {
        format!("{whose} or a superuser")
    };
    let shown = match kind {
        ReadKind::Function | ReadKind::Procedure => format!("{schema}.{name}()"),
        _ => format!("{schema}.{name}"),
    };
    format!(
        "{label} reads {} {shown}, which {object_owner} owns; a name not bound when {label} was \
         made reads only an object {whose} owns; drop that object, or replace \
         {label} once the object it should read exists",
        kind.word()
    )
}

/// The error a definition that noted the sequence `display` fails with once that sequence is gone:
/// `made_again` when another sequence holds its name now.
#[must_use]
pub(crate) fn replaced_sequence_error(display: &str, made_again: bool) -> Error {
    let message = if made_again {
        format!(
            "sequence {display} that this definition was made over no longer exists: a sequence \
             made since under its name is another one; replace the definition to read it"
        )
    } else {
        format!(
            "sequence {display} that this definition was made over no longer exists; replace the \
             definition once the sequence it should read exists"
        )
    };
    Error::Coded {
        message,
        sqlstate: "42P01",
    }
}

/// The refusal (`42P01`) of a call of the routine labelled `label` (a trigger's when it starts
/// `trigger `) that names an object of the schema `shut`, which another role made or was given
/// since the routine was made.
pub(crate) fn distrusted_refusal(label: &str, shut: &str) -> Error {
    let owner = if label.starts_with("trigger ") {
        "the owner of its table"
    } else {
        "the owner of the routine"
    };
    Error::Coded {
        message: format!(
            "schema {shut} is not one {label} was created over: another role owns it now; \
             replace {label}, or give the schema to {owner} or to a superuser, to use it"
        ),
        sqlstate: "42P01",
    }
}

/// Schema-resolution port used by the analyzer.
///
/// The analyzer only needs to resolve table names to schemas; it deliberately
/// does not depend on the full `StorageEngine` surface. The production engine
/// is adapted to this trait at wire-up time; tests use a small in-memory
/// implementation.
pub trait Catalog {
    /// Resolve a table name to its schema, or `Ok(None)` if it does not exist. Resolves in the
    /// default `public` namespace; use [`lookup_table_in`](Self::lookup_table_in) for a qualifier.
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, Error>;

    /// Resolve `(schema, name)` to its schema, or `Ok(None)` if it does not exist. The default
    /// delegates to [`lookup_table`](Self::lookup_table) for the `public` schema and reports
    /// `Ok(None)` for any other — correct for single-namespace test doubles; the production adapter
    /// overrides it to resolve the real `(schema, name)` catalog key under the transaction snapshot.
    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>, Error> {
        if schema == nusadb_core::PUBLIC_SCHEMA {
            self.lookup_table(name)
        } else {
            Ok(None)
        }
    }

    /// The ordered schemas an unqualified name resolves through (the session `search_path`),
    /// first to last. The default is `[public]`; the production adapter reports the connection's
    /// `SET search_path = …` list (always ending in `public`).
    fn search_path(&self) -> Vec<String> {
        vec![nusadb_core::PUBLIC_SCHEMA.to_owned()]
    }

    /// The schemas a routine body (or a trigger's action) being analyzed resolves its names
    /// through, while this catalog answers for one; `None` for any other text. Inside such a body
    /// `current_schema()` and `current_setting('search_path')` report this path rather than the
    /// calling session's.
    fn routine_path(&self) -> Option<Vec<String>> {
        None
    }

    /// The session's current schema — where an unqualified name is *created* (the first entry of the
    /// [`search_path`](Self::search_path)). Defaults to deriving from the search path.
    fn current_schema(&self) -> String {
        self.search_path()
            .into_iter()
            .next()
            .unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned())
    }

    /// The session's temporary schema (`nusadb_temp_<id>`), if this is a real session. An unqualified
    /// name resolves here FIRST (temp objects shadow the search path), but this does NOT change
    /// `current_schema` — a non-temp CREATE still targets the search-path schema. Default reads the
    /// executor session context; test doubles have none.
    fn temp_schema(&self) -> Option<String> {
        crate::executor::current_temp_schema()
    }

    /// The session's `timezone` setting in its canonical stored form, if the session carries one
    /// (`None` = UTC). [`analyze`] pins it for the statement so plan-time constant evaluation and
    /// the plan cache observe the same zone the executor will. Default reads the executor session
    /// context (the embedded path, whose pin persists across its statements); the wire adapter
    /// overrides it from the connection's settings snapshot.
    fn session_timezone(&self) -> Option<String> {
        crate::executor::current_timezone_setting()
    }

    /// The secondary indexes declared on `table`, for index-scan planning. Default empty so
    /// a minimal catalog — or one whose engine has no indexes — simply plans sequential scans; the
    /// production adapter overrides it to expose the engine's indexes. Called only for a real base
    /// table (never a CTE), so a name that does not resolve may return an empty list.
    fn list_indexes(&self, table: &str) -> Result<Vec<IndexInfo>, Error> {
        let _ = table;
        Ok(Vec::new())
    }

    /// The table's ANALYZE statistics for cost-based planning, or `None` if it has not been
    /// analyzed. Default `None` so a minimal catalog plans heuristically; the production adapter
    /// returns the engine's stored stats. Used only for a real base table (never a CTE).
    fn table_stats(&self, table: &str) -> Result<Option<nusadb_core::TableStats>, Error> {
        let _ = table;
        Ok(None)
    }

    /// The base table's `O(1)` approximate live-row count (see
    /// [`StorageEngine::approx_row_count`](nusadb_core::StorageEngine::approx_row_count)) — the
    /// vectorized-routing cardinality fallback when `ANALYZE` stats are absent. Default `Ok(0)` so a
    /// minimal catalog gives no hint; the production adapter returns the engine's estimate. A routing
    /// hint only, never a correctness input.
    fn approx_row_count(&self, table: &str) -> Result<u64, Error> {
        let _ = table;
        Ok(0)
    }

    /// [`list_indexes`](Self::list_indexes) for the table identified as `(schema, name)`, the key
    /// the analyzer holds once a reference is resolved. A bare name would go back through the
    /// search path and could land on a same-named table in another schema, so the production
    /// adapters override this to resolve by the pair; the default serves single-namespace test
    /// doubles.
    fn list_indexes_in(&self, schema: &str, name: &str) -> Result<Vec<IndexInfo>, Error> {
        let _ = schema;
        self.list_indexes(name)
    }

    /// [`table_stats`](Self::table_stats) for the table identified as `(schema, name)`.
    fn table_stats_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<nusadb_core::TableStats>, Error> {
        let _ = schema;
        self.table_stats(name)
    }

    /// [`approx_row_count`](Self::approx_row_count) for the table identified as `(schema, name)`.
    fn approx_row_count_in(&self, schema: &str, name: &str) -> Result<u64, Error> {
        let _ = schema;
        self.approx_row_count(name)
    }

    /// Whether view `name` (a `view_lookup_key`) has an `INSTEAD OF` trigger for `event` — the
    /// analyzer then plans the DML as trigger firings instead of the auto-updatable rewrite.
    /// Default `false` (test doubles without a trigger store). Every DML-on-view plan is already
    /// non-cacheable (`lookup_view` marks it), so a trigger created later is always seen.
    fn has_instead_of_trigger(
        &self,
        name: &str,
        event: crate::ast::TriggerEvent,
    ) -> Result<bool, Error> {
        let _ = (name, event);
        Ok(false)
    }

    /// The defining SQL of a non-materialized view named `name`, or `None` if no such view exists.
    /// Default `None` so a minimal catalog has no views; the production adapter reads the view
    /// catalog. The analyzer inlines the parsed body in place of a `FROM` base, like a CTE.
    fn lookup_view(&self, name: &str) -> Result<Option<String>, Error> {
        let _ = name;
        Ok(None)
    }
    /// The schema the view filed under the dotted key `key` was created in, when that is recorded.
    /// A default-schema view may hold a dot in its name (`"app.v"`), and its key then reads like
    /// `app.v`; this tells the two apart. Default `None`: not known.
    fn view_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        let _ = key;
        Ok(None)
    }
    /// The schema the sequence filed under the dotted key `key` was created in, when that is
    /// recorded, as [`Catalog::view_filed_in`] tells it of a view. Default `None`: not known.
    fn sequence_filed_in(&self, key: &str) -> Result<Option<String>, Error> {
        let _ = key;
        Ok(None)
    }

    /// The explicit output column names of the non-materialized view `name`, as declared in
    /// `CREATE VIEW name (cols) AS ...`, or an empty list if the view declared none (then the body's
    /// inferred projection names are used). Default empty; the production adapter reads the view
    /// column catalog. Applied positionally when the view body is inlined on read.
    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, Error> {
        let _ = name;
        Ok(Vec::new())
    }

    /// Whether the non-materialized view `name` was created `WITH CHECK OPTION`. Default `false`; the
    /// production adapter reads the view check-option catalog. When set, a write through the
    /// (auto-updatable) view is checked against the view's `WHERE`.
    fn lookup_view_check_option(&self, name: &str) -> Result<bool, Error> {
        let _ = name;
        Ok(false)
    }

    /// What the unqualified names of the plain view `key` (stored body `definition`, just read)
    /// were bound to when it was made, which they mean wherever it is read; `None` for a view made
    /// without a record (by an earlier release), or one an earlier release made again since, whose
    /// body resolves through the reader's path. Default `None`; the production adapter reads the
    /// view binding catalog.
    fn lookup_view_bindings(
        &self,
        key: &str,
        definition: &str,
    ) -> Result<Option<NameBindings>, Error> {
        let _ = (key, definition);
        Ok(None)
    }

    /// What the unqualified names of `policy` on table `table` of `schema` were bound to when it
    /// was made; `None` for a policy made without a record (by an earlier release), whose names
    /// resolve in the default schema alone. Default `None`; the production adapter reads the policy
    /// binding catalog.
    fn lookup_policy_bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &PolicyDef,
    ) -> Result<Option<NameBindings>, Error> {
        let _ = (schema, table, policy);
        Ok(None)
    }

    /// Under a stored definition whose names are bound ([`NameBindings`]), the schema the
    /// unqualified relation `name` was bound to, which is the only place it is looked up; `None`
    /// when no binding holds it and `name` resolves through the search path. Default `None`.
    fn bound_relation(&self, name: &str) -> Option<String> {
        let _ = name;
        None
    }

    /// [`bound_relation`](Self::bound_relation) for the sequence a `nextval` / `currval` /
    /// `setval` literal names.
    fn bound_sequence(&self, name: &str) -> Option<String> {
        let _ = name;
        None
    }

    /// Whether `schema` holds a sequence named `name`. Default `false`; the production adapter asks
    /// the engine.
    fn sequence_in(&self, schema: &str, name: &str) -> Result<bool, Error> {
        let _ = (schema, name);
        Ok(false)
    }

    /// What tells the sequence `name` of `schema` apart from every other ([`SequenceMark`]), or
    /// `None` when there is no such sequence. Default `None`; the production adapter asks the
    /// engine and the catalog of sequence makers.
    fn sequence_id(&self, schema: &str, name: &str) -> Result<Option<SequenceMark>, Error> {
        let _ = (schema, name);
        Ok(None)
    }

    /// Under a stored definition whose record notes the sequences it names by identity
    /// ([`NameBindings::identities`]), what it noted the sequence `name` of `schema` as; `None`
    /// when it noted none for it. Default `None`.
    fn recorded_sequence_id(&self, schema: &str, name: &str) -> Option<SequenceMark> {
        let _ = (schema, name);
        None
    }

    /// Whether the stored definition read now has a note of every sequence its text named by a
    /// name known when it was made ([`NameBindings::identities_noted`]): a name with its schema it
    /// has no identity for ([`Self::recorded_sequence_id`]) found no sequence then. Default `false`,
    /// as for a definition an earlier release made, whose names are read as they always were.
    fn notes_sequences(&self) -> bool {
        false
    }

    /// The definition of a SQL scalar function named `name`, or `None` if no such function exists.
    /// Default `None` so a minimal catalog has no functions; the production adapter reads
    /// the function catalog. The analyzer inlines the function body in place of a call to it.
    fn lookup_function(&self, name: &str) -> Result<Option<FunctionDef>, Error> {
        let _ = name;
        Ok(None)
    }

    /// The definition of the function `name` of `schema`, or `None`. The default answers for the
    /// default schema through [`lookup_function`](Self::lookup_function) and finds nothing elsewhere;
    /// the production adapter reads the function catalog.
    fn lookup_function_in(&self, schema: &str, name: &str) -> Result<Option<FunctionDef>, Error> {
        if schema == nusadb_core::PUBLIC_SCHEMA {
            self.lookup_function(name)
        } else {
            Ok(None)
        }
    }

    /// [`bound_relation`](Self::bound_relation) for a function a stored definition calls.
    fn bound_function(&self, name: &str) -> Option<String> {
        let _ = name;
        None
    }

    /// [`bound_relation`](Self::bound_relation) for a user-defined type a stored definition names
    /// by an unqualified name: the schema whose type it means, never found through the search path
    /// of the session reading it. Default `None`: the name resolves through the search path.
    fn bound_type(&self, name: &str) -> Option<String> {
        let _ = name;
        None
    }

    /// The procedure `name` resolves to: the one of `schema` when given, else the one of the first
    /// schema of the search path holding a procedure of the name. Default `None`; the production
    /// adapter reads the procedure catalog.
    fn lookup_procedure(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<Option<ProcedureDef>, Error> {
        let _ = (schema, name);
        Ok(None)
    }

    /// Whether *any* table in the database inherits from another — the cheap gate that lets a database
    /// with no inheritance skip the per-table descendant probe (and keep its plans cacheable). Default
    /// `false`; the production adapter checks the inheritance catalog.
    fn any_inheritance(&self) -> Result<bool, Error> {
        Ok(false)
    }

    /// The transitive inheritance descendants of `table` (children, grandchildren, …), each once.
    /// `table` and the returned names are schema-qualified edge keys (`qualified_display`:
    /// `schema.name`, bare for `public`). Default empty so a minimal catalog has no inheritance; the
    /// production adapter reads the inheritance catalog. Used to expand a query on a parent into a
    /// union over it and its descendants.
    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, Error> {
        let _ = table;
        Ok(Vec::new())
    }

    /// The partition-key columns of `table` (in key order) if it is a partitioned parent, else `None`.
    /// `table` is a schema-qualified metadata key (`qualified_display`). Default `None` (no
    /// partitioning); the production adapter reads the partition catalog. Used to find which of a
    /// query's `WHERE` predicates constrain a key column and can therefore prune partitions, and as
    /// an "is this partitioned?" probe.
    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, Error> {
        let _ = table;
        Ok(None)
    }

    /// A stable fingerprint of the inheritance + partition metadata (edges, key columns, bounds):
    /// any change to either catalog yields a different value, and `0` when none exists. Order of
    /// catalog rows does not matter. The plan cache records it for a plan that consulted inheritance
    /// metadata and re-checks it on reuse, so such plans stay cacheable yet a new edge / attach /
    /// detach / bound change invalidates them. Default `0` (no metadata, never changes).
    fn inheritance_fingerprint(&self) -> Result<u64, Error> {
        Ok(0)
    }

    /// The direct partitions of `parent` whose bound provably contains no key satisfying
    /// `constraints` — the partitions a query carrying those key predicates need not scan. Default
    /// empty (no pruning); the production adapter tests each partition's bound. A partition is
    /// returned only when *some* constraint alone proves it empty, so dropping the returned ones from
    /// the parent's scan expansion never changes results.
    fn partitions_to_prune(
        &self,
        parent: &str,
        constraints: &[PruneConstraint],
    ) -> Result<Vec<String>, Error> {
        let _ = (parent, constraints);
        Ok(Vec::new())
    }

    /// The fields of a user-defined composite type named `name`, as `(field_name, type)` in declared
    /// order, or `None` if no such composite type exists. Default `None` so a minimal catalog has no
    /// composite types; the production adapter reads the composite type registry. Used to type
    /// composite construction, field access, and comparison.
    fn lookup_composite(
        &self,
        name: &str,
    ) -> Result<Option<Vec<(String, crate::composite::FieldType)>>, Error> {
        let _ = name;
        Ok(None)
    }

    /// The composite type name of base-table column `(schema, table, column)`, or `None` if that
    /// column is not of a composite type. Default `None`; the production adapter reads the per-column
    /// composite catalog. Used to resolve `(col).field` on a composite column.
    fn lookup_composite_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        let _ = (schema, table, column);
        Ok(None)
    }

    /// The enum type name of base-table column `(schema, table, column)`, or `None` if that column is
    /// not of an enum type. Default `None`; the production adapter reads the per-column enum catalog.
    /// Used to type an enum column and to resolve a text value assigned to it into its ordinal.
    fn lookup_enum_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Error> {
        let _ = (schema, table, column);
        Ok(None)
    }

    /// The ordered labels of a user-defined enum type named `name`, or `None` if no such enum type
    /// exists. Default `None`; the production adapter reads the enum type registry. Used to resolve a
    /// label to its declaration-order ordinal.
    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, Error> {
        let _ = name;
        Ok(None)
    }

    /// The schema of the user-defined type (an enum type, a composite type or a domain) filed under
    /// the type key `key` (`schema.name`, bare in the default schema), or `None` when no type has
    /// that key. The default, for a catalog that does not read the type registries, takes every key
    /// for a type's and reads its schema from the key, so a bare type name resolves to the first
    /// schema of the search path and a missing type is reported where it is looked up. The
    /// production adapter reads the registries, and tells a default-schema type whose name an
    /// earlier release let hold a dot from one of another schema.
    fn type_schema(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(Some(
            split_qualified(key)
                .0
                .unwrap_or(nusadb_core::PUBLIC_SCHEMA)
                .to_owned(),
        ))
    }

    /// [`type_schema`](Self::type_schema) of `key` with the type's definition as the registries
    /// hold it (its kind with an enum's labels, a composite's fields or a domain's base type and
    /// checks), or `None` when no type has the key. Two answers are equal only for the same kind of
    /// type with the same definition in the same schema, so a type dropped and made again with
    /// another definition answers differently. The default builds the definition from
    /// [`enum_labels`](Self::enum_labels), [`lookup_composite`](Self::lookup_composite) and
    /// [`domain_base_type`](Self::domain_base_type); the production adapter reads the registry row,
    /// which also holds a domain's checks.
    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, Error> {
        let Some(schema) = self.type_schema(key)? else {
            return Ok(None);
        };
        let definition = if let Some(labels) = self.enum_labels(key)? {
            format!("enum\u{0}{}", labels.join("\u{0}"))
        } else if let Some(fields) = self.lookup_composite(key)? {
            format!("composite\u{0}{fields:?}")
        } else if let Some(base) = self.domain_base_type(key)? {
            format!("domain\u{0}{base:?}")
        } else {
            String::new()
        };
        Ok(Some((schema, definition)))
    }

    /// The base type of a user-defined domain named `name`, or `None` if no such domain exists.
    /// Default `None`; the production adapter reads the domain registry. Used to type-check a
    /// column default or generation expression of a domain column as its values are checked.
    fn domain_base_type(&self, name: &str) -> Result<Option<ColumnType>, Error> {
        let _ = name;
        Ok(None)
    }

    /// The prepared transactions of the database, for the `nusadb_prepared_xacts` view (see
    /// [`crate::two_phase`]). The default, for a catalog with no engine behind it, is none; the
    /// production adapters ask the engine.
    fn prepared_transactions(&self) -> Result<Vec<nusadb_core::PreparedTransaction>, Error> {
        Ok(Vec::new())
    }

    /// The server's sessions this session may list, for the `nusadb_sessions` view (see
    /// [`crate::sessions`]). The default, for a catalog with no connection behind it, is none; the
    /// production adapters read the server's session registry.
    fn sessions(&self) -> Result<Vec<crate::sessions::SessionRow>, Error> {
        Ok(Vec::new())
    }

    /// The analysis met a call that acts on another session (`nusadb_cancel_session`), whose
    /// result is only known when it runs. The plan cache keeps no plan that makes one; anything
    /// else ignores it.
    fn note_session_signal(&self) {}

    /// The catalog to analyze a stored definition under: the text of a view, a policy or another
    /// object the catalog holds, as opposed to the text of the statement being analyzed.
    ///
    /// A stored definition names catalog objects, so an overlay that adds names of its own for the
    /// statement must not lend them to it: an overlay answers with its wrapped catalog's answer.
    /// Every other catalog answers with itself.
    fn catalog_for_stored_sql(&self) -> &dyn Catalog;

    // --- Access control -------------------------------------------------
    //
    // Nothing from here to the end of the trait has a default. These answers decide what a session
    // may do, so a catalog has to give each one, and an overlay that wraps another catalog has to
    // pass each one on: a default here would be a silent answer to a security question, and would
    // be taken for the real one by whoever forgets. A test double with no roles writes
    // `nusadb_test_utils::catalog_answers_as_superuser!`, which only a dev-dependency can reach.

    /// The role the body of the plain view `key` reads its relations as: the view's owner for a
    /// view that runs with its owner's privileges and row-level security (made without
    /// `security_invoker`, or switched with `ALTER VIEW ... SET (security_invoker = false)`), or
    /// `None` for one that runs with its reader's (`security_invoker = true`, or made by a release
    /// before views ran as their owner).
    fn view_definer(&self, key: &str) -> Result<Option<String>, Error>;

    /// Whether the session running this statement is a superuser, which bypasses privilege checks
    /// and row-level security.
    fn is_superuser(&self) -> bool;

    /// The session user: the role the statement runs as.
    fn current_user(&self) -> String;

    /// The roles a row-level security policy's `TO` list is matched against: the session user and
    /// every role whose privileges it holds through membership, following only members that
    /// inherit. A policy written for a group then applies to the group's members. Consulted only
    /// when building a non-superuser's policy predicate.
    fn policy_roles(&self) -> Result<Vec<String>, Error>;

    /// Whether row-level security is enabled on base table `schema.name`. Consulted only for a
    /// non-superuser (the caller short-circuits on [`Catalog::is_superuser`] first), so a superuser
    /// session never pays for this lookup.
    ///
    /// The namespace is part of the question. Asking by bare name alone once meant a marker on
    /// `public.t` answered for every `t` in the engine.
    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, Error>;

    /// The row-level-security policies defined on base table `schema.name`. Consulted only for a
    /// non-superuser whose query targets a single RLS-enabled base table.
    fn lookup_policies(&self, schema: &str, name: &str) -> Result<Vec<PolicyDef>, Error>;

    /// Whether the session may exercise `privilege` on an object.
    fn has_privilege(
        &self,
        kind: crate::ast::ObjectKind,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error>;

    /// Whether the session may access `column` of table `object` with `privilege`: a table-wide
    /// grant, ownership, superuser, or a column-scoped grant on exactly this column.
    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error>;

    /// Whether the session may access *at least one* column of table `object` with `privilege`: the
    /// gate that brings a table into scope when the session lacks the table-wide privilege but
    /// holds some column-scoped one.
    fn has_any_column_privilege(
        &self,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error>;

    /// Whether the session may pass `privilege` on to another role: ownership, superuser, or a
    /// grant carrying the grant option.
    fn may_grant_object(
        &self,
        kind: crate::ast::ObjectKind,
        object: &str,
        privilege: crate::ast::Privilege,
    ) -> Result<bool, Error>;

    /// Whether the session may create roles.
    fn may_create_role(&self) -> Result<bool, Error>;

    /// Whether the session may create a database or a schema: holds `CREATEDB`, or is a superuser.
    fn may_create_database(&self) -> Result<bool, Error>;

    /// Whether the session may grant membership in, alter, or drop `role`.
    fn may_administer_role(&self, role: &str) -> Result<bool, Error>;

    /// Whether the session may `SET ROLE` to `role`, that is, is a member of it.
    fn may_assume_role(&self, role: &str) -> Result<bool, Error>;

    /// Whether a role of this name exists.
    fn role_exists(&self, name: &str) -> Result<bool, Error>;

    /// Whether the session owns an object: the check `DROP` / `ALTER` needs, which no `GRANT` can
    /// satisfy.
    fn owns_object(&self, kind: crate::ast::ObjectKind, object: &str) -> Result<bool, Error>;

    /// The role that owns the object `name` of `schema` of `kind` (for a schema, `name` is the
    /// schema and `schema` is passed over); an object with no recorded owner is the bootstrap
    /// superuser's. A routine body is checked by it before it reads an object its record does not
    /// hold.
    fn object_owner(
        &self,
        kind: crate::ast::ObjectKind,
        schema: &str,
        name: &str,
    ) -> Result<String, Error>;

    /// Whether `role` is a superuser.
    fn role_is_superuser(&self, role: &str) -> Result<bool, Error>;
}

/// A [`Catalog`] that resolves nothing and allows nothing, for an expression that reads only the
/// row it is given.
///
/// A stored `CHECK` predicate, column default, or index key and predicate is re-analyzed under it:
/// each was validated to be subquery-free when it was created, so it never needs to resolve a name.
/// `CREATE INDEX` validates a key or predicate under it too, so a SQL `CREATE FUNCTION` UDF there
/// fails to resolve and is rejected loudly, rather than being accepted and then silently
/// unmaintainable; built-in scalar functions and Rust UDFs resolve from static registries without a
/// catalog, so they still validate. No expression of that kind asks an access question, so every
/// answer here is a refusal.
pub(crate) struct EmptyCatalog;

impl Catalog for EmptyCatalog {
    fn lookup_table(&self, _name: &str) -> Result<Option<TableSchema>, Error> {
        Ok(None)
    }
    fn catalog_for_stored_sql(&self) -> &dyn Catalog {
        self
    }
    fn view_definer(&self, _key: &str) -> Result<Option<String>, Error> {
        Ok(None)
    }
    fn is_superuser(&self) -> bool {
        false
    }
    fn current_user(&self) -> String {
        String::new()
    }
    fn policy_roles(&self) -> Result<Vec<String>, Error> {
        Ok(Vec::new())
    }
    fn rls_enabled(&self, _schema: &str, _name: &str) -> Result<bool, Error> {
        Ok(true)
    }
    fn lookup_policies(&self, _schema: &str, _name: &str) -> Result<Vec<PolicyDef>, Error> {
        Ok(Vec::new())
    }
    fn has_privilege(
        &self,
        _kind: ast::ObjectKind,
        _object: &str,
        _privilege: ast::Privilege,
    ) -> Result<bool, Error> {
        Ok(false)
    }
    fn has_column_privilege(
        &self,
        _object: &str,
        _column: &str,
        _privilege: ast::Privilege,
    ) -> Result<bool, Error> {
        Ok(false)
    }
    fn has_any_column_privilege(
        &self,
        _object: &str,
        _privilege: ast::Privilege,
    ) -> Result<bool, Error> {
        Ok(false)
    }
    fn may_grant_object(
        &self,
        _kind: ast::ObjectKind,
        _object: &str,
        _privilege: ast::Privilege,
    ) -> Result<bool, Error> {
        Ok(false)
    }
    fn may_create_role(&self) -> Result<bool, Error> {
        Ok(false)
    }
    fn may_create_database(&self) -> Result<bool, Error> {
        Ok(false)
    }
    fn may_administer_role(&self, _role: &str) -> Result<bool, Error> {
        Ok(false)
    }
    fn may_assume_role(&self, _role: &str) -> Result<bool, Error> {
        Ok(false)
    }
    fn role_exists(&self, _name: &str) -> Result<bool, Error> {
        Ok(false)
    }
    fn owns_object(&self, _kind: ast::ObjectKind, _object: &str) -> Result<bool, Error> {
        Ok(false)
    }
    fn object_owner(
        &self,
        _kind: ast::ObjectKind,
        _schema: &str,
        _name: &str,
    ) -> Result<String, Error> {
        Ok(String::new())
    }
    fn role_is_superuser(&self, _role: &str) -> Result<bool, Error> {
        Ok(false)
    }
}

/// A comparison operator that can prune partitions: `key <op> constant`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneOp {
    /// `=`
    Eq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
}

/// A single `partition-key <op> constant` constraint extracted from a query's `WHERE`.
///
/// Used to prune partitions whose bound provably cannot satisfy it. The constant is the raw literal;
/// the catalog adapter coerces it to the key column's type when testing bounds.
#[derive(Debug, Clone)]
pub struct PruneConstraint {
    /// Which key column this constrains (0 = leading). Only the leading column drives range/hash
    /// pruning; a non-leading column can prune a range partition whose leading value is pinned.
    pub key_index: usize,
    /// The comparison operator, oriented `key op value`.
    pub op: PruneOp,
    /// The constant operand.
    pub value: crate::ast::Value,
}

/// Re-parse and type-check a stored CHECK predicate against `table`'s columns, for the executor to
/// evaluate per row. The predicate text comes from the constraint catalog; it was validated
/// to be a subquery-free boolean expression when the constraint was created, so `catalog` is only
/// consulted defensively (a single-table CHECK references no other tables).
pub(crate) fn analyze_check_predicate(
    predicate_sql: &str,
    table: &TableSchema,
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    let expr = crate::parser::parse_expression(predicate_sql)?;
    analyze_expr(
        &expr,
        &single_table_scope(table),
        catalog,
        Some(ColumnType::Bool),
    )
}

/// Re-parse and type-check a stored functional/expression index key against `table`'s columns, for
/// the executor to evaluate per row to build the index key. The text comes from the index catalog;
/// it was validated subquery- and aggregate-free at `CREATE INDEX` time, so `catalog` is consulted
/// only defensively (a single-table index key references no other table).
pub(crate) fn analyze_index_key_expr(
    expr_sql: &str,
    table: &TableSchema,
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    let expr = crate::parser::parse_expression(expr_sql)?;
    analyze_expr(&expr, &single_table_scope(table), catalog, None)
}

/// The types whose value is written as a string and has no literal syntax of its own: `BYTEA`,
/// the bit strings, `INET`, `CIDR`, ranges, arrays, `VECTOR`, the geometric types, `TSVECTOR`,
/// `TSQUERY` and `XML`.
pub(crate) const fn written_as_string(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::Bytes
            | ColumnType::Bit(_)
            | ColumnType::VarBit(_)
            | ColumnType::Inet
            | ColumnType::Cidr
            | ColumnType::Range(_)
            | ColumnType::Array(_)
            | ColumnType::Vector(_)
            | ColumnType::Geometry(_)
            | ColumnType::Tsvector
            | ColumnType::Tsquery
            | ColumnType::Xml
    )
}

/// Re-parse and type-check a stored column `DEFAULT` expression to the target type. The text
/// comes from the column-default catalog; it was validated subquery-free and assignable at `CREATE`
/// time, so it is analyzed against an empty scope (a default references no column) and `catalog` is
/// consulted only defensively.
///
/// A quoted literal that reads as the target type is taken as that type, as an `INSERT` writing it
/// takes it (`'0'` for an `INTEGER`, `'t'` for a `BOOLEAN`); one that does not stays text and is
/// refused when a row takes it.
pub(crate) fn analyze_default_expr(
    default_sql: &str,
    target: ColumnType,
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    let expr = crate::parser::parse_expression(default_sql)?;
    let typed = analyze_expr(&expr, &[], catalog, Some(target))?;
    Ok(expr::coerce_default_literal(typed, target))
}

/// The error a quoted integer `text` gives as a value of a `SMALLINT` or `INTEGER` column of type
/// `column` when it is outside the column's range (`22003`); `None` when it is in range, is no
/// integer, or the column is of another type.
pub(crate) fn quoted_integer_range_error(text: &str, column: ColumnType) -> Option<Error> {
    if !matches!(column, ColumnType::SmallInt | ColumnType::Int) {
        return None;
    }
    let out_of_range =
        match crate::executor::eval::cast_value(ast::Value::Text(text.to_owned()), ColumnType::Int)
        {
            Ok(ast::Value::Int(value)) => match column {
                ColumnType::SmallInt => i16::try_from(value).is_err(),
                _ => i32::try_from(value).is_err(),
            },
            Err(Error::IntegerOutOfRange) => true,
            _ => false,
        };
    match (out_of_range, column) {
        (false, _) => None,
        (true, ColumnType::SmallInt) => Some(Error::Coded {
            message: "smallint out of range".to_owned(),
            sqlstate: "22003",
        }),
        (true, _) => Some(Error::IntegerOutOfRange),
    }
}

/// Whether a value of `expr` may differ from one evaluation to the next: it calls a volatile
/// built-in (`random()`, `clock_timestamp()`, ...) or a user-defined function, which carries no
/// volatility of its own and so counts as volatile.
pub(crate) fn expr_is_volatile(expr: &TypedExpr) -> bool {
    use crate::planner::TypedExprKind as K;
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match &node.kind {
            K::ScalarFunction { func, args }
                if scalar_func_volatility(*func, args.len()) == Volatility::Volatile =>
            {
                return true;
            },
            K::ScalarUdf { .. } | K::NusaCall { .. } => return true,
            _ => push_children(node, &mut stack),
        }
    }
    false
}

/// Run `work`, the evaluation of the body of the SQL function `name` for a call that evaluated its
/// arguments first, with the function counted as being expanded, as while its body is inlined: a
/// call of it inside the body, directly or through other functions, is refused with `54000`.
///
/// # Errors
/// `54000` when the function is already being expanded on this thread; otherwise what `work` gives.
pub(crate) fn running_sql_function_body<R>(
    name: &str,
    work: impl FnOnce() -> Result<R, Error>,
) -> Result<R, Error> {
    let _expanding = expanding_sql_function(name)?;
    work()
}

/// Whether evaluating `expr` twice may give two values or do something twice: it is volatile (see
/// [`expr_is_volatile`]) or runs a subquery, whose query may itself call a volatile function.
pub(crate) fn expr_must_run_once(expr: &TypedExpr) -> bool {
    expr_is_volatile(expr) || calls_routine_or_subquery(expr)
}

/// Re-parse and type-check a stored `GENERATED ALWAYS AS (<expr>) STORED` column expression against
/// `table`'s columns, to the target column type. Unlike a `DEFAULT`, a generated expression
/// references the row's other columns, so it is analyzed against the table scope (like a CHECK). It
/// was validated subquery-free, immutable, and assignable at `CREATE` time, so `catalog` is consulted
/// only defensively (a generated expression references only its own table's columns).
pub(crate) fn analyze_generated_expr(
    expr_sql: &str,
    table: &TableSchema,
    target: ColumnType,
    catalog: &dyn Catalog,
) -> Result<TypedExpr, Error> {
    let expr = crate::parser::parse_expression(expr_sql)?;
    analyze_expr(&expr, &single_table_scope(table), catalog, Some(target))
}

/// A row-level-security policy as the [`Catalog`] reports it.
///
/// The `using`/`check` predicates are canonical SQL text, re-parsed and analyzed against the target
/// table when the policy is enforced — mirroring how non-materialized views store their body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDef {
    /// Policy name (unique per table).
    pub name: String,
    /// `true` for a permissive policy (grants access, `OR`-combined with sibling permissive
    /// policies); `false` for a restrictive policy (`AND`-combined to narrow access).
    pub permissive: bool,
    /// The command the policy applies to.
    pub command: crate::ast::PolicyCommand,
    /// Roles the policy applies to; empty means `PUBLIC` (every role).
    pub roles: Vec<String>,
    /// Whether `roles` can also be read another way: a role an earlier release created with a
    /// comma in its name can be read in the list (see [`crate::rbac::role_list_is_ambiguous`]).
    /// Such a list is read on the safe side: a restrictive policy applies to every name it can be
    /// read as, a permissive one to none.
    pub roles_ambiguous: bool,
    /// `USING` row-visibility predicate as canonical SQL, or `None`.
    pub using: Option<String>,
    /// `WITH CHECK` write predicate as canonical SQL, or `None`.
    pub check: Option<String>,
    /// Whether the policy was found reading an object that no longer existed as the database
    /// opened, and has kept its texts since: each of its predicates then reads as `false`, so it
    /// grants no row and lets no row through.
    pub dangling: bool,
}

/// A SQL scalar function as the [`Catalog`] reports it for inlining.
///
/// The body is the canonical SQL of a `SELECT` of a single scalar projection with no `FROM`. When a
/// call `name(args)` of a body that is `SELECT <expr>` alone is analyzed, the expression is
/// extracted, its `$1..$n` placeholders are replaced with the call's argument expressions, and the
/// result is analyzed in place of the call, so a SQL function composes exactly like a built-in. A
/// body with any other clause runs in full for each call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionDef {
    /// The schema the function lives in.
    pub schema: String,
    /// The number of declared parameters (the call must supply exactly this many arguments).
    pub param_count: usize,
    /// The declared type of each parameter, or `None` for a function made by an earlier release,
    /// which recorded none.
    pub param_types: Vec<Option<ColumnType>>,
    /// Declared parameter names, in order (lowercase-folded). A body may reference a parameter either
    /// positionally as `$1`..`$n` or by these names; both bind to the call arguments at
    /// inline time. Empty for functions persisted before names were tracked (positional-only).
    pub param_names: Vec<String>,
    /// The implementation language. A `SQL` function is inlined at the call site; a NusaScript
    /// function is run by the interpreter. Rows persisted before the language was tracked decode as
    /// `SQL`.
    pub language: crate::ast::FunctionLanguage,
    /// The declared return type. For a NusaScript call it is the call's result type (and the type its
    /// `RETURN` value is coerced to). For a SQL function the result type is the inlined body's instead;
    /// a row persisted before the return type was tracked decodes as `TEXT`.
    pub return_type: ColumnType,
    /// The function body — a `SELECT <expr>` for `SQL`, or a `BEGIN … END` block for NusaScript.
    pub body: String,
    /// The declared volatility and null handling; a function made by an earlier release, which
    /// recorded none, is `VOLATILE` and not strict.
    pub attributes: crate::ast::FunctionAttributes,
    /// What the body's names resolve through, wherever the function is called from: the record
    /// kept when it was made, or for a function an earlier release made, the default path with
    /// its owner as `$user`. Shared, as every call of the function reads it.
    pub names: std::sync::Arc<RoutineNames>,
}

/// A stored procedure as the [`Catalog`] reports it for a `CALL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcedureDef {
    /// The schema the procedure lives in.
    pub schema: String,
    /// Every parameter in order: its name, its mode, and its declared type (`None` for a
    /// procedure made by an earlier release, which recorded none).
    pub params: Vec<(String, crate::ast::ParamMode, Option<ColumnType>)>,
}

/// A secondary index as the [`Catalog`] reports it for planning.
///
/// Carries the index name and the table columns it keys, by name (the analyzer resolves the names
/// to ordinals) — only what the planner needs to match a predicate onto the index, not the full
/// engine `IndexDef`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInfo {
    /// Index name, used to resolve the `IndexId` at execution time.
    pub name: String,
    /// Key column names, in index order. Empty for an index keyed on expressions.
    pub columns: Vec<String>,
    /// The key expressions (SQL text), in index order, for an index keyed on expressions; empty
    /// for a column index.
    pub key_exprs: Vec<String>,
    /// Whether the index enforces key uniqueness — an equality bound covering the whole key
    /// then matches at most one row, which the reactor-inline point-get gate relies on.
    pub unique: bool,
    /// A partial index's predicate (SQL text, as cataloged); `None` for an index over every row.
    /// The analyzer resolves it, and the planner scans the index only for a query whose `WHERE`
    /// implies it.
    pub predicate: Option<String>,
}

/// Blank-pad each fixed-width `CHAR(n)` output column to width `n` for the client-facing result of a
/// top-level `SELECT`. A `char(n)` value is stored with its insignificant trailing spaces removed (so
/// comparison and `||` ignore them, the SQL `PAD SPACE` rule), but the standard defines the type as
/// fixed width, so a *direct* result column must render the full `n` characters. Doing it only at the
/// outermost user `SELECT` — a subquery, or a stored `SELECT` (an `INSERT ... SELECT` / `CREATE TABLE
/// AS` / view body) reaches `analyze_select` directly, not this entry — keeps the stored and compared
/// form stripped while the client sees the padded width. A text operation that consumes the column
/// (`||`, `substring`, `length`) still reads the unwrapped, stripped value.
///
/// Scope is the common, unambiguous case: a bare base-table column of a plain (non-aggregated,
/// non-grouped, non-windowed) single query, whose column ordinal indexes straight into the scanned
/// `[table ++ joins]` row. An aggregated / grouped / windowed / `VALUES` / set-op / CTE-based, or a
/// computed-expression projection is left unpadded — the width is not recoverable there without deeper
/// plumbing, matching how `octet_length` also pads only a bare `CHAR(n)` column reference.
fn pad_fixed_char_output(plan: &mut SelectPlan) {
    if plan.table.is_none()
        || plan.from_cte.is_some()
        || !plan.values.is_empty()
        || plan.set_op_source.is_some()
        || !plan.aggregates.is_empty()
        || !plan.group_keys.is_empty()
        || !plan.grouping_sets.is_empty()
        || !plan.windows.is_empty()
    {
        return;
    }
    // The scanned row is `[base table columns ++ each joined table's columns]`, so a `Column(i)`
    // projection reads the declared type at position `i` of this concatenation.
    let mut source_types: Vec<ColumnType> = Vec::new();
    if let Some(t) = &plan.table {
        source_types.extend(t.columns.iter().map(|c| c.ty));
    }
    for j in &plan.joins {
        source_types.extend(j.table.columns.iter().map(|c| c.ty));
    }
    for proj in &mut plan.projection {
        let TypedExprKind::Column(index) = proj.expr.kind else {
            continue;
        };
        let Some(ColumnType::Char(n)) = source_types.get(index).copied() else {
            continue;
        };
        let inner = proj.expr.clone();
        proj.expr = TypedExpr {
            kind: TypedExprKind::ScalarFunction {
                func: ast::ScalarFunc::Rpad,
                args: vec![
                    inner,
                    TypedExpr {
                        kind: TypedExprKind::Literal(ast::Value::Int(i64::from(n))),
                        ty: ColumnType::Int,
                    },
                ],
            },
            // The value is now `n` characters; the declared output type is unchanged (a bare `CHAR(n)`
            // column already reports its physical `TEXT` to the client).
            ty: proj.expr.ty,
        };
    }
}

/// Analyze a parsed [`ast::Statement`] into a typed [`LogicalPlan`].
pub fn analyze(stmt: ast::Statement, catalog: &dyn Catalog) -> Result<LogicalPlan, Error> {
    crate::stack::with_statement_stack(|| analyze_on_stack(stmt, catalog))
}

/// Analyze and plan `stmt`, whose `$n` parameters have no values, to describe it.
///
/// Returns the type of each parameter (declared as `declared`, else given by where it is used,
/// `None` where nothing types it) and the plan, whose output shape is the statement's.
///
/// # Errors
/// Any analysis error, as for [`analyze`].
pub fn describe_statement(
    stmt: ast::Statement,
    catalog: &dyn Catalog,
    declared: Vec<Option<ColumnType>>,
) -> Result<(Vec<Option<ColumnType>>, crate::planner::PhysicalPlan), Error> {
    let count = crate::params::parameter_count(&stmt);
    let (analyzed, mut types) = describe_mode::describing(declared, || analyze(stmt, catalog));
    types.resize(count, None);
    Ok((types, crate::planner::plan(analyzed?)))
}

/// Read the literals a statement `PREPARE` stores for later runs assigns, as analyzing it reads
/// them.
///
/// An `INSERT`, `UPDATE` or `MERGE` that assigns a quoted literal that does not read as its
/// column's type is refused now, as every run of it would be, whatever its `$n` placeholders are
/// bound to. The placeholders stand for `NULL` here; an error of any other class is left to the
/// run, where their values are known.
///
/// # Errors
/// The data exception (SQLSTATE class `22`, such as `22P02` or `22003`) that analyzing the
/// statement raises.
fn check_prepared_literals(statement: &ast::Statement, catalog: &dyn Catalog) -> Result<(), Error> {
    if !matches!(
        statement,
        ast::Statement::Insert(_) | ast::Statement::Update(_) | ast::Statement::Merge(_)
    ) {
        return Ok(());
    }
    let nulls = vec![ast::Value::Null; crate::params::parameter_count(statement)];
    let Ok(bound) = crate::params::substitute_values(statement.clone(), &nulls) else {
        return Ok(());
    };
    match analyze(bound, catalog) {
        Err(error) if error.code().starts_with("22") => Err(error),
        _ => Ok(()),
    }
}

/// [`analyze`], on the statement's stack.
fn analyze_on_stack(stmt: ast::Statement, catalog: &dyn Catalog) -> Result<LogicalPlan, Error> {
    // Pin the session time zone before any expression is analyzed: constant evaluation during
    // analysis/planning (and the executor after it, which re-pins the same value) must interpret
    // and render zone-dependent temporal values in the SAME zone, or a folded constant would
    // disagree with its per-row evaluation.
    crate::executor::pin_statement_timezone(catalog.session_timezone().as_deref());
    // What the statement does with another session's temporary objects decides what a superuser is
    // refused there, while it is analyzed and while it runs.
    let access = crate::executor::temp_schemas::statement_access(&stmt);
    crate::executor::temp_schemas::with_access(access, || analyze_statement(stmt, catalog))
}

/// [`analyze`], once the statement's access is set.
#[allow(
    clippy::too_many_lines,
    reason = "flat one-arm-per-statement dispatch; length tracks the statement set, not complexity"
)]
fn analyze_statement(stmt: ast::Statement, catalog: &dyn Catalog) -> Result<LogicalPlan, Error> {
    crate::stack::check()?;
    let mut stmt = stmt;
    // The prepared-transaction view is the engine's live state, read into the query here.
    crate::two_phase::rewrite_view(&mut stmt, catalog)?;
    // So is the session view, read from the server's session registry.
    crate::sessions::rewrite_view(&mut stmt, catalog)?;
    match stmt {
        ast::Statement::CreateTable(ct) => {
            analyze_create_table(ct, catalog).map(LogicalPlan::CreateTable)
        },
        ast::Statement::CreateTableAs(ct) => analyze_create_table_as(ct, catalog),
        ast::Statement::DropTable(dt) => {
            analyze_drop_table(dt, catalog).map(LogicalPlan::DropTable)
        },
        // The multi-object DDL desugar (`DROP TABLE a, b`): analyze each child in order. Every
        // child resolves against the same pre-statement catalog snapshot, as the standard treats
        // the list, so two names that resolve to one object name it once and it is dropped once.
        ast::Statement::Batch(stmts) => {
            let mut plans: Vec<LogicalPlan> = Vec::with_capacity(stmts.len());
            for stmt in stmts {
                let plan = analyze(stmt, catalog)?;
                if !plans
                    .iter()
                    .any(|earlier| drops_the_same_object(earlier, &plan))
                {
                    plans.push(plan);
                }
            }
            Ok(LogicalPlan::Batch(plans))
        },
        // CREATE INDEX is recognized by the parser today but cannot be
        // executed end-to-end yet — the analyzer needs the catalog hooks
        // tracked as task + to validate the target table and
        // columns, and the engine needs to actually build the index.
        // Until those land, surface a clear `Unsupported` so the parser
        // surface stays honest about what the engine will run.
        // CREATE INDEX: the engine path exists; resolve the target table + columns
        // against the catalog into an IndexDef. The executor calls the engine.
        ast::Statement::CreateIndex(ci) => {
            analyze_create_index(ci, catalog).map(LogicalPlan::CreateIndex)
        },
        // DROP INDEX is recognized by the parser but cannot run end-to-end
        // until the index catalog/engine path exists. Resolution lands in
        // (analyze) on top of the catalog hook; reject clearly
        // until then so the surface stays honest.
        ast::Statement::DropIndex(di) => Ok(LogicalPlan::DropIndex(DropIndexPlan {
            schema: di.schema,
            name: di.name,
            if_exists: di.if_exists,
        })),
        ast::Statement::AlterTable(at) => {
            analyze_alter_table(at, catalog).map(LogicalPlan::AlterTable)
        },
        // CREATE MATERIALIZED VIEW: analyze the body and derive its output schema; the executor
        // computes and stores the rows into a backing table. Plain (non-materialized) views still
        // re-evaluate on read and are not yet implemented.
        ast::Statement::CreateView(mut cv) => {
            // The name is reserved in every schema, as a table's is: checked before the key below
            // qualifies it with a schema other than the default one.
            enforce_system_catalog(&cv.name, catalog)?;
            // A view is keyed by name, like a sequence: a non-public schema qualifies the key
            // (`dev.v`), a public one keeps the bare name, and an unqualified name resolves in the
            // session's current schema. A materialized view is filed the same way, its backing
            // table being the table of its name in that schema.
            let schema = cv
                .schema
                .clone()
                .unwrap_or_else(|| catalog.current_schema());
            dcl::require_schema_create(catalog, &schema)?;
            cv.name = qualified_display(&schema, &cv.name);
            cv.schema = Some(schema);
            analyze_create_materialized_view(cv, catalog)
        },
        // DROP [MATERIALIZED] VIEW drops the backing table (sqlparser does not distinguish the two).
        ast::Statement::DropView(dv) => {
            // An explicit qualifier names that schema. A bare name resolves like a reference: the
            // current schema if a view/matview exists there, else the bare (`public`) name — so a
            // public-keyed materialized view stays droppable under a non-public search path.
            let found = if dv.materialized && dv.schema.is_none() {
                // A materialized view is found through its backing table, as a `SELECT` finds it.
                lookup_table_ref(None, &dv.name, catalog)?
            } else {
                None
            };
            let (schema, name) = if let Some(table) = found {
                let key = qualified_display(&table.schema, &table.name);
                (table.schema, key)
            } else if let Some(schema) = &dv.schema {
                (schema.clone(), qualified_display(schema, &dv.name))
            } else {
                let schema = catalog.current_schema();
                let current = qualified_display(&schema, &dv.name);
                if current != dv.name
                    && ((select::view_filed_here(catalog, &current, &schema)?
                        && catalog.lookup_view(&current)?.is_some())
                        || catalog.lookup_table(&current)?.is_some())
                {
                    (schema, current)
                } else {
                    (nusadb_core::PUBLIC_SCHEMA.to_owned(), dv.name.clone())
                }
            };
            // The backing store is an ordinary table, so a system-catalog name must not be
            // droppable through the view path either.
            enforce_system_catalog(&name, catalog)?;
            Ok(LogicalPlan::DropView(DropViewPlan {
                name,
                schema: Some(schema),
                if_exists: dv.if_exists,
                materialized: Some(dv.materialized),
                cascade: dv.cascade,
            }))
        },
        // CREATE TYPE ... AS ENUM: validate the labels (at least one, distinct) and persist.
        ast::Statement::CreateEnum(mut ce) => {
            // A type is filed under its key, `schema.name` outside the default schema; an
            // unqualified name is created in the current schema, as a table is.
            ce.name = type_create_key(catalog, &ce.name)?.1;
            if ce.labels.is_empty() {
                return Err(Error::InvalidStatement(
                    "CREATE TYPE ... AS ENUM requires at least one label".to_owned(),
                ));
            }
            let mut seen = std::collections::HashSet::new();
            for label in &ce.labels {
                if !seen.insert(label.as_str()) {
                    return Err(Error::InvalidStatement(format!(
                        "duplicate ENUM label {label:?}"
                    )));
                }
            }
            Ok(LogicalPlan::CreateEnum(ce))
        },
        ast::Statement::DropType(mut dt) => {
            if let Some(key) = resolve_type_ref(catalog, &dt.name)? {
                dt.name = key;
            } else {
                dt.name = type_ref_display(&dt.name).to_owned();
                dt.missing = true;
            }
            Ok(LogicalPlan::DropType(dt))
        },
        // CREATE TYPE ... AS (...): validate the fields (at least one, distinct names). The field
        // types were validated to parse in the parser; uniqueness against other type objects and the
        // registry write happen in the executor (which alone reads the type catalogs), mirroring the
        // deferred ENUM resolution.
        ast::Statement::CreateComposite(mut cc) => {
            cc.name = type_create_key(catalog, &cc.name)?.1;
            // A field of a type that is no built-in names a user-defined type, found as a column's
            // type is found.
            for (_, type_sql) in &mut cc.fields {
                if crate::parser::parse_column_type(type_sql).is_err() {
                    *type_sql = require_type_ref(catalog, type_sql)?;
                }
            }
            if cc.fields.is_empty() {
                return Err(Error::InvalidStatement(
                    "CREATE TYPE ... AS (...) requires at least one field".to_owned(),
                ));
            }
            let mut seen = std::collections::HashSet::new();
            for (field, _) in &cc.fields {
                if !seen.insert(field.as_str()) {
                    return Err(Error::InvalidStatement(format!(
                        "duplicate composite field {field:?}"
                    )));
                }
            }
            Ok(LogicalPlan::CreateComposite(cc))
        },
        // CREATE DOMAIN: the base type + CHECK predicates were validated to parse in the parser; a
        // predicate's meaning is checked against the base type when a column of the domain is created
        // (the injected CHECK is analyzed then), mirroring the deferred ENUM resolution. The
        // volatility rule of a table CHECK is enforced here, at definition time.
        ast::Statement::CreateDomain(mut cd) => {
            cd.name = type_create_key(catalog, &cd.name)?.1;
            ddl::refuse_volatile_domain_checks(&cd, catalog)?;
            Ok(LogicalPlan::CreateDomain(cd))
        },
        ast::Statement::DropDomain(mut dd) => {
            if let Some(key) = resolve_type_ref(catalog, &dd.name)? {
                dd.name = key;
            } else {
                dd.name = type_ref_display(&dd.name).to_owned();
                dd.missing = true;
            }
            Ok(LogicalPlan::DropDomain(dd))
        },
        ast::Statement::AlterOwner(ao) => {
            dcl::analyze_alter_owner(ao, catalog).map(LogicalPlan::AlterOwner)
        },
        // CREATE/DROP TRIGGER: validate the target table; the action + WHEN bodies
        // are kept as text and re-analyzed (with NEW/OLD bound) when the trigger fires.
        ast::Statement::CreateTrigger(ct) => analyze_create_trigger(ct, catalog),
        ast::Statement::DropTrigger(dt) => {
            let schema =
                trigger_target_schema(dt.schema.as_deref(), &dt.table, dt.if_exists, catalog)?;
            Ok(LogicalPlan::DropTrigger(DropTriggerPlan {
                schema,
                name: dt.name,
                table: dt.table,
                if_exists: dt.if_exists,
            }))
        },
        // ALTER TRIGGER ... RENAME TO: existence of the trigger (and absence of the new name) is
        // checked by the executor against the trigger catalog, like DROP TRIGGER.
        ast::Statement::AlterTrigger(at) => {
            let schema = trigger_target_schema(at.schema.as_deref(), &at.table, false, catalog)?;
            Ok(LogicalPlan::AlterTrigger(AlterTriggerPlan {
                schema,
                name: at.name,
                table: at.table,
                new_name: at.new_name,
            }))
        },
        // CREATE/DROP PROCEDURE + CALL: the body is kept as text and re-parsed +
        // run (with `$n` bound to the call arguments) by the executor's procedure module.
        ast::Statement::CreateProcedure(cp) => {
            enforce_system_catalog(&cp.name, catalog)?;
            refuse_reserved_routine_name(&cp.name)?;
            let schema = routine_create_schema(cp.schema.as_deref(), catalog)?;
            let param_names: Vec<String> = cp
                .params
                .iter()
                .filter(|p| p.mode.is_input())
                .map(|p| p.name.clone())
                .collect();
            let out_params = cp
                .params
                .iter()
                .filter(|p| p.mode.is_output())
                .map(|p| p.name.clone())
                .collect();
            let every_param: Vec<String> = cp.params.iter().map(|p| p.name.clone()).collect();
            let params = cp
                .params
                .into_iter()
                .map(|p| crate::planner::RoutineParam {
                    name: p.name,
                    ty: p.ty,
                    mode: p.mode,
                })
                .collect();
            Ok(LogicalPlan::CreateProcedure(CreateProcedurePlan {
                schema,
                name: cp.name,
                or_replace: cp.or_replace,
                param_count: param_names.len(),
                param_names,
                out_params,
                params,
                names: {
                    let path = routine_creation_path(catalog);
                    let (bindings, reads) =
                        body_names::script_body_bindings(&cp.body, &every_param, &path, catalog);
                    RoutineNames {
                        bindings,
                        path,
                        qualified: reads.schemas.clone(),
                        reads,
                        ..Default::default()
                    }
                },
                body: cp.body,
            }))
        },
        ast::Statement::DropProcedure(dp) => Ok(LogicalPlan::DropProcedure(DropProcedurePlan {
            routines: drop_targets(ast::ObjectKind::Procedure, dp.routines, catalog)?,
            if_exists: dp.if_exists,
        })),
        ast::Statement::Call(call) => {
            let found = catalog.lookup_procedure(call.schema.as_deref(), &call.name)?;
            // Arguments bind `$1..$n` before the body is analyzed, so they must be constants. A
            // statement described without values passes a `NULL` for each of its parameters,
            // which takes the type of the procedure parameter it is passed to.
            let args = call
                .args
                .iter()
                .enumerate()
                .map(|(i, arg)| match arg {
                    ast::Expr::Parameter(n) => {
                        let declared = found
                            .as_ref()
                            .and_then(|f| f.params.get(i))
                            .and_then(|(_, _, ty)| *ty);
                        match describe_mode::parameter_type(*n, declared) {
                            Some(_) => Ok(ast::Value::Null),
                            None => const_value(arg),
                        }
                    },
                    _ => const_value(arg),
                })
                .collect::<Result<Vec<_>, Error>>()?;
            if let Some(found) = &found {
                dcl::require_routine_execute(
                    catalog,
                    ast::ObjectKind::Procedure,
                    &found.schema,
                    &call.name,
                )?;
            }
            // The row a `CALL` returns: one column per output parameter, typed as declared.
            let outputs = found
                .as_ref()
                .map(|f| {
                    f.params
                        .iter()
                        .filter(|(_, mode, _)| mode.is_output())
                        .map(|(name, _, ty)| (name.clone(), ty.unwrap_or(ColumnType::Text)))
                        .collect()
                })
                .unwrap_or_default();
            Ok(LogicalPlan::Call(CallPlan {
                schema: found.map(|f| f.schema).or(call.schema),
                name: call.name,
                args,
                outputs,
            }))
        },
        // DO: an anonymous block. The body is kept as text and re-parsed + run by the executor's
        // procedure module, like a procedure body but with no parameters.
        ast::Statement::Do(body) => Ok(LogicalPlan::Do(body)),
        // CREATE/DROP FUNCTION: a SQL scalar function, inlined at call sites by the analyzer.
        ast::Statement::CreateFunction(cf) => {
            enforce_system_catalog(&cf.name, catalog)?;
            refuse_reserved_routine_name(&cf.name)?;
            let schema = routine_create_schema(cf.schema.as_deref(), catalog)?;
            // The body's names resolve, wherever it is called from, as they do now: through the
            // search path in force, and for a SQL function's body, to what they resolve to now.
            let path = routine_creation_path(catalog);
            let (bindings, reads) = if cf.language == ast::FunctionLanguage::Sql
                && !cf.returns_trigger
            {
                let types: Vec<Option<ColumnType>> = cf.params.iter().map(|p| Some(p.ty)).collect();
                let param_names: Vec<String> = cf.params.iter().map(|p| p.name.clone()).collect();
                let (bindings, shadowed) = expr::shadowed_parameters(|| {
                    sql_function_body_bindings(
                        &cf.name,
                        &cf.body,
                        &param_names,
                        &types,
                        &path,
                        catalog,
                    )
                });
                note_shadowed_parameters(&cf.name, &param_names, &shadowed);
                bindings
            } else {
                let param_names: Vec<String> = cf.params.iter().map(|p| p.name.clone()).collect();
                body_names::script_body_bindings(&cf.body, &param_names, &path, catalog)
            };
            Ok(LogicalPlan::CreateFunction(CreateFunctionPlan {
                schema,
                name: cf.name,
                or_replace: cf.or_replace,
                param_count: cf.params.len(),
                param_names: cf.params.iter().map(|p| p.name.clone()).collect(),
                param_types: cf.params.iter().map(|p| p.ty).collect(),
                language: cf.language,
                return_type: cf.return_type,
                returns_trigger: cf.returns_trigger,
                body: cf.body,
                attributes: cf.attributes,
                names: RoutineNames {
                    bindings,
                    path,
                    qualified: reads.schemas.clone(),
                    reads,
                    ..Default::default()
                },
            }))
        },
        ast::Statement::DropFunction(df) => Ok(LogicalPlan::DropFunction(DropFunctionPlan {
            routines: drop_targets(ast::ObjectKind::Function, df.routines, catalog)?,
            if_exists: df.if_exists,
        })),
        // REFRESH MATERIALIZED VIEW: recompute the named view at execution.
        ast::Statement::RefreshMaterializedView { schema, name } => {
            // Belt-and-suspenders: a `nusadb_*` name can never be a matview (creation is guarded),
            // so refuse here too rather than rely on the executor's not-a-matview rejection.
            enforce_system_catalog(&name, catalog)?;
            refreshed_view_key(schema.as_deref(), &name, catalog)
                .map(LogicalPlan::RefreshMaterializedView)
        },
        // CREATE/DROP POLICY: validate the policy against its table, then persist it.
        ast::Statement::Grant(g) => dcl::analyze_grant(g, catalog).map(LogicalPlan::Grant),
        ast::Statement::Revoke(r) => dcl::analyze_revoke(r, catalog).map(LogicalPlan::Revoke),
        ast::Statement::GrantRole(g) => {
            dcl::analyze_grant_role(g, catalog).map(LogicalPlan::GrantRole)
        },
        ast::Statement::RevokeRole(r) => {
            dcl::analyze_revoke_role(r, catalog).map(LogicalPlan::RevokeRole)
        },
        ast::Statement::CreateRole(c) => {
            dcl::analyze_create_role(c, catalog).map(LogicalPlan::CreateRole)
        },
        ast::Statement::DropRole(d) => {
            dcl::analyze_drop_role(d, catalog).map(LogicalPlan::DropRole)
        },
        ast::Statement::AlterRole(a) => {
            dcl::analyze_alter_role(a, catalog).map(LogicalPlan::AlterRole)
        },
        ast::Statement::RenameRole(r) => dcl::analyze_rename_role(r).map(LogicalPlan::RenameRole),
        ast::Statement::SetRole(s) => dcl::analyze_set_role(s, catalog).map(LogicalPlan::SetRole),
        ast::Statement::CreatePolicy(cp) => analyze_create_policy(cp, catalog),
        ast::Statement::DropPolicy(dp) => {
            if let Some(table) = lookup_table_ref(dp.schema.as_deref(), &dp.table, catalog)? {
                require_policy_admin(catalog, &table, "drop a row-level-security policy on")?;
            }
            // Resolved rather than assumed. `CREATE POLICY` files the row under the namespace its
            // own lookup returns, and naming a constant here was correct only for as long as that
            // lookup could reach nothing but `public` — a coupling held by a comment, which is
            // exactly how the trigger side broke: the row moved and the drop kept looking in the
            // old place, deleting a same-named policy belonging to someone else.
            let schema =
                policy_target_schema(dp.schema.as_deref(), &dp.table, dp.if_exists, catalog)?;
            Ok(LogicalPlan::DropPolicy(DropPolicyPlan {
                schema,
                name: dp.name,
                table: dp.table,
                if_exists: dp.if_exists,
            }))
        },
        // ALTER POLICY: merge the changed clauses onto the existing policy, then re-persist.
        ast::Statement::AlterPolicy(ap) => analyze_alter_policy(ap, catalog),
        ast::Statement::RenamePolicy(rp) => {
            let table =
                lookup_table_ref(rp.schema.as_deref(), &rp.table, catalog)?.ok_or_else(|| {
                    Error::TableNotFound {
                        name: qualified_display_opt(rp.schema.as_deref(), &rp.table),
                    }
                })?;
            require_policy_admin(catalog, &table, "rename a row-level-security policy on")?;
            // Whether the policy exists and the new name is free is checked by the executor
            // against the policy catalog, as for `DROP POLICY`.
            Ok(LogicalPlan::RenamePolicy(RenamePolicyPlan {
                schema: table.schema,
                name: rp.name,
                table: table.name,
                new_name: rp.new_name,
            }))
        },
        // CREATE/DROP SCHEMA: the catalog/engine path exists, so resolve the
        // statement shape; the executor calls the engine (and resolves the name → id for DROP).
        ast::Statement::CreateSchema(cs) => {
            // A schema is a namespace, not a private object like a table — minting one is gated by
            // the CREATEDB attribute (or superuser), so a plain login role cannot carve out schemas
            // at will. The creator owns what it makes and may drop it (see DROP SCHEMA above).
            dcl::require_createdb(catalog, "create a schema")?;
            // Names under the reserved prefix belong to the system: sessions' temporary schemas
            // live there, and a schema a user made under one of their names would catch another
            // session's unqualified names and be dropped when that session ends.
            if cs.name.starts_with(crate::RESERVED_SCHEMA_PREFIX) {
                return Err(Error::Coded {
                    message: format!(
                        "unacceptable schema name \"{}\": the prefix \"{}\" is reserved for \
                         system schemas",
                        cs.name,
                        crate::RESERVED_SCHEMA_PREFIX
                    ),
                    sqlstate: "42939",
                });
            }
            // A schema name holding a dot would make the `schema.name` keys of the owner and grant
            // catalogs read two ways.
            crate::executor::ambiguous_keys::refuse_dotted_name("schema", None, &cs.name)?;
            Ok(LogicalPlan::CreateSchema(CreateSchemaPlan {
                name: cs.name,
                if_not_exists: cs.if_not_exists,
            }))
        },
        ast::Statement::DropSchema(ds) => {
            // Owner-or-superuser only, like DROP TABLE — otherwise any role empties another's
            // schema by going one level up. A missing schema under IF EXISTS still no-ops in the
            // executor; checking here keeps the destructive right off the ungated path.
            dcl::require_schema_ownership(catalog, &ds.name, "drop")?;
            Ok(LogicalPlan::DropSchema(DropSchemaPlan {
                name: ds.name,
                if_exists: ds.if_exists,
                cascade: ds.cascade,
            }))
        },
        // CREATE/ALTER DATABASE: NusaDB is single-database per data dir, so these are accepted as a
        // compatibility no-op (no catalog work) — the executor just reports success.
        ast::Statement::CreateDatabase(cd) => {
            // Gated by the CREATEDB attribute (or superuser), so an unprivileged login role cannot
            // create databases — even though the statement is a single-database compatibility no-op,
            // its acceptance must still respect the privilege it claims to honour.
            dcl::require_createdb(catalog, "create a database")?;
            Ok(LogicalPlan::CreateDatabase(CreateDatabasePlan {
                name: cd.name,
                if_not_exists: cd.if_not_exists,
            }))
        },
        ast::Statement::AlterDatabase(ad) => {
            // A server answers ALTER DATABASE itself, against the database's owner. A session with
            // no server behind it knows no owner, so it allows only what a database without a
            // recorded owner allows: a superuser.
            dcl::require_superuser(catalog, "alter a database")?;
            Ok(LogicalPlan::AlterDatabase(AlterDatabasePlan {
                name: ad.name,
            }))
        },
        // DROP DATABASE empties the single database's tables (backing them up first unless FIX); the
        // executor does the work against the engine.
        ast::Statement::DropDatabase(dd) => {
            // Emptying the whole database is superuser-only — the most destructive statement, and
            // ungated it let any authenticated role wipe the cluster.
            dcl::require_superuser(catalog, "drop a database")?;
            Ok(LogicalPlan::DropDatabase(DropDatabasePlan {
                name: dd.name,
                if_exists: dd.if_exists,
                force: dd.force,
            }))
        },
        // CREATE/DROP SEQUENCE: the engine path exists; fold the options into a
        // SequenceDef. The executor calls the engine (resolving name → id for DROP).
        // CREATE EXTENSION is a no-op: nothing to resolve or check, so it lowers straight through.
        ast::Statement::CreateExtension { name } => Ok(LogicalPlan::CreateExtension { name }),
        ast::Statement::CreateSequence(mut cs) => {
            // The engine's sequence namespace is keyed by name, so a non-public schema qualifies the
            // key (`dev.s`) — the same scheme a SERIAL column's auto-sequence in a non-public schema
            // already uses. A `public` sequence keeps its bare name (unchanged). An unqualified name
            // resolves through the session's current schema.
            // Names under the reserved prefix are the system's, as for a table: a sequence of the
            // default schema is filed under its bare name, which a catalog or a temporary schema's
            // key could share. One that exists stays usable; only creating one is refused, once
            // the name is found free, so `IF NOT EXISTS` still skips one that exists.
            let reserved_name = match enforce_system_catalog(&cs.name, catalog) {
                Ok(()) => None,
                Err(Error::PermissionDenied(reason)) => Some(reason),
                Err(e) => return Err(e),
            };
            let schema = cs
                .schema
                .clone()
                .unwrap_or_else(|| catalog.current_schema());
            dcl::require_schema_create(catalog, &schema)?;
            cs.name = qualified_display(&schema, &cs.name);
            cs.schema = Some(schema);
            let mut plan = analyze_create_sequence(cs)?;
            plan.reserved_name = reserved_name;
            Ok(LogicalPlan::CreateSequence(plan))
        },
        ast::Statement::AlterSequence(mut a) => {
            // Qualify the name exactly as CREATE/DROP SEQUENCE do, so ALTER reaches a sequence in a
            // non-public schema through the same name key.
            let schema = a.schema.clone().unwrap_or_else(|| catalog.current_schema());
            a.name = qualified_display(&schema, &a.name);
            a.schema = Some(schema);
            analyze_alter_sequence(a).map(LogicalPlan::AlterSequence)
        },
        ast::Statement::DropSequence(ds) => {
            let schema = ds
                .schema
                .clone()
                .unwrap_or_else(|| catalog.current_schema());
            Ok(LogicalPlan::DropSequence(DropSequencePlan {
                name: qualified_display(&schema, &ds.name),
                schema: Some(schema),
                if_exists: ds.if_exists,
                cascade: ds.cascade,
            }))
        },
        // TRUNCATE gets its own plan for both forms: which tables it touches and whether the
        // constant-time path applies depend on the live FOREIGN KEY / trigger / view catalogs,
        // which the analyzer's `Catalog` trait does not expose — only the `StorageEngine` the
        // executor runs against does. Resolution happens fully at execution time; `RESTART
        // IDENTITY` is carried through so the executor resets each SERIAL/IDENTITY sequence.
        ast::Statement::Truncate(t) => {
            // Resolve the target through the search path (an explicit qualifier wins), exactly like a
            // DELETE target, so TRUNCATE reaches a non-public table too.
            let table = resolve_table(t.schema.as_deref(), &t.name, catalog)?;
            // TRUNCATE is its own privilege, not shorthand for an unrestricted DELETE: it skips
            // per-row rules, so a role trusted to delete rows one policy at a time is not
            // automatically trusted to empty the table in one step.
            dcl::require_table_privilege(catalog, &table, ast::Privilege::Truncate)?;
            Ok(LogicalPlan::TruncateCascade(TruncateCascadePlan {
                schema: table.schema,
                table: table.name,
                only: t.only,
                restart_identity: t.restart_identity,
                cascade: t.cascade,
            }))
        },
        ast::Statement::Insert(ins) => {
            // An INSTEAD OF trigger on a view replaces the write entirely — it wins over the
            // auto-updatable rewrite, so check before ordinary insert analysis.
            if let Some(key) = select::view_lookup_key(ins.schema.as_deref(), &ins.table, catalog)?
                && catalog.has_instead_of_trigger(&key, ast::TriggerEvent::Insert)?
            {
                dml::analyze_instead_of_insert(ins, &key, catalog)
            } else {
                analyze_insert(ins, catalog).map(LogicalPlan::Insert)
            }
        },
        ast::Statement::Select(sel) => analyze_select(sel, catalog).map(|mut p| {
            pad_fixed_char_output(&mut p);
            LogicalPlan::Select(Box::new(p))
        }),
        // Set operations are parsed but the column-compat / type-promotion resolver and
        // the physical Union/Intersect/Except path are not yet wired.
        // Set operations: analyze each leaf SELECT, check column-count + per-column type
        // compatibility across operands, and resolve ORDER BY/LIMIT against the output columns.
        ast::Statement::SetOperation(so) => {
            analyze_set_operation(so, catalog).map(LogicalPlan::SetOperation)
        },
        ast::Statement::Update(upd) => {
            if let Some(key) = select::view_lookup_key(upd.schema.as_deref(), &upd.table, catalog)?
                && catalog.has_instead_of_trigger(&key, ast::TriggerEvent::Update)?
            {
                dml::analyze_instead_of_update(&upd, &key, catalog)
            } else {
                analyze_update_stmt(upd, catalog).map(LogicalPlan::Update)
            }
        },
        ast::Statement::Delete(del) => {
            if let Some(key) = select::view_lookup_key(del.schema.as_deref(), &del.table, catalog)?
                && catalog.has_instead_of_trigger(&key, ast::TriggerEvent::Delete)?
            {
                dml::analyze_instead_of_delete(&del, &key, catalog)
            } else {
                analyze_delete_stmt(del, catalog).map(LogicalPlan::Delete)
            }
        },
        // COPY is parsed but its data rides the wire's COPY sub-protocol, so the
        // executor/wire pipeline drives it rather than the normal plan path.
        ast::Statement::Copy(_) => Err(Error::Unsupported(
            "COPY runs over the wire protocol's COPY sub-protocol; \
             issue it through a client connection"
                .to_owned(),
        )),
        // MERGE: a join-driven matched/not-matched apply over a single named source table.
        ast::Statement::Merge(m) => analyze_merge(m, catalog).map(LogicalPlan::Merge),
        ast::Statement::Explain(inner, options) => {
            let inner_plan = analyze(*inner, catalog)?;
            Ok(LogicalPlan::Explain(Box::new(inner_plan), options))
        },
        // BEGIN applies the requested ISOLATION LEVEL / READ ONLY|WRITE characteristics to the
        // transaction it opens. A plain BEGIN keeps the session defaults.
        ast::Statement::BeginTransaction(settings) => Ok(LogicalPlan::BeginTransaction(
            txn_characteristics(&settings),
        )),
        ast::Statement::Commit { chain } => Ok(LogicalPlan::Commit { chain }),
        ast::Statement::Rollback { chain } => Ok(LogicalPlan::Rollback { chain }),
        // Two-phase commit needs the session (which transaction is open, who runs it), so it is
        // checked and run by whoever holds it (see `crate::two_phase`).
        ast::Statement::PrepareTransaction(gid) => Ok(LogicalPlan::PrepareTransaction(gid)),
        ast::Statement::CommitPrepared(gid) => Ok(LogicalPlan::CommitPrepared(gid)),
        ast::Statement::RollbackPrepared(gid) => Ok(LogicalPlan::RollbackPrepared(gid)),
        // Savepoints: the engine implements savepoint / rollback_to / release_savepoint, so
        // carry the name through to the executor, which runs it against the active transaction.
        ast::Statement::Savepoint(name) => Ok(LogicalPlan::Savepoint(name)),
        ast::Statement::RollbackToSavepoint(name) => Ok(LogicalPlan::RollbackToSavepoint(name)),
        ast::Statement::ReleaseSavepoint(name) => Ok(LogicalPlan::ReleaseSavepoint(name)),
        ast::Statement::SetConstraints(s) => Ok(LogicalPlan::SetConstraints(s)),
        // LISTEN / UNLISTEN / NOTIFY (async pub/sub): the channel registry spans connections and lives
        // in the wire server, which intercepts these before analysis. They have no engine-level plan,
        // so reaching the analyzer means an execution path that does not intercept them (e.g. inside a
        // procedure body or a test double); reject loudly rather than silently doing nothing.
        ast::Statement::Listen(_) | ast::Statement::Unlisten(_) | ast::Statement::Notify { .. } => {
            Err(Error::Unsupported(
                "LISTEN/UNLISTEN/NOTIFY are only valid on a live client connection".to_owned(),
            ))
        },
        // SET TRANSACTION configures the transaction it runs in; SET SESSION CHARACTERISTICS the
        // session's defaults for transactions begun later.
        ast::Statement::SetTransaction(settings) => {
            Ok(LogicalPlan::SetTransaction(txn_characteristics(&settings)))
        },
        ast::Statement::SetSessionCharacteristics(settings) => Ok(
            LogicalPlan::SetSessionCharacteristics(txn_characteristics(&settings)),
        ),
        // SET/RESET session variables: the session keeps a generic variable store; carry the
        // name + value (None = RESET) through to the executor.
        ast::Statement::SetVariable(sv) => Ok(LogicalPlan::SetVariable {
            name: sv.name,
            value: sv.value,
            local: sv.local,
        }),
        // SHOW: report the session variable's current value.
        ast::Statement::Show(name) => Ok(LogicalPlan::ShowVariable(name)),
        // SHOW TABLES / SHOW COLUMNS: catalog introspection. TABLES needs no resolution
        // (the executor lists the engine's tables); COLUMNS resolves the table to its schema.
        ast::Statement::ShowTables => Ok(LogicalPlan::ShowTables),
        ast::Statement::ShowColumns(qualifier, table) => {
            // A plain view lists the columns `SELECT *` from it reads, to a role that may read it.
            if lookup_table_ref(qualifier.as_deref(), &table, catalog)?.is_none()
                && let Some(view) =
                    select::view_result_schema(qualifier.as_deref(), &table, catalog)?
            {
                return Ok(LogicalPlan::ShowColumns(view));
            }
            let schema = resolve_table(qualifier.as_deref(), &table, catalog)?;
            // Enumerating a table's columns leaks its shape; require some relationship to it.
            dcl::require_table_metadata_access(catalog, &schema)?;
            Ok(LogicalPlan::ShowColumns(schema))
        },
        ast::Statement::Vacuum {
            mut options,
            tables,
        } => {
            for table in &tables {
                resolve_vacuumed_table(table, catalog)?;
            }
            // The rewrite `FULL` asks of the next checkpoint costs every session of the database,
            // as `CHECKPOINT` does: another role's `FULL` reclaims row versions only.
            if options.full && !catalog.is_superuser() {
                crate::notice::raise(
                    crate::notice::Severity::Warning,
                    "01000",
                    "only a superuser's VACUUM FULL rewrites the database's files; reclaiming \
                     row versions only"
                        .to_owned(),
                );
                options.full = false;
            }
            Ok(LogicalPlan::Vacuum(options))
        },
        ast::Statement::Reindex(target) => Ok(LogicalPlan::Reindex(target)),
        ast::Statement::Cluster => Ok(LogicalPlan::Cluster),
        // It holds up every other session of the database while it runs: a superuser's to ask for.
        ast::Statement::Checkpoint => {
            dcl::require_superuser(catalog, "run CHECKPOINT")?;
            Ok(LogicalPlan::Checkpoint)
        },
        ast::Statement::Analyze(an) => analyze_analyze(an, catalog),
        ast::Statement::LockTable { tables, mode } => {
            // Resolve every named table (each must exist); a lock guards a write, so require
            // ownership or a write privilege on each before the executor acquires it.
            let tables = tables
                .iter()
                .map(|name| {
                    let (schema, bare) = split_qualified(name);
                    resolve_table(schema, bare, catalog)
                })
                .collect::<Result<Vec<_>, Error>>()?;
            for table in &tables {
                dcl::require_table_lock(catalog, table)?;
            }
            Ok(LogicalPlan::LockTable { tables, mode })
        },
        ast::Statement::Prepare { name, statement } => {
            // The body is stored un-analyzed (its `$n` types are only known at EXECUTE); count its
            // placeholders so EXECUTE can check the argument arity. A literal it assigns is read
            // now, as every run reads it.
            check_prepared_literals(&statement, catalog)?;
            let param_count = crate::params::parameter_count(&statement);
            Ok(LogicalPlan::Prepare {
                name,
                statement,
                param_count,
            })
        },
        ast::Statement::Execute { name, args } => {
            // The arguments must be constants (they bind `$n` before the statement is analyzed).
            let args = args
                .iter()
                .map(const_value)
                .collect::<Result<Vec<_>, Error>>()?;
            Ok(LogicalPlan::Execute { name, args })
        },
        ast::Statement::Deallocate(target) => Ok(LogicalPlan::Deallocate(target)),
        ast::Statement::CommentOn(c) => analyze_comment(c, catalog).map(LogicalPlan::Comment),
        ast::Statement::AlterViewSecurity(a) => {
            analyze_alter_view_security(&a, catalog).map(LogicalPlan::AlterViewSecurity)
        },
        // A cursor's query is analyzed now (as the reference engine does at DECLARE); the executor
        // materializes it into a session cursor. FETCH/CLOSE only carry the cursor name.
        ast::Statement::DeclareCursor(declare) => {
            let query = select::analyze_select(*declare.query, catalog)?;
            Ok(LogicalPlan::DeclareCursor {
                name: declare.name,
                scroll: declare.scroll,
                hold: declare.hold,
                query: Box::new(LogicalPlan::Select(Box::new(query))),
            })
        },
        ast::Statement::FetchCursor(fetch) => Ok(LogicalPlan::FetchCursor {
            name: fetch.name,
            direction: fetch.direction,
            is_move: fetch.is_move,
        }),
        ast::Statement::CloseCursor(target) => Ok(LogicalPlan::CloseCursor(target)),
    }
}

/// Reduce a constant `EXECUTE` argument expression to a literal [`ast::Value`]. Only literals
/// and a unary minus on a numeric literal are accepted; anything that would need a row context or
/// catalog (a column reference, function call, subquery, …) is rejected.
fn const_value(expr: &ast::Expr) -> Result<ast::Value, Error> {
    match expr {
        ast::Expr::Literal(value) => Ok(value.clone()),
        ast::Expr::Unary {
            op: ast::UnaryOp::Negate,
            expr,
        } => match expr.as_ref() {
            ast::Expr::Literal(ast::Value::Int(n)) => Ok(ast::Value::Int(n.wrapping_neg())),
            ast::Expr::Literal(ast::Value::Float(f)) => Ok(ast::Value::Float(-f)),
            ast::Expr::Literal(ast::Value::Numeric(d)) => {
                Ok(ast::Value::Numeric(crate::numeric::Decimal {
                    mantissa: d.mantissa.wrapping_neg(),
                    scale: d.scale,
                }))
            },
            _ => Err(Error::InvalidStatement(
                "EXECUTE argument must be a constant value".to_owned(),
            )),
        },
        _ => Err(Error::InvalidStatement(
            "EXECUTE argument must be a constant value".to_owned(),
        )),
    }
}

/// Analyze `CREATE [OR REPLACE] TRIGGER ...`. The target table must exist and must not be a
/// system catalog. The action and `WHEN` bodies stay as text — they reference the `NEW`/`OLD`
/// pseudo-rows, which only exist when the trigger fires, so they are re-parsed, substituted, and
/// analyzed at fire time (see the executor's trigger module) rather than now.
fn analyze_create_trigger(
    ct: ast::CreateTrigger,
    catalog: &dyn Catalog,
) -> Result<LogicalPlan, Error> {
    enforce_system_catalog(&ct.table, catalog)?;
    // An `INSTEAD OF` trigger attaches to a VIEW (the executor validates timing × object kind);
    // a `BEFORE`/`AFTER` trigger attaches to a real table. Either needs the TRIGGER privilege on
    // what it attaches to, which its owner holds.
    let schema =
        if let Some(key) = select::view_lookup_key(ct.schema.as_deref(), &ct.table, catalog)? {
            // The stored key is schema-qualified for a non-public schema, bare for public.
            let (schema, view) = crate::analyzer::split_qualified(&key);
            let schema = schema.unwrap_or(nusadb_core::PUBLIC_SCHEMA);
            if !catalog.is_superuser() {
                dcl::require_privilege(
                    catalog,
                    ast::ObjectKind::Table,
                    &format!("{schema}.{view}"),
                    ast::Privilege::Trigger,
                )?;
            }
            schema.to_owned()
        } else {
            let table = resolve_table(ct.schema.as_deref(), &ct.table, catalog)?;
            // Attaching a trigger needs the TRIGGER privilege on the table (the grantable right that
            // exists for exactly this).
            dcl::require_table_privilege(catalog, &table, ast::Privilege::Trigger)?;
            table.schema
        };
    // A subquery in WHEN would read relations by name each time the trigger fires, resolved where
    // the firing statement runs; refused, as a CHECK or a DEFAULT refuses one.
    if let Some(when) = &ct.when {
        let expr = crate::parser::parse_expression(when)?;
        // Every subquery an expression holds is a `Select` node of its tree.
        if format!("{expr:?}").contains("Select {") {
            return Err(Error::Unsupported(
                "a trigger WHEN condition may not contain a subquery".to_owned(),
            ));
        }
    }
    Ok(LogicalPlan::CreateTrigger(CreateTriggerPlan {
        // Where the table actually resolved: an unqualified name walks the temp schema and then
        // the search path, and the row belongs to wherever it landed. Filing it bare is what let a
        // trigger on one table fire on a same-named table elsewhere.
        schema,
        name: ct.name,
        or_replace: ct.or_replace,
        table: ct.table,
        timing: ct.timing,
        events: ct.events,
        for_each: ct.for_each,
        when: ct.when,
        action: ct.action,
    }))
}

/// Analyze `CREATE TABLE [IF NOT EXISTS] name AS <select>`. The body is analyzed like any
/// `SELECT` and the new table's schema is derived from its projection (name + type); column aliases in
/// the `SELECT` name the output columns. The executor creates the table and inserts the query's rows.
/// Unlike a materialized view, the result is an independent table with no recorded definition and no
/// incremental maintenance.
fn analyze_create_table_as(
    ct: ast::CreateTableAs,
    catalog: &dyn Catalog,
) -> Result<LogicalPlan, Error> {
    // A new table named like a system catalog (or an existing view) would shadow it.
    enforce_system_catalog(&ct.name, catalog)?;
    // Same rule as a plain `CREATE TABLE`: an explicit qualifier wins, otherwise the session's
    // current schema. Without this the statement created in `public` whatever it was told.
    let target_schema = ct.schema.unwrap_or_else(|| catalog.current_schema());
    dcl::require_schema_create(catalog, &target_schema)?;
    let exists = catalog
        .lookup_table_in(&target_schema, &ct.name)
        .map_err(crate::executor::temp_schemas::as_create_refusal)?
        .is_some()
        || catalog.lookup_view(&ct.name)?.is_some();
    if exists && !ct.if_not_exists {
        return Err(Error::TableExists {
            name: qualified_display(&target_schema, &ct.name),
        });
    }
    let body = analyze_select((*ct.query).clone(), catalog)?;
    let columns: Vec<(String, ColumnType)> = body
        .projection
        .iter()
        .map(|p| (p.name.clone(), p.expr.ty))
        .collect();
    if columns.is_empty() {
        return Err(Error::InvalidStatement(
            "CREATE TABLE ... AS SELECT with no output columns".to_owned(),
        ));
    }
    // A table cannot have two columns of the same name (e.g. `SELECT id, id`).
    let mut seen = std::collections::HashSet::with_capacity(columns.len());
    for (name, _) in &columns {
        if !seen.insert(name.as_str()) {
            // The same defect a duplicate in an explicit column list is, reached by a different
            // route: two projections that land on one name. `DuplicateColumn` says so in the class
            // (`42701`) as well as the message, where this once said "unsupported".
            return Err(Error::DuplicateColumn { name: name.clone() });
        }
    }
    Ok(LogicalPlan::CreateTableAs(CreateTableAsPlan {
        schema: target_schema,
        name: ct.name,
        columns,
        body: Box::new(body),
        if_not_exists: ct.if_not_exists,
    }))
}

/// Analyze `CREATE MATERIALIZED VIEW name [(cols)] AS <select>`. The body is analyzed like any
/// `SELECT`; the output schema is derived from its projection (name + type), with an explicit column
/// list overriding the inferred names. The executor computes the rows and stores them in a backing
/// table named `name`, so querying the view is an ordinary table scan.
fn analyze_create_materialized_view(
    cv: ast::CreateView,
    catalog: &dyn Catalog,
) -> Result<LogicalPlan, Error> {
    // A view's definition (and a matview's rows) back onto `nusadb_*` catalog tables, so creating
    // one with a system-catalog name would squat (or, with OR REPLACE, forge) a catalog table.
    enforce_system_catalog(&cv.name, catalog)?;
    // The view name must be free unless OR REPLACE (the executor drops the old one first) or
    // IF NOT EXISTS (the executor re-checks under its own snapshot and no-ops on a clash).
    let schema = cv
        .schema
        .clone()
        .unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned());
    if !cv.or_replace
        && !cv.if_not_exists
        && (catalog
            .lookup_table_in(&schema, split_key_in(&schema, &cv.name))
            .map_err(crate::executor::temp_schemas::as_create_refusal)?
            .is_some()
            || catalog.lookup_view(&cv.name)?.is_some())
    {
        return Err(Error::TableExists { name: cv.name });
    }
    // The body's names are bound to what they resolve to now (see `NameBindings`).
    let ((body, resolved), bindings) =
        recording_bindings(|| resolving_tables(|| analyze_select((*cv.query).clone(), catalog)));
    let body = body?;
    if cv.materialized {
        refuse_temporary_in_materialized_view(&resolved.tables, catalog.temp_schema().as_deref())?;
    }
    if !cv.materialized {
        // A plain view re-evaluates on read: validate the body now (done above) and store its SQL
        // plus any explicit column-name list; querying it inlines the parsed body and renames its
        // columns positionally (see `resolve_view`). No backing table. Validate the arity here for
        // an early error rather than deferring it to the first read.
        if !cv.columns.is_empty() && cv.columns.len() != body.projection.len() {
            return Err(Error::ArityMismatch {
                context: "CREATE VIEW column list".to_owned(),
                expected: body.projection.len(),
                found: cv.columns.len(),
            });
        }
        return Ok(LogicalPlan::CreateView(CreatePlainViewPlan {
            name: cv.name,
            schema,
            or_replace: cv.or_replace,
            if_not_exists: cv.if_not_exists,
            definition_sql: cv.definition_sql,
            columns: cv.columns,
            check_option: cv.check_option,
            bindings,
            security_invoker: cv.security_invoker,
        }));
    }
    let mut columns: Vec<(String, ColumnType)> = body
        .projection
        .iter()
        .map(|p| (p.name.clone(), p.expr.ty))
        .collect();
    if !cv.columns.is_empty() {
        if cv.columns.len() != columns.len() {
            return Err(Error::ArityMismatch {
                context: "CREATE MATERIALIZED VIEW column list".to_owned(),
                expected: columns.len(),
                found: cv.columns.len(),
            });
        }
        for (col, name) in columns.iter_mut().zip(cv.columns) {
            col.0 = name;
        }
    }
    // A materialized view is a *snapshot* by default, like the reference engine: its rows are the
    // ones computed at CREATE (or the last REFRESH) and do not follow the base table. Incremental
    // maintenance is a capability NusaDB has beyond that, but as a silent default it would defeat
    // the reason to reach for a materialized view at all, so it is opt-in per view. Asking for it on
    // a body that cannot be maintained incrementally is an error, not a quiet downgrade to frozen.
    let ivm_base = if cv.incremental {
        let base = ivm_base_table(&body).ok_or_else(|| {
            Error::Unsupported(
                "WITH (incremental = true) needs a body that is a single table with only a \
                 projection and an optional WHERE; no join, aggregate, GROUP BY, window, \
                 DISTINCT, HAVING, LIMIT/OFFSET, CTE or subquery"
                    .to_owned(),
            )
        })?;
        // A view is maintained on behalf of its owner, row by row as the base is written. Policies
        // decide per session and may read other tables, so maintenance never applies them: a view
        // over a table whose row-level security applies to its owner is refreshed instead.
        if !catalog.is_superuser() && catalog.rls_enabled(&base.schema, &base.name)? {
            return Err(Error::Unsupported(format!(
                "WITH (incremental = true) is not available over \"{}\", whose row-level \
                 security applies to the view's owner; create the view without it and refresh it",
                qualified_display(&base.schema, &base.name)
            )));
        }
        Some(base)
    } else {
        None
    };
    Ok(LogicalPlan::CreateMaterializedView(MaterializedViewPlan {
        schema,
        name: cv.name,
        or_replace: cv.or_replace,
        if_not_exists: cv.if_not_exists,
        columns,
        body: Box::new(body),
        definition_sql: cv.definition_sql,
        ivm_base,
        search_path: catalog.search_path(),
        functions: bindings.without_relations(),
        tables: named_tables(resolved.tables),
        views: named_views(resolved.views),
        view_bodies: resolved.view_bodies,
    }))
}

/// The views of `resolved`, each once.
pub(crate) fn named_views(
    resolved: Vec<(crate::planner::BoundView, bool)>,
) -> Vec<crate::planner::BoundView> {
    let mut out: Vec<crate::planner::BoundView> = Vec::new();
    for (view, _) in resolved {
        if !out.contains(&view) {
            out.push(view);
        }
    }
    out
}

/// The tables of `resolved` a query named, each once, leaving out the descendants it reached
/// through an inheritance parent: a parent reads whatever descendants it has when it is read.
pub(crate) fn named_tables(resolved: Vec<ResolvedTable>) -> Vec<crate::planner::BoundTable> {
    let mut out: Vec<crate::planner::BoundTable> = Vec::new();
    for resolved in resolved {
        if !resolved.through_parent && !out.contains(&resolved.table) {
            out.push(resolved.table);
        }
    }
    out
}

/// The base table a materialized view body can be *incrementally* maintained over, or
/// `None` if the body is not IVM-eligible (then it is full-refresh-only).
///
/// Eligible = a single base table with **only** a projection and an optional `WHERE`: no join,
/// aggregate, `GROUP BY`/grouping set, window, `DISTINCT`, `HAVING`, `LIMIT`/`OFFSET`, recursive CTE,
/// or CTE base — and every projection/filter expression is *stable* (subquery-free and
/// non-volatile). Under these conditions each base row contributes exactly one view row (bag
/// semantics), so an insert appends one row and a delete removes one — keeping the view byte-for-byte
/// what a full `REFRESH` would produce.
pub(crate) fn ivm_base_table(body: &SelectPlan) -> Option<IvmBase> {
    let table = body.table.as_ref()?;
    let structurally_simple = body.from_cte.is_none()
        && body.joins.is_empty()
        && !body.distinct
        && body.distinct_on.is_empty()
        && body.group_keys.is_empty()
        && body.grouping_sets.is_empty()
        && body.aggregates.is_empty()
        && body.windows.is_empty()
        && body.having.is_none()
        && body.limit.is_none()
        && body.offset.is_none()
        && body.recursive_ctes.is_empty();
    if !structurally_simple {
        return None;
    }
    if body.filter.as_ref().is_some_and(|f| !expr_is_ivm_stable(f)) {
        return None;
    }
    if !body.projection.iter().all(|p| expr_is_ivm_stable(&p.expr)) {
        return None;
    }
    Some(IvmBase {
        id: table.id,
        schema: table.schema.clone(),
        name: table.name.clone(),
    })
}

/// Whether evaluating `expr` on a row may tell its caller more about the row than the value it
/// yields: whether anything in it is not leakproof, whatever it reads.
///
/// Leakproof is what yields a value for every input, raising no error and changing nothing: a
/// column, a constant or a column of an outer query; the comparisons (`=`, `<>`, `<`, `<=`, `>`,
/// `>=`), `IS [NOT] DISTINCT FROM`, `IN` over a list, `BETWEEN`, `IS [NOT] NULL`,
/// `IS [NOT] TRUE` / `FALSE` / `UNKNOWN`, `AND`, `OR`, `NOT`, `CASE` and `COALESCE`, each only when
/// every part of it is leakproof; and a cast that cannot fail ([`cast_cannot_fail`]) of a leakproof
/// part. Nothing else is: no function, built-in or user-defined, whatever its arguments; no other
/// operator (arithmetic can overflow or divide by zero); no other cast; no pattern match and no
/// subquery. A part over constants alone is judged by what it does like any other: the lazy branch
/// of a `CASE` that divides by zero, or calls a function, makes the `CASE` not leakproof.
pub(crate) fn expr_leaks_row(expr: &TypedExpr) -> bool {
    crate::stack::grow_if_short(|| expr_leaks_row_step(expr))
}

fn expr_leaks_row_step(expr: &TypedExpr) -> bool {
    use crate::planner::TypedExprKind as K;
    match &expr.kind {
        K::Literal(_) | K::Column(_) | K::OuterColumn { .. } => false,
        K::Binary { left, op, right } => {
            !matches!(
                op,
                ast::BinaryOp::And
                    | ast::BinaryOp::Or
                    | ast::BinaryOp::Eq
                    | ast::BinaryOp::NotEq
                    | ast::BinaryOp::Lt
                    | ast::BinaryOp::LtEq
                    | ast::BinaryOp::Gt
                    | ast::BinaryOp::GtEq
            ) || expr_leaks_row(left)
                || expr_leaks_row(right)
        },
        K::Unary {
            op: ast::UnaryOp::Not,
            expr: inner,
        }
        | K::IsNull { expr: inner, .. }
        | K::IsBool { expr: inner, .. } => expr_leaks_row(inner),
        K::IsDistinctFrom { left, right, .. } => expr_leaks_row(left) || expr_leaks_row(right),
        K::InList {
            expr: inner, list, ..
        } => expr_leaks_row(inner) || list.iter().any(expr_leaks_row),
        K::Between {
            expr: inner,
            low,
            high,
            ..
        } => expr_leaks_row(inner) || expr_leaks_row(low) || expr_leaks_row(high),
        K::Case {
            operand,
            branches,
            default,
        } => {
            operand.as_deref().is_some_and(expr_leaks_row)
                || branches
                    .iter()
                    .any(|b| expr_leaks_row(&b.when) || expr_leaks_row(&b.then))
                || default.as_deref().is_some_and(expr_leaks_row)
        },
        K::Coalesce(args) => args.iter().any(expr_leaks_row),
        K::Cast(inner, ..) => !cast_cannot_fail(inner.ty, expr.ty) || expr_leaks_row(inner),
        _ => true,
    }
}

/// Whether a cast from `from` to `to` succeeds for every value: one between integer widths that
/// only grow, from an integer to a floating-point type, an unconstrained decimal or text, or to
/// unbounded text.
const fn cast_cannot_fail(from: ColumnType, to: ColumnType) -> bool {
    use ColumnType as T;
    matches!(
        (from, to),
        (T::SmallInt, T::SmallInt | T::Int | T::BigInt)
            | (T::Int, T::Int | T::BigInt)
            | (T::BigInt, T::BigInt)
            | (
                T::SmallInt | T::Int | T::BigInt,
                T::Float | T::Real | T::Numeric { precision: 0, .. } | T::Text
            )
            | (T::Text | T::VarChar(_) | T::Char(_), T::Text)
            | (T::Bool, T::Bool | T::Text)
    )
}

/// Whether `expr` calls a user-defined function or runs a subquery, the costly parts of a
/// predicate, which a filter evaluates after its other conjuncts.
fn calls_routine_or_subquery(expr: &TypedExpr) -> bool {
    use crate::planner::TypedExprKind as K;
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match &node.kind {
            K::ScalarUdf { .. }
            | K::NusaCall { .. }
            | K::ScalarSubquery(_)
            | K::Exists { .. }
            | K::InSubquery { .. }
            | K::QuantifiedSubquery { .. } => return true,
            _ => push_children(node, &mut stack),
        }
    }
    false
}

/// `CASE WHEN when THEN then ELSE false END`: `then` evaluated only on a row `when` accepts.
fn only_where(when: TypedExpr, then: TypedExpr) -> TypedExpr {
    TypedExpr {
        kind: crate::planner::TypedExprKind::Case {
            operand: None,
            branches: vec![TypedCaseBranch { when, then }],
            default: Some(Box::new(TypedExpr {
                kind: crate::planner::TypedExprKind::Literal(ast::Value::Bool(false)),
                ty: ColumnType::Bool,
            })),
        },
        ty: ColumnType::Bool,
    }
}

/// `expr`, a condition a filter keeps a row by only when it is true, with each `AND` and `OR` at its
/// top evaluated left to right and only as far as needed: `a AND b` as
/// `CASE WHEN a THEN b ELSE false END`, `a OR b` as `CASE WHEN a THEN true ELSE b END`. The filter
/// keeps the same rows (a null drops a row as false does), and a part the left side already decided
/// is not evaluated.
fn decided_left_to_right(expr: TypedExpr) -> TypedExpr {
    crate::stack::grow_if_short(|| match expr.kind {
        crate::planner::TypedExprKind::Binary {
            left,
            op: ast::BinaryOp::And,
            right,
        } => only_where(decided_left_to_right(*left), decided_left_to_right(*right)),
        crate::planner::TypedExprKind::Binary {
            left,
            op: ast::BinaryOp::Or,
            right,
        } => TypedExpr {
            kind: crate::planner::TypedExprKind::Case {
                operand: None,
                branches: vec![TypedCaseBranch {
                    when: decided_left_to_right(*left),
                    then: TypedExpr {
                        kind: crate::planner::TypedExprKind::Literal(ast::Value::Bool(true)),
                        ty: ColumnType::Bool,
                    },
                }],
                default: Some(Box::new(decided_left_to_right(*right))),
            },
            ty: ColumnType::Bool,
        },
        kind => TypedExpr { kind, ty: expr.ty },
    })
}

/// `policy`, the row-level security predicate of a table, with `user`, the predicate the statement
/// gives over the same rows, as a security barrier: the policy decides on every row, and the
/// conjuncts of `user` that may leak a row ([`expr_leaks_row`]) are evaluated only on a row the
/// policy and the leakproof conjuncts accepted, so a function the session calls in them never sees
/// a row the policy hides, and nothing they could raise on one is raised. Those conjuncts run one
/// after another, each only on a row the ones before it accepted: the ones that call no
/// user-defined function and run no subquery first, in their order, then the others in theirs;
/// the `AND` and `OR` within each are evaluated left to right, as far as needed
/// ([`decided_left_to_right`]). The leakproof conjuncts also stay beside the policy, where an
/// index scan can still use them; they reveal nothing about a row they are evaluated on.
///
/// Each conjunct is folded first, as the planner folds a filter: a part over constants whose
/// evaluation succeeds becomes its value, which reveals nothing; one whose evaluation fails stays
/// as it is and leaves its conjunct to run under the policy.
///
/// A sequence or advisory lock function in `user` is refused here, before any row is read: it is
/// only supported where it is evaluated once, and under the barrier whether a row would reach it
/// depends on rows the policy hides.
pub(super) fn security_barrier(
    policy: TypedExpr,
    user: Option<TypedExpr>,
) -> Result<TypedExpr, Error> {
    let Some(user) = user else {
        return Ok(policy);
    };
    if crate::executor::ops::contains_sequence_call(&user) {
        return Err(Error::Unsupported(
            "a sequence function (nextval, currval, setval) or an advisory lock function is only \
             supported where it is evaluated once, a SELECT without FROM or a VALUES row; it cannot \
             be used in the WHERE of a statement over a table with row-level security"
                .to_owned(),
        ));
    }
    let mut conjuncts = Vec::new();
    let mut pending = vec![user];
    while let Some(expr) = pending.pop() {
        let ty = expr.ty;
        match expr.kind {
            crate::planner::TypedExprKind::Binary {
                left,
                op: ast::BinaryOp::And,
                right,
            } => {
                // Popped in order: left before right.
                pending.push(*right);
                pending.push(*left);
            },
            kind => conjuncts.push(crate::planner::fold_constants(TypedExpr { kind, ty })),
        }
    }
    let (gated, beside): (Vec<TypedExpr>, Vec<TypedExpr>) =
        conjuncts.into_iter().partition(expr_leaks_row);
    let (costly, cheap): (Vec<TypedExpr>, Vec<TypedExpr>) =
        gated.into_iter().partition(calls_routine_or_subquery);
    // Innermost last: each gated conjunct runs only where everything before it accepted the row.
    let mut gated = cheap
        .into_iter()
        .chain(costly)
        .map(decided_left_to_right)
        .rev();
    let mut combined = match gated.next() {
        None => policy,
        Some(last) => {
            let rest = gated.fold(last, |rest, before| only_where(before, rest));
            let guard = beside.iter().cloned().fold(policy, and_exprs);
            only_where(guard, rest)
        },
    };
    for conjunct in beside {
        combined = and_exprs(combined, conjunct);
    }
    Ok(combined)
}

/// Whether a typed expression is stable enough to maintain incrementally: it always yields
/// the same value for the same base row. Rejects subqueries, correlated/aggregate references, scalar
/// UDFs (which may be non-deterministic), set-returning calls, and volatile built-ins (`NOW`,
/// `RANDOM`, `gen_random_uuid`, session functions, …); recurses through every other node's children.
pub(super) fn expr_is_ivm_stable(expr: &TypedExpr) -> bool {
    expr_all(expr, &|_| true)
}

/// Whether an index key expression yields the same value for the same row in every session, so a
/// key written by one session is found by a lookup in another: [`expr_is_ivm_stable`], and nothing
/// in it is a `TIMESTAMPTZ`/`TIMETZ` value, which the session time zone turns into a different
/// date, text or field (`CAST(ts AS DATE)`, `extract(hour FROM ts)`, a cast of text to
/// `TIMESTAMPTZ`).
pub(crate) fn expr_is_index_immutable(expr: &TypedExpr) -> bool {
    expr_all(expr, &|node| {
        !matches!(node.ty, ColumnType::TimestampTz | ColumnType::TimeTz)
    })
}

/// Whether every node of `expr` is deterministic for a given row (see [`expr_is_ivm_stable`]) and
/// satisfies `ok`.
fn expr_all(expr: &TypedExpr, ok: &dyn Fn(&TypedExpr) -> bool) -> bool {
    crate::stack::grow_if_short(move || expr_all_step(expr, ok))
}

/// [`expr_all`], with the stack to go on with.
fn expr_all_step(expr: &TypedExpr, ok: &dyn Fn(&TypedExpr) -> bool) -> bool {
    use crate::planner::TypedExprKind as K;
    let all = |e: &TypedExpr| expr_all(e, ok);
    if !ok(expr) {
        return false;
    }
    match &expr.kind {
        K::Literal(_) | K::Column(_) => true,
        // Non-deterministic / context-dependent / can't-incrementalize nodes.
        K::OuterColumn { .. }
        | K::AggregateRef(_)
        | K::ScalarUdf { .. }
        | K::NusaCall { .. }
        | K::SetReturning { .. }
        | K::ScalarSubquery(_)
        | K::Exists { .. }
        | K::InSubquery { .. }
        | K::QuantifiedSubquery { .. } => false,
        K::ScalarFunction { func, args } => {
            !is_volatile_scalar_func(*func, args.len()) && args.iter().all(all)
        },
        K::Binary { left, right, .. } | K::IsDistinctFrom { left, right, .. } => {
            all(left) && all(right)
        },
        K::QuantifiedArray { expr, array, .. } => all(expr) && all(array),
        K::Unary { expr, .. }
        | K::IsNull { expr, .. }
        | K::IsJson { operand: expr, .. }
        | K::IsBool { expr, .. }
        | K::Cast(expr, ..) => all(expr),
        K::InList { expr, list, .. } => all(expr) && list.iter().all(all),
        K::Between {
            expr, low, high, ..
        } => all(expr) && all(low) && all(high),
        K::Overlaps { s1, e1, s2, e2 } => all(s1) && all(e1) && all(s2) && all(e2),
        K::Like { expr, pattern, .. }
        | K::SimilarTo { expr, pattern, .. }
        | K::RegexMatch { expr, pattern, .. } => all(expr) && all(pattern),
        K::Case {
            operand,
            branches,
            default,
        } => {
            operand.as_deref().is_none_or(all)
                && branches.iter().all(|b| all(&b.when) && all(&b.then))
                && default.as_deref().is_none_or(all)
        },
        K::Coalesce(args) | K::ArrayLiteral(args) => args.iter().all(all),
        K::Crypto { value, key, .. } => all(value) && all(key),
        K::Subscript { base, index } => all(base) && all(index),
        K::ArraySlice { base, lower, upper } => {
            all(base) && lower.as_deref().is_none_or(all) && upper.as_deref().is_none_or(all)
        },
        // Composite operations are deterministic — stable if every child is.
        K::Composite(op) => op.children().into_iter().all(all),
    }
}

/// How far a built-in's result can move between two calls with the same arguments.
///
/// Ordered from most to least predictable, so the volatility of an expression is the maximum over
/// the functions it calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Volatility {
    /// The same arguments always give the same result, in every session and forever. Only these
    /// may appear in an index key, an index predicate or a generated column.
    Immutable,
    /// Fixed for the duration of a statement or transaction, but may differ between transactions
    /// or sessions: the transaction clock (`now()`, `current_date`), the session user and
    /// settings, the one-argument `age()`.
    Stable,
    /// May change on every call: `random()`, `clock_timestamp()`, the UUID generators, the
    /// sequence and advisory-lock functions.
    Volatile,
}

/// The [`Volatility`] of built-in `func` called with `arity` arguments.
pub(crate) const fn scalar_func_volatility(func: ast::ScalarFunc, arity: usize) -> Volatility {
    use ast::ScalarFunc as F;
    match func {
        F::ClockTimestamp
        | F::Random
        | F::Setseed
        | F::UuidGenerateV4
        | F::UuidGenerateV7
        | F::SequenceNext
        | F::SequenceCurrent
        | F::SequenceSet
        | F::TryAdvisoryLock
        | F::AdvisoryUnlock
        | F::AdvisoryUnlockAll
        | F::CancelSession
        | F::TerminateSession
        | F::SetConfig => Volatility::Volatile,
        F::Now
        | F::StatementTimestamp
        | F::LocalTimestamp
        | F::LocalTime
        | F::CurrentTimestamp
        | F::CurrentDate
        | F::CurrentTime
        | F::CurrentUser
        | F::SessionUser
        | F::CurrentSetting
        | F::Version
        | F::CurrentDatabase
        | F::CurrentSchema
        | F::BackendPid => Volatility::Stable,
        // `AGE(value)` measures from the current date; `AGE(end, start)` reads only its arguments.
        F::Age if arity == 1 => Volatility::Stable,
        _ => Volatility::Immutable,
    }
}

/// Whether a scalar built-in is anything but immutable, so a view using it cannot be incrementally
/// maintained and an index keyed on it cannot answer a lookup. Kept in step with the result cache's
/// `VOLATILE_PLAN_MARKERS` in the executor.
const fn is_volatile_scalar_func(func: ast::ScalarFunc, arity: usize) -> bool {
    !matches!(scalar_func_volatility(func, arity), Volatility::Immutable)
}

/// The least predictable built-in `expr` calls, and that function: `None` when every built-in in it
/// is immutable. User-defined functions carry no volatility marking and are not counted.
pub(crate) fn expr_volatility(expr: &TypedExpr) -> Option<(Volatility, ast::ScalarFunc)> {
    use crate::planner::TypedExprKind as K;
    let mut worst: Option<(Volatility, ast::ScalarFunc)> = None;
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        if let K::ScalarFunction { func, args } = &node.kind {
            let class = scalar_func_volatility(*func, args.len());
            if class != Volatility::Immutable && worst.is_none_or(|(w, _)| class > w) {
                worst = Some((class, *func));
            }
        }
        push_children(node, &mut stack);
    }
    worst
}

/// Push every direct child expression of `node` onto `stack` (subquery bodies excluded: they are
/// refused wherever volatility is checked).
fn push_children<'e>(node: &'e TypedExpr, stack: &mut Vec<&'e TypedExpr>) {
    use crate::planner::TypedExprKind as K;
    match &node.kind {
        K::Literal(_)
        | K::Column(_)
        | K::OuterColumn { .. }
        | K::AggregateRef(_)
        | K::ScalarSubquery(_)
        | K::Exists { .. } => {},
        K::Binary { left, right, .. } | K::IsDistinctFrom { left, right, .. } => {
            stack.extend([&**left, &**right]);
        },
        K::Unary { expr, .. }
        | K::IsNull { expr, .. }
        | K::IsJson { operand: expr, .. }
        | K::IsBool { expr, .. }
        | K::Cast(expr, ..)
        | K::InSubquery { expr, .. }
        | K::QuantifiedSubquery { expr, .. } => stack.push(expr),
        K::InList { expr, list, .. } => {
            stack.push(expr);
            stack.extend(list);
        },
        K::Between {
            expr, low, high, ..
        } => stack.extend([&**expr, &**low, &**high]),
        K::Overlaps { s1, e1, s2, e2 } => stack.extend([&**s1, &**e1, &**s2, &**e2]),
        K::Like { expr, pattern, .. }
        | K::SimilarTo { expr, pattern, .. }
        | K::RegexMatch { expr, pattern, .. } => stack.extend([&**expr, &**pattern]),
        K::Case {
            operand,
            branches,
            default,
        } => {
            stack.extend(operand.as_deref());
            for branch in branches {
                stack.extend([&branch.when, &branch.then]);
            }
            stack.extend(default.as_deref());
        },
        K::Coalesce(args)
        | K::ArrayLiteral(args)
        | K::ScalarFunction { args, .. }
        | K::ScalarUdf { args, .. }
        | K::NusaCall { args, .. }
        | K::SetReturning { args, .. } => stack.extend(args),
        K::Crypto { value, key, .. } => stack.extend([&**value, &**key]),
        K::Subscript { base, index } => stack.extend([&**base, &**index]),
        K::ArraySlice { base, lower, upper } => {
            stack.push(base);
            stack.extend(lower.as_deref());
            stack.extend(upper.as_deref());
        },
        K::QuantifiedArray { expr, array, .. } => stack.extend([&**expr, &**array]),
        K::Composite(op) => stack.extend(op.children()),
    }
}

thread_local! {
    /// The user functions called by the expressions being analyzed under the innermost open
    /// [`UserCalls`] on this thread, with their declared volatility; `None` when none is open.
    static USER_CALLS: std::cell::RefCell<Option<Vec<(String, ast::FunctionVolatility)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Note a call of the user function `name`, declared `volatility`, for the open [`UserCalls`].
pub(crate) fn note_user_call(name: &str, volatility: ast::FunctionVolatility) {
    USER_CALLS.with(|calls| {
        if let Some(calls) = calls.borrow_mut().as_mut() {
            calls.push((name.to_owned(), volatility));
        }
    });
}

/// The user functions the expressions analyzed while it is open call, for a definition that may
/// call only immutable functions: open one, analyze the expression, then pass it to
/// [`require_immutable`].
pub(crate) struct UserCalls(Option<Vec<(String, ast::FunctionVolatility)>>);

impl UserCalls {
    pub(crate) fn open() -> Self {
        Self(USER_CALLS.with(|calls| calls.replace(Some(Vec::new()))))
    }

    #[allow(
        clippy::unused_self,
        reason = "the calls are read through the scope that collects them, which must be open"
    )]
    fn calls(&self) -> Vec<(String, ast::FunctionVolatility)> {
        USER_CALLS.with(|calls| calls.borrow().clone().unwrap_or_default())
    }
}

impl Drop for UserCalls {
    fn drop(&mut self) {
        let outer = self.0.take();
        USER_CALLS.with(|calls| {
            calls.replace(outer);
        });
    }
}

/// Refuse `expr` in an index key, an index predicate, an exclusion constraint or a generated
/// column (`what`) unless every function it calls is immutable: `42P17`, as for a partition key.
/// A user function (`calls`, noted while `expr` was analyzed) must be declared `IMMUTABLE`
/// (`42P17` otherwise), and one that is cannot be used there yet (`0A000`): such a definition is
/// evaluated where no user function is resolved.
pub(crate) fn require_immutable(
    expr: &TypedExpr,
    what: &str,
    calls: &UserCalls,
) -> Result<(), Error> {
    let calls = calls.calls();
    let worst = calls
        .iter()
        .find(|(_, volatility)| *volatility != ast::FunctionVolatility::Immutable)
        .or_else(|| calls.first());
    if let Some((name, volatility)) = worst {
        return Err(refuse_user_function(what, name, *volatility));
    }
    match expr_volatility(expr) {
        None => Ok(()),
        Some((_, func)) => Err(Error::Coded {
            message: format!(
                "functions in {what} must be immutable, but {} is not",
                func.call_label()
            ),
            sqlstate: "42P17", // invalid_object_definition
        }),
    }
}

/// The refusal of the user function `name`, declared `volatility`, in `what` (an index key, an
/// index predicate, an exclusion constraint or a generated column): `42P17` unless it is declared
/// `IMMUTABLE`, and `0A000` when it is, since such a definition is evaluated where no user function
/// is resolved.
pub(crate) fn refuse_user_function(
    what: &str,
    name: &str,
    volatility: ast::FunctionVolatility,
) -> Error {
    if volatility == ast::FunctionVolatility::Immutable {
        Error::Unsupported(format!(
            "the user function {name} in {what} (only built-in functions are allowed there)"
        ))
    } else {
        Error::Coded {
            message: format!("functions in {what} must be marked IMMUTABLE, but {name} is not"),
            sqlstate: "42P17", // invalid_object_definition
        }
    }
}

/// Explain `err`, from analyzing a definition `what` under a catalog that resolves no user
/// function: an unknown function that `catalog` does resolve is refused as
/// [`refuse_user_function`] says, rather than reported as missing. Any other error is returned as
/// it is.
pub(crate) fn explain_unresolved_function(err: Error, what: &str, catalog: &dyn Catalog) -> Error {
    let Error::UnknownFunction(called) = &err else {
        return err;
    };
    let found = match called.rsplit_once('.') {
        Some((schema, name)) => catalog.lookup_function_in(schema, name),
        None => catalog.lookup_function(called),
    };
    match found {
        Ok(Some(def)) => refuse_user_function(what, called, def.attributes.volatility),
        _ => err,
    }
}

/// Refuse a volatile built-in in a `CHECK` predicate (`42P17`). A stable one such as `now()` or
/// `current_user` is accepted: the row is checked against the value current when it is written,
/// and is not re-checked later.
pub(crate) fn require_not_volatile_in_check(expr: &TypedExpr) -> Result<(), Error> {
    match expr_volatility(expr) {
        Some((Volatility::Volatile, func)) => Err(Error::Coded {
            message: format!(
                "a CHECK constraint may not call the volatile function {}",
                func.call_label()
            ),
            sqlstate: "42P17", // invalid_object_definition
        }),
        _ => Ok(()),
    }
}

/// Translate parsed `BEGIN` / `SET TRANSACTION` characteristics into the plan-level
/// [`TxnCharacteristics`]: map the SQL isolation enum onto the engine's canonical
/// `IsolationLevel` and fold `READ ONLY` / `READ WRITE` into a tri-state flag.
fn txn_characteristics(settings: &ast::TransactionSettings) -> TxnCharacteristics {
    use nusadb_core::engine::IsolationLevel as Engine;

    let isolation = settings.isolation.map(|level| match level {
        ast::IsolationLevel::ReadUncommitted => Engine::ReadUncommitted,
        ast::IsolationLevel::ReadCommitted => Engine::ReadCommitted,
        ast::IsolationLevel::RepeatableRead => Engine::RepeatableRead,
        ast::IsolationLevel::Serializable => Engine::Serializable,
    });
    let read_only = settings
        .access_mode
        .map(|mode| matches!(mode, ast::AccessMode::ReadOnly));
    TxnCharacteristics {
        isolation,
        read_only,
    }
}

/// Resolve a `COMMENT ON` target against the catalog.
///
/// A table target, and the table a column, constraint or trigger target hangs off, resolves here
/// the way any statement's table reference does (search path, reserved-catalog rule, RLS gate), and
/// a column is checked to exist. Names of objects kept in engine-side catalogs are turned into the
/// keys those catalogs use (a view or sequence outside `public` is keyed `schema.name`, as its
/// `DROP` keys it); whether such an object exists is checked by the executor, under the statement's
/// transaction.
/// The `(schema, key)` of the plain view a statement names that `DROP VIEW` would drop: an explicit
/// schema names it, a bare name is the current schema's view when there is one there, else the
/// `public` one.
fn view_statement_key(
    schema: Option<String>,
    name: String,
    catalog: &dyn Catalog,
) -> Result<(String, String), Error> {
    if let Some(schema) = schema {
        let key = qualified_display(&schema, &name);
        return Ok((schema, key));
    }
    let schema = catalog.current_schema();
    let current = qualified_display(&schema, &name);
    if current != name
        && select::view_filed_here(catalog, &current, &schema)?
        && catalog.lookup_view(&current)?.is_some()
    {
        return Ok((schema, current));
    }
    Ok((nusadb_core::PUBLIC_SCHEMA.to_owned(), name))
}

/// `ALTER VIEW [IF EXISTS] name SET | RESET (security_invoker)`: resolve the view. A table or
/// materialized view of the name is not a view (`42809`); no relation of the name is `42P01`, or a
/// notice under `IF EXISTS`.
fn analyze_alter_view_security(
    a: &ast::AlterViewSecurity,
    catalog: &dyn Catalog,
) -> Result<AlterViewSecurityPlan, Error> {
    let written = qualified_display_opt(a.schema.as_deref(), &a.name);
    let (schema, key) = view_statement_key(a.schema.clone(), a.name.clone(), catalog)?;
    enforce_system_catalog(&key, catalog)?;
    if select::view_filed_here(catalog, &key, &schema)? && catalog.lookup_view(&key)?.is_some() {
        return Ok(AlterViewSecurityPlan {
            key: Some(key),
            written,
            security_invoker: a.security_invoker,
        });
    }
    if lookup_table_ref(a.schema.as_deref(), &a.name, catalog)?.is_some() {
        return Err(Error::Coded {
            message: format!("\"{written}\" is not a view"),
            sqlstate: "42809",
        });
    }
    if a.if_exists {
        return Ok(AlterViewSecurityPlan {
            key: None,
            written,
            security_invoker: a.security_invoker,
        });
    }
    Err(Error::TableNotFound { name: written })
}

/// The materialized view a `COMMENT ON MATERIALIZED VIEW` names, found through its backing table
/// as a `SELECT` finds it; the executor tells a table of the name from it.
fn comment_matview_target(
    schema: Option<String>,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<CommentObject, Error> {
    enforce_system_catalog(name, catalog)?;
    let (schema, name) = if let Some(table) = lookup_table_ref(schema.as_deref(), name, catalog)? {
        let key = qualified_display(&table.schema, &table.name);
        (table.schema, key)
    } else {
        let schema = schema.unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned());
        let key = qualified_display(&schema, name);
        (schema, key)
    };
    Ok(CommentObject::MaterializedView { schema, name })
}

fn analyze_comment(c: ast::CommentOn, catalog: &dyn Catalog) -> Result<CommentPlan, Error> {
    let target = match c.target {
        ast::CommentTarget::Table { schema, table } => {
            let resolved = resolve_table(schema.as_deref(), &table, catalog)?;
            CommentObject::Table {
                schema: resolved.schema,
                table: resolved.name,
            }
        },
        ast::CommentTarget::Column {
            schema,
            table,
            column,
        } => {
            let resolved = resolve_table(schema.as_deref(), &table, catalog)?;
            if !resolved.columns.iter().any(|c| c.name == column) {
                return Err(Error::ColumnNotFound { table, column });
            }
            CommentObject::Column {
                schema: resolved.schema,
                table: resolved.name,
                column,
            }
        },
        ast::CommentTarget::Constraint {
            name,
            schema,
            table,
        } => {
            let resolved = resolve_table(schema.as_deref(), &table, catalog)?;
            CommentObject::Constraint {
                schema: resolved.schema,
                table: resolved.name,
                name,
            }
        },
        ast::CommentTarget::Trigger {
            name,
            schema,
            table,
        } => {
            let resolved = resolve_table(schema.as_deref(), &table, catalog)?;
            CommentObject::Trigger {
                schema: resolved.schema,
                table: resolved.name,
                name,
            }
        },
        ast::CommentTarget::Index { schema, name } => {
            enforce_system_catalog(&name, catalog)?;
            CommentObject::Index { schema, name }
        },
        ast::CommentTarget::Function(routine) => CommentObject::Function {
            key: comment_routine_key(ast::ObjectKind::Function, &routine, catalog)?,
            routine,
        },
        ast::CommentTarget::Procedure(routine) => CommentObject::Procedure {
            key: comment_routine_key(ast::ObjectKind::Procedure, &routine, catalog)?,
            routine,
        },
        ast::CommentTarget::View { schema, name } => {
            let (schema, key) = view_statement_key(schema, name, catalog)?;
            enforce_system_catalog(&key, catalog)?;
            // A key holding a dot may be another schema's view.
            if !select::view_filed_here(catalog, &key, &schema)? {
                return Err(Error::TableNotFound { name: key });
            }
            CommentObject::View { key }
        },
        ast::CommentTarget::MaterializedView { schema, name } => {
            comment_matview_target(schema, &name, catalog)?
        },
        ast::CommentTarget::Schema { name } => CommentObject::Schema { name },
        ast::CommentTarget::Sequence { schema, name } => {
            // Keyed exactly as CREATE / DROP SEQUENCE key it.
            let schema = schema.unwrap_or_else(|| catalog.current_schema());
            CommentObject::Sequence {
                key: qualified_display(&schema, &name),
                schema,
            }
        },
        ast::CommentTarget::Type { name } => CommentObject::Type {
            name: require_type_ref(catalog, &name)?,
        },
        ast::CommentTarget::Domain { name } => CommentObject::Domain {
            name: resolve_type_ref(catalog, &name)?.ok_or_else(|| {
                Error::ObjectNotFound(format!(
                    "domain {:?} does not exist",
                    type_ref_display(&name)
                ))
            })?,
        },
    };
    Ok(CommentPlan {
        target,
        comment: c.comment,
    })
}

// === Name resolution ======================================================

/// Name prefix every engine-internal system-catalog table shares.
///
/// Covers `nusadb_policies`, `nusadb_rls`, `nusadb_views`, `nusadb_matviews`, ... Public so
/// out-of-analyzer entry points (the wire COPY sub-protocol, which bypasses the analyzer) apply
/// the same namespace reservation.
pub const SYSTEM_TABLE_PREFIX: &str = "nusadb_";

/// Name prefix marking a *synthetic* type-bound `CHECK`.
///
/// It tags the desugared enforcement of a `VARCHAR(n)` length or a narrow-integer width — an
/// implementation detail (the bound is a property of the declared type, not a user constraint). Such
/// checks are still enforced on every write but hidden from constraint introspection
/// (`information_schema.table_constraints`).
pub const SYNTHETIC_TYPE_CHECK_PREFIX: &str = "nusadb_typeck_";

/// Refuse a function or procedure named like the exclusion-constraint marker (`42939`): a call of
/// it is that constraint's stored form.
/// The schema a `CREATE FUNCTION` / `CREATE PROCEDURE` creates its routine in: the one it names,
/// else the current schema. Creating there needs `CREATE` on it; a temporary schema holds no
/// routine.
fn routine_create_schema(schema: Option<&str>, catalog: &dyn Catalog) -> Result<String, Error> {
    let written = schema.is_some();
    let schema = schema.map_or_else(|| catalog.current_schema(), str::to_owned);
    // An unqualified name is created in the current schema only when the session may look it up:
    // a schema it holds no USAGE on is no schema selected to create in.
    if !written
        && schema != nusadb_core::PUBLIC_SCHEMA
        && !catalog.is_superuser()
        && !catalog.owns_object(ast::ObjectKind::Schema, &schema)?
        && !catalog.has_privilege(ast::ObjectKind::Schema, &schema, ast::Privilege::Usage)?
    {
        return Err(Error::Coded {
            message: "no schema has been selected to create in".to_owned(),
            sqlstate: "3F000",
        });
    }
    if schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Err(Error::Unsupported(
            "a function or procedure in a temporary schema".to_owned(),
        ));
    }
    dcl::require_schema_create(catalog, &schema)?;
    Ok(schema)
}

/// The key of the routine a `COMMENT ON FUNCTION | PROCEDURE` names: in the schema it names, or the
/// first of the name on the search path (the default schema's key when there is none, which the
/// executor reports missing).
fn comment_routine_key(
    kind: ast::ObjectKind,
    routine: &ast::RoutineRef,
    catalog: &dyn Catalog,
) -> Result<String, Error> {
    let schema = match (&routine.schema, kind) {
        (Some(schema), _) => Some(schema.clone()),
        (None, ast::ObjectKind::Procedure) => catalog
            .lookup_procedure(None, &routine.name)?
            .map(|found| found.schema),
        (None, _) => catalog
            .lookup_function(&routine.name)?
            .map(|found| found.schema),
    }
    .unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned());
    Ok(crate::executor::routine_key(&schema, &routine.name))
}

/// Resolve the routines a `DROP FUNCTION` / `DROP PROCEDURE` names: a qualified name keeps its
/// schema, an unqualified one takes the schema of the first routine of the name on the search path.
fn drop_targets(
    kind: ast::ObjectKind,
    routines: Vec<ast::RoutineRef>,
    catalog: &dyn Catalog,
) -> Result<Vec<crate::planner::RoutineTarget>, Error> {
    let mut out = Vec::with_capacity(routines.len());
    for routine in routines {
        let schema = match (&routine.schema, kind) {
            (Some(schema), _) => Some(schema.clone()),
            (None, ast::ObjectKind::Procedure) => catalog
                .lookup_procedure(None, &routine.name)?
                .map(|found| found.schema),
            (None, _) => catalog
                .lookup_function(&routine.name)?
                .map(|found| found.schema),
        };
        out.push(crate::planner::RoutineTarget {
            schema,
            written_schema: routine.schema,
            name: routine.name,
            arg_types: routine.arg_types,
            all_types: routine.all_types,
            out_written: routine.out_written,
        });
    }
    Ok(out)
}

fn refuse_reserved_routine_name(name: &str) -> Result<(), Error> {
    if crate::parser::is_reserved_name(name) {
        return Err(crate::parser::reserved_name_error(name));
    }
    Ok(())
}

/// Reserve the `nusadb_*` system-catalog namespace to superusers.
///
/// The RLS and view catalogs are ordinary engine tables, so without this guard any authenticated
/// user could read or rewrite them with plain SQL — e.g. `INSERT` a permissive policy into
/// `nusadb_policies`, `DELETE` the `nusadb_rls` toggle rows, or widen a policy with `UPDATE` —
/// silently disabling row-level security for every table (the system-catalog DML bypass).
/// Applied at every site a user statement resolves, creates, drops, or alters a
/// table by name (DML targets, `SELECT`/join bases, DDL, and view names, which back onto tables);
/// engine-internal accesses go through the catalog port / executor directly and are unaffected.
/// Superusers keep full access (introspection + administration escape hatch).
pub(super) fn enforce_system_catalog(name: &str, catalog: &dyn Catalog) -> Result<(), Error> {
    if name.starts_with(SYSTEM_TABLE_PREFIX) && !catalog.is_superuser() {
        return Err(Error::PermissionDenied(format!(
            "`{name}` is in the reserved system-catalog namespace (`{SYSTEM_TABLE_PREFIX}*`); \
             only a superuser may reference it"
        )));
    }
    Ok(())
}

/// Reserve `nusadb_*` index names to superusers, like relation names (see
/// [`enforce_system_catalog`]): the system catalogs' indexes share one list of index names with
/// every table's, and a catalog created later must find its index name free.
pub(super) fn enforce_system_index_name(name: &str, catalog: &dyn Catalog) -> Result<(), Error> {
    if name.starts_with(SYSTEM_TABLE_PREFIX) && !catalog.is_superuser() {
        return Err(Error::PermissionDenied(format!(
            "index name `{name}` is in the reserved system-catalog namespace \
             (`{SYSTEM_TABLE_PREFIX}*`); only a superuser may use it"
        )));
    }
    Ok(())
}

/// [`enforce_system_index_name`] for the name of a constraint backed by an index: a primary key,
/// a unique or an exclusion constraint. Any other constraint has no index.
pub(super) fn enforce_system_constraint_index(
    constraint: &ast::TableConstraint,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    match constraint {
        ast::TableConstraint::PrimaryKey { name, .. }
        | ast::TableConstraint::Unique { name, .. }
        | ast::TableConstraint::Exclusion { name, .. } => name
            .as_ref()
            .map_or(Ok(()), |name| enforce_system_index_name(name, catalog)),
        ast::TableConstraint::ForeignKey { .. } | ast::TableConstraint::Check { .. } => Ok(()),
    }
}

/// The output columns of the view `key` (named `view_name`), the row shape its `INSTEAD OF`
/// triggers see as `NEW` and `OLD`.
///
/// # Errors
/// The view does not resolve; propagates catalog errors.
pub(crate) fn view_output_schema(
    view_name: &str,
    key: &str,
    catalog: &dyn Catalog,
) -> Result<TableSchema, Error> {
    dml::view_output_schema(view_name, key, catalog)
}

/// The type key a type reference names, or `None` when it names no type. A reference is what the
/// parser keeps for a type name: `schema.name` names the type of that schema alone. A bare name in
/// a stored definition read under its record means the type of the schema it was bound to (the
/// default schema's when the record holds none of it); otherwise it is looked up through the
/// session's search path, the first schema holding a type of the name being the one meant (types
/// live in no temporary schema), and what it resolved to is recorded for a definition being made.
/// In a column default, a generated column or a trigger's `WHEN` being declared
/// ([`types_in_default_schema`]) a name the search path does not find is the default schema's.
///
/// # Errors
/// Propagates catalog errors.
pub(crate) fn resolve_type_ref(
    catalog: &dyn Catalog,
    reference: &str,
) -> Result<Option<String>, Error> {
    if let Some((schema, name)) = reference.split_once('.') {
        let key = qualified_display(schema, name);
        return Ok((catalog.type_schema(&key)?.as_deref() == Some(schema)).then_some(key));
    }
    let in_schema = |schema: &str| -> Result<Option<String>, Error> {
        let key = qualified_display(schema, reference);
        Ok((catalog.type_schema(&key)?.as_deref() == Some(schema)).then_some(key))
    };
    if let Some(schema) = catalog.bound_type(reference) {
        note_binding(|names| names.bind_type(reference, &schema));
        return in_schema(&schema);
    }
    for schema in catalog.search_path() {
        if let Some(key) = in_schema(&schema)? {
            note_binding(|names| names.bind_type(reference, &schema));
            return Ok(Some(key));
        }
    }
    if !in_routine_body() && TYPES_IN_DEFAULT_SCHEMA.with(std::cell::Cell::get) {
        return in_schema(nusadb_core::PUBLIC_SCHEMA);
    }
    Ok(None)
}

thread_local! {
    /// Whether a bare type name means the default schema's type ([`types_in_default_schema`]).
    static TYPES_IN_DEFAULT_SCHEMA: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with a bare type name the search path does not find meaning the default schema's type:
/// for an expression stored as text and analyzed where it is used with the default schema as its
/// only search path (a column default, a generated column, a trigger's `WHEN`). A name the search
/// path does find is the type it finds, and [`binding_stored_types`] writes it with its schema
/// into the stored text, so the expression reads it where it is used too. The body of a function
/// it calls is not affected.
pub(crate) fn types_in_default_schema<R>(f: impl FnOnce() -> R) -> R {
    /// Puts the flag back as it was, also when `f` unwinds.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            TYPES_IN_DEFAULT_SCHEMA.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(TYPES_IN_DEFAULT_SCHEMA.with(|cell| cell.replace(true)));
    f()
}

/// Run `analyze`, the analysis of the expression stored as the text `sql` (a column default, a
/// generated column or a trigger's `WHEN`) as its statement declares it ([`types_in_default_schema`]),
/// and return what it returned with the text to store: `sql` with each type it names by name alone
/// and found outside the default schema written with that schema (`'a'::app.mood`). The stored
/// expression is analyzed where it is used with the default schema as its search path, so it then
/// reads the type its declaration read.
///
/// # Errors
/// What `analyze` returns; `sql` does not tokenize.
pub(crate) fn binding_stored_types<T>(
    sql: &str,
    analyze: impl FnOnce() -> Result<T, Error>,
) -> Result<(T, String), Error> {
    binding_stored_names(sql, analyze).map(|(result, bound, _)| (result, bound))
}

/// [`binding_stored_types`], with the sequences the analysis found the text naming: each name it
/// bound and each sequence it noted by identity ([`NameBindings::sequences_only`]).
///
/// # Errors
/// What `analyze` returns; `sql` does not tokenize.
pub(crate) fn binding_stored_names<T>(
    sql: &str,
    analyze: impl FnOnce() -> Result<T, Error>,
) -> Result<(T, String, NameBindings), Error> {
    let (result, names) = recording_bindings(|| types_in_default_schema(analyze));
    let result = result?;
    let sequences = names.sequences_only();
    if !names.binds_types() {
        return Ok((result, sql.to_owned(), sequences));
    }
    let bound = crate::parser::rewrite_type_names(sql, &mut |name| {
        names.type_schema(name).map(str::to_owned)
    })?;
    Ok((result, bound, sequences))
}

/// The type reference that names the type filed under the key `key`, for a cast built from a
/// stored key: a default-schema key is qualified, so a dot in its name is not read as a schema's.
///
/// # Errors
/// Propagates catalog errors.
pub(crate) fn type_key_reference(catalog: &dyn Catalog, key: &str) -> Result<String, Error> {
    Ok(match catalog.type_schema(key)? {
        Some(schema) if schema == nusadb_core::PUBLIC_SCHEMA => {
            format!("{}.{key}", nusadb_core::PUBLIC_SCHEMA)
        },
        _ => key.to_owned(),
    })
}

/// [`resolve_type_ref`], refusing a reference that names no type (`42704`).
///
/// # Errors
/// `42704` when no type has the name; propagates catalog errors.
pub(crate) fn require_type_ref(catalog: &dyn Catalog, reference: &str) -> Result<String, Error> {
    resolve_type_ref(catalog, reference)?.ok_or_else(|| {
        Error::ObjectNotFound(format!(
            "type `{}` does not exist",
            type_ref_display(reference)
        ))
    })
}

/// A type reference as a message writes it: a `public.` qualifier the parser added to a bare name
/// holding a dot is left out.
pub(crate) fn type_ref_display(reference: &str) -> &str {
    reference
        .strip_prefix("public.")
        .filter(|rest| rest.contains('.'))
        .unwrap_or(reference)
}

/// The schema and the key of a type or domain a `CREATE` names: the schema it names, else the
/// session's current schema. Creating there needs `CREATE` on it (`42501`), and a temporary schema
/// holds no type (`0A000`); the executor checks that the schema exists.
///
/// # Errors
/// As above; propagates catalog errors.
pub(crate) fn type_create_key(
    catalog: &dyn Catalog,
    reference: &str,
) -> Result<(String, String), Error> {
    let (schema, name) = match reference.split_once('.') {
        Some((schema, name)) => (schema.to_owned(), name),
        None => (catalog.current_schema(), reference),
    };
    if schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
        return Err(Error::Unsupported(
            "a type or a domain in a temporary schema".to_owned(),
        ));
    }
    dcl::require_schema_create(catalog, &schema)?;
    let key = qualified_display(&schema, name);
    Ok((schema, key))
}

/// The name part of the catalog key `key` of an object of `schema`: the key itself in the default
/// schema, `key` less its `schema.` prefix in any other.
pub(crate) fn split_key_in<'a>(schema: &str, key: &'a str) -> &'a str {
    if schema == nusadb_core::PUBLIC_SCHEMA {
        return key;
    }
    key.strip_prefix(schema)
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(key)
}

/// A table reference for an error message — and the catalog key for inheritance/partition edges:
/// `schema.name` when qualified by a non-default schema, otherwise the bare name (so every key
/// recorded before namespaces existed, which is necessarily a `public` table, reads back unchanged).
pub(crate) fn qualified_display(schema: &str, name: &str) -> String {
    if schema == nusadb_core::PUBLIC_SCHEMA {
        name.to_owned()
    } else {
        format!("{schema}.{name}")
    }
}

/// The parts of a sequence name as the text of a `nextval` / `currval` / `setval` argument writes
/// it, split at the dots outside double quotes: a bare part as written, a quoted part as the text
/// between its quotes, with `""` read as one `"`. `None` when the text is no such name: an empty
/// part, an unclosed quote, or anything but a dot after a closing quote.
pub(crate) fn sequence_name_parts(text: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        let mut part = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next()? {
                    '"' if chars.next_if_eq(&'"').is_some() => part.push('"'),
                    '"' => break,
                    c => part.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|&c| c != '.') {
                if c == '"' {
                    return None;
                }
                part.push(c);
            }
        }
        if part.is_empty() {
            return None;
        }
        parts.push(part);
        match chars.next() {
            None => return Some(parts),
            Some('.') => {},
            Some(_) => return None,
        }
    }
}

/// `name` as a quoted identifier: in double quotes, each `"` in it doubled.
pub(crate) fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Split a [`qualified_display`] key back into `(schema, name)`: `app.t` → `(Some("app"), "t")`, a
/// bare name → `(None, name)` (the default `public` schema). The inverse holds only for identifiers
/// without a literal dot — the same trade-off every dotted catalog key in the engine makes.
pub(crate) fn split_qualified(key: &str) -> (Option<&str>, &str) {
    match key.split_once('.') {
        Some((schema, name)) => (Some(schema), name),
        None => (None, key),
    }
}

/// Like [`qualified_display`], for an optional qualifier: `schema.name` when explicitly qualified by
/// a non-default schema, otherwise the bare name.
pub(super) fn qualified_display_opt(schema: Option<&str>, name: &str) -> String {
    schema.map_or_else(|| name.to_owned(), |s| qualified_display(s, name))
}

/// Resolve a table reference to its schema, or `Ok(None)` if no such table exists. An explicit
/// qualifier resolves in exactly that schema; an unqualified name walks the session
/// [`search_path`](Catalog::search_path), taking the first schema that has it.
fn lookup_table_ref(
    schema: Option<&str>,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<Option<TableSchema>, Error> {
    // A data-modifying CTE's target may not be resolved anywhere but the CTE itself: the
    // outer query and siblings — including their subqueries, which resolve every base table through
    // here — must not observe the CTE's writes. The DML lifts its own target while it is analyzed, so
    // this fires only for an *outside* read. Reject loudly rather than return snapshot-divergent rows.
    if FORBIDDEN_DML_TARGETS.with(|m| m.borrow().get(name).is_some_and(|&c| c > 0)) {
        return Err(Error::Unsupported(format!(
            "table `{name}` is modified by a data-modifying CTE in this statement and cannot also be \
             read here (reference the CTE's RETURNING rows instead)"
        )));
    }
    let found = lookup_table_ref_unrecorded(schema, name, catalog)?;
    if let Some(table) = &found {
        RESOLVED_TABLES.with(|cell| {
            if let Some(resolved) = cell.borrow_mut().as_mut() {
                resolved.tables.push(ResolvedTable {
                    table: crate::planner::BoundTable {
                        id: table.id,
                        schema: table.schema.clone(),
                        name: table.name.clone(),
                    },
                    through_parent: resolving_through_parent(),
                    qualified: schema.is_some(),
                });
            }
        });
    }
    Ok(found)
}

/// The catalog key of the materialized view `REFRESH MATERIALIZED VIEW [schema.]name` names.
///
/// The name resolves as a `SELECT` resolves it: an explicit qualifier names that schema, and a bare
/// name the session's temporary table of that name, else the first schema of the search path
/// holding one, else a plain view. The relation found is handed on by its catalog key
/// (`schema.name`, bare in the default schema), and the executor tells a materialized view from a
/// plain table. One in a temporary schema is not a materialized view (`42809`), and a name that
/// resolves to nothing is `42P01`.
fn refreshed_view_key(
    schema: Option<&str>,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<String, Error> {
    let not_matview = |shown: &str| {
        Error::WrongObjectType(format!(
            "`{shown}` is not a materialized view (no stored definition to refresh)"
        ))
    };
    if let Some(table) = lookup_table_ref(schema, name, catalog)? {
        // A materialized view is filed under the key of its backing table; the executor tells a
        // plain table of the name from it.
        if table.schema.starts_with(crate::TEMP_SCHEMA_PREFIX) {
            return Err(not_matview(&qualified_display(&table.schema, &table.name)));
        }
        return Ok(qualified_display(&table.schema, &table.name));
    }
    if select::view_lookup_key(schema, name, catalog)?.is_some() {
        return Err(not_matview(&qualified_display_opt(schema, name)));
    }
    Err(Error::TableNotFound {
        name: qualified_display_opt(schema, name),
    })
}

/// Check a table a `VACUUM` names: it resolves as in `ANALYZE` (an explicit qualifier names that
/// schema, a bare name resolves through the search path), and each column its `ANALYZE` clause
/// names is one of its columns, named once. A name that resolves to a plain view is passed over
/// with a warning, as there is nothing to vacuum; one that resolves to nothing is `42P01`.
/// Reclamation itself is cluster-wide, so nothing else is taken from the table.
fn resolve_vacuumed_table(table: &ast::VacuumTable, catalog: &dyn Catalog) -> Result<(), Error> {
    enforce_system_catalog(&table.name, catalog)?;
    let Some(found) = lookup_table_ref(table.schema.as_deref(), &table.name, catalog)? else {
        let shown = qualified_display_opt(table.schema.as_deref(), &table.name);
        if select::view_lookup_key(table.schema.as_deref(), &table.name, catalog)?.is_some() {
            crate::notice::raise(
                crate::notice::Severity::Warning,
                "01000",
                format!("skipping \"{shown}\": only a table can be vacuumed"),
            );
            return Ok(());
        }
        return Err(Error::TableNotFound { name: shown });
    };
    let mut seen = HashSet::new();
    for column in &table.columns {
        if !seen.insert(column.as_str()) {
            return Err(Error::DuplicateColumn {
                name: column.clone(),
            });
        }
        find_column(&found.columns, column, &found.name)?;
    }
    Ok(())
}

/// Whether two drops of one `DROP` list drop the same object: the names they were given resolve to
/// it alike (`t`, `public.t` and `T` name one table where `t` resolves to `public`).
fn drops_the_same_object(a: &LogicalPlan, b: &LogicalPlan) -> bool {
    match (a, b) {
        (LogicalPlan::DropTable(a), LogicalPlan::DropTable(b)) => {
            a.schema == b.schema && a.table == b.table
        },
        (LogicalPlan::DropView(a), LogicalPlan::DropView(b)) => {
            a.schema == b.schema && a.name == b.name
        },
        (LogicalPlan::DropIndex(a), LogicalPlan::DropIndex(b)) => {
            a.schema == b.schema && a.name == b.name
        },
        (LogicalPlan::DropSequence(a), LogicalPlan::DropSequence(b)) => a.name == b.name,
        (LogicalPlan::DropSchema(a), LogicalPlan::DropSchema(b)) => a.name == b.name,
        _ => false,
    }
}

/// [`lookup_table_ref`] without noting the table for [`resolving_tables`].
fn lookup_table_ref_unrecorded(
    schema: Option<&str>,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<Option<TableSchema>, Error> {
    if let Some(s) = schema {
        return catalog.lookup_table_in(s, name);
    }
    // In a stored definition whose names are bound, the name means the relation of its schema
    // and nothing else.
    if let Some(s) = catalog.bound_relation(name) {
        note_binding(|names| names.bind_relation(name, &s));
        return catalog.lookup_table_in(&s, name);
    }
    let found = unqualified_table(name, catalog)?;
    if let Some(table) = &found {
        note_binding(|names| names.bind_relation(name, &table.schema));
    }
    Ok(found)
}

/// An unqualified table name resolved for the session: its own temporary table of that name, else
/// the first schema of the search path holding one.
pub(crate) fn unqualified_table(
    name: &str,
    catalog: &dyn Catalog,
) -> Result<Option<TableSchema>, Error> {
    // A temporary table shadows the search path: resolve the session's temp schema first, so `t`
    // finds the session's temp `t` before any durable `public.t`.
    if let Some(temp) = catalog.temp_schema()
        && let Some(table) = catalog.lookup_table_in(&temp, name)?
    {
        return Ok(Some(table));
    }
    // Walk the search path, taking the first schema that has the table.
    for s in catalog.search_path() {
        if let Some(table) = catalog.lookup_table_in(&s, name)? {
            return Ok(Some(table));
        }
    }
    Ok(None)
}

/// The schemas of the search path a routine made now keeps for its body: the session's path, with
/// `$user` read for the role making it, without any temporary schema, whose objects a routine body
/// never resolves to through its path.
fn routine_creation_path(catalog: &dyn Catalog) -> Vec<String> {
    let mut path: Vec<String> = Vec::new();
    for schema in catalog.search_path() {
        if !schema.starts_with(crate::TEMP_SCHEMA_PREFIX) && !path.contains(&schema) {
            path.push(schema);
        }
    }
    if path.is_empty() {
        path.push(nusadb_core::PUBLIC_SCHEMA.to_owned());
    }
    path
}

thread_local! {
    /// The bindings being recorded for the stored definition analyzed on this thread
    /// ([`recording_bindings`]), with how many nested definitions have paused the recording; `None`
    /// when nothing is recorded.
    static BINDINGS: std::cell::RefCell<Option<(NameBindings, usize)>> =
        const { std::cell::RefCell::new(None) };
}

/// What the unqualified names of a SQL function's body resolve to through `path` alone, and what
/// else its analysis found it reading (see [`expr::sql_function_body_bindings`]).
pub(crate) fn sql_function_body_bindings(
    name: &str,
    body: &str,
    param_names: &[String],
    param_types: &[Option<ColumnType>],
    path: &[String],
    catalog: &dyn Catalog,
) -> (NameBindings, BodyReads) {
    expr::sql_function_body_bindings(name, body, param_names, param_types, path, catalog)
}

/// Raise a notice, as the SQL function `function` is made, for each of its parameters whose name
/// `shadowed` lists: inside a subquery of the body a column of a table the body reads has that
/// name, and is read there instead of the parameter.
fn note_shadowed_parameters(
    function: &str,
    param_names: &[String],
    shadowed: &[expr::ShadowedParameter],
) {
    for expr::ShadowedParameter { name, qualifies } in shadowed {
        let position = param_names
            .iter()
            .position(|p| p == name)
            .map_or(0, |i| i + 1);
        // Where a relation or alias has the function's name, `function.name` reads it instead.
        let qualified = if *qualifies {
            format!(" or {function}.{name}")
        } else {
            String::new()
        };
        crate::notice::notice(format!(
            "in the body of function {function}(), \"{name}\" inside a subquery reads the column \
             of that name, not the parameter: write ${position}{qualified} to read the parameter, \
             or rename it"
        ));
    }
}

/// What the unqualified names of a NusaScript body, or a procedure's SQL statements, resolve to
/// through `path` alone, and what else its analysis found it reading (see
/// [`body_names::script_body_bindings`]).
pub(crate) fn script_body_bindings(
    body: &str,
    params: &[String],
    path: &[String],
    catalog: &dyn Catalog,
) -> (NameBindings, BodyReads) {
    body_names::script_body_bindings(body, params, path, catalog)
}

/// Analyze the action statement `stmt` of a trigger, its `NEW` and `OLD` read as `NULL` already,
/// in `body`, the routine body its names are recorded in, then resolve every relation it names,
/// whether or not the analysis reached it (see [`body_names`]).
pub(crate) fn analyze_action_in(mut stmt: ast::Statement, body: &dyn Catalog) {
    let vars: HashSet<String> = ["new", "old"].map(str::to_owned).into();
    let mut scrub = body_relations::Scrub::new(&vars, false);
    scrub.statement(&mut stmt);
    let rows = reads_rows(&stmt);
    let _ = reading_rows(rows, || crate::analyze(stmt, body));
    for (schema, name) in &scrub.relations {
        body_relations::touch(schema.as_deref(), name, body);
    }
}

/// The bindings recorded for a trigger action ([`analyze_action_in`]), and what it reads with what
/// it makes left out.
pub(crate) fn settled_action_bindings(
    bindings: NameBindings,
    reads: &mut BodyReads,
) -> NameBindings {
    body_names::settled(bindings, reads, &[])
}

/// Whether `stmt` reads or writes rows, or makes something over rows it reads (a query, `INSERT`,
/// `UPDATE`, `DELETE`, `MERGE`, `TRUNCATE`, `COPY` of a query, a view, a table made from a query,
/// like another or referencing another, a cursor, and an `EXPLAIN` or `PREPARE` of such a
/// statement): a name such a statement of a routine body finds nowhere is one the body reads,
/// unlike one a statement that makes or drops an object names.
pub(crate) fn reads_rows(stmt: &ast::Statement) -> bool {
    match stmt {
        ast::Statement::Explain(inner, _)
        | ast::Statement::Prepare {
            statement: inner, ..
        } => reads_rows(inner),
        ast::Statement::Batch(statements) => statements.iter().any(reads_rows),
        ast::Statement::Copy(copy) => copy.query.is_some(),
        ast::Statement::CreateTable(create) => {
            create.like_source.is_some()
                || create
                    .constraints
                    .iter()
                    .any(|c| matches!(c, ast::TableConstraint::ForeignKey { .. }))
        },
        _ => matches!(
            stmt,
            ast::Statement::Select(_)
                | ast::Statement::SetOperation(_)
                | ast::Statement::Insert(_)
                | ast::Statement::Update(_)
                | ast::Statement::Delete(_)
                | ast::Statement::Merge(_)
                | ast::Statement::CreateTableAs(_)
                | ast::Statement::CreateView(_)
                | ast::Statement::Truncate(_)
                | ast::Statement::RefreshMaterializedView { .. }
                | ast::Statement::LockTable { .. }
                | ast::Statement::DeclareCursor(_)
        ),
    }
}

/// What kind of object a routine body names, for [`BodyReads`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadKind {
    /// A table, view or materialized view.
    Relation,
    /// A sequence a `nextval`, `currval` or `setval` literal names.
    Sequence,
    /// A function it calls.
    Function,
    /// A user-defined type it names.
    Type,
    /// A procedure it calls.
    Procedure,
}

impl ReadKind {
    /// The word a message names an object of this kind with.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Relation => "table",
            Self::Sequence => "sequence",
            Self::Function => "function",
            Self::Type => "type",
            Self::Procedure => "procedure",
        }
    }

    /// The letter a routine record writes the kind as.
    #[must_use]
    pub const fn letter(self) -> char {
        match self {
            Self::Relation => 'r',
            Self::Sequence => 's',
            Self::Function => 'f',
            Self::Type => 't',
            Self::Procedure => 'p',
        }
    }

    /// The kind [`Self::letter`] wrote as `letter`.
    #[must_use]
    pub const fn from_letter(letter: char) -> Option<Self> {
        Some(match letter {
            'r' => Self::Relation,
            's' => Self::Sequence,
            'f' => Self::Function,
            't' => Self::Type,
            'p' => Self::Procedure,
            _ => return None,
        })
    }

    /// The kind of object its owner is recorded under.
    #[must_use]
    pub const fn object_kind(self) -> ast::ObjectKind {
        match self {
            Self::Relation => ast::ObjectKind::Table,
            Self::Sequence => ast::ObjectKind::Sequence,
            Self::Function => ast::ObjectKind::Function,
            Self::Type => ast::ObjectKind::Type,
            Self::Procedure => ast::ObjectKind::Procedure,
        }
    }

    /// The object `name` of `schema` of this kind as a message names it (`table app.flags`,
    /// `function app.helper()`).
    #[must_use]
    pub fn shown(self, schema: &str, name: &str) -> String {
        match self {
            Self::Function | Self::Procedure => format!("{} {schema}.{name}()", self.word()),
            _ => format!("{} {schema}.{name}", self.word()),
        }
    }
}

/// What the analysis of a routine body or a trigger's action found it naming, beside the
/// [`NameBindings`] of its unqualified names, while `recording_body_reads` runs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BodyReads {
    /// Every schema it named qualified, each once.
    pub schemas: Vec<String>,
    /// Each object a statement that reads or writes rows (see `reads_rows`) named with its schema,
    /// as `(kind, schema, name)`, each once.
    pub qualified: Vec<(ReadKind, String, String)>,
    /// Each unqualified name of such a statement that no schema of the path held, as
    /// `(kind, name)`, each once.
    pub unresolved: Vec<(ReadKind, String)>,
    /// Each object any statement reached, by a qualified name or through the path, that exists,
    /// as `(kind, schema, name)`, each once.
    pub found: Vec<(ReadKind, String, String)>,
}

impl BodyReads {
    /// Each object these reads name that is not bound yet, as a message names it (`table totals`,
    /// `table app.flags`, `function helper()`): an unqualified name no schema of the path held, or
    /// a qualified one of an object that did not exist. A temporary schema's object is left out.
    #[must_use]
    pub fn unbound(&self) -> Vec<String> {
        let shown = |kind: ReadKind, name: String| match kind {
            ReadKind::Function | ReadKind::Procedure => format!("{} {name}()", kind.word()),
            _ => format!("{} {name}", kind.word()),
        };
        let mut out: Vec<String> = self
            .unresolved
            .iter()
            .map(|(kind, name)| shown(*kind, name.clone()))
            .collect();
        for (kind, schema, name) in &self.qualified {
            if schema.starts_with(crate::TEMP_SCHEMA_PREFIX)
                || self.unresolved.iter().any(|(k, n)| k == kind && n == name)
                || self
                    .found
                    .iter()
                    .any(|(k, s, n)| k == kind && s == schema && n == name)
            {
                continue;
            }
            let entry = shown(*kind, format!("{schema}.{name}"));
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
        out
    }
}

thread_local! {
    /// What the routine body analyzed on this thread names so far ([`recording_body_reads`]).
    static BODY_READS: std::cell::RefCell<Option<BodyReads>> =
        const { std::cell::RefCell::new(None) };
    /// Whether the statement of the body analyzed now reads or writes rows ([`reads_rows`]).
    static ROW_STATEMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `work`, the analysis of a routine body or a trigger's action while its bindings are
/// recorded ([`recording_bindings`]), and return with its result what else it found the body
/// naming ([`BodyReads`]).
pub(crate) fn recording_body_reads<R>(work: impl FnOnce() -> R) -> (R, BodyReads) {
    /// Puts back what an enclosing call was recording, also when `work` unwinds.
    struct Restore(Option<BodyReads>, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            BODY_READS.with(|cell| {
                cell.replace(self.0.take());
            });
            ROW_STATEMENT.with(|cell| cell.set(self.1));
        }
    }
    let outer = BODY_READS.with(|cell| cell.replace(Some(BodyReads::default())));
    let restore = Restore(outer, ROW_STATEMENT.with(std::cell::Cell::get));
    let result = work();
    let reads = BODY_READS
        .with(|cell| cell.borrow().clone())
        .unwrap_or_default();
    drop(restore);
    (result, reads)
}

/// Run `work`, the analysis of one statement of a routine body, with [`BodyReads`] told whether it
/// reads or writes rows.
pub(crate) fn reading_rows<R>(rows: bool, work: impl FnOnce() -> R) -> R {
    let outer = ROW_STATEMENT.with(|cell| cell.replace(rows));
    let result = work();
    ROW_STATEMENT.with(|cell| cell.set(outer));
    result
}

/// Note for the routine body whose names are recorded that it names `schema` qualified.
pub(super) fn note_body_schema(schema: &str) {
    if !recording_bindings_now() {
        return;
    }
    BODY_READS.with(|cell| {
        if let Some(reads) = cell.borrow_mut().as_mut()
            && !reads.schemas.iter().any(|s| s == schema)
        {
            reads.schemas.push(schema.to_owned());
        }
    });
}

/// Note for the routine body whose names are recorded that it names the object `name` of `kind`
/// with its schema `schema`.
pub(super) fn note_body_object(kind: ReadKind, schema: &str, name: &str) {
    note_body_schema(schema);
    if !recording_bindings_now() || !ROW_STATEMENT.with(std::cell::Cell::get) {
        return;
    }
    BODY_READS.with(|cell| {
        if let Some(reads) = cell.borrow_mut().as_mut()
            && !reads
                .qualified
                .iter()
                .any(|(k, s, n)| *k == kind && s == schema && n == name)
        {
            reads
                .qualified
                .push((kind, schema.to_owned(), name.to_owned()));
        }
    });
}

/// Note for the routine body whose names are recorded that it reached the object `name` of `kind`
/// of `schema`, which exists.
pub(super) fn note_body_found(kind: ReadKind, schema: &str, name: &str) {
    if !recording_body_now() {
        return;
    }
    BODY_READS.with(|cell| {
        if let Some(reads) = cell.borrow_mut().as_mut()
            && !reads
                .found
                .iter()
                .any(|(k, s, n)| *k == kind && s == schema && n == name)
        {
            reads.found.push((kind, schema.to_owned(), name.to_owned()));
        }
    });
}

/// Note for the routine body whose names are recorded that no schema of its path holds the
/// unqualified `name` of `kind`.
pub(super) fn note_body_unresolved(kind: ReadKind, name: &str) {
    if !recording_bindings_now() || !ROW_STATEMENT.with(std::cell::Cell::get) {
        return;
    }
    BODY_READS.with(|cell| {
        if let Some(reads) = cell.borrow_mut().as_mut()
            && !reads
                .unresolved
                .iter()
                .any(|(k, n)| *k == kind && n == name)
        {
            reads.unresolved.push((kind, name.to_owned()));
        }
    });
}

/// Run `work` as the analysis of a routine body whose names `names` hold, over `inner` (see
/// [`view_path::in_routine_body_of`]).
pub(crate) fn in_routine_body_of<R>(
    inner: &dyn Catalog,
    names: &std::sync::Arc<RoutineNames>,
    temporary: Temporary,
    work: impl FnOnce(&dyn Catalog) -> R,
) -> R {
    view_path::in_routine_body_of(inner, names, temporary, work)
}

/// `error`, from a statement of the routine or trigger `label`, naming it when what failed to
/// resolve is an object its record binds a name to (see [`view_path::explain_dropped`]).
pub(crate) fn explain_dropped(
    error: Error,
    catalog: &dyn Catalog,
    names: &RoutineNames,
    label: &str,
) -> Error {
    view_path::explain_dropped(error, catalog, names, label)
}

/// Run `work`, the analysis of a stored definition being made, and return with its result what its
/// unqualified relation and sequence names resolved to ([`NameBindings`]). Names a nested
/// definition resolves (a view the body reads, a policy of a table it reads, a function it
/// calls) are that definition's own and are left out.
pub(crate) fn recording_bindings<R>(work: impl FnOnce() -> R) -> (R, NameBindings) {
    /// Puts back what an enclosing call was recording, also when `work` unwinds.
    struct Restore(Option<(NameBindings, usize)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BINDINGS.with(|cell| {
                cell.replace(self.0.take());
            });
        }
    }
    let restore = Restore(BINDINGS.with(|cell| cell.replace(Some((NameBindings::default(), 0)))));
    let result = work();
    let names = BINDINGS
        .with(|cell| cell.borrow().as_ref().map(|(names, _)| names.clone()))
        .unwrap_or_default();
    drop(restore);
    (result, names)
}

/// Keep what is analyzed until the returned guard drops out of the bindings and the routine calls
/// being recorded: it is another definition's (see [`recording_bindings`] and
/// [`recording_calls`]).
pub(super) fn pause_bindings() -> PausedBindings {
    BINDINGS.with(|cell| {
        if let Some((_, paused)) = cell.borrow_mut().as_mut() {
            *paused += 1;
        }
    });
    CALLS.with(|cell| {
        if let Some((_, paused)) = cell.borrow_mut().as_mut() {
            *paused += 1;
        }
    });
    PausedBindings
}

/// Resumes the recording [`pause_bindings`] paused.
pub(super) struct PausedBindings;

impl Drop for PausedBindings {
    fn drop(&mut self) {
        BINDINGS.with(|cell| {
            if let Some((_, paused)) = cell.borrow_mut().as_mut() {
                *paused = paused.saturating_sub(1);
            }
        });
        CALLS.with(|cell| {
            if let Some((_, paused)) = cell.borrow_mut().as_mut() {
                *paused = paused.saturating_sub(1);
            }
        });
    }
}

thread_local! {
    /// Whether the expression analyzed now is the text of a stored definition (a view, a policy, a
    /// materialized view's body, a trigger's `WHEN`), whose routine names were resolved when it was
    /// made, rather than text a statement or a routine body names routines in.
    static STORED_TEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `work` with [`in_stored_text`] answering `stored`, and put back what it answered before,
/// also when `work` unwinds. A stored definition's own text is not a routine body
/// ([`in_routine_body`]), wherever it is read from.
pub(crate) fn reading_stored_text<R>(stored: bool, work: impl FnOnce() -> R) -> R {
    /// Puts back the outer answer.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            STORED_TEXT.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(STORED_TEXT.with(|cell| cell.replace(stored)));
    if stored {
        protecting(true, || reading_routine_body(None, work))
    } else {
        work()
    }
}

thread_local! {
    /// Whether what is analyzed now decides something for a role other than the one running the
    /// statement ([`protected_context`]).
    static PROTECTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `work` inside a protected context when `on` is set (see [`protected_context`]); a context
/// already protected stays so, also when `on` is not.
pub(crate) fn protecting<R>(on: bool, work: impl FnOnce() -> R) -> R {
    /// Puts back the outer answer.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PROTECTED.with(|cell| cell.set(self.0));
        }
    }
    let outer = PROTECTED.with(std::cell::Cell::get);
    let _restore = Restore(outer);
    PROTECTED.with(|cell| cell.set(outer || on));
    work()
}

/// Whether the expression analyzed now is part of a stored definition that decides something for
/// whoever reads or writes through it (a view, a policy, a materialized view's body, a trigger's
/// `WHEN` or action), or of a routine body called from one. A function called there reads only the
/// temporary tables its own call makes, so that the caller's temporary tables cannot steer it; a
/// function the session calls itself reads them as any statement of the session does.
pub(crate) fn protected_context() -> bool {
    PROTECTED.with(std::cell::Cell::get)
}

thread_local! {
    /// The routine body whose names are analyzed now (see [`routine_body`]), `None` outside one.
    static ROUTINE_BODY: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// The last mark [`new_body_mark`] handed out on this thread.
    static BODY_MARKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A mark no routine body analyzed on this thread has had before, for the catalog that resolves
/// the names of the body about to be analyzed.
pub(crate) fn new_body_mark() -> u64 {
    BODY_MARKS.with(|marks| {
        let mark = marks.get().wrapping_add(1);
        marks.set(mark);
        mark
    })
}

/// Run `work` with [`routine_body`] answering `body`, and put back what it answered before, also
/// when `work` unwinds.
pub(crate) fn reading_routine_body<R>(body: Option<u64>, work: impl FnOnce() -> R) -> R {
    /// Puts back the outer answer.
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ROUTINE_BODY.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(ROUTINE_BODY.with(|cell| cell.replace(body)));
    work()
}

/// The mark of the routine body whose names are analyzed now, `None` when they are a statement's
/// or a stored definition's. A body resolves its names as they were when the routine was made
/// (see [`RoutineNames`]), through the catalog that carries its mark, wherever it is called from;
/// never through the search path or temporary schema of the session calling it, nor through the
/// names a stored definition that calls it was bound to. The arguments of a call are the
/// caller's text and keep the caller's names.
pub(crate) fn routine_body() -> Option<u64> {
    ROUTINE_BODY.with(std::cell::Cell::get)
}

/// Whether the names analyzed now are those of a routine body (see [`routine_body`]).
pub(crate) fn in_routine_body() -> bool {
    routine_body().is_some()
}

thread_local! {
    /// The texts being analyzed whose sequence calls no routine body runs as they are evaluated,
    /// innermost last, each with the [`routine_body`] its own names are analyzed under (see
    /// [`answering_for_sequences`]).
    static SEQUENCE_ANSWERERS: std::cell::RefCell<Vec<(Option<u64>, std::sync::Arc<RoutineNames>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `work`, the analysis of a text whose sequence calls are evaluated where no routine body
/// runs (the body of a SQL function inlined into its caller, a view's query, a policy's
/// predicate), with `names` (whose [`RoutineNames::of`] is the function, view or policy) answering
/// for a sequence the text names by a value it computes. Such a call is made to run under `names`
/// as a routine body's statement does: its name is resolved through their path, and the sequence
/// it finds is checked against their owner (see [`sequence_answerer`]).
pub(crate) fn answering_for_sequences<R>(
    names: std::sync::Arc<RoutineNames>,
    work: impl FnOnce() -> R,
) -> R {
    /// Takes the entry off again.
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            SEQUENCE_ANSWERERS.with(|answerers| {
                answerers.borrow_mut().pop();
            });
        }
    }
    SEQUENCE_ANSWERERS.with(|answerers| answerers.borrow_mut().push((routine_body(), names)));
    let _pop = Pop;
    work()
}

/// Who answers for a sequence named by a computed value in the text analyzed now (see
/// [`answering_for_sequences`]): the innermost such text whose names are the ones analyzed now.
/// `None` in a routine body whose statements run as its own (a NusaScript block, a SQL function
/// called once per row), and in a statement's own text.
pub(crate) fn sequence_answerer() -> Option<std::sync::Arc<RoutineNames>> {
    let body = routine_body();
    SEQUENCE_ANSWERERS.with(|answerers| {
        answerers
            .borrow()
            .iter()
            .rev()
            .find(|(at, _)| *at == body)
            .map(|(_, names)| std::sync::Arc::clone(names))
    })
}

/// Whether the expression analyzed now is a stored definition's own text (see
/// [`reading_stored_text`]): a routine it calls was looked up when it was made, so calling it needs
/// `EXECUTE` only, not `USAGE` on the routine's schema.
pub(super) fn in_stored_text() -> bool {
    STORED_TEXT.with(std::cell::Cell::get)
}

/// A routine a stored definition calls, as the analysis of the definition resolved the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoutineCall {
    /// The routine's schema.
    pub(crate) schema: String,
    /// The routine's name.
    pub(crate) name: String,
    /// The declared types of its parameters, `None` for each of a routine an earlier release made.
    pub(crate) param_types: Vec<Option<ColumnType>>,
    /// Whether the definition calls it by its name alone, without a schema: the name is bound to
    /// this routine's schema wherever the definition is read again.
    pub(crate) by_name: bool,
}

thread_local! {
    /// The routine calls being recorded for the stored definition analyzed on this thread
    /// ([`recording_calls`]), with how many nested definitions have paused the recording.
    static CALLS: std::cell::RefCell<Option<(Vec<RoutineCall>, usize)>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `work`, the analysis of a stored definition, and return with its result every routine its
/// own text calls, each once, as the analysis resolved it. The routines a nested definition calls
/// (a view the text reads, a policy of a table it reads, the body of a function it calls) are
/// that definition's own and are left out. What was recorded before `work` failed is returned
/// too.
pub(crate) fn recording_calls<R>(work: impl FnOnce() -> R) -> (R, Vec<RoutineCall>) {
    /// Puts back what an enclosing call was recording, also when `work` unwinds.
    struct Restore(Option<(Vec<RoutineCall>, usize)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CALLS.with(|cell| {
                cell.replace(self.0.take());
            });
        }
    }
    let restore = Restore(CALLS.with(|cell| cell.replace(Some((Vec::new(), 0)))));
    let result = work();
    let calls = CALLS
        .with(|cell| cell.borrow().as_ref().map(|(calls, _)| calls.clone()))
        .unwrap_or_default();
    drop(restore);
    (result, calls)
}

/// The text of a stored definition, and what it is analyzed over, for [`stored_calls`].
pub(crate) enum StoredText<'a> {
    /// A view's query, under the names it was bound to when it was made (`None` for a view made
    /// without a record, whose relation names resolve through the catalog's path and whose
    /// function names mean the default schema's functions).
    Query {
        /// The query.
        sql: &'a str,
        /// What its names were bound to.
        names: Option<NameBindings>,
    },
    /// A row-level security policy's `USING` or `WITH CHECK` predicate over its table, under the
    /// names it was bound to (`None`: every name in the default schema).
    Policy {
        /// The predicate.
        sql: &'a str,
        /// The table it filters.
        table: &'a TableSchema,
        /// What its names were bound to.
        names: Option<NameBindings>,
    },
    /// An expression over a table's columns: a `CHECK`, a generated column, an index key or
    /// predicate.
    TableExpr {
        /// The expression.
        sql: &'a str,
        /// The table.
        table: &'a TableSchema,
    },
    /// An expression over no column: a column default.
    Expr {
        /// The expression.
        sql: &'a str,
    },
    /// A domain's `CHECK`, over `VALUE` of the domain's base type.
    ValueExpr {
        /// The predicate.
        sql: &'a str,
        /// The base type.
        ty: ColumnType,
    },
}

/// Analyze the text of a stored definition the way it is analyzed where it is used, and return the
/// sequences it names by a name known now, whatever the spelling: each unqualified name bound, and
/// each sequence with its identity ([`NameBindings::sequences_only`]). `None` when the text does
/// not analyze.
pub(crate) fn stored_sequences(
    text: StoredText<'_>,
    catalog: &dyn Catalog,
) -> Option<NameBindings> {
    let ((outcome, _), names) =
        recording_bindings(|| reading_stored_text(true, || stored_calls(text, catalog)));
    outcome.ok().map(|()| names.sequences_only())
}

/// Analyze the text of a stored definition the way it is analyzed where it is used, and return
/// with the outcome every routine its own text calls (see [`recording_calls`]).
pub(crate) fn stored_calls(
    text: StoredText<'_>,
    catalog: &dyn Catalog,
) -> (Result<(), Error>, Vec<RoutineCall>) {
    recording_calls(|| match text {
        StoredText::Query { sql, names } => {
            let ast::Statement::Select(sel) = crate::parse(sql)? else {
                return Err(Error::Internal("a view's text is not a query".to_owned()));
            };
            analyze_select(
                sel,
                &view_path::Bound::new(catalog, names.unwrap_or_default()),
            )
            .map(drop)
        },
        StoredText::Policy { sql, table, names } => {
            let expr = crate::parser::parse_expression(sql)?;
            let bound = names.map_or_else(
                || view_path::Bound::in_default_schema(catalog),
                |names| view_path::Bound::new(catalog, names),
            );
            analyze_predicate(Some(expr), &single_table_scope(table), &bound).map(drop)
        },
        StoredText::TableExpr { sql, table } => {
            let expr = crate::parser::parse_expression(sql)?;
            analyze_expr(&expr, &single_table_scope(table), catalog, None).map(drop)
        },
        StoredText::Expr { sql } => {
            let expr = crate::parser::parse_expression(sql)?;
            analyze_expr(&expr, &[], catalog, None).map(drop)
        },
        StoredText::ValueExpr { sql, ty } => {
            let expr = crate::parser::parse_expression(sql)?;
            let value = ScopedColumn {
                table: None,
                qualifier: String::new(),
                def: ColumnDef {
                    name: "value".to_owned(),
                    ty,
                    nullable: true,
                },
                qualified_only: false,
                composite_type: None,
                enum_type: None,
                select_granted: true,
                whole_row_rank: IN_SCOPE_ORDER,
                view: None,
            };
            analyze_expr(&expr, &[value], catalog, None).map(drop)
        },
    })
}

/// Whether the routine calls of a stored definition are being recorded on this thread now.
pub(super) fn recording_calls_now() -> bool {
    CALLS.with(|cell| matches!(cell.borrow().as_ref(), Some((_, 0))))
}

/// Record that the definition being analyzed calls the function `name` of `func.schema`, by its
/// name alone when `by_name`.
pub(super) fn note_call(name: &str, func: &FunctionDef, by_name: bool) {
    CALLS.with(|cell| {
        if let Some((calls, 0)) = cell.borrow_mut().as_mut() {
            if let Some(known) = calls
                .iter_mut()
                .find(|c| c.schema == func.schema && c.name == name)
            {
                known.by_name |= by_name;
            } else {
                calls.push(RoutineCall {
                    schema: func.schema.clone(),
                    name: name.to_owned(),
                    param_types: func.param_types.clone(),
                    by_name,
                });
            }
        }
    });
}

/// Whether the bindings of a definition being made are being recorded on this thread now.
pub(super) fn recording_bindings_now() -> bool {
    BINDINGS.with(|cell| matches!(cell.borrow().as_ref(), Some((_, 0))))
}

/// Whether a definition being made notes, now, the sequences its names find: its bindings are
/// being recorded, outside a routine body.
pub(crate) fn noting_sequences_now() -> bool {
    recording_bindings_now() && !in_routine_body()
}

/// Whether the names of a routine body or a trigger's action are being recorded now, as it is made
/// or as this release first opens a database an earlier release made it in, rather than those of a
/// definition a running body makes.
pub(super) fn recording_body_now() -> bool {
    recording_bindings_now() && BODY_READS.with(|cell| cell.borrow().is_some())
}

/// Record a binding of the definition being made, if one is being recorded and not paused.
pub(super) fn note_binding(note: impl FnOnce(&mut NameBindings)) {
    BINDINGS.with(|cell| {
        if let Some((names, 0)) = cell.borrow_mut().as_mut() {
            note(names);
        }
    });
}

/// A table a table reference resolved to while [`resolving_tables`] ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedTable {
    /// The table.
    pub table: crate::planner::BoundTable,
    /// Whether it was reached as an inheritance descendant of a table the query read, rather
    /// than named.
    pub through_parent: bool,
    /// Whether the reference named the table's schema.
    pub qualified: bool,
}

/// What the relation references of a query resolved to while [`resolving_tables`] ran.
#[derive(Debug, Default, Clone)]
pub(crate) struct Resolved {
    /// The tables, in the order resolved.
    pub tables: Vec<ResolvedTable>,
    /// The plain views, in the order resolved, each with whether its reference named its schema.
    pub views: Vec<(crate::planner::BoundView, bool)>,
    /// The definition of each plain view as it was read to resolve the reference, by catalog key.
    pub view_bodies: Vec<(String, String)>,
}

impl Resolved {
    fn extend(&mut self, other: Self) {
        self.tables.extend(other.tables);
        self.views.extend(other.views);
        self.view_bodies.extend(other.view_bodies);
    }
}

/// Note that a relation reference resolved to the plain view `name` of `schema`, whose definition
/// read `definition`, for [`resolving_tables`]; `qualified` when the reference named the schema.
pub(super) fn note_resolved_view(schema: &str, name: &str, qualified: bool, definition: &str) {
    RESOLVED_TABLES.with(|cell| {
        if let Some(resolved) = cell.borrow_mut().as_mut() {
            let view = crate::planner::BoundView {
                schema: schema.to_owned(),
                name: name.to_owned(),
            };
            resolved
                .view_bodies
                .push((view.key(), definition.to_owned()));
            resolved.views.push((view, qualified));
        }
    });
}

thread_local! {
    /// The relations table references resolved to while [`resolving_tables`] runs on this thread,
    /// or `None` when nothing asks.
    static RESOLVED_TABLES: std::cell::RefCell<Option<Resolved>> =
        const { std::cell::RefCell::new(None) };

    /// How many inheritance expansions are being analyzed on this thread.
    static THROUGH_PARENT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether a table reference resolved now is a branch of an inheritance expansion: a descendant
/// the query reaches through its parent, not a table it names.
pub(crate) fn resolving_through_parent() -> bool {
    THROUGH_PARENT.with(|depth| depth.get() > 0)
}

/// Run `work` as the analysis of an inheritance expansion's branches (see
/// [`resolving_through_parent`]).
pub(super) fn through_parent<R>(work: impl FnOnce() -> R) -> R {
    /// Leaves the expansion, also when `work` unwinds.
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            THROUGH_PARENT.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }
    THROUGH_PARENT.with(|depth| depth.set(depth.get().saturating_add(1)));
    let _leave = Leave;
    work()
}

/// Run `work`, returning with its result every relation a table reference resolved to while it
/// ran: the tables named in a query, in a subquery, and in the body of a view it reads, the
/// descendants an inheritance parent among them was expanded into, and the plain views read.
pub(crate) fn resolving_tables<R>(work: impl FnOnce() -> R) -> (R, Resolved) {
    /// Puts back what an enclosing call was collecting, with this call's relations added to it,
    /// also when `work` unwinds.
    struct Restore(Option<Resolved>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RESOLVED_TABLES.with(|cell| {
                let inner = cell.replace(self.0.take());
                if let (Some(inner), Some(outer)) = (inner, cell.borrow_mut().as_mut()) {
                    outer.extend(inner);
                }
            });
        }
    }
    let restore = Restore(RESOLVED_TABLES.with(|cell| cell.replace(Some(Resolved::default()))));
    let result = work();
    let resolved = RESOLVED_TABLES.with(|cell| cell.borrow().clone().unwrap_or_default());
    drop(restore);
    (result, resolved)
}

/// The result columns of plain views, each as a name and the type of the expression computing it,
/// by the view's key (`schema.name`, or the bare name in `public`).
pub(crate) type InlinedViews = std::collections::HashMap<String, Vec<(String, ColumnType)>>;

thread_local! {
    /// The plain views inlined while [`collecting_inlined_views`] runs on this thread, or `None`
    /// when nothing asks.
    static INLINED_VIEWS: std::cell::RefCell<Option<InlinedViews>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `work`, returning with its result the result columns of every plain view its analysis
/// inlined: the views a query reads, and the views their bodies read, at any depth.
pub(crate) fn collecting_inlined_views<R>(work: impl FnOnce() -> R) -> (R, InlinedViews) {
    /// Puts back what an enclosing call was collecting, also when `work` unwinds.
    struct Restore(Option<InlinedViews>);
    impl Drop for Restore {
        fn drop(&mut self) {
            INLINED_VIEWS.with(|cell| cell.replace(self.0.take()));
        }
    }
    let restore = Restore(INLINED_VIEWS.with(|cell| cell.replace(Some(InlinedViews::new()))));
    let result = work();
    let inlined = INLINED_VIEWS.with(|cell| cell.borrow_mut().take().unwrap_or_default());
    drop(restore);
    (result, inlined)
}

/// Note that the plain view `key` was inlined with the result columns of `schema`, for
/// [`collecting_inlined_views`].
pub(super) fn note_inlined_view(key: &str, schema: &TableSchema) {
    INLINED_VIEWS.with(|cell| {
        if let Some(inlined) = cell.borrow_mut().as_mut() {
            inlined.entry(key.to_owned()).or_insert_with(|| {
                schema
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), c.ty))
                    .collect()
            });
        }
    });
}

/// Refuse a materialized view whose body reads one of the session's temporary tables.
///
/// The view is permanent and readable by every role granted it, so rows it took from a temporary
/// table would outlive the session and reach other sessions; and an incrementally maintained one
/// would keep following a table no other session can see.
///
/// # Errors
/// `0A000` when one of `tables` lies in the session's temporary schema `temp`.
pub(crate) fn refuse_temporary_in_materialized_view(
    tables: &[ResolvedTable],
    temp: Option<&str>,
) -> Result<(), Error> {
    let Some(temp) = temp else {
        return Ok(());
    };
    if tables.iter().any(|resolved| resolved.table.schema == temp) {
        return Err(Error::Coded {
            message: "materialized views must not use temporary tables or views".to_owned(),
            sqlstate: "0A000",
        });
    }
    Ok(())
}

// A data-modifying CTE's target table, while it is forbidden, is keyed by folded name to a positive
// count (so overlapping forbids and the per-DML "lift my own target" nest correctly). Resolving such
// a table anywhere other than the data-modifying CTE itself would diverge from the statement-snapshot
// semantics (the outer query must not see the CTE's writes), so it is rejected.
thread_local! {
    static FORBIDDEN_DML_TARGETS: std::cell::RefCell<std::collections::HashMap<String, usize>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Forbid resolving each `names` table for the guard's lifetime; the count is restored on
/// drop, so nested/overlapping forbids compose.
#[must_use]
pub(super) fn forbid_dml_targets(names: &[String]) -> ForbidGuard {
    FORBIDDEN_DML_TARGETS.with(|m| {
        let mut m = m.borrow_mut();
        for n in names {
            *m.entry(n.clone()).or_insert(0) += 1;
        }
    });
    ForbidGuard {
        names: names.to_vec(),
    }
}

/// Temporarily *lift* the forbid on `name` for the guard's lifetime — the one table a data-modifying
/// CTE is itself allowed to resolve (it is the modification target). Restored on drop.
#[must_use]
pub(super) fn allow_dml_target(name: &str) -> Option<AllowGuard> {
    let lifted = FORBIDDEN_DML_TARGETS.with(|m| {
        let mut m = m.borrow_mut();
        if let Some(c) = m.get_mut(name)
            && *c > 0
        {
            *c -= 1;
            return true;
        }
        false
    });
    lifted.then(|| AllowGuard {
        name: name.to_owned(),
    })
}

/// Restores the forbid counts for [`forbid_dml_targets`] on drop.
pub(super) struct ForbidGuard {
    names: Vec<String>,
}
impl Drop for ForbidGuard {
    fn drop(&mut self) {
        FORBIDDEN_DML_TARGETS.with(|m| {
            let mut m = m.borrow_mut();
            for n in &self.names {
                if let Some(c) = m.get_mut(n) {
                    *c -= 1;
                    if *c == 0 {
                        m.remove(n);
                    }
                }
            }
        });
    }
}

/// Re-applies the forbid lifted by [`allow_dml_target`] on drop.
pub(super) struct AllowGuard {
    name: String,
}
impl Drop for AllowGuard {
    fn drop(&mut self) {
        FORBIDDEN_DML_TARGETS.with(|m| {
            *m.borrow_mut().entry(self.name.clone()).or_insert(0) += 1;
        });
    }
}

/// The namespace a policy statement's table resolves into.
///
/// Deliberately the same lookup `analyze_create_policy` uses, so the two cannot answer differently:
/// an explicit qualifier names that schema; an unqualified name finds the session's temporary
/// table of the name first, then the `search_path`, as any reference to a table is resolved.
/// `absent_is_ok` keeps `DROP POLICY IF EXISTS` a no-op on a table that does not exist.
fn policy_target_schema(
    schema: Option<&str>,
    table: &str,
    absent_is_ok: bool,
    catalog: &dyn Catalog,
) -> Result<String, Error> {
    match lookup_table_ref(schema, table, catalog)? {
        Some(found) => Ok(found.schema),
        None if absent_is_ok => Ok(schema
            .unwrap_or(nusadb_core::engine::PUBLIC_SCHEMA)
            .to_owned()),
        None => Err(Error::TableNotFound {
            name: qualified_display_opt(schema, table),
        }),
    }
}

/// The namespace a trigger statement's table resolves into.
///
/// `DROP`/`ALTER TRIGGER` must look for the row where `CREATE TRIGGER` filed it, and that is not
/// the default namespace: `analyze_create_trigger` resolves through `lookup_table_ref`, which
/// probes the session temp schema and then the search path. Assuming `public` here made a trigger
/// on any other namespace undroppable, and pointed the drop at a same-named table's trigger
/// instead — the same cross-namespace confusion the schema column exists to end, reintroduced from
/// the other side.
///
/// An explicit qualifier names that schema, for the table as for the view.
///
/// `absent_is_ok` keeps `DROP TRIGGER IF EXISTS` a no-op on a table that does not exist.
fn trigger_target_schema(
    schema: Option<&str>,
    table: &str,
    absent_is_ok: bool,
    catalog: &dyn Catalog,
) -> Result<String, Error> {
    if let Some(found) = lookup_table_ref(schema, table, catalog)? {
        return Ok(found.schema);
    }
    // The target may be a VIEW (an INSTEAD OF trigger's home); its stored key is
    // schema-qualified for a non-public schema, bare for public.
    if let Some(key) = select::view_lookup_key(schema, table, catalog)? {
        return Ok(crate::analyzer::split_qualified(&key)
            .0
            .unwrap_or(nusadb_core::engine::PUBLIC_SCHEMA)
            .to_owned());
    }
    if absent_is_ok {
        Ok(schema
            .unwrap_or(nusadb_core::engine::PUBLIC_SCHEMA)
            .to_owned())
    } else {
        Err(Error::TableNotFound {
            name: qualified_display_opt(schema, table),
        })
    }
}

/// Resolve a table reference `(schema, name)` to its schema, erroring if absent. An explicit
/// qualifier resolves in that schema; an unqualified name walks the session search path.
fn resolve_table(
    schema: Option<&str>,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<TableSchema, Error> {
    enforce_system_catalog(name, catalog)?;
    let table = lookup_table_ref(schema, name, catalog)?.ok_or_else(|| Error::TableNotFound {
        name: qualified_display_opt(schema, name),
    })?;
    // The namespace the table actually resolved into, not the one that was asked for: an
    // unqualified name walks the search path, and the marker belongs to wherever it landed.
    enforce_table_rls(&table.schema, name, catalog)?;
    Ok(table)
}

/// Fail closed when a non-superuser touches a base table with row-level security enabled.
///
/// Until policy-based access lands, an RLS-enabled table is superuser-only: refusing is the
/// safe choice — never silently return every row to a user the policy would restrict. The check
/// short-circuits on [`Catalog::is_superuser`] first, so a superuser session never pays for the RLS
/// lookup, and so a catalog with no roles, which answers as a superuser, is unaffected. Applied at
/// every base-table resolution site (DML targets via [`resolve_table`], and the `SELECT` `FROM`
/// base).
pub(super) fn enforce_table_rls(
    schema: &str,
    name: &str,
    catalog: &dyn Catalog,
) -> Result<(), Error> {
    if !catalog.is_superuser() && catalog.rls_enabled(schema, name)? {
        return Err(Error::Unsupported(format!(
            "row-level security is enabled on `{name}`; this access is not yet supported under RLS \
             (only single-table reads are policy-filtered), so it is allowed only for a superuser"
        )));
    }
    Ok(())
}

/// Validate a `CREATE POLICY` against its table and produce the plan to persist it. The table
/// must exist; each of `USING` / `WITH CHECK` (when present) must type-check as a boolean predicate
/// over the table's columns — caught here so a malformed policy is rejected at creation, not silently
/// stored.
fn analyze_create_policy(
    cp: ast::CreatePolicy,
    catalog: &dyn Catalog,
) -> Result<LogicalPlan, Error> {
    // The list is stored joined by commas: a name holding one would read as two.
    for role in &cp.roles {
        crate::rbac::refuse_comma_in_role_name(role)?;
    }
    let table = lookup_table_ref(cp.schema.as_deref(), &cp.table, catalog)?.ok_or_else(|| {
        Error::TableNotFound {
            name: qualified_display_opt(cp.schema.as_deref(), &cp.table),
        }
    })?;
    require_policy_admin(catalog, &table, "create a row-level-security policy on")?;
    let roles = policy_role_list(cp.roles);
    let scope = single_table_scope(&table);
    // The names the predicates read are bound to what they resolve to now.
    let (analyzed, bindings) = recording_bindings(|| {
        for predicate in [cp.using.as_deref(), cp.check.as_deref()]
            .into_iter()
            .flatten()
        {
            let expr = crate::parser::parse_expression(predicate)?;
            // `analyze_predicate` type-checks the expression as boolean against the table's columns.
            analyze_predicate(Some(expr), &scope, catalog)?;
        }
        Ok::<(), Error>(())
    });
    analyzed?;
    Ok(LogicalPlan::CreatePolicy(CreatePolicyPlan {
        schema: table.schema,
        name: cp.name,
        table: table.name,
        replace: false,
        permissive: cp.permissive,
        command: cp.command,
        roles,
        roles_named: true,
        using: cp.using,
        check: cp.check,
        bindings,
    }))
}

/// The role list a policy stores for the roles its `TO` clause names. `PUBLIC` is every role, so a
/// list that names it is stored as the empty list (which means `PUBLIC`), and any other role named
/// beside it is dropped with a warning, as it adds nothing.
fn policy_role_list(roles: Vec<String>) -> Vec<String> {
    if !roles.iter().any(|r| r == ast::PUBLIC_GRANTEE) {
        return roles;
    }
    if roles.iter().any(|r| r != ast::PUBLIC_GRANTEE) {
        crate::notice::raise_notice(crate::notice::Notice {
            severity: crate::notice::Severity::Warning,
            code: "01000".to_owned(),
            message: "ignoring specified roles other than PUBLIC".to_owned(),
            detail: None,
            hint: Some("All roles are members of the PUBLIC role.".to_owned()),
        });
    }
    Vec::new()
}

/// Validate an `ALTER POLICY` against its table and produce a (replacing) [`CreatePolicyPlan`].
///
/// The policy must already exist on the table; the omitted clauses (`TO` / `USING` / `WITH CHECK`)
/// are filled from the existing definition, and the kind (permissive/restrictive) and command are
/// preserved (they cannot be altered). Any new `USING` / `WITH CHECK` must type-check as a boolean
/// over the table's columns. Lowered to a row replacement so it reuses the `CreatePolicy` path.
fn analyze_alter_policy(ap: ast::AlterPolicy, catalog: &dyn Catalog) -> Result<LogicalPlan, Error> {
    for role in ap.roles.iter().flatten() {
        crate::rbac::refuse_comma_in_role_name(role)?;
    }
    let table = lookup_table_ref(ap.schema.as_deref(), &ap.table, catalog)?.ok_or_else(|| {
        Error::TableNotFound {
            name: qualified_display_opt(ap.schema.as_deref(), &ap.table),
        }
    })?;
    require_policy_admin(catalog, &table, "alter a row-level-security policy on")?;
    let existing = catalog
        .lookup_policies(&table.schema, &table.name)?
        .into_iter()
        .find(|p| p.name == ap.name)
        .ok_or_else(|| {
            Error::ObjectNotFound(format!(
                "policy `{}` does not exist on `{}`",
                ap.name, table.name
            ))
        })?;

    // A clause the statement keeps keeps the names it was bound to; a new one binds its names to
    // what they resolve to now.
    let kept = catalog.lookup_policy_bindings(&table.schema, &table.name, &existing)?;
    let kept_catalog = kept.map_or_else(
        || view_path::Bound::in_default_schema(catalog),
        |names| view_path::Bound::new(catalog, names),
    );
    // Omitted clauses keep the existing policy's parts; a `Some` replaces them.
    let roles_named = ap.roles.is_some();
    let roles = ap.roles.map_or(existing.roles, policy_role_list);
    let using_is_new = ap.using.is_some();
    let check_is_new = ap.check.is_some();
    let using = ap.using.or(existing.using);
    let check = ap.check.or(existing.check);

    let scope = single_table_scope(&table);
    let (analyzed, bindings) = recording_bindings(|| {
        for (predicate, is_new) in [
            (using.as_deref(), using_is_new),
            (check.as_deref(), check_is_new),
        ] {
            let Some(predicate) = predicate else {
                continue;
            };
            let expr = crate::parser::parse_expression(predicate)?;
            let under: &dyn Catalog = if is_new { catalog } else { &kept_catalog };
            analyze_predicate(Some(expr), &scope, under)?;
        }
        Ok::<(), Error>(())
    });
    analyzed?;
    Ok(LogicalPlan::CreatePolicy(CreatePolicyPlan {
        schema: table.schema,
        name: ap.name,
        table: table.name,
        replace: true,
        permissive: existing.permissive,
        command: existing.command,
        roles,
        roles_named,
        using,
        check,
        bindings,
    }))
}

/// Reserve a policy statement on `table` to its owner (a member of the owning role) or a
/// superuser, like the rest of the table's DDL.
///
/// A role the policies bind is never the owner of a table that is not forced (the owner reads
/// past them), and only the owner can force it, so no role the policies hold can lift them.
fn require_policy_admin(
    catalog: &dyn Catalog,
    table: &nusadb_core::TableSchema,
    action: &str,
) -> Result<(), Error> {
    if catalog.is_superuser() {
        return Ok(());
    }
    let object = format!("{}.{}", table.schema, table.name);
    if catalog.owns_object(ast::ObjectKind::Table, &object)? {
        return Ok(());
    }
    Err(Error::PermissionDenied(format!(
        "must be the owner of table `{object}` to {action} it"
    )))
}

fn find_column<'a>(
    columns: &'a [ColumnDef],
    name: &str,
    table: &str,
) -> Result<(usize, &'a ColumnDef), Error> {
    columns
        .iter()
        .enumerate()
        .find(|(_, column)| column.name == name)
        .ok_or_else(|| Error::ColumnNotFound {
            table: table.to_owned(),
            column: name.to_owned(),
        })
}

/// One column visible in a `SELECT`'s scope, tagged with the table name or
/// alias that owns it. The column's position in the scope slice is its ordinal
/// in the (possibly joined) row the executor produces.
#[derive(Clone)]
pub(crate) struct ScopedColumn {
    /// Owning table name or alias (the qualifier in `table.column`).
    qualifier: String,
    /// The column definition.
    def: ColumnDef,
    /// When `true`, the column is reachable only through its qualifier (`excluded.col` / `right.col`),
    /// never as a bare `col`, and is omitted from `SELECT *`. Two uses: the `EXCLUDED` pseudo-relation
    /// of `ON CONFLICT DO UPDATE`, whose names mirror the target table's so a bare reference
    /// must resolve to the target row; and the right side's copy of a `USING`/`NATURAL` join column,
    /// which is merged into one output column reached via the left side.
    /// `false` for an ordinary table/CTE column.
    qualified_only: bool,
    /// When the column is of a user-defined composite type, its type name (from the per-column
    /// composite catalog); `None` otherwise. This is what lets `(col).field` and a composite
    /// comparison recognise a composite column whose physical type is `TEXT`. Populated only for
    /// base-table columns in a `SELECT` scope; a derived column (CTE, projection) is never composite.
    composite_type: Option<String>,
    /// When the column is of a user-defined enum type, its type name (from the per-column enum
    /// catalog); `None` otherwise. Lets a comparison coerce a text literal to the column's enum type
    /// and reject comparing two different enum types. Populated only for base-table columns in a
    /// `SELECT` scope, like [`Self::composite_type`].
    enum_type: Option<String>,
    /// Whether the session may `SELECT` this column: `true` unless it is a base-table column the
    /// session may read only through a column-scoped grant that this specific column lacks. Referencing
    /// a `false` column (or expanding it via `*`) is a permission error. `true` for every derived
    /// column (CTE, projection, `VALUES`) and whenever the session holds table-wide SELECT.
    select_granted: bool,
    /// This column's place in a reference to its whole relation (`*`, `t.*`, `row_to_json(t)`), see
    /// [`whole_row_columns`]: the reference takes the columns by this rank, ties in scope order, and
    /// leaves out a column ranked `None`. Every column ranks [`IN_SCOPE_ORDER`] except those of a
    /// write's target reached through a parent, whose whole row is the parent's.
    whole_row_rank: Option<usize>,
    /// The table the column is a column of, for a base table's column in a `SELECT` scope; `None`
    /// for a derived column (CTE, view, subquery, projection). What [`recording_reads`] records.
    table: Option<nusadb_core::TableId>,
    /// The catalog key of the plain view the column is an output column of, for a view read as a
    /// `FROM` source; `None` otherwise. What [`recording_reads`] records of a view.
    view: Option<String>,
}

/// What a stored definition's own text reads, as its analysis resolves it (see
/// [`recording_reads`]).
#[derive(Debug, Default, Clone)]
pub(crate) struct DefinitionReads {
    /// The tables it reads, by id.
    pub tables: std::collections::HashSet<nusadb_core::TableId>,
    /// The plain views it reads, by catalog key.
    pub views: std::collections::HashSet<String>,
    /// The columns of those tables it reads, by table id and name: named, taken by `*` or a whole
    /// row, or compared by a `USING` / `NATURAL` join.
    pub columns: std::collections::HashSet<(nusadb_core::TableId, String)>,
    /// The output columns of those views it reads, by view catalog key and column name, read the
    /// same ways.
    pub view_columns: std::collections::HashSet<(String, String)>,
}

thread_local! {
    /// The roles the relations analyzed now answer to, innermost last: an entry is pushed for each
    /// plain view whose body is being analyzed, holding its owner for a view that runs with its
    /// owner's rights and `None` (the session) for one that runs with its reader's.
    static VIEW_ROLES: std::cell::RefCell<Vec<Option<String>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The role the relations analyzed now are read or written as, when it is not the session's.
///
/// It is the owner of the view whose body is being analyzed (see [`Catalog::view_definer`]), whose
/// privileges and row-level security then decide. `None` means the session's own. The body of a SQL
/// function inlined into a view is the function's, run as whoever calls it, so it answers to the
/// session; so does a definition analyzed only for what it reads.
#[must_use]
pub fn view_role() -> Option<String> {
    if in_routine_body() || DEFINITION_READS.with(|r| r.borrow().is_some()) {
        return None;
    }
    VIEW_ROLES.with(|roles| roles.borrow().last().cloned().flatten())
}

/// Run `work` with the relations it analyzes answering to `role` ([`view_role`]), and put back
/// the role before, also when `work` unwinds.
pub(crate) fn answering_to<R>(role: Option<String>, work: impl FnOnce() -> R) -> R {
    /// Takes the entry off again.
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            VIEW_ROLES.with(|roles| {
                roles.borrow_mut().pop();
            });
        }
    }
    VIEW_ROLES.with(|roles| roles.borrow_mut().push(role));
    let _pop = Pop;
    work()
}

thread_local! {
    /// What the definition being analyzed under [`recording_reads`] reads so far.
    static DEFINITION_READS: std::cell::RefCell<Option<DefinitionReads>> =
        const { std::cell::RefCell::new(None) };
    /// How many views are being inlined into it: what their bodies read is theirs, not its own.
    static READS_PAUSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Run `analyze` (the analysis of a stored definition) recording what the definition's own text
/// reads: the tables and plain views it names, and the columns of the tables. What a view it reads
/// reads is that view's, and is not recorded.
pub(crate) fn recording_reads<T>(analyze: impl FnOnce() -> T) -> (T, DefinitionReads) {
    let outer = DEFINITION_READS.with(|r| r.replace(Some(DefinitionReads::default())));
    let paused = READS_PAUSED.with(|p| p.replace(0));
    let result = analyze();
    READS_PAUSED.with(|p| p.set(paused));
    let reads = DEFINITION_READS
        .with(|r| r.replace(outer))
        .unwrap_or_default();
    (result, reads)
}

/// Add to what the definition being recorded reads, unless a view's body is being inlined.
fn note_read(note: impl FnOnce(&mut DefinitionReads)) {
    if READS_PAUSED.with(std::cell::Cell::get) != 0 {
        return;
    }
    DEFINITION_READS.with(|r| {
        if let Some(reads) = r.borrow_mut().as_mut() {
            note(reads);
        }
    });
}

/// Note that the definition being recorded reads `col`.
fn note_column_read(col: &ScopedColumn) {
    if let Some(view) = &col.view {
        note_read(|reads| {
            reads
                .view_columns
                .insert((view.clone(), col.def.name.clone()));
        });
    } else if let Some(table) = col.table {
        note_read(|reads| {
            reads.columns.insert((table, col.def.name.clone()));
        });
    }
}

/// Note that the definition being recorded reads the plain view `key`, and stop recording until
/// the returned guard drops: what the view's body reads is the view's.
pub(super) fn inlining_view(key: &str) -> PausedReads {
    note_read(|reads| {
        reads.views.insert(key.to_owned());
    });
    READS_PAUSED.with(|p| p.set(p.get() + 1));
    PausedReads
}

/// Resumes the recording [`inlining_view`] paused.
pub(super) struct PausedReads;

impl Drop for PausedReads {
    fn drop(&mut self) {
        READS_PAUSED.with(|p| p.set(p.get().saturating_sub(1)));
    }
}

/// The [`ScopedColumn::whole_row_rank`] of a column a whole-row reference takes in scope order.
const IN_SCOPE_ORDER: Option<usize> = Some(0);

/// The columns a reference to a whole relation reads, as `(ordinal, column)`: those `of_relation`
/// picks out, in the order the relation gives them. Such a reference names no column for
/// [`resolve_scoped`] to check, so every form of it comes through here, where each column it would
/// expand needs SELECT.
fn whole_row_columns(
    scope: &[ScopedColumn],
    of_relation: impl Fn(&ScopedColumn) -> bool,
) -> Result<Vec<(usize, &ScopedColumn)>, Error> {
    let mut columns = Vec::with_capacity(scope.len());
    for (ordinal, col) in scope.iter().enumerate() {
        if !of_relation(col) {
            continue;
        }
        let Some(rank) = col.whole_row_rank else {
            continue;
        };
        if !col.select_granted {
            return Err(Error::PermissionDenied(format!(
                "SELECT on column `{}` of table `{}`",
                col.def.name, col.qualifier
            )));
        }
        note_column_read(col);
        columns.push((rank, ordinal, col));
    }
    columns.sort_by_key(|&(rank, ..)| rank);
    Ok(columns
        .into_iter()
        .map(|(_, ordinal, col)| (ordinal, col))
        .collect())
}

/// Build a base-table `SELECT` scope, enriching each column with its user-defined composite type
/// name (from the per-column composite catalog) so `(col).field` and composite comparisons can
/// recognise a composite column whose physical type is `TEXT`. A non-composite column carries
/// `None`. Used for the `FROM` base and each joined table of a `SELECT`.
///
/// `gate_columns` applies the per-column SELECT check: `true` for a real base table (whose read the
/// caller has already admitted with [`dcl::require_read_access`]), `false` for an inlined relation
/// (a view, CTE, or `information_schema` view), whose column reads were authorized when its body was
/// analyzed — re-gating them against a grant on the *view* object would wrongly deny a role that may
/// read the base table but was never granted the view itself.
pub(crate) fn base_scope(
    table: &TableSchema,
    qualifier: &str,
    catalog: &dyn Catalog,
    gate_columns: bool,
) -> Result<Vec<ScopedColumn>, Error> {
    let select_grants = if gate_columns {
        column_select_grants(table, catalog)?
    } else {
        vec![true; table.columns.len()]
    };
    note_read(|reads| {
        reads.tables.insert(table.id);
    });
    let mut out = Vec::with_capacity(table.columns.len());
    for (def, select_granted) in table.columns.iter().zip(select_grants) {
        let composite_type =
            catalog.lookup_composite_column(&table.schema, &table.name, &def.name)?;
        // An enum column's physical type is `Enum` (not `TEXT`), but the type name lives in the
        // per-column enum catalog; carry it so a comparison can coerce a text literal to this enum.
        let enum_type = if def.ty == ColumnType::Enum {
            catalog.lookup_enum_column(&table.schema, &table.name, &def.name)?
        } else {
            None
        };
        out.push(ScopedColumn {
            qualifier: qualifier.to_owned(),
            def: def.clone(),
            qualified_only: false,
            composite_type,
            enum_type,
            select_granted,
            whole_row_rank: IN_SCOPE_ORDER,
            view: None,
            table: Some(table.id),
        });
    }
    Ok(out)
}

/// Per-column SELECT reachability for a base table, parallel to `table.columns`: `true` for every
/// column when the session holds table-wide SELECT (or owns it / is a superuser), otherwise the
/// per-column column-scoped SELECT grant. The common full-access path pays a single table check.
fn column_select_grants(table: &TableSchema, catalog: &dyn Catalog) -> Result<Vec<bool>, Error> {
    let object = format!("{}.{}", table.schema, table.name);
    if catalog.is_superuser()
        || catalog.has_privilege(
            crate::ast::ObjectKind::Table,
            &object,
            crate::ast::Privilege::Select,
        )?
    {
        return Ok(vec![true; table.columns.len()]);
    }
    table
        .columns
        .iter()
        .map(|c| catalog.has_column_privilege(&object, &c.name, crate::ast::Privilege::Select))
        .collect()
}

/// The target's columns, which lead `scope`, under the name `qualifier`: how a definition stored
/// apart from the statement (a policy, a view's filter) sees the target, which goes by whatever
/// name the statement gave it.
pub(crate) fn target_named(
    scope: &[ScopedColumn],
    width: usize,
    qualifier: &str,
) -> Vec<ScopedColumn> {
    scope
        .iter()
        .take(width)
        .cloned()
        .map(|col| ScopedColumn {
            qualifier: qualifier.to_owned(),
            ..col
        })
        .collect()
}

/// The scope of a single table, its columns qualified by `qualifier` (the table's name or an
/// alias): a write's target and its RETURNING, and the secondary table of `UPDATE ... FROM` /
/// `DELETE ... USING` / `MERGE`, where the same table may appear under an alias.
pub(crate) fn scope_of_aliased(table: &TableSchema, qualifier: &str) -> Vec<ScopedColumn> {
    table
        .columns
        .iter()
        .map(|def| ScopedColumn {
            table: None,
            qualifier: qualifier.to_owned(),
            def: def.clone(),
            qualified_only: false,
            // The `SELECT` scope builder enriches base-table columns with their composite type; this
            // DML-target builder has no catalog, so composite field access there is not resolved.
            composite_type: None,
            enum_type: None,
            // The caller decides what the session may read of a write's target: it gates this scope
            // (see `gate_target_scope`) unless the statement needs SELECT on the whole table.
            select_granted: true,
            whole_row_rank: IN_SCOPE_ORDER,
            view: None,
        })
        .collect()
}

/// The user-defined composite type name recorded for the column reference `qualifier.name` in
/// `scope`, or `None` if the column is not composite (or does not resolve here). Best-effort: the
/// authoritative column resolution ([`resolve_scoped`]) reports ambiguity / not-found; this only
/// reads the composite tag once the caller has (or will) resolve the column normally.
pub(super) fn scoped_composite_type(
    scope: &[ScopedColumn],
    qualifier: Option<&str>,
    name: &str,
) -> Option<String> {
    scope.iter().find_map(|col| {
        if col.def.name != name {
            return None;
        }
        if qualifier.is_some_and(|q| col.qualifier != q) {
            return None;
        }
        if qualifier.is_none() && col.qualified_only {
            return None;
        }
        col.composite_type.clone()
    })
}

/// The declared length `n` of column `qualifier.name` when it is a `CHAR(n)` (blank-padded) column,
/// or `None` otherwise. `CHAR(n)` normalizes to `TEXT` for expression typing ([`expr_type`]), so a
/// caller that needs the blank-padded width (e.g. `octet_length`) reads it from the raw scope here.
pub(super) fn scoped_char_len(
    scope: &[ScopedColumn],
    qualifier: Option<&str>,
    name: &str,
) -> Option<u32> {
    scope.iter().find_map(|col| {
        if col.def.name != name {
            return None;
        }
        if qualifier.is_some_and(|q| col.qualifier != q) {
            return None;
        }
        if qualifier.is_none() && col.qualified_only {
            return None;
        }
        match col.def.ty {
            ColumnType::Char(n) => Some(n),
            _ => None,
        }
    })
}

/// The user-defined enum type name recorded for the column reference `qualifier.name` in `scope`, or
/// `None` if the column is not an enum (or does not resolve here). Best-effort, like
/// [`scoped_composite_type`].
pub(super) fn scoped_enum_type(
    scope: &[ScopedColumn],
    qualifier: Option<&str>,
    name: &str,
) -> Option<String> {
    scope.iter().find_map(|col| {
        if col.def.name != name {
            return None;
        }
        if qualifier.is_some_and(|q| col.qualifier != q) {
            return None;
        }
        if qualifier.is_none() && col.qualified_only {
            return None;
        }
        col.enum_type.clone()
    })
}

/// Resolve a column reference against `scope`, returning its row ordinal and
/// type. `qualifier = None` matches across all tables (more than one match is
/// ambiguous); `Some(q)` restricts to columns owned by table/alias `q`.
fn resolve_scoped(
    scope: &[ScopedColumn],
    qualifier: Option<&str>,
    name: &str,
) -> Result<(usize, ColumnType), Error> {
    let mut found: Option<(usize, ColumnType)> = None;
    for (index, col) in scope.iter().enumerate() {
        if col.def.name != name {
            continue;
        }
        if qualifier.is_some_and(|q| col.qualifier != q) {
            continue;
        }
        // An `EXCLUDED` column is invisible to a bare (unqualified) reference.
        if qualifier.is_none() && col.qualified_only {
            continue;
        }
        if found.is_some() {
            return Err(Error::AmbiguousColumn(format!(
                "ambiguous column reference `{name}`; qualify it with a table name"
            )));
        }
        // Column-scoped SELECT: a base-table column the session may not read (no table-wide SELECT
        // and no column grant on this column) is a permission error, not a silently-dropped column.
        if !col.select_granted {
            return Err(Error::PermissionDenied(format!(
                "SELECT on column `{name}` of table `{}`",
                col.qualifier
            )));
        }
        // A column *reference* carries its expression type: `VARCHAR(n)`/`CHAR(n)` behave as `TEXT`
        // (the declared length is catalog metadata only), but the integer widths are kept so a
        // `BIGINT` column is not falsely bounded at int4 and a `SMALLINT`/`INT` column enforces its
        // range in arithmetic.
        note_column_read(col);
        found = Some((index, expr_type(col.def.ty)));
    }
    found.ok_or_else(|| Error::ColumnNotFound {
        table: qualifier
            .map(str::to_owned)
            .or_else(|| scope.first().map(|c| c.qualifier.clone()))
            .unwrap_or_default(),
        column: name.to_owned(),
    })
}

thread_local! {
    /// Stack of enclosing-query scopes while analyzing a correlated subquery body. The top
    /// frame is the immediately enclosing query; a column that misses the subquery's own scope is
    /// resolved against these, innermost-first, yielding a [`TypedExprKind::OuterColumn`].
    static OUTER_SCOPES: std::cell::RefCell<Vec<Vec<ScopedColumn>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// How many of [`OUTER_SCOPES`]' bottom frames are hidden from resolution — see
    /// [`hide_outer_scopes`]. Frames pushed *after* the barrier stay visible, so a subquery nested
    /// inside the hidden construct still correlates to its own enclosing rows.
    static OUTER_BARRIER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Hide every enclosing scope for the duration of the returned guard: a construct analyzed within
/// it may not reference the enclosing query, and one that tries is refused by name.
///
/// Taken for a `VALUES` list and for a set operation. **This is a deliberate narrowing of the
/// accepted surface, not a limit of the executor** — an `OuterColumn` is read at evaluation time
/// against whatever outer row is bound, so these constructs do evaluate correctly whenever their
/// subplan is re-run per outer row (a `LATERAL` dependent join always re-runs; a plain subquery
/// re-runs when a correlated reference is detected in some *other* slot).
///
/// The reason for the narrowing is the case where nothing else in the subquery is correlated:
/// `plan_has_outer_column` does not inspect a plan's `values`/`set_op_source`, so it reports the
/// subquery independent, the plan is evaluated once, and the reference reads NULL — one answer
/// reused for every outer row. Refusing the reference here removes that wrong answer at the single
/// point where an outer reference is *made*, which cannot drift the way a per-slot walker does.
///
/// The cost, accepted knowingly: shapes that correlate through a `VALUES`/set operation **and**
/// are re-run for some other reason answered correctly before and are refused now — `LATERAL
/// (SELECT … FROM (VALUES (outer.col)) v)` among them. Teaching `plan_has_outer_column` to walk
/// those two slots would instead make every shape correct; that is the alternative to revisit if
/// the refusal proves too blunt.
#[must_use]
fn hide_outer_scopes() -> OuterBarrierGuard {
    let depth = OUTER_SCOPES.with(|stack| stack.borrow().len());
    OuterBarrierGuard(OUTER_BARRIER.replace(depth))
}

/// Restores the previous barrier depth on drop.
struct OuterBarrierGuard(usize);

impl Drop for OuterBarrierGuard {
    fn drop(&mut self) {
        OUTER_BARRIER.set(self.0);
    }
}

/// Push `scope` as the enclosing scope for the duration of the returned guard, so a subquery body
/// analyzed within it can resolve correlated references to `scope`'s columns.
#[must_use]
fn push_outer_scope(scope: &[ScopedColumn]) -> OuterScopeGuard {
    OUTER_SCOPES.with(|stack| stack.borrow_mut().push(scope.to_vec()));
    OuterScopeGuard
}

/// Pops the enclosing scope pushed by [`push_outer_scope`] on drop.
struct OuterScopeGuard;

impl Drop for OuterScopeGuard {
    fn drop(&mut self) {
        OUTER_SCOPES.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

thread_local! {
    /// The scopes a name being analyzed may not read, by their place: a frame of [`OUTER_SCOPES`]
    /// by its index, the scope being analyzed by the index one past the top (see
    /// [`HiddenScopes`]).
    static HIDDEN_SCOPES: std::cell::RefCell<Vec<HiddenScopes>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Scopes hidden from the names being analyzed: those at the places `places`, while at least
/// `from_depth` enclosing scopes are pushed.
///
/// The body of an inlined SQL function reads only its own tables and its parameters: inside a
/// subquery of the body the scopes of the query that calls it are hidden ([`body_scopes_hidden`]).
/// An argument of the call is read where the call is, so while one put in a subquery of the body is
/// analyzed the scopes of the body are hidden instead ([`argument_scopes_hidden`]).
#[derive(Debug, Clone)]
pub(crate) struct HiddenScopes {
    places: std::ops::Range<usize>,
    from_depth: usize,
}

/// How many enclosing scopes are pushed: the place of the scope being analyzed.
pub(super) fn scope_depth() -> usize {
    OUTER_SCOPES.with(|stack| stack.borrow().len())
}

/// The scopes hidden here, as they stay hidden for what is analyzed in their place anywhere.
pub(super) fn hidden_scopes_here() -> Vec<HiddenScopes> {
    let depth = scope_depth();
    HIDDEN_SCOPES.with(|hidden| {
        hidden
            .borrow()
            .iter()
            .filter(|rule| depth >= rule.from_depth)
            .map(|rule| HiddenScopes {
                places: rule.places.clone(),
                from_depth: 0,
            })
            .collect()
    })
}

/// What the body of a SQL function inlined here may not read, besides what is hidden here: inside
/// its subqueries, the scope it is called in and every scope enclosing that one.
pub(super) fn body_scopes_hidden() -> Vec<HiddenScopes> {
    let depth = scope_depth();
    let mut hidden = hidden_scopes_here();
    hidden.push(HiddenScopes {
        places: 0..depth + 1,
        from_depth: depth + 1,
    });
    hidden
}

/// What an argument of a call made with `site` hidden at the place `call_depth` may not read when
/// it is analyzed here: what was hidden at the call, and every scope from the one the call is in
/// up to here.
pub(super) fn argument_scopes_hidden(
    site: &[HiddenScopes],
    call_depth: usize,
) -> Vec<HiddenScopes> {
    let mut hidden = site.to_vec();
    let depth = scope_depth();
    if depth > call_depth {
        hidden.push(HiddenScopes {
            places: call_depth + 1..depth + 1,
            from_depth: 0,
        });
    }
    hidden
}

/// Every scope enclosing this place hidden: what a SQL function body run on its own reads none of.
pub(crate) fn enclosing_scopes_hidden() -> Vec<HiddenScopes> {
    vec![HiddenScopes {
        places: 0..scope_depth(),
        from_depth: 0,
    }]
}

/// Run `analyze` with `hidden` the scopes hidden from its names and `params` the parameters a
/// name falls back to, then put back those before.
pub(crate) fn with_body_names<T>(
    hidden: Vec<HiddenScopes>,
    params: Option<std::rc::Rc<BodyParams>>,
    analyze: impl FnOnce() -> T,
) -> T {
    /// Puts back the scopes hidden and the parameters before, also on an error or unwind.
    struct Restore(Vec<HiddenScopes>, Option<std::rc::Rc<BodyParams>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HIDDEN_SCOPES.with(|hidden| *hidden.borrow_mut() = std::mem::take(&mut self.0));
            BODY_PARAMS.with(|params| *params.borrow_mut() = self.1.take());
        }
    }
    let _restore = Restore(
        HIDDEN_SCOPES.with(|current| current.replace(hidden)),
        BODY_PARAMS.with(|current| current.replace(params)),
    );
    analyze()
}

/// The parameters of a SQL function body, as a name inside a subquery of the body that no column
/// of the body's tables answers falls back to them: a column wins over a parameter of the same
/// name there (outside its subqueries a body has no table, and its names were replaced already).
#[derive(Debug)]
pub(crate) struct BodyParams {
    function: String,
    names: Vec<String>,
    args: Vec<ast::Expr>,
    depth: usize,
    outer: Option<std::rc::Rc<Self>>,
}

impl BodyParams {
    /// The parameters `names` with the arguments `args` of the body of the function `function`
    /// analyzed here, called where the parameters `outer` were the ones in force.
    pub(crate) fn here(
        function: &str,
        names: &[String],
        args: Vec<ast::Expr>,
        outer: Option<std::rc::Rc<Self>>,
    ) -> std::rc::Rc<Self> {
        std::rc::Rc::new(Self {
            function: function.to_owned(),
            names: names.to_vec(),
            args,
            depth: scope_depth(),
            outer,
        })
    }
}

thread_local! {
    /// The parameters of the SQL function body whose names are being analyzed, if any (see
    /// [`BodyParams`]).
    static BODY_PARAMS: std::cell::RefCell<Option<std::rc::Rc<BodyParams>>> =
        const { std::cell::RefCell::new(None) };
}

/// The parameters in force here, to analyze an argument of a call made here with.
pub(crate) fn body_params_here() -> Option<std::rc::Rc<BodyParams>> {
    BODY_PARAMS.with(|params| params.borrow().clone())
}

/// The argument a name `name` that no column answers stands for here: a parameter of the body
/// whose subquery is being analyzed. At the top of a body the names are those of where it is
/// called, so the parameters of that place are the ones looked at.
pub(super) fn body_parameter(name: &str) -> Option<ast::Expr> {
    answering_params(|here| {
        let index = here.names.iter().position(|p| p == name)?;
        here.args.get(index).cloned()
    })
}

/// Apply `answer` to the parameters of the body whose subquery is being analyzed here, if any.
fn answering_params<T>(answer: impl FnOnce(&BodyParams) -> Option<T>) -> Option<T> {
    let depth = scope_depth();
    let current = body_params_here();
    let mut params = current.as_deref();
    while let Some(here) = params {
        if depth > here.depth {
            return answer(here);
        }
        params = here.outer.as_deref();
    }
    None
}

/// The argument of the parameter `table.column` names inside a subquery of a SQL function body:
/// `table` is the function's name, `column` one of its parameters, and no relation or alias of
/// that name is in scope here (a relation wins, as a column wins over an unqualified name).
pub(super) fn qualified_body_parameter(
    scope: &[ScopedColumn],
    table: &str,
    column: &str,
) -> Option<ast::Expr> {
    if relation_in_scope(scope, table) {
        return None;
    }
    answering_params(|here| {
        if here.function != table {
            return None;
        }
        let index = here.names.iter().position(|p| p == column)?;
        here.args.get(index).cloned()
    })
}

/// Whether a relation or alias `qualifier` is visible here, in `scope` or an enclosing scope that
/// is not hidden.
fn relation_in_scope(scope: &[ScopedColumn], qualifier: &str) -> bool {
    let here = scope_depth();
    let names = |columns: &[ScopedColumn]| columns.iter().any(|c| c.qualifier == qualifier);
    if !scope_is_hidden(here, here) && names(scope) {
        return true;
    }
    OUTER_SCOPES.with(|stack| {
        stack
            .borrow()
            .iter()
            .enumerate()
            .any(|(depth, frame)| !scope_is_hidden(depth, here) && names(frame))
    })
}

/// The function whose parameter `name` a column took the place of, if that parameter belongs to
/// the body that is not itself inlined into another being analyzed: the body of a function being
/// made, not of one it calls.
pub(super) fn outermost_body_function(name: &str) -> Option<String> {
    answering_params(|here| {
        (here.outer.is_none() && here.names.iter().any(|p| p == name))
            .then(|| here.function.clone())
    })
}

/// Whether the scope at `place` is hidden from the name being analyzed.
fn scope_is_hidden(place: usize, depth: usize) -> bool {
    HIDDEN_SCOPES.with(|hidden| {
        hidden
            .borrow()
            .iter()
            .any(|rule| depth >= rule.from_depth && rule.places.contains(&place))
    })
}

/// The error for a column `name` that only a hidden scope has (see [`HiddenScopes`]).
fn hidden_column(name: &str) -> Error {
    Error::UndefinedColumn(format!(
        "column \"{name}\" is not visible here: the body of a SQL function reads only its \
         parameters and the tables it names, and an argument only the query that calls it"
    ))
}

/// Resolve a column reference against the local `scope` first, then — for a correlated subquery
/// — against the enclosing scopes pushed by [`push_outer_scope`]. A local hit is a
/// [`TypedExprKind::Column`]; an enclosing hit is a [`TypedExprKind::OuterColumn`] tagged with how
/// many levels out it resolved. A local *ambiguity* is an error even if an outer scope would match
/// (the nearest scope wins, and within it the reference must be unambiguous).
fn resolve_scoped_or_outer(
    scope: &[ScopedColumn],
    qualifier: Option<&str>,
    name: &str,
) -> Result<(TypedExprKind, ColumnType), Error> {
    let here = scope_depth();
    let local = if scope_is_hidden(here, here) {
        Err(Error::ColumnNotFound {
            table: qualifier.map(str::to_owned).unwrap_or_default(),
            column: name.to_owned(),
        })
    } else {
        resolve_scoped(scope, qualifier, name)
    };
    match local {
        Ok((ordinal, ty)) => Ok((TypedExprKind::Column(ordinal), ty)),
        Err(not_found @ Error::ColumnNotFound { .. }) => OUTER_SCOPES.with(|stack| {
            let stack = stack.borrow();
            let barrier = OUTER_BARRIER.get();
            let mut hidden_hit = false;
            for (depth, frame) in stack.iter().enumerate().rev() {
                if scope_is_hidden(depth, here) {
                    hidden_hit |= resolve_scoped(frame, qualifier, name).is_ok();
                    continue;
                }
                let (ordinal, ty) = match resolve_scoped(frame, qualifier, name) {
                    Ok(found) => found,
                    // The column is there but the session may not read it: a permission error,
                    // not a column the query does not have.
                    Err(denied @ Error::PermissionDenied(_)) => return Err(denied),
                    Err(_) => continue,
                };
                // Below the barrier the column does exist, and this reference is refused on
                // purpose rather than because it could not be executed — say so, instead of
                // reporting the column missing (see `hide_outer_scopes`).
                if depth < barrier {
                    return Err(Error::Unsupported(format!(
                        "`{name}` belongs to an enclosing query; a VALUES list and a set operation \
                         are not allowed to reference one"
                    )));
                }
                return Ok((
                    TypedExprKind::OuterColumn {
                        level: stack.len() - depth,
                        ordinal,
                    },
                    ty,
                ));
            }
            if hidden_hit
                || (scope_is_hidden(here, here) && resolve_scoped(scope, qualifier, name).is_ok())
            {
                return Err(hidden_column(name));
            }
            Err(not_found)
        }),
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests;
