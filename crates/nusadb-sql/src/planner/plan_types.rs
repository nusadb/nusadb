//! Plan IR types: `LogicalPlan` / `PhysicalPlan` and every per-statement plan + typed-expression node.
//!
//! Split verbatim out of `planner/mod.rs` (ADR 007). Resolves siblings via `use super::*`.
#![allow(clippy::wildcard_imports)]

use super::*;

// === information_schema views ==================================

/// The rows of an `information_schema` scan its query's filter can keep.
///
/// Those are the rows of the schema and the table that filter compares `table_schema` and
/// `table_name` equal to, when it does. The filter still runs over the rows the scan yields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InfoSchemaScope {
    /// The `table_schema` every kept row has, if the filter names one.
    pub schema: Option<String>,
    /// The `table_name` every kept row has, if the filter names one.
    pub table: Option<String>,
}

impl InfoSchemaScope {
    /// Whether a row of table `schema.table` can be kept.
    #[must_use]
    pub fn admits(&self, schema: &str, table: &str) -> bool {
        self.schema.as_deref().is_none_or(|s| s == schema)
            && self.table.as_deref().is_none_or(|t| t == table)
    }
}

/// The `information_schema` views NusaDB exposes for driver/ORM introspection. Each
/// variant maps to a synthetic table whose rows are produced by the executor from engine metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoSchemaView {
    /// `information_schema.tables` — one row per table/view with catalog/schema/name/type.
    Tables,
    /// `information_schema.columns` — one row per column with name/type/nullability/ordinal.
    Columns,
    /// `information_schema.schemata` — one row per schema (catalog/schema/owner).
    Schemata,
    /// `information_schema.views` — one row per view with catalog/schema/name/definition.
    Views,
    /// `information_schema.table_constraints` — one row per PK/UNIQUE/FK/CHECK constraint.
    TableConstraints,
    /// `information_schema.key_column_usage` — one row per (constraint, key column) with the column's
    /// position in the key; backs JDBC `getPrimaryKeys`.
    KeyColumnUsage,
    /// `information_schema.statistics` — one row per (index, key column); an index-metadata view
    /// that backs JDBC `getIndexInfo`.
    Statistics,
    /// `information_schema.table_privileges` — one row per privilege granted on a table.
    TablePrivileges,
    /// `information_schema.column_privileges`: one row per privilege on a column, granted on the
    /// column or on its whole table.
    ColumnPrivileges,
    /// `information_schema.schema_privileges`: one row per privilege granted on a schema.
    SchemaPrivileges,
    /// `information_schema.view_table_usage`: one row per table or view a plain view reads.
    ViewTableUsage,
    /// `information_schema.view_column_usage`: one row per table or view column a plain view
    /// reads.
    ViewColumnUsage,
    /// `information_schema.routine_table_usage`: one row per table a routine's recorded body
    /// depends on. A routine body is text read when the routine runs, so none is recorded.
    RoutineTableUsage,
    /// `information_schema.applicable_roles` — one row per role membership.
    ApplicableRoles,
    /// `information_schema.enabled_roles` — one row per role the current session effectively holds.
    EnabledRoles,
    /// `information_schema.referential_constraints` — one row per FOREIGN KEY with the referenced
    /// unique constraint and the ON UPDATE / ON DELETE rules.
    ReferentialConstraints,
    /// `information_schema.check_constraints` — one row per CHECK constraint with its clause.
    CheckConstraints,
    /// `information_schema.routines` — one row per SQL function / procedure.
    Routines,
    /// `information_schema.parameters`: one row per parameter of each routine the session may
    /// call or owns.
    Parameters,
    /// `information_schema.sequences` — one row per sequence with its bounds and increment.
    Sequences,
    /// `information_schema.user_defined_types`: one row per composite type (`CREATE TYPE ... AS`).
    UserDefinedTypes,
    /// `information_schema.attributes`: one row per field of a composite type, in declared order.
    Attributes,
    /// `information_schema.nusadb_comments`: one row per `COMMENT ON` comment, with the kind,
    /// schema, owning table (for a table-scoped object) and name of the object it describes.
    NusadbComments,
    /// `information_schema.triggers`: one row per (trigger, event it fires on).
    Triggers,
    /// `information_schema.nusadb_policies`: one row per row-level security policy.
    NusadbPolicies,
    /// `information_schema.nusadb_matviews`: one row per materialized view, with its query.
    NusadbMatviews,
    /// `information_schema.nusadb_frozen_routines`: one row per function, procedure or trigger whose
    /// calls are refused until it is replaced, with why.
    NusadbFrozenRoutines,
    /// `information_schema.nusadb_routine_foreign_reads`: one row per function, procedure or
    /// trigger an earlier release made that reads objects of other roles by unqualified names.
    NusadbRoutineForeignReads,
    /// `nusadb_settings`: every configuration parameter with the value the session reads, which
    /// every role may read.
    Settings,
    /// A `nusadb_*` system catalog, read through its typed view (superusers only).
    System(SystemCatalog),
}

/// The `nusadb_*` system catalogs, each read through a typed view.
///
/// The view exists whether or not its stored table has been written yet (no rows until then) and
/// types its columns (`BOOLEAN` flags, `INTEGER` counts) whatever shape an earlier release stored
/// them in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemCatalog {
    /// `nusadb_roles`: one row per role, the built-in superuser included.
    Roles,
    /// `nusadb_role_members`: one row per role membership.
    RoleMembers,
    /// `nusadb_privileges`: one row per object privilege granted.
    Privileges,
    /// `nusadb_column_privileges`: one row per column privilege granted.
    ColumnPrivileges,
    /// `nusadb_owners`: the owner of each object.
    Owners,
    /// `nusadb_triggers`: one row per trigger.
    Triggers,
    /// `nusadb_policies`: one row per row-level security policy.
    Policies,
    /// `nusadb_rls`: one row per table whose row-level security is enabled.
    Rls,
    /// `nusadb_functions`: one row per SQL function.
    Functions,
    /// `nusadb_procedures`: one row per procedure.
    Procedures,
    /// `nusadb_matviews`: one row per materialized view.
    Matviews,
    /// `nusadb_partitions`: the partition key of each partitioned table and the bound of each
    /// partition, as stored.
    Partitions,
    /// `nusadb_inheritance`: one row per parent of a child table.
    Inheritance,
    /// `nusadb_dependencies`: the functions stored definitions call.
    Dependencies,
    /// `nusadb_sequences`: one row per sequence.
    Sequences,
    /// `nusadb_temp_sequences`: the sequences of temporary schemas.
    TempSequences,
    /// `nusadb_indexes`: one row per index, with the statement that makes it again.
    Indexes,
    /// `nusadb_table_stats`: each table's estimated row count and size.
    TableStats,
    /// `nusadb_table_partitions`: each partition with its parent and its bound as SQL.
    TablePartitions,
    /// `nusadb_relation_sizes`: the pages each table and each of its indexes take right now.
    RelationSizes,
}

impl SystemCatalog {
    /// Every system catalog.
    pub const ALL: [Self; 20] = [
        Self::Roles,
        Self::RoleMembers,
        Self::Privileges,
        Self::ColumnPrivileges,
        Self::Owners,
        Self::Triggers,
        Self::Policies,
        Self::Rls,
        Self::Functions,
        Self::Procedures,
        Self::Matviews,
        Self::Partitions,
        Self::Inheritance,
        Self::Dependencies,
        Self::Sequences,
        Self::TempSequences,
        Self::Indexes,
        Self::TableStats,
        Self::TablePartitions,
        Self::RelationSizes,
    ];

    /// The catalog's name, e.g. `"nusadb_roles"`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Roles => "nusadb_roles",
            Self::RoleMembers => "nusadb_role_members",
            Self::Privileges => "nusadb_privileges",
            Self::ColumnPrivileges => "nusadb_column_privileges",
            Self::Owners => "nusadb_owners",
            Self::Triggers => "nusadb_triggers",
            Self::Policies => "nusadb_policies",
            Self::Rls => "nusadb_rls",
            Self::Functions => "nusadb_functions",
            Self::Procedures => "nusadb_procedures",
            Self::Matviews => "nusadb_matviews",
            Self::Partitions => "nusadb_partitions",
            Self::Inheritance => "nusadb_inheritance",
            Self::Dependencies => "nusadb_dependencies",
            Self::Sequences => "nusadb_sequences",
            Self::TempSequences => "nusadb_temp_sequences",
            Self::Indexes => "nusadb_indexes",
            Self::TableStats => "nusadb_table_stats",
            Self::TablePartitions => "nusadb_table_partitions",
            Self::RelationSizes => "nusadb_relation_sizes",
        }
    }

    /// The catalog named `name`, if it is one.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }

    /// The view's columns, in order, with their types.
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "one flat column list per catalog; splitting would scatter the definitions"
    )]
    pub fn columns(self) -> Vec<(&'static str, nusadb_core::ColumnType)> {
        use nusadb_core::ColumnType::{BigInt, Bool, Int, Text};
        let text_array = nusadb_core::ColumnType::Array(nusadb_core::engine::ArrayElem::Text);
        match self {
            Self::Roles => vec![
                ("name", Text),
                ("superuser", Bool),
                ("login", Bool),
                ("createdb", Bool),
                ("createrole", Bool),
                ("inherit", Bool),
                ("builtin", Bool),
            ],
            Self::RoleMembers => vec![("role", Text), ("member", Text), ("admin", Bool)],
            Self::Privileges => vec![
                ("grantee", Text),
                ("kind", Text),
                ("object", Text),
                ("privilege", Text),
                ("grantor", Text),
                ("grantable", Bool),
            ],
            Self::ColumnPrivileges => vec![
                ("grantee", Text),
                ("object", Text),
                ("column", Text),
                ("privilege", Text),
                ("grantor", Text),
                ("grantable", Bool),
            ],
            Self::Owners => vec![("kind", Text), ("object", Text), ("owner", Text)],
            Self::Triggers => vec![
                ("name", Text),
                ("table", Text),
                ("timing", Text),
                ("events", Text),
                ("for_each", Text),
                ("when", Text),
                ("action", Text),
                ("enabled", Bool),
                ("schema", Text),
            ],
            Self::Policies => vec![
                ("table", Text),
                ("name", Text),
                ("command", Text),
                ("roles", Text),
                ("using", Text),
                ("check", Text),
                ("permissive", Bool),
                ("schema", Text),
            ],
            Self::Rls => vec![("table", Text), ("schema", Text)],
            Self::Functions => vec![
                ("name", Text),
                ("param_count", Int),
                ("param_names", Text),
                ("body", Text),
                ("language", Text),
                ("return_type", Text),
                ("schema", Text),
                ("param_types", text_array),
                ("volatility", Text),
                ("strict", Bool),
            ],
            Self::Procedures => vec![
                ("name", Text),
                ("param_count", Int),
                ("out_params", Text),
                ("param_names", Text),
                ("body", Text),
                ("schema", Text),
                ("params", Text),
                ("param_modes", text_array),
                ("param_types", text_array),
            ],
            Self::Matviews => vec![("name", Text), ("def", Text), ("schema", Text)],
            Self::Partitions => vec![
                ("role", Text),
                ("table", Text),
                ("aux", Text),
                ("kind", Text),
                ("payload", Text),
            ],
            Self::Inheritance => vec![("child", Text), ("parent", Text), ("seq", Int)],
            Self::Dependencies => vec![
                ("kind", Text),
                ("schema", Text),
                ("relation", Text),
                ("name", Text),
                ("routine_kind", Text),
                ("routine_schema", Text),
                ("routine_name", Text),
                ("routine_args", Text),
                ("source", Text),
            ],
            Self::Sequences => vec![
                ("name", Text),
                ("start", BigInt),
                ("increment", BigInt),
                ("min_value", BigInt),
                ("max_value", BigInt),
                ("cycle", Bool),
            ],
            Self::TempSequences => vec![("schema", Text), ("name", Text), ("txn", Int)],
            Self::Indexes => vec![
                ("schema", Text),
                ("table", Text),
                ("name", Text),
                ("unique", Bool),
                ("method", Text),
                ("definition", Text),
                ("constraint", Text),
            ],
            Self::TableStats => vec![
                ("schema", Text),
                ("table", Text),
                ("estimated_rows", BigInt),
                ("analyzed_rows", BigInt),
                ("size_bytes", BigInt),
                ("changes_since_analyze", BigInt),
            ],
            Self::RelationSizes => vec![
                ("schema", Text),
                ("table", Text),
                ("name", Text),
                ("kind", Text),
                ("pages", BigInt),
                ("size_bytes", BigInt),
            ],
            Self::TablePartitions => vec![
                ("parent_schema", Text),
                ("parent", Text),
                ("schema", Text),
                ("partition", Text),
                ("strategy", Text),
                ("key", Text),
                ("bound", Text),
            ],
        }
    }
}

impl InfoSchemaView {
    /// The name of the view, e.g. `"tables"` for `information_schema.tables`.
    #[must_use]
    pub const fn view_name(self) -> &'static str {
        match self {
            Self::Tables => "tables",
            Self::Columns => "columns",
            Self::Schemata => "schemata",
            Self::Views => "views",
            Self::TableConstraints => "table_constraints",
            Self::KeyColumnUsage => "key_column_usage",
            Self::Statistics => "statistics",
            Self::TablePrivileges => "table_privileges",
            Self::ColumnPrivileges => "column_privileges",
            Self::SchemaPrivileges => "schema_privileges",
            Self::ViewTableUsage => "view_table_usage",
            Self::ViewColumnUsage => "view_column_usage",
            Self::RoutineTableUsage => "routine_table_usage",
            Self::ApplicableRoles => "applicable_roles",
            Self::EnabledRoles => "enabled_roles",
            Self::ReferentialConstraints => "referential_constraints",
            Self::CheckConstraints => "check_constraints",
            Self::Routines => "routines",
            Self::Parameters => "parameters",
            Self::Sequences => "sequences",
            Self::UserDefinedTypes => "user_defined_types",
            Self::Attributes => "attributes",
            Self::NusadbComments => "nusadb_comments",
            Self::Triggers => "triggers",
            Self::NusadbPolicies => "nusadb_policies",
            Self::NusadbMatviews => "nusadb_matviews",
            Self::NusadbFrozenRoutines => "nusadb_frozen_routines",
            Self::NusadbRoutineForeignReads => "nusadb_routine_foreign_reads",
            Self::Settings => "nusadb_settings",
            Self::System(catalog) => catalog.name(),
        }
    }

    /// The full canonical name, e.g. `"information_schema.tables"`, or a system catalog's own name.
    #[must_use]
    pub fn full_name(self) -> String {
        match self {
            Self::System(catalog) => catalog.name().to_owned(),
            Self::Settings => self.view_name().to_owned(),
            _ => format!("information_schema.{}", self.view_name()),
        }
    }

    /// Whether this is a `nusadb_*` system catalog, which only a superuser may read.
    #[must_use]
    pub const fn is_system_catalog(self) -> bool {
        matches!(self, Self::System(_))
    }

    /// The view a `FROM` reference names: an `information_schema` view, or a system catalog named
    /// bare or in the default schema.
    #[must_use]
    pub fn from_table_ref(schema: Option<&str>, name: &str) -> Option<Self> {
        match Self::from_full_name(name)? {
            Self::System(_) if schema.is_some_and(|s| s != nusadb_core::PUBLIC_SCHEMA) => None,
            view => Some(view),
        }
    }

    /// The synthetic `TableSchema` for this view — defines the column names and types the view
    /// exposes. All columns are nullable to match SQL standard semantics.
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "one flat column list per view; splitting would scatter the view definitions"
    )]
    pub fn table_schema(self) -> nusadb_core::TableSchema {
        use nusadb_core::{ColumnDef, ColumnType, TableSchema};
        // All `information_schema` columns are nullable TEXT, except a couple of integer ones; these
        // builders keep each view's column list to a single readable line.
        let text = |name: &str| ColumnDef {
            name: name.into(),
            ty: ColumnType::Text,
            nullable: true,
        };
        let int = |name: &str| ColumnDef {
            name: name.into(),
            ty: ColumnType::Int,
            nullable: true,
        };
        let columns = match self {
            Self::Tables => vec![
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("table_type"),
            ],
            Self::Columns => vec![
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("column_name"),
                int("ordinal_position"),
                text("data_type"),
                text("is_nullable"),
                // Standard reflection columns — NULL when not applicable to the type.
                int("character_maximum_length"),
                int("numeric_precision"),
                int("numeric_scale"),
                // The column's DEFAULT expression as SQL text, or NULL if it has none. A SERIAL
                // / IDENTITY column reports its `nextval('<sequence>')` default.
                text("column_default"),
                // The type's own name: `udt_name` is `int4`, `varchar`, ... for a built-in type
                // (`udt_schema` NULL) and the type's name for an enum.
                text("udt_catalog"),
                text("udt_schema"),
                text("udt_name"),
                // `YES` and `ALWAYS` / `BY DEFAULT` for an identity column.
                text("is_identity"),
                text("identity_generation"),
            ],
            Self::Schemata => vec![
                text("catalog_name"),
                text("schema_name"),
                text("schema_owner"),
            ],
            // A materialized view is listed with the same columns as a plain view.
            Self::Settings => vec![text("name"), text("setting"), text("description")],
            Self::Views | Self::NusadbMatviews => vec![
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("view_definition"),
            ],
            Self::TableConstraints => vec![
                text("constraint_catalog"),
                text("constraint_schema"),
                text("constraint_name"),
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("constraint_type"),
                // `YES` / `NO`: declared DEFERRABLE, and INITIALLY DEFERRED.
                text("is_deferrable"),
                text("initially_deferred"),
                // Always `YES`: every constraint is enforced.
                text("enforced"),
            ],
            Self::KeyColumnUsage => vec![
                text("constraint_catalog"),
                text("constraint_schema"),
                text("constraint_name"),
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("column_name"),
                int("ordinal_position"),
            ],
            Self::Statistics => vec![
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                int("non_unique"),
                text("index_name"),
                int("seq_in_index"),
                text("column_name"),
            ],
            Self::TablePrivileges => vec![
                text("grantor"),
                text("grantee"),
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("privilege_type"),
                text("is_grantable"),
            ],
            Self::ColumnPrivileges => vec![
                text("grantor"),
                text("grantee"),
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("column_name"),
                text("privilege_type"),
                text("is_grantable"),
            ],
            Self::SchemaPrivileges => vec![
                text("grantor"),
                text("grantee"),
                text("catalog_name"),
                text("schema_name"),
                text("privilege_type"),
                text("is_grantable"),
            ],
            Self::ViewTableUsage => vec![
                text("view_catalog"),
                text("view_schema"),
                text("view_name"),
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
            ],
            Self::ViewColumnUsage => vec![
                text("view_catalog"),
                text("view_schema"),
                text("view_name"),
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("column_name"),
            ],
            Self::RoutineTableUsage => vec![
                text("specific_catalog"),
                text("specific_schema"),
                text("specific_name"),
                text("routine_catalog"),
                text("routine_schema"),
                text("routine_name"),
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
            ],
            Self::ApplicableRoles => vec![text("grantee"), text("role_name"), text("is_grantable")],
            Self::EnabledRoles => vec![text("role_name")],
            Self::ReferentialConstraints => vec![
                text("constraint_catalog"),
                text("constraint_schema"),
                text("constraint_name"),
                text("unique_constraint_catalog"),
                text("unique_constraint_schema"),
                text("unique_constraint_name"),
                text("match_option"),
                text("update_rule"),
                text("delete_rule"),
            ],
            Self::CheckConstraints => vec![
                text("constraint_catalog"),
                text("constraint_schema"),
                text("constraint_name"),
                text("check_clause"),
            ],
            Self::Routines => vec![
                text("routine_catalog"),
                text("routine_schema"),
                text("routine_name"),
                text("routine_type"),
                text("data_type"),
                text("external_language"),
                text("routine_definition"),
                text("is_deterministic"),
                text("is_null_call"),
                text("security_type"),
            ],
            Self::Parameters => vec![
                text("specific_catalog"),
                text("specific_schema"),
                text("specific_name"),
                int("ordinal_position"),
                text("parameter_mode"),
                text("is_result"),
                text("as_locator"),
                text("parameter_name"),
                text("data_type"),
                int("character_maximum_length"),
                int("numeric_precision"),
                int("numeric_scale"),
                text("udt_catalog"),
                text("udt_schema"),
                text("udt_name"),
                text("parameter_default"),
            ],
            Self::Sequences => vec![
                text("sequence_catalog"),
                text("sequence_schema"),
                text("sequence_name"),
                text("data_type"),
                int("numeric_precision"),
                int("numeric_precision_radix"),
                int("numeric_scale"),
                text("start_value"),
                text("minimum_value"),
                text("maximum_value"),
                text("increment"),
                text("cycle_option"),
            ],
            Self::UserDefinedTypes => vec![
                text("user_defined_type_catalog"),
                text("user_defined_type_schema"),
                text("user_defined_type_name"),
                text("user_defined_type_category"),
                text("is_instantiable"),
                text("is_final"),
            ],
            Self::Attributes => vec![
                text("udt_catalog"),
                text("udt_schema"),
                text("udt_name"),
                text("attribute_name"),
                int("ordinal_position"),
                text("attribute_default"),
                text("is_nullable"),
                text("data_type"),
                int("character_maximum_length"),
                int("numeric_precision"),
                int("numeric_scale"),
                // For a field whose `data_type` is `USER-DEFINED` (a nested composite type), the
                // schema and name of its type; for a field of a built-in type, no schema and the
                // type as written in `CREATE TYPE`.
                text("attribute_udt_schema"),
                text("attribute_udt_name"),
            ],
            Self::System(catalog) => catalog
                .columns()
                .into_iter()
                .map(|(name, ty)| ColumnDef {
                    name: name.into(),
                    ty,
                    nullable: true,
                })
                .collect(),
            Self::NusadbComments => vec![
                text("object_type"),
                text("object_schema"),
                // The table a column, constraint, index or trigger belongs to (the table itself
                // for a table comment); NULL for every other kind.
                text("table_name"),
                text("object_name"),
                text("description"),
            ],
            Self::Triggers => vec![
                text("trigger_catalog"),
                text("trigger_schema"),
                text("trigger_name"),
                // `INSERT`, `UPDATE` or `DELETE`: a trigger has one row per event it fires on.
                text("event_manipulation"),
                text("event_object_catalog"),
                text("event_object_schema"),
                text("event_object_table"),
                // The trigger's place, from 1, among the triggers of its table that fire on the
                // same event with the same timing and orientation, in the order of their names.
                int("action_order"),
                // The `WHEN` condition, shown to the table's owner only.
                text("action_condition"),
                text("action_statement"),
                // `ROW` or `STATEMENT`.
                text("action_orientation"),
                // `BEFORE`, `AFTER` or `INSTEAD OF`.
                text("action_timing"),
                text("action_reference_old_table"),
                text("action_reference_new_table"),
                text("action_reference_old_row"),
                text("action_reference_new_row"),
                text("created"),
            ],
            Self::NusadbPolicies => vec![
                text("table_catalog"),
                text("table_schema"),
                text("table_name"),
                text("policy_name"),
                // `PERMISSIVE` or `RESTRICTIVE`.
                text("permissive"),
                // The roles the policy applies to (`public` for every role).
                ColumnDef {
                    name: "roles".into(),
                    ty: ColumnType::Array(nusadb_core::engine::ArrayElem::Text),
                    nullable: true,
                },
                // `ALL`, `SELECT`, `INSERT`, `UPDATE` or `DELETE`.
                text("command"),
                text("using_clause"),
                text("check_clause"),
            ],
            Self::NusadbFrozenRoutines => vec![
                text("routine_catalog"),
                text("routine_schema"),
                // The routine's name, or the trigger's.
                text("routine_name"),
                // `FUNCTION`, `PROCEDURE` or `TRIGGER`.
                text("routine_type"),
                // The table a trigger is on; `NULL` for a routine.
                text("table_name"),
                text("reason"),
            ],
            Self::NusadbRoutineForeignReads => vec![
                text("routine_catalog"),
                text("routine_schema"),
                text("routine_name"),
                text("routine_type"),
                text("table_name"),
                // The objects of other roles it reads (`table public.cfg`).
                text("reads"),
            ],
        };
        TableSchema {
            schema: "public".to_owned(),
            id: info_schema_table_id(),
            name: self.full_name(),
            columns,
        }
    }

    /// Resolve `name` (e.g. `"information_schema.tables"`) to an `InfoSchemaView`, or `None` if it
    /// is not a recognised `information_schema` view.
    #[must_use]
    pub fn from_full_name(name: &str) -> Option<Self> {
        match name {
            "information_schema.tables" => Some(Self::Tables),
            "information_schema.columns" => Some(Self::Columns),
            "information_schema.schemata" => Some(Self::Schemata),
            "information_schema.views" => Some(Self::Views),
            "information_schema.table_constraints" => Some(Self::TableConstraints),
            "information_schema.key_column_usage" => Some(Self::KeyColumnUsage),
            "information_schema.statistics" => Some(Self::Statistics),
            "information_schema.table_privileges" => Some(Self::TablePrivileges),
            "information_schema.column_privileges" => Some(Self::ColumnPrivileges),
            "information_schema.schema_privileges" => Some(Self::SchemaPrivileges),
            "information_schema.view_table_usage" => Some(Self::ViewTableUsage),
            "information_schema.view_column_usage" => Some(Self::ViewColumnUsage),
            "information_schema.routine_table_usage" => Some(Self::RoutineTableUsage),
            "information_schema.applicable_roles" => Some(Self::ApplicableRoles),
            "information_schema.enabled_roles" => Some(Self::EnabledRoles),
            "information_schema.referential_constraints" => Some(Self::ReferentialConstraints),
            "information_schema.check_constraints" => Some(Self::CheckConstraints),
            "information_schema.routines" => Some(Self::Routines),
            "information_schema.parameters" => Some(Self::Parameters),
            "information_schema.sequences" => Some(Self::Sequences),
            "information_schema.user_defined_types" => Some(Self::UserDefinedTypes),
            "information_schema.attributes" => Some(Self::Attributes),
            "information_schema.nusadb_comments" => Some(Self::NusadbComments),
            "information_schema.triggers" => Some(Self::Triggers),
            "information_schema.nusadb_policies" => Some(Self::NusadbPolicies),
            "information_schema.nusadb_matviews" => Some(Self::NusadbMatviews),
            "information_schema.nusadb_frozen_routines" => Some(Self::NusadbFrozenRoutines),
            "information_schema.nusadb_routine_foreign_reads" => {
                Some(Self::NusadbRoutineForeignReads)
            },
            "nusadb_settings" => Some(Self::Settings),
            _ => SystemCatalog::from_name(name).map(Self::System),
        }
    }
}

/// The [`nusadb_core::TableId`] of every synthetic view schema.
///
/// Lowering reads a scan as a view's when its table has this id and a view's name, so a scan of a
/// stored system catalog table, which has the catalog's name, still reads that table.
pub const fn info_schema_table_id() -> nusadb_core::TableId {
    nusadb_core::TableId(u64::MAX - 100)
}

/// Transaction characteristics requested by `BEGIN ...` / `SET TRANSACTION ...`.
///
/// `isolation == None` keeps the session default isolation; `read_only == None` keeps the
/// session default access mode. `BEGIN` applies these to the transaction it opens; `SET
/// TRANSACTION` updates the session defaults used by subsequently-started transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TxnCharacteristics {
    /// Requested isolation level, or `None` to keep the session default.
    pub isolation: Option<nusadb_core::engine::IsolationLevel>,
    /// `Some(true)` = `READ ONLY`, `Some(false)` = `READ WRITE`, `None` = session default.
    pub read_only: Option<bool>,
}

/// A validated, type-checked statement — the analyzer's output.
///
/// Every table/column reference is resolved and every expression is typed, so
/// downstream stages never need the catalog to interpret a `LogicalPlan`.
#[derive(Debug, Clone, PartialEq)]
pub enum LogicalPlan {
    /// `CREATE TABLE`.
    CreateTable(CreateTablePlan),
    /// `CREATE TABLE ... AS <select>` — schema derived from the analyzed source query.
    CreateTableAs(CreateTableAsPlan),
    /// `DROP TABLE`.
    DropTable(DropTablePlan),
    /// A sequence of plans executed in order within one statement transaction (the multi-object
    /// DDL desugar, e.g. `DROP TABLE a, b`); the result is the last child's.
    Batch(Vec<Self>),
    /// `CREATE MATERIALIZED VIEW` — body analyzed; materialized at execution.
    CreateMaterializedView(MaterializedViewPlan),
    /// `CREATE VIEW` — non-materialized; stores the defining SQL, inlined on read.
    CreateView(CreatePlainViewPlan),
    /// `DROP [MATERIALIZED] VIEW` — drops the materialized view's backing table.
    DropView(DropViewPlan),
    /// `CREATE TYPE name AS ENUM (...)`: persist a user-defined enum type.
    CreateEnum(ast::CreateEnum),
    /// `DROP TYPE [IF EXISTS] name`: drop a user-defined type (enum or composite).
    DropType(ast::DropType),
    /// `CREATE TYPE name AS (field type, ...)` — persist a user-defined composite (row) type.
    CreateComposite(ast::CreateComposite),
    /// `CREATE DOMAIN ...` — persist a user-defined domain (base type + NOT NULL + CHECKs).
    CreateDomain(ast::CreateDomain),
    /// `DROP DOMAIN [IF EXISTS] name` — drop a user-defined domain.
    DropDomain(ast::DropDomain),
    /// `ALTER <kind> name OWNER TO role`: give an object a new owner.
    AlterOwner(AlterOwnerPlan),
    /// `CREATE [OR REPLACE] TRIGGER ...` — a triggered SQL action to persist.
    CreateTrigger(CreateTriggerPlan),
    /// DML on a view whose `INSTEAD OF` trigger replaces the write.
    InsteadOfDml(Box<InsteadOfDmlPlan>),
    /// `DROP TRIGGER [IF EXISTS] name ON table`.
    DropTrigger(DropTriggerPlan),
    /// `ALTER TRIGGER name ON table RENAME TO new_name`.
    AlterTrigger(AlterTriggerPlan),
    /// `CREATE [OR REPLACE] PROCEDURE ...` — a stored procedure to persist.
    CreateProcedure(CreateProcedurePlan),
    /// `DROP PROCEDURE [IF EXISTS] name`.
    DropProcedure(DropProcedurePlan),
    /// `CALL name(args)` — invoke a stored procedure with constant arguments.
    Call(CallPlan),
    /// `DO $$ body $$` — run an anonymous code block (the raw body text) once, no parameters.
    Do(String),
    /// `CREATE [OR REPLACE] FUNCTION ...` — a SQL scalar function to persist.
    CreateFunction(CreateFunctionPlan),
    /// `DROP FUNCTION [IF EXISTS] name`.
    DropFunction(DropFunctionPlan),
    /// `REFRESH MATERIALIZED VIEW name` — recompute the named view's stored rows.
    RefreshMaterializedView(String),
    /// `CREATE POLICY` — a validated row-level-security policy to persist.
    CreatePolicy(CreatePolicyPlan),
    /// `DROP POLICY [IF EXISTS] name ON table`.
    DropPolicy(DropPolicyPlan),
    /// `ALTER POLICY name ON table RENAME TO new_name`.
    RenamePolicy(RenamePolicyPlan),
    /// `GRANT privileges ON objects TO grantees`.
    Grant(GrantPlan),
    /// `REVOKE privileges ON objects FROM grantees`.
    Revoke(RevokePlan),
    /// `GRANT role TO member` — role membership.
    GrantRole(GrantRolePlan),
    /// `REVOKE role FROM member`.
    RevokeRole(RevokeRolePlan),
    /// `CREATE ROLE | USER`.
    CreateRole(CreateRolePlan),
    /// `DROP ROLE | USER`.
    DropRole(DropRolePlan),
    /// `ALTER ROLE`.
    AlterRole(AlterRolePlan),
    /// `ALTER ROLE ... RENAME TO`.
    RenameRole(RenameRolePlan),
    /// `SET ROLE` / `RESET ROLE`.
    SetRole(SetRolePlan),
    /// `ALTER TABLE`.
    AlterTable(AlterTablePlan),
    /// `INSERT`.
    Insert(InsertPlan),
    /// `SELECT`. Boxed: a [`SelectPlan`] is by far the largest plan variant, so
    /// boxing keeps `LogicalPlan` small for the many lightweight statements.
    Select(Box<SelectPlan>),
    /// `UPDATE`.
    Update(UpdatePlan),
    /// `DELETE`.
    Delete(DeletePlan),
    /// `TRUNCATE`, with or without `CASCADE` (the plan's `cascade` flag tells them apart).
    TruncateCascade(TruncateCascadePlan),
    /// `MERGE INTO ... USING ... ON ... WHEN [NOT] MATCHED ...`.
    Merge(MergePlan),
    /// `EXPLAIN [ANALYZE] [VERBOSE] <statement>` — wraps the validated plan of the inner statement
    /// so the executor can format it (and, for `ANALYZE`, also execute and time it).
    Explain(Box<Self>, crate::ast::ExplainOptions),
    /// `BEGIN` — open an explicit transaction in the current session, applying the requested
    /// isolation / access-mode characteristics.
    BeginTransaction(TxnCharacteristics),
    /// `COMMIT` — commit the explicit transaction.
    Commit {
        /// `AND CHAIN`: begin a new transaction with the same characteristics.
        chain: bool,
    },
    /// `ROLLBACK` — abort the explicit transaction.
    Rollback {
        /// `AND CHAIN`: begin a new transaction with the same characteristics.
        chain: bool,
    },
    /// `PREPARE TRANSACTION 'gid'`: prepare the explicit transaction for a two-phase commit.
    PrepareTransaction(String),
    /// `COMMIT PREPARED 'gid'`: commit a prepared transaction.
    CommitPrepared(String),
    /// `ROLLBACK PREPARED 'gid'`: roll back a prepared transaction.
    RollbackPrepared(String),
    /// `SET TRANSACTION`: set the current transaction's characteristics, before its first
    /// statement.
    SetTransaction(TxnCharacteristics),
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION`: set the session's default characteristics.
    SetSessionCharacteristics(TxnCharacteristics),
    /// `SAVEPOINT name` — mark a rollback point in the current transaction.
    Savepoint(String),
    /// `ROLLBACK TO [SAVEPOINT] name` — undo back to a named savepoint.
    RollbackToSavepoint(String),
    /// `RELEASE [SAVEPOINT] name` — discard a named savepoint, keeping its writes.
    ReleaseSavepoint(String),
    /// `SET CONSTRAINTS {ALL | name, ...} {DEFERRED | IMMEDIATE}`: choose when the transaction's
    /// deferrable constraints are checked.
    SetConstraints(ast::SetConstraints),
    /// `SET [LOCAL] name = value` (`value: Some`) / `RESET name` (`value: None`) — a session
    /// variable.
    SetVariable {
        /// Variable name, folded to lowercase.
        name: String,
        /// New value for `SET`, or `None` to `RESET` it to the unset default.
        value: Option<String>,
        /// `SET LOCAL`: the assignment reverts when the current transaction ends.
        local: bool,
    },
    /// `SHOW name` — report a session variable's current value.
    ShowVariable(String),
    /// `SHOW TABLES` — list the database's tables.
    ShowTables,
    /// `SHOW COLUMNS FROM t` — list the resolved table's columns.
    ShowColumns(TableSchema),
    /// `VACUUM [FULL] [ANALYZE]` — reclaim dead row versions across all tables (and, for `ANALYZE`,
    /// recompute every table's statistics).
    Vacuum(crate::ast::VacuumOptions),
    /// `REINDEX ...`: rebuild the target's indexes an earlier release built over `CHAR(n)` columns.
    Reindex(crate::ast::ReindexTarget),
    /// `CLUSTER ...` — accepted as a no-op (NusaDB has no user-visible physical row order to change).
    Cluster,
    /// `CHECKPOINT` — fold the durable log into an image and truncate it. Requires quiescence.
    Checkpoint,
    /// `ANALYZE` — recompute statistics for a table's columns.
    Analyze(AnalyzePlan),
    /// Bare `ANALYZE` (no table) — recompute statistics for every user table.
    AnalyzeAll,
    /// `LOCK TABLE` — acquire a table-level lock on each resolved table.
    LockTable {
        /// Resolved tables to lock, in order.
        tables: Vec<TableSchema>,
        /// The lock mode.
        mode: crate::ast::LockMode,
    },
    /// `PREPARE` — store a parameterized statement in the session.
    Prepare {
        /// The prepared statement's name.
        name: String,
        /// The un-analyzed statement (its `$n` placeholders are bound at `EXECUTE`).
        statement: Box<crate::ast::Statement>,
        /// Number of `$1..$n` placeholders the statement references.
        param_count: usize,
    },
    /// `EXECUTE` — run a prepared statement with constant arguments.
    Execute {
        /// The prepared statement's name.
        name: String,
        /// Constant argument values, one per placeholder, in order.
        args: Vec<ast::Value>,
    },
    /// `DEALLOCATE` — discard a prepared statement, or all of them.
    Deallocate(crate::ast::DeallocateTarget),
    /// `COMMENT ON` — target resolved against the catalog.
    Comment(CommentPlan),
    /// `ALTER VIEW ... SET | RESET (security_invoker)`.
    AlterViewSecurity(AlterViewSecurityPlan),
    /// `DECLARE ... CURSOR` — the analyzed inner query, kept so the executor can materialize it.
    DeclareCursor {
        /// The cursor's name.
        name: String,
        /// `SCROLL` was requested.
        scroll: bool,
        /// `WITH HOLD` was requested.
        hold: bool,
        /// The cursor's query (a [`LogicalPlan::Select`]).
        query: Box<Self>,
    },
    /// `FETCH` from an open cursor, or `MOVE` it.
    FetchCursor {
        /// The cursor's name.
        name: String,
        /// The direction / count.
        direction: crate::ast::FetchDir,
        /// `MOVE`: reposition only, returning the row count instead of the rows.
        is_move: bool,
    },
    /// `CLOSE` an open cursor, or all of them.
    CloseCursor(crate::ast::CloseTarget),
    /// `CREATE SCHEMA`.
    CreateSchema(CreateSchemaPlan),
    /// `DROP SCHEMA`.
    DropSchema(DropSchemaPlan),
    /// `CREATE DATABASE` — single-database compatibility no-op.
    CreateDatabase(CreateDatabasePlan),
    /// `ALTER DATABASE` — single-database compatibility no-op.
    AlterDatabase(AlterDatabasePlan),
    /// `DROP DATABASE` — drop every table in the single database (backup-then-drop, or forced).
    DropDatabase(DropDatabasePlan),
    /// `CREATE EXTENSION` — accepted as a no-op (NusaDB has no extension system); `name` is kept
    /// only for `EXPLAIN`.
    CreateExtension {
        /// The extension name, for `EXPLAIN` output only.
        name: String,
    },
    /// `CREATE SEQUENCE`.
    CreateSequence(CreateSequencePlan),
    /// `ALTER SEQUENCE`.
    AlterSequence(AlterSequencePlan),
    /// `DROP SEQUENCE`.
    DropSequence(DropSequencePlan),
    /// `CREATE INDEX`.
    CreateIndex(CreateIndexPlan),
    /// `DROP INDEX`.
    DropIndex(DropIndexPlan),
    /// `UNION` / `INTERSECT` / `EXCEPT` set operation.
    SetOperation(SetOpPlan),
}

/// A set-operation tree, left-associative as the parser built it. Generic over the leaf type so the
/// analyzer's tree (`SetOpTree<SelectPlan>`) lowers to the executor's (`SetOpTree<PhysicalOperator>`).
#[derive(Debug, Clone, PartialEq)]
pub enum SetOpTree<L> {
    /// A leaf `SELECT` branch.
    Leaf(Box<L>),
    /// `left {op} [ALL] right`.
    Node {
        /// The set operator.
        op: ast::SetOp,
        /// `true` for `… ALL` (keep duplicates / multiset semantics).
        all: bool,
        /// Left operand.
        left: Box<Self>,
        /// Right operand.
        right: Box<Self>,
    },
}

/// `UNION`/`INTERSECT`/`EXCEPT` — the resolved tree plus the combined `ORDER BY`/`LIMIT`.
#[derive(Debug, Clone, PartialEq)]
pub struct SetOpPlan {
    /// The set-operation tree; leaves are resolved `SELECT` plans.
    pub tree: SetOpTree<SelectPlan>,
    /// Output column names (taken from the leftmost branch).
    pub columns: Vec<String>,
    /// Output column types, UNIFIED across every branch: mixed numeric
    /// branches widen (`1 UNION 2.5` is NUMERIC), so the described row shape matches the
    /// values the branches actually produce — not just the leftmost leaf's typing.
    pub column_types: Vec<ColumnType>,
    /// `ORDER BY` over the combined result, resolved against the output columns.
    pub order_by: Vec<OrderByKey>,
    /// `LIMIT` on the combined result.
    pub limit: Option<u64>,
    /// The CTEs of the operation's `WITH` that are computed once (read more than once), run before
    /// the branches and their rows bound to their synthetic tables, which the branches read.
    pub run_once: Vec<ModifyingCteDef>,
}

/// Physical form of [`SetOpPlan`]: leaves lowered to operator pipelines.
#[derive(Debug, Clone, PartialEq)]
pub struct PhysicalSetOp {
    /// The set-operation tree; leaves are operator pipelines.
    pub tree: SetOpTree<PhysicalOperator>,
    /// Output column names.
    pub columns: Vec<String>,
    /// Output column types, unified across every branch.
    pub column_types: Vec<ColumnType>,
    /// `ORDER BY` over the combined result.
    pub order_by: Vec<OrderByKey>,
    /// `LIMIT` on the combined result.
    pub limit: Option<u64>,
    /// The CTEs computed once before the branches run (see [`SetOpPlan::run_once`]).
    pub run_once: Vec<PhysicalModifyingCte>,
}

/// `CREATE [UNIQUE] INDEX [IF NOT EXISTS] name ON table (cols) [INCLUDE (cols)]` — table and
/// columns resolved against the catalog into an [`IndexDef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateIndexPlan {
    /// Resolved index definition (name, target table id, key/include columns, kind, uniqueness).
    /// Used by the default B-tree path; ignored when [`vector`](Self::vector) is `Some`.
    pub def: IndexDef,
    /// `Some` for a `USING hnsw` vector index: the executor records it in the SQL-layer
    /// vector-index catalog instead of creating an engine B-tree index. `None` for a B-tree index.
    pub vector: Option<VectorIndexSpec>,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// The parts of the name the index is given when the statement names none (`def.name` and the
    /// vector index's name are then empty and chosen when it is created); `None` when named.
    pub name_parts: Option<Vec<String>>,
    /// The access method `USING` named, as written (`None` for the default).
    pub method: Option<String>,
    /// Each key's declared order (see [`crate::ast::CreateIndex::key_orders`]).
    pub key_orders: Vec<String>,
}

/// A resolved `CREATE INDEX ... USING hnsw (col)` vector index.
///
/// The graph itself is built on demand from a table scan and cached in memory; only this declaration
/// is persisted (in the SQL-layer vector-index catalog), so the index survives restarts even though
/// its graph does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorIndexSpec {
    /// Index name (the catalog key).
    pub name: String,
    /// The schema of the target table.
    pub schema: String,
    /// Target table name (the catalog stores it by schema and name for read-path lookup).
    pub table: String,
    /// The single indexed `VECTOR(n)` column's name.
    pub column: String,
    /// The indexed column's ordinal in the table.
    pub column_ordinal: usize,
    /// The vector dimension `n` (every indexed value must match it).
    pub dim: usize,
    /// The distance metric the graph is built under, chosen by the key's operator class (default
    /// cosine). An index answers queries written with *this* metric's operator and no other — the
    /// nearest neighbours under L2 are not the nearest under cosine.
    pub metric: crate::hnsw::Metric,
}

/// `DROP INDEX [IF EXISTS] name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropIndexPlan {
    /// The schema the statement wrote, or `None` for a bare name, which the session's temporary
    /// schema and `search_path` resolve.
    pub schema: Option<String>,
    /// Index name.
    pub name: String,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// `CREATE SEQUENCE [IF NOT EXISTS] name [options]` — options folded into a [`SequenceDef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSequencePlan {
    /// Resolved sequence definition (name + start/increment/bounds/cycle).
    pub def: SequenceDef,
    /// The schema the sequence is created in (`def.name` is its catalog key).
    pub schema: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// Why the name may not be created, for a name under the reserved prefix and a role that is
    /// not a superuser. Checked after the name is found free, so an existing relation of the name
    /// answers as for any other name.
    pub reserved_name: Option<String>,
}

/// `DROP SEQUENCE [IF EXISTS] name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropSequencePlan {
    /// Sequence name.
    pub name: String,
    /// The schema the statement names the sequence in, which the key must be filed in. `None` for a
    /// drop that follows a dependency and already has the key.
    pub schema: Option<String>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
    /// Whether `CASCADE` was given: the column defaults that use the sequence go with it.
    pub cascade: bool,
}

/// `ALTER SEQUENCE [IF EXISTS] name <options>` — options folded into a partial [`SequenceChange`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterSequencePlan {
    /// Sequence name (sequences share a flat namespace, like `CREATE`/`DROP SEQUENCE`).
    pub name: String,
    /// The schema the statement names the sequence in, which the key must be filed in.
    pub schema: Option<String>,
    /// Whether `IF EXISTS` was given (a missing sequence is then a no-op).
    pub if_exists: bool,
    /// The requested changes.
    pub change: SequenceChange,
}

/// `CREATE SCHEMA [IF NOT EXISTS] name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSchemaPlan {
    /// Schema name.
    pub name: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
}

/// `DROP SCHEMA [IF EXISTS] name [CASCADE | RESTRICT]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropSchemaPlan {
    /// Schema name.
    pub name: String,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
    /// `CASCADE` drops the schema's member tables with it; the default (`RESTRICT`) refuses a
    /// non-empty schema.
    pub cascade: bool,
}

/// `CREATE DATABASE [IF NOT EXISTS] name` — a single-database compatibility no-op (NusaDB is one
/// database per data directory; the name is recorded only for the command tag / EXPLAIN).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDatabasePlan {
    /// Database name.
    pub name: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
}

/// `DROP DATABASE [IF EXISTS] name` — drop every table in the single database. Plain form backs each
/// table up to `{name}_{datetime}_{table}` first; `force` (`FIX DROP DATABASE`) skips the backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropDatabasePlan {
    /// Database name.
    pub name: String,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
    /// `true` for `FIX DROP DATABASE` — drop permanently, skipping the safety backup.
    pub force: bool,
}

/// `ALTER DATABASE name ...` — the single-database compatibility no-op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterDatabasePlan {
    /// Database name (recorded for the command tag / EXPLAIN; otherwise unused).
    pub name: String,
}

/// `COMMENT ON <object> IS {'text' | NULL}`, its target resolved as far as the analyzer reaches.
///
/// A table (and with it a column's table, a constraint's and a trigger's) is resolved and
/// existence-checked here; the objects only the engine-side catalogs know (constraints, triggers,
/// indexes, routines, views, schemas, sequences, types) are checked by the executor, under the
/// statement's transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentPlan {
    /// The object the comment is attached to.
    pub target: CommentObject,
    /// The comment text; `None` for `IS NULL` (clear the comment).
    pub comment: Option<String>,
}

/// The object a [`CommentPlan`] targets, with names resolved to the keys the object's own catalog
/// uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentObject {
    /// A table (or a materialized view's backing table), resolved.
    Table {
        /// The schema the table lives in.
        schema: String,
        /// Table name.
        table: String,
    },
    /// A column of a resolved table; the column was checked to exist.
    Column {
        /// The schema the table lives in.
        schema: String,
        /// Table name.
        table: String,
        /// Column name.
        column: String,
    },
    /// A constraint of a resolved table.
    Constraint {
        /// The schema the table lives in.
        schema: String,
        /// Table name.
        table: String,
        /// Constraint name.
        name: String,
    },
    /// A trigger on a resolved table.
    Trigger {
        /// The schema the table lives in.
        schema: String,
        /// Table name.
        table: String,
        /// Trigger name.
        name: String,
    },
    /// An index, by name, optionally restricted to one schema.
    Index {
        /// The schema the statement named, if any.
        schema: Option<String>,
        /// Index name.
        name: String,
    },
    /// A function: its key (in the schema the statement named, or the first of the name on the
    /// search path), and the routine as the statement named it.
    Function {
        /// The function's key.
        key: String,
        /// The function as the statement named it, with its argument list if written.
        routine: ast::RoutineRef,
    },
    /// A procedure: its key and the routine as the statement named it.
    Procedure {
        /// The procedure's key.
        key: String,
        /// The procedure as the statement named it, with its argument list if written.
        routine: ast::RoutineRef,
    },
    /// A plain view, by its view-catalog key (`schema.name` outside `public`).
    View {
        /// The view-catalog key.
        key: String,
    },
    /// A materialized view, by its catalog key (`schema.name` outside `public`).
    MaterializedView {
        /// The schema the view was resolved in.
        schema: String,
        /// The materialized-view catalog key.
        name: String,
    },
    /// A schema.
    Schema {
        /// Schema name.
        name: String,
    },
    /// A sequence, by its catalog key (`schema.name` outside `public`).
    Sequence {
        /// The sequence key.
        key: String,
        /// The schema the statement names it in, which the key must be filed in.
        schema: String,
    },
    /// A user-defined enum, composite or domain type.
    Type {
        /// Type name.
        name: String,
    },
    /// A domain.
    Domain {
        /// Domain name.
        name: String,
    },
}

impl CommentObject {
    /// A short `KIND name` rendering for `EXPLAIN`.
    #[must_use]
    pub fn describe(&self) -> String {
        let routine = |kind: &str, key: &str, routine: &ast::RoutineRef| {
            if routine.all_types.is_some() {
                format!(
                    "{kind} {}",
                    crate::executor::signature_display(key, routine.all_types.as_deref())
                )
            } else {
                format!("{kind} {key}")
            }
        };
        match self {
            Self::Table { schema, table } => {
                format!(
                    "TABLE {}",
                    crate::analyzer::qualified_display(schema, table)
                )
            },
            Self::Column {
                schema,
                table,
                column,
            } => format!(
                "COLUMN {}.{column}",
                crate::analyzer::qualified_display(schema, table)
            ),
            Self::Constraint {
                schema,
                table,
                name,
            } => format!(
                "CONSTRAINT {name} ON {}",
                crate::analyzer::qualified_display(schema, table)
            ),
            Self::Trigger {
                schema,
                table,
                name,
            } => format!(
                "TRIGGER {name} ON {}",
                crate::analyzer::qualified_display(schema, table)
            ),
            Self::Index { schema, name } => format!(
                "INDEX {}",
                schema.as_deref().map_or_else(
                    || name.clone(),
                    |s| crate::analyzer::qualified_display(s, name)
                )
            ),
            Self::Function { key, routine: r } => routine("FUNCTION", key, r),
            Self::Procedure { key, routine: r } => routine("PROCEDURE", key, r),
            Self::View { key } => format!("VIEW {key}"),
            Self::MaterializedView { name, .. } => format!("MATERIALIZED VIEW {name}"),
            Self::Schema { name } => format!("SCHEMA {name}"),
            Self::Sequence { key, .. } => format!("SEQUENCE {key}"),
            Self::Type { name } => format!("TYPE {name}"),
            Self::Domain { name } => format!("DOMAIN {name}"),
        }
    }
}

/// `ANALYZE` — table resolved, target columns resolved to ordinals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyzePlan {
    /// Resolved target table.
    pub table: TableSchema,
    /// Ordinals (into `table.columns`) to compute statistics for; never empty
    /// (the analyzer expands a bare `ANALYZE t` to every column).
    pub columns: Vec<usize>,
}

/// `CREATE TABLE` — validated for unique column names and name availability.
// Not `Eq`: `columns` carry `ast::ColumnDef`, whose `default`/`generated` hold `Expr` (PartialEq).
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTablePlan {
    /// Schema (namespace) to create the table in; `public` when unqualified.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Columns in declaration order.
    pub columns: Vec<ast::ColumnDef>,
    /// Resolved `PRIMARY KEY` / `UNIQUE` constraints to register (column-level + table-level),
    /// which the executor declares via `add_unique_constraint` so INSERT/UPDATE enforce them.
    pub unique_constraints: Vec<UniqueConstraintSpec>,
    /// Resolved `FOREIGN KEY` constraints to register via `add_foreign_key`; the parent
    /// table name is resolved to a `TableId` by the executor against the live catalog.
    pub foreign_keys: Vec<ForeignKeySpec>,
    /// Resolved `CHECK` constraints: the predicate's SQL text, persisted via
    /// `add_check_constraint` and re-parsed + enforced per row on later `INSERT`/`UPDATE`.
    pub check_constraints: Vec<CheckSpec>,
    /// Resolved column `DEFAULT`s as `(column name, default SQL text)`. Persisted in the
    /// column-default catalog and re-parsed to fill an omitted column on later `INSERT`.
    pub defaults: Vec<(String, String)>,
    /// Whether `IF NOT EXISTS` was given (the table may already exist).
    pub if_not_exists: bool,
    /// Whether this is a `CREATE TEMP`/`TEMPORARY TABLE`: [`schema`](Self::schema) is the session's
    /// non-durable temp schema (`nusadb_temp_<id>`), which the executor creates on demand before the
    /// table. `false` for an ordinary table.
    pub temporary: bool,
    /// `CREATE TABLE ... (LIKE src)` source table name, if any. The analyzer has already merged
    /// `src`'s columns into `columns`; the executor additionally copies `src`'s synthetic width /
    /// length checks so the declared width (lost by the runtime `ColumnType`) is preserved.
    pub like_source: Option<String>,
    /// The `LIKE` clause's `INCLUDING`/`EXCLUDING` options — which of the source's properties the
    /// executor copies beyond columns and width checks (defaults, user checks, keys/indexes,
    /// identity, generated expressions). All-false for the bare `LIKE` form.
    pub like_options: ast::LikeOptions,
    /// The temporary table's `ON COMMIT` disposition (see [`ast::OnCommit`]). Carried through the plan
    /// for completeness and diagnostics; the end-of-transaction action itself is fired by the wire
    /// layer, which owns the per-connection transaction boundaries. Always
    /// [`PreserveRows`](ast::OnCommit::PreserveRows) for an ordinary table.
    pub on_commit: ast::OnCommit,
    /// `INHERITS (parent[, ...])` parent table names (resolved, in order). The analyzer has already
    /// merged the parents' columns into [`columns`](Self::columns); the executor records the
    /// child→parent edges in the inheritance catalog so a query on a parent expands to its
    /// descendants. Empty for a non-inheriting table.
    pub inherits: Vec<String>,
    /// `PARTITION BY {RANGE|LIST|HASH} (col)` — this table is a partitioned parent (strategy + key
    /// column). The executor records it in the partition catalog; `INSERT` then routes to a partition.
    pub partition_by: Option<crate::ast::PartitionBy>,
    /// `PARTITION OF parent FOR VALUES FROM (lo) TO (hi)` — this table is a range partition. The
    /// analyzer merged the parent's columns into [`columns`](Self::columns); the executor validates
    /// the parent is partitioned, coerces `[from, to)` to the key type, and records the bound.
    pub partition_of: Option<PartitionOfPlan>,
}

/// A resolved `PARTITION OF parent FOR VALUES ...` bound.
#[derive(Debug, Clone, PartialEq)]
pub struct PartitionOfPlan {
    /// The partitioned parent table's name.
    pub parent: String,
    /// The schema the parent lives in (resolved at analysis), so the executor can record the
    /// child→parent inheritance edge under the schema-qualified key.
    pub parent_schema: String,
    /// This partition's bound (its kind is validated against the parent's strategy by the executor).
    pub bound: PartitionBoundPlan,
}

/// One element of a resolved range-partition bound tuple: a constant, or an unbounded marker
/// (`MINVALUE` sorts below every value, `MAXVALUE` above).
#[derive(Debug, Clone, PartialEq)]
pub enum RangeEdgePlan {
    /// A constant bound value.
    Value(crate::ast::Value),
    /// `MINVALUE` — below every value.
    MinValue,
    /// `MAXVALUE` — above every value.
    MaxValue,
}

/// A resolved partition bound (literals coerced to the key column type by the executor).
#[derive(Debug, Clone, PartialEq)]
pub enum PartitionBoundPlan {
    /// `[from, to)` key range, compared as a tuple for a multi-column key. Each side has one literal
    /// per key column.
    Range {
        /// Inclusive lower bound, one element per key column.
        from: Vec<RangeEdgePlan>,
        /// Exclusive upper bound, one element per key column.
        to: Vec<RangeEdgePlan>,
    },
    /// The explicit key value set this partition holds.
    List(Vec<crate::ast::Value>),
    /// Keys where `hash(key) mod modulus = remainder`.
    Hash {
        /// The modulus (shared by all hash partitions of the parent).
        modulus: u64,
        /// This partition's remainder.
        remainder: u64,
    },
    /// The catch-all partition: holds every row matching no sibling's bound.
    Default,
}

/// A resolved `CHECK` constraint.
///
/// Carries its name and the predicate's canonical SQL text. The predicate was type-checked
/// (boolean, columns exist) at analysis time; the text is what is persisted and re-parsed for
/// per-row enforcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSpec {
    /// Constraint name (generated if the user gave none).
    pub name: String,
    /// The predicate as canonical SQL text.
    pub predicate_sql: String,
    /// When the constraint is checked. Only an `EXCLUDE` constraint (a tagged
    /// [`predicate_sql`](Self::predicate_sql)) may be deferrable; a `CHECK` never is.
    pub deferral: ast::Deferral,
}

/// `CREATE MATERIALIZED VIEW name AS <select>` (logical).
///
/// `body` is the analyzed `SELECT`; `columns` is its derived output schema (name + type), with any
/// explicit column-name override already applied. Materialization (run the body, store the rows)
/// happens at execution.
#[derive(Debug, Clone, PartialEq)]
pub struct MaterializedViewPlan {
    /// The schema the view and its backing table live in.
    pub schema: String,
    /// Materialized view catalog key: its name, `schema.name` outside the default schema. The
    /// backing table is the table of that name in [`Self::schema`].
    pub name: String,
    /// Whether `OR REPLACE` was given (drop an existing view of the same name first).
    pub or_replace: bool,
    /// Whether `IF NOT EXISTS` was given: an existing view/table of the name makes this a no-op.
    pub if_not_exists: bool,
    /// Output schema: `(column name, type)` in projection order.
    pub columns: Vec<(String, ColumnType)>,
    /// The analyzed view body.
    pub body: Box<SelectPlan>,
    /// The view body as canonical SQL, persisted so `REFRESH` can re-execute it.
    pub definition_sql: String,
    /// `Some(base)` when the body is eligible for incremental view maintenance: a single base
    /// table, projection + filter only (no join/aggregate/distinct/group/window/limit), and stable
    /// (subquery- and volatile-free) expressions. The executor then maintains the view
    /// incrementally on writes to that table instead of requiring a full `REFRESH`. `None` =
    /// full-refresh-only.
    pub ivm_base: Option<IvmBase>,
    /// The `search_path` the body was resolved through, so a `REFRESH` from another session
    /// resolves it the same way.
    pub search_path: Vec<String>,
    /// The schema each function the body calls by its name alone resolved to: the view records
    /// these, and every later read of the body calls them.
    pub functions: crate::analyzer::NameBindings,
    /// The tables the body named, as it resolved them, so a `REFRESH` reads these and no other
    /// table of the same names.
    pub tables: Vec<BoundTable>,
    /// The views the body named, as it resolved them, so a `REFRESH` reads these and no other
    /// relation of the same names.
    pub views: Vec<BoundView>,
    /// The definition each of those views had as the body was analyzed, by catalog key: the
    /// creation goes ahead only over views that still have it.
    pub view_bodies: Vec<(String, String)>,
}

/// A table a materialized view's body named, as the view's creation resolved it: by identity, so a
/// table of the same name in another schema, or one made again under the name, is not taken for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundTable {
    /// The table's catalog id.
    pub id: nusadb_core::TableId,
    /// Its schema.
    pub schema: String,
    /// Its name.
    pub name: String,
}

/// A view a materialized view's body named, as the view's creation resolved it.
///
/// A view has no identity beyond its schema and name, so it is bound by those: `CREATE OR REPLACE
/// VIEW` keeps it, and a view of the name in another schema is not taken for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundView {
    /// Its schema.
    pub schema: String,
    /// Its name.
    pub name: String,
}

impl BoundView {
    /// The key the view catalog files it under: its bare name in the default schema, else
    /// `schema.name`.
    #[must_use]
    pub fn key(&self) -> String {
        if self.schema == nusadb_core::PUBLIC_SCHEMA {
            self.name.clone()
        } else {
            format!("{}.{}", self.schema, self.name)
        }
    }
}

/// The table an incrementally maintained materialized view follows.
///
/// It is recorded as the view's body resolved it when the view was created, by identity, so another
/// table of the same name, in another schema or a session's temporary one, is never taken for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IvmBase {
    /// The table's catalog id.
    pub id: nusadb_core::TableId,
    /// The schema the table lives in.
    pub schema: String,
    /// The table's name.
    pub name: String,
}

/// `CREATE MATERIALIZED VIEW` lowered for execution: the body is an executable operator tree.
#[derive(Debug, Clone, PartialEq)]
pub struct PhysicalMaterializedView {
    /// The schema the view and its backing table live in.
    pub schema: String,
    /// Materialized view catalog key: its name, `schema.name` outside the default schema. The
    /// backing table is the table of that name in [`Self::schema`].
    pub name: String,
    /// Whether `OR REPLACE` was given.
    pub or_replace: bool,
    /// Whether `IF NOT EXISTS` was given: an existing view/table of the name makes this a no-op.
    pub if_not_exists: bool,
    /// Output schema: `(column name, type)` in projection order.
    pub columns: Vec<(String, ColumnType)>,
    /// The lowered view body.
    pub body: Box<PhysicalOperator>,
    /// The view body as canonical SQL, persisted so `REFRESH` can re-execute it.
    pub definition_sql: String,
    /// `Some(base)` when the view is incrementally maintainable; see
    /// [`MaterializedViewPlan::ivm_base`].
    pub ivm_base: Option<IvmBase>,
    /// See [`MaterializedViewPlan::search_path`].
    pub search_path: Vec<String>,
    /// See [`MaterializedViewPlan::functions`].
    pub functions: crate::analyzer::NameBindings,
    /// See [`MaterializedViewPlan::tables`].
    pub tables: Vec<BoundTable>,
    /// See [`MaterializedViewPlan::views`].
    pub views: Vec<BoundView>,
    /// See [`MaterializedViewPlan::view_bodies`].
    pub view_bodies: Vec<(String, String)>,
}

/// `CREATE TABLE ... AS <select>`: an analyzed source query plus the derived table schema.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableAsPlan {
    /// Resolved schema to create the table in.
    pub schema: String,
    /// New table name.
    pub name: String,
    /// Derived schema: `(column name, type)` in projection order.
    pub columns: Vec<(String, ColumnType)>,
    /// The analyzed source query whose rows seed the table.
    pub body: Box<SelectPlan>,
    /// Whether `IF NOT EXISTS` was given (an existing table makes the statement a no-op).
    pub if_not_exists: bool,
}

/// `CREATE TABLE ... AS <select>` lowered for execution: the source query is an operator tree.
#[derive(Debug, Clone, PartialEq)]
pub struct PhysicalCreateTableAs {
    /// Resolved schema to create the table in.
    pub schema: String,
    /// New table name.
    pub name: String,
    /// Derived schema: `(column name, type)` in projection order.
    pub columns: Vec<(String, ColumnType)>,
    /// The lowered source query.
    pub body: Box<PhysicalOperator>,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
}

/// `ALTER <kind> name OWNER TO role`, with a relation's schema resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterOwnerPlan {
    /// The kind the statement names.
    pub kind: ast::OwnedKind,
    /// The schema of a relation (a table, view, materialized view or sequence) or of a routine; the
    /// default schema for any other kind.
    pub schema: String,
    /// The object's name: a relation's name within `schema`, any other object's catalog name (a
    /// routine's key).
    pub name: String,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
    /// The new owner.
    pub new_owner: ast::RoleSpec,
    /// A function or procedure as the statement named it, with its argument list if written.
    pub routine: Option<ast::RoutineRef>,
    /// Set for a type or domain whose name resolved to none: nothing is found, whatever another
    /// schema's type filed under the same text holds.
    pub missing: bool,
}

/// `DROP [MATERIALIZED] VIEW name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropViewPlan {
    /// View name.
    pub name: String,
    /// The schema the statement names the view in, which the key must be filed in. `None` for a
    /// drop that follows a dependency and already has the key.
    pub schema: Option<String>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
    /// The kind the statement names: `Some(true)` for `DROP MATERIALIZED VIEW`, `Some(false)` for
    /// `DROP VIEW`, `None` for a drop that follows a dependency and takes either.
    pub materialized: Option<bool>,
    /// `CASCADE`: the materialized views that read the view are dropped with it; without it they
    /// refuse the drop.
    pub cascade: bool,
}

/// `CREATE [OR REPLACE] TRIGGER ...` — a validated trigger ready to persist.
///
/// The `WHEN` guard and the action are kept as canonical SQL and re-analyzed (with `NEW`/`OLD`
/// substituted) when the trigger fires. The same struct is the analyzer's and the executor's view
/// (no lowering needed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTriggerPlan {
    /// The namespace of the table the trigger is attached to.
    pub schema: String,
    /// Trigger name (unique per table).
    pub name: String,
    /// Whether `OR REPLACE` was given (replace a same-named trigger on the table).
    pub or_replace: bool,
    /// The table the trigger is attached to.
    pub table: String,
    /// When the trigger fires relative to the write.
    pub timing: crate::ast::TriggerTiming,
    /// The events it fires on (one or more); never empty.
    pub events: Vec<crate::ast::TriggerEvent>,
    /// Per-row or per-statement granularity.
    pub for_each: crate::ast::TriggerForEach,
    /// The `WHEN (cond)` guard as raw SQL, or `None`.
    pub when: Option<String>,
    /// The triggered action as raw SQL (a single data statement).
    pub action: String,
}

/// `DROP TRIGGER [IF EXISTS] name ON table`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTriggerPlan {
    /// The namespace of the table the trigger is attached to.
    pub schema: String,
    /// Trigger name.
    pub name: String,
    /// The table the trigger is attached to.
    pub table: String,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// `ALTER TRIGGER name ON table RENAME TO new_name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterTriggerPlan {
    /// The namespace of the table the trigger is attached to.
    pub schema: String,
    /// Current trigger name.
    pub name: String,
    /// The table the trigger is attached to.
    pub table: String,
    /// The new trigger name.
    pub new_name: String,
}

/// `CREATE [OR REPLACE] PROCEDURE ...` — a validated stored procedure ready to persist.
///
/// The body is kept as canonical SQL (one or more `;`-separated data statements) and re-parsed +
/// run with `$1..$n` bound to the call arguments when the procedure is invoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateProcedurePlan {
    /// The schema the procedure is created in.
    pub schema: String,
    /// Procedure name (unique within its schema).
    pub name: String,
    /// Whether `OR REPLACE` was given.
    pub or_replace: bool,
    /// The number of declared `IN` parameters (the call must supply exactly this many arguments).
    pub param_count: usize,
    /// The `IN` parameter names, in declaration order, so a NusaScript body may reference them by
    /// name (`FOR i IN lo TO hi`) as well as positionally (`$1`..`$n`).
    pub param_names: Vec<String>,
    /// The `OUT` parameter names, in declaration order; `CALL` returns their final values.
    pub out_params: Vec<String>,
    /// Every declared parameter, in order, with its mode and type.
    pub params: Vec<RoutineParam>,
    /// The procedure body as raw SQL.
    pub body: String,
    /// What the body's names resolve through from now on: the search path in force.
    pub names: crate::analyzer::RoutineNames,
}

/// One declared parameter of a routine, as persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineParam {
    /// Parameter name.
    pub name: String,
    /// Declared type.
    pub ty: ColumnType,
    /// Direction.
    pub mode: crate::ast::ParamMode,
}

/// A routine a `DROP FUNCTION` / `DROP PROCEDURE` names, resolved against the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineTarget {
    /// The schema the routine was found in (or the one the statement named); `None` when an
    /// unqualified name resolved to no routine.
    pub schema: Option<String>,
    /// The schema as the statement wrote it, for messages.
    pub written_schema: Option<String>,
    /// Routine name.
    pub name: String,
    /// The input parameter types the statement listed, if it listed any.
    pub arg_types: Option<Vec<ColumnType>>,
    /// Every type the statement listed, `OUT` parameters' too, if it listed any.
    pub all_types: Option<Vec<ColumnType>>,
    /// Whether the statement wrote an entry of the list `OUT`.
    pub out_written: bool,
}

/// `DROP PROCEDURE [IF EXISTS] name [(types)] [, ...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropProcedurePlan {
    /// The procedures to drop, in order.
    pub routines: Vec<RoutineTarget>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// `CALL name(args)` — a procedure invocation with its arguments reduced to constants.
#[derive(Debug, Clone, PartialEq)]
pub struct CallPlan {
    /// The schema the procedure resolved to; `None` when no procedure of the name was found.
    pub schema: Option<String>,
    /// The procedure name.
    pub name: String,
    /// The constant argument values, one per parameter, in order.
    pub args: Vec<crate::ast::Value>,
    /// The output parameters' names and types: the columns of the row the `CALL` returns.
    pub outputs: Vec<(String, ColumnType)>,
}

/// `CREATE [OR REPLACE] FUNCTION ...` — a validated SQL scalar function ready to persist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateFunctionPlan {
    /// The schema the function is created in.
    pub schema: String,
    /// Function name (unique within its schema).
    pub name: String,
    /// Whether `OR REPLACE` was given.
    pub or_replace: bool,
    /// The number of declared parameters.
    pub param_count: usize,
    /// Declared parameter names, in order (lowercase-folded) — persisted so a call can bind arguments
    /// to the body's named references as well as `$1`..`$n`.
    pub param_names: Vec<String>,
    /// Declared parameter types, in order.
    pub param_types: Vec<ColumnType>,
    /// The implementation language (`SQL` or NusaScript).
    pub language: crate::ast::FunctionLanguage,
    /// The declared return type (persisted; a NusaScript call types to it and coerces its `RETURN`).
    pub return_type: ColumnType,
    /// Whether the return type was written `trigger` (stored as `TRIGGER`).
    pub returns_trigger: bool,
    /// The function body — a `SELECT <expr>` for `SQL`, or a `BEGIN … END` block for NusaScript.
    pub body: String,
    /// The declared volatility and null handling.
    pub attributes: crate::ast::FunctionAttributes,
    /// What the body's names resolve through from now on: the search path in force and, for a
    /// SQL function, what its names resolve to now.
    pub names: crate::analyzer::RoutineNames,
}

/// `DROP FUNCTION [IF EXISTS] name [(types)] [, ...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropFunctionPlan {
    /// The functions to drop, in order.
    pub routines: Vec<RoutineTarget>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// `CREATE POLICY` — a validated row-level-security policy ready to persist.
///
/// The `USING` / `WITH CHECK` predicates are kept as canonical SQL (already type-checked against the
/// table as boolean) and re-analyzed against the table when the policy is enforced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatePolicyPlan {
    /// The namespace of the table the policy governs, so the row cannot answer for a same-named
    /// table elsewhere.
    pub schema: String,
    /// Policy name (unique per table).
    pub name: String,
    /// The table the policy governs.
    pub table: String,
    /// `true` when persisting should replace any existing policy of this `name` (an `ALTER POLICY`
    /// lowered to a full row rewrite); `false` for `CREATE POLICY`, where a duplicate is an error.
    pub replace: bool,
    /// `true` for a permissive policy (grants access, `OR`-combined); `false` for a restrictive
    /// policy (narrows access, `AND`-combined on top of the permissive predicate).
    pub permissive: bool,
    /// The command the policy applies to.
    pub command: crate::ast::PolicyCommand,
    /// Roles the policy applies to; empty means `PUBLIC`.
    pub roles: Vec<String>,
    /// Whether the statement named `roles` (`CREATE POLICY`, or `ALTER POLICY ... TO`), so each
    /// must exist; an `ALTER POLICY` without `TO` keeps the list the policy has.
    pub roles_named: bool,
    /// `USING` row-visibility predicate as canonical SQL, or `None`.
    pub using: Option<String>,
    /// `WITH CHECK` write predicate as canonical SQL, or `None`.
    pub check: Option<String>,
    /// What the unqualified names of the predicates resolved to, which they mean wherever the
    /// policy filters.
    pub bindings: crate::analyzer::NameBindings,
}

/// `DROP POLICY [IF EXISTS] name ON table`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropPolicyPlan {
    /// The namespace of the table the policy is attached to — it must match where `CREATE POLICY`
    /// filed it, or the drop would silently miss.
    pub schema: String,
    /// Policy name.
    pub name: String,
    /// The table the policy is attached to.
    pub table: String,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// `ALTER POLICY name ON table RENAME TO new_name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePolicyPlan {
    /// The namespace of the table the policy is attached to, as `CREATE POLICY` filed it.
    pub schema: String,
    /// Current policy name.
    pub name: String,
    /// The table the policy is attached to.
    pub table: String,
    /// The new policy name.
    pub new_name: String,
}

/// The objects a `GRANT`/`REVOKE` names, after the analyzer has resolved what it can.
///
/// Explicitly named objects are canonicalized at analysis time, where the `search_path` lives.
/// The `ALL ... IN SCHEMA` forms cannot be: they mean "the objects that exist when the statement
/// runs", which only the executor can see, so the schema name is carried through instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantTargetsPlan {
    /// Named objects, resolved to canonical (schema-qualified where applicable) names.
    Objects(Vec<crate::ast::GrantObject>),
    /// `ALL TABLES IN SCHEMA s [, ...]`, expanded at execution.
    AllTablesInSchemas(Vec<String>),
    /// `ALL SEQUENCES IN SCHEMA s [, ...]`, expanded at execution.
    AllSequencesInSchemas(Vec<String>),
}

/// `GRANT privileges ON objects TO grantees [WITH GRANT OPTION]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantPlan {
    /// Privileges to grant; `None` is `ALL PRIVILEGES`, expanded per object kind at execution.
    pub privileges: Option<Vec<crate::ast::Privilege>>,
    /// Column-scoped privileges to grant (each validated to exist on the target tables).
    pub column_privileges: Vec<crate::ast::ColumnPrivilege>,
    /// The objects the privileges apply to.
    pub targets: GrantTargetsPlan,
    /// Who receives them.
    pub grantees: Vec<crate::ast::Grantee>,
    /// Whether the grantees may pass the privilege on.
    pub with_grant_option: bool,
}

/// `REVOKE [GRANT OPTION FOR] privileges ON objects FROM grantees [CASCADE | RESTRICT]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokePlan {
    /// Privileges to revoke; `None` is `ALL PRIVILEGES`.
    pub privileges: Option<Vec<crate::ast::Privilege>>,
    /// Column-scoped privileges to revoke.
    pub column_privileges: Vec<crate::ast::ColumnPrivilege>,
    /// The objects to revoke on.
    pub targets: GrantTargetsPlan,
    /// Who loses them.
    pub grantees: Vec<crate::ast::Grantee>,
    /// Revoke only the grant option, keeping the privilege.
    pub grant_option_for: bool,
    /// Whether dependent grants are revoked too (`CASCADE`) rather than refused (`RESTRICT`).
    pub cascade: bool,
}

/// `GRANT role[, ...] TO member[, ...] [WITH ADMIN OPTION]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRolePlan {
    /// Roles whose privileges flow to the members.
    pub roles: Vec<String>,
    /// Roles receiving membership.
    pub members: Vec<String>,
    /// Whether the members may grant this membership on.
    pub with_admin_option: bool,
}

/// `REVOKE [ADMIN OPTION FOR] role[, ...] FROM member[, ...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeRolePlan {
    /// Roles to remove membership in.
    pub roles: Vec<String>,
    /// Roles losing membership.
    pub members: Vec<String>,
    /// Revoke only the admin option, keeping the membership.
    pub admin_option_for: bool,
}

/// `CREATE ROLE | USER [IF NOT EXISTS] name [options]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateRolePlan {
    /// The role name.
    pub name: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// The attributes requested.
    pub options: crate::ast::RoleOptions,
    /// `IN ROLE r` — memberships granted immediately.
    pub in_role: Vec<String>,
}

/// `DROP ROLE | USER [IF EXISTS] name[, ...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropRolePlan {
    /// Roles to drop.
    pub names: Vec<String>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// `ALTER ROLE name [options]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterRolePlan {
    /// The role to alter.
    pub name: String,
    /// Attributes to change; unmentioned ones keep their stored value.
    pub options: crate::ast::RoleOptions,
}

/// `ALTER ROLE | USER name RENAME TO new_name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameRolePlan {
    /// The role to rename.
    pub name: String,
    /// Its new name.
    pub new_name: String,
}

/// `SET ROLE name | NONE` / `RESET ROLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetRolePlan {
    /// The role to assume, or `None` to return to the login role.
    pub role: Option<String>,
}

/// `CREATE [OR REPLACE] VIEW name AS <select>` — a non-materialized view.
///
/// Only its defining SQL is stored; querying it re-evaluates the body (inlined by the analyzer), so
/// there is no backing table and no derived schema to carry here.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one field per independent CREATE VIEW modifier, as on the statement itself"
)]
pub struct CreatePlainViewPlan {
    /// View name: its catalog key, schema-qualified outside the default schema.
    pub name: String,
    /// The schema the view is created in.
    pub schema: String,
    /// Whether `OR REPLACE` was given.
    pub or_replace: bool,
    /// Whether `IF NOT EXISTS` was given: an existing view/table of the name makes this a no-op.
    pub if_not_exists: bool,
    /// The view body as canonical SQL, stored so reads can re-parse and inline it.
    pub definition_sql: String,
    /// Explicit output column names from `CREATE VIEW name (cols) AS ...`, or empty to use the
    /// body's inferred projection names. Applied positionally when the view is inlined on read.
    pub columns: Vec<String>,
    /// `WITH CHECK OPTION` — persisted so a write through this view is checked against its `WHERE`.
    pub check_option: bool,
    /// What the body's unqualified names resolved to, recorded so the view reads the same
    /// relations wherever it is read.
    pub bindings: crate::analyzer::NameBindings,
    /// `WITH (security_invoker = true)`: the view reads its relations with its reader's rights;
    /// otherwise with its owner's.
    pub security_invoker: bool,
}

/// `ALTER VIEW [IF EXISTS] name SET | RESET (security_invoker)`, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterViewSecurityPlan {
    /// The view's catalog key; `None` when `IF EXISTS` found no view of the name.
    pub key: Option<String>,
    /// The name as the statement wrote it, for the notice of a missing view.
    pub written: String,
    /// Whether the view reads its relations with its reader's rights from now on.
    pub security_invoker: bool,
}

/// A resolved `PRIMARY KEY` / `UNIQUE` constraint to declare at `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniqueConstraintSpec {
    /// Catalog name for the constraint (and its backing unique index).
    pub name: String,
    /// The constrained columns, in declaration order (validated to exist).
    pub columns: Vec<String>,
    /// `true` for `PRIMARY KEY` (also enforces at-most-one-per-table), `false` for `UNIQUE`.
    pub primary: bool,
    /// `UNIQUE ... NULLS NOT DISTINCT` — `NULL` key values are treated as equal (at most one NULL
    /// row). Always `false` for a `PRIMARY KEY` (its columns are `NOT NULL`).
    pub nulls_not_distinct: bool,
    /// When the constraint is checked.
    pub deferral: ast::Deferral,
}

/// A resolved `FOREIGN KEY` constraint to declare at `CREATE TABLE`. The child columns
/// reference the parent table's primary key; the parent name is resolved to a `TableId` at execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeySpec {
    /// Catalog name for the constraint (and its backing child-side index).
    pub name: String,
    /// The referencing (child) columns, in order (validated to exist on the new table).
    pub columns: Vec<String>,
    /// The referenced (parent) table name.
    pub parent_table: String,
    /// Explicitly named referenced (parent) columns, or empty for "the parent's primary key".
    /// The executor rejects an explicit list that is not exactly the parent's primary key (v1
    /// references the PK only — silently redirecting to the PK would mis-enforce).
    pub referred_columns: Vec<String>,
    /// Action when a referenced parent row is deleted.
    pub on_delete: nusadb_core::FkAction,
    /// The referencing columns an `ON DELETE SET NULL (cols)` action sets, validated to be a
    /// subset of [`columns`](Self::columns). Empty means every referencing column.
    pub on_delete_set_columns: Vec<String>,
    /// Action when a referenced parent key is updated.
    pub on_update: nusadb_core::FkAction,
    /// When the constraint is checked.
    pub deferral: ast::Deferral,
}

/// A width or length check a column's new type implies, added by `ALTER COLUMN ... TYPE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeCheck {
    /// The check's (synthetic) constraint name.
    pub name: String,
    /// The predicate, as SQL over the column.
    pub predicate_sql: String,
    /// The code an existing row outside the bound is reported with: `22003` for an integer range,
    /// `22001` for a string length.
    pub sqlstate: &'static str,
}

/// `DROP TABLE` — validated for table existence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTablePlan {
    /// Schema (namespace) the table lives in; `public` when unqualified.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Whether `IF EXISTS` was given (the table may be absent).
    pub if_exists: bool,
    /// Whether `CASCADE` was given: referencing FOREIGN KEYs drop instead of blocking.
    pub cascade: bool,
}

/// `ALTER TABLE` — one resolved schema mutation against a resolved table.
///
/// `IF EXISTS` on a missing table, `ADD COLUMN IF NOT EXISTS` on an existing
/// column, and `DROP COLUMN IF EXISTS` on a missing column all collapse to
/// [`AlterTablePlan::Noop`] at analysis time, so the executor never re-checks
/// those conditions.
// Not `Eq`: `Apply.op` is `AlterColumnOp`, which can carry an `Expr`-bearing `ColumnDef`.
#[derive(Debug, Clone, PartialEq)]
pub enum AlterTablePlan {
    /// Apply `op` to the resolved `table` (its pre-alter schema).
    Apply {
        /// The target table's schema *before* the alteration. The executor
        /// decodes existing rows with this schema when a rewrite is required.
        table: TableSchema,
        /// The single operation to apply.
        op: AlterColumnOp,
    },
    /// An `IF [NOT] EXISTS` guard made the statement a no-op. The executor raises the notice
    /// that says so: `code` and `message` as [`crate::notice`] sends them.
    Noop {
        /// The notice's SQLSTATE (`00000` for a missing object, `42701` for an existing column).
        code: &'static str,
        /// The notice's text.
        message: String,
    },
    /// `ALTER MATERIALIZED VIEW name RENAME TO ...` where no table holds `name`: the name may still
    /// hold another relation (a view or a sequence), which the executor refuses with `42809`, `IF
    /// EXISTS` or not. Otherwise the name holds nothing: `42P01`, or with `if_exists` a notice.
    RenameMissingMaterializedView {
        /// The schema the name was resolved in.
        schema: String,
        /// The name, as the statement wrote it.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER TABLE | VIEW | SEQUENCE | INDEX name RENAME TO new_name` where no table holds `name`:
    /// a view, a sequence or an index may, which the executor finds, checks and renames (a view) or
    /// refuses (a sequence or an index, whose names the engine keeps fixed).
    RenameRelation(RenameRelationPlan),
    /// `ADD COLUMN` with constraints of its own: the column is added (`add`), then each constraint
    /// (`AddCheck` / `AddForeignKey` / `AddUniqueConstraint`, analyzed against the table with the
    /// new column), all in the same statement, so a constraint the existing rows break leaves no
    /// column behind.
    AddColumnWithConstraints {
        /// The `ADD COLUMN` itself.
        add: Box<Self>,
        /// The constraints, in declaration order.
        constraints: Vec<Self>,
    },
    /// `ENABLE`/`DISABLE ROW LEVEL SECURITY` — toggle the table's row-level-security flag in the
    /// SQL-layer catalog. Not a storage-engine schema change, so it does not flow through the
    /// `AlterOp` treaty path.
    SetRls {
        /// The namespace the target table lives in, so the marker is written where it belongs.
        schema: String,
        /// The target table's name (already resolved to exist at analysis time).
        table: String,
        /// `true` to enable row-level security, `false` to disable it.
        enabled: bool,
    },
    /// `FORCE`/`NO FORCE ROW LEVEL SECURITY`: whether the table's owner is subject to its
    /// policies, kept in the SQL-layer catalog beside the enabled flag.
    SetRlsForce {
        /// The namespace the target table lives in.
        schema: String,
        /// The target table's name (already resolved to exist at analysis time).
        table: String,
        /// `true` for `FORCE`, `false` for `NO FORCE`.
        force: bool,
    },
    /// `{ENABLE|DISABLE} TRIGGER {name|ALL}` — flip a trigger's enabled flag in the SQL-layer
    /// trigger catalog. Not a storage-engine schema change.
    SetTriggerEnabled {
        /// The namespace the target table lives in.
        schema: String,
        /// The target table's name (already resolved to exist at analysis time).
        table: String,
        /// The trigger to toggle, or `None` for every trigger on the table.
        name: Option<String>,
        /// `true` to enable, `false` to disable.
        enabled: bool,
    },
    /// `ADD [CONSTRAINT name] PRIMARY KEY/UNIQUE (cols)` — the executor first validates that
    /// the table's existing rows satisfy the constraint, then registers it. Not a row rewrite, so it
    /// does not flow through the `AlterOp` treaty path.
    AddUniqueConstraint {
        /// Target table schema (used to validate existing rows and resolve the column ordinals).
        table: TableSchema,
        /// The constraint name (generated from the table and columns if the user gave none).
        name: String,
        /// The key column names, in declaration order.
        columns: Vec<String>,
        /// `true` for `PRIMARY KEY` (key columns must also be non-`NULL`), `false` for `UNIQUE`.
        primary: bool,
        /// `UNIQUE ... NULLS NOT DISTINCT` — `NULL` key values are treated as equal (`false` for a
        /// `PRIMARY KEY`).
        nulls_not_distinct: bool,
        /// When the constraint is checked.
        deferral: ast::Deferral,
    },
    /// `ADD [CONSTRAINT name] FOREIGN KEY (cols) REFERENCES parent (...)` — the executor
    /// registers the FK, then validates that the table's existing rows reference live parent rows.
    AddForeignKey {
        /// Target (child) table schema — used to validate existing rows after registration.
        table: TableSchema,
        /// The resolved foreign-key spec (child columns already validated to exist).
        fk: ForeignKeySpec,
    },
    /// `ADD [CONSTRAINT name] CHECK (expr)` — the executor validates the table's existing
    /// rows against `predicate`, then persists `predicate_sql` so later writes re-parse and enforce
    /// it. A row passes when the predicate is `TRUE` or `NULL` (only `FALSE` fails).
    AddCheck {
        /// Target table schema — used to validate existing rows after registration.
        table: TableSchema,
        /// The constraint name (generated if the user gave none).
        name: String,
        /// The predicate's canonical SQL text (persisted in the constraint catalog).
        predicate_sql: String,
        /// The type-checked predicate, evaluated against each existing row to validate the ADD.
        predicate: TypedExpr,
    },
    /// `ADD [CONSTRAINT name] EXCLUDE ...`: the executor validates that no two existing rows
    /// conflict, then persists the constraint's stored form (see `parser::exclusion`).
    AddExclusion {
        /// Target table schema.
        table: TableSchema,
        /// The constraint name (generated if the user gave none).
        name: String,
        /// The constraint's stored form, persisted in the constraint catalog.
        spec_sql: String,
        /// When the constraint is checked.
        deferral: ast::Deferral,
    },
    /// `ALTER CONSTRAINT name [NOT] DEFERRABLE [INITIALLY ...]`: change when a `PRIMARY KEY`,
    /// `UNIQUE`, `FOREIGN KEY` or `EXCLUDE` constraint is checked (and its partition copies').
    AlterConstraint {
        /// Target table schema.
        table: TableSchema,
        /// The constraint name.
        name: String,
        /// The new timing.
        deferral: ast::Deferral,
    },
    /// `DROP CONSTRAINT [IF EXISTS] name` — drop a named constraint and its backing index.
    DropConstraint {
        /// Target table id.
        table: nusadb_core::TableId,
        /// The constraint name.
        name: String,
        /// Whether `IF EXISTS` was given (a missing constraint is then a no-op).
        if_exists: bool,
    },
    /// `ATTACH PARTITION child FOR VALUES <bound>` — make an existing standalone table a partition
    /// of `parent`. The executor validates the bound (kind matches the parent's strategy, no overlap)
    /// and that every existing child row falls within the bound, then records it.
    AttachPartition {
        /// The partitioned parent's schema (its key column drives bound coercion).
        parent: TableSchema,
        /// The child table's schema (its columns were checked to match the parent's).
        partition: TableSchema,
        /// The partition bound, its constants already extracted.
        bound: PartitionBoundPlan,
    },
    /// `DETACH PARTITION child` — detach `partition` from `parent`, making it an independent table.
    DetachPartition {
        /// The partitioned parent's name.
        parent: String,
        /// The schema the parent lives in (for the schema-qualified inheritance-edge key).
        parent_schema: String,
        /// The partition to detach.
        partition: String,
        /// The schema the partition lives in.
        partition_schema: String,
    },
    /// `RENAME TO name` — rename the table in the catalog (no row rewrite).
    RenameTable {
        /// Target table id.
        table: nusadb_core::TableId,
        /// The new table name (validated free at analysis time).
        name: String,
        /// The table's schema, and its name *before* the rename, schema-qualified. Access control
        /// keys objects by this name, so the executor needs the old spelling to move the ownership
        /// and grant rows across — otherwise the renamed table reads as unowned (superuser-only)
        /// and its grants stay behind for whatever next takes the old name.
        from: String,
        /// The schema the table lives in; the rename keeps it, so the new key is `schema.name`.
        schema: String,
        /// The table's bare name before the rename, for the catalogs keyed by `(schema, name)`
        /// whose rows travel with the table.
        old: String,
        /// The statement the rename was written as: `ALTER MATERIALIZED VIEW` requires a
        /// materialized view, and the statement's command tag follows it.
        written: crate::ast::RenamedAs,
    },
}

/// A rename of a relation no table holds the name of ([`AlterTablePlan::RenameRelation`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameRelationPlan {
    /// The schema the name was resolved in.
    pub schema: String,
    /// Whether the statement named the schema: a bare name may also find an index of a table
    /// of another schema on the search path.
    pub qualified: bool,
    /// The name, as the statement wrote it.
    pub name: String,
    /// The new name (checked against the system catalog names at analysis).
    pub new_name: String,
    /// The statement it was written as.
    pub written: crate::ast::RenamedAs,
    /// `IF EXISTS`.
    pub if_exists: bool,
}

/// A resolved single `ALTER TABLE` action.
///
/// Column references are resolved to ordinals against the pre-alter schema so
/// the executor can rewrite rows without consulting the catalog again. Only the
/// operations the [`AlterOp`](nusadb_core::AlterOp) treaty models are
/// representable; column `DEFAULT` and constraint actions are rejected earlier
/// (the catalog has no column-default or analysis-time constraint hook yet).
// Not `Eq`: `AddColumn` carries `ast::ColumnDef`, whose `default`/`generated` hold `Expr`.
#[derive(Debug, Clone, PartialEq)]
pub enum AlterColumnOp {
    /// `ADD COLUMN` — append `column`. Existing rows gain a trailing slot
    /// (`NULL`, or rejected at execution if the column is `NOT NULL` and the
    /// table is non-empty, since there is no default to backfill).
    AddColumn(ast::ColumnDef),
    /// `DROP COLUMN` at ordinal `index`. The indexes and constraints of the table that involve
    /// the column go with it.
    DropColumn {
        /// Ordinal of the column to remove.
        index: usize,
        /// `CASCADE`: also drop what depends on the column from outside the table (another
        /// table's foreign key, a view, a policy, a trigger); without it those refuse the drop.
        cascade: bool,
    },
    /// `RENAME COLUMN` — catalog-only (no row rewrite).
    RenameColumn {
        /// Ordinal of the column to rename.
        index: usize,
        /// New column name.
        to: String,
    },
    /// `ALTER COLUMN … SET DATA TYPE` — each row's value at `index` is cast to
    /// `ty` and re-encoded.
    SetType {
        /// Ordinal of the column to retype.
        index: usize,
        /// New physical type.
        ty: ColumnType,
        /// The new type's width or length checks; they replace the ones the old type implied.
        checks: Vec<TypeCheck>,
    },
    /// `ALTER COLUMN … SET NOT NULL` — validated (no existing `NULL`s) then a
    /// catalog-only flag change.
    SetNotNull {
        /// Ordinal of the column to mark `NOT NULL`.
        index: usize,
    },
    /// `ALTER COLUMN … DROP NOT NULL` — catalog-only.
    DropNotNull {
        /// Ordinal of the column to make nullable.
        index: usize,
    },
    /// `ALTER COLUMN … SET DEFAULT <expr>` — upsert the column's default in the column-default
    /// catalog. Validated assignable + subquery-free at analysis time.
    SetDefault {
        /// The column whose default is being set.
        column: String,
        /// The default's canonical SQL text to persist.
        default_sql: String,
    },
    /// `ALTER COLUMN … DROP DEFAULT` — remove the column's default from the catalog.
    DropDefault {
        /// The column whose default is being removed.
        column: String,
    },
}

/// `INSERT` — table resolved, target columns resolved, rows type-checked.
#[derive(Debug, Clone, PartialEq)]
pub struct InsertPlan {
    /// Resolved target table.
    pub table: TableSchema,
    /// Ordinals (into `table.columns`) each supplied value maps to.
    pub columns: Vec<usize>,
    /// Where the rows to insert come from: literal `VALUES` or a `SELECT`.
    pub source: InsertSource,
    /// `RETURNING` output columns, resolved against the inserted row's columns. Empty when
    /// the statement has no `RETURNING` clause (then the result is a row count, not a row set).
    pub returning: Vec<Projection>,
    /// Row-level-security `WITH CHECK` predicate every inserted row must satisfy, resolved
    /// against the table's columns. `None` for a superuser or an RLS-free table; `FALSE` (default
    /// deny) when RLS is on but no `INSERT`/`ALL` policy grants the write.
    pub rls_check: Option<TypedExpr>,
    /// `WITH CHECK OPTION` predicate — the view's `WHERE`, resolved against the base table's columns —
    /// that every row inserted *through a checked view* must satisfy, else the write is rejected
    /// (`44000`). `None` for a direct-table INSERT or a view without the option.
    pub view_check: Option<ViewCheck>,
    /// `OVERRIDING {SYSTEM | USER} VALUE`, or `None` when absent. `SystemValue` lets an explicit value
    /// override a `GENERATED ALWAYS AS IDENTITY` column; `UserValue` makes a `GENERATED BY DEFAULT`
    /// identity ignore the supplied value and use its sequence.
    pub overriding: Option<crate::ast::Overriding>,
    /// The `ON CONFLICT` clause, or `None` for a plain `INSERT`. `DoNothing` skips a row
    /// that would violate a `PRIMARY KEY`/`UNIQUE` constraint; `DoUpdate` updates the existing
    /// conflicting row instead (upsert).
    pub on_conflict: Option<OnConflictPlan>,
}

/// The resolved `ON CONFLICT` action of an `INSERT`.
#[derive(Debug, Clone, PartialEq)]
pub enum OnConflictPlan {
    /// `DO NOTHING` — silently skip a row that would violate a `PRIMARY KEY`/`UNIQUE` constraint.
    /// A stated conflict target (`ON CONFLICT (cols)` / `ON CONSTRAINT name`) is validated by the
    /// executor to name a real unique/primary-key arbiter, even when no row actually collides;
    /// `None` is the bare `DO NOTHING`, which needs no arbiter.
    DoNothing {
        /// The stated conflict arbiter, validated by the executor to name a real unique/primary-key
        /// constraint; `None` for a bare `DO NOTHING`, which arbitrates on any unique conflict.
        target: Option<ConflictArbiter>,
    },
    /// `DO UPDATE SET ... [WHERE ...]` — update the existing conflicting row from the proposed one.
    DoUpdate {
        /// The conflict arbiter; the executor resolves it to the matching `PRIMARY KEY`/`UNIQUE`
        /// constraint whose key the proposed row collides on.
        target: ConflictArbiter,
        /// `SET` assignments as `(target-column ordinal, value)`. Each value is resolved against the
        /// combined scope — the existing row's columns at ordinals `[0, n)` and the proposed
        /// (`EXCLUDED`) row's columns at `[n, 2n)`, where `n = table.columns.len()`.
        assignments: Vec<(usize, TypedExpr)>,
        /// Optional `WHERE` predicate over the same combined scope; the update is applied only when
        /// it evaluates to `TRUE`.
        filter: Option<TypedExpr>,
        /// For a session under row-level security, the `USING` predicate of the table's UPDATE
        /// and SELECT policies over the existing row (ordinals `[0, n)`): a conflicting row it
        /// does not accept is refused with `42501` before the `WHERE` or a `SET` value is
        /// evaluated on it.
        rls_using: Option<Box<TypedExpr>>,
        /// For a session under row-level security, the UPDATE policies' `WITH CHECK` and the
        /// SELECT policies' `USING` over the updated row (ordinals `[0, n)`): an updated row
        /// that fails it is refused with `42501`.
        rls_update_check: Option<Box<TypedExpr>>,
    },
}

/// How an `ON CONFLICT DO UPDATE` names the unique constraint to arbitrate on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictArbiter {
    /// `ON CONFLICT (col, ...)` — the target columns' ordinals; the executor checks they form a
    /// declared `PRIMARY KEY`/`UNIQUE` key.
    Columns(Vec<usize>),
    /// `ON CONFLICT (col, ...) WHERE pred`: the target columns' ordinals plus the inference
    /// predicate (SQL text, type-checked against the table). The executor picks a unique index over
    /// those columns whose own predicate the inference predicate implies (a full unique index or
    /// key constraint over them also qualifies).
    ColumnsWhere(Vec<usize>, String),
    /// `ON CONFLICT ON CONSTRAINT name` — a named constraint the executor looks up.
    Constraint(String),
}

/// The row source of an `INSERT`.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `INSERT ... VALUES` — one typed expression tuple per row; each row has `columns.len()`
    /// entries, evaluated against an empty input row. A `None` entry is an explicit `DEFAULT`
    /// cell: the executor fills it from the target column's default/serial/NULL at insert time.
    Values(Vec<Vec<Option<TypedExpr>>>),
    /// `INSERT ... SELECT` — rows produced by a subquery whose output columns align with the
    /// target `columns`. Carries the logical [`SelectPlan`]; the executor lowers it with
    /// [`plan_select`](crate::planner::plan_select) and runs it (an `INSERT` is not a hot path).
    Select(Box<SelectPlan>),
}

/// `SELECT` — source resolved, projection and predicates type-checked.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent plan property (DISTINCT/WITH TIES/post-projection sort), not a state machine"
)]
pub struct SelectPlan {
    /// Resolved base source table; `None` for a `SELECT` without `FROM` or one whose base source is
    /// a CTE (see `from_cte`).
    pub table: Option<TableSchema>,
    /// Inline `VALUES` rows for a `(VALUES ...) AS x` derived-table base; empty for every other plan.
    /// When non-empty, the planner emits a [`PhysicalOperator::Values`] as the base source (in place
    /// of `OneRow`/`SeqScan`), and `projection` selects from those columns. Each row has the same
    /// arity as the others; the column types are unified per column at analysis time.
    pub values: Vec<Vec<TypedExpr>>,
    /// Set-operation source for a `(SELECT ... UNION ...) AS x` derived-table base; `None` for every
    /// other plan. When `Some`, the planner emits a [`PhysicalOperator::SetOperation`] as the base
    /// source, and `projection` selects from its output columns. Mutually exclusive with `table`,
    /// `from_cte`, and `values`.
    pub set_op_source: Option<Box<SetOpPlan>>,
    /// `WITH`-clause base source: when the `FROM` base names a non-recursive CTE, this holds
    /// the CTE's already-planned `SELECT`, inlined by the planner in place of a `SeqScan`. Its output
    /// columns (in projection order) form the base scope. Mutually exclusive with `table`.
    pub from_cte: Option<Box<Self>>,
    /// Joins applied left-to-right onto `table`. Empty for the single-table
    /// (or no-`FROM`) case. Column ordinals throughout the plan index the
    /// concatenated joined row `[table cols ++ join0 cols ++ ...]`.
    pub joins: Vec<JoinPlan>,
    /// `SELECT DISTINCT` — when set, duplicate output rows are removed after
    /// projection. Mutually exclusive with `distinct_on`.
    pub distinct: bool,
    /// `SELECT DISTINCT ON (keys)` — when non-empty, keep the first source row per distinct
    /// `keys` tuple (evaluated against the source row, ordered by `order_by`). Empty otherwise.
    pub distinct_on: Vec<TypedExpr>,
    /// Output columns, in order. After scalar aggregation, projection
    /// expressions reference computed aggregates via
    /// [`TypedExprKind::AggregateRef`].
    pub projection: Vec<Projection>,
    /// `WHERE` predicate (guaranteed boolean-typed).
    pub filter: Option<TypedExpr>,
    /// `ORDER BY` keys, in priority order. For an aggregated `SELECT` these
    /// reference the synthesized post-aggregation row (see `aggregates`).
    pub order_by: Vec<OrderByKey>,
    /// When `true`, the `order_by` keys reference the PROJECTED output row (each rewritten to a
    /// [`TypedExprKind::Column`] of its output position) and the sort runs above the projection —
    /// used when a key is the set-returning SELECT item, whose values exist only after `ProjectSet`
    /// expands them. `false` for the ordinary source-row sort below the projection.
    pub sort_after_projection: bool,
    /// `LIMIT` row cap.
    pub limit: Option<u64>,
    /// `OFFSET` — rows to skip before `LIMIT`. `None` for none.
    pub offset: Option<u64>,
    /// `GROUP BY` key expressions (evaluated against source rows). When
    /// non-empty the planner inserts a [`PhysicalOperator::GroupAggregate`].
    /// For `ROLLUP`/`CUBE`/`GROUPING SETS` this is the *union* of every column
    /// mentioned by any grouping set (see `grouping_sets`).
    pub group_keys: Vec<TypedExpr>,
    /// `ROLLUP`/`CUBE`/`GROUPING SETS`. Empty for a plain `GROUP BY`.
    /// When non-empty, each entry is the set of indices into `group_keys` that
    /// the grouping set activates; columns absent from a set are emitted as
    /// `NULL`. The planner inserts a [`PhysicalOperator::GroupingSetsAggregate`].
    pub grouping_sets: Vec<Vec<usize>>,
    /// Window functions extracted from the projection. When
    /// non-empty the planner inserts a [`PhysicalOperator::Window`] that appends
    /// one column per entry; the projection references them by appended ordinal.
    /// Mutually exclusive with aggregation in v1.
    pub windows: Vec<WindowExpr>,
    /// `HAVING` predicate, applied to the post-aggregation rows. References the
    /// synthesized row via [`TypedExprKind::AggregateRef`].
    pub having: Option<TypedExpr>,
    /// Aggregate calls collected from the projection (and `HAVING`/`ORDER BY`).
    /// When `group_keys` is empty but this is non-empty, the `SELECT` is a
    /// *scalar aggregate* (one global group) and the planner inserts a
    /// [`PhysicalOperator::ScalarAggregate`]. Either way the aggregation
    /// operator's output row is laid out as `[group keys ++ aggregate
    /// results]`, and projection/`HAVING`/`ORDER BY` reference its columns via
    /// [`TypedExprKind::AggregateRef`].
    pub aggregates: Vec<AggregateCall>,
    /// Secondary indexes available on the base `table`, resolved to column ordinals. The
    /// planner consults these to replace the base `SeqScan` with a [`PhysicalOperator::IndexScan`]
    /// when a `WHERE` predicate maps onto one. Empty when the base is a CTE, has no indexes, or the
    /// catalog does not expose any.
    pub indexes: Vec<IndexMeta>,
    /// The base table's ANALYZE statistics, when available. The planner uses them for
    /// cost-based plan selection: currently the index-vs-sequential-scan choice, for the base
    /// scan alone and for a conjunct pushed onto it below a join. `None` for a CTE base, an
    /// un-analyzed table, or a catalog that exposes no stats (then planning is heuristic).
    pub table_stats: Option<nusadb_core::TableStats>,
    /// The base table's `O(1)` approximate live-row count, when the catalog exposes one — the
    /// vectorized-routing cardinality fallback used when [`table_stats`](Self::table_stats) is
    /// absent (no `ANALYZE`), so a scan of a large un-analyzed table still vectorizes. `None` for a
    /// CTE base, a join, or a catalog with no cheap estimate. A routing hint only, never a
    /// correctness input.
    pub approx_scan_rows: Option<u64>,
    /// `WITH RECURSIVE` CTEs this query introduces. Each is materialized to a fixpoint
    /// before the body runs and bound to its synthetic table id; the body and the recursive term
    /// reference it as a table. Empty for a query with no recursive CTE.
    pub recursive_ctes: Vec<RecursiveCteDef>,
    /// Data-modifying CTEs this query introduces. Each runs once before the body and its
    /// `RETURNING` rows are bound to its synthetic table id; the body (and later siblings) reference
    /// it as a table. Empty for a query with no data-modifying CTE.
    pub modifying_ctes: Vec<ModifyingCteDef>,
    /// `SELECT ... FOR UPDATE` / `FOR SHARE` row lock. `Some` only for the supported shape —
    /// a single base table with no join/aggregate/grouping/window/distinct and a subquery-free
    /// predicate — validated by the analyzer; the planner wraps the pipeline in a
    /// [`PhysicalOperator::LockRows`] that locks each matched base row before output; the first
    /// `bool` is `SKIP LOCKED` (skip rows another transaction holds locked instead of conflicting),
    /// the second is `NOWAIT` (report a held row as `lock_not_available` rather than a retryable
    /// serialization conflict). At most one of the two is set. `None` = no row locking.
    pub row_lock: Option<(nusadb_core::engine::RowLockMode, bool, bool)>,
    /// The lock targets when [`row_lock`](Self::row_lock) covers an inheritance parent whose scan
    /// expanded over its descendants: the parent plus each kept descendant. Empty for the ordinary
    /// single-table lock, whose one target is [`table`](Self::table).
    pub lock_tables: Vec<TableSchema>,
    /// `TABLESAMPLE` on the base table: keep each scanned row with probability `percent/100`
    /// before any filter runs (the reference engine's sampling point). `None` = read every row.
    pub sample: Option<ast::TableSample>,
    /// `WITH ORDINALITY` on a `FROM` set-returning function: when `true`, this plan is a
    /// set-returning derived table whose `ProjectSet` appends a 1-based `ordinality` column. The
    /// analyzer sets it only for such a derived table (and requires a set-returning projection);
    /// `false` for every other plan.
    pub ordinality: bool,
    /// Extra columns a set-returning function in the projection appends after its primary output
    /// column, in order — the types only. A *pair* function (`jsonb_each`) contributes one (the
    /// value column beside its key); a multi-array `UNNEST(a, b, ...)` contributes one per further
    /// array; every other plan contributes none (empty). The analyzer fills it only when such a call
    /// is the last select-list item, so the appended columns land directly beside the primary.
    pub extra_columns: Vec<ColumnType>,
    /// `FETCH FIRST n ROWS WITH TIES`: when `true`, the row cap in `limit` keeps,
    /// in addition to the first `limit` rows, every following row that ties the last kept row on the
    /// `ORDER BY` keys. The analyzer sets it only for a query with an `ORDER BY` and no
    /// `DISTINCT`/`DISTINCT ON`/set-returning projection (those change row identity above the sort);
    /// `false` for a plain `FETCH ... ONLY` / `LIMIT`.
    pub limit_with_ties: bool,
}

/// A `WITH RECURSIVE` CTE: a base term unioned with a recursive term that references the CTE
/// itself, evaluated to a fixpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct RecursiveCteDef {
    /// Synthetic table id the CTE is bound to (reserved high range).
    pub id: nusadb_core::TableId,
    /// The non-recursive base term.
    pub base: Box<SelectPlan>,
    /// The recursive term, which scans the CTE's working set.
    pub recursive: Box<SelectPlan>,
    /// `UNION ALL` (keep duplicates) vs `UNION` (distinct rows only).
    pub union_all: bool,
    /// Its place among the CTEs of its `WITH`, which orders it among the ones computed before the
    /// statement's body (see [`ModifyingCteDef::at`]).
    pub at: usize,
}

/// A data-modifying CTE: `WITH x AS (INSERT/UPDATE … RETURNING …)`.
///
/// The statement runs once at execution; its RETURNING rows are bound to the synthetic table `id` so
/// the outer query (and later siblings) read them as a relation.
#[derive(Debug, Clone, PartialEq)]
pub struct ModifyingCteDef {
    /// Synthetic table id the CTE's RETURNING rows are bound to (reserved high range).
    pub id: nusadb_core::TableId,
    /// The data-modifying statement's logical plan (`LogicalPlan::Insert`/`Update`), planned and run
    /// once; its `RETURNING` rows form the relation.
    pub plan: Box<LogicalPlan>,
    /// Its place among the CTEs of its `WITH`. The CTEs computed before the body, recursive ones and
    /// ones run once, are computed in this order, so each can read the ones declared before it.
    pub at: usize,
}

/// A base-table index, resolved for planning: its name plus the table-column ordinals or the key
/// expressions it keys, in index order. The resolved form of [`crate::analyzer::IndexInfo`].
#[derive(Debug, Clone, PartialEq)]
pub struct IndexMeta {
    /// Index name, passed to [`PhysicalOperator::IndexScan`] and resolved to an `IndexId` at exec.
    pub name: String,
    /// Key column ordinals into `table.columns`, in index order. Empty for an index keyed on
    /// expressions.
    pub columns: Vec<usize>,
    /// The key expressions, resolved against the table, for an index keyed on expressions; empty
    /// for a column index. A query predicate on the same expression can use the index.
    pub key_exprs: Vec<TypedExpr>,
    /// Whether the index enforces key uniqueness (from [`crate::analyzer::IndexInfo::unique`]).
    pub unique: bool,
    /// A partial index's predicate as its top-level `AND` conjuncts, resolved against the table and
    /// constant-folded; `None` for an index over every row. A scan may use a partial index only
    /// when the query's `WHERE` implies every conjunct (`planner::implication`).
    pub predicate: Option<std::sync::Arc<[TypedExpr]>>,
}

/// One resolved join in a [`SelectPlan`].
#[derive(Debug, Clone, PartialEq)]
pub struct JoinPlan {
    /// The joined-in relation's schema. For a named table this is the catalog schema; for a derived
    /// table `JOIN (SELECT ...) AS x` it is the subquery's projection schema (qualified by the
    /// alias), and the rows come from `input_cte` rather than a table scan.
    pub table: TableSchema,
    /// Join kind (`INNER` / `LEFT`).
    pub kind: ast::JoinKind,
    /// `ON` predicate (boolean-typed), resolved against the columns of the
    /// base table through this join's table.
    pub on: TypedExpr,
    /// `USING`/`NATURAL` merged-column `(kept-left, hidden-right)` ordinal pairs over the
    /// concatenated `[left ++ right]` row. The executor surfaces each merge as `coalesce(left,
    /// right)` (filling the left slot from the right when the left is NULL), which is correct for a
    /// RIGHT/FULL join's unmatched rows and a no-op for INNER/LEFT. Empty for `ON`/`CROSS` joins.
    pub coalesce: Vec<(usize, usize)>,
    /// Secondary indexes on the joined table, resolved to its own column ordinals, so the planner
    /// can serve a `WHERE` conjunct pushed onto this side from an index instead of a full scan.
    /// Empty for a derived-table input or a table without indexes.
    pub indexes: Vec<IndexMeta>,
    /// The joined table's ANALYZE statistics, when available, gating the index-vs-scan choice
    /// for a conjunct pushed onto this side. `None` for a derived input or an un-analyzed table.
    pub table_stats: Option<nusadb_core::TableStats>,
    /// For a derived-table join input `JOIN (SELECT ...) AS x`, the inlined subquery plan whose
    /// output forms this join's right side; `None` for a named table (scanned via `table`).
    pub input_cte: Option<Box<SelectPlan>>,
    /// `true` for a `JOIN LATERAL (SELECT ...)` whose subquery may reference columns from the FROM
    /// items to its left — the right side is re-executed per left row. Always has an
    /// `input_cte`; lowers to [`PhysicalOperator::LateralJoin`] rather than a materialized join.
    pub lateral: bool,
}

/// One output column of a [`SelectPlan`].
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    /// The expression producing this column's value.
    pub expr: TypedExpr,
    /// The output column name (alias, source column name, or `?column?`).
    pub name: String,
}

/// One `ORDER BY` sort key of a [`SelectPlan`].
#[derive(Debug, Clone, PartialEq)]
pub struct OrderByKey {
    /// Sort-key expression.
    pub expr: TypedExpr,
    /// `true` for `ASC`, `false` for `DESC`.
    pub ascending: bool,
    /// `NULLS FIRST` / `NULLS LAST` placement; `Default` keeps the SQL default (NULLs last for
    /// `ASC`, first for `DESC`).
    pub nulls: ast::NullOrdering,
}

/// The `FETCH FIRST n ROWS WITH TIES` cap carried on a [`Sort`](PhysicalOperator::Sort).
///
/// The sort skips `offset` rows, keeps `count` rows, then extends the result with
/// the trailing peers of the last kept row (every following row equal to it on the sort keys).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TiesLimit {
    /// Rows to skip before the kept window (`OFFSET`); `0` for none.
    pub offset: u64,
    /// Rows to keep before the tie extension (the `FETCH FIRST n` count).
    pub count: u64,
}

/// `UPDATE` — table resolved, assignments and predicate type-checked.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdatePlan {
    /// Resolved target table.
    pub table: TableSchema,
    /// `SET` assignments.
    pub assignments: Vec<Assignment>,
    /// `UPDATE ... FROM <source>` source: an additional relation the `SET` values and `WHERE`
    /// may reference. The value/`WHERE` expressions are type-checked against the concatenated
    /// `target ++ from` row, so a FROM column has ordinal `target_width + j`. `None` for a plain
    /// single-table `UPDATE`. Carries the source's schema (for the column scope); a derived source
    /// (`(VALUES ...)` / `(SELECT ...)` / set operation) additionally carries [`from_plan`](Self::from_plan).
    pub from: Option<TableSchema>,
    /// For an `UPDATE ... FROM (VALUES ...)` / `FROM (SELECT ...)` derived source, the inlined plan
    /// that produces its rows; `None` for a plain named FROM table (which the executor scans).
    pub from_plan: Option<Box<SelectPlan>>,
    /// `WHERE` predicate (guaranteed boolean-typed). With a `FROM`, evaluated against the
    /// concatenated `target ++ from` row.
    pub filter: Option<TypedExpr>,
    /// `RETURNING` output columns, resolved against the table's columns and evaluated
    /// against each row's **post-update** values. Empty when there is no `RETURNING` clause.
    pub returning: Vec<Projection>,
    /// Row-level-security `WITH CHECK` predicate each **post-update** row must satisfy,
    /// resolved against the table's columns. `None` for a superuser or an RLS-free table; the
    /// `USING` side (which rows are updatable) is folded into [`filter`](Self::filter) instead.
    pub rls_check: Option<TypedExpr>,
    /// `WITH CHECK OPTION` predicate — the view's `WHERE`, resolved against the base table's columns —
    /// each **post-update** row written *through a checked view* must satisfy, else the update is
    /// rejected (`44000`). `None` for a direct-table UPDATE or a view without the option.
    pub view_check: Option<ViewCheck>,
    /// For an `UPDATE` on an inheritance/partition parent (without `ONLY`), the per-descendant
    /// sub-plans the write also applies to — one `UPDATE ONLY <descendant>` plan each, so the write
    /// propagates down the hierarchy. Empty for an ordinary or `ONLY` update. Each sub-plan is itself
    /// empty here (no further recursion; the list is already the transitive descendant set).
    pub propagate: Vec<Self>,
    /// `true` on a propagate sub-plan reached THROUGH its parent (`UPDATE parent ...`): a new row
    /// image leaving the partition's bound then MOVES to the accepting sibling. `false` for a
    /// direct `UPDATE <partition>`, which refuses the move (`23514`) exactly like the reference
    /// engine — the statement's target table must keep the row.
    pub partition_via_parent: bool,
}

/// DML on a view carrying an `INSTEAD OF` trigger: the trigger firings REPLACE the write.
///
/// No base table is touched by the statement itself. The reference engine's semantics: row-level
/// only, `NEW` is the proposed view row (INSERT/UPDATE), `OLD` the current view row
/// (UPDATE/DELETE), and the statement reports the count of rows the triggers fired for.
#[derive(Debug, Clone, PartialEq)]
pub struct InsteadOfDmlPlan {
    /// The view's synthetic schema (its output column names + types) — the trigger's `NEW`/`OLD`
    /// row shape, and the scope `RETURNING` resolves against. `schema`/`name` locate the trigger.
    pub view: TableSchema,
    /// Which DML event fires the trigger.
    pub event: ast::TriggerEvent,
    /// INSERT: literal rows, already normalized to the FULL view width in column order (an
    /// unnamed column is a typed NULL — views carry no defaults). Empty for a SELECT source or
    /// for UPDATE/DELETE.
    pub rows: Vec<Vec<TypedExpr>>,
    /// INSERT ... SELECT: the source query; its output arity matches `source_columns`.
    pub source: Option<Box<SelectPlan>>,
    /// The view-column ordinal each source-query output position lands in (INSERT ... SELECT).
    pub source_columns: Vec<usize>,
    /// UPDATE/DELETE: the view body's plan, producing the candidate `OLD` rows.
    pub view_body: Option<Box<SelectPlan>>,
    /// UPDATE/DELETE: the statement's `WHERE` over the view's output columns.
    pub filter: Option<TypedExpr>,
    /// UPDATE: `(view column ordinal, value)` pairs, resolved over the `OLD` view row.
    pub assignments: Vec<(usize, TypedExpr)>,
    /// `RETURNING` over the view columns: projects `NEW` (INSERT/UPDATE) or `OLD` (DELETE).
    pub returning: Vec<Projection>,
}

/// A view's `WITH CHECK OPTION` enforcement: the predicate a row written through the view must
/// satisfy, plus the view's name for the error message.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewCheck {
    /// The view's `WHERE`, resolved against the base table's columns.
    pub predicate: TypedExpr,
    /// The view name, for the `44000` error.
    pub view: String,
}

/// One `SET column = value` assignment of an [`UpdatePlan`].
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// Ordinal (into the table's columns) of the column being assigned.
    pub column: usize,
    /// The new value (type-checked against the column's type). A typed NULL for a `DEFAULT`
    /// assignment, whose value the executor takes from the column's default.
    pub value: TypedExpr,
    /// `SET column = DEFAULT`: the column takes its default for each row (the next value of its
    /// sequence, its generated value, or NULL when it has none).
    pub default: bool,
}

impl Assignment {
    /// The `SET column = DEFAULT` assignment of the column at `column`, of type `ty`.
    #[must_use]
    pub const fn default_of(column: usize, ty: ColumnType) -> Self {
        Self {
            column,
            value: TypedExpr {
                kind: TypedExprKind::Literal(ast::Value::Null),
                ty,
            },
            default: true,
        }
    }
}

/// `DELETE` — table resolved, predicate type-checked.
#[derive(Debug, Clone, PartialEq)]
pub struct DeletePlan {
    /// Resolved target table.
    pub table: TableSchema,
    /// `DELETE ... USING <source>` source: an additional relation the `WHERE` may reference.
    /// The predicate is type-checked against the concatenated `target ++ using` row, so a USING column
    /// has ordinal `target_width + j`. `None` for a plain `DELETE`. Carries the source's schema; a
    /// derived source additionally carries [`using_plan`](Self::using_plan).
    pub using: Option<TableSchema>,
    /// For a `DELETE ... USING (VALUES ...)` / `USING (SELECT ...)` derived source, the inlined plan
    /// that produces its rows; `None` for a plain named USING table (which the executor scans).
    pub using_plan: Option<Box<SelectPlan>>,
    /// `WHERE` predicate (guaranteed boolean-typed).
    pub filter: Option<TypedExpr>,
    /// `RETURNING` output columns, resolved against the table's columns and evaluated
    /// against each row's **pre-delete** values. Empty when there is no `RETURNING` clause.
    pub returning: Vec<Projection>,
    /// For a `DELETE` on an inheritance/partition parent (without `ONLY`), the per-descendant
    /// sub-plans the delete also applies to — one `DELETE FROM ONLY <descendant>` plan each, so the
    /// delete propagates down the hierarchy. Empty for an ordinary or `ONLY` delete.
    pub propagate: Vec<Self>,
}

/// `TRUNCATE`, both forms — the `cascade` flag records whether `CASCADE` was written.
///
/// The target table is resolved (existence-checked) at analysis time; the set of tables actually
/// emptied is not known until execution. The cascade closure (every table transitively
/// referencing the target through a FOREIGN KEY) and the FK/view/vector-index facts that pick
/// between the constant-time rebuild and the row-by-row path all depend on live catalogs, which
/// the analyzer's `Catalog` trait does not expose — only the production `StorageEngine` adapter
/// the executor runs against does. See `run_truncate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncateCascadePlan {
    /// Schema (namespace) the target table lives in.
    pub schema: String,
    /// Target table name.
    pub table: String,
    /// `TRUNCATE ONLY`: the named table alone. Without it, the tables that inherit from it (the
    /// partitions of a partitioned table) are emptied too.
    pub only: bool,
    /// `TRUNCATE ... RESTART IDENTITY`, applied to every table in the cascade closure — not just
    /// the one named in the statement, since every one of them is emptied by this same statement.
    pub restart_identity: bool,
    /// Whether `CASCADE` was written: the closure of referencing tables is emptied too. Without
    /// it only the named table empties, and a referencing key from any table outside the
    /// statement refuses the whole statement — even when that referencing table is empty.
    pub cascade: bool,
}

/// `MERGE INTO target USING source ON ... WHEN [NOT] MATCHED ...`.
///
/// Every clause expression is type-checked against the concatenated `target ++ source` row, so a
/// source column has ordinal `target_width + j`. For a `WHEN NOT MATCHED` clause (no matched target),
/// the executor evaluates against a row whose target half is `NULL`. v1 supports a single named target
/// and source table (a subquery / join source is rejected).
#[derive(Debug, Clone, PartialEq)]
pub struct MergePlan {
    /// Resolved target table (the one rows are inserted into / updated / deleted from).
    pub table: TableSchema,
    /// Resolved source relation joined against the target. For a derived source (`VALUES` /
    /// subquery / set operation) this carries the source's projection schema (column scope); the
    /// rows come from [`source_plan`](Self::source_plan). For a plain named table it is the catalog
    /// schema and the executor scans it directly.
    pub source: TableSchema,
    /// For a `MERGE ... USING (VALUES ...)` / `USING (SELECT ...)` derived source, the inlined plan
    /// that produces its rows; `None` for a plain named source (which the executor scans). Mirrors
    /// `UpdatePlan::from_plan` / `DeletePlan::using_plan`.
    pub source_plan: Option<Box<SelectPlan>>,
    /// The `ON` join condition (boolean), over `target ++ source`.
    pub on: TypedExpr,
    /// The ordered `WHEN` clauses; the first whose `MATCHED`/`NOT MATCHED` status and `AND` guard fit
    /// a row is applied.
    pub whens: Vec<MergeWhen>,
}

/// One `WHEN` clause of a [`MergePlan`].
#[derive(Debug, Clone, PartialEq)]
pub enum MergeWhen {
    /// `WHEN MATCHED [AND pred] THEN {UPDATE SET ... | DELETE}`.
    Matched {
        /// Optional `AND` guard (boolean over `target ++ source`).
        pred: Option<TypedExpr>,
        /// The action applied to the matched target row.
        action: MergeMatchedAction,
    },
    /// `WHEN NOT MATCHED [BY TARGET] [AND pred] THEN INSERT (cols) VALUES (...)`.
    NotMatched {
        /// Optional `AND` guard (boolean over the `NULL-target ++ source` row).
        pred: Option<TypedExpr>,
        /// Target column ordinals each inserted value maps to.
        columns: Vec<usize>,
        /// The values to insert, over `target ++ source` (target half `NULL`).
        values: Vec<TypedExpr>,
    },
    /// `WHEN NOT MATCHED BY SOURCE [AND pred] THEN {UPDATE SET ... | DELETE}` — fires for a target
    /// row no source row matched.
    NotMatchedBySource {
        /// Optional `AND` guard (boolean over the `target ++ NULL-source` row).
        pred: Option<TypedExpr>,
        /// The action applied to the unmatched target row.
        action: MergeMatchedAction,
    },
}

/// The action of a `WHEN MATCHED` clause.
#[derive(Debug, Clone, PartialEq)]
pub enum MergeMatchedAction {
    /// `UPDATE SET column = value, ...` — values type-checked over `target ++ source`.
    Update {
        /// The `SET` assignments (column ordinal + value).
        assignments: Vec<Assignment>,
    },
    /// `DELETE` the matched target row.
    Delete,
}

/// A type-checked scalar expression.
///
/// Unlike [`ast::Expr`], every node carries a concrete result [`ColumnType`]
/// and every column reference is resolved to an ordinal.
#[derive(Debug, Clone, PartialEq)]
pub struct TypedExpr {
    /// The expression shape.
    pub kind: TypedExprKind,
    /// The concrete type this expression evaluates to.
    pub ty: ColumnType,
}

impl TypedExprKind {
    /// `expr [NOT] IN (list)`, holding `list` as a set when it is a long enough list of constants
    /// (see [`crate::executor::in_set::ConstSet`]).
    #[must_use]
    pub fn in_list(expr: Box<TypedExpr>, list: Vec<TypedExpr>, negated: bool) -> Self {
        let set = crate::executor::in_set::ConstSet::of(&list);
        Self::InList {
            expr,
            list,
            negated,
            set,
        }
    }
}

impl TypedExpr {
    /// The expressions this one is computed from in its own scope, and the subquery plans it holds
    /// (whose expressions belong to the subquery's scope, so they are not among the operands).
    #[must_use]
    pub fn operands(&self) -> (Vec<&Self>, Vec<&SelectPlan>) {
        use TypedExprKind as K;
        let mut plans: Vec<&SelectPlan> = Vec::new();
        let operands: Vec<&Self> = match &self.kind {
            K::ScalarSubquery(plan) | K::Exists { plan, .. } => {
                plans.push(plan);
                Vec::new()
            },
            K::InSubquery { expr, plan, .. } | K::QuantifiedSubquery { expr, plan, .. } => {
                plans.push(plan);
                vec![expr]
            },
            K::Binary { left, right, .. } | K::IsDistinctFrom { left, right, .. } => {
                vec![left, right]
            },
            K::Unary { expr: inner, .. }
            | K::IsNull { expr: inner, .. }
            | K::IsJson { operand: inner, .. }
            | K::IsBool { expr: inner, .. }
            | K::Cast(inner, ..) => vec![inner],
            K::InList {
                expr: inner, list, ..
            } => std::iter::once(&**inner).chain(list).collect(),
            K::Between {
                expr: inner,
                low,
                high,
                ..
            } => vec![inner, low, high],
            K::Overlaps { s1, e1, s2, e2 } => vec![s1, e1, s2, e2],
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
            } => vec![inner, pattern],
            K::Case {
                operand,
                branches,
                default,
            } => operand
                .as_deref()
                .into_iter()
                .chain(branches.iter().flat_map(|b| [&b.when, &b.then]))
                .chain(default.as_deref())
                .collect(),
            K::Coalesce(args)
            | K::ScalarFunction { args, .. }
            | K::ScalarUdf { args, .. }
            | K::NusaCall { args, .. }
            | K::ArrayLiteral(args)
            | K::SetReturning { args, .. } => args.iter().collect(),
            K::Crypto { value, key, .. } => vec![value, key],
            K::QuantifiedArray { expr, array, .. } => vec![expr, array],
            K::Subscript { base, index } => vec![base, index],
            K::ArraySlice { base, lower, upper } => std::iter::once(&**base)
                .chain(lower.as_deref())
                .chain(upper.as_deref())
                .collect(),
            K::Composite(op) => op.children(),
            K::Literal(_) | K::Column(_) | K::OuterColumn { .. } | K::AggregateRef(_) => Vec::new(),
        };
        (operands, plans)
    }

    /// The subquery plans this expression holds in its own scope, outermost first.
    #[must_use]
    pub fn subquery_plans(&self) -> Vec<&SelectPlan> {
        let mut out = Vec::new();
        let mut pending = vec![self];
        while let Some(expr) = pending.pop() {
            let (operands, plans) = expr.operands();
            out.extend(plans);
            pending.extend(operands.into_iter().rev());
        }
        out
    }
}

/// The static definition of a function run per call rather than inlined.
///
/// That is a NusaScript function, or a SQL function whose arguments must each be evaluated once. It
/// is carried (boxed) by a [`TypedExprKind::NusaCall`] so the call node stays small, and is identical
/// for every call to the function.
#[derive(Debug, Clone, PartialEq)]
pub struct NusaCallDef {
    /// The function name (folded), for error messages and recursion accounting.
    pub name: String,
    /// Declared parameter names (folded), bound to the arguments positionally (`$1`..`$n`) and by name.
    pub param_names: Vec<String>,
    /// The body text, parsed on invocation: a NusaScript `BEGIN … END` block, or a SQL function's
    /// `SELECT` (see `sql_body`).
    pub body: String,
    /// The declared return type; the `RETURN` value is coerced to it and it is the call's `ty`.
    pub return_type: ColumnType,
    /// Whether the function is `STRICT`: a call with a `NULL` argument is `NULL` and the body
    /// does not run.
    pub strict: bool,
    /// Whether `body` is a SQL function's `SELECT` rather than a NusaScript block: a SQL function
    /// whose call is not inlined, so that each argument is evaluated once or because its body is a
    /// query that runs in full.
    pub sql_body: bool,
    /// A SQL function's body analyzed once where the call is, if it could be: each call then only
    /// evaluates it over the row of its argument values. `None` reads the body as each call runs.
    pub prepared: Option<PreparedBody>,
    /// What the body's names resolve through (see [`crate::analyzer::RoutineNames`]).
    pub names: std::sync::Arc<crate::analyzer::RoutineNames>,
    /// The function as an error from its body names it (`function f()`).
    pub label: std::sync::Arc<str>,
    /// Whether the call is made where its result decides something for another role (a policy, a
    /// view, a trigger, or a body called from one): its body then reads only the temporary tables
    /// the call makes.
    pub protected: bool,
    /// For the sequence built-in `nextval`, `currval` or `setval` called by a literal name in the
    /// body of a SQL function inlined into its caller, the built-in: the call is resolved once
    /// where the built-in would be, before the rows are read, as a statement of a body whose names
    /// are [`names`](Self::names), and is refused where it would run per row, as the built-in is.
    /// `None` for any other call, which runs where it is evaluated.
    pub sequence_once: Option<ast::ScalarFunc>,
}

/// The body of a SQL function analyzed for a call run per row: an expression over a row holding
/// the call's argument values, column `i` the `i`-th (see [`NusaCallDef::prepared`]).
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedBody(pub std::sync::Arc<TypedExpr>);

/// The shape of a [`TypedExpr`].
#[derive(Debug, Clone, PartialEq)]
pub enum TypedExprKind {
    /// A literal constant. A [`ast::Value::Null`] takes its enclosing
    /// [`TypedExpr::ty`] from context.
    Literal(ast::Value),
    /// A column reference, resolved to an ordinal into the source table.
    Column(usize),
    /// A correlated reference to an enclosing query's row. `level` counts query nestings
    /// outward (`1` = the immediately enclosing query), `ordinal` indexes that row. Appears only
    /// inside a subquery plan; the executor binds each outer row before running the subquery, and
    /// [`crate::executor::eval`] reads it from the outer-row stack.
    OuterColumn {
        /// How many query levels out the referenced row is (`1` = immediate parent).
        level: usize,
        /// Column ordinal into that outer row.
        ordinal: usize,
    },
    /// A binary operation.
    Binary {
        /// Left operand.
        left: Box<TypedExpr>,
        /// Operator.
        op: ast::BinaryOp,
        /// Right operand.
        right: Box<TypedExpr>,
    },
    /// A unary operation.
    Unary {
        /// Operator.
        op: ast::UnaryOp,
        /// Operand.
        expr: Box<TypedExpr>,
    },
    /// `expr IS [NOT] NULL`.
    IsNull {
        /// Operand being tested.
        expr: Box<TypedExpr>,
        /// `true` for `IS NOT NULL`, `false` for `IS NULL`.
        negated: bool,
    },
    /// `<expr> IS [NOT] JSON [item_type] [WITH UNIQUE KEYS]` — a JSON validity / shape
    /// predicate yielding a **nullable** boolean (a `NULL` operand yields `NULL`).
    IsJson {
        /// Operand whose text is checked for JSON validity / shape.
        operand: Box<TypedExpr>,
        /// `true` for `IS NOT JSON`.
        negated: bool,
        /// Which JSON item type is required (`Value` = any type).
        item_type: ast::JsonItemType,
        /// `true` for `WITH UNIQUE KEYS` — every object's keys must be unique, recursively.
        unique_keys: bool,
    },
    /// `left IS [NOT] DISTINCT FROM right` — NULL-aware comparison
    /// yielding a non-NULL boolean.
    IsDistinctFrom {
        /// Left operand.
        left: Box<TypedExpr>,
        /// Right operand.
        right: Box<TypedExpr>,
        /// `true` for `IS NOT DISTINCT FROM`.
        negated: bool,
    },
    /// `expr IS [NOT] {TRUE|FALSE|UNKNOWN}` — three-valued truth test
    /// yielding a non-NULL boolean.
    IsBool {
        /// Boolean operand being tested.
        expr: Box<TypedExpr>,
        /// Which truth value is tested for.
        truth: ast::TruthValue,
        /// `true` for the `IS NOT …` form.
        negated: bool,
    },
    /// `expr [NOT] IN (list...)`. Built with [`TypedExprKind::in_list`].
    InList {
        /// Value being tested.
        expr: Box<TypedExpr>,
        /// Typed list of values to test membership against.
        list: Vec<TypedExpr>,
        /// `true` for `NOT IN`.
        negated: bool,
        /// The list as a set, when it is a long enough list of constants of one kind: a value is
        /// then looked up once rather than compared with each member. Built from `list` by
        /// [`TypedExprKind::in_list`]; `None` means compare with each member.
        set: Option<crate::executor::in_set::ConstSet>,
    },
    /// `expr [NOT] BETWEEN low AND high`.
    Between {
        /// Value being tested.
        expr: Box<TypedExpr>,
        /// Lower bound (inclusive).
        low: Box<TypedExpr>,
        /// Upper bound (inclusive).
        high: Box<TypedExpr>,
        /// `true` for `NOT BETWEEN`.
        negated: bool,
        /// `true` for `BETWEEN SYMMETRIC` — the bounds are order-insensitive, tested as
        /// `LEAST(low, high) <= expr <= GREATEST(low, high)`.
        symmetric: bool,
    },
    /// `(s1, e1) OVERLAPS (s2, e2)` — two-period overlap test. Each end is either a temporal
    /// value of the start's type or an `INTERVAL` (real end = `start + interval`). Result is a
    /// nullable `Bool` under three-valued logic.
    Overlaps {
        /// Start of the first period.
        s1: Box<TypedExpr>,
        /// End of the first period (temporal value or `INTERVAL`).
        e1: Box<TypedExpr>,
        /// Start of the second period.
        s2: Box<TypedExpr>,
        /// End of the second period (temporal value or `INTERVAL`).
        e2: Box<TypedExpr>,
    },
    /// `expr [NOT] LIKE pattern` — `%` = any chars, `_` = one char.
    Like {
        /// Subject string (must be `Text`).
        expr: Box<TypedExpr>,
        /// Pattern string (must be `Text`).
        pattern: Box<TypedExpr>,
        /// `true` for `NOT LIKE`.
        negated: bool,
        /// Escape character: in the pattern, `c` makes the next `%`/`_`/`c` a literal. Defaults to
        /// backslash when there is no `ESCAPE` clause; `None` means escaping is disabled (an explicit
        /// `ESCAPE ''`), so `%`/`_` are always wildcards.
        escape: Option<char>,
        /// `true` for `ILIKE`: letters match case-insensitively, per character in the matcher.
        case_insensitive: bool,
    },
    /// `expr ~ pattern` / `~*` / `!~` / `!~*` — POSIX regular-expression match. Both
    /// operands are `Text`; the result is `Bool`.
    RegexMatch {
        /// Subject string (must be `Text`).
        expr: Box<TypedExpr>,
        /// POSIX regex pattern (must be `Text`).
        pattern: Box<TypedExpr>,
        /// `true` for the case-sensitive forms `~` / `!~`; `false` for `~*` / `!~*`.
        case_sensitive: bool,
        /// `true` for the negated forms `!~` / `!~*`.
        negated: bool,
    },
    /// `expr [NOT] SIMILAR TO pattern` — SQL-standard regex match. Both operands are
    /// `Text`; the result is `Bool`. The pattern uses SQL `SIMILAR TO` syntax (`%`/`_` wildcards
    /// plus the regex metacharacters `| * + ? ( ) { } [ ]`), translated to a POSIX regex matched
    /// against the **whole** subject (anchored); the default escape character is `\`.
    SimilarTo {
        /// Subject string (must be `Text`).
        expr: Box<TypedExpr>,
        /// `SIMILAR TO` pattern (must be `Text`).
        pattern: Box<TypedExpr>,
        /// `true` for `NOT SIMILAR TO`.
        negated: bool,
    },
    /// `CASE` expression — simple form (`operand = Some(...)`) or searched
    /// form (`operand = None`). All branch results plus the optional default
    /// share one resolved type stored in the enclosing [`TypedExpr::ty`].
    Case {
        /// Match value for the simple form; `None` for the searched form.
        operand: Option<Box<TypedExpr>>,
        /// `WHEN ... THEN ...` branches in declaration order.
        branches: Vec<TypedCaseBranch>,
        /// Optional `ELSE` result. When absent, no-match yields `NULL`.
        default: Option<Box<TypedExpr>>,
    },
    /// `COALESCE(a, b, ...)` — first non-NULL argument. All arguments share
    /// the resolved type in the enclosing [`TypedExpr::ty`].
    Coalesce(Vec<TypedExpr>),
    /// `ARRAY[a, b, ...]` — array constructor. Elements unify to one scalar type; the
    /// enclosing [`TypedExpr::ty`] is the `ColumnType::Array` of that element type.
    ArrayLiteral(Vec<TypedExpr>),
    /// `base[index]` — 1-based array element access. `base` is array-typed and `index` is
    /// `Int`; the result is the element type (NULL for an out-of-range or NULL index/array).
    Subscript {
        /// The array-valued operand.
        base: Box<TypedExpr>,
        /// The 1-based index (`Int`).
        index: Box<TypedExpr>,
    },
    /// `base[lower:upper]`: a 1-based inclusive array slice. `base` is array-typed and the
    /// bounds are `Int`; the result is the same array type. An omitted bound defaults to the array's
    /// first / last element.
    ArraySlice {
        /// The array-valued operand.
        base: Box<TypedExpr>,
        /// The lower bound (1-based, inclusive), or `None` for the array start.
        lower: Option<Box<TypedExpr>>,
        /// The upper bound (1-based, inclusive), or `None` for the array end.
        upper: Option<Box<TypedExpr>>,
    },
    /// `CAST(expr AS T)` — runtime type conversion. The target type `T` is
    /// the enclosing [`TypedExpr::ty`]; the executor handles the conversion. The first `bool` is
    /// `try_cast`: `true` for `TRY_CAST`/`SAFE_CAST`, where a failed conversion yields `NULL`.
    /// The second is `true` for a cast to `JSONB`, whose expression type is `JSON`: the value
    /// tells the two apart, so the cast still has to make the canonical `jsonb` value.
    Cast(Box<TypedExpr>, bool, bool),
    /// Reference to the *Nth* aggregate slot computed by an upstream
    /// [`PhysicalOperator::ScalarAggregate`]. The analyzer extracts each
    /// aggregate call out of the projection list and replaces it here with
    /// the slot index.
    AggregateRef(usize),
    /// `encrypt(value, key)` / `decrypt(value, key)`. Both operands
    /// are `Text`; the enclosing [`TypedExpr::ty`] is `Text`.
    Crypto {
        /// Encrypt vs. decrypt.
        op: CryptoOp,
        /// The value to (en/de)crypt.
        value: Box<TypedExpr>,
        /// The key string.
        key: Box<TypedExpr>,
    },
    /// A scalar built-in function call, e.g. `UPPER(name)` or `SUBSTRING(s, 2, 3)`. The
    /// analyzer validated arity + argument types; the result type is the enclosing
    /// [`TypedExpr::ty`]. Evaluated per row with SQL `NULL` propagation.
    ScalarFunction {
        /// Which built-in.
        func: ast::ScalarFunc,
        /// Argument expressions, in positional order.
        args: Vec<TypedExpr>,
    },
    /// A call to a registered scalar user-defined function, resolved by name. The executor
    /// evaluates each argument and invokes the registered Rust function per row; `ty` is the UDF's
    /// declared return type.
    ScalarUdf {
        /// The UDF name (folded), looked up in the registry at evaluation time.
        name: String,
        /// Argument expressions, in positional order (already checked against the declared types).
        args: Vec<TypedExpr>,
        /// The UDF's declared parameter types, captured at analysis time so the executor coerces each
        /// argument to the contract type without a per-row registry read.
        arg_types: Vec<ColumnType>,
    },
    /// A call to a NusaScript function, run by the interpreter per row (unlike a `SQL` function, which
    /// is inlined). The executor evaluates each argument, binds them to the parameters, runs the body,
    /// and takes the value of its `RETURN`; `ty` is the declared return type. Evaluation needs the
    /// engine + transaction, so it is served through the per-statement execution context.
    NusaCall {
        /// Argument expressions, in positional order (arity-checked at analysis time), evaluated per
        /// row and bound to the parameters.
        args: Vec<TypedExpr>,
        /// The function's static definition (name, parameter names, body, return type). Boxed to keep
        /// [`TypedExprKind`] small — this metadata is identical for every call and would otherwise
        /// bloat the hot expression enum (and every `Result<_, TypedExpr>` with it).
        def: Box<NusaCallDef>,
    },
    /// A set-returning function at the top of a `SELECT`-list item; `ty` is the per-row
    /// element type it produces. It yields multiple values per input row, so the scalar evaluator
    /// never evaluates it — the [`PhysicalOperator::ProjectSet`] operator expands it instead.
    SetReturning {
        /// Which set-returning built-in.
        func: ast::SetReturningFunc,
        /// Argument expressions (e.g. the array for `UNNEST`; the document + path for
        /// `JSONB_PATH_QUERY`).
        args: Vec<TypedExpr>,
    },
    /// Uncorrelated scalar subquery `(SELECT ...)`. The plan projects
    /// exactly one column; the executor runs it once and substitutes the single
    /// result value (NULL for zero rows, error for more than one row) before any
    /// row evaluation, so the per-row evaluator never sees this node.
    ScalarSubquery(Box<SelectPlan>),
    /// `[NOT] EXISTS (SELECT ...)`. The executor runs the plan once and
    /// substitutes a boolean (row presence XOR `negated`) before row evaluation.
    Exists {
        /// The subquery whose row presence is tested.
        plan: Box<SelectPlan>,
        /// `true` for `NOT EXISTS`.
        negated: bool,
    },
    /// `expr <op> ANY/ALL ((SELECT ...))` — a quantified comparison against a single-column
    /// subquery. The executor runs the subquery and rewrites this into an OR (`ANY`) / AND (`ALL`)
    /// chain of comparisons, so empty-set and `NULL` three-valued semantics fall out of the existing
    /// binary evaluator.
    QuantifiedSubquery {
        /// The probed expression (left operand).
        expr: Box<TypedExpr>,
        /// The comparison operator applied against each subquery row.
        op: ast::BinaryOp,
        /// `true` for `ALL`, `false` for `ANY`/`SOME`.
        all: bool,
        /// The single-column subquery.
        plan: Box<SelectPlan>,
    },
    /// `expr <op> ANY/ALL (array)` — a quantified comparison against every element of a **runtime**
    /// array value. The executor evaluates the array and folds `expr <op> element` over the elements
    /// with `OR` (`ANY`) / `AND` (`ALL`), so empty-array and `NULL` three-valued semantics fall out of
    /// the existing binary evaluator (empty → `ANY` = FALSE, `ALL` = TRUE; a `NULL` array → `NULL`).
    QuantifiedArray {
        /// The probed expression (left operand).
        expr: Box<TypedExpr>,
        /// The comparison operator applied against each element.
        op: ast::BinaryOp,
        /// `true` for `ALL`, `false` for `ANY`/`SOME`.
        all: bool,
        /// The array-valued right operand.
        array: Box<TypedExpr>,
    },
    /// `expr [NOT] IN (SELECT ...)`. The plan projects exactly one
    /// column; the executor materializes its result rows into a literal
    /// [`TypedExprKind::InList`] before row evaluation (so `NULL` membership
    /// semantics fall out of the existing `InList` evaluator).
    InSubquery {
        /// The probed expression.
        expr: Box<TypedExpr>,
        /// The single-column subquery providing the membership set.
        plan: Box<SelectPlan>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// A user-defined composite (row) type operation — construction, a text cast, field access, or a
    /// composite comparison. Boxed so [`TypedExprKind`] stays uniform in size; a composite *value* is
    /// carried between operators as its canonical [`ast::Value::Text`] form, so no new
    /// [`ast::Value`] variant is needed.
    Composite(Box<CompositeExpr>),
}

/// A composite (row) type operation carried in a [`TypedExprKind::Composite`].
///
/// A composite value is represented as its canonical `(f1,f2,…)` text form
/// ([`ast::Value::Text`]) throughout; each operation remembers the type's field types so the
/// executor can parse/format that text.
#[derive(Debug, Clone, PartialEq)]
pub enum CompositeExpr {
    /// `ROW(a, b, ...)::T` — build a composite from field expressions. The enclosing
    /// [`TypedExpr::ty`] is `Text` (the canonical form). Each field is evaluated and coerced to its
    /// declared type before formatting.
    Construct {
        /// The field expressions, in declared order (already checked assignable to `field_types`).
        fields: Vec<TypedExpr>,
        /// The declared field types, in order.
        field_types: Vec<crate::composite::FieldType>,
    },
    /// `'(a,b)'::T` — a text-literal cast to a composite type: parse the text form against
    /// `field_types`, then re-emit the canonical form. The enclosing [`TypedExpr::ty`] is `Text`.
    Cast {
        /// The text-valued operand.
        expr: Box<TypedExpr>,
        /// The declared field types, in order.
        field_types: Vec<crate::composite::FieldType>,
    },
    /// `(expr).field` — extract one field of a composite value. `base` evaluates to the canonical
    /// text form; the executor parses it and returns field `index`. The enclosing [`TypedExpr::ty`]
    /// is that field's declared type; a `NULL` field yields `NULL`.
    Field {
        /// The composite-typed operand (evaluates to the canonical text form).
        base: Box<TypedExpr>,
        /// The declared field types of the composite, in order.
        field_types: Vec<crate::composite::FieldType>,
        /// The zero-based ordinal of the selected field.
        index: usize,
    },
    /// `a <op> b` between two composite operands of the same type. Both evaluate to the canonical
    /// text form; the executor parses both and orders them field-by-field via
    /// [`crate::composite::CompositeVal::compare`] (two-valued, NULL-last), distinct from the
    /// three-valued `ROW(…)` comparison. The enclosing [`TypedExpr::ty`] is `Bool`.
    Compare {
        /// Left operand (canonical text form).
        left: Box<TypedExpr>,
        /// Right operand (canonical text form).
        right: Box<TypedExpr>,
        /// The comparison operator (one of `=`, `<>`, `<`, `<=`, `>`, `>=`).
        op: ast::BinaryOp,
        /// The declared field types of the composite, in order.
        field_types: Vec<crate::composite::FieldType>,
    },
}

impl CompositeExpr {
    /// The child typed expressions this operation contains, in evaluation order, for read-only
    /// walks (column collection, foldability checks, ...).
    #[must_use]
    pub fn children(&self) -> Vec<&TypedExpr> {
        match self {
            Self::Construct { fields, .. } => fields.iter().collect(),
            Self::Cast { expr, .. } => vec![expr],
            Self::Field { base, .. } => vec![base],
            Self::Compare { left, right, .. } => vec![left, right],
        }
    }

    /// The child typed expressions, for mutating walks (column remap, constant folding, ...).
    pub fn children_mut(&mut self) -> Vec<&mut TypedExpr> {
        match self {
            Self::Construct { fields, .. } => fields.iter_mut().collect(),
            Self::Cast { expr, .. } => vec![expr],
            Self::Field { base, .. } => vec![base],
            Self::Compare { left, right, .. } => vec![left, right],
        }
    }
}

/// Direction of a [`TypedExprKind::Crypto`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoOp {
    /// `encrypt(value, key)`.
    Encrypt,
    /// `decrypt(value, key)`.
    Decrypt,
}

/// One `ORDER BY` key of a hypothetical-set aggregate's `WITHIN GROUP` clause: the key expression
/// plus how it sorts.
///
/// `descending` is `true` for a `DESC` key; `nulls_first` is `true` when a `NULL` key sorts before
/// all non-`NULL` values — taken from an explicit `NULLS FIRST/LAST` if present, else the SQL
/// default (`NULLS LAST` for `ASC`, `NULLS FIRST` for `DESC`). The NULL placement is independent of
/// `descending`, so both are stored.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderedSetKey {
    /// The key expression, evaluated per row against the pre-aggregation scope.
    pub expr: TypedExpr,
    /// `true` when the key sorts descending (`DESC`).
    pub descending: bool,
    /// `true` when a `NULL` in this key sorts before all non-`NULL` values (`NULLS FIRST`).
    pub nulls_first: bool,
}

/// One aggregate function call collected from a `SELECT` projection. The
/// executor's [`PhysicalOperator::ScalarAggregate`] folds the input stream
/// across all calls in one pass.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateCall {
    /// Which aggregate function.
    pub func: ast::AggregateFunc,
    /// Argument expression; `None` for `COUNT(*)`.
    pub arg: Option<TypedExpr>,
    /// Result type the executor must emit for this slot.
    pub result_ty: ColumnType,
    /// `true` for `COUNT(DISTINCT x)` / `SUM(DISTINCT x)` etc. — fold only over the distinct
    /// (non-`NULL`) argument values within each group.
    pub distinct: bool,
    /// The fraction `f ∈ [0, 1]` for the ordered-set percentile aggregates `PERCENTILE_CONT` /
    /// `PERCENTILE_DISC`; `None` for every other aggregate (including `MODE`). `arg` carries
    /// the `WITHIN GROUP (ORDER BY ...)` value expression.
    pub fraction: Option<f64>,
    /// `true` when an ordered-set aggregate's `WITHIN GROUP (ORDER BY ...)` key is `DESC` — the
    /// executor sorts the collected values descending before applying the percentile/mode. `false`
    /// for `ASC` and for every non-ordered-set aggregate. (`NULLS FIRST/LAST` needs no flag: the
    /// ordered set excludes `NULL` ordering values, so their placement never affects the result.)
    pub ordered_set_descending: bool,
    /// The hypothetical direct arguments of a hypothetical-set aggregate (`RANK` / `DENSE_RANK` /
    /// `PERCENT_RANK` / `CUME_DIST` in their `WITHIN GROUP (ORDER BY k1, …, kN)` form) — one
    /// per-group constant per `ORDER BY` key, matched positionally. The executor evaluates the
    /// tuple once and reports where it would rank in the collected ordered set of key tuples.
    /// Empty for every other aggregate (including the percentile / `MODE` ordered-set forms).
    pub hypothetical_args: Vec<TypedExpr>,
    /// The `ORDER BY` keys of a hypothetical-set aggregate — one [`OrderedSetKey`] per key,
    /// carrying its expression, `DESC` flag, and `NULLS FIRST/LAST` placement. The executor collects
    /// this tuple for **every** row (a `NULL` key is kept, ordered by its `nulls_first` placement,
    /// and counted in `n` — matching the ordered-set NULL semantics) and compares it
    /// lexicographically against [`hypothetical_args`](Self::hypothetical_args), each key honoring
    /// its own direction and NULL placement. Empty for every other aggregate; the percentile /
    /// `MODE` ordered-set forms keep their single key in [`arg`](Self::arg) plus
    /// [`ordered_set_descending`](Self::ordered_set_descending) and still exclude `NULL` keys.
    pub ordered_set_keys: Vec<OrderedSetKey>,
    /// `FILTER (WHERE pred)` — a per-row boolean predicate (resolved against the pre-aggregation
    /// scope); a row contributes to this call only when it evaluates to `TRUE`. `None` when
    /// the clause is absent.
    pub filter: Option<TypedExpr>,
    /// The constant separator of `STRING_AGG(expr, separator)`; `None` for every other aggregate.
    pub separator: Option<String>,
    /// The second per-row argument expression of the two-argument statistical aggregates
    /// (`CORR`/`COVAR_POP`/`COVAR_SAMP`), evaluated alongside [`arg`](Self::arg) per row;
    /// `None` for every other aggregate. The pair contributes only when both are non-`NULL`.
    pub arg2: Option<TypedExpr>,
    /// `ORDER BY` inside the aggregate (`array_agg(x ORDER BY y)`) — the sort keys the executor
    /// applies to the collected values before producing the result. Only `ARRAY_AGG` / `STRING_AGG`
    /// populate this; empty for every other aggregate (and when the clause is absent).
    pub order_by: Vec<OrderByKey>,
    /// The field expressions of a row-value `COUNT` argument — `COUNT([DISTINCT] (a, b, …))` and
    /// its `ROW(a, b, …)` spelling — evaluated per row and folded as one composite. Empty for
    /// every other call, and non-empty only for `COUNT`, whose result does not depend on the
    /// argument's type (no other aggregate has a composite execution path).
    ///
    /// When this is non-empty [`arg`](Self::arg) is `None`, because a composite has no single
    /// scalar expression to carry there. That combination would otherwise read as `COUNT(*)`, so
    /// every `COUNT(*)` fast path tests this field before claiming a call: an unaware path would
    /// count input rows instead of composites. A composite call therefore always takes the
    /// general fold.
    pub row_args: Vec<TypedExpr>,
    /// For the synthetic `GROUPING(...)` call ([`ast::AggregateFunc::Grouping`]): the indices
    /// into the query's `group_keys` that the `GROUPING` arguments name, leftmost = most-significant
    /// bit. The executor emits, per super-aggregate row, a bitmask whose bit is `1` when that key was
    /// grouped away in the current set. Empty for every ordinary aggregate (which folds row values).
    pub grouping_args: Vec<usize>,
}

/// One window-function call extracted from a `SELECT` projection.
///
/// The executor's [`PhysicalOperator::Window`] computes one output column per
/// `WindowExpr` and appends it after the input row's columns; the projection
/// references that column by its appended ordinal (a plain
/// [`TypedExprKind::Column`]).
#[derive(Debug, Clone, PartialEq)]
pub struct WindowExpr {
    /// Which window function (ranking, aggregate, navigation, or distribution).
    pub func: ast::WindowFunc,
    /// Argument expressions: empty for the arg-less ranking/distribution functions
    /// and `COUNT(*)`; one for an aggregate / `FIRST_VALUE`; `[expr, offset, default]`
    /// for `LAG`/`LEAD`; `[expr, n]` for `NTH_VALUE`; `[n]` for `NTILE`.
    pub args: Vec<TypedExpr>,
    /// `PARTITION BY` key expressions, evaluated per input row; empty = one
    /// partition over the whole input.
    pub partition: Vec<TypedExpr>,
    /// `ORDER BY` keys within each partition; empty = unordered.
    pub order: Vec<OrderByKey>,
    /// Explicit `ROWS` window frame; `None` = the default frame (whole partition unordered,
    /// or running through the current peer group when ordered).
    pub frame: Option<WindowFrame>,
    /// Result type of the produced column.
    pub result_ty: ColumnType,
    /// `FILTER (WHERE pred)` — a per-row boolean predicate over the pre-window scope; a row
    /// contributes to the aggregate only when it evaluates to `TRUE`. `None` when absent, and always
    /// `None` for the non-aggregate window functions (the parser rejects a filter on those).
    ///
    /// Filtering changes only what the aggregate reads: every input row still yields an output row,
    /// and a row excluded from every frame gets the empty-aggregate value.
    pub filter: Option<TypedExpr>,
}

/// A resolved window frame.
///
/// `ROWS` frames use physical row offsets; `RANGE`/`GROUPS` frames are **peer-based** (`CURRENT ROW`
/// spans the current peer group). v1 supports numeric `n PRECEDING`/`FOLLOWING` offsets for `ROWS`
/// only — `RANGE`/`GROUPS` accept only the `UNBOUNDED`/`CURRENT ROW` bounds (the analyzer rejects
/// offsets there).
// Not `Eq`: a `RANGE` value offset (`FrameBound::Range*`) carries an `ast::Value`, which is only
// `PartialEq` (it can hold a float).
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    /// Lower frame bound.
    pub start: FrameBound,
    /// Upper frame bound.
    pub end: FrameBound,
    /// `true` for `RANGE`/`GROUPS` (peer-aware `CURRENT ROW`); `false` for `ROWS` (physical).
    pub peer_based: bool,
    /// `true` when a `RANGE` value-offset frame's single ORDER BY column is `DESC`: the executor
    /// then reverses the value-boundary direction (preceding rows have larger keys) and the scan
    /// comparison. `false` for `ASC` / non-`RANGE`-value frames.
    pub range_descending: bool,
    /// `EXCLUDE {CURRENT ROW | GROUP | TIES | NO OTHERS}` — rows dropped from the frame *after* the
    /// bounds select it. Peers are rows sharing the current row's `ORDER BY` value (with no
    /// `ORDER BY`, all partition rows are mutual peers). Defaults to `NoOthers` (no exclusion).
    pub exclude: ast::WindowExclude,
}

/// One bound of a [`WindowFrame`]. A `ROWS`/`GROUPS` offset is a non-negative count (rows or peer
/// groups); a `RANGE` offset is a value added to / subtracted from the single ordering column.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameBound {
    /// `UNBOUNDED PRECEDING` — the partition start.
    UnboundedPreceding,
    /// `<n> PRECEDING` — `n` rows (`ROWS`) or peer groups (`GROUPS`) before the current row.
    Preceding(u64),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `<n> FOLLOWING` — `n` rows (`ROWS`) or peer groups (`GROUPS`) after the current row.
    Following(u64),
    /// `UNBOUNDED FOLLOWING` — the partition end.
    UnboundedFollowing,
    /// `RANGE <v> PRECEDING` — the bound value is the current ordering value minus `v` (plus `v` when
    /// the ordering is `DESC`); the frame includes rows within that value distance.
    RangePreceding(crate::ast::Value),
    /// `RANGE <v> FOLLOWING` — the bound value is the current ordering value plus `v` (minus `v` when
    /// the ordering is `DESC`).
    RangeFollowing(crate::ast::Value),
}

/// One `WHEN ... THEN ...` clause inside a [`TypedExprKind::Case`].
#[derive(Debug, Clone, PartialEq)]
pub struct TypedCaseBranch {
    /// Match value (simple form) or boolean predicate (searched form).
    pub when: TypedExpr,
    /// Result expression returned when this branch matches.
    pub then: TypedExpr,
}

// `Coalesce(Vec<TypedExpr>)` and `Cast { expr, target }` are appended to
// `TypedExprKind` above; see those variants for documentation.

/// A physical execution plan — the planner's output, run by the executor.
///
/// DDL, `INSERT`, `UPDATE`, and `DELETE` have exactly one execution strategy
/// each, so they carry the analyzer's plan structs unchanged. Only `SELECT` is
/// lowered into a [`PhysicalOperator`] pipeline.
#[derive(Debug, Clone, PartialEq)]
pub enum PhysicalPlan {
    /// A sequence of plans executed in order within one statement transaction (the multi-object
    /// DDL desugar); the result is the last child's.
    Batch(Vec<Self>),
    /// `CREATE TABLE`.
    CreateTable(CreateTablePlan),
    /// `CREATE TABLE ... AS <select>` — the source query lowered to an executable operator.
    CreateTableAs(PhysicalCreateTableAs),
    /// `DROP TABLE`.
    DropTable(DropTablePlan),
    /// `CREATE MATERIALIZED VIEW` — the body lowered to an executable operator.
    CreateMaterializedView(PhysicalMaterializedView),
    /// `CREATE VIEW` — non-materialized; stores the defining SQL, inlined on read.
    CreateView(CreatePlainViewPlan),
    /// `DROP [MATERIALIZED] VIEW` — drops the materialized view's backing table.
    DropView(DropViewPlan),
    /// `CREATE TYPE name AS ENUM (...)`: persist a user-defined enum type.
    CreateEnum(ast::CreateEnum),
    /// `DROP TYPE [IF EXISTS] name`: drop a user-defined type (enum or composite).
    DropType(ast::DropType),
    /// `CREATE TYPE name AS (field type, ...)` — persist a user-defined composite (row) type.
    CreateComposite(ast::CreateComposite),
    /// `CREATE DOMAIN ...` — persist a user-defined domain (base type + NOT NULL + CHECKs).
    CreateDomain(ast::CreateDomain),
    /// `DROP DOMAIN [IF EXISTS] name` — drop a user-defined domain.
    DropDomain(ast::DropDomain),
    /// `ALTER <kind> name OWNER TO role`: give an object a new owner.
    AlterOwner(AlterOwnerPlan),
    /// `CREATE [OR REPLACE] TRIGGER ...` — a triggered SQL action to persist.
    CreateTrigger(CreateTriggerPlan),
    /// DML on a view whose `INSTEAD OF` trigger replaces the write.
    InsteadOfDml(Box<InsteadOfDmlPlan>),
    /// `DROP TRIGGER [IF EXISTS] name ON table`.
    DropTrigger(DropTriggerPlan),
    /// `ALTER TRIGGER name ON table RENAME TO new_name`.
    AlterTrigger(AlterTriggerPlan),
    /// `CREATE [OR REPLACE] PROCEDURE ...` — a stored procedure to persist.
    CreateProcedure(CreateProcedurePlan),
    /// `DROP PROCEDURE [IF EXISTS] name`.
    DropProcedure(DropProcedurePlan),
    /// `CALL name(args)` — invoke a stored procedure with constant arguments.
    Call(CallPlan),
    /// `DO $$ body $$` — run an anonymous code block (the raw body text) once, no parameters.
    Do(String),
    /// `CREATE [OR REPLACE] FUNCTION ...` — a SQL scalar function to persist.
    CreateFunction(CreateFunctionPlan),
    /// `DROP FUNCTION [IF EXISTS] name`.
    DropFunction(DropFunctionPlan),
    /// `REFRESH MATERIALIZED VIEW name` — recompute the named view's stored rows.
    RefreshMaterializedView(String),
    /// `CREATE POLICY` — a validated row-level-security policy to persist.
    CreatePolicy(CreatePolicyPlan),
    /// `DROP POLICY [IF EXISTS] name ON table`.
    DropPolicy(DropPolicyPlan),
    /// `ALTER POLICY name ON table RENAME TO new_name`.
    RenamePolicy(RenamePolicyPlan),
    /// `GRANT privileges ON objects TO grantees`.
    Grant(GrantPlan),
    /// `REVOKE privileges ON objects FROM grantees`.
    Revoke(RevokePlan),
    /// `GRANT role TO member` — role membership.
    GrantRole(GrantRolePlan),
    /// `REVOKE role FROM member`.
    RevokeRole(RevokeRolePlan),
    /// `CREATE ROLE | USER`.
    CreateRole(CreateRolePlan),
    /// `DROP ROLE | USER`.
    DropRole(DropRolePlan),
    /// `ALTER ROLE`.
    AlterRole(AlterRolePlan),
    /// `ALTER ROLE ... RENAME TO`.
    RenameRole(RenameRolePlan),
    /// `SET ROLE` / `RESET ROLE`.
    SetRole(SetRolePlan),
    /// `ALTER TABLE`.
    AlterTable(AlterTablePlan),
    /// `INSERT`.
    Insert(InsertPlan),
    /// `SELECT` — the root of an operator pipeline. The second field is the estimated scanned-row
    /// count for a single-table plan (from ANALYZE stats, computed at plan time), or `None` for a
    /// multi-table / un-analyzed plan; the executor uses it for vectorized selective routing
    /// without re-fetching stats at run time.
    Select(PhysicalOperator, Option<u64>),
    /// `UPDATE`.
    Update(UpdatePlan),
    /// `DELETE`.
    Delete(DeletePlan),
    /// `TRUNCATE`, with or without `CASCADE` (the plan's `cascade` flag tells them apart).
    TruncateCascade(TruncateCascadePlan),
    /// `MERGE INTO ... USING ... ON ... WHEN [NOT] MATCHED ...`.
    Merge(MergePlan),
    /// `EXPLAIN [ANALYZE] [VERBOSE] <statement>` — the executor formats the wrapped plan (and, for
    /// `ANALYZE`, also executes and times it) instead of just running it.
    Explain(Box<Self>, crate::ast::ExplainOptions),
    /// `BEGIN` — open an explicit transaction with the requested characteristics.
    BeginTransaction(TxnCharacteristics),
    /// `COMMIT` — commit the explicit transaction.
    Commit {
        /// `AND CHAIN`: begin a new transaction with the same characteristics.
        chain: bool,
    },
    /// `ROLLBACK` — abort the explicit transaction.
    Rollback {
        /// `AND CHAIN`: begin a new transaction with the same characteristics.
        chain: bool,
    },
    /// `PREPARE TRANSACTION 'gid'`: prepare the explicit transaction for a two-phase commit.
    PrepareTransaction(String),
    /// `COMMIT PREPARED 'gid'`: commit a prepared transaction.
    CommitPrepared(String),
    /// `ROLLBACK PREPARED 'gid'`: roll back a prepared transaction.
    RollbackPrepared(String),
    /// `SET TRANSACTION`: set the current transaction's characteristics, before its first
    /// statement.
    SetTransaction(TxnCharacteristics),
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION`: set the session's default characteristics.
    SetSessionCharacteristics(TxnCharacteristics),
    /// `SAVEPOINT name` — mark a rollback point in the current transaction.
    Savepoint(String),
    /// `ROLLBACK TO [SAVEPOINT] name` — undo back to a named savepoint.
    RollbackToSavepoint(String),
    /// `RELEASE [SAVEPOINT] name` — discard a named savepoint, keeping its writes.
    ReleaseSavepoint(String),
    /// `SET CONSTRAINTS {ALL | name, ...} {DEFERRED | IMMEDIATE}`: choose when the transaction's
    /// deferrable constraints are checked.
    SetConstraints(ast::SetConstraints),
    /// `SET [LOCAL] name = value` / `RESET name` — a session variable.
    SetVariable {
        /// Variable name, folded to lowercase.
        name: String,
        /// New value for `SET`, or `None` to `RESET` it to the unset default.
        value: Option<String>,
        /// `SET LOCAL`: the assignment reverts when the current transaction ends.
        local: bool,
    },
    /// `SHOW name` — report a session variable's current value.
    ShowVariable(String),
    /// `SHOW TABLES` — list the database's tables.
    ShowTables,
    /// `SHOW COLUMNS FROM t` — list the resolved table's columns.
    ShowColumns(TableSchema),
    /// `VACUUM [FULL] [ANALYZE]` — reclaim dead row versions across all tables (and, for `ANALYZE`,
    /// recompute every table's statistics).
    Vacuum(crate::ast::VacuumOptions),
    /// `REINDEX ...`: rebuild the target's indexes an earlier release built over `CHAR(n)` columns.
    Reindex(crate::ast::ReindexTarget),
    /// `CLUSTER ...` — accepted as a no-op (NusaDB has no user-visible physical row order to change).
    Cluster,
    /// `CHECKPOINT` — fold the durable log into an image and truncate it. Requires quiescence.
    Checkpoint,
    /// `ANALYZE` — recompute statistics for a table's columns.
    Analyze(AnalyzePlan),
    /// Bare `ANALYZE` (no table) — recompute statistics for every user table.
    AnalyzeAll,
    /// `LOCK TABLE` — acquire a table-level lock on each resolved table.
    LockTable {
        /// Resolved tables to lock, in order.
        tables: Vec<TableSchema>,
        /// The lock mode.
        mode: crate::ast::LockMode,
    },
    /// `PREPARE` — store a parameterized statement in the session.
    Prepare {
        /// The prepared statement's name.
        name: String,
        /// The un-analyzed statement (its `$n` placeholders are bound at `EXECUTE`).
        statement: Box<crate::ast::Statement>,
        /// Number of `$1..$n` placeholders the statement references.
        param_count: usize,
    },
    /// `EXECUTE` — run a prepared statement with constant arguments.
    Execute {
        /// The prepared statement's name.
        name: String,
        /// Constant argument values, one per placeholder, in order.
        args: Vec<ast::Value>,
    },
    /// `DEALLOCATE` — discard a prepared statement, or all of them.
    Deallocate(crate::ast::DeallocateTarget),
    /// `COMMENT ON`: the comment is stored in (or, for `IS NULL`, removed from) the comment catalog.
    Comment(CommentPlan),
    /// `ALTER VIEW ... SET | RESET (security_invoker)`: the view's entry in the view security
    /// catalog is written or removed.
    AlterViewSecurity(AlterViewSecurityPlan),
    /// `DECLARE ... CURSOR` — run the inner query and materialize it as a session cursor.
    DeclareCursor {
        /// The cursor's name.
        name: String,
        /// `SCROLL` was requested.
        scroll: bool,
        /// `WITH HOLD` was requested.
        hold: bool,
        /// The cursor's query plan.
        query: Box<Self>,
    },
    /// `FETCH` from an open cursor, or `MOVE` it.
    FetchCursor {
        /// The cursor's name.
        name: String,
        /// The direction / count.
        direction: crate::ast::FetchDir,
        /// `MOVE`: reposition only, returning the row count instead of the rows.
        is_move: bool,
    },
    /// `CLOSE` an open cursor, or all of them.
    CloseCursor(crate::ast::CloseTarget),
    /// `CREATE SCHEMA`.
    CreateSchema(CreateSchemaPlan),
    /// `DROP SCHEMA`.
    DropSchema(DropSchemaPlan),
    /// `CREATE DATABASE` — single-database compatibility no-op.
    CreateDatabase(CreateDatabasePlan),
    /// `ALTER DATABASE` — single-database compatibility no-op.
    AlterDatabase(AlterDatabasePlan),
    /// `DROP DATABASE` — drop every table in the single database (backup-then-drop, or forced).
    DropDatabase(DropDatabasePlan),
    /// `CREATE EXTENSION` — accepted as a no-op (NusaDB has no extension system); `name` is kept
    /// only for `EXPLAIN`.
    CreateExtension {
        /// The extension name, for `EXPLAIN` output only.
        name: String,
    },
    /// `CREATE SEQUENCE`.
    CreateSequence(CreateSequencePlan),
    /// `ALTER SEQUENCE`.
    AlterSequence(AlterSequencePlan),
    /// `DROP SEQUENCE`.
    DropSequence(DropSequencePlan),
    /// `CREATE INDEX`.
    CreateIndex(CreateIndexPlan),
    /// `DROP INDEX`.
    DropIndex(DropIndexPlan),
    /// `UNION` / `INTERSECT` / `EXCEPT` set operation.
    SetOperation(PhysicalSetOp),
}

/// A node in a `SELECT` execution pipeline.
///
/// Each operator pulls rows from its `input` — a pull-based iterator model the
/// executor implements. Today the only scan is [`PhysicalOperator::SeqScan`];
/// an index scan needs index metadata and table statistics that do not exist
/// yet, and join operators need `JOIN` support — both are future work.
#[derive(Debug, Clone, PartialEq)]
pub enum PhysicalOperator {
    /// Sequential scan over every row of a table.
    SeqScan {
        /// The table to scan.
        table: TableSchema,
        /// Projection pushdown: the source column ordinals this scan
        /// materializes, in ascending order. **Empty = the identity** (decode
        /// every column, the row keeps its full table width). When non-empty it
        /// is a strict subset and the scan yields a *narrowed* row holding only
        /// those columns, in this order — every `Column` reference above the
        /// scan has been rewritten to index the narrowed row. Set only for the
        /// simple single-table shape by the planner's projection-pushdown pass
        /// (`planner::pushdown`).
        columns: Vec<usize>,
    },
    /// `TABLESAMPLE`: keep each input row with probability `percent/100`, drawn from a
    /// deterministic PRNG when `seed` is given (`REPEATABLE`), a per-statement seed otherwise.
    /// Wraps the base scan, before any filter — the reference engine's sampling point.
    Sample {
        /// The sampled row source (the base scan).
        input: Box<Self>,
        /// Percentage of rows to keep, in `[0, 100]`.
        percent: f64,
        /// `REPEATABLE (seed)` — fixed RNG seed; `None` draws one per statement.
        seed: Option<f64>,
    },
    /// Index scan over a named index: yields the visible rows whose key falls in
    /// `[lo, hi]`, in ascending key order. The executor encodes the bound *values* into the index's
    /// order-preserving key bytes; an `Unbounded` end is open. The planner emits this in place of a
    /// `SeqScan` when a predicate maps onto an index.
    IndexScan {
        /// The scanned table (used to decode the fetched tuples into rows).
        table: TableSchema,
        /// The index name, resolved to an `IndexId` at execution.
        index: String,
        /// Lower key bound as key-prefix column values; `Unbounded` for an open start.
        lo: std::ops::Bound<Vec<ast::Value>>,
        /// Upper key bound; `Unbounded` for an open end.
        hi: std::ops::Bound<Vec<ast::Value>>,
        /// How many columns the index key has. A bound with fewer values names a key prefix and
        /// covers every key that starts with it.
        key_columns: usize,
        /// Whether this scan is a *unique point lookup* — an equality bound covering the whole
        /// key of a unique index, so it matches **at most one row**. Informational: the executor
        /// scans identically either way; the reactor-inline point-get gate
        /// ([`crate::plan_is_inline_point_get`]) requires it to bound the work it
        /// admits onto the reactor.
        unique_point: bool,
        /// Scan direction: `Forward` yields ascending key order, `Backward` descending. Set to
        /// `Backward` only by order-by sort-elimination for a `DESC` scan; a plain predicate index
        /// scan is `Forward`.
        direction: nusadb_core::engine::ScanDirection,
        /// Row cap for an `ORDER BY … LIMIT` ordered scan: stop after this many visible rows (the
        /// index yields them in key order, so the first `limit` are exactly the answer). `None` for
        /// a predicate scan, which reads its whole key range.
        limit: Option<usize>,
    },
    /// The rows of a table whose index key starts with one of several values: each key of
    /// `points` is looked up through the index in turn. Chosen for `col IN (...)` or a chain of
    /// `col = a OR col = b`, alone or after equalities on the columns before it. The keys are
    /// distinct and each holds the same number of values, so no row is read twice.
    IndexPoints {
        /// The scanned table.
        table: TableSchema,
        /// The index name, resolved to an `IndexId` at execution.
        index: String,
        /// The key prefixes to look up, in turn.
        points: Vec<Vec<ast::Value>>,
        /// How many columns the index key has.
        key_columns: usize,
        /// Whether each key covers every column of a unique index, so each matches at most one
        /// row.
        unique: bool,
    },
    /// `SELECT ... FOR UPDATE` / `FOR SHARE`: take a row lock on every base-table row that
    /// satisfies `predicate`, then yield `input`'s rows unchanged. Wraps the whole single-table
    /// pipeline; the executor re-scans the base table under the statement's snapshot, locks each
    /// matched `Tid` via `StorageEngine::lock_row`, and only then runs `input` — so a concurrent
    /// writer of a locked row blocks (the lost-update escape hatch). Held until the transaction ends.
    LockRows {
        /// The pipeline whose output rows are returned unchanged.
        input: Box<Self>,
        /// The base table whose rows are locked.
        table: TableSchema,
        /// `WHERE` predicate over the base row (subquery-free); `None` locks every row.
        predicate: Option<TypedExpr>,
        /// `FOR UPDATE` → `Exclusive`, `FOR SHARE` → `Shared`.
        mode: nusadb_core::engine::RowLockMode,
        /// `SKIP LOCKED` (the job-queue pattern): a matched row whose lock another transaction
        /// holds is skipped — excluded from both the locks taken and the pipeline's output —
        /// instead of aborting with a serialization conflict.
        skip_locked: bool,
        /// `NOWAIT`: a matched row another transaction holds locked fails the statement with
        /// `lock_not_available` (`55P03`, non-retryable) instead of the default no-wait
        /// serialization conflict (`40001`, retryable). At most one of `skip_locked`/`nowait` is set.
        nowait: bool,
        /// The query's `ORDER BY` keys: the lock scan walks candidates in this order, so a
        /// `LIMIT` locks exactly the first rows the query returns. Empty = scan order.
        order_by: Vec<OrderByKey>,
        /// `offset + limit` when the query is row-capped: lock only that many rows (walked in
        /// `order_by` order, skipping held rows under `SKIP LOCKED`) instead of every match —
        /// the reference engine's behavior, and what keeps a job-queue worker from locking the
        /// whole table. `None` = lock every matched row.
        lock_cap: Option<u64>,
    },
    /// Produces exactly one row with no columns — the source for a `SELECT`
    /// without a `FROM` clause (e.g. `SELECT 1`).
    OneRow,
    /// Produces one row per entry in `rows`, each built by evaluating its expressions against an empty
    /// input — the source for a `(VALUES ...) AS x` derived table. Every row has the same width.
    Values {
        /// The inline rows, in source order; each is a tuple of column expressions.
        rows: Vec<Vec<TypedExpr>>,
    },
    /// Produces the rows of a `UNION`/`INTERSECT`/`EXCEPT` set operation — the source for a
    /// `(SELECT ... UNION ...) AS x` derived table. Executed by the same path as a top-level set
    /// operation (`run_set_operation`), including its own `ORDER BY`/`LIMIT` and spill handling.
    SetOperation(Box<PhysicalSetOp>),
    /// Drops input rows for which `predicate` does not evaluate to true.
    Filter {
        /// Upstream operator.
        input: Box<Self>,
        /// Boolean row predicate.
        predicate: TypedExpr,
    },
    /// Sorts input rows by the given keys, in priority order.
    Sort {
        /// Upstream operator.
        input: Box<Self>,
        /// Sort keys; they reference source-table columns.
        keys: Vec<OrderByKey>,
        /// `FETCH FIRST n ROWS WITH TIES` cap: when `Some`, after sorting the
        /// operator skips `offset` rows, keeps `count` rows, then extends the result with every
        /// following row that ties the last kept row on `keys`. `None` for an ordinary sort (the
        /// separate [`Limit`](Self::Limit) operator caps the stream instead).
        limit_ties: Option<TiesLimit>,
        /// Limit-aware top-N cap: when `Some(m)`, an enclosing
        /// `LIMIT`/`OFFSET` needs only the first `m = offset + limit` rows in sort order, and
        /// nothing between this sort and that `LIMIT` changes the row count — so the executor
        /// selects the `m` smallest instead of a full O(N log N) sort. The selection is
        /// **result-identical** to the full sort's first `m` rows (same key comparator, same tie
        /// order). Every input row is still consumed, so a `SERIALIZABLE` scan's read set is
        /// unchanged.
        ///
        /// On the **row path** this is a streaming O(N log m) pass retaining O(m) rows, bounded by
        /// `work_mem` (bytes) so a wide-row `LIMIT` cannot hold `m` large rows unchecked. On the
        /// **vectorized path** the operator already buffers its input, so the win is CPU only
        /// (a partial selection instead of a full sort) — the memory profile is that of the
        /// vectorized sort. `None` = full sort required: no bounding `LIMIT`, a `WITH TIES` cap
        /// (that is `limit_ties`), a `DISTINCT`/`DISTINCT ON` dedup or a set-returning projection
        /// between this sort and the `LIMIT`, or an `m` beyond the cap that keeps the bounded set
        /// small. Never set together with `limit_ties`.
        top_n: Option<u64>,
    },
    /// Computes the output columns of each input row.
    Project {
        /// Upstream operator.
        input: Box<Self>,
        /// Output columns, in order.
        columns: Vec<Projection>,
    },
    /// Projection containing a set-returning function: for each input row, the SRF column is
    /// expanded to one output row per produced element, with the scalar columns repeated. Used
    /// instead of [`Project`](Self::Project) when a projection holds a
    /// [`TypedExprKind::SetReturning`]. v1 supports a single SRF per projection.
    ProjectSet {
        /// Upstream operator.
        input: Box<Self>,
        /// Output columns, in order; exactly one carries a `SetReturning` expression.
        columns: Vec<Projection>,
        /// Types of the extra columns the set-returning function appends after its primary output
        /// column, in order: a pair function's value column, or a multi-array unnest's further
        /// arrays. Empty for an ordinary single-column call. Appended before `ordinality`.
        extra_columns: Vec<ColumnType>,
        /// `WITH ORDINALITY`: when `true`, each emitted row appends a 1-based `BIGINT` row
        /// number counting the produced elements per input row.
        ordinality: bool,
    },
    /// Passes through at most `count` rows, then stops.
    Limit {
        /// Upstream operator.
        input: Box<Self>,
        /// Maximum number of rows to emit (`u64::MAX` ≈ unbounded — used for an `OFFSET` with no
        /// `LIMIT`).
        count: u64,
        /// Number of leading rows to skip before emitting (`OFFSET`); `0` for none.
        offset: u64,
    },
    /// Removes duplicate rows from its input (`SELECT DISTINCT`), keeping the
    /// first occurrence of each distinct row. Two rows are duplicates when every
    /// column is "not distinct" (SQL semantics: `NULL` is not distinct from
    /// `NULL`).
    Distinct {
        /// Upstream operator (typically the `Project`).
        input: Box<Self>,
    },
    /// `SELECT DISTINCT ON (keys)` — keeps the **first** input row per distinct `keys` tuple.
    /// Sits below `Project` (above any `Sort`), so `keys` are evaluated against the source
    /// row, and "first" follows the `ORDER BY` the planner placed beneath it. NULL is not distinct
    /// from NULL.
    DistinctOn {
        /// Upstream operator (the `Sort`, or the unsorted source).
        input: Box<Self>,
        /// The `DISTINCT ON` key expressions, evaluated against the input (source) row.
        keys: Vec<TypedExpr>,
    },
    /// Scalar aggregate (no `GROUP BY`): folds the entire input stream into
    /// one output row, one column per [`AggregateCall`].
    ScalarAggregate {
        /// Upstream operator producing rows to fold.
        input: Box<Self>,
        /// Aggregate functions to compute in a single pass.
        calls: Vec<AggregateCall>,
    },
    /// Grouped aggregate (`GROUP BY`): partitions the input stream by the
    /// evaluated `group_keys`, then emits one row per group laid out as
    /// `[group key values ++ aggregate results]`.
    GroupAggregate {
        /// Upstream operator producing rows to group.
        input: Box<Self>,
        /// Group-key expressions, evaluated per input row to form the key.
        group_keys: Vec<TypedExpr>,
        /// Aggregate functions to compute per group, in a single pass.
        calls: Vec<AggregateCall>,
    },
    /// Multi-grouping-set aggregate (`ROLLUP`/`CUBE`/`GROUPING SETS`):
    /// runs the grouped aggregation once per grouping set and unions the
    /// results. Each output row keeps the full `[group key values ++ aggregate
    /// results]` layout of [`GroupAggregate`](Self::GroupAggregate); columns not
    /// activated by a given set are emitted as `NULL`.
    GroupingSetsAggregate {
        /// Upstream operator producing rows to group.
        input: Box<Self>,
        /// The union of all grouping-set key expressions, evaluated per input
        /// row. A grouping set selects a subset of these by index.
        group_keys: Vec<TypedExpr>,
        /// One entry per grouping set: the indices into `group_keys` it groups
        /// by (empty = the grand total over the whole input).
        grouping_sets: Vec<Vec<usize>>,
        /// Aggregate functions to compute per group, in a single pass.
        calls: Vec<AggregateCall>,
    },
    /// Window-function evaluation: computes one column per
    /// [`WindowExpr`] (ranking or aggregate-over-window) and appends it after
    /// the input row's columns, preserving input row order. Each window is
    /// evaluated independently over its own `PARTITION BY` / `ORDER BY`.
    Window {
        /// Upstream operator producing the rows to annotate.
        input: Box<Self>,
        /// Window functions, one appended output column each.
        windows: Vec<WindowExpr>,
        /// Limit-aware top-N cap: when `Some(m)`, an enclosing
        /// `ORDER BY … LIMIT` needs only the first `m` rows in the windows' shared order, and the
        /// windows are **ranking-only** (`ROW_NUMBER`/`RANK`/`DENSE_RANK`) over a **single
        /// partition** — whose value at position `k` depends only on rows at positions `≤ k` — so
        /// the operator computes over just the `m` smallest rows (bounded memory) instead of
        /// materializing the whole input. Result-identical to the full computation for those `m`
        /// rows. The planner sets it only when the outer `ORDER BY` equals the window order (so the
        /// first `m` by window order are exactly the first `m` the `LIMIT` wants). `None` = the full
        /// materializing computation (any partition, navigation/aggregate/distribution function, an
        /// explicit frame, or an order the outer `LIMIT` does not match).
        top_n: Option<u64>,
    },
    /// Nested-loop join: for each `left` row, scan `right` and emit the
    /// concatenated row `[left ++ right]` where `predicate` holds. Outer joins
    /// also emit unmatched rows NULL-padded on the absent side: `Left`/`Full`
    /// keep unmatched left rows (right padded with `right_width` NULLs);
    /// `Right`/`Full` keep unmatched right rows (left padded with `left_width`
    /// NULLs).
    NestedLoopJoin {
        /// Left (outer) input.
        left: Box<Self>,
        /// Right (inner) input — fully scanned once per left row.
        right: Box<Self>,
        /// `ON` predicate over the concatenated row.
        predicate: TypedExpr,
        /// Join kind.
        kind: ast::JoinKind,
        /// Number of columns the left input produces (for NULL-padding the
        /// left side of unmatched right rows in `Right`/`Full` joins).
        left_width: usize,
        /// Number of columns the right input produces (for NULL-padding the
        /// right side of unmatched left rows in `Left`/`Full` joins).
        right_width: usize,
        /// `USING`/`NATURAL` merged-column `(kept-left, hidden-right)` ordinal pairs: each emitted
        /// row's left slot is set to `coalesce(left, right)` (taking the right value when the left
        /// is NULL). Correct for RIGHT/FULL unmatched rows, a no-op for INNER/LEFT. Empty for `ON`.
        coalesce_pairs: Vec<(usize, usize)>,
    },
    /// Hash join: builds a hash table on the `right` input keyed by the
    /// right-hand side of each equi-key, then probes it once per `left` row.
    /// Equivalent in result to a [`NestedLoopJoin`](Self::NestedLoopJoin) whose
    /// predicate is `(keys[0].left = keys[0].right) AND ... AND residual`, but
    /// `O(left + right)` instead of `O(left × right)`.
    ///
    /// A key with a `NULL` on either side never matches (SQL `NULL = NULL` is
    /// unknown), so such rows are treated as unmatched — preserving correct
    /// outer-join NULL-padding.
    HashJoin {
        /// Left (probe) input.
        left: Box<Self>,
        /// Right (build) input — fully materialized into the hash table.
        right: Box<Self>,
        /// Equi-join keys. Each `left`/`right` expression references the
        /// concatenated row's ordinals (left columns `< left_width`, right
        /// columns `>= left_width`); the executor evaluates them against the
        /// appropriate padded side.
        keys: Vec<HashKey>,
        /// Leftover (non-equi) `ON` conjuncts applied to each hash-matched pair,
        /// over the concatenated row. `None` when the predicate was purely
        /// equi-joins.
        residual: Option<TypedExpr>,
        /// Join kind.
        kind: ast::JoinKind,
        /// Columns the left input produces (NULL-padding for `Right`/`Full`).
        left_width: usize,
        /// Columns the right input produces (NULL-padding for `Left`/`Full`).
        right_width: usize,
        /// `USING`/`NATURAL` merged-column `(kept-left, hidden-right)` ordinal pairs: each emitted
        /// row's left slot is set to `coalesce(left, right)` (taking the right value when the left
        /// is NULL). Correct for RIGHT/FULL unmatched rows, a no-op for INNER/LEFT. Empty for `ON`.
        coalesce_pairs: Vec<(usize, usize)>,
    },
    /// `LATERAL` join: a dependent join where the `right` input is re-executed once per
    /// `left` row, with that row bound as the enclosing scope so the subquery's correlated
    /// references (`OuterColumn`) read it. Unlike [`NestedLoopJoin`](Self::NestedLoopJoin), whose
    /// `right` is scanned once and reused, `LATERAL` parameterizes `right` by the current left row.
    /// Only `Inner`/`Left`/`Cross` are valid (a right/full lateral join is meaningless — the right
    /// side depends on the left).
    LateralJoin {
        /// Left (outer) input — materialized; each row parameterizes `right`.
        left: Box<Self>,
        /// Right (inner) input — re-executed per left row with that row bound as the outer scope.
        right: Box<Self>,
        /// `ON` predicate over the concatenated `[left ++ right]` row (`true` for `CROSS`).
        predicate: TypedExpr,
        /// Join kind — `Inner`, `Left` (NULL-pad unmatched left rows), or `Cross`.
        kind: ast::JoinKind,
        /// Number of columns the right input produces (for NULL-padding a `Left` join).
        right_width: usize,
    },
    /// An `information_schema` view scan: yields metadata rows from the engine for the
    /// requested view (`tables`/`columns`/`schemata`/`views`). Behaves like a `SeqScan` over a
    /// synthetic table whose rows come from engine introspection rather than storage, so the entire
    /// SQL pipeline (WHERE/Project/Sort/Limit) applies naturally on top.
    InfoSchemaScan {
        /// Which `information_schema` view to produce metadata for.
        view: InfoSchemaView,
        /// The tables the query's filter keeps rows of; the scan may leave out the rest.
        scope: InfoSchemaScope,
    },
    /// Vector k-nearest-neighbours: the top-`k` rows of `table` ordered by `column <=> query`
    /// (cosine distance), ascending. The planner emits this for `ORDER BY col <=> q LIMIT k`
    /// over a plain single-table scan. At execution it uses an HNSW index when one is declared on the
    /// column (approximate, fast) and otherwise falls back to an exact scan+sort — the result is the
    /// `k` nearest rows in distance order either way.
    VectorKnn {
        /// The scanned table (its rows are the candidates; also the vector-index catalog lookup key).
        table: TableSchema,
        /// Ordinal of the indexed `VECTOR(n)` column in `table`.
        column_ordinal: usize,
        /// The query vector expression (a constant — references no row column).
        query: TypedExpr,
        /// The distance the query asked for, from its operator. The declared index is used only if it
        /// was built under this same metric; otherwise the executor scans exactly.
        metric: crate::hnsw::Metric,
        /// Number of nearest rows to return.
        k: u64,
        /// Optional `WHERE` predicate over the source row: only rows passing it are
        /// returned. With an HNSW index the search over-fetches and post-filters; if too few pass it
        /// falls back to an exact filtered scan, so a selective filter never under-returns.
        filter: Option<TypedExpr>,
    },
    /// `WITH RECURSIVE`: materialize each CTE to a fixpoint, bind it to its synthetic table,
    /// then run `body`. The bindings are dropped after `body` produces its rows.
    WithRecursive {
        /// The recursive CTEs to materialize, in declaration order.
        ctes: Vec<PhysicalRecursiveCte>,
        /// The query body, which scans the bound CTE tables.
        body: Box<Self>,
    },
    /// Data-modifying CTEs: run each statement once, bind its `RETURNING` rows to the
    /// CTE's synthetic table, then run `body` (which scans those tables). Bindings drop after the body.
    WithModifying {
        /// The data-modifying CTEs to run, in declaration order.
        ctes: Vec<PhysicalModifyingCte>,
        /// The query body, which reads the bound CTE relations.
        body: Box<Self>,
    },
}

/// A lowered [`ModifyingCteDef`]: the data-modifying statement as a runnable plan, plus the synthetic
/// table id its `RETURNING` rows bind to.
#[derive(Debug, Clone, PartialEq)]
pub struct PhysicalModifyingCte {
    /// Synthetic table id the `RETURNING` rows bind to.
    pub id: nusadb_core::TableId,
    /// The planned data-modifying statement (`PhysicalPlan::Insert`/`Update`/`Delete`), run once.
    pub plan: PhysicalPlan,
}

/// A lowered [`RecursiveCteDef`]: the base + recursive terms as physical operators.
#[derive(Debug, Clone, PartialEq)]
pub struct PhysicalRecursiveCte {
    /// Synthetic table id the CTE is bound to.
    pub id: nusadb_core::TableId,
    /// The non-recursive base term.
    pub base: Box<PhysicalOperator>,
    /// The recursive term, which scans the CTE's working set.
    pub recursive: Box<PhysicalOperator>,
    /// `UNION ALL` vs `UNION` (distinct).
    pub union_all: bool,
}

/// One equi-join key of a [`PhysicalOperator::HashJoin`]: a pair of expressions
/// that must compare equal, where `left` references only left-input columns and
/// `right` references only right-input columns.
#[derive(Debug, Clone, PartialEq)]
pub struct HashKey {
    /// Left-side key expression (references left-input columns only).
    pub left: TypedExpr,
    /// Right-side key expression (references right-input columns only).
    pub right: TypedExpr,
}
