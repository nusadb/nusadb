//! DDL statement types: CREATE/DROP/ALTER/TRUNCATE + constraints.
//!
//! Pure AST types split verbatim out of `ast/mod.rs` (ADR 007). Sibling types resolve via
//! `use super::*` (re-exported by the parent).
#![allow(clippy::wildcard_imports)]

use super::*;
use nusadb_core::ColumnType;

/// The `ON COMMIT` action of a `CREATE TEMPORARY TABLE`.
///
/// Determines what happens to the table at the end of each transaction. Meaningful only for temporary
/// tables (a non-temp `ON COMMIT` is rejected by the analyzer); the wire layer, which owns the
/// per-connection transaction boundaries, fires the non-default actions after each successful
/// `COMMIT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnCommit {
    /// `ON COMMIT PRESERVE ROWS` (also the default when no clause is given) — the table and its rows
    /// persist across commits, for the life of the session.
    #[default]
    PreserveRows,
    /// `ON COMMIT DELETE ROWS` — the table's rows are emptied at the end of every transaction; the
    /// table itself persists.
    DeleteRows,
    /// `ON COMMIT DROP` — the table is dropped at the end of the transaction that created it.
    Drop,
}

/// The `INCLUDING` options of `CREATE TABLE (LIKE src INCLUDING ...)`.
///
/// Selects which of `src`'s properties are copied beyond its columns. `EXCLUDING` (the default
/// for every option) leaves an option `false`; `INCLUDING ALL` sets every one.
/// `COMMENTS`/`STATISTICS`/`STORAGE`/`COMPRESSION` are accepted in the syntax but carry no flag:
/// this engine stores nothing under them to copy (comments are accepted and discarded; the
/// physical knobs do not exist).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each bool is one independent INCLUDING option, not a state machine"
)]
pub struct LikeOptions {
    /// `INCLUDING DEFAULTS` — copy column `DEFAULT` expressions (a `SERIAL` column's default keeps
    /// pointing at the SOURCE table's sequence, exactly like the reference engine).
    pub defaults: bool,
    /// `INCLUDING CONSTRAINTS` — copy user `CHECK` constraints (with their original names).
    pub constraints: bool,
    /// `INCLUDING INDEXES` — copy `PRIMARY KEY`/`UNIQUE` constraints and secondary indexes, renamed
    /// onto the new table.
    pub indexes: bool,
    /// `INCLUDING IDENTITY` — copy `GENERATED ... AS IDENTITY` columns' identity property, with a
    /// fresh backing sequence for the new table.
    pub identity: bool,
    /// `INCLUDING GENERATED` — copy `GENERATED ALWAYS AS (...) STORED` generation expressions.
    pub generated: bool,
}

/// `CREATE TABLE name (columns...)`.
// Not `Eq`: a table-level `CHECK` constraint carries an `Expr`, which is only `PartialEq`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    /// Explicit schema qualifier to create the table in: `Some(schema)` for `CREATE TABLE
    /// schema.t`, `None` when unqualified (created in the session's current schema).
    pub schema: Option<String>,
    /// Table name.
    pub name: String,
    /// Columns in declaration order; always non-empty.
    pub columns: Vec<ColumnDef>,
    /// Table-level constraints (`PRIMARY KEY`/`UNIQUE`/`FOREIGN KEY`/`CHECK`), in declaration order.
    pub constraints: Vec<TableConstraint>,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// `CREATE TEMP`/`TEMPORARY TABLE` — the table is created in the session's non-durable temporary
    /// schema (`nusadb_temp_<id>`) rather than the search-path schema, and an unqualified name
    /// resolves there first. `GLOBAL`/`LOCAL` are treated alike. `false` for an ordinary table.
    pub temporary: bool,
    /// `CREATE TABLE t (LIKE src)` — copy `src`'s columns (their type, width, and `NOT NULL`) into
    /// this table's column list. `None` for an ordinary create. The columns are resolved from the
    /// catalog at analysis (the parser has no catalog), and the width-enforcing checks are copied at
    /// execution, so the copy preserves the declared width the runtime `ColumnType` alone would lose.
    pub like_source: Option<String>,
    /// The `INCLUDING`/`EXCLUDING` options given with `LIKE` (all `false` for the bare form).
    pub like_options: LikeOptions,
    /// `ON COMMIT {PRESERVE ROWS | DELETE ROWS | DROP}` — the end-of-transaction disposition of a
    /// temporary table (see [`OnCommit`]). [`PreserveRows`](OnCommit::PreserveRows) for the default /
    /// an ordinary table. A non-default action on a non-temporary table is rejected by the analyzer.
    pub on_commit: OnCommit,
    /// `INHERITS (parent[, ...])` — the parent tables this table inherits from, in written order.
    /// The child's column list is the parents' columns (deduped by name) followed by its own; a query
    /// on a parent includes this table's rows unless it says `ONLY`. Empty for a non-inheriting table.
    pub inherits: Vec<String>,
    /// `PARTITION BY RANGE (col)` — this table is a range-partitioned parent keyed on `col`; it holds
    /// no rows of its own, and `INSERT` routes each row to the partition whose bound contains the key.
    /// `None` for an ordinary table.
    pub partition_by: Option<PartitionBy>,
    /// `PARTITION OF parent FOR VALUES FROM (lo) TO (hi)` — this table is a range partition of
    /// `parent`, holding the rows whose key falls in `[lo, hi)`. It inherits `parent`'s columns.
    /// `None` for a non-partition table.
    pub partition_of: Option<PartitionOf>,
}

/// The partitioning strategy of a `PARTITION BY` parent. Single-column only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionStrategy {
    /// `PARTITION BY RANGE (col)` — each partition owns a `[from, to)` key range.
    Range,
    /// `PARTITION BY LIST (col)` — each partition owns an explicit set of key values.
    List,
    /// `PARTITION BY HASH (col)` — each partition owns keys where `hash(key) mod modulus = remainder`.
    Hash,
}

/// `PARTITION BY {RANGE|LIST|HASH} (col, ...)` on a partitioned parent. `RANGE` and `HASH` accept a
/// multi-column key; `LIST` is single-column (enforced by the analyzer).
#[derive(Debug, Clone, PartialEq)]
pub struct PartitionBy {
    /// The partitioning strategy.
    pub strategy: PartitionStrategy,
    /// The partition-key parts, in order (always non-empty).
    pub keys: Vec<PartitionKey>,
}

/// One declared part of a partition key: a plain column, or a parenthesized expression.
#[derive(Debug, Clone, PartialEq)]
pub enum PartitionKey {
    /// A key column, by name.
    Column(String),
    /// A key expression (`PARTITION BY RANGE ((k % 10))`): the converted expression for
    /// analysis, plus its SQL text for the partition catalog (re-analyzed wherever key values
    /// are computed, like a stored CHECK predicate).
    Expression {
        /// The parsed expression.
        expr: Box<Expr>,
        /// Its canonical SQL text, parenthesized.
        sql: String,
    },
}

/// One element of a range-partition bound tuple: a constant expression, or an unbounded marker.
///
/// `MINVALUE` sorts below every value and `MAXVALUE` above, so `FROM (MINVALUE)` opens the range
/// downward and `TO (MAXVALUE)` upward. Every element after a marker must repeat that marker.
#[derive(Debug, Clone, PartialEq)]
pub enum RangeBoundValue {
    /// A constant bound expression.
    Expr(Expr),
    /// `MINVALUE` — below every value.
    MinValue,
    /// `MAXVALUE` — above every value.
    MaxValue,
}

/// The bound of a partition, matching its parent's strategy.
#[derive(Debug, Clone, PartialEq)]
pub enum PartitionBound {
    /// `FOR VALUES FROM (from, ...) TO (to, ...)` — the `[from, to)` key range, compared as a tuple
    /// (lexicographically) for a multi-column key. Each side has one value per key column.
    Range {
        /// Inclusive lower bound, one value per key column.
        from: Vec<RangeBoundValue>,
        /// Exclusive upper bound, one value per key column.
        to: Vec<RangeBoundValue>,
    },
    /// `FOR VALUES IN (v, ...)` — the explicit key values this partition holds.
    List(Vec<Expr>),
    /// `FOR VALUES WITH (MODULUS m, REMAINDER r)` — keys where `hash(key) mod m = r`.
    Hash {
        /// The modulus (shared by all hash partitions of the parent).
        modulus: u64,
        /// This partition's remainder (`0 <= remainder < modulus`).
        remainder: u64,
    },
    /// `DEFAULT` — the catch-all partition that holds every row matching no sibling's bound. At most
    /// one per parent; not allowed under a `HASH` parent.
    Default,
}

/// `PARTITION OF parent FOR VALUES ...` — a partition of a partitioned parent.
#[derive(Debug, Clone, PartialEq)]
pub struct PartitionOf {
    /// The parent's explicit schema qualifier (`Some` for `schema.parent`), or `None` for a bare
    /// name resolved through the session search path.
    pub schema: Option<String>,
    /// The partitioned parent table this is a partition of.
    pub parent: String,
    /// This partition's bound (its kind must match the parent's strategy).
    pub bound: PartitionBound,
}

/// `CREATE TABLE [IF NOT EXISTS] name AS <select>`.
///
/// The new table's schema is derived from the query's output (name + type per projected column); use
/// column aliases in the `SELECT` to name the output columns. The query's rows are inserted at
/// creation time.
// Not `Eq`: the `Select` body carries `Expr`s, which are only `PartialEq`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableAs {
    /// Schema to create the table in; `None` targets the session's current schema.
    pub schema: Option<String>,
    /// Table name.
    pub name: String,
    /// The source query — any supported `SELECT`.
    pub query: Box<Select>,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
}

/// One column definition inside a [`CreateTable`].
// Not `Eq`: `default`/`generated` carry an `Expr`, which is only `PartialEq`.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent column attribute (NULL/PK/UNIQUE/SERIAL), not a state flag"
)]
pub struct ColumnDef {
    /// Column name.
    pub name: String,
    /// Column type, mapped onto the catalog's [`ColumnType`] vocabulary.
    pub ty: ColumnType,
    /// A user-defined type name (e.g. an `ENUM` created by `CREATE TYPE`) the parser could not
    /// resolve to a built-in type, carried so the executor can resolve it against the type catalog at
    /// `CREATE TABLE` time. `ty` holds the placeholder storage type (`TEXT`); `None` for an
    /// ordinary built-in type.
    pub udt_name: Option<String>,
    /// Whether the column accepts `NULL`. `NOT NULL` and `PRIMARY KEY` clear this.
    pub nullable: bool,
    /// Whether the column carries a `PRIMARY KEY` clause.
    pub primary_key: bool,
    /// Whether the column carries a (non-primary) `UNIQUE` clause.
    pub unique: bool,
    /// `DEFAULT <expr>` — value expression applied when the column is omitted.
    /// Boxed to keep `ColumnDef` small (it lives in `Vec<ColumnDef>` throughout the plan).
    pub default: Option<Box<Expr>>,
    /// The `DEFAULT` expression's canonical SQL text, carried alongside [`default`](Self::default) so
    /// the executor can persist it in the column-default catalog and re-parse it per write,
    /// mirroring how a `CHECK` predicate carries `predicate_sql`. `None` when there is no default.
    pub default_sql: Option<String>,
    /// `GENERATED ALWAYS AS (<expr>) [STORED|VIRTUAL]` — a computed column.
    pub generated: Option<GeneratedColumn>,
    /// `true` for a `SERIAL`/`BIGSERIAL`/`SMALLSERIAL` column: an auto-incrementing `INT`
    /// backed by a per-column sequence. Implies `NOT NULL`; an omitted value gets the next sequence
    /// value. Mutually exclusive with an explicit `DEFAULT`.
    pub serial: bool,
    /// `true` only for `GENERATED ALWAYS AS IDENTITY` (a stricter [`serial`](Self::serial)): an
    /// explicit value is rejected at `INSERT` (#9a). `SERIAL` and `GENERATED BY DEFAULT AS IDENTITY`
    /// leave this `false` (they accept an explicit value).
    pub identity_always: bool,
    /// `true` only for `GENERATED BY DEFAULT AS IDENTITY`. A draw for an identity column needs no
    /// privilege on its sequence, unlike a `SERIAL` column's.
    pub identity_by_default: bool,
}

/// A `GENERATED ALWAYS AS (<expr>) [STORED|VIRTUAL]` computed column.
#[derive(Debug, Clone, PartialEq)]
pub struct GeneratedColumn {
    /// The generation expression (boxed to keep `ColumnDef` small).
    pub expr: Box<Expr>,
    /// The generation expression's canonical SQL text, captured at parse time so it can be persisted
    /// in the column catalog and re-analyzed against the table per write, as `DEFAULT` does.
    pub sql: String,
    /// `true` for `STORED`, `false` for `VIRTUAL` (or unspecified — virtual is the default).
    pub stored: bool,
}

/// `DROP TABLE name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTable {
    /// Explicit schema qualifier: `Some(schema)` for `DROP TABLE schema.t`, `None` when
    /// unqualified (resolved through the search path).
    pub schema: Option<String>,
    /// Table name.
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// Whether `CASCADE` was specified: FOREIGN KEYs on other tables that reference this one
    /// are dropped instead of blocking. Dependent plain views are not
    /// tracked — their reads fail loudly after the drop.
    pub cascade: bool,
}

/// `DROP INDEX [IF EXISTS] name`.
///
/// Only the bare single-index form is modelled. The
/// `DROP INDEX name ON table` form, `CASCADE`/`RESTRICT`, and dropping several
/// indexes in one statement are out of scope for the v1 parser surface; the
/// parser rejects multi-index drops with
/// [`Error::Unsupported`](crate::error::Error::Unsupported).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropIndex {
    /// The schema written before the name, or `None` for a bare name (resolved through the
    /// session's `search_path`).
    pub schema: Option<String>,
    /// Index name.
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
}

/// `CREATE [OR REPLACE] [MATERIALIZED] VIEW name [(columns)] [WITH (incremental = …)] AS <select>`.
///
/// `TEMPORARY` and the dialect-specific clauses (`CLUSTER BY`, `COMMENT`, `TO`,
/// `WITH NO SCHEMA BINDING`) are out of scope for the v1 parser surface and rejected with
/// [`Error::Unsupported`](crate::error::Error::Unsupported). The view body is any supported
/// `SELECT`; re-evaluation semantics belong to the analyzer.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one field per independent CREATE VIEW modifier; folding them into flags would only \
              hide which modifier a rejection refers to"
)]
pub struct CreateView {
    /// Explicit schema qualifier: `Some(schema)` for `CREATE VIEW schema.v`, `None` when unqualified
    /// (created in the session's current schema). Only plain (non-materialized) views may be
    /// schema-qualified today.
    pub schema: Option<String>,
    /// View name.
    pub name: String,
    /// Whether `OR REPLACE` was specified.
    pub or_replace: bool,
    /// Whether `IF NOT EXISTS` was specified (an existing view or table of the same name makes
    /// the statement a no-op). Mutually exclusive with `OR REPLACE`.
    pub if_not_exists: bool,
    /// `MATERIALIZED` — the view body is computed and stored at creation time. A plain
    /// (non-materialized) view re-evaluates on read and is not yet implemented.
    pub materialized: bool,
    /// `WITH (incremental = true)` — keep this materialized view up to date as its base table
    /// changes, instead of freezing its rows until `REFRESH`. Opt-in: a materialized view's whole
    /// point is to hold an expensive result still, so the default (`false`) is the frozen snapshot.
    /// Only an IVM-eligible body can carry it; anything else is rejected rather than silently
    /// downgraded. Meaningless — and refused — on a plain view.
    pub incremental: bool,
    /// Explicit output column names; empty means "infer from the query".
    pub columns: Vec<String>,
    /// The view body — a supported `SELECT`.
    pub query: Box<Select>,
    /// The view body rendered back to canonical SQL, persisted so `REFRESH MATERIALIZED VIEW` can
    /// re-execute the definition. Captured from the original `SELECT` at parse time.
    pub definition_sql: String,
    /// `WITH [LOCAL | CASCADED] CHECK OPTION` — a row written through this (auto-updatable) view must
    /// remain visible through it (satisfy its `WHERE`), else the write is rejected. Since NusaDB's
    /// updatable views are single-table with a real base, `LOCAL` and `CASCADED` coincide, so only the
    /// presence of the option is tracked. Only meaningful on a plain, auto-updatable view.
    pub check_option: bool,
    /// `WITH (security_invoker = true)`: the view reads its relations with the privileges and
    /// row-level security of whoever reads it, not its owner's. Only meaningful on a plain view.
    pub security_invoker: bool,
}

/// `DROP VIEW [IF EXISTS] name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropView {
    /// Explicit schema qualifier: `Some(schema)` for `DROP VIEW schema.v`, `None` when unqualified
    /// (resolved in the session's current schema).
    pub schema: Option<String>,
    /// View name.
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// `DROP MATERIALIZED VIEW` rather than `DROP VIEW`.
    pub materialized: bool,
    /// `CASCADE`: the materialized views that read the view are dropped with it. Without it
    /// (`RESTRICT`) such a view refuses the drop.
    pub cascade: bool,
}

/// `CREATE TYPE name AS ENUM ('a', 'b', ...)`: a user-defined enumerated type. Stored as a
/// catalog object; a column of this type is stored as `TEXT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateEnum {
    /// Type name (unique within the catalog).
    pub name: String,
    /// The ordered, distinct label set.
    pub labels: Vec<String>,
}

/// `CREATE TYPE name AS (field type, ...)` — a user-defined composite (row) type.
///
/// Stored as a catalog object; a column of this type is stored as `TEXT` holding the canonical
/// `(f1,f2,…)` text form, with the field types remembered in the type registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateComposite {
    /// Type name (unique within the catalog).
    pub name: String,
    /// The ordered fields, each a `(field_name, field_type_sql)` pair. The type is kept as canonical
    /// SQL text and re-parsed (via [`crate::parser::parse_column_type`]) when the type is resolved.
    pub fields: Vec<(String, String)>,
}

/// `DROP TYPE [IF EXISTS] name`: drop a user-defined type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropType {
    /// Type name.
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// Set by the analyzer when the name resolves to no type: the drop finds nothing, whatever
    /// a type filed under the same text in another schema holds.
    pub missing: bool,
}

/// `CREATE DOMAIN name AS base_type [NOT NULL] [CHECK (VALUE …)]` — a constrained base type.
///
/// Stored as a catalog object; a column of this type stores as the base type, and the executor
/// injects the `NOT NULL` and `CHECK`s when such a column is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDomain {
    /// Domain name (unique within the catalog).
    pub name: String,
    /// The underlying base type, as canonical SQL text (re-parsed when a column resolves against it).
    pub base_type_sql: String,
    /// Whether the domain forbids `NULL`.
    pub not_null: bool,
    /// Zero or more `CHECK` predicates, each as SQL text over the `VALUE` placeholder.
    pub checks: Vec<String>,
}

/// `DROP DOMAIN [IF EXISTS] name` — drop a user-defined domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropDomain {
    /// Domain name.
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// Set by the analyzer when the name resolves to no domain: the drop finds nothing, whatever
    /// a type filed under the same text in another schema holds.
    pub missing: bool,
}

/// When a trigger fires relative to the triggering write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    /// `BEFORE` — fire before the row is written (and before constraint checks).
    Before,
    /// `AFTER` — fire after the row has been written.
    After,
    /// `INSTEAD OF` — on a VIEW only: the trigger REPLACES the write (nothing else runs).
    /// Row-level only, no `WHEN` guard — the reference engine's rules.
    InsteadOf,
}

impl TriggerTiming {
    /// The canonical keyword, used for catalog persistence and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
            Self::InsteadOf => "instead of",
        }
    }
}

/// The DML event a trigger fires on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
}

impl TriggerEvent {
    /// The canonical keyword, used for catalog persistence and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }

    /// Parse a canonical keyword back into an event (catalog read). Unknown text → `None`.
    #[must_use]
    pub fn parse_keyword(text: &str) -> Option<Self> {
        match text {
            "insert" => Some(Self::Insert),
            "update" => Some(Self::Update),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

/// Granularity of a trigger: per affected row, or once per statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TriggerForEach {
    /// `FOR EACH ROW` — the action fires once per affected row, with `NEW`/`OLD` bound (the default
    /// when the clause is omitted, since that is the form that can reference the affected row).
    #[default]
    Row,
    /// `FOR EACH STATEMENT` — the action fires once per statement, with no `NEW`/`OLD` binding.
    Statement,
}

impl TriggerForEach {
    /// The canonical keyword, used for catalog persistence and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Row => "row",
            Self::Statement => "statement",
        }
    }
}

/// `CREATE [OR REPLACE] TRIGGER name {BEFORE|AFTER} {INSERT|UPDATE|DELETE}[ OR ...] ON
/// [schema.]table [FOR EACH {ROW|STATEMENT}] [WHEN (cond)] <triggered-statement>`.
///
/// The triggered action is stored verbatim as text and may reference the affected row through the
/// `NEW.col` / `OLD.col` pseudo-columns, substituted with the row's values when the trigger fires.
/// It is either a single SQL data statement (INSERT/UPDATE/DELETE/SELECT) or
/// `EXECUTE FUNCTION name()`, which runs a NusaScript function's body (side-effect semantics: the
/// function's `RETURN` value is ignored, so a `BEFORE` trigger cannot modify or skip the row).
/// `INSTEAD OF` triggers attach to a VIEW and replace the write entirely (row-level only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTrigger {
    /// Trigger name (unique per table).
    pub name: String,
    /// Whether `OR REPLACE` was specified — replace a same-named trigger on the table.
    pub or_replace: bool,
    /// When the trigger fires relative to the write.
    pub timing: TriggerTiming,
    /// The events it fires on (one or more, joined by `OR`); never empty.
    pub events: Vec<TriggerEvent>,
    /// The schema the statement names the table in, or `None` for an unqualified name, which
    /// resolves through the session's temporary schema and then the `search_path`.
    pub schema: Option<String>,
    /// The table the trigger is attached to.
    pub table: String,
    /// Per-row or per-statement granularity.
    pub for_each: TriggerForEach,
    /// The `WHEN (cond)` guard as raw SQL (may reference `NEW`/`OLD`), or `None` if omitted.
    pub when: Option<String>,
    /// The triggered action as raw SQL — a single data statement (may reference `NEW`/`OLD`).
    pub action: String,
}

/// `DROP TRIGGER [IF EXISTS] name ON [schema.]table`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTrigger {
    /// Trigger name.
    pub name: String,
    /// The schema the statement names the table in, or `None` for an unqualified name, which
    /// resolves through the session's temporary schema and then the `search_path`.
    pub schema: Option<String>,
    /// The table the trigger is attached to.
    pub table: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
}

/// `ALTER TRIGGER name ON [schema.]table RENAME TO new_name`: rename a trigger in place.
///
/// Renaming is the only `ALTER TRIGGER` form (matching the reference surface); enabling and
/// disabling ride `ALTER TABLE ... {ENABLE|DISABLE} TRIGGER` instead
/// ([`AlterTableAction::EnableTrigger`]/[`AlterTableAction::DisableTrigger`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterTrigger {
    /// Current trigger name.
    pub name: String,
    /// The schema the statement names the table in, or `None` for an unqualified name, which
    /// resolves through the session's temporary schema and then the `search_path`.
    pub schema: Option<String>,
    /// The table the trigger is attached to.
    pub table: String,
    /// The new trigger name.
    pub new_name: String,
}

/// One declared parameter of a routine.
///
/// An input parameter (`IN`, the default, or `INOUT`) is referenced in the body by its name or
/// positionally as `$1`..`$n`, counting input parameters only. An output parameter (`OUT`,
/// `INOUT`) is passed back: `CALL` returns the final values of all of them as one row named after
/// them. A `CALL` passes an argument for every parameter, `NULL` for an `OUT` one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcedureParam {
    /// Parameter name (an `OUT` / `INOUT` parameter is read back by this name).
    pub name: String,
    /// Declared parameter type.
    pub ty: ColumnType,
    /// Whether the parameter passes a value in, out, or both.
    pub mode: ParamMode,
}

/// The direction of a routine parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamMode {
    /// `IN` (the default): the caller passes a value in.
    In,
    /// `OUT`: the routine passes a value back; a `CALL` passes `NULL` (or any value) for it.
    Out,
    /// `INOUT`: the caller passes a value in and the routine passes one back.
    InOut,
}

impl ParamMode {
    /// Whether the routine reads a value for the parameter (`IN`, `INOUT`).
    #[must_use]
    pub const fn is_input(self) -> bool {
        matches!(self, Self::In | Self::InOut)
    }

    /// Whether the routine passes a value back through the parameter (`OUT`, `INOUT`).
    #[must_use]
    pub const fn is_output(self) -> bool {
        matches!(self, Self::Out | Self::InOut)
    }
}

/// A routine as a statement names it, with its argument list when one is written.
///
/// `DROP FUNCTION` / `DROP PROCEDURE`, `GRANT ... ON FUNCTION`, `ALTER FUNCTION` and `COMMENT ON
/// FUNCTION` name a routine this way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineRef {
    /// Explicit schema qualifier; `None` resolves through the `search_path`.
    pub schema: Option<String>,
    /// Routine name.
    pub name: String,
    /// The input parameter types in parentheses (every entry not written `OUT`), or `None` when
    /// the statement lists none. A `VARCHAR` or `CHAR` written without a length is
    /// `VARCHAR(0)` / `CHAR(0)` here, which no declared parameter type is.
    pub arg_types: Option<Vec<ColumnType>>,
    /// Every entry of the list, `OUT` ones too, in order; `None` when no list is written.
    pub all_types: Option<Vec<ColumnType>>,
    /// Whether an entry of the list is written `OUT`.
    pub out_written: bool,
}

/// `CREATE [OR REPLACE] PROCEDURE name([p type, ...]) [LANGUAGE SQL] AS <body>`.
///
/// The body is one or more `;`-separated SQL data statements, stored verbatim as text. Statements
/// reference the call arguments positionally as `$1`..`$n` (reusing the prepared-statement parameter
/// machinery); `CALL` binds the arguments before each statement runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateProcedure {
    /// Explicit schema qualifier; `None` creates it in the current schema.
    pub schema: Option<String>,
    /// Procedure name (unique within its schema).
    pub name: String,
    /// Whether `OR REPLACE` was specified.
    pub or_replace: bool,
    /// Declared parameters, in order.
    pub params: Vec<ProcedureParam>,
    /// The procedure body as raw SQL (one or more `;`-separated statements).
    pub body: String,
}

/// `DROP PROCEDURE [IF EXISTS] name [(types)] [, ...] [CASCADE | RESTRICT]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropProcedure {
    /// The procedures to drop, in order.
    pub routines: Vec<RoutineRef>,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// Whether `CASCADE` was specified.
    pub cascade: bool,
}

/// `CALL name(arg, ...)` — invoke a stored procedure with constant arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// Explicit schema qualifier; `None` resolves through the `search_path`.
    pub schema: Option<String>,
    /// The procedure name.
    pub name: String,
    /// Constant argument expressions, one per declared parameter, in order.
    pub args: Vec<Expr>,
}

/// The implementation language of a [`CreateFunction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionLanguage {
    /// `LANGUAGE SQL`: the body is a `SELECT` of one expression, inlined at the call site when it
    /// is that expression alone and run for each call otherwise.
    Sql,
    /// A NusaScript procedural body (`BEGIN … RETURN expr … END`), run by the interpreter. The
    /// `plpgsql` spelling is accepted as a surface alias for compatibility and maps here.
    NusaScript,
}

/// How far a function's result may change for the same arguments, as declared by `IMMUTABLE`,
/// `STABLE` or `VOLATILE` (the default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FunctionVolatility {
    /// The same arguments always give the same result.
    Immutable,
    /// The result is fixed within a statement but may change between statements.
    Stable,
    /// The result may change on every call (the default).
    #[default]
    Volatile,
}

impl FunctionVolatility {
    /// The keyword, in lowercase: `immutable`, `stable` or `volatile`.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Immutable => "immutable",
            Self::Stable => "stable",
            Self::Volatile => "volatile",
        }
    }
}

/// The attributes a `CREATE FUNCTION` declares besides its signature, language and body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FunctionAttributes {
    /// `IMMUTABLE`, `STABLE` or `VOLATILE`.
    pub volatility: FunctionVolatility,
    /// `STRICT` (or `RETURNS NULL ON NULL INPUT`): a call with a `NULL` argument returns `NULL`
    /// without running the body.
    pub strict: bool,
}

/// `CREATE [OR REPLACE] FUNCTION name(p type, ...) RETURNS type [LANGUAGE lang] AS <body>`.
///
/// A `LANGUAGE SQL` body is a `SELECT` whose single scalar projection references the parameters as
/// `$1`..`$n` (or by name), inlined at the call site when the body has no other clause. A
/// NusaScript body is a `BEGIN … END` block executed by the interpreter, which yields the value of
/// its `RETURN expr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateFunction {
    /// Explicit schema qualifier; `None` creates it in the current schema.
    pub schema: Option<String>,
    /// Function name (unique within its schema).
    pub name: String,
    /// Whether `OR REPLACE` was specified.
    pub or_replace: bool,
    /// Declared parameters, in order (all input; referenced as `$1`..`$n`).
    pub params: Vec<ProcedureParam>,
    /// The declared return type.
    pub return_type: ColumnType,
    /// Whether the return type was written `trigger`: the function is meant to be run by a
    /// trigger, and `return_type` holds an inert `TEXT`.
    pub returns_trigger: bool,
    /// The implementation language (`SQL` or NusaScript).
    pub language: FunctionLanguage,
    /// The function body as raw text — a `SELECT <expr>` for `SQL`, or a `BEGIN … END` block for
    /// NusaScript.
    pub body: String,
    /// The declared volatility and null handling.
    pub attributes: FunctionAttributes,
}

/// `DROP FUNCTION [IF EXISTS] name [(types)] [, ...] [CASCADE | RESTRICT]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropFunction {
    /// The functions to drop, in order.
    pub routines: Vec<RoutineRef>,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// Whether `CASCADE` was specified.
    pub cascade: bool,
}

/// The command a row-level-security policy applies to. `ALL` covers every command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyCommand {
    /// `FOR ALL` — the policy applies to every command (the default when `FOR` is omitted).
    All,
    /// `FOR SELECT`.
    Select,
    /// `FOR INSERT`.
    Insert,
    /// `FOR UPDATE`.
    Update,
    /// `FOR DELETE`.
    Delete,
}

impl PolicyCommand {
    /// The canonical keyword, used for catalog persistence and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }
}

/// `CREATE POLICY name ON [schema.]table [AS { PERMISSIVE | RESTRICTIVE }] [FOR command]
/// [TO role[, ...]] [USING (expr)] [WITH CHECK (expr)]`, a row-level-security policy.
///
/// `USING`/`WITH CHECK` expressions are captured as canonical SQL text and re-analyzed against the
/// target table. A permissive policy *grants* access (the applicable permissive policies are
/// `OR`-combined); a restrictive policy *narrows* it (the applicable restrictive policies are
/// `AND`-combined on top), following the SQL-standard row-level-security model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatePolicy {
    /// Policy name (unique per table).
    pub name: String,
    /// The schema the statement names the table in, or `None` for an unqualified name, which
    /// resolves through the session's temporary schema and then the `search_path`.
    pub schema: Option<String>,
    /// The table the policy governs.
    pub table: String,
    /// `true` for `AS PERMISSIVE` (the default when `AS` is omitted); `false` for `AS RESTRICTIVE`.
    pub permissive: bool,
    /// The command the policy applies to.
    pub command: PolicyCommand,
    /// Roles the policy applies to; empty means `PUBLIC` (every role).
    pub roles: Vec<String>,
    /// The `USING (expr)` row-visibility predicate as canonical SQL, or `None` if omitted.
    pub using: Option<String>,
    /// The `WITH CHECK (expr)` write predicate as canonical SQL, or `None` if omitted.
    pub check: Option<String>,
}

/// `DROP POLICY [IF EXISTS] name ON [schema.]table`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropPolicy {
    /// Policy name.
    pub name: String,
    /// The schema the statement names the table in, or `None` for an unqualified name, which
    /// resolves through the session's temporary schema and then the `search_path`.
    pub schema: Option<String>,
    /// The table the policy is attached to.
    pub table: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
}

/// `ALTER POLICY name ON [schema.]table [TO role[, ...]] [USING (expr)] [WITH CHECK (expr)]`.
///
/// Each optional clause is `None` when omitted, meaning the existing policy keeps that part; a
/// `Some` replaces it. The policy's kind (permissive/restrictive) and command cannot be changed by
/// `ALTER POLICY` (matching the SQL-standard model), so they are not modelled here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterPolicy {
    /// Policy name (must already exist on `table`).
    pub name: String,
    /// The schema the statement names the table in, or `None` for an unqualified name, which
    /// resolves through the session's temporary schema and then the `search_path`.
    pub schema: Option<String>,
    /// The table the policy is attached to.
    pub table: String,
    /// New `TO role[, ...]` list, or `None` to keep the existing roles. An empty list is `PUBLIC`.
    pub roles: Option<Vec<String>>,
    /// New `USING (expr)` predicate as canonical SQL, or `None` to keep the existing one.
    pub using: Option<String>,
    /// New `WITH CHECK (expr)` predicate as canonical SQL, or `None` to keep the existing one.
    pub check: Option<String>,
}

/// `ALTER POLICY name ON [schema.]table RENAME TO new_name`: the policy keeps everything but its
/// name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePolicy {
    /// Current policy name.
    pub name: String,
    /// The schema the statement names the table in, or `None` for an unqualified name, which
    /// resolves through the session's temporary schema and then the `search_path`.
    pub schema: Option<String>,
    /// The table the policy is attached to.
    pub table: String,
    /// The new policy name.
    pub new_name: String,
}

/// `CREATE SCHEMA [IF NOT EXISTS] name`.
///
/// Only the plain named form is modelled; the `AUTHORIZATION <role>` variants
/// are out of scope for the v1 parser surface and rejected with
/// [`Error::Unsupported`](crate::error::Error::Unsupported).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSchema {
    /// Schema name.
    pub name: String,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
}

/// `DROP SCHEMA [IF EXISTS] name [CASCADE | RESTRICT]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropSchema {
    /// Schema name.
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// `CASCADE` drops the schema's tables with it; the default (`RESTRICT`) refuses a non-empty
    /// schema.
    pub cascade: bool,
}

/// `CREATE DATABASE [IF NOT EXISTS] name` — a single-database compatibility no-op.
///
/// NusaDB is one database per data directory, so this does not isolate a new database; accepting it
/// lets portable scripts and tooling that open with `CREATE DATABASE` run unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDatabase {
    /// Database name (recorded for the command tag / EXPLAIN; otherwise unused).
    pub name: String,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
}

/// `DROP DATABASE [IF EXISTS] name` — drop every table in the current single database.
///
/// NusaDB is one database per data directory, so this empties the data directory's tables rather
/// than isolating a separate database — but **only when `name` matches the current database**;
/// dropping any other name is a no-op (a non-matching database is left untouched). As a data-loss safety net (NusaDB
/// extension), the plain form first **backs up** every table — its columns *and* rows — to
/// `{name}_{datetime}_{table}` before dropping the originals. The canonical `DROP DATABASE name FORCE`
/// form (or the `FIX DROP DATABASE name` alias) sets [`force`](Self::force) to drop permanently
/// **without** a backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropDatabase {
    /// Database name.
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// `true` for `DROP DATABASE name FORCE` (or the `FIX DROP DATABASE name` alias) — drop
    /// permanently, skipping the safety backup.
    pub force: bool,
}

/// `ALTER DATABASE name ...`.
///
/// `OWNER TO` records the database's new owner. Every other form is accepted and changes nothing
/// (there are no database-level options to apply), letting ecosystem scripts run unchanged; each is
/// still allowed only to whom the statement would be allowed to change the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterDatabase {
    /// Database name.
    pub name: String,
    /// What the statement asks for.
    pub action: AlterDatabaseAction,
}

/// What an [`AlterDatabase`] asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlterDatabaseAction {
    /// `RENAME TO new_name`.
    Rename(String),
    /// `OWNER TO role`.
    Owner(crate::ast::RoleSpec),
    /// Anything else (`SET`, `RESET`, `WITH ...`): accepted and ignored.
    Other,
}

/// `CREATE SEQUENCE [IF NOT EXISTS] name [options...]`.
///
/// `TEMPORARY`, `AS <type>`, and `OWNED BY` are out of scope for the v1 parser
/// surface and rejected with
/// [`Error::Unsupported`](crate::error::Error::Unsupported). The recognised
/// options are kept in declaration order.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateSequence {
    /// Explicit schema qualifier: `Some(schema)` for `CREATE SEQUENCE schema.s`, `None` when
    /// unqualified (created in the session's current schema).
    pub schema: Option<String>,
    /// Sequence name.
    pub name: String,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// Options in declaration order; may be empty.
    pub options: Vec<SequenceOption>,
}

/// One option of a `CREATE SEQUENCE` statement.
#[derive(Debug, Clone, PartialEq)]
pub enum SequenceOption {
    /// `INCREMENT [BY] <n>`.
    Increment(Expr),
    /// `MINVALUE <n>` (`Some`) or `NO MINVALUE` (`None`).
    MinValue(Option<Expr>),
    /// `MAXVALUE <n>` (`Some`) or `NO MAXVALUE` (`None`).
    MaxValue(Option<Expr>),
    /// `START [WITH] <n>`.
    Start(Expr),
    /// `CACHE <n>`.
    Cache(Expr),
    /// `CYCLE` (`true`) or `NO CYCLE` (`false`).
    Cycle(bool),
    /// `RESTART [WITH <n>]` — reposition the counter (`ALTER SEQUENCE` only). `Some` restarts so
    /// the next value is `<n>`; `None` restarts to the sequence's start.
    Restart(Option<Expr>),
}

/// `ALTER SEQUENCE [IF EXISTS] name <options...>` — change a sequence's properties and/or
/// reposition its counter. Reuses [`SequenceOption`] (the `Restart` variant is valid only here).
#[derive(Debug, Clone, PartialEq)]
pub struct AlterSequence {
    /// Explicit schema qualifier (`Some` for `schema.s`), or `None` to resolve through the
    /// session search path.
    pub schema: Option<String>,
    /// Sequence name.
    pub name: String,
    /// Whether `IF EXISTS` was specified (a missing sequence is then a no-op).
    pub if_exists: bool,
    /// Changes in declaration order; at least one.
    pub options: Vec<SequenceOption>,
}

/// `DROP SEQUENCE [IF EXISTS] name [CASCADE | RESTRICT]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropSequence {
    /// Explicit schema qualifier: `Some(schema)` for `DROP SEQUENCE schema.s`, `None` when
    /// unqualified (resolved in the session's current schema).
    pub schema: Option<String>,
    /// Sequence name.
    pub name: String,
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// Whether `CASCADE` was specified: the column defaults that use the sequence are dropped
    /// with it instead of refusing the drop.
    pub cascade: bool,
}

/// `TRUNCATE [TABLE] [ONLY] name [RESTART IDENTITY | CONTINUE IDENTITY] [CASCADE | RESTRICT]`.
///
/// Only a single-table form is modelled. Multi-table truncation and partition lists are out of
/// scope for the v1 parser surface and rejected with
/// [`Error::Unsupported`](crate::error::Error::Unsupported).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncateTable {
    /// Explicit schema qualifier (`Some` for `schema.name`), or `None` for a bare name resolved
    /// through the session search path.
    pub schema: Option<String>,
    /// Target table name (the last, unqualified component).
    pub name: String,
    /// `ONLY`: empty the named table alone, not the tables that inherit from it.
    pub only: bool,
    /// `true` = `RESTART IDENTITY`, `false` = `CONTINUE IDENTITY` or unspecified.
    pub restart_identity: bool,
    /// `true` = `CASCADE`: also empty every table that references this one through a FOREIGN
    /// KEY (directly or transitively), regardless of that key's own `ON DELETE` action. `false`
    /// = `RESTRICT` (the default): refuse when a FOREIGN KEY on another table still depends on
    /// this one.
    pub cascade: bool,
}

/// `ALTER TABLE [IF EXISTS] name <action>`.
///
/// Exactly one action per statement is modelled. Comma-separated multi-action
/// `ALTER TABLE`, `ONLY`, Hive `SET LOCATION`, and `ON CLUSTER` are out of
/// scope for the v1 parser surface and rejected with
/// [`Error::Unsupported`](crate::error::Error::Unsupported).
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTable {
    /// Explicit schema qualifier (`Some` for `schema.name`), or `None` for a bare name resolved
    /// through the session search path.
    pub schema: Option<String>,
    /// Target table name (the last, unqualified component).
    pub name: String,
    /// Whether `IF EXISTS` was specified on the table.
    pub if_exists: bool,
    /// The single action to apply.
    pub action: AlterTableAction,
}

/// A single `ALTER TABLE` action.
///
/// Column actions (`ADD [COLUMN]`, `DROP [COLUMN]`, `RENAME COLUMN`,
/// `ALTER COLUMN`) and constraint actions (`ADD [CONSTRAINT]
/// <table_constraint>`, `DROP CONSTRAINT`) are modelled. Column positioning
/// (`FIRST`/`AFTER`) and `... CASCADE` are rejected by the parser.
#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableAction {
    /// `ADD [COLUMN] [IF NOT EXISTS] <column_def>`.
    AddColumn {
        /// The column being added.
        column: ColumnDef,
        /// Whether `IF NOT EXISTS` was specified.
        if_not_exists: bool,
        /// The column's own constraints that are table constraints underneath: an inline `CHECK`
        /// or `REFERENCES`, and the type-range check of a narrow integer or `VARCHAR(n)` column.
        /// They are added with the column, in the same statement.
        constraints: Vec<TableConstraint>,
    },
    /// `DROP [COLUMN] [IF EXISTS] name [RESTRICT | CASCADE]`.
    DropColumn {
        /// Name of the column to drop.
        name: String,
        /// Whether `IF EXISTS` was specified.
        if_exists: bool,
        /// `CASCADE`: also drop the objects outside the table that depend on the column (another
        /// table's foreign key, a view). `false` is the default `RESTRICT`, which refuses instead.
        cascade: bool,
    },
    /// `RENAME COLUMN from TO to`.
    RenameColumn {
        /// Current column name.
        from: String,
        /// New column name.
        to: String,
    },
    /// `RENAME TO name` — rename the table itself.
    RenameTable {
        /// The new table name.
        name: String,
        /// The statement it was written as: `ALTER TABLE` renames a relation of any kind, as
        /// `ALTER INDEX` does; `ALTER VIEW`, `ALTER MATERIALIZED VIEW` and `ALTER SEQUENCE` rename
        /// only a relation of their own kind.
        written: RenamedAs,
    },
    /// `ADD [CONSTRAINT name] <table_constraint>`.
    AddConstraint(TableConstraint),
    /// `DROP CONSTRAINT [IF EXISTS] name` (implicit `RESTRICT`).
    DropConstraint {
        /// Name of the constraint to drop.
        name: String,
        /// Whether `IF EXISTS` was specified.
        if_exists: bool,
    },
    /// `ALTER [COLUMN] name <change>`.
    AlterColumn {
        /// Name of the column being altered.
        column: String,
        /// The modification to apply.
        change: ColumnChange,
    },
    /// `ENABLE ROW LEVEL SECURITY` — turn on row-level security for the table.
    EnableRowLevelSecurity,
    /// `DISABLE ROW LEVEL SECURITY` — turn off row-level security for the table.
    DisableRowLevelSecurity,
    /// `FORCE ROW LEVEL SECURITY`: the table's owner is subject to its policies too.
    ForceRowLevelSecurity,
    /// `NO FORCE ROW LEVEL SECURITY`: the table's owner reads and writes past its policies again.
    NoForceRowLevelSecurity,
    /// `ENABLE TRIGGER {name | ALL}` — re-enable a disabled trigger (`None` = every trigger on
    /// the table).
    EnableTrigger {
        /// The trigger to enable, or `None` for `ALL`.
        name: Option<String>,
    },
    /// `DISABLE TRIGGER {name | ALL}` — stop a trigger from firing without dropping it (`None` =
    /// every trigger on the table).
    DisableTrigger {
        /// The trigger to disable, or `None` for `ALL`.
        name: Option<String>,
    },
    /// `ATTACH PARTITION child FOR VALUES <bound>` — make an existing standalone table a partition of
    /// this (partitioned) parent, under `bound`. The child's columns must match the parent's.
    AttachPartition {
        /// The child's explicit schema qualifier, or `None` for a search-path-resolved bare name.
        partition_schema: Option<String>,
        /// The table to attach as a partition.
        partition: String,
        /// The partition bound (its kind must match the parent's strategy).
        bound: PartitionBound,
    },
    /// `DETACH PARTITION child` — detach a partition, making it an independent standalone table
    /// (it keeps its rows).
    DetachPartition {
        /// The child's explicit schema qualifier, or `None` for a search-path-resolved bare name.
        partition_schema: Option<String>,
        /// The partition to detach.
        partition: String,
    },
    /// `ALTER CONSTRAINT name [NOT] DEFERRABLE [INITIALLY DEFERRED | INITIALLY IMMEDIATE]`: change
    /// when a `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY` or `EXCLUDE` constraint is checked.
    AlterConstraint {
        /// The constraint to change.
        name: String,
        /// Its new timing.
        deferral: Deferral,
    },
}

/// The statement an `ALTER ... RENAME TO` of a relation was written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenamedAs {
    /// `ALTER TABLE`.
    Table,
    /// `ALTER VIEW`.
    View,
    /// `ALTER MATERIALIZED VIEW`.
    MaterializedView,
    /// `ALTER SEQUENCE`.
    Sequence,
    /// `ALTER INDEX`.
    Index,
}

impl RenamedAs {
    /// The statement's keywords after `ALTER`, which are also its command tag after `ALTER`.
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Table => "TABLE",
            Self::View => "VIEW",
            Self::MaterializedView => "MATERIALIZED VIEW",
            Self::Sequence => "SEQUENCE",
            Self::Index => "INDEX",
        }
    }
}

/// A modification applied to an existing column by `ALTER [COLUMN]`.
///
/// `SET DATA TYPE ... USING <expr>` (a conversion expression) and
/// `ADD GENERATED ... AS IDENTITY` are out of scope for the v1 parser surface
/// and rejected with [`Error::Unsupported`](crate::error::Error::Unsupported).
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnChange {
    /// `[SET DATA] TYPE <type>`.
    SetType {
        /// The new physical type.
        ty: ColumnType,
        /// The width or length check the new type implies (a narrow integer's range, a
        /// `VARCHAR(n)` length), named and written as for a column declared with that type, each
        /// with the SQLSTATE a value outside it is reported with (`22003` for a range, `22001`
        /// for a length).
        checks: Vec<(TableConstraint, &'static str)>,
    },
    /// `SET DEFAULT <expr>` — carries the default expression and its canonical SQL text,
    /// like a column's `default_sql`, so the executor can persist + re-parse it.
    SetDefault {
        /// The default value expression (type-checked at analysis time).
        expr: Expr,
        /// The default's canonical SQL text, persisted in the column-default catalog.
        sql: String,
    },
    /// `DROP DEFAULT`.
    DropDefault,
    /// `SET NOT NULL`.
    SetNotNull,
    /// `DROP NOT NULL`.
    DropNotNull,
}

/// When a constraint is checked: `[NOT] DEFERRABLE [INITIALLY DEFERRED | INITIALLY IMMEDIATE]`.
///
/// The default is `NOT DEFERRABLE`: the constraint is checked by each statement that writes. A
/// `DEFERRABLE` constraint may have its check moved to the end of the transaction, either from the
/// start (`INITIALLY DEFERRED`) or by `SET CONSTRAINTS ... DEFERRED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Deferral {
    /// `DEFERRABLE`: the check may be deferred to the end of the transaction.
    pub deferrable: bool,
    /// `INITIALLY DEFERRED`: a transaction starts with the check deferred. Implies `deferrable`.
    pub initially_deferred: bool,
}

impl Deferral {
    /// `NOT DEFERRABLE`, the default.
    pub const IMMEDIATE: Self = Self {
        deferrable: false,
        initially_deferred: false,
    };
}

/// A table-level constraint, as carried by `ADD CONSTRAINT` (and, in future,
/// the table-constraint clause of `CREATE TABLE`).
///
/// Only the four standard constraint kinds and `EXCLUDE` are modelled. Index hints
/// (`USING <method>`, `KEY`/`INDEX` display, index options) are out of scope and rejected by the
/// parser with [`Error::Unsupported`](crate::error::Error::Unsupported). `PRIMARY KEY`, `UNIQUE`,
/// `FOREIGN KEY` and `EXCLUDE` carry their [`Deferral`]; a `CHECK` is never deferrable.
#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    /// `[CONSTRAINT name] PRIMARY KEY (columns)`.
    PrimaryKey {
        /// Optional constraint name.
        name: Option<String>,
        /// Key columns in declaration order; always non-empty.
        columns: Vec<String>,
        /// `[NOT] DEFERRABLE [INITIALLY ...]`.
        deferral: Deferral,
    },
    /// `[CONSTRAINT name] UNIQUE [NULLS [NOT] DISTINCT] (columns)`.
    Unique {
        /// Optional constraint name.
        name: Option<String>,
        /// Unique columns in declaration order; always non-empty.
        columns: Vec<String>,
        /// `UNIQUE ... NULLS NOT DISTINCT` — `NULL` key values are treated as equal (at most one
        /// NULL row). `false` is the standard `NULLS DISTINCT`.
        nulls_not_distinct: bool,
        /// `[NOT] DEFERRABLE [INITIALLY ...]`.
        deferral: Deferral,
    },
    /// `[CONSTRAINT name] FOREIGN KEY (columns) REFERENCES table (referred)
    /// [ON DELETE action [(set columns)]] [ON UPDATE action]`.
    ForeignKey {
        /// Optional constraint name.
        name: Option<String>,
        /// Referencing columns in this table.
        columns: Vec<String>,
        /// Referenced (parent) table.
        foreign_table: String,
        /// Referenced columns in the parent table; empty means the parent's
        /// primary key.
        referred_columns: Vec<String>,
        /// `ON DELETE` action, if specified.
        on_delete: Option<ReferentialAction>,
        /// The column list of `ON DELETE SET NULL (cols)` / `ON DELETE SET DEFAULT (cols)`: the
        /// referencing columns the action sets. Empty means every referencing column (the plain
        /// form, and every other action).
        on_delete_set_columns: Vec<String>,
        /// `ON UPDATE` action, if specified.
        on_update: Option<ReferentialAction>,
        /// `[NOT] DEFERRABLE [INITIALLY ...]`.
        deferral: Deferral,
    },
    /// `[CONSTRAINT name] CHECK (expr)`.
    Check {
        /// Optional constraint name.
        name: Option<String>,
        /// The boolean predicate.
        expr: Expr,
        /// The predicate's canonical SQL text — persisted in the constraint catalog so
        /// the executor can re-parse and enforce it per row on later `INSERT`/`UPDATE`.
        predicate_sql: String,
    },
    /// `[CONSTRAINT name] EXCLUDE [USING method] (element WITH op, ...) [WHERE (predicate)]` with
    /// at least one `&&` element, expression element or `WHERE` clause. (The all-plain-column `=`
    /// form without `WHERE` is exactly a `UNIQUE` constraint and parses as [`Self::Unique`].)
    Exclusion {
        /// Optional constraint name.
        name: Option<String>,
        /// The elements, operators and optional predicate.
        decl: ExclusionDecl,
        /// `[NOT] DEFERRABLE [INITIALLY ...]`.
        deferral: Deferral,
    },
}

/// The operator of one exclusion-constraint element: two rows conflict when every element's
/// operator holds between their values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusionOp {
    /// `WITH =`: the values are equal.
    Equal,
    /// `WITH &&`: the range values overlap.
    Overlap,
}

impl ExclusionOp {
    /// The operator as written in SQL.
    #[must_use]
    pub const fn as_sql(self) -> &'static str {
        match self {
            Self::Equal => "=",
            Self::Overlap => "&&",
        }
    }
}

/// One element of an exclusion constraint: an expression over the row and its operator.
#[derive(Debug, Clone, PartialEq)]
pub struct ExclusionElement {
    /// The column or expression.
    pub expr: Expr,
    /// The expression's SQL text, for messages and the constraint's definition.
    pub sql: String,
    /// The operator compared with.
    pub op: ExclusionOp,
}

/// A parsed exclusion constraint (`EXCLUDE ... (element WITH op, ...) [WHERE (predicate)]`).
#[derive(Debug, Clone, PartialEq)]
pub struct ExclusionDecl {
    /// The access-method name as written (`gist` or `btree`; `gist` when omitted). Informational:
    /// the constraint is enforced the same way whatever the name.
    pub method: String,
    /// The index the constraint created for itself over its `=` columns, if any. Only this index
    /// is ever dropped or skipped on the constraint's behalf.
    pub index: Option<String>,
    /// The elements, in declaration order; never empty.
    pub elements: Vec<ExclusionElement>,
    /// The partial-constraint predicate: only rows for which it is true take part.
    pub predicate: Option<Expr>,
    /// The predicate's SQL text.
    pub predicate_sql: Option<String>,
    /// The canonical stored form persisted in the constraint catalog (see
    /// `parser::exclusion`), re-parsed by the executor to enforce the constraint.
    pub spec_sql: String,
}

impl ExclusionDecl {
    /// The stored form of this declaration (see `parser::exclusion`), recording `index` as the
    /// index the constraint owns.
    #[must_use]
    pub fn stored_form(&self, index: Option<&str>) -> String {
        let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
        let mut args = vec![quote(&self.method), quote(index.unwrap_or_default())];
        for element in &self.elements {
            args.push(element.sql.clone());
            args.push(quote(element.op.as_sql()));
        }
        if let Some(predicate) = &self.predicate_sql {
            args.push(format!("({predicate})"));
        }
        format!("__nusadb_exclude({})", args.join(", "))
    }

    /// The constraint's definition as SQL: `EXCLUDE USING gist (a WITH =, r WITH &&) WHERE (p)`.
    #[must_use]
    pub fn definition(&self) -> String {
        let elements: Vec<String> = self
            .elements
            .iter()
            .map(|e| format!("{} WITH {}", e.sql, e.op.as_sql()))
            .collect();
        let mut out = format!("EXCLUDE USING {} ({})", self.method, elements.join(", "));
        if let Some(predicate) = &self.predicate_sql {
            out.push_str(" WHERE (");
            out.push_str(predicate);
            out.push(')');
        }
        out
    }
}

/// A referential action for a foreign key's `ON DELETE` / `ON UPDATE` clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferentialAction {
    /// `NO ACTION` — reject if dependent rows remain (default).
    NoAction,
    /// `RESTRICT` — reject immediately.
    Restrict,
    /// `CASCADE` — propagate the delete/update to dependent rows.
    Cascade,
    /// `SET NULL` — null out the referencing columns.
    SetNull,
    /// `SET DEFAULT` — reset the referencing columns to their default.
    SetDefault,
}

/// `CREATE [UNIQUE] INDEX [IF NOT EXISTS] name ON table (keys) [INCLUDE (cols)] [WHERE pred]`.
///
/// Supports plain-column keys, **functional/expression** keys (`(lower(s))`, `((a + b))`, in
/// `key_exprs`), and a **partial-index** `WHERE` predicate. Per-column `ASC`/`DESC` are accepted as
/// no-ops: the B-tree is built ascending and the planner serves a descending `ORDER BY` by scanning
/// it backward, so the direction changes no result. A `UNIQUE` index may say `NULLS [NOT] DISTINCT`.
/// Per-column `NULLS FIRST`/`NULLS LAST`, `WITH (...)`, `CONCURRENTLY`, and operator classes are
/// rejected. `USING <method>` is
/// accepted only for the `hnsw` vector access method. An anonymous index (no name) is rejected —
/// names are required so the downstream catalog has a stable handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateIndex {
    /// Index name; empty when the statement names none ([`name_parts`](Self::name_parts) is then
    /// set).
    pub name: String,
    /// The parts of the name the index is given when the statement names none: one per key and
    /// `INCLUDE` column, numbered where they repeat. `None` when a name was given.
    pub name_parts: Option<Vec<String>>,
    /// Each key's declared order, as an index definition writes it (`DESC`, `NULLS FIRST`,
    /// `DESC NULLS LAST`, ...), empty for a plain ascending key. The index is built ascending
    /// either way; the order is recorded so the index's definition shows it.
    pub key_orders: Vec<String>,
    /// Explicit schema qualifier of the target table: `Some(schema)` for `CREATE INDEX … ON
    /// schema.t`, `None` when unqualified (resolved through the search path).
    pub table_schema: Option<String>,
    /// Target table the index covers.
    pub table: String,
    /// Plain key column names in declaration order — for a plain-column index. Empty when the
    /// index keys on expressions (`key_exprs` is then non-empty). Exactly one of `columns` /
    /// `key_exprs` is non-empty.
    pub columns: Vec<String>,
    /// Key expressions in declaration order, as SQL text — for a functional/expression index.
    /// Empty for a plain-column index. Each is re-parsed and evaluated per row to build the key.
    pub key_exprs: Vec<String>,
    /// Partial-index `WHERE` predicate as SQL text; `None` for a full index. Only rows for which it
    /// is true are indexed.
    pub predicate: Option<String>,
    /// Optional non-key columns stored alongside the key (`INCLUDE (...)`),
    /// preserving declaration order. Empty when no `INCLUDE` clause was given.
    pub include: Vec<String>,
    /// `USING <method>` access method, folded to lowercase; `None` for the default
    /// (B-tree). Only `Some("hnsw")` is otherwise accepted — a vector index.
    pub using: Option<String>,
    /// The key column's operator class, as written — for a vector index this selects the distance
    /// metric (`vector_l2_ops`, `vector_cosine_ops`, `vector_ip_ops`, `vector_l1_ops`). `None` when
    /// none was given, which defaults to cosine. Carried as raw text so the analyzer, not the
    /// parser, decides which names are meaningful for the chosen access method.
    pub operator_class: Option<String>,
    /// Whether `UNIQUE` was specified.
    pub unique: bool,
    /// `UNIQUE ... NULLS NOT DISTINCT`: NULL key values count as equal, so at most one row may hold
    /// a NULL key. `false` is the default `NULLS DISTINCT`, under which NULL keys never conflict.
    pub nulls_not_distinct: bool,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
}
