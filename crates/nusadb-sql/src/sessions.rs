//! The server's live sessions and the `nusadb_sessions` system view.
//!
//! The wire server registers each connection here once it has authenticated and resolved its
//! database, and keeps the entry's activity current: what the session runs, since when, and the
//! transaction it holds open. The registry is process-global, as the cancel keys are; each entry
//! names the server it belongs to, so a session only ever lists the sessions of its own server.
//!
//! What a session may read of it:
//!
//! | Session | Rows of `nusadb_sessions` |
//! | --- | --- |
//! | a superuser | every session of the server, in every database |
//! | any other role | the sessions of its own database whose role it holds the privileges of: its own login and the roles it inherits |
//!
//! A session's role is the role it logged in as, which `SET ROLE` does not change.
//!
//! [`cancel_statement`] asks a session to stop the statement it runs (`nusadb_cancel_session`):
//! a superuser may cancel any session of its server; any other role a session of its own
//! database whose role it holds the privileges of, never a superuser's session.
//! [`terminate_session`] ends a session (`nusadb_terminate_session`) under the same rule.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::analyzer::Catalog;
use crate::ast;
use crate::error::Error;

/// The system view listing the server's sessions.
pub const SESSIONS_VIEW: &str = "nusadb_sessions";

/// The view's columns, in order.
pub const SESSIONS_COLUMNS: [&str; 9] = [
    "pid",
    "user_name",
    "database",
    "client_addr",
    "backend_start",
    "xact_start",
    "query_start",
    "state",
    "query",
];

/// The longest statement text kept for a session, in bytes; a longer text is cut at the last
/// character that fits.
pub const MAX_QUERY_BYTES: usize = 1024;

/// What a session is doing, as the view's `state` column names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Running a statement.
    Active,
    /// Waiting for the client, with no transaction block open.
    Idle,
    /// Waiting for the client inside a transaction block.
    IdleInTransaction,
    /// Waiting for the client inside a transaction block that failed and waits for its rollback.
    IdleInFailedTransaction,
}

impl SessionState {
    /// The text the view shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::IdleInTransaction => "idle in transaction",
            Self::IdleInFailedTransaction => "idle in transaction (aborted)",
        }
    }
}

/// Who a new session is, as the wire server registers it.
#[derive(Debug, Clone)]
pub struct SessionStart {
    /// The connection's process id (the one its cancel key carries).
    pub pid: u32,
    /// The server the connection belongs to: any value that is the same for every connection of
    /// one server and differs between servers living in one process.
    pub server: usize,
    /// The role the connection logged in as.
    pub user: String,
    /// The database the connection is bound to.
    pub database: String,
    /// The client's address and port, when the connection came over the network.
    pub client_addr: Option<String>,
    /// The flag that stops the statement the connection runs: the one its cancel key trips.
    pub cancel: crate::cancel::CancelToken,
    /// What ends the connection: it makes the connection close with `57P01` at once if it waits
    /// for its client, else as soon as its statement stops, and, when asked to, stops that
    /// statement as [`cancel`](Self::cancel) does.
    pub terminate: TerminateHook,
}

/// Ends one connection (see [`SessionStart::terminate`]).
///
/// The server that owns the connection provides it. Calling it more than once is the same as
/// calling it once, except that a call asking to stop the running statement stops it.
#[derive(Clone)]
pub struct TerminateHook(Arc<dyn Fn(bool) + Send + Sync>);

impl TerminateHook {
    /// A hook that runs `end`, which is told whether to stop the statement the connection runs.
    pub fn new(end: impl Fn(bool) + Send + Sync + 'static) -> Self {
        Self(Arc::new(end))
    }

    /// End the connection; `stop_statement` also stops the statement it runs.
    pub fn terminate(&self, stop_statement: bool) {
        (self.0)(stop_statement);
    }
}

impl std::fmt::Debug for TerminateHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TerminateHook")
    }
}

impl Default for TerminateHook {
    /// A hook that does nothing, for a session with no connection to end.
    fn default() -> Self {
        Self::new(|_| {})
    }
}

/// What a session last did, behind its own lock.
#[derive(Debug)]
struct Activity {
    state: SessionState,
    query: String,
    query_start: Option<i64>,
    xact_start: Option<i64>,
}

/// One registered session.
#[derive(Debug)]
struct Slot {
    start: SessionStart,
    backend_start: i64,
    activity: Mutex<Activity>,
}

type Registry = HashMap<u32, Arc<Slot>>;

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

/// Run `f` over the registry, recovering from a poisoned lock: a panic elsewhere must not hide
/// every session from every other one.
fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    let mutex = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
    f(&mut guard)
}

/// Microseconds since the Unix epoch, now.
fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_micros()).ok())
        .unwrap_or(0)
}

/// Register a session; it stays listed until the returned handle drops.
#[must_use]
pub fn register(start: SessionStart) -> SessionHandle {
    let now = now_micros();
    let slot = Arc::new(Slot {
        start,
        backend_start: now,
        activity: Mutex::new(Activity {
            state: SessionState::Idle,
            query: String::new(),
            query_start: None,
            xact_start: None,
        }),
    });
    with_registry(|map| map.insert(slot.start.pid, Arc::clone(&slot)));
    SessionHandle { slot }
}

/// A registered session, through which the wire server reports what it does. Dropping it removes
/// the session from the registry.
#[derive(Debug)]
pub struct SessionHandle {
    slot: Arc<Slot>,
}

impl SessionHandle {
    /// The session starts running `sql`. `block_start` is the start of the transaction block the
    /// session has open, if any (microseconds since the Unix epoch); without one the statement's
    /// own transaction starts now.
    pub fn statement_started(&self, sql: &str, block_start: Option<i64>) {
        let now = now_micros();
        let mut activity = self
            .slot
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        activity.state = SessionState::Active;
        activity.query.clear();
        activity.query.push_str(clip(sql));
        activity.query_start = Some(now);
        activity.xact_start = Some(block_start.unwrap_or(now));
    }

    /// The session waits for its client in `state`, with the transaction block that began at
    /// `block_start` open, if any.
    pub fn waiting(&self, state: SessionState, block_start: Option<i64>) {
        let mut activity = self
            .slot
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        activity.state = state;
        activity.xact_start = block_start;
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        with_registry(|map| {
            if map
                .get(&self.slot.start.pid)
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.slot))
            {
                map.remove(&self.slot.start.pid);
            }
        });
    }
}

/// The longest prefix of `sql` that fits [`MAX_QUERY_BYTES`] and ends on a character boundary.
fn clip(sql: &str) -> &str {
    if sql.len() <= MAX_QUERY_BYTES {
        return sql;
    }
    let mut end = MAX_QUERY_BYTES;
    while !sql.is_char_boundary(end) {
        end -= 1;
    }
    &sql[..end]
}

/// One row of [`SESSIONS_VIEW`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    /// The session's process id.
    pub pid: u32,
    /// The role the session logged in as.
    pub user: String,
    /// The database the session is bound to.
    pub database: String,
    /// The client's address and port, when it came over the network.
    pub client_addr: Option<String>,
    /// When the session connected (microseconds since the Unix epoch).
    pub backend_start: i64,
    /// When the transaction the session holds open began.
    pub xact_start: Option<i64>,
    /// When the session's last statement started.
    pub query_start: Option<i64>,
    /// What the session is doing.
    pub state: SessionState,
    /// The text of the session's last statement.
    pub query: String,
}

impl SessionRow {
    fn of(slot: &Slot) -> Self {
        let activity = slot.activity.lock().unwrap_or_else(PoisonError::into_inner);
        Self {
            pid: slot.start.pid,
            user: slot.start.user.clone(),
            database: slot.start.database.clone(),
            client_addr: slot.start.client_addr.clone(),
            backend_start: slot.backend_start,
            xact_start: activity.xact_start,
            query_start: activity.query_start,
            state: activity.state,
            query: activity.query.clone(),
        }
    }
}

/// The sessions the session `own_pid`, acting as `session`, may list, sorted by pid.
///
/// A superuser lists every session of its server; any other role the sessions of its own database
/// whose role it holds the privileges of. Nothing when `own_pid` is not a registered session.
#[must_use]
pub fn visible_rows(
    own_pid: Option<u32>,
    session: &crate::rbac::ResolvedSession,
) -> Vec<SessionRow> {
    let Some(own_pid) = own_pid else {
        return Vec::new();
    };
    let slots: Vec<Arc<Slot>> = with_registry(|map| {
        let Some(own) = map.get(&own_pid) else {
            return Vec::new();
        };
        let (server, database) = (own.start.server, own.start.database.clone());
        map.values()
            .filter(|slot| slot.start.server == server)
            .filter(|slot| {
                session.is_superuser()
                    || (slot.start.database == database && session.owns(&slot.start.user))
            })
            .map(Arc::clone)
            .collect()
    });
    let mut rows: Vec<SessionRow> = slots.iter().map(|slot| SessionRow::of(slot)).collect();
    rows.sort_by_key(|row| row.pid);
    rows
}

/// What a request to cancel a session's statement found (see [`cancel_statement`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// No session the caller may reach has the pid: none of its server has it, or (for a caller
    /// that is not a superuser) the session is in another database.
    NotFound,
    /// The session was asked to stop its statement. A session that is waiting for its client has
    /// none, and starts its next statement unaffected.
    Signalled,
    /// The pid is the caller's own session, whose running statement is the caller's.
    Own,
}

/// Ask the session `pid` to stop the statement it runs, for the session `own_pid` acting as
/// `caller`. `role_is_superuser` tells whether a role of the caller's database is a superuser.
///
/// A superuser may cancel any session of its server. Any other role only a session of its own
/// database whose role is not a superuser and whose privileges it holds (itself or a role it
/// inherits); a session of another database is not found for it.
///
/// # Errors
/// `42501` when the caller may not cancel the session: its role is a superuser's, or the caller
/// does not hold its privileges. A failure resolving the session's role.
pub fn cancel_statement(
    own_pid: Option<u32>,
    pid: i64,
    caller: &crate::rbac::ResolvedSession,
    role_is_superuser: impl FnOnce(&str) -> Result<bool, Error>,
) -> Result<CancelOutcome, Error> {
    let Some((own_pid, pid, target)) = reachable(
        own_pid,
        pid,
        caller,
        role_is_superuser,
        ("cancel the statement of", "cancel"),
    )?
    else {
        return Ok(CancelOutcome::NotFound);
    };
    if pid == own_pid {
        return Ok(CancelOutcome::Own);
    }
    target
        .start
        .cancel
        .store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(CancelOutcome::Signalled)
}

/// End the session `pid`, for the session `own_pid` acting as `caller`.
///
/// The rule is that of [`cancel_statement`]; the answer is whether the session was found and told
/// to end. The caller's own session is ended too, after the statement that asked returns: that
/// statement is not stopped.
///
/// # Errors
/// `42501` when the caller may not end the session: its role is a superuser's, or the caller does
/// not hold its privileges. A failure resolving the session's role.
pub fn terminate_session(
    own_pid: Option<u32>,
    pid: i64,
    caller: &crate::rbac::ResolvedSession,
    role_is_superuser: impl FnOnce(&str) -> Result<bool, Error>,
) -> Result<bool, Error> {
    let Some((own, target_pid, target)) = reachable(
        own_pid,
        pid,
        caller,
        role_is_superuser,
        ("terminate", "terminate"),
    )?
    else {
        return Ok(false);
    };
    target.start.terminate.terminate(target_pid != own);
    Ok(true)
}

/// The session `pid` as the session `own_pid` acting as `caller` may signal it, with both pids:
/// `None` when no session it may reach has the pid. `action` names what the caller asks, for a
/// refusal: before a session (`cancel the statement of`) and before `it` (`cancel`).
///
/// # Errors
/// `42501` when the caller is not a superuser and the session's role is a superuser's, or the
/// caller does not hold its privileges. A failure resolving the session's role.
fn reachable(
    own_pid: Option<u32>,
    pid: i64,
    caller: &crate::rbac::ResolvedSession,
    role_is_superuser: impl FnOnce(&str) -> Result<bool, Error>,
    (action, verb): (&str, &str),
) -> Result<Option<(u32, u32, Arc<Slot>)>, Error> {
    let (Some(own_pid), Ok(pid)) = (own_pid, u32::try_from(pid)) else {
        return Ok(None);
    };
    let (own, target) = with_registry(|map| (map.get(&own_pid).cloned(), map.get(&pid).cloned()));
    let (Some(own), Some(target)) = (own, target) else {
        return Ok(None);
    };
    if target.start.server != own.start.server {
        return Ok(None);
    }
    if !caller.is_superuser() {
        if target.start.database != own.start.database {
            return Ok(None);
        }
        if role_is_superuser(&target.start.user)? {
            return Err(Error::Coded {
                message: format!(
                    "permission denied to {action} session {pid}: only a superuser may {action} \
                     a superuser's session"
                ),
                sqlstate: "42501",
            });
        }
        if !caller.owns(&target.start.user) {
            return Err(Error::Coded {
                message: format!(
                    "permission denied to {action} session {pid}: only a role with the \
                     privileges of the session's role may {verb} it"
                ),
                sqlstate: "42501",
            });
        }
    }
    Ok(Some((own_pid, pid, target)))
}

/// A string literal for `text`.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A `TIMESTAMPTZ` literal for `micros`, or a typed `NULL`.
fn timestamp(micros: Option<i64>) -> String {
    micros.map_or_else(
        || "CAST(NULL AS TIMESTAMPTZ)".to_owned(),
        |m| {
            format!(
                "CAST({} AS TIMESTAMPTZ)",
                quoted(&crate::temporal::format_timestamptz(m))
            )
        },
    )
}

/// The view as a derived table: a `VALUES` list of `rows` behind a filter that drops the typed
/// placeholder row, so an empty list still has its column types.
fn view_select(rows: &[SessionRow]) -> Result<ast::Select, Error> {
    let mut values = vec![
        "(CAST(NULL AS BIGINT), CAST(NULL AS TEXT), CAST(NULL AS TEXT), CAST(NULL AS TEXT), \
         CAST(NULL AS TIMESTAMPTZ), CAST(NULL AS TIMESTAMPTZ), CAST(NULL AS TIMESTAMPTZ), \
         CAST(NULL AS TEXT), CAST(NULL AS TEXT))"
            .to_owned(),
    ];
    for row in rows {
        values.push(format!(
            "(CAST({} AS BIGINT), {}, {}, {}, {}, {}, {}, {}, {})",
            row.pid,
            quoted(&row.user),
            quoted(&row.database),
            row.client_addr
                .as_deref()
                .map_or_else(|| "CAST(NULL AS TEXT)".to_owned(), quoted),
            timestamp(Some(row.backend_start)),
            timestamp(row.xact_start),
            timestamp(row.query_start),
            quoted(row.state.label()),
            quoted(&row.query),
        ));
    }
    let sql = format!(
        "SELECT * FROM (VALUES {}) AS sessions(\"{}\") WHERE pid IS NOT NULL",
        values.join(", "),
        SESSIONS_COLUMNS.join("\", \""),
    );
    match crate::parse(&sql)? {
        ast::Statement::Select(select) => Ok(select),
        _ => Err(Error::Internal(
            "the session view did not build as a query".to_owned(),
        )),
    }
}

/// Replace every `FROM` reference to [`SESSIONS_VIEW`] in `stmt` with the sessions `catalog` lets
/// its session see, as they stand now. A statement that names no such table is left alone.
///
/// # Errors
/// A catalog failure resolving the session's roles.
pub(crate) fn rewrite_view(stmt: &mut ast::Statement, catalog: &dyn Catalog) -> Result<(), Error> {
    let mut rows = None;
    crate::two_phase::replace_live_view(stmt, SESSIONS_VIEW, &mut || {
        if rows.is_none() {
            rows = Some(catalog.sessions()?);
        }
        view_select(rows.as_deref().unwrap_or_default())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(pid: u32, server: usize, user: &str, database: &str) -> SessionStart {
        SessionStart {
            pid,
            server,
            user: user.to_owned(),
            database: database.to_owned(),
            client_addr: Some("127.0.0.1:5000".to_owned()),
            cancel: Arc::default(),
            terminate: TerminateHook::default(),
        }
    }

    fn row_of(pid: u32) -> Option<SessionRow> {
        with_registry(|map| map.get(&pid).map(|slot| SessionRow::of(slot)))
    }

    #[test]
    fn a_session_is_listed_while_its_handle_lives_and_reports_its_activity() {
        let pid = u32::MAX - 10;
        let handle = register(start(pid, 1, "alice", "db"));
        let row = row_of(pid).unwrap();
        assert_eq!(row.state, SessionState::Idle);
        assert_eq!(row.query, "");
        assert_eq!((row.query_start, row.xact_start), (None, None));

        handle.statement_started("SELECT 1", None);
        let row = row_of(pid).unwrap();
        assert_eq!(row.state, SessionState::Active);
        assert_eq!(row.query, "SELECT 1");
        assert!(row.query_start.is_some());
        assert_eq!(row.xact_start, row.query_start);

        handle.statement_started("SELECT 2", Some(7));
        handle.waiting(SessionState::IdleInTransaction, Some(7));
        let row = row_of(pid).unwrap();
        assert_eq!(row.state, SessionState::IdleInTransaction);
        assert_eq!(row.query, "SELECT 2");
        assert_eq!(row.xact_start, Some(7));

        drop(handle);
        assert!(row_of(pid).is_none());
    }

    #[test]
    fn a_long_statement_is_cut_on_a_character_boundary() {
        let text = "é".repeat(MAX_QUERY_BYTES);
        let cut = clip(&text);
        assert!(cut.len() <= MAX_QUERY_BYTES && cut.len() > MAX_QUERY_BYTES - 2);
        assert!(text.starts_with(cut));
        assert_eq!(clip("SELECT 1"), "SELECT 1");
    }

    #[test]
    fn the_view_builds_for_no_rows_and_for_quoted_values() {
        assert!(view_select(&[]).is_ok());
        let row = SessionRow {
            pid: 3,
            user: "o'neil".to_owned(),
            database: "db".to_owned(),
            client_addr: None,
            backend_start: 1_760_000_000_000_000,
            xact_start: None,
            query_start: Some(1_760_000_000_000_001),
            state: SessionState::IdleInFailedTransaction,
            query: "SELECT 'it''s'".to_owned(),
        };
        assert!(view_select(&[row]).is_ok());
    }
}
