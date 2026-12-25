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

/// The names of the parameters the running statement's session has set, folded to lower case.
pub(super) fn set_parameter_names() -> Vec<String> {
    SESSION_CONTEXT.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|ctx| {
                ctx.settings
                    .keys()
                    .filter(|name| !crate::is_reserved_setting(name))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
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

/// `current_setting(name [, missing_ok])`: the value of parameter `name` as `SHOW name` reports it.
/// A parameter that is neither one this engine knows nor one the session set is an error, or with
/// `missing_ok` a `None` (SQL `NULL`).
///
/// # Errors
/// `42704` for an unrecognized parameter without `missing_ok`.
pub(super) fn current_setting_value(name: &str, missing_ok: bool) -> Result<Option<String>, Error> {
    if !crate::is_reserved_setting(name) {
        // The defaults `SHOW` computes (such as `work_mem` from the server's budget) are read here
        // rather than in `setting`, which the executor's own budget lookups go through.
        if let Some(value) =
            setting(name).or_else(|| super::reported_default(&name.to_ascii_lowercase()))
        {
            return Ok(Some(value));
        }
        // A built-in parameter with no value to report reads as empty, as `SHOW` gives it.
        if check_showable_parameter(&name.to_ascii_lowercase(), false).is_ok() {
            return Ok(Some(String::new()));
        }
    }
    if missing_ok {
        return Ok(None);
    }
    Err(Error::Coded {
        message: format!(
            "unrecognized configuration parameter \"{}\"",
            name.escape_default()
        ),
        sqlstate: "42704", // undefined_object
    })
}

/// A parameter a running statement set with `set_config`, for the session to keep once the
/// statement succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionWrite {
    /// The parameter's name, folded to lower case.
    pub name: String,
    /// Its new value, or `None` to reset it.
    pub value: Option<String>,
    /// Whether it lasts only to the end of the transaction (`is_local`).
    pub local: bool,
}

thread_local! {
    /// The parameters the running statement set with `set_config`, in order.
    static SESSION_WRITES: RefCell<Vec<SessionWrite>> = const { RefCell::new(Vec::new()) };
}

/// Take the parameters the last statement on this thread set with `set_config`, leaving none.
///
/// The caller applies them to the session when the statement succeeded and drops them when it
/// failed; one that runs a statement takes them first too, so a write never outlives its statement.
#[must_use]
pub fn take_session_writes() -> Vec<SessionWrite> {
    SESSION_WRITES.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
}

/// The value a parameter the session had not set takes when it is reset.
///
/// So also when a transaction that set it ends without keeping it: an application's own parameter
/// (a name with a dot) stays defined with an empty value, a built-in one goes back to its default
/// (`None`).
#[must_use]
pub fn unset_parameter_value(name: &str) -> Option<String> {
    name.contains('.').then(String::new)
}

/// `set_config(name, value, is_local)`: check and record the change for the session to apply
/// when the statement succeeds, make it visible to the rest of the statement, and return the
/// parameter's new value as `SHOW` would report it. A `NULL` value resets the parameter.
///
/// # Errors
/// What `SET` gives for the same name and value (`42704`, `55P02`, `22023`, `0A000`), and `0A000`
/// for a parameter `SET` changes through its own statement (the transaction's isolation level and
/// access mode).
pub(super) fn set_config(name: &str, value: Option<&str>, local: bool) -> Result<String, Error> {
    if is_server_kept_setting(name) {
        return Err(Error::Coded {
            message: format!("parameter \"{}\" cannot be changed", name.escape_default()),
            sqlstate: "55P02", // cant_change_runtime_param
        });
    }
    check_settable_parameter(name)?;
    let name = name.to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "transaction_isolation" | "transaction_read_only"
    ) {
        return Err(Error::Unsupported(format!(
            "set_config of \"{name}\"; use SET TRANSACTION"
        )));
    }
    let value = value
        .map(|v| canonical_setting_value(&name, v))
        .transpose()?;
    let stored = value.clone().or_else(|| unset_parameter_value(&name));
    SESSION_CONTEXT.with(|cell| {
        if let Some(ctx) = cell.borrow_mut().as_mut() {
            match &stored {
                Some(v) => {
                    ctx.settings.insert(name.clone(), v.clone());
                },
                None => {
                    ctx.settings.remove(&name);
                },
            }
        }
    });
    let shown = stored
        .or_else(|| super::reported_default(&name))
        .unwrap_or_default();
    SESSION_WRITES.with(|cell| {
        cell.borrow_mut().push(SessionWrite { name, value, local });
    });
    Ok(shown)
}

/// The setting the server keeps the role a session switched to with `SET ROLE` under. Written only
/// by the server; neither `SET` nor `set_config` may change it.
const ASSUMED_ROLE_SETTING: &str = "nusadb.assumed_role";

/// Whether `name` is a setting the server keeps for itself rather than a parameter of the session:
/// `SHOW ALL` and `nusadb_settings` leave it out.
pub(super) fn is_server_kept_setting(name: &str) -> bool {
    crate::is_reserved_setting(name) || name.eq_ignore_ascii_case(ASSUMED_ROLE_SETTING)
}

/// Check `value` for parameter `name` (folded to lower case) and return the form to store, which
/// `SHOW` then reports: what `SET name = value` and `set_config(name, value, ...)` both store.
///
/// # Errors
/// `22023` for a value the parameter does not take, and `0A000` for one it names but this engine
/// does not carry out.
pub fn canonical_setting_value(name: &str, value: &str) -> Result<String, Error> {
    let invalid = |expected: &str| Error::Coded {
        message: format!("invalid value for parameter \"{name}\": {value:?} ({expected})"),
        sqlstate: "22023", // invalid_parameter_value
    };
    let duration = "an integer with an optional us, ms, s, min, h or d unit; a bare integer is \
                    milliseconds and 0 is no limit";
    Ok(match name {
        "timezone" => super::canonicalize_timezone_setting(value)?,
        "client_min_messages" => super::canonicalize_client_min_messages(value)?,
        "default_transaction_read_only" => canonicalize_bool_setting(name, value)?.to_owned(),
        "default_transaction_isolation" => {
            let level = value.trim().to_ascii_lowercase();
            if !matches!(
                level.as_str(),
                "read uncommitted" | "read committed" | "repeatable read" | "serializable"
            ) {
                return Err(Error::Coded {
                    message: format!(
                        "invalid value for parameter \"default_transaction_isolation\": {value:?}"
                    ),
                    sqlstate: "22023", // invalid_parameter_value
                });
            }
            value.to_owned()
        },
        "work_mem" if super::ops::parse_work_mem(value).is_none() => {
            return Err(invalid(
                "an integer with an optional kB, MB, GB or TB unit; a bare integer is kilobytes \
                 and 0 is no limit",
            ));
        },
        "statement_timeout" | "lock_timeout" | "idle_in_transaction_session_timeout"
            if crate::cancel::parse_statement_timeout(value).is_none() =>
        {
            return Err(invalid(duration));
        },
        crate::retry::MAX_AUTOCOMMIT_RETRIES
            if crate::retry::parse_max_autocommit_retries(value).is_none() =>
        {
            return Err(invalid(
                "a non-negative integer; 0 reports the first conflict instead of retrying",
            ));
        },
        "extra_float_digits" => {
            let digits = value.trim().parse::<i64>().map_err(|_| Error::Coded {
                message: format!("invalid value for parameter \"{name}\": {value:?}"),
                sqlstate: "22023", // invalid_parameter_value
            })?;
            if !(-15..=3).contains(&digits) {
                return Err(Error::Coded {
                    message: format!(
                        "{digits} is outside the valid range for parameter \"{name}\" (-15 .. 3)"
                    ),
                    sqlstate: "22023", // invalid_parameter_value
                });
            }
            // Every value from 1 up gives the shortest text that reads back as the same number,
            // which is how this engine writes a double precision value; fewer digits are not
            // carried out.
            if digits < 1 {
                return Err(Error::Unsupported(format!(
                    "extra_float_digits {digits}: a double precision value is always written in \
                     the shortest form that reads back exactly (values 1 to 3)"
                )));
            }
            digits.to_string()
        },
        "intervalstyle" => fixed_setting_value(
            name,
            value,
            "nusadb",
            &["sql_standard", "iso_8601"],
            "an interval is always written as years, months and days in words, then a clock \
             time, as in 1 year 2 mons 3 days 04:05:06",
        )?,
        "bytea_output" => fixed_setting_value(
            name,
            value,
            "hex",
            &["escape"],
            "a bytea value is always written in hex, as in \\x0aff",
        )?,
        "standard_conforming_strings" => {
            if canonicalize_bool_setting(name, value)? == "off" {
                return Err(Error::Unsupported(
                    "standard_conforming_strings off: a backslash in an ordinary string literal \
                     is always kept as written; on is the only value"
                        .to_owned(),
                ));
            }
            "on".to_owned()
        },
        "client_encoding" => client_encoding_value(value)?,
        "datestyle" => date_style_value(value)?,
        _ => value.to_owned(),
    })
}

/// The value to store for a parameter whose behaviour is fixed at `fixed`: that value, in any
/// case. One of the parameter's `other` values, which this engine does not carry out, is `0A000`
/// saying `why`; anything else is `22023`.
fn fixed_setting_value(
    name: &str,
    value: &str,
    fixed: &str,
    other: &[&str],
    why: &str,
) -> Result<String, Error> {
    let folded = value.trim().to_ascii_lowercase();
    if folded == fixed {
        return Ok(fixed.to_owned());
    }
    if other.contains(&folded.as_str()) {
        return Err(Error::Unsupported(format!(
            "{name} {folded}: {why}; {fixed} is the only value"
        )));
    }
    Err(Error::Coded {
        message: format!(
            "invalid value for parameter \"{name}\": {value:?} ({fixed} is the only value: {why})"
        ),
        sqlstate: "22023", // invalid_parameter_value
    })
}

/// The encodings the reference names that this engine does not carry out: a client is sent and
/// must send UTF-8.
const OTHER_ENCODINGS: &[&str] = &[
    "sql_ascii",
    "latin1",
    "latin2",
    "latin3",
    "latin4",
    "latin5",
    "latin6",
    "latin7",
    "latin8",
    "latin9",
    "latin10",
    "iso_8859_5",
    "iso_8859_6",
    "iso_8859_7",
    "iso_8859_8",
    "win866",
    "win874",
    "win1250",
    "win1251",
    "win1252",
    "win1253",
    "win1254",
    "win1255",
    "win1256",
    "win1257",
    "win1258",
    "koi8r",
    "koi8u",
    "euc_jp",
    "euc_cn",
    "euc_kr",
    "euc_tw",
    "euc_jis_2004",
    "sjis",
    "shift_jis_2004",
    "big5",
    "gbk",
    "gb18030",
    "uhc",
    "johab",
    "mule_internal",
];

/// The value to store for `client_encoding`: `UTF8` for any spelling of UTF-8. Another encoding
/// is `0A000`, as the engine sends and reads UTF-8 only; a name that is no encoding is `22023`.
fn client_encoding_value(value: &str) -> Result<String, Error> {
    let folded = value.trim().to_ascii_lowercase().replace('-', "");
    if matches!(folded.as_str(), "utf8" | "unicode") {
        return Ok("UTF8".to_owned());
    }
    let why = "a client is always sent and must send UTF-8; UTF8 is the only value";
    if OTHER_ENCODINGS.contains(&folded.as_str()) {
        return Err(Error::Unsupported(format!(
            "client_encoding {}: {why}",
            value.trim()
        )));
    }
    Err(Error::Coded {
        message: format!("invalid value for parameter \"client_encoding\": {value:?} ({why})"),
        sqlstate: "22023", // invalid_parameter_value
    })
}

/// The value to store for `DateStyle`: `ISO, MDY` for any list of `ISO` and `MDY` (or its other
/// names `US` and `NonEuropean`). Another output style or field order is `0A000`, as a date is
/// always written as ISO and read month first; a word that is neither is `22023`.
fn date_style_value(value: &str) -> Result<String, Error> {
    let why = "a date is always written in ISO form and an ambiguous one read month first; \
               ISO, MDY is the only value";
    let mut other = None;
    for part in value.split(',') {
        let folded = part.trim().to_ascii_lowercase();
        match folded.as_str() {
            "iso" | "mdy" | "us" | "noneuropean" => {},
            "sql" | "german" | "dmy" | "ymd" | "euro" | "european" => {
                other.get_or_insert_with(|| part.trim().to_owned());
            },
            _ => {
                return Err(Error::Coded {
                    message: format!(
                        "invalid value for parameter \"datestyle\": {value:?} ({why})"
                    ),
                    sqlstate: "22023", // invalid_parameter_value
                });
            },
        }
    }
    other.map_or_else(
        || Ok("ISO, MDY".to_owned()),
        |word| Err(Error::Unsupported(format!("DateStyle {word}: {why}"))),
    )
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
    ("bytea_output", "How a bytea value is written; always hex."),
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
        "extra_float_digits",
        "Digits added to a double precision value's text; any value from 1 to 3 gives the \
         shortest exact form, which is the only one written.",
    ),
    (
        "hnsw_ef_search",
        "The candidate list size of a vector index search.",
    ),
    (
        "idle_in_transaction_session_timeout",
        "The longest a session may wait inside a transaction block before it is ended; 0 for no \
         limit.",
    ),
    (
        "integer_datetimes",
        "Whether date and time values are kept as integers.",
    ),
    (
        "IntervalStyle",
        "How an interval value is written; always nusadb: years, months and days in words, then a \
         clock time, as in 1 year 2 mons 3 days 04:05:06.",
    ),
    (
        "lock_timeout",
        "Accepted for compatibility: a lock is never waited for, a conflicting write fails at once.",
    ),
    (
        "max_autocommit_retries",
        "How many times a statement outside a transaction is run again after a write conflict.",
    ),
    (
        "max_identifier_length",
        "The longest name CREATE INDEX makes up for an index, in bytes; a key or constraint \
         name the engine makes up, and a name a statement gives, are not shortened.",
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
        // Locks never wait (a conflicting write fails at once), so no lock wait is ever bounded.
        "lock_timeout" | "idle_in_transaction_session_timeout" => "0",
        "extra_float_digits" => "1",
        "intervalstyle" => "nusadb",
        "bytea_output" => "hex",
        "max_identifier_length" => "63",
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
        "server_version"
            | "server_version_num"
            | "server_encoding"
            | "integer_datetimes"
            | "max_identifier_length"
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
                | "lock_timeout"
                | "idle_in_transaction_session_timeout"
                | "extra_float_digits"
                | "intervalstyle"
                | "bytea_output"
        );
    if recognized {
        return Ok(());
    }
    Err(Error::Coded {
        message: format!(
            "unrecognized configuration parameter \"{name}\" (an application's own parameter \
             must carry a class prefix, as in \"myapp.{folded}\")"
        ),
        sqlstate: "42704", // undefined_object
    })
}
