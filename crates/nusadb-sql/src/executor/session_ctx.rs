//! Per-statement session context for the niladic session functions
//! (`CURRENT_USER`, `SESSION_USER`) and `current_setting(name)`.
//!
//! Like the statement [`clock`](super::clock), the context is pinned once per top-level statement
//! in a thread-local and read by the evaluator for each row, so every occurrence in one statement
//! observes the same user and the same settings snapshot. (`nusadb-sql` is single-threaded per
//! statement — the wire layer dispatches each query on its own blocking task — so a thread-local is
//! the natural carrier and costs nothing on the hot path.)
//!
//! The context is pinned by [`Session::run_within_txn`](super::Session) from the session's current
//! user and its `SET`/`RESET` variable store. A unit test that evaluates an expression without
//! going through the session sees the defaults below ([`DEFAULT_USER`], no settings).

use std::cell::RefCell;
use std::collections::HashMap;

use crate::error::Error;

/// The database user reported by `CURRENT_USER`/`SESSION_USER` when no session has pinned one — the
/// implicit user a bare [`execute`](super::execute) call or a direct evaluator unit test runs as.
/// This is the bootstrap superuser; the wire server pins each connection's authenticated user via
/// [`execute_in_txn_as`](super::execute_in_txn_as).
pub(super) const DEFAULT_USER: &str = crate::BOOTSTRAP_SUPERUSER;

/// The default database name when no session has pinned one, reported by `CURRENT_DATABASE()`. The
/// physical cluster bootstraps this database on a fresh data dir; matches the drivers' default
/// `database` argument and [`nusadb_wire::cluster::DEFAULT_DATABASE`].
const DEFAULT_DATABASE: &str = "nusadb";

/// The default schema name when no session has pinned one, reported by `CURRENT_SCHEMA()`.
const DEFAULT_SCHEMA: &str = "public";

thread_local! {
    /// The current statement's session context, pinned by [`set_session_context`]. `None` before
    /// any statement has pinned one on this thread (e.g. a direct evaluator unit test).
    static SESSION_CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };

    /// The current statement's session time zone as seconds east of UTC, pinned together with the
    /// session context — and *also* by the analyzer (from [`Catalog::session_timezone`]
    /// (crate::Catalog::session_timezone)) so plan-time constant evaluation observes the same zone
    /// the executor will. `0` (UTC) before anything has pinned one on this thread.
    static STATEMENT_TZ_OFFSET: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// The sequence uses this statement has passed the access check for, so a call per row checks
    /// once. Cleared with the statement's context.
    static CHECKED_SEQUENCES: RefCell<CheckedSequences> = RefCell::default();
}

/// The access checks a statement has passed, per sequence: a bit for each use.
#[derive(Default)]
struct CheckedSequences {
    /// The statement's transaction: the record is for it alone.
    txn: Option<nusadb_core::TxnId>,
    uses: HashMap<String, u8>,
}

/// Whether the statement already passed the access check for the use `bit` of sequence `name`.
pub(super) fn sequence_checked(txn: nusadb_core::TxnId, name: &str, bit: u8) -> bool {
    CHECKED_SEQUENCES.with(|cell| {
        let checked = cell.borrow();
        checked.txn == Some(txn) && checked.uses.get(name).is_some_and(|uses| uses & bit != 0)
    })
}

/// Record that the statement passed the access check for the use `bit` of sequence `name`.
pub(super) fn note_sequence_checked(txn: nusadb_core::TxnId, name: &str, bit: u8) {
    CHECKED_SEQUENCES.with(|cell| {
        let mut checked = cell.borrow_mut();
        if checked.txn != Some(txn) {
            checked.txn = Some(txn);
            checked.uses.clear();
        }
        *checked.uses.entry(name.to_owned()).or_default() |= bit;
    });
}

/// A snapshot of the session state the niladic session functions read.
struct Context {
    /// The session user (`CURRENT_USER` / `SESSION_USER`).
    user: String,
    /// The session's `SET`/`RESET` variables, read by `current_setting(name)`.
    settings: HashMap<String, String>,
    /// The current database name, read by `CURRENT_DATABASE()`.
    database: String,
    /// The current schema name, read by `CURRENT_SCHEMA()`.
    schema: String,
    /// The session's temporary schema (`nusadb_temp_<id>`), if this is a real session; `None` for a
    /// bare execution path with no session identity. An unqualified name resolves here first, but it
    /// does *not* change [`schema`](Self::schema) (a non-temp `CREATE` still targets the search path).
    temp_schema: Option<String>,
}

/// Pin the session context for the statement about to run, replacing any prior snapshot. Called
/// once per top-level statement so all of its session functions agree.
pub(super) fn set_session_context(
    user: &str,
    settings: &HashMap<String, String>,
    database: &str,
    schema: &str,
    temp_schema: Option<&str>,
) {
    CHECKED_SEQUENCES.with(|cell| cell.borrow_mut().uses.clear());
    SESSION_CONTEXT.with(|cell| {
        *cell.borrow_mut() = Some(Context {
            user: user.to_owned(),
            settings: settings.clone(),
            database: database.to_owned(),
            schema: schema.to_owned(),
            temp_schema: temp_schema.map(ToOwned::to_owned),
        });
    });
    pin_statement_timezone(settings.get("timezone").map(String::as_str));
    super::clock::pin_transaction_start(
        settings
            .get(crate::TRANSACTION_START_SETTING)
            .and_then(|value| parse_transaction_start(value)),
    );
}

/// Stamp the start of an open transaction block into a settings snapshot.
///
/// The value goes under [`TRANSACTION_START_SETTING`](crate::TRANSACTION_START_SETTING); the key
/// is removed when the statement runs in autocommit (`None`).
///
/// A connection that keeps its own transaction state (the wire server) calls this for every
/// statement snapshot, so `NOW()` reports the time the block began in each of its statements.
#[allow(
    clippy::implicit_hasher,
    reason = "the wire server's per-connection GUC store is a default-hasher HashMap"
)]
pub fn stamp_transaction_start(
    settings: &mut HashMap<String, String>,
    open: Option<(nusadb_core::TxnId, i64)>,
) {
    match open {
        Some((txn, started)) => {
            settings.insert(
                crate::TRANSACTION_START_SETTING.to_owned(),
                format!("{}:{started}", txn.0),
            );
        },
        None => {
            settings.remove(crate::TRANSACTION_START_SETTING);
        },
    }
}

/// Read back a value written by [`stamp_transaction_start`].
fn parse_transaction_start(value: &str) -> Option<(nusadb_core::TxnId, i64)> {
    let (txn, started) = value.split_once(':')?;
    Some((nusadb_core::TxnId(txn.parse().ok()?), started.parse().ok()?))
}

/// Pin the statement's session time zone from the canonical `timezone` setting.
///
/// `None`, an unset variable, or an unparseable value all mean UTC. Called when the session
/// context is pinned and by the analyzer, so parse/plan-time evaluation and execution agree on
/// the zone.
pub fn pin_statement_timezone(setting: Option<&str>) {
    let offset = setting
        .and_then(crate::temporal::session_zone_offset)
        .unwrap_or(0);
    STATEMENT_TZ_OFFSET.with(|cell| cell.set(offset));
}

/// The pinned session time zone as seconds east of UTC (`0` when nothing has pinned one).
///
/// Read by every zone-dependent rendering/interpretation site: `timestamptz` text forms, its
/// wall-clock casts and field extraction, and the zone-local niladic time functions.
pub fn statement_tz_offset_secs() -> i64 {
    STATEMENT_TZ_OFFSET.with(std::cell::Cell::get)
}

/// The pinned session's canonical `timezone` setting, if one is set — what the default
/// [`Catalog::session_timezone`](crate::Catalog::session_timezone) reports for the embedded path.
pub(super) fn current_timezone_setting() -> Option<String> {
    SESSION_CONTEXT.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|ctx| ctx.settings.get("timezone").cloned())
    })
}

/// Pin just the session user (no session variables, defaults for database/schema), for an execution
/// path that has no `SET` store — a bare statement run as a user.
pub(super) fn set_session_user(user: &str) {
    set_session_context(
        user,
        &HashMap::new(),
        DEFAULT_DATABASE,
        DEFAULT_SCHEMA,
        None,
    );
}

/// Pin the session user **together with** an explicit `SET` store (defaults for database/schema), for
/// an execution path that carries its session variables across statements — the wire server, which
/// keeps a per-connection GUC map so `current_setting(name)` reflects an earlier `SET name = …`
/// The settings persist only for the duration of the statement, like every other pin.
pub(super) fn set_session_user_with_settings(
    engine: &dyn nusadb_core::StorageEngine,
    user: &str,
    settings: &HashMap<String, String>,
) {
    // Derive the current schema from `search_path` so `CURRENT_SCHEMA()` over the wire tracks
    // `SET search_path = …` instead of always reporting the default.
    let schema = crate::current_schema_for_search_path_for(
        settings.get("search_path").map(String::as_str),
        || super::function::role_schema(engine, user),
    );
    // The connection's database: the wire stamps it under a reserved key so `CURRENT_DATABASE()`
    // names the physical database this connection is bound to (not the hard-coded default).
    let database = settings
        .get(crate::CONNECTION_DATABASE_SETTING)
        .map_or(DEFAULT_DATABASE, String::as_str);
    // The connection's temporary schema, stamped by the wire under a reserved key, so an unqualified
    // name in a statement resolving through the pinned context sees this session's temp tables.
    let temp_schema = settings
        .get(crate::CONNECTION_TEMP_SCHEMA_SETTING)
        .map(String::as_str);
    set_session_context(user, settings, database, &schema, temp_schema);
}

/// The pinned session user, or [`DEFAULT_USER`] if nothing has been pinned on this thread.
pub(super) fn current_user() -> String {
    SESSION_CONTEXT.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or_else(|| DEFAULT_USER.to_owned(), |ctx| ctx.user.clone())
    })
}

/// Run `work` acting as `user`: `CURRENT_USER` reads `user`, and a sequence's privileges are checked
/// for it, as when a materialized view is refreshed or maintained on behalf of its owner.
/// `SESSION_USER` still reads the role the session logged in as. The statement's own user is back
/// afterwards, also when `work` unwinds.
pub(super) fn acting_as<R>(user: &str, work: impl FnOnce() -> R) -> R {
    /// What to put back: the statement's user (or no context at all), and the sequence checks the
    /// statement had passed as that user.
    struct Restore {
        user: Option<String>,
        checked: CheckedSequences,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            let user = self.user.take();
            SESSION_CONTEXT.with(|cell| {
                let mut context = cell.borrow_mut();
                match (context.as_mut(), user) {
                    (Some(ctx), Some(user)) => ctx.user = user,
                    (_, None) => *context = None,
                    (None, Some(_)) => {},
                }
            });
            let checked = std::mem::take(&mut self.checked);
            CHECKED_SEQUENCES.with(|cell| *cell.borrow_mut() = checked);
        }
    }
    let user_before = SESSION_CONTEXT.with(|cell| {
        let mut context = cell.borrow_mut();
        if let Some(ctx) = context.as_mut() {
            Some(std::mem::replace(&mut ctx.user, user.to_owned()))
        } else {
            *context = Some(Context {
                user: user.to_owned(),
                settings: HashMap::new(),
                database: DEFAULT_DATABASE.to_owned(),
                schema: DEFAULT_SCHEMA.to_owned(),
                temp_schema: None,
            });
            None
        }
    });
    let checked = CHECKED_SEQUENCES.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    let _restore = Restore {
        user: user_before,
        checked,
    };
    work()
}

/// The role the session logged in as: the one the wire stamped, else the pinned user (an execution
/// path with no login of its own runs as the user it was given).
pub(super) fn session_user() -> String {
    SESSION_CONTEXT
        .with(|cell| {
            cell.borrow().as_ref().and_then(|ctx| {
                ctx.settings
                    .get(crate::CONNECTION_SESSION_USER_SETTING)
                    .cloned()
            })
        })
        .unwrap_or_else(current_user)
}

/// The process id of the connection the pinned statement runs for, as the wire stamped it; `None`
/// for an execution path with no connection of its own.
pub(super) fn connection_pid() -> Option<u32> {
    SESSION_CONTEXT.with(|cell| {
        cell.borrow().as_ref().and_then(|ctx| {
            ctx.settings
                .get(crate::CONNECTION_PID_SETTING)
                .and_then(|pid| pid.parse().ok())
        })
    })
}

/// The pinned current database, or [`DEFAULT_DATABASE`] if nothing has been pinned.
pub(super) fn current_database() -> String {
    SESSION_CONTEXT.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or_else(|| DEFAULT_DATABASE.to_owned(), |ctx| ctx.database.clone())
    })
}

/// The pinned current schema, or [`DEFAULT_SCHEMA`] if nothing has been pinned.
pub(super) fn current_schema() -> String {
    SESSION_CONTEXT.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or_else(|| DEFAULT_SCHEMA.to_owned(), |ctx| ctx.schema.clone())
    })
}

/// The pinned session's temporary schema (`nusadb_temp_<id>`), or `None` if this execution path has
/// no session identity (a bare `execute` call or a direct evaluator unit test). Read by the default
/// [`Catalog::temp_schema`](crate::Catalog::temp_schema) so an unqualified name resolves temp-first.
pub(super) fn current_temp_schema() -> Option<String> {
    SESSION_CONTEXT.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|ctx| ctx.temp_schema.clone())
    })
}

/// The value of session setting `name`, or `None` if it is unset (or nothing has been pinned on
/// this thread). An explicit `SET` wins; otherwise a well-known read-only GUC falls back to its
/// honest built-in default (kept consistent with `SHOW name`). `current_setting(name)` maps `None`
/// to SQL `NULL`.
pub(super) fn setting(name: &str) -> Option<String> {
    // The server's own connection state is not a parameter a statement may read.
    if crate::is_reserved_setting(name) {
        return None;
    }
    // Parameter names are case-insensitive and stored folded, so fold the lookup too — only when
    // it would change anything, to keep the common all-lower-case call allocation-free.
    let folded;
    let name = if name.bytes().any(|b| b.is_ascii_uppercase()) {
        folded = name.to_ascii_lowercase();
        folded.as_str()
    } else {
        name
    };
    SESSION_CONTEXT
        .with(|cell| {
            cell.borrow()
                .as_ref()
                .and_then(|ctx| ctx.settings.get(name).cloned())
        })
        .or_else(|| builtin_guc_static_default(name).map(ToOwned::to_owned))
}

/// The server version as one number: major times 10000, plus minor times 100, plus patch, so
/// `0.1.0` is `100`. A pre-release suffix (`-beta.25`) is left out.
static SERVER_VERSION_NUM: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let core = crate::VERSION.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    let (major, minor, patch) = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    (major * 10_000 + minor * 100 + patch).to_string()
});

/// Every built-in parameter `SHOW ALL` lists: the name it is shown under, and what it does.
pub(super) const BUILT_IN_PARAMETERS: &[(&str, &str)] = &[
    (
        "application_name",
        "The name the application gives itself; stored and shown, not read by the engine.",
    ),
    (
        "client_encoding",
        "The client's character set; always UTF8.",
    ),
    (
        "client_min_messages",
        "The least severe message sent to the client.",
    ),
    ("DateStyle", "The date output style; always ISO, MDY."),
    (
        "default_transaction_isolation",
        "The isolation level of each new transaction.",
    ),
    (
        "default_transaction_read_only",
        "Whether each new transaction is read-only.",
    ),
    (
        "hnsw_ef_search",
        "The candidate list size of a vector index search.",
    ),
    (
        "integer_datetimes",
        "Whether date and time values are kept as integers.",
    ),
    (
        "max_autocommit_retries",
        "How many times a statement outside a transaction is run again after a write conflict.",
    ),
    (
        "search_path",
        "The schemas searched, in order, for a name given without one.",
    ),
    ("server_encoding", "The database character set."),
    ("server_version", "The server version."),
    ("server_version_num", "The server version as a number."),
    (
        "standard_conforming_strings",
        "Whether a backslash in an ordinary string literal is kept as written.",
    ),
    (
        "statement_timeout",
        "The longest a statement may run, in milliseconds; 0 for no limit.",
    ),
    ("TimeZone", "The session time zone."),
    (
        "transaction_isolation",
        "The isolation level of the current transaction.",
    ),
    (
        "transaction_read_only",
        "Whether the current transaction is read-only.",
    ),
    (
        "work_mem",
        "The memory a sort, aggregate or join stage may use before it spills to disk.",
    ),
];

/// Built-in default for a well-known read-only/session GUC whose value is a fixed constant (so it can
/// be shared by both `SHOW name` and `current_setting(name)` without a session handle). `server_version`
/// reports NusaDB's own version — the wire protocol is the Nusa protocol, so the honest engine version
/// is the right answer. `transaction_isolation` is *not* here: it depends on the session's current
/// level, so `SHOW` resolves it separately. Returns `None` for an unknown variable.
pub(super) fn builtin_guc_static_default(name: &str) -> Option<&'static str> {
    Some(match name {
        "server_version" => crate::VERSION,
        "server_version_num" => SERVER_VERSION_NUM.as_str(),
        "application_name" => "",
        // The floor of a vector index search's candidate list, which a query widens to its `LIMIT`.
        "hnsw_ef_search" => "64",
        "server_encoding" | "client_encoding" => "UTF8",
        "standard_conforming_strings" | "integer_datetimes" => "on",
        "datestyle" => "ISO, MDY",
        "timezone" => "UTC",
        // The engine sends no sub-error messages at all, so every threshold is trivially honoured;
        // the parameter exists for client tooling that sets it, reporting the standard default.
        "client_min_messages" => "notice",
        // Reported for `SHOW search_path` when the session has not `SET` it — the standard default.
        // A `$user` schema does not exist here, so name resolution simply falls through to `public`
        // (its effective behavior), while the reported value matches the reference engine.
        "search_path" => "\"$user\", public",
        "default_transaction_read_only" | "transaction_read_only" => "off",
        _ => return None,
    })
}

/// Read the value of a boolean parameter as `on` or `off`: `on`, `off`, `true`, `false`, `yes`,
/// `no`, `1` and `0`, and any unambiguous prefix of the words, in any case.
///
/// # Errors
/// `22023` for any other value.
pub fn canonicalize_bool_setting(name: &str, value: &str) -> Result<&'static str, Error> {
    let folded = value.trim().to_ascii_lowercase();
    let is_prefix_of = |word: &str, min: usize| folded.len() >= min && word.starts_with(&folded);
    if folded == "1" || is_prefix_of("true", 1) || is_prefix_of("yes", 1) || folded == "on" {
        return Ok("on");
    }
    if folded == "0" || is_prefix_of("false", 1) || is_prefix_of("no", 1) || is_prefix_of("off", 2)
    {
        return Ok("off");
    }
    Err(Error::Coded {
        message: format!("parameter \"{name}\" requires a Boolean value"),
        sqlstate: "22023", // invalid_parameter_value
    })
}

/// Check that `SHOW name` names a configuration parameter.
///
/// That is one the session has set (an application's own `myapp.x` included), or one this engine
/// knows, which may also be one a session cannot change (`server_version`).
///
/// # Errors
/// [`Error::Coded`] `42704` for any other name, as `SET` and `RESET` give.
pub fn check_showable_parameter(name: &str, set_in_session: bool) -> Result<(), Error> {
    // An application's own parameter is known once the session has set it; a built-in one always.
    let built_in = !name.contains('.')
        && match check_settable_parameter(name) {
            Ok(()) => true,
            Err(Error::Coded { sqlstate, .. }) => sqlstate == "55P02",
            Err(_) => false,
        };
    if set_in_session || built_in {
        return Ok(());
    }
    Err(Error::Coded {
        message: format!("unrecognized configuration parameter \"{name}\""),
        sqlstate: "42704", // undefined_object
    })
}

/// Check that `name` is a configuration parameter a session may `SET`.
///
/// A parameter this engine does not read cannot be honoured, so accepting one would store a value
/// that never takes effect — the trap that makes `SET ef_search = 100` look like it tuned the beam
/// width whose real name is `hnsw_ef_search`. A parameter carrying a dot is an application's own
/// (`myapp.tenant`); that class prefix is exactly what separates it from a misspelled built-in, so
/// it needs no fixed list. Names are matched case-insensitively, since a quoted `"TimeZone"` keeps
/// its case but denotes the same parameter.
///
/// Both the embedded session and the wire server call this, so the two cannot drift apart.
///
/// # Errors
/// [`Error::Coded`] `55P02` for a parameter that describes the server rather than the session, and
/// `42704` for one this engine does not recognize.
pub fn check_settable_parameter(name: &str) -> Result<(), Error> {
    let folded = name.to_ascii_lowercase();
    if matches!(
        folded.as_str(),
        "server_version" | "server_version_num" | "server_encoding" | "integer_datetimes"
    ) {
        return Err(Error::Coded {
            message: format!("parameter \"{name}\" cannot be changed"),
            sqlstate: "55P02", // cant_change_runtime_param
        });
    }
    let recognized = folded.contains('.')
        || matches!(
            folded.as_str(),
            // Parameters the engine reads.
            "search_path"
                | "work_mem"
                | "statement_timeout"
                | "hnsw_ef_search"
                | crate::retry::MAX_AUTOCOMMIT_RETRIES
                // Reported parameters a session may still set.
                | "application_name"
                | "client_encoding"
                | "client_min_messages"
                | "standard_conforming_strings"
                | "datestyle"
                | "timezone"
                | "transaction_isolation"
                | "default_transaction_isolation"
                | "transaction_read_only"
                | "default_transaction_read_only"
        );
    if recognized {
        return Ok(());
    }
    Err(Error::Coded {
        message: format!(
            "unrecognized configuration parameter \"{name}\" — an application's own parameter \
             must carry a class prefix, as in \"myapp.{folded}\""
        ),
        sqlstate: "42704", // undefined_object
    })
}
