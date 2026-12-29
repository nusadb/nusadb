//! L3 — SQL engine.
//!
//! Pipeline: [`parser`] → [`analyzer`] → [`planner`] → [`executor`]. Executor processes
//! data in 1024-row vectorized batches; SIMD AVX2 used in hot paths (filter, project,
//! hash). The parser is a thin wrapper around `sqlparser-rs`; downstream code uses
//! our internal [`ast`] types, never `sqlparser` types directly (anti-corruption layer).
//!
//! # Stage
//!
//! the SQL engine layer (parser, analyzer, planner, executor).

#![warn(missing_docs)]

pub mod analyzer;
pub mod ast;
pub mod batch;
pub mod binary;
pub mod bit;
pub mod cancel;
pub mod composite;
pub mod copy;
pub mod display;
pub mod error;
pub mod executor;
pub mod fts;
pub mod geometry;
pub mod hnsw;
pub mod inet;
pub mod interval;
pub mod json;
pub mod json_text;
pub mod jsonb;
pub mod macaddr;
pub mod macaddr8;
pub mod memory;
pub mod notice;
pub mod numeric;
pub mod numeric_ln;
pub mod params;
pub mod parser;
pub mod plan_cache;
pub mod planner;
pub mod range;
pub mod rbac;
pub mod retry;
pub mod sessions;
pub(crate) mod sqlstate;
pub mod stack;
pub mod temporal;
pub mod two_phase;
pub mod udf;
pub mod vector;
pub mod vectorized;
pub mod xml;

pub use analyzer::describe_statement;
pub use analyzer::{
    Catalog, FunctionDef, IndexInfo, NameBindings, PolicyDef, ProcedureDef, PruneConstraint,
    PruneOp, RoutineNames, SYNTHETIC_TYPE_CHECK_PREFIX, SYSTEM_TABLE_PREFIX, analyze,
};
pub use batch::{
    Array, ArrayRef, BinaryArray, BooleanArray, DateArray, DecimalArray, Field, Float64Array,
    Int64Array, IntervalArray, JsonArray, ListArray, PrimitiveArray, PrimitiveType, RecordBatch,
    RecordBatchScan, Schema, StringArray, TemporalArray, TemporalKind, TimeArray, TimestampArray,
    TimestampTzArray, Uuid, UuidArray, schema_from_columns,
};
pub use error::{Error, INTERNAL_ERROR};
pub use executor::{
    AmbiguousDefault, AmbiguousKeys, AutoAnalyzeSweep, ColumnShape, CursorStore,
    DeadTemporarySchemas, DefaultRepair, ExecutionResult, LegacyNote, OrphanedSchemaObject,
    PreparedStore, Row, RowSink, RowsCommand, Session, SessionWrite, SettledMatviews,
    SettledSequences, SettledViews, SpillConfig, StreamOutcome, SyncedDependencies,
    auto_analyze_stale_tables, auto_analyze_stale_tables_in, canonical_setting_value,
    canonicalize_bool_setting, canonicalize_client_min_messages, canonicalize_timezone_setting,
    catalog_approx_row_count, catalog_approx_row_count_in, catalog_list_indexes,
    catalog_list_indexes_in, catalog_table_stats, catalog_table_stats_in, check_settable_parameter,
    check_showable_parameter, copy_column_count_in, copy_from, copy_from_bytes_in,
    copy_from_bytes_with_settings_in, copy_from_in, copy_to, copy_to_bytes_in,
    copy_to_bytes_with_columns_in, copy_to_bytes_with_settings_in, copy_to_in,
    describe_column_types, describe_columns, describe_prepared_execute, domain_base_type,
    drop_schema_cascade, drop_temp_schema, execute, execute_in_txn, execute_in_txn_as,
    execute_in_txn_as_streaming, execute_in_txn_as_streaming_with_cursors,
    execute_in_txn_as_streaming_with_prepared, execute_in_txn_as_streaming_with_settings,
    execute_in_txn_as_with_settings, freeze_dangling_policies, held_by_statements, inheritance_any,
    inheritance_descendants, inheritance_partition_fingerprint, is_cursor_plan, is_prepare_plan,
    lookup_composite, lookup_composite_column, lookup_enum, lookup_enum_column,
    lookup_function_definition, lookup_function_definition_in, lookup_policies_for,
    lookup_policy_bindings, lookup_procedure_def, lookup_view_bindings, lookup_view_check_option,
    lookup_view_columns, lookup_view_definer, lookup_view_definition, maintenance_work_mem,
    note_ambiguous_keys, note_legacy_char_indexes, note_legacy_sequences,
    note_legacy_sequences_among, orphaned_schema_objects, parse_work_mem, partition_key_columns,
    partitions_to_prune, pin_statement_timezone, pin_transaction_start,
    purge_dead_temporary_schemas, purge_schema_catalogs, record_legacy_routines,
    reindex_each_table, reindex_in_block, release_advisory_locks, repair_misfiled_column_defaults,
    reserved_prefix_schemas, resolve_copy_table, resolve_function_definition, rls_filters_session,
    rls_table_enabled, rls_table_forced, role_schema, routine_key, routine_search_path,
    sequence_filed_in, sequence_id, sequence_in, session_inheritance_descendants,
    session_temp_schema_name, set_maintenance_work_mem, set_max_value_bytes, set_memory_shares,
    set_spill_config, set_spill_encryption, set_spill_limit, set_stages_share, set_work_mem,
    settle_incremental_views, settle_materialized_views, settle_unowned_sequences,
    show_all_session_variables, show_session_variable, spilled_bytes, stamp_transaction_start,
    statement_tz_offset_secs, sync_routine_dependencies, take_session_writes, type_identity,
    type_schema, unset_parameter_value, view_filed_in, view_has_instead_of_trigger,
    wall_clock_micros, work_mem,
};
pub use executor::{ColumnOrigin, plan_column_origins};

/// The bootstrap database superuser, which bypasses row-level security.
///
/// NusaDB does not yet model per-role `SUPERUSER` attributes, so a session is a superuser exactly
/// when it runs as this user. The wire server reports it from the connection's authenticated user.
pub const BOOTSTRAP_SUPERUSER: &str = "nusadb-root";

/// The release version this build reports: `version()`, `server_version` and `--version`.
///
/// A release build sets it from the release tag through the build-time variable
/// `NUSADB_VERSION` (for example `0.1.0-beta.22`); a build without it, or with it empty, reports
/// the workspace version. The value must be the workspace version, alone or followed by a `-` and
/// a pre-release part of letters, digits and dots, or the build fails.
pub const VERSION: &str = match option_env!("NUSADB_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => env!("CARGO_PKG_VERSION"),
};

const _: () = assert!(
    release_version_matches(VERSION.as_bytes(), env!("CARGO_PKG_VERSION").as_bytes()),
    "NUSADB_VERSION must be the workspace version, optionally followed by -<pre-release>"
);

/// Whether `version` is `workspace`, or `workspace` followed by `-` and a non-empty pre-release
/// part of ASCII letters, digits and dots.
const fn release_version_matches(mut version: &[u8], mut workspace: &[u8]) -> bool {
    while let Some((want, rest)) = workspace.split_first() {
        let Some((got, after)) = version.split_first() else {
            return false;
        };
        if *got != *want {
            return false;
        }
        workspace = rest;
        version = after;
    }
    let Some((dash, mut pre)) = version.split_first() else {
        return true;
    };
    if *dash != b'-' || pre.is_empty() {
        return false;
    }
    while let Some((byte, rest)) = pre.split_first() {
        if !(byte.is_ascii_alphanumeric() || *byte == b'.') {
            return false;
        }
        pre = rest;
    }
    true
}

/// The reserved settings-snapshot key the wire stamps with the connection's database.
///
/// Read by the session so `CURRENT_DATABASE()` reflects which physical database the connection is in.
/// A client cannot make `current_database()` lie: the wire re-stamps this key with the real
/// connection database into a fresh per-statement snapshot *after* cloning the GUC store, so any
/// value a `SET` might have placed there is overwritten before the session reads it. Like every
/// [reserved setting](is_reserved_setting), a client can neither `SET` nor read it.
pub const CONNECTION_DATABASE_SETTING: &str = "\u{0}conn_database";

/// The reserved settings-snapshot key the wire stamps with the role the connection logged in as.
///
/// `SET ROLE` changes the role a statement acts as; this key keeps the session's own role, which
/// `ALTER ... OWNER TO SESSION_USER` names. Like every [reserved setting](is_reserved_setting), a
/// client can neither `SET` nor read it.
pub const CONNECTION_SESSION_USER_SETTING: &str = "\u{0}conn_session_user";

/// The reserved settings-snapshot key the wire stamps with the connection's process id, the one
/// its cancel key carries.
///
/// `nusadb_backend_pid()` reads it, and the `nusadb_sessions` view finds the connection's own
/// server and database through it (see [`sessions`]). Like every [reserved
/// setting](is_reserved_setting), a client can neither `SET` nor read it.
pub const CONNECTION_PID_SETTING: &str = "\u{0}conn_pid";

/// The prefix of the schema names kept for the system.
///
/// `CREATE SCHEMA` refuses a name that starts with it (`42939`), so sessions' temporary schemas ([`TEMP_SCHEMA_PREFIX`]) and any schema a later
/// release adds under it cannot be taken by a user.
pub const RESERVED_SCHEMA_PREFIX: &str = "nusadb_";

/// The prefix of a session's temporary schema (`nusadb_temp_<id>`, see
/// [`session_temp_schema_name`]).
pub const TEMP_SCHEMA_PREFIX: &str = "nusadb_temp_";

/// The reserved settings-snapshot key the wire stamps with the connection's temporary schema name
/// (`nusadb_temp_<backend-pid>`, see [`session_temp_schema_name`]).
///
/// A temporary table lives in a per-connection non-durable schema; an unqualified name resolves
/// there before the `search_path`. The wire stamps this key into the connection's GUC store so both
/// analysis (via [`Catalog::temp_schema`], read from the catalog's
/// settings) and execution (via the pinned session context) agree on which temp schema this
/// connection owns. Like every [reserved setting](is_reserved_setting), a client can neither `SET`
/// nor read it.
pub const CONNECTION_TEMP_SCHEMA_SETTING: &str = "\u{0}conn_temp_schema";

/// The reserved settings-snapshot key carrying the start of the connection's open transaction
/// block, written by [`stamp_transaction_start`].
///
/// `NOW()`, `CURRENT_TIMESTAMP` and the other transaction-time functions report this instant in
/// every statement of the block. The value names the transaction it belongs to, and a statement
/// running under any other transaction ignores it. Like every [reserved
/// setting](is_reserved_setting), a client can neither `SET` nor read it.
pub const TRANSACTION_START_SETTING: &str = "\u{0}txn_start";

/// Whether `name` is a reserved settings key: one the server keeps for its own connection state,
/// marked by a leading NUL.
///
/// A leading NUL keeps these keys out of ordinary identifier space, but a quoted identifier can
/// still carry one (`SHOW "<NUL>txn_start"`), so the name alone protects nothing. Every client
/// path checks this instead: `SET` refuses such a name, and `SHOW` and `current_setting` treat it
/// as an unknown parameter, so a client can neither forge nor read the connection's state.
#[must_use]
pub fn is_reserved_setting(name: &str) -> bool {
    name.starts_with('\u{0}')
}

/// The `search_path` of a session that has not set one: the schema named after its role, when
/// there is one, then the default schema.
pub const DEFAULT_SEARCH_PATH: &str = "\"$user\", public";

/// The ordered list of schemas an unqualified name resolves through, for a role with no schema of
/// its own name.
///
/// See [`search_path_schemas_for`].
#[must_use]
pub fn search_path_schemas(search_path: Option<&str>) -> Vec<String> {
    search_path_schemas_for(search_path, || None)
}

/// The ordered list of schemas an unqualified name resolves through, derived from a `search_path`
/// GUC value, for a role whose own schema `user_schema` names.
///
/// Splits the (possibly comma-separated) `search_path` into its entries, trimming quotes/whitespace
/// and dropping empties/duplicates while preserving order. A `$user` entry names the schema
/// `user_schema` answers with (the schema named after the current role, when one exists) and is
/// passed over when it answers `None`; `user_schema` is asked only when the path holds such an
/// entry. `public` is always appended as the final fallback if it is not already listed, so a bare
/// name still resolves there. An unset `search_path` is [`DEFAULT_SEARCH_PATH`]; an empty one
/// yields `[public]`.
#[must_use]
pub fn search_path_schemas_for(
    search_path: Option<&str>,
    user_schema: impl FnOnce() -> Option<String>,
) -> Vec<String> {
    let mut user_schema = Some(user_schema);
    let mut out: Vec<String> = Vec::new();
    for part in search_path.unwrap_or(DEFAULT_SEARCH_PATH).split(',') {
        let s = part.trim().trim_matches(['"', '\'']).trim();
        let schema = if s == "$user" {
            match user_schema.take().and_then(|find| find()) {
                Some(schema) => schema,
                None => continue,
            }
        } else {
            s.to_owned()
        };
        if !schema.is_empty() && !out.contains(&schema) {
            out.push(schema);
        }
    }
    if !out.iter().any(|x| x == nusadb_core::PUBLIC_SCHEMA) {
        out.push(nusadb_core::PUBLIC_SCHEMA.to_owned());
    }
    out
}

/// The session's current schema derived from a `search_path` GUC value — the first entry of
/// the [`search_path_schemas`] list, i.e. where an unqualified name is created. `public` when unset.
#[must_use]
pub fn current_schema_for_search_path(search_path: Option<&str>) -> String {
    current_schema_for_search_path_for(search_path, || None)
}

/// [`current_schema_for_search_path`] for a role whose own schema `user_schema` names (see
/// [`search_path_schemas_for`]).
#[must_use]
pub fn current_schema_for_search_path_for(
    search_path: Option<&str>,
    user_schema: impl FnOnce() -> Option<String>,
) -> String {
    search_path_schemas_for(search_path, user_schema)
        .into_iter()
        .next()
        .unwrap_or_else(|| nusadb_core::PUBLIC_SCHEMA.to_owned())
}
pub use params::{bind_parameters, bind_parameters_typed, parameter_count};
pub use parser::{parse, skip_leading_comments, split_statements};
pub use plan_cache::{PlanCache, plan_cached};
pub use planner::{LogicalPlan, PhysicalOperator, PhysicalPlan, plan, plan_is_inline_point_get};
pub use vectorized::{Filter, Limit, Operator, Project, SeqScan, Sort};

/// Vectorized batch size — every operator processes exactly this many rows at once.
///
/// Matches AVX2 lane multiples (4 × i64 = 32 lanes; 8 × i32 = 128 lanes; etc.).
pub const BATCH_SIZE: usize = 1024;

#[cfg(test)]
mod search_path_tests {
    use super::{current_schema_for_search_path as cs, search_path_schemas as sp};

    #[test]
    fn current_schema_derives_from_search_path() {
        // Unset / empty fall back to the default namespace.
        assert_eq!(cs(None), "public");
        assert_eq!(cs(Some("")), "public");
        assert_eq!(cs(Some("   ")), "public");
        // A single schema, with or without quotes/whitespace.
        assert_eq!(cs(Some("app")), "app");
        assert_eq!(cs(Some("  app  ")), "app");
        assert_eq!(cs(Some("'app'")), "app");
        assert_eq!(cs(Some("\"app\"")), "app");
        // A list takes the first entry.
        assert_eq!(cs(Some("app, public")), "app");
        assert_eq!(cs(Some("reporting,app,public")), "reporting");
    }

    #[test]
    fn search_path_is_an_ordered_deduped_list_ending_in_public() {
        // Unset / empty → just public.
        assert_eq!(sp(None), vec!["public"]);
        assert_eq!(sp(Some("")), vec!["public"]);
        // A single schema gains public as the trailing fallback.
        assert_eq!(sp(Some("app")), vec!["app", "public"]);
        // An explicit list preserves order; public is not re-appended if already present.
        assert_eq!(sp(Some("a, b, public")), vec!["a", "b", "public"]);
        assert_eq!(sp(Some("public, a")), vec!["public", "a"]);
        // Whitespace/quotes trimmed; duplicates dropped preserving first occurrence.
        assert_eq!(sp(Some(" 'a' , a , b ")), vec!["a", "b", "public"]);
    }

    #[test]
    fn user_entry_names_the_roles_own_schema_or_nothing() {
        use super::{current_schema_for_search_path_for as csf, search_path_schemas_for as spf};
        let own = || Some("alice".to_owned());
        // Unset: the default path, the role's own schema first.
        assert_eq!(spf(None, own), vec!["alice", "public"]);
        assert_eq!(sp(None), vec!["public"]);
        assert_eq!(spf(Some("\"$user\", public"), own), vec!["alice", "public"]);
        assert_eq!(spf(Some("app, $user"), own), vec!["app", "alice", "public"]);
        assert_eq!(spf(Some("alice, \"$user\""), own), vec!["alice", "public"]);
        // Without a schema of its own the entry is passed over.
        assert_eq!(spf(Some("\"$user\", app"), || None), vec!["app", "public"]);
        assert_eq!(cs(Some("\"$user\", public")), "public");
        assert_eq!(csf(None, own), "alice");
        // Asked only for a path that holds the entry.
        assert_eq!(
            spf(Some("app"), || panic!("asked without a $user entry")),
            vec!["app", "public"]
        );
        assert_eq!(
            spf(Some(""), || panic!("asked for an empty path")),
            vec!["public"]
        );
    }
}

#[cfg(test)]
mod release_version_tests {
    use super::release_version_matches as matches;

    #[test]
    fn a_release_version_is_the_workspace_version_with_an_optional_pre_release() {
        for (version, want) in [
            ("0.1.0", true),
            ("0.1.0-beta.22", true),
            ("0.1.0-rc1", true),
            ("0.1.1", false),
            ("0.1.0-", false),
            ("0.1.0beta", false),
            ("0.1.0-beta 2", false),
            ("0.1.0-beta/2", false),
            ("0.1", false),
            ("", false),
        ] {
            assert_eq!(matches(version.as_bytes(), b"0.1.0"), want, "{version}");
        }
    }
}
