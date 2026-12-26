//! The **treaty**: the contract between NusaDB's storage/transaction *spine* and its
//! SQL *surface*.
//!
//! This module exists so the two halves of the engine can be built in parallel against
//! one agreed seam:
//!
//! - The **spine** (`nusadb-storage` + `nusadb-wal` + `nusadb-btree`)
//!   *implements* [`StorageEngine`] and [`TupleScan`].
//! - The **surface** (`nusadb-sql` and above) *consumes* `&dyn StorageEngine`, and uses
//!   an in-memory implementation as a test double until the spine is ready.
//!
//! # Design choices that make parallel work possible
//!
//! - **Opaque tuple bytes.** The contract speaks in [`Tuple`] blobs, not typed SQL
//!   values. Storage stores and returns bytes; the SQL layer owns all value
//!   encoding/decoding. This keeps the rich type system (`TypeTag`, `Value`, vectorized
//!   batches) entirely inside `nusadb-sql`. The only shared vocabulary is the minimal
//!   [`ColumnType`] the catalog needs to persist a schema.
//! - **Id-based transactions.** Every method takes a [`TxnId`] rather than borrowing a
//!   transaction handle. The engine owns the transaction table internally (keyed by
//!   `TxnId`), which matches how MVCC engines actually work and avoids borrow-checker
//!   conflicts when a statement must scan and write the same transaction (e.g.
//!   `INSERT ... SELECT`). The SQL layer can wrap a `TxnId` in its own RAII guard for
//!   auto-rollback ergonomics.
//!
//! # Stability
//!
//! This is a **negotiated contract**. Changing a signature here affects both teams —
//! treat any edit as an API change and coordinate before merging.

use std::ops::Bound;

use crate::{Error, IndexId, PageId, Result, SchemaId, SequenceId, SlotIdx, TableId, TxnId};

/// Stable physical address of a stored tuple: `(page, slot)`.
///
/// A `Tid` stays valid across page reorganization, so the SQL layer can hold one to
/// `UPDATE`/`DELETE` a specific row it previously read from a
/// [`scan`](StorageEngine::scan).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tid {
    /// Page holding the tuple.
    pub page: PageId,
    /// Slot within the page.
    pub slot: SlotIdx,
}

/// A stored tuple as opaque bytes.
///
/// The storage spine never interprets these bytes; the SQL surface owns the row
/// encoding. Keeping the contract byte-oriented is what lets the type system live
/// entirely in `nusadb-sql`.
pub type Tuple = Vec<u8>;

/// A shared, read-only tuple handed out by a [`TupleScan`].
///
/// `Arc<[u8]>` so a scan yields a row's bytes with a refcount bump instead of copying them on every
/// read (§1.5): the version store owns each tuple once, and a scan shares it. Callers
/// decode from `&[u8]` (an `Arc<[u8]>` derefs), so the SQL layer still never owns or mutates the
/// bytes. The owned [`Tuple`] is still the *input* type (`insert`/`update` take `&[u8]`).
pub type SharedTuple = std::sync::Arc<[u8]>;

/// SQL transaction isolation level.
///
/// Defined in core because both the txn engine that *enforces* a level and the SQL
/// layer that *requests* one need to name it. Default is [`IsolationLevel::ReadCommitted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationLevel {
    /// `READ UNCOMMITTED`. Accepted for SQL compatibility but **promoted to
    /// [`ReadCommitted`](Self::ReadCommitted)** — a standard choice for an MVCC engine whose reads
    /// always exclude the active (uncommitted) set, so a `READ UNCOMMITTED` transaction observes
    /// only committed data, exactly like `READ COMMITTED`. No dirty reads occur at any level.
    ReadUncommitted,
    /// Reads observe only committed data, re-evaluated per statement.
    #[default]
    ReadCommitted,
    /// All reads in the transaction observe the snapshot taken at its start.
    RepeatableRead,
    /// Fully serializable execution; conflicting transactions are aborted.
    Serializable,
}

/// Strength of an explicit row lock requested via `SELECT ... FOR SHARE | FOR UPDATE`.
///
/// Named in core because the SQL layer *requests* a row lock and the txn engine *enforces* it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLockMode {
    /// `FOR SHARE`: a shared read lock — compatible with other shared lockers, but blocks any
    /// writer (or `FOR UPDATE`) of the row.
    Shared,
    /// `FOR UPDATE`: an exclusive lock — incompatible with any other locker or writer of the row.
    Exclusive,
}

/// What [`StorageEngine::lock_row_current`] found once the row lock was held: whether the version the
/// caller's snapshot read is still the row's newest committed state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockedRow {
    /// No transaction the snapshot cannot see has written the row: the version the caller read is
    /// the newest.
    Unchanged,
    /// A transaction the snapshot cannot see (one that committed after it) updated the row. This is
    /// the newest version's tuple, which the lock now covers.
    Updated(Vec<u8>),
    /// A transaction the snapshot cannot see deleted the row.
    Deleted,
}

/// Strength of an explicit table lock requested via `LOCK TABLE`.
///
/// The two extremes of the SQL table-lock hierarchy. `AccessExclusive` (taken by `DROP`/`ALTER`/
/// `TRUNCATE`) conflicts with every other table lock **and** with concurrent row activity on the
/// table; `AccessShare` (taken by a plain `SELECT`) conflicts only with `AccessExclusive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableLockMode {
    /// `ACCESS SHARE`: compatible with everything except `AccessExclusive`.
    AccessShare,
    /// `ACCESS EXCLUSIVE`: incompatible with any other table lock or row write/lock on the table.
    AccessExclusive,
}

/// The minimal column-type vocabulary needed to persist a schema in the catalog.
///
/// This is intentionally *not* the SQL layer's full type system: `nusadb-sql` defines
/// the rich `TypeTag`/`Value` types and maps them onto these for storage. Extend only
/// when the catalog must physically distinguish a new type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    /// Boolean.
    Bool,
    /// 64-bit signed integer (`INTEGER` / `INT` / `INT4`).
    Int,
    /// `SMALLINT` / `INT2` — a 16-bit-range integer. Stored identically to [`ColumnType::Int`] (the
    /// range is enforced separately by a synthetic check); the declared type is kept so it round-trips
    /// in DDL (`SHOW COLUMNS` / `information_schema`), mirroring [`ColumnType::VarChar`].
    SmallInt,
    /// `BIGINT` / `INT8` — a 64-bit integer. Stored identically to [`ColumnType::Int`]; the declared
    /// type is kept only for DDL round-tripping (the physical storage is the same 64-bit integer).
    BigInt,
    /// 64-bit IEEE-754 floating point (`DOUBLE PRECISION` / `FLOAT8`).
    Float,
    /// `REAL` / `FLOAT4` — single-precision float. Stored identically to [`ColumnType::Float`] (a 64-bit
    /// double); the declared type is kept only so it round-trips in DDL / `information_schema`,
    /// mirroring [`ColumnType::VarChar`].
    Real,
    /// UTF-8 text, variable length.
    Text,
    /// `VARCHAR(n)` / `CHARACTER VARYING(n)` — UTF-8 text with a declared maximum length `n`. Stored
    /// identically to [`ColumnType::Text`] (the length is enforced separately); the length is kept so
    /// the declared type round-trips in DDL (`SHOW COLUMNS` / `information_schema`).
    VarChar(u32),
    /// `CHAR(n)` / `CHARACTER(n)` — UTF-8 text with a declared length `n`. Like [`ColumnType::VarChar`]
    /// it is stored as text (NusaDB does not blank-pad); the length is kept for DDL round-tripping.
    Char(u32),
    /// Raw bytes, variable length.
    Bytes,
    /// Microseconds since the Unix epoch (local / no time zone).
    Timestamp,
    /// Calendar date — days since the Unix epoch (1970-01-01), proleptic Gregorian.
    Date,
    /// Time of day — microseconds since midnight, in `[0, 86_400_000_000)`.
    Time,
    /// Timestamp with time zone — microseconds since the Unix epoch, normalized to UTC.
    TimestampTz,
    /// Time of day with time zone — one packed `i64` carrying both the as-entered local time
    /// and its zone offset: `utc_equivalent_micros * 2^18 + (zone_west_secs + 2^17)`, chosen so
    /// plain `i64` ordering compares by the UTC-equivalent instant with the zone as tie-break
    /// (see `nusadb-sql`'s `temporal` module for the pack/unpack helpers).
    TimeTz,
    /// 128-bit UUID, stored as 16 bytes.
    Uuid,
    /// MAC address (`MACADDR`) — six bytes in transmission order, stored as those 6 bytes. Compared
    /// and ordered by the six bytes as an unsigned big-endian integer.
    Macaddr,
    /// 8-byte MAC / EUI-64 (`MACADDR8`), stored as 8 bytes. Compared and ordered by the eight bytes
    /// as an unsigned big-endian integer, like [`Macaddr`](Self::Macaddr).
    Macaddr8,
    /// IPv4/IPv6 host address with an optional network (`INET`). Host bits may be set.
    Inet,
    /// IPv4/IPv6 network specification (`CIDR`) — like `INET` but host bits below the mask must be
    /// zero. Shares the runtime value representation with `INET` (distinguished by a flag).
    Cidr,
    /// Fixed-length bit string `BIT(n)` — every value has exactly `n` bits.
    Bit(u32),
    /// Variable-length bit string `BIT VARYING(n)` — at most `n` bits, or unbounded when `None`.
    VarBit(Option<u32>),
    /// A range over an ordered element type (`int4range`, `numrange`, `daterange`, …). The
    /// [`RangeKind`] fixes the element type.
    Range(RangeKind),
    /// Exact decimal (`NUMERIC` / `DECIMAL`) with a declared precision + scale. A
    /// `precision` of `0` means unconstrained (`NUMERIC` with no arguments); `scale` is the number
    /// of fractional digits.
    Numeric {
        /// Total significant digits allowed (`0` = unconstrained).
        precision: u8,
        /// Fractional digits.
        scale: u8,
    },
    /// `JSON` document, stored as the text it was given (key order, white space, number spelling
    /// and duplicate keys kept); it compares by its value, as [`ColumnType::Jsonb`] does.
    Json,
    /// `JSONB` document, stored as canonical (sorted-key) text. It shares the expression type of
    /// [`ColumnType::Json`] ([`ColumnType::physical`]); the declared type decides what is stored.
    Jsonb,
    /// Calendar duration `INTERVAL` — months + days + microseconds.
    Interval,
    /// One-dimensional array of a scalar element type, e.g. `INT[]` / `TEXT[]`. The element
    /// type is a [`ArrayElem`] (a `Copy` scalar) so `ColumnType` stays `Copy`; nested arrays are
    /// not represented.
    Array(ArrayElem),
    /// Fixed-dimension `f32` vector `VECTOR(n)` for similarity search. The `u32` is the
    /// declared dimension `n`; every value of the column carries exactly `n` components. The element
    /// count keeps `ColumnType` `Copy`.
    Vector(u32),
    /// A geometric type (`point`, `box`, …). The [`GeomKind`] fixes which shape. Values are stored
    /// as their canonical text form; the kind tells the reader how to parse them back.
    Geometry(GeomKind),
    /// Full-text search document (`tsvector`) — a sorted set of lexemes with positions, stored as
    /// its canonical text form.
    Tsvector,
    /// Full-text search query (`tsquery`) — a boolean expression over lexemes, stored as its
    /// canonical text form.
    Tsquery,
    /// XML document or content (`xml`). Stored as its original text verbatim (not canonicalized);
    /// validated as well-formed on input.
    Xml,
    /// A user-defined enumerated type (`CREATE TYPE ... AS ENUM (...)`). The variant carries no
    /// payload so `ColumnType` stays `Copy`; each value records its own declaration-order ordinal and
    /// label, so comparison follows declaration order — not the label's byte order — without any
    /// catalog lookup at compare time. The column's enum *type name* (for DDL rendering and
    /// write-time label resolution) is tracked by the SQL layer alongside the schema.
    Enum,
}

impl ColumnType {
    /// The *physical* storage type — how values of this column are actually encoded. The declared
    /// character types `VARCHAR(n)`/`CHAR(n)` are stored identically to [`ColumnType::Text`], so they
    /// normalize to it here; every other type maps to itself.
    ///
    /// Use this anywhere the answer depends on storage/runtime behaviour (value encoding, coercion,
    /// type equality), so the declared length affects only DDL rendering — never semantics. The raw
    /// (un-normalized) type is what the catalog persists and what `SHOW COLUMNS` renders.
    #[must_use]
    pub const fn physical(self) -> Self {
        match self {
            Self::VarChar(_) | Self::Char(_) => Self::Text,
            // SMALLINT / BIGINT are stored as the same 64-bit integer as INT; the declared width is
            // metadata only (enforced by a synthetic range check, rendered in DDL).
            Self::SmallInt | Self::BigInt => Self::Int,
            // REAL is stored as the same 64-bit double as FLOAT; JSONB as the same canonical text as
            // JSON. Declared type is metadata only (rendered in DDL).
            Self::Real => Self::Float,
            Self::Jsonb => Self::Json,
            other => other,
        }
    }
}

/// The scalar element type of an [`ColumnType::Array`].
///
/// A dedicated `Copy` enum (rather than `Box<ColumnType>`) so [`ColumnType`] stays `Copy`. It
/// mirrors the scalar column types that may appear as array elements; map it to the corresponding
/// [`ColumnType`] with [`ArrayElem::column_type`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayElem {
    /// `BOOL[]`.
    Bool,
    /// `INT[]`.
    Int,
    /// `FLOAT[]`.
    Float,
    /// `NUMERIC[]` — exact-decimal elements (unconstrained precision/scale; an array element does not
    /// carry its own precision/scale).
    Numeric,
    /// `TEXT[]`.
    Text,
    /// `DATE[]`.
    Date,
    /// `TIME[]`.
    Time,
    /// `TIMESTAMP[]`.
    Timestamp,
    /// `TIMESTAMPTZ[]`.
    TimestampTz,
    /// `UUID[]`.
    Uuid,
}

/// The element type of a range (`int4range`, `int8range`, `numrange`, `tsrange`, `tstzrange`,
/// `daterange`). A `Copy` enum so [`ColumnType`] stays `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RangeKind {
    /// `int4range` / `int8range` — integer bounds (both stored as `INT`; discrete).
    Int,
    /// `numrange` — exact-decimal bounds (continuous).
    Num,
    /// `daterange` — date bounds (discrete).
    Date,
    /// `tsrange` — timestamp bounds (continuous).
    Ts,
    /// `tstzrange` — timestamp-with-time-zone bounds (continuous).
    TsTz,
}

impl RangeKind {
    /// The bound (element) column type.
    #[must_use]
    pub const fn element_type(self) -> ColumnType {
        match self {
            Self::Int => ColumnType::Int,
            Self::Num => ColumnType::Numeric {
                precision: 0,
                scale: 0,
            },
            Self::Date => ColumnType::Date,
            Self::Ts => ColumnType::Timestamp,
            Self::TsTz => ColumnType::TimestampTz,
        }
    }

    /// Whether the element type is discrete (integer / date) — its ranges are canonicalized to the
    /// half-open `[)` form; continuous kinds (numeric / timestamp) keep their bounds as given.
    #[must_use]
    pub const fn is_discrete(self) -> bool {
        matches!(self, Self::Int | Self::Date)
    }

    /// The SQL type name (`int4range`, `numrange`, `daterange`, `tsrange`, `tstzrange`). The `Int`
    /// kind reports `int4range` (it also backs `int8range`, whose distinct spelling is not retained).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Int => "int4range",
            Self::Num => "numrange",
            Self::Date => "daterange",
            Self::Ts => "tsrange",
            Self::TsTz => "tstzrange",
        }
    }

    /// A stable one-byte tag for on-disk / on-wire serialization. Never renumber an existing value.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::Int => 0,
            Self::Num => 1,
            Self::Date => 2,
            Self::Ts => 3,
            Self::TsTz => 4,
        }
    }

    /// Inverse of [`RangeKind::tag`]; `None` for an unknown tag.
    #[must_use]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Int),
            1 => Some(Self::Num),
            2 => Some(Self::Date),
            3 => Some(Self::Ts),
            4 => Some(Self::TsTz),
            _ => None,
        }
    }
}

/// The kind of a geometric value (`point`, `box`, …) carried by [`ColumnType::Geometry`]. A `Copy`
/// enum so [`ColumnType`] stays `Copy`.
///
/// Extensible: further kinds append new variants and new
/// [`GeomKind::tag`] values without renumbering the existing ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeomKind {
    /// `point` — a single `(x, y)` coordinate pair.
    Point,
    /// `box` — an axis-aligned rectangle given by two opposite corner points.
    Box,
    /// `circle` — a center `(x, y)` and a non-negative radius `r`.
    Circle,
    /// `lseg` — a line segment given by its two endpoints `(x1, y1)` and `(x2, y2)`.
    Lseg,
    /// `line` — an infinite line `A·x + B·y + C = 0`, carried as its three coefficients.
    Line,
    /// `path` — an ordered list of vertices, either an open polyline or a closed loop.
    Path,
    /// `polygon` — an ordered vertex list forming a closed loop (no open/closed flag).
    Polygon,
}

impl GeomKind {
    /// The SQL type name (`point`, `box`, `circle`, `lseg`, `line`, `path`, `polygon`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Point => "point",
            Self::Box => "box",
            Self::Circle => "circle",
            Self::Lseg => "lseg",
            Self::Line => "line",
            Self::Path => "path",
            Self::Polygon => "polygon",
        }
    }

    /// A stable one-byte tag for on-disk / on-wire serialization. Never renumber an existing value.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::Point => 0,
            Self::Box => 1,
            Self::Circle => 2,
            Self::Lseg => 3,
            Self::Line => 4,
            Self::Path => 5,
            Self::Polygon => 6,
        }
    }

    /// Inverse of [`GeomKind::tag`]; `None` for an unknown tag.
    #[must_use]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Point),
            1 => Some(Self::Box),
            2 => Some(Self::Circle),
            3 => Some(Self::Lseg),
            4 => Some(Self::Line),
            5 => Some(Self::Path),
            6 => Some(Self::Polygon),
            _ => None,
        }
    }
}

impl ArrayElem {
    /// The scalar [`ColumnType`] of this element.
    #[must_use]
    pub const fn column_type(self) -> ColumnType {
        match self {
            Self::Bool => ColumnType::Bool,
            Self::Int => ColumnType::Int,
            Self::Float => ColumnType::Float,
            Self::Numeric => ColumnType::Numeric {
                precision: 0,
                scale: 0,
            },
            Self::Text => ColumnType::Text,
            Self::Date => ColumnType::Date,
            Self::Time => ColumnType::Time,
            Self::Timestamp => ColumnType::Timestamp,
            Self::TimestampTz => ColumnType::TimestampTz,
            Self::Uuid => ColumnType::Uuid,
        }
    }

    /// The element type for a scalar `ColumnType`, or `None` for types that cannot be array
    /// elements (nested arrays, `JSON`, `BYTES`, `INTERVAL`, `VECTOR`).
    ///
    /// `VARCHAR(n)`/`CHAR(n)` collapse to a `TEXT` element (the declared length is not tracked
    /// per array element), via [`ColumnType::physical`].
    #[must_use]
    pub const fn from_column_type(ty: ColumnType) -> Option<Self> {
        match ty.physical() {
            ColumnType::Bool => Some(Self::Bool),
            ColumnType::Int => Some(Self::Int),
            ColumnType::Float => Some(Self::Float),
            ColumnType::Numeric { .. } => Some(Self::Numeric),
            ColumnType::Text => Some(Self::Text),
            ColumnType::Date => Some(Self::Date),
            ColumnType::Time => Some(Self::Time),
            ColumnType::Timestamp => Some(Self::Timestamp),
            ColumnType::TimestampTz => Some(Self::TimestampTz),
            ColumnType::Uuid => Some(Self::Uuid),
            // `physical()` already mapped VarChar/Char → Text and SmallInt/BigInt → Int; these never
            // reach here.
            ColumnType::VarChar(_)
            | ColumnType::Char(_)
            | ColumnType::SmallInt
            | ColumnType::BigInt
            | ColumnType::Real
            | ColumnType::TimeTz
            | ColumnType::Bytes
            | ColumnType::Json
            | ColumnType::Jsonb
            | ColumnType::Interval
            | ColumnType::Macaddr
            | ColumnType::Macaddr8
            | ColumnType::Inet
            | ColumnType::Cidr
            | ColumnType::Bit(_)
            | ColumnType::VarBit(_)
            | ColumnType::Range(_)
            | ColumnType::Array(_)
            | ColumnType::Vector(_)
            | ColumnType::Geometry(_)
            | ColumnType::Tsvector
            | ColumnType::Tsquery
            | ColumnType::Xml
            | ColumnType::Enum => None,
        }
    }
}

/// One column in a [`TableSchema`] or [`TableDef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    /// Column name (unique within its table).
    pub name: String,
    /// Physical column type.
    pub ty: ColumnType,
    /// Whether the column accepts `NULL`.
    pub nullable: bool,
}

/// The default schema (namespace) a table lives in when none is given — the single namespace that
/// existed before multi-schema support. `public.t` and a bare `t` denote the same table.
pub const PUBLIC_SCHEMA: &str = "public";

/// The marker table of SQL catalogs that file types by schema, in [`PUBLIC_SCHEMA`].
///
/// The SQL layer creates it before its catalogs first file a type, a domain or a materialized view
/// in another schema, or record the schema a type name of a view or policy was bound to. A release
/// that predates these catalogs would misread them, so an engine that keeps a data format version
/// raises it before such a table is created and keeps it raised while the table exists. The table
/// holds no rows; only its presence counts.
pub const SCHEMA_TYPE_NAMES_CATALOG: &str = "nusadb_schema_type_names";

/// A table's persisted schema, as returned by the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSchema {
    /// Catalog id.
    pub id: TableId,
    /// Schema (namespace) the table lives in. [`PUBLIC_SCHEMA`] for the default namespace.
    pub schema: String,
    /// Table name.
    pub name: String,
    /// Columns in declaration order.
    pub columns: Vec<ColumnDef>,
}

/// The definition supplied to [`StorageEngine::create_table`] — a schema that does not
/// yet have a [`TableId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDef {
    /// Schema (namespace) to create the table in. [`PUBLIC_SCHEMA`] for the default namespace.
    pub schema: String,
    /// Table name.
    pub name: String,
    /// Columns in declaration order.
    pub columns: Vec<ColumnDef>,
}

/// The definition supplied to [`StorageEngine::create_sequence`].
///
/// `SERIAL`/`BIGSERIAL`/`IDENTITY` desugar onto a sequence with `start = 1`, `increment = 1`. A
/// sequence's value advances **non-transactionally** — a rolled-back transaction does not give the
/// value back (gap semantics), so two callers never receive the same number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceDef {
    /// Sequence name (unique within the catalog).
    pub name: String,
    /// First value handed out by [`sequence_next`](StorageEngine::sequence_next).
    pub start: i64,
    /// Amount added on each [`sequence_next`](StorageEngine::sequence_next); may be negative.
    pub increment: i64,
    /// Inclusive lower bound.
    pub min_value: i64,
    /// Inclusive upper bound.
    pub max_value: i64,
    /// Whether to wrap to the opposite bound on overflow instead of erroring.
    pub cycle: bool,
}

/// How an `ALTER SEQUENCE ... RESTART` repositions the counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceRestart {
    /// `RESTART WITH n` — the next [`sequence_next`](StorageEngine::sequence_next) returns `n`.
    To(i64),
    /// `RESTART` with no argument — reposition to the sequence's (possibly newly set) start.
    ToStart,
}

/// A partial change to a sequence's definition, supplied to [`StorageEngine::alter_sequence`].
///
/// Every field is optional; `None` leaves that property of the [`SequenceDef`] unchanged. `restart`
/// repositions the counter (see [`SequenceRestart`]); `None` there leaves the current value untouched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SequenceChange {
    /// New `INCREMENT [BY]` (must be non-zero).
    pub increment: Option<i64>,
    /// New inclusive lower bound (`MINVALUE`).
    pub min_value: Option<i64>,
    /// New inclusive upper bound (`MAXVALUE`).
    pub max_value: Option<i64>,
    /// New `START [WITH]` — the value a `RESTART` with no argument returns to.
    pub start: Option<i64>,
    /// New `CYCLE` / `NO CYCLE`.
    pub cycle: Option<bool>,
    /// A `RESTART`, or `None` to leave the counter where it is.
    pub restart: Option<SequenceRestart>,
}

/// The access method of a secondary index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    /// Ordered tree — supports equality and range scans (the default).
    BTree,
    /// Hash — equality only.
    Hash,
    /// Block range index — coarse min/max summaries for large, naturally-ordered tables.
    Brin,
}

/// The order a scan yields rows in.
///
/// A backward scan produces exactly the rows a forward scan would, in reverse **key** order — so
/// an `ORDER BY … DESC LIMIT n` can read the index in descending order without a separate sort.
/// Rows that share an index key (ties) keep their relative order in both directions, which is fine
/// because SQL leaves equal-key order unspecified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScanDirection {
    /// Ascending key order (the default).
    #[default]
    Forward,
    /// Descending key order.
    Backward,
}

/// A secondary index's catalog definition.
///
/// The engine treats indexes as opaque: the SQL layer encodes the indexed key into the bytes it
/// passes to [`index_insert`](StorageEngine::index_insert) / scans, so every field here is catalog
/// metadata for the SQL layer, not something the engine interprets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDef {
    /// Index name, unique among the indexes of its table's schema.
    pub name: String,
    /// The table this index covers.
    pub table: TableId,
    /// Key column names, in order — for a **plain-column** index. Informational for the planner
    /// (which can offer it as an equality/range access path); the engine indexes opaque bytes.
    /// Empty when the index keys on expressions instead (`key_exprs` is then set).
    pub columns: Vec<String>,
    /// Key **expressions**, in order, as SQL text — for a functional/expression index
    /// (`CREATE INDEX … (lower(s))`, `((a + b))`). The SQL layer re-parses and evaluates each
    /// against the row to build the key. Empty for a plain-column index (`columns` is then set).
    /// Exactly one of `columns` / `key_exprs` is non-empty.
    pub key_exprs: Vec<String>,
    /// Partial-index predicate as SQL text (`CREATE INDEX … WHERE <pred>`): only rows for which it
    /// is true are indexed. `None` for a full index. The SQL layer re-parses and evaluates it per
    /// row on the write path.
    pub predicate: Option<String>,
    /// Non-key columns stored alongside the key for index-only scans (`INCLUDE (...)`).
    pub include: Vec<String>,
    /// Access method.
    pub kind: IndexKind,
    /// Whether the index enforces uniqueness of its key.
    pub unique: bool,
}

/// The kind of a table constraint (the set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintKind {
    /// `PRIMARY KEY` — a unique key, at most one per table.
    PrimaryKey,
    /// `UNIQUE` — a unique key.
    Unique,
    /// `FOREIGN KEY` — references a parent table's key.
    ForeignKey,
    /// `CHECK` — a per-row boolean predicate.
    Check,
}

/// Referential action for a `FOREIGN KEY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FkAction {
    /// `NO ACTION` — reject if dependent rows remain (the default).
    NoAction,
    /// `RESTRICT` — reject if dependent rows remain.
    Restrict,
    /// `CASCADE` — delete/update the dependent rows too.
    Cascade,
    /// `SET NULL` — null the referencing columns (row rewrite → SQL-layer side).
    SetNull,
    /// `SET DEFAULT` — set the referencing columns to their default (row rewrite → SQL-layer side).
    SetDefault,
}

/// A `FOREIGN KEY` constraint definition.
///
/// The child's `child_columns` reference the parent table's `parent_columns`, which must be a
/// `PRIMARY KEY` or `UNIQUE` constraint. The SQL layer encodes the key bytes (for both the parent
/// lookup and the child-side index the engine maintains) consistently with the parent key's encoding
/// — the engine compares opaque bytes, never decodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyDef {
    /// Constraint name (unique within the catalog; names the backing child-side index).
    pub name: String,
    /// The referencing (child) table.
    pub child_table: TableId,
    /// The referencing columns, in order.
    pub child_columns: Vec<String>,
    /// The referenced (parent) table — must have a `PRIMARY KEY` / `UNIQUE` constraint.
    pub parent_table: TableId,
    /// The referenced parent columns, in the order they pair with `child_columns`. They must form a
    /// `PRIMARY KEY` or `UNIQUE` constraint on the parent. Empty on input to
    /// [`add_foreign_key`](StorageEngine::add_foreign_key) means "the parent's `PRIMARY KEY`"; the
    /// engine always reports the resolved columns from [`list_foreign_keys`](StorageEngine::list_foreign_keys).
    pub parent_columns: Vec<String>,
    /// Action when a referenced parent row is deleted.
    pub on_delete: FkAction,
    /// Action when a referenced parent key is updated.
    pub on_update: FkAction,
}

/// A declared table constraint, as returned by [`StorageEngine::list_constraints`].
///
/// `PRIMARY KEY`/`UNIQUE`/`FOREIGN KEY` carry a backing [`index`](Constraint::index); `CHECK`
/// carries its predicate [`expr`](Constraint::expr) instead (opaque bytes the SQL layer encodes and
/// evaluates per row). A backed constraint surfaces a violation as [`Error::ConstraintViolation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Constraint {
    /// Constraint name (unique within the catalog; also names the backing index, if any).
    pub name: String,
    /// The table the constraint is declared on.
    pub table: TableId,
    /// The constrained columns, in order (empty for `CHECK`).
    pub columns: Vec<String>,
    /// `PrimaryKey`, `Unique`, `ForeignKey`, or `Check`.
    pub kind: ConstraintKind,
    /// The backing index (PK/UNIQUE/FK), or `None` for `CHECK`.
    pub index: Option<IndexId>,
    /// The `CHECK` predicate as opaque bytes (the SQL layer's encoding), or `None` otherwise.
    pub expr: Option<Vec<u8>>,
    /// `UNIQUE ... NULLS NOT DISTINCT`: `NULL` key values are treated as equal to each other, so at
    /// most one row may have `NULL` in the constrained columns. `false` (the default) is the standard
    /// `NULLS DISTINCT` — every `NULL` is distinct, so `NULL` rows never conflict. Meaningful only for
    /// `Unique` (a `PrimaryKey`'s columns are `NOT NULL`; `ForeignKey`/`Check` ignore it).
    pub nulls_not_distinct: bool,
}

/// Per-column statistics for the cost-based optimizer.
///
/// Values (`min`/`max`/`most_common`/`histogram`) are **opaque bytes** the SQL layer encoded from
/// the column's values — the engine stores and serves them without decoding (it cannot interpret a
/// tuple). The SQL layer computes these by scanning the table; the engine contributes the
/// authoritative [`row_count`](StorageEngine::row_count).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnStats {
    /// Column name.
    pub column: String,
    /// Number of `NULL` values observed.
    pub null_count: u64,
    /// Number of distinct values (NDV).
    pub distinct_count: u64,
    /// Smallest value (encoded), or `None` if no non-null value.
    pub min: Option<Vec<u8>>,
    /// Largest value (encoded), or `None` if no non-null value.
    pub max: Option<Vec<u8>>,
    /// Most-common values as `(value, frequency)` (MCV list).
    pub most_common: Vec<(Vec<u8>, u64)>,
    /// Equi-width histogram bucket boundaries (encoded values), ascending.
    pub histogram: Vec<Vec<u8>>,
}

/// Table-level statistics for the planner, produced by
/// [`analyze_table`](StorageEngine::analyze_table).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableStats {
    /// Live (committed, undeleted) row count at analyze time.
    pub row_count: u64,
    /// Approximate storage pages occupied (best-effort; `0` if unknown for the backend).
    pub page_count: u64,
    /// Per-column statistics.
    pub columns: Vec<ColumnStats>,
}

/// One `ALTER TABLE` schema mutation the engine applies to a table's catalog entry.
///
/// These mutate the *schema* the catalog stores. Row bytes are opaque to the engine, so the SQL
/// layer owns any row-format migration (e.g. defaulting a new column on read). Column **defaults**
/// are not represented here — the core schema ([`ColumnDef`]) has no default field, so they stay in
/// the SQL layer's catalog; **constraints** are altered via
/// [`add_unique_constraint`](StorageEngine::add_unique_constraint) / `drop_constraint`, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlterOp {
    /// `ADD COLUMN` — append `column` to the schema (rejected if the name already exists).
    AddColumn(ColumnDef),
    /// `DROP COLUMN` — remove the named column.
    DropColumn {
        /// Column to remove.
        name: String,
    },
    /// `RENAME COLUMN from TO to`.
    RenameColumn {
        /// Existing column name.
        from: String,
        /// New column name.
        to: String,
    },
    /// `RENAME TO name` — rename the table itself.
    RenameTable {
        /// New table name.
        name: String,
    },
    /// `ALTER COLUMN … TYPE ty` — change a column's physical type (the SQL layer checks data
    /// compatibility / rewrites rows; the engine only updates the catalog type).
    AlterColumnType {
        /// Column to retype.
        column: String,
        /// New physical type.
        ty: ColumnType,
    },
    /// `ALTER COLUMN … SET NOT NULL` (the SQL layer first checks no existing NULLs).
    SetNotNull {
        /// Column to mark `NOT NULL`.
        column: String,
    },
    /// `ALTER COLUMN … DROP NOT NULL`.
    DropNotNull {
        /// Column to make nullable.
        column: String,
    },
}

/// A forward-only cursor over the tuples of a table that are visible to a transaction.
///
/// The implementation applies the MVCC visibility filter, so the SQL layer sees only
/// rows visible to its transaction's snapshot.
pub trait TupleScan: Send {
    /// Advance to the next visible tuple, or `Ok(None)` at end of scan.
    ///
    /// The tuple is a [`SharedTuple`] (`Arc<[u8]>`): the scan shares the version store's bytes with a
    /// refcount bump rather than copying them per row (§1.5). Decode it from `&[u8]`.
    fn try_next(&mut self) -> Result<Option<(Tid, SharedTuple)>>;

    /// Advance, also reporting the schema version the tuple was encoded under.
    ///
    /// The default delegates to [`try_next`](TupleScan::try_next) and reports version `0` — the
    /// only version that exists before any `ALTER TABLE` — so existing implementations and callers
    /// are unaffected. The durable engine overrides this to report each row's real schema version,
    /// letting the SQL layer transform a row written under an older schema to the current one on
    /// read (lazy on-read), pairing with [`schema_for_version`](StorageEngine::schema_for_version).
    fn try_next_versioned(&mut self) -> Result<Option<(Tid, u32, SharedTuple)>> {
        Ok(self.try_next()?.map(|(tid, tuple)| (tid, 0, tuple)))
    }
}

/// A [`TupleScan`] over an already-collected row vector. The default
/// [`index_scan_directed`](StorageEngine::index_scan_directed) uses it to hand back a reversed
/// forward scan for engines that do not override the backward case.
struct MaterializedScan {
    rows: std::vec::IntoIter<(Tid, SharedTuple)>,
}

impl TupleScan for MaterializedScan {
    fn try_next(&mut self) -> Result<Option<(Tid, SharedTuple)>> {
        Ok(self.rows.next())
    }
}

/// A transaction made durable by `PREPARE TRANSACTION` and waiting for `COMMIT PREPARED` or
/// `ROLLBACK PREPARED`, as [`StorageEngine::list_prepared`] reports it.
///
/// A prepared transaction belongs to no session: its writes stay invisible and its locks stay
/// held until one of the two finishing statements names its global identifier, from any session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTransaction {
    /// The global transaction identifier given to `PREPARE TRANSACTION`.
    pub gid: String,
    /// The engine transaction id the prepared work runs under.
    pub txn: TxnId,
    /// The role that prepared it; it, or a superuser, may finish it.
    pub owner: String,
    /// The database it was prepared in.
    pub database: String,
    /// When it was prepared, in milliseconds since the Unix epoch.
    pub prepared_at_unix_ms: u64,
}

/// The top-level port the SQL engine uses to drive the storage + transaction spine.
///
/// One implementation is the production clustered B-link/B+tree engine in `nusadb-btree`
/// (over `nusadb-wal`); another is an in-memory test double in `nusadb-sql`'s tests. Both
/// let each half of the engine be developed and tested independently of the other.
///
/// All mutating methods take a [`TxnId`] obtained from [`begin`](StorageEngine::begin).
/// Passing an id that is not active yields [`Error::UnknownTransaction`].
pub trait StorageEngine: Send + Sync {
    /// Begin a new transaction at `level`, returning its id.
    fn begin(&self, level: IsolationLevel) -> Result<TxnId>;

    /// Whether [`begin`](StorageEngine::begin) would currently wait rather than return at once,
    /// because the engine is holding new transactions back for a moment (a checkpoint draining the
    /// active set). A caller that must never block, such as a network reactor thread, checks this
    /// and hands the work to a thread that may wait. The default never pauses.
    fn admission_paused(&self) -> bool {
        false
    }

    /// Begin a new **statement** within `txn`: refresh the `READ COMMITTED` / `READ UNCOMMITTED`
    /// statement snapshot so that every table read in this statement observes ONE consistent view
    /// (standard RC — "one snapshot per statement"). Without it, a statement touching two tables (a
    /// join, a self-join, two scalar subqueries) can read each under a different snapshot and, with
    /// a concurrent commit landing between the reads, return an inconsistent result — and, worse, an
    /// `UPDATE` whose row-set was pinned to a stale snapshot silently skips rows a fresh snapshot
    /// would match. The SQL layer calls this once at the start of each statement executed within an
    /// existing transaction, at the execution choke-point every protocol (simple- and extended-query)
    /// passes through.
    ///
    /// This method is **required** — deliberately not defaulted — so an engine cannot silently opt
    /// out of statement snapshots. Engines with a frozen snapshot for `REPEATABLE READ` /
    /// `SERIALIZABLE`, and simple engines / test doubles with no MVCC snapshots, implement it as an
    /// explicit `Ok(())`.
    fn begin_statement(&self, txn: TxnId) -> Result<()>;

    /// Make `txn`'s reads see the latest committed state (plus its own writes) until the matching
    /// [`end_fresh_reads`](Self::end_fresh_reads), whatever its isolation level: what a DDL
    /// statement needs once it holds its exclusive table locks, to validate, rewrite or index rows.
    /// Its statement snapshot was taken before the locks, so a writer that committed in between is
    /// missing from it, and the lock no longer conflicts with a writer that has finished. Calls
    /// nest: only the outermost `end_fresh_reads` puts the previous snapshot back.
    ///
    /// The default does nothing, which suits an engine with no snapshots.
    fn begin_fresh_reads(&self, txn: TxnId) -> Result<()> {
        let _ = txn;
        Ok(())
    }

    /// End a [`begin_fresh_reads`](Self::begin_fresh_reads). The default does nothing.
    fn end_fresh_reads(&self, txn: TxnId) -> Result<()> {
        let _ = txn;
        Ok(())
    }

    /// The isolation level `txn` runs at, or `None` if the engine does not track it (or `txn` is
    /// unknown). The SQL layer consults this to avoid a secondary-index scan under a frozen
    /// snapshot (`REPEATABLE READ` / `SERIALIZABLE`): a single-version index can point at row
    /// versions that disagree with the transaction's MVCC-visible view, so an index scan would
    /// return wrong rows where a sequential scan is correct. The default returns `None`,
    /// suiting simple engines and test doubles that have no snapshot isolation.
    fn txn_isolation(&self, txn: TxnId) -> Option<IsolationLevel> {
        let _ = txn;
        None
    }

    /// Commit `txn`, making its writes durable and visible to later snapshots.
    ///
    /// # Contract on failure
    /// On a **recoverable** failure (e.g. a WAL append that hit `ENOSPC`, or a serializable conflict
    /// detected at commit time), the engine rolls `txn` back before returning `Err` — releasing its
    /// locks and discarding its writes — as defence in depth, so a forgotten caller rollback cannot
    /// strand the transaction in the active set with its locks held. An **unrecoverable durability**
    /// failure (a WAL write/`fsync` that may have partially reached disk) instead stops the process,
    /// so recovery replays the durable prefix honestly on restart rather than reporting a false
    /// failure for a commit that survives. Callers should still issue a best-effort
    /// [`rollback`](StorageEngine::rollback) on `Err` regardless — it resolves to a harmless no-op
    /// `UnknownTransaction` when the engine already cleaned up.
    fn commit(&self, txn: TxnId) -> Result<()>;

    /// Abort `txn`, discarding all of its writes.
    fn rollback(&self, txn: TxnId) -> Result<()>;

    /// Establish a named savepoint within `txn`.
    fn savepoint(&self, txn: TxnId, name: &str) -> Result<()>;

    /// Roll `txn` back to a previously established savepoint, discarding later writes.
    fn rollback_to(&self, txn: TxnId, name: &str) -> Result<()>;

    /// Release (discard) a previously established savepoint within `txn`, along with any
    /// savepoints established after it. Unlike [`rollback_to`](Self::rollback_to) this keeps all
    /// of the transaction's writes — it only forgets the savepoint markers, so a later
    /// `ROLLBACK TO` that name fails.
    ///
    /// The default is a no-op success, which suits engines (and test doubles) that do not track
    /// savepoint markers; the durable engine overrides it to validate the name and prune the
    /// marker stack.
    fn release_savepoint(&self, txn: TxnId, name: &str) -> Result<()> {
        let _ = (txn, name);
        Ok(())
    }

    /// Create a table from `def`, returning its assigned [`TableId`]. (DDL)
    fn create_table(&self, txn: TxnId, def: &TableDef) -> Result<TableId>;

    /// Drop a table and all of its data. (DDL)
    fn drop_table(&self, txn: TxnId, table: TableId) -> Result<()>;

    /// Resolve a table name to its schema, or `Ok(None)` if it does not exist. The
    /// non-transactional (latest-committed) view — prefer [`lookup_table_as_of`](
    /// Self::lookup_table_as_of) when a transaction context is available so resolution respects
    /// per-transaction schema visibility.
    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>>;

    /// The names of all currently-visible (committed, not committed-dropped) tables, sorted. Used by
    /// catalog introspection (`SHOW TABLES`, the CLI's `\dt`). The default returns an empty list,
    /// suiting engines that expose no catalog listing; the durable engine overrides it.
    fn list_tables(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// The names of all tables visible **to `txn`'s snapshot**, sorted — the transactional
    /// counterpart of [`list_tables`](Self::list_tables). A table created by an uncommitted *other*
    /// transaction is hidden; one the calling transaction created (even before commit) is listed.
    ///
    /// The default ignores `txn` and falls back to [`list_tables`](Self::list_tables) — fine for
    /// in-memory test doubles. The MVCC engine overrides it: enumerating under the transaction's own
    /// snapshot avoids the visibility race in `list_tables`, whose latest-committed view can lag a
    /// just-committed prior statement on the same connection (so a transaction that began *after* that
    /// commit could otherwise see an empty catalog).
    fn list_tables_as_of(&self, txn: TxnId) -> Result<Vec<String>> {
        let _ = txn;
        self.list_tables()
    }

    /// Every visible table as a `(schema, name)` pair, sorted — the schema-qualified counterpart of
    /// [`list_tables_as_of`](Self::list_tables_as_of), used by `information_schema` so each table
    /// reports its real namespace instead of a blanket `public`. The default places every table in
    /// [`PUBLIC_SCHEMA`] (correct for a single-namespace test double); the durable engine overrides
    /// it to return each table's actual `(schema, name)`.
    fn list_tables_qualified_as_of(&self, txn: TxnId) -> Result<Vec<(String, String)>> {
        Ok(self
            .list_tables_as_of(txn)?
            .into_iter()
            .map(|name| (PUBLIC_SCHEMA.to_owned(), name))
            .collect())
    }

    /// A monotonic counter that increases whenever committed data changes, for result caching:
    /// a cached result computed at version `v` is still valid iff `data_version()` is still
    /// `v`. `None` means the engine does not track a version, so callers must not cache (the default,
    /// which keeps a result cache safely *disabled* rather than risk serving stale rows). The durable
    /// engine returns `Some(counter)` and bumps it on every committed write/DDL.
    fn data_version(&self) -> Option<u64> {
        None
    }

    /// Resolve a table name to its schema **as visible to `txn`'s snapshot**, or `Ok(None)`
    /// if no such table is visible to it. A table created by an uncommitted *other* transaction is
    /// not visible; one the calling transaction created (even before commit) is; one dropped by an
    /// uncommitted other transaction is still visible until that drop commits; one altered or
    /// renamed by an uncommitted other transaction keeps its committed schema and name.
    ///
    /// The default implementation ignores `txn` and falls back to [`lookup_table`](
    /// Self::lookup_table) (latest-committed) — correct for single-transaction callers and
    /// in-memory test doubles; the MVCC-aware engine overrides it.
    fn lookup_table_as_of(&self, txn: TxnId, name: &str) -> Result<Option<TableSchema>> {
        let _ = txn;
        self.lookup_table(name)
    }

    /// Resolve `(schema, name)` to its table in the latest-committed view — the
    /// schema-qualified counterpart of [`lookup_table`](Self::lookup_table). A bare name resolves
    /// through the [`PUBLIC_SCHEMA`] namespace.
    ///
    /// The default resolves only the public namespace (delegating to `lookup_table`) and reports
    /// `Ok(None)` for any other schema — correct for in-memory test doubles that have a single
    /// namespace; the durable engine overrides it to resolve the real `(schema, name)` catalog key.
    fn lookup_table_in(&self, schema: &str, name: &str) -> Result<Option<TableSchema>> {
        if schema == PUBLIC_SCHEMA {
            self.lookup_table(name)
        } else {
            Ok(None)
        }
    }

    /// Resolve `(schema, name)` as visible to `txn`'s snapshot — the schema-qualified
    /// counterpart of [`lookup_table_as_of`](Self::lookup_table_as_of). A bare name resolves through
    /// the [`PUBLIC_SCHEMA`] namespace.
    ///
    /// The default resolves only the public namespace (delegating to `lookup_table_as_of`) and
    /// reports `Ok(None)` for any other schema; the MVCC engine overrides it.
    fn lookup_table_as_of_in(
        &self,
        txn: TxnId,
        schema: &str,
        name: &str,
    ) -> Result<Option<TableSchema>> {
        if schema == PUBLIC_SCHEMA {
            self.lookup_table_as_of(txn, name)
        } else {
            let _ = txn;
            Ok(None)
        }
    }

    /// Insert `tuple` into `table`, returning the new row's [`Tid`].
    fn insert(&self, txn: TxnId, table: TableId, tuple: &[u8]) -> Result<Tid>;

    /// Insert every tuple of `tuples` into `table`, returning the new rows' [`Tid`]s **in input
    /// order**. `RETURNING` and index maintenance pair rows with tids positionally, so the order
    /// is part of the contract even for an engine that writes them in some other order.
    ///
    /// The default delegates to [`insert`](Self::insert) once per tuple, so every implementor
    /// keeps its existing behaviour unchanged; an engine overrides this when it can amortize the
    /// per-row costs — one log record for the whole batch, one writer-latch acquisition. Failure
    /// semantics are those of the equivalent loop of `insert` calls: an error may leave earlier
    /// tuples written *to the transaction*, where rollback removes them — a failed batch must
    /// never commit tuples that the same failing loop of single inserts would not have.
    fn insert_batch(&self, txn: TxnId, table: TableId, tuples: &[Vec<u8>]) -> Result<Vec<Tid>> {
        tuples
            .iter()
            .map(|tuple| self.insert(txn, table, tuple))
            .collect()
    }

    /// Replace the tuple at `tid`. Under MVCC this writes a new version and returns its
    /// new [`Tid`].
    fn update(&self, txn: TxnId, table: TableId, tid: Tid, tuple: &[u8]) -> Result<Tid>;

    /// Delete the tuple at `tid` (stamps it with `txn`'s `xmax`).
    fn delete(&self, txn: TxnId, table: TableId, tid: Tid) -> Result<()>;

    /// Open a sequential scan over `table`, yielding rows visible to `txn`'s snapshot.
    fn scan(&self, txn: TxnId, table: TableId) -> Result<Box<dyn TupleScan>>;

    /// Open a scan for a uniqueness / `PRIMARY KEY` constraint check: it yields every row committed as
    /// of now, plus `txn`'s own uncommitted writes — *not* `txn`'s frozen snapshot. Under REPEATABLE
    /// READ / SERIALIZABLE a snapshot scan would miss a row another transaction committed after `txn`
    /// began, letting a duplicate key commit; a constraint must instead see the latest committed state
    /// (uniqueness is not snapshot-isolated). The default delegates to [`scan`](Self::scan) — correct
    /// for engines that do not freeze a snapshot (e.g. the in-memory test double).
    fn scan_committed(&self, txn: TxnId, table: TableId) -> Result<Box<dyn TupleScan>> {
        self.scan(txn, table)
    }

    /// Acquire an explicit row lock on `tid` for `txn` — the engine side of `SELECT ... FOR SHARE`
    /// / `FOR UPDATE`. The lock is held until `txn` commits or rolls back. Under the
    /// engine's no-wait policy a conflict returns
    /// [`Error::SerializationConflict`] rather than blocking
    /// (the SQL layer maps `NOWAIT` onto this and may retry for the default blocking behaviour).
    ///
    /// The default is a no-op returning `Ok(())`, so an engine without locking — and the SQL
    /// layer's in-memory test double — need not implement it. The production engine
    /// overrides this to take a real row-level lock.
    ///
    /// The lock alone does not say whether the version the caller read is still current: a
    /// transaction that committed after the caller's snapshot may already have updated or deleted
    /// the row and released its lock. `SELECT ... FOR UPDATE` must use
    /// [`lock_row_current`](Self::lock_row_current), which reports that.
    fn lock_row(&self, txn: TxnId, table: TableId, tid: Tid, mode: RowLockMode) -> Result<()> {
        let _ = (txn, table, tid, mode);
        Ok(())
    }

    /// [`lock_row`](Self::lock_row), then report whether the row changed since `txn`'s snapshot
    /// (the statement's snapshot under `READ COMMITTED`, the transaction's otherwise): unchanged,
    /// updated (with the newest version, now locked), or deleted. Deciding what a change means
    /// (skip the row, use the newest version, or fail with a serialization conflict) is the
    /// caller's.
    ///
    /// The default locks and reports [`LockedRow::Unchanged`], correct for an engine without
    /// concurrent writers (e.g. the in-memory test double).
    fn lock_row_current(
        &self,
        txn: TxnId,
        table: TableId,
        tid: Tid,
        mode: RowLockMode,
    ) -> Result<LockedRow> {
        self.lock_row(txn, table, tid, mode)?;
        Ok(LockedRow::Unchanged)
    }

    /// Acquire a table-level lock on `table` for `txn` — the engine side of `LOCK TABLE`.
    /// Held until commit/rollback. `AccessExclusive` conflicts with any concurrent row write/lock on
    /// the table (multi-granularity); under the no-wait policy a conflict returns
    /// [`Error::SerializationConflict`] rather than blocking.
    ///
    /// The default is a no-op returning `Ok(())`, so an engine without locking — and the SQL
    /// layer's in-memory test double — need not implement it. The production engine overrides it.
    fn lock_table(&self, txn: TxnId, table: TableId, mode: TableLockMode) -> Result<()> {
        let _ = (txn, table, mode);
        Ok(())
    }

    /// Acquire a **key-level** lock for `txn` — the seam that makes `UNIQUE`/`PRIMARY KEY`
    /// enforcement atomic under concurrency. `key_hash` is a stable hash of a logical key
    /// (the constraint's identity + the key's values); two transactions that touch the same key take
    /// the same lock, so a snapshot-based uniqueness check cannot admit two concurrent inserts of the
    /// same value. Held until commit/rollback. Under the engine's no-wait policy a conflict returns
    /// [`Error::SerializationConflict`] rather than blocking — so of two racing same-key writers the
    /// second aborts at lock time (before its scan), regardless of isolation level.
    ///
    /// The default is a no-op returning `Ok(())`, so an engine without locking — and the SQL layer's
    /// in-memory test double — need not serialize. The production engine overrides it
    /// to take a real lock in a key namespace distinct from row/table locks.
    fn lock_key(&self, txn: TxnId, table: TableId, key_hash: u64, mode: RowLockMode) -> Result<()> {
        let _ = (txn, table, key_hash, mode);
        Ok(())
    }

    /// Create a sequence from `def`, returning its [`SequenceId`].
    ///
    /// **Non-transactional DDL** (gap semantics): the create is durable immediately and is *not*
    /// undone by a rollback — consistent with a sequence's value, which also advances
    /// non-transactionally. The default returns an `Unsupported` error; the production engine
    /// overrides it. (A no-op default would silently swallow `CREATE SEQUENCE`.)
    fn create_sequence(&self, txn: TxnId, def: &SequenceDef) -> Result<SequenceId> {
        let _ = (txn, def);
        Err(unsupported("create_sequence"))
    }

    /// Drop a sequence. **Non-transactional DDL**: durable immediately, not undone by a
    /// rollback.
    fn drop_sequence(&self, txn: TxnId, id: SequenceId) -> Result<()> {
        let _ = (txn, id);
        Err(unsupported("drop_sequence"))
    }

    /// Resolve a sequence name to its id, or `Ok(None)` if it does not exist. Default
    /// `Ok(None)` so the in-memory test double need not implement sequences.
    fn lookup_sequence(&self, name: &str) -> Result<Option<SequenceId>> {
        let _ = name;
        Ok(None)
    }

    /// Advance the sequence and return the new value — `nextval`. **Non-transactional**:
    /// the advance is durable immediately and is not undone by a rollback.
    fn sequence_next(&self, id: SequenceId) -> Result<i64> {
        let _ = id;
        Err(unsupported("sequence_next"))
    }

    /// Return the sequence's most recently handed-out value — `currval`.
    fn sequence_current(&self, id: SequenceId) -> Result<i64> {
        let _ = id;
        Err(unsupported("sequence_current"))
    }

    /// Set the sequence's current value — `setval`. The next `sequence_next` returns
    /// `value + increment`.
    fn sequence_set(&self, id: SequenceId, value: i64) -> Result<()> {
        let _ = (id, value);
        Err(unsupported("sequence_set"))
    }

    /// Apply an `ALTER SEQUENCE` change to sequence `id`: update the properties named in `change` and
    /// optionally reposition the counter. **Non-transactional DDL** (like create/drop): durable
    /// immediately, not undone by a rollback. The default returns an `Unsupported` error; the
    /// production engine overrides it.
    ///
    /// # Errors
    /// The sequence does not exist, `txn` is unknown, or `change` is invalid (a zero increment, or a
    /// bound/start that leaves `min_value <= start <= max_value` unsatisfied).
    fn alter_sequence(&self, txn: TxnId, id: SequenceId, change: &SequenceChange) -> Result<()> {
        let _ = (txn, id, change);
        Err(unsupported("alter_sequence"))
    }

    /// Create a SQL schema (namespace), returning its [`SchemaId`]. Rollback-aware DDL.
    ///
    /// This registers a namespace; resolving unqualified names against a `search_path` is the SQL
    /// layer's session concern. The default returns an `Unsupported` error; the production engine
    /// overrides it.
    fn create_schema(&self, txn: TxnId, name: &str) -> Result<SchemaId> {
        let _ = (txn, name);
        Err(unsupported("create_schema"))
    }

    /// Create a non-durable, session-scoped SQL schema (namespace) for temporary tables. It — and
    /// every table created in it — is excluded from the WAL and the checkpoint image, so it never
    /// survives recovery/restart. Default `Unsupported`; the durable engine overrides it.
    fn create_temp_schema(&self, txn: TxnId, name: &str) -> Result<SchemaId> {
        let _ = (txn, name);
        Err(unsupported("create_temp_schema"))
    }

    /// Drop a SQL schema (namespace). Rollback-aware DDL. With `cascade`, every table in the
    /// schema is dropped too; without it (`RESTRICT`, the default), dropping a non-empty schema
    /// is an error.
    fn drop_schema(&self, txn: TxnId, id: SchemaId, cascade: bool) -> Result<()> {
        let _ = (txn, id, cascade);
        Err(unsupported("drop_schema"))
    }

    /// Resolve a schema (namespace) name to its id, or `Ok(None)` if it does not exist.
    /// Default `Ok(None)` so the in-memory test double need not implement schemas.
    fn lookup_schema(&self, name: &str) -> Result<Option<SchemaId>> {
        let _ = name;
        Ok(None)
    }

    /// List every registered schema (namespace) as `(id, name)`.
    ///
    /// Backs `information_schema.schemata` / `\dn` on the SQL side. The order is unspecified; the
    /// caller sorts if it needs a stable presentation. Default `Ok(vec![])` so the in-memory test
    /// double need not implement schemas.
    fn list_schemas(&self) -> Result<Vec<(SchemaId, String)>> {
        Ok(Vec::new())
    }

    /// Register a secondary index from `def`, returning its [`IndexId`].
    ///
    /// The engine only records the index; **the SQL layer populates it** by computing each row's
    /// key bytes and calling [`index_insert`](StorageEngine::index_insert) (e.g. backfilling via a
    /// [`scan`](StorageEngine::scan) in the `CREATE INDEX` executor). Rollback-aware DDL. The default
    /// returns `Unsupported`; the production engine overrides it.
    fn create_index(&self, txn: TxnId, def: &IndexDef) -> Result<IndexId> {
        let _ = (txn, def);
        Err(unsupported("create_index"))
    }

    /// Drop a secondary index and discard its entries. Rollback-aware DDL.
    fn drop_index(&self, txn: TxnId, id: IndexId) -> Result<()> {
        let _ = (txn, id);
        Err(unsupported("drop_index"))
    }

    /// Resolve an index name to its id, or `Ok(None)` if no index holds it. An index takes its
    /// name in its table's schema, so a name may be held in several schemas: this answers the
    /// default schema's index of that name if there is one, and otherwise one of the others.
    /// Resolve a name a statement gives with [`lookup_index_in`](Self::lookup_index_in) and the
    /// index of a known table with [`lookup_table_index`](Self::lookup_table_index). Default
    /// `Ok(None)`.
    fn lookup_index(&self, name: &str) -> Result<Option<IndexId>> {
        let _ = name;
        Ok(None)
    }

    /// The index named `name` on a table of `schema`, or `Ok(None)`. The default, for an engine
    /// that keeps one list of index names, ignores `schema`.
    fn lookup_index_in(&self, schema: &str, name: &str) -> Result<Option<IndexId>> {
        let _ = schema;
        self.lookup_index(name)
    }

    /// The index named `name` on `table`, or `Ok(None)`. The default, for an engine that keeps
    /// one list of index names, ignores `table`.
    fn lookup_table_index(&self, table: TableId, name: &str) -> Result<Option<IndexId>> {
        let _ = table;
        self.lookup_index(name)
    }

    /// List the indexes defined on `table` (for the planner). Default empty.
    fn list_indexes(&self, table: TableId) -> Result<Vec<IndexDef>> {
        let _ = table;
        Ok(Vec::new())
    }

    /// The indexes on `table` that `txn` may plan with: [`list_indexes`](Self::list_indexes)
    /// without the ones another transaction created and has not committed. Such an index holds
    /// entries only that transaction can see, so a scan through it would miss rows.
    ///
    /// The default ignores `txn` and returns [`list_indexes`](Self::list_indexes), which suits an
    /// engine without concurrent DDL; the MVCC engine overrides it.
    fn list_indexes_as_of(&self, txn: TxnId, table: TableId) -> Result<Vec<IndexDef>> {
        let _ = txn;
        self.list_indexes(table)
    }

    /// Whether `index` **covers** its table — every live row has an entry — so an index scan is a
    /// safe superset of a sequential scan. The planner catalogs consult this and only offer
    /// complete indexes as scan candidates; an incomplete one (e.g. recovered from a data dir
    /// written by a build that did not maintain constraint-backing entries) stays catalog-visible
    /// but is never scanned, since its missing entries would silently drop rows. Default `true`:
    /// an engine that does not track coverage promises it by maintaining every index on every
    /// write.
    fn index_is_complete(&self, index: IndexId) -> Result<bool> {
        let _ = index;
        Ok(true)
    }

    /// Add an index entry mapping the opaque `key` bytes to the row `tid`.
    ///
    /// Called by the SQL layer's `INSERT`/`UPDATE` executors after it encodes the key. For a
    /// `unique` index, a duplicate key yields [`Error::ConstraintViolation`] — **except** on a
    /// constraint-backing index: there the SQL layer's scan-based checks + key locks own
    /// the constraint semantics (NULL keys never conflict; a statement may pass through a
    /// transient duplicate), so the entries are maintained purely as a lookup structure and the
    /// byte-level check is skipped. Buffered with the transaction: undone on rollback, durable on
    /// commit. Default returns `Unsupported`.
    fn index_insert(&self, txn: TxnId, index: IndexId, key: &[u8], tid: Tid) -> Result<()> {
        let _ = (txn, index, key, tid);
        Err(unsupported("index_insert"))
    }

    /// Add many `(key, tid)` entries to one index in a single call, for a bulk load (`COPY` or a
    /// large `INSERT ... SELECT`) that would otherwise call [`index_insert`](StorageEngine::index_insert)
    /// once per row per index.
    ///
    /// Semantically identical to calling `index_insert` for each entry in turn: every entry is
    /// added, a `unique` index rejects a duplicate key with [`Error::ConstraintViolation`], and the
    /// whole batch is buffered with the transaction — undone on rollback, durable on commit — so a
    /// crash mid-batch leaves the transaction fully indexed or not at all, exactly as the per-row
    /// path does. The engine MAY apply the entries in any order: a bulk load presents them in row
    /// order, but applying them in key order turns the random index writes into sequential ones,
    /// and neither the final index state nor the uniqueness outcome depends on order. The default
    /// applies them as given via `index_insert`; the production engine overrides it to sort first.
    fn index_insert_batch(
        &self,
        txn: TxnId,
        index: IndexId,
        entries: Vec<(Vec<u8>, Tid)>,
    ) -> Result<()> {
        for (key, tid) in entries {
            self.index_insert(txn, index, &key, tid)?;
        }
        Ok(())
    }

    /// Remove the index entry mapping `key` to `tid`. Buffered with the transaction.
    /// Default returns `Unsupported`.
    fn index_delete(&self, txn: TxnId, index: IndexId, key: &[u8], tid: Tid) -> Result<()> {
        let _ = (txn, index, key, tid);
        Err(unsupported("index_delete"))
    }

    /// Scan the index over the key range `[lo, hi]`, yielding the **visible** rows whose keys fall
    /// in range, in ascending key order.
    ///
    /// Bounds are over the opaque key bytes ([`Bound::Unbounded`] for an open end). The engine
    /// looks each entry's `tid` up in the row store and applies the usual MVCC visibility filter, so
    /// a caller sees only rows visible to its transaction's snapshot. Default returns `Unsupported`.
    fn index_scan(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> Result<Box<dyn TupleScan>> {
        let _ = (txn, index, lo, hi);
        Err(unsupported("index_scan"))
    }

    /// Like [`index_scan`](Self::index_scan), but in the requested [`ScanDirection`]. A backward scan
    /// yields the same rows a forward one would over `[lo, hi]`, in descending key order — so the SQL
    /// layer can serve `ORDER BY <indexed col> DESC LIMIT n` directly from the index without a sort.
    ///
    /// The default is correct for any engine: a [`Forward`](ScanDirection::Forward) scan is
    /// [`index_scan`](Self::index_scan) unchanged, and a [`Backward`](ScanDirection::Backward) scan
    /// materializes that forward scan and reverses it. The durable engine overrides the backward case
    /// to walk the index's ordered map in reverse directly (no intermediate materialization).
    fn index_scan_directed(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        direction: ScanDirection,
    ) -> Result<Box<dyn TupleScan>> {
        let mut forward = self.index_scan(txn, index, lo, hi)?;
        match direction {
            ScanDirection::Forward => Ok(forward),
            ScanDirection::Backward => {
                let mut rows = Vec::new();
                while let Some(row) = forward.try_next()? {
                    rows.push(row);
                }
                rows.reverse();
                Ok(Box::new(MaterializedScan {
                    rows: rows.into_iter(),
                }))
            },
        }
    }

    /// Like [`index_scan_directed`](Self::index_scan_directed), but yields **at most `limit`** visible
    /// rows — for an `ORDER BY <indexed prefix> [ASC|DESC] LIMIT n` served straight from the index,
    /// where only the first `limit` rows in key order are wanted. `None` means no cap (the full range).
    ///
    /// This is the difference between an ordered `LIMIT` scan that is `O(limit)` and one that is
    /// `O(range)`: an engine that materializes its scan must stop after `limit` visible rows for the
    /// `LIMIT` to actually bound the work. The default ignores the cap and returns the full directed
    /// scan (correct, but not early-stopping) — an engine overrides it to stop early. A capped scan
    /// under `SERIALIZABLE` records as read only the keys up to the one it stopped at, the narrower
    /// read set an index-`LIMIT` produces, which is what a caller relying on ordered-scan pushdown
    /// must expect.
    fn index_scan_directed_limited(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        direction: ScanDirection,
        limit: Option<usize>,
    ) -> Result<Box<dyn TupleScan>> {
        let _ = limit;
        self.index_scan_directed(txn, index, lo, hi, direction)
    }

    /// Like [`index_scan`](Self::index_scan), but with **latest-committed** visibility (plus `txn`'s
    /// own writes) rather than `txn`'s frozen snapshot — the index-probe counterpart of
    /// [`scan_committed`](Self::scan_committed). It lets a uniqueness check probe a backing index in
    /// O(log n) while still seeing a key another transaction committed after a REPEATABLE READ /
    /// SERIALIZABLE `txn` began (uniqueness is not snapshot-isolated). No SERIALIZABLE read tracking
    /// (a system constraint probe, not a user observation). The default delegates to
    /// [`index_scan`](Self::index_scan) — correct for engines that do not freeze a snapshot (e.g. the
    /// in-memory test double).
    fn index_scan_committed(
        &self,
        txn: TxnId,
        index: IndexId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> Result<Box<dyn TupleScan>> {
        self.index_scan(txn, index, lo, hi)
    }

    /// Declare a `UNIQUE` / `PRIMARY KEY` constraint on `table`, enforced by a backing unique index
    /// the engine creates (named after the constraint); returns that [`IndexId`].
    ///
    /// The SQL layer maintains the backing index with [`index_insert`](StorageEngine::index_insert)
    /// (encoding the key from `columns`), so a duplicate yields [`Error::ConstraintViolation`]. With
    /// `primary = true` the engine also enforces **at most one primary key per table**. Rollback-
    /// aware DDL. Default returns `Unsupported`; the production engine overrides it.
    fn add_unique_constraint(
        &self,
        txn: TxnId,
        table: TableId,
        name: &str,
        columns: &[String],
        primary: bool,
        nulls_not_distinct: bool,
    ) -> Result<IndexId> {
        let _ = (txn, table, name, columns, primary, nulls_not_distinct);
        Err(unsupported("add_unique_constraint"))
    }

    /// Declare a `CHECK` constraint on `table` carrying the predicate `expr`.
    ///
    /// `expr` is **opaque bytes** the SQL layer encodes; the engine stores/recovers it but does not
    /// evaluate it (it never decodes a tuple). The SQL layer **evaluates the predicate per row** on
    /// `INSERT`/`UPDATE` (decoding `expr` + the row) and raises [`Error::ConstraintViolation`] on a
    /// false result. The engine catalogs it (rollback-aware DDL) so the predicate survives restart
    /// and is visible to [`list_constraints`](StorageEngine::list_constraints). Default returns
    /// `Unsupported`; the production engine overrides it.
    fn add_check_constraint(
        &self,
        txn: TxnId,
        table: TableId,
        name: &str,
        expr: &[u8],
    ) -> Result<()> {
        let _ = (txn, table, name, expr);
        Err(unsupported("add_check_constraint"))
    }

    /// Drop a named constraint and its backing index. Rollback-aware DDL.
    fn drop_constraint(&self, txn: TxnId, table: TableId, name: &str) -> Result<()> {
        let _ = (txn, table, name);
        Err(unsupported("drop_constraint"))
    }

    /// List the constraints declared on `table` (for the planner / introspection). Default empty.
    fn list_constraints(&self, table: TableId) -> Result<Vec<Constraint>> {
        let _ = table;
        Ok(Vec::new())
    }

    /// The constraints on `table` as `txn` sees them: [`list_constraints`](Self::list_constraints)
    /// as it was before another transaction that has not committed added or dropped any. Every
    /// write checks these, so a constraint (or the column check of a column) another transaction
    /// is still adding must not reject it.
    ///
    /// The default ignores `txn` and returns [`list_constraints`](Self::list_constraints); the MVCC
    /// engine overrides it.
    fn list_constraints_as_of(&self, txn: TxnId, table: TableId) -> Result<Vec<Constraint>> {
        let _ = txn;
        self.list_constraints(table)
    }

    /// Whether `table` has any `PRIMARY KEY` / `UNIQUE` constraint — the cheap existence check the
    /// SQL layer makes before every INSERT/UPDATE (to decide whether a uniqueness scan is needed at
    /// all), without materialising and cloning the whole constraint list. The default derives the
    /// answer from [`list_constraints`](StorageEngine::list_constraints); the production engine
    /// overrides it to answer from the catalog directly, avoiding the per-write clone.
    fn has_unique_constraint(&self, table: TableId) -> Result<bool> {
        Ok(self
            .list_constraints(table)?
            .iter()
            .any(|c| matches!(c.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique)))
    }

    /// List every `FOREIGN KEY` in the catalog whose child *or* parent is `table`.
    ///
    /// The SQL layer needs the full [`ForeignKeyDef`] (parent table + actions, which
    /// [`list_constraints`](StorageEngine::list_constraints) does not carry) to enforce referential
    /// integrity end-to-end: a child `INSERT`/`UPDATE` checks its own FKs reference an existing
    /// parent row, and a parent `DELETE`/`UPDATE` checks/propagates the FKs that point at it.
    /// Default empty (the in-memory test double need not implement FKs).
    fn list_foreign_keys(&self, table: TableId) -> Result<Vec<ForeignKeyDef>> {
        let _ = table;
        Ok(Vec::new())
    }

    /// The foreign keys of `table` as `txn` sees them: [`list_foreign_keys`](Self::list_foreign_keys)
    /// without the ones another transaction has added and not committed.
    ///
    /// The default ignores `txn` and returns [`list_foreign_keys`](Self::list_foreign_keys); the
    /// MVCC engine overrides it.
    fn list_foreign_keys_as_of(&self, txn: TxnId, table: TableId) -> Result<Vec<ForeignKeyDef>> {
        let _ = txn;
        self.list_foreign_keys(table)
    }

    /// Declare a `FOREIGN KEY` on `def.child_table` referencing `def.parent_table`.
    ///
    /// The engine validates the parent has a `PRIMARY KEY` / `UNIQUE` to reference, then creates a
    /// (non-unique) child-side index over `def.child_columns` and returns its [`IndexId`]; the SQL
    /// layer maintains it with [`index_insert`](StorageEngine::index_insert)/`index_delete` on child
    /// writes (encoding the FK key the same way as the parent key). Rollback-aware DDL. Default
    /// returns `Unsupported`; the production engine overrides it.
    fn add_foreign_key(&self, txn: TxnId, def: &ForeignKeyDef) -> Result<IndexId> {
        let _ = (txn, def);
        Err(unsupported("add_foreign_key"))
    }

    /// Verify that a child row's foreign-key `key` references an existing parent row.
    ///
    /// The SQL layer calls this on a child `INSERT`/`UPDATE` (skipping a `NULL` key) with the
    /// encoded FK key; the engine looks it up in the parent's unique index and returns
    /// [`Error::ConstraintViolation`] if absent. Default `Ok(())` (no enforcement — the in-memory
    /// test double need not implement FKs).
    fn fk_check(&self, txn: TxnId, name: &str, key: &[u8]) -> Result<()> {
        let _ = (txn, name, key);
        Ok(())
    }

    /// Enforce foreign keys when a parent row with `parent_key` is about to be deleted.
    ///
    /// For every FK referencing `parent_table` with a matching child row: `CASCADE` deletes the
    /// dependent child rows (one level), `RESTRICT`/`NO ACTION` returns
    /// [`Error::ConstraintViolation`]. (`SET NULL`/`SET DEFAULT` need a row rewrite and are the SQL
    /// layer's responsibility.) Returns the number of child rows cascade-deleted. The SQL layer
    /// calls this *before* deleting the parent. Default `Ok(0)`.
    fn fk_on_delete(&self, txn: TxnId, parent_table: TableId, parent_key: &[u8]) -> Result<u64> {
        let _ = (txn, parent_table, parent_key);
        Ok(0)
    }

    /// Store the statistics computed for `table` by `ANALYZE`.
    ///
    /// The SQL layer computes the per-column stats (it owns row decoding) and calls this to persist
    /// them in the catalog for the planner; the engine fills/serves the
    /// [`row_count`](StorageEngine::row_count) authoritatively. Rollback-aware; durable on commit.
    /// Default returns `Unsupported`; the production engine overrides it.
    fn analyze_table(&self, txn: TxnId, table: TableId, stats: &TableStats) -> Result<()> {
        let _ = (txn, table, stats);
        Err(unsupported("analyze_table"))
    }

    /// The statistics most recently stored for `table`, or `Ok(None)` if never analyzed.
    /// Default `Ok(None)`.
    fn table_stats(&self, table: TableId) -> Result<Option<TableStats>> {
        let _ = table;
        Ok(None)
    }

    /// The live (committed, undeleted) row count of `table` — a cheap cardinality estimate the
    /// engine computes directly, even without a prior `ANALYZE`. Default `Ok(0)`.
    fn row_count(&self, table: TableId) -> Result<u64> {
        let _ = table;
        Ok(0)
    }

    /// An **`O(1)` approximate** row count of `table`, safe to call at plan time on every query —
    /// unlike [`row_count`](Self::row_count), which walks the table. It is a routing hint only (e.g.
    /// whether a scan is large enough to vectorize), never a correctness input, so an engine that
    /// maintains a running estimate may return a slightly stale value (a cached planner cardinality,
    /// not an exact count). Default `Ok(0)` — an engine without a cheap estimate declines to hint,
    /// and the caller falls back to its other cardinality sources.
    fn approx_row_count(&self, table: TableId) -> Result<u64> {
        let _ = table;
        Ok(0)
    }

    /// The write churn (`inserts + updates + deletes` committed) `table` has accumulated since its
    /// statistics were last refreshed by [`analyze_table`](Self::analyze_table) -- the staleness
    /// signal an auto-analyze policy consults to decide when the planner's histogram/MCV statistics
    /// have aged and the table is worth re-analysing. Absolute, not net: a heavily churned table that
    /// kept its row count still ages its statistics. A hint only, never a correctness input, so a
    /// slightly stale value is fine. Default `Ok(0)` -- an engine that keeps no such tally reports no
    /// churn, so the policy simply never fires for it.
    fn churn_since_analyze(&self, table: TableId) -> Result<u64> {
        let _ = table;
        Ok(0)
    }

    /// Apply one `ALTER TABLE` schema mutation to `table`.
    ///
    /// Mutates the table's catalog schema (columns / name) — rollback-aware DDL, durable on commit,
    /// recovered on restart. Row bytes stay opaque, so the SQL layer handles any row-format
    /// migration. Default returns `Unsupported`; the production engine overrides it.
    fn alter_table(&self, txn: TxnId, table: TableId, op: &AlterOp) -> Result<()> {
        let _ = (txn, table, op);
        Err(unsupported("alter_table"))
    }

    /// The schema `table` had at schema version `version`, or `None` if the table
    /// or version is unknown.
    ///
    /// `ALTER TABLE` advances a table's schema version; every row version remembers the version
    /// it was encoded under (see [`TupleScan::try_next_versioned`]). The SQL layer reads the
    /// historical schema for a row's version to decode it correctly and transform it to the
    /// current schema on read (lazy on-read). The default returns `Ok(None)` (engines
    /// without schema-version history); the production engine overrides it.
    fn schema_for_version(&self, table: TableId, version: u32) -> Result<Option<TableSchema>> {
        let _ = (table, version);
        Ok(None)
    }

    /// The current (latest) schema version of `table`, or `None` if the table is
    /// unknown or the engine does not track versions.
    ///
    /// A row whose version is below this was written under an older schema and needs transforming
    /// to the current one on read. The default returns `Ok(None)`; the production engine overrides
    /// it.
    fn current_schema_version(&self, table: TableId) -> Result<Option<u32>> {
        let _ = table;
        Ok(None)
    }

    /// The schema of `table` by id as `txn` sees it, or `None` if `txn` sees no such table.
    ///
    /// Like [`lookup_table_as_of`](Self::lookup_table_as_of), a change another transaction has
    /// made and not committed is not visible: a table it altered reports the committed schema and
    /// one it created is absent. The default ignores `txn` and returns the schema at
    /// [`current_schema_version`](Self::current_schema_version); the MVCC engine overrides it.
    fn lookup_table_by_id_as_of(&self, txn: TxnId, table: TableId) -> Result<Option<TableSchema>> {
        let _ = txn;
        self.current_schema_version(table)?
            .map_or(Ok(None), |version| self.schema_for_version(table, version))
    }

    /// Reclaim row versions no longer visible to any live or future transaction (MVCC
    /// garbage collection), returning how many versions were reclaimed.
    ///
    /// The default is a no-op returning `Ok(0)`, so an engine without reclamation — and
    /// the SQL layer's in-memory test double — need not implement it. The production
    /// engine overrides this to perform real MVCC vacuuming (the btree engine maps it to a purge pass).
    fn vacuum(&self) -> Result<usize> {
        Ok(0)
    }

    /// Prepare `txn` for a two-phase commit under the global identifier `gid`: its writes become
    /// durable but stay invisible, its locks stay held, and it leaves the calling session, which
    /// may then go on with other work. `owner` and `database` are recorded with it and reported by
    /// [`list_prepared`](Self::list_prepared). A later
    /// [`commit_prepared`](Self::commit_prepared) or [`rollback_prepared`](Self::rollback_prepared),
    /// from any session and across a restart, finishes it.
    ///
    /// On any failure the engine rolls `txn` back before returning the error, as
    /// [`commit`](Self::commit) does. A refusal is an [`Error::Io`] whose kind says why, so a
    /// caller can map it to a SQLSTATE: [`std::io::ErrorKind::AlreadyExists`] for an identifier in
    /// use, [`std::io::ErrorKind::InvalidData`] for one too long,
    /// [`std::io::ErrorKind::Unsupported`] for a transaction that cannot be prepared (it changed
    /// the schema, or wrote a temporary table), [`std::io::ErrorKind::InvalidInput`] when prepared
    /// transactions are disabled, [`std::io::ErrorKind::QuotaExceeded`] when too many are waiting.
    /// The default reports that the engine cannot prepare.
    fn prepare_transaction(
        &self,
        txn: TxnId,
        gid: &str,
        owner: &str,
        database: &str,
    ) -> Result<()> {
        let _ = (txn, gid, owner, database);
        Err(unsupported("PREPARE TRANSACTION"))
    }

    /// Commit the prepared transaction named `gid`, making its writes visible and releasing its
    /// locks. With `owner` given, only a transaction prepared by that role is finished, checked
    /// atomically with the finish; `None` finishes it whoever prepared it (a superuser's call). An
    /// unknown `gid` is an error of kind [`std::io::ErrorKind::NotFound`], another owner's
    /// [`std::io::ErrorKind::PermissionDenied`]. The default reports that the engine cannot
    /// prepare.
    fn commit_prepared(&self, gid: &str, owner: Option<&str>) -> Result<()> {
        let _ = (gid, owner);
        Err(unsupported("COMMIT PREPARED"))
    }

    /// Roll back the prepared transaction named `gid`, discarding its writes and releasing its
    /// locks. `owner` and the errors are as for [`commit_prepared`](Self::commit_prepared). The
    /// default reports that the engine cannot prepare.
    fn rollback_prepared(&self, gid: &str, owner: Option<&str>) -> Result<()> {
        let _ = (gid, owner);
        Err(unsupported("ROLLBACK PREPARED"))
    }

    /// Every transaction prepared and not yet finished, oldest first. The default, for an engine
    /// that cannot prepare, is none.
    fn list_prepared(&self) -> Result<Vec<PreparedTransaction>> {
        Ok(Vec::new())
    }

    /// Fold the durable log into a checkpoint image and truncate it, so recovery replays only the
    /// records written since — the operator-triggered counterpart of the engine's own maintenance.
    ///
    /// The default reports an unsupported-operation error, so an engine with no durable log (and
    /// the SQL layer's in-memory test double) says honestly that it has nothing to checkpoint; the
    /// durable engine overrides it. It requires a quiesced engine and may fail (e.g. with a
    /// would-block error) when a transaction is active, so a caller must be prepared for a
    /// legitimate refusal. A prepared transaction (see
    /// [`prepare_transaction`](Self::prepare_transaction)) is not active in this sense.
    fn checkpoint(&self) -> Result<()> {
        Err(unsupported("checkpoint"))
    }

    /// How many pages `table`'s rows take right now, without its indexes, or `None` when the
    /// table does not exist, when the engine does not keep pages (the default), or when the
    /// engine gave up counting to let a checkpoint run. The count may be approximate for a table
    /// written while it is counted.
    fn table_page_count(&self, table: TableId) -> Result<Option<u64>> {
        let _ = table;
        Ok(None)
    }

    /// How many pages `index`'s entries take right now, or `None` when the index does not exist
    /// or keeps no pages (the default).
    fn index_page_count(&self, index: IndexId) -> Result<Option<u64>> {
        let _ = index;
        Ok(None)
    }

    /// Ask the next checkpoints to give back the disk space of dead pages: the next one writes
    /// every live page afresh, and the one after it removes what that rewrite replaced. Nothing
    /// is written by the call itself. The default does nothing, for an engine whose space on disk
    /// needs no such step.
    fn request_full_rewrite(&self) -> Result<()> {
        Ok(())
    }
}

/// The error returned by the default (unimplemented) treaty methods, e.g. an engine that does not
/// support sequences. Carries the operation name for diagnostics.
fn unsupported(op: &str) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("{op} is not implemented by this StorageEngine"),
    ))
}
