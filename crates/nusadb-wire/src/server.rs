//! TCP accept loop + per-connection state machine.
//!
//! [`serve`] accepts connections and drives each through [`handle_client`]:
//! `Startup → (auth) → ReadyForQuery → {Query → results → ReadyForQuery}* → Terminate`.
//!
//! The wire layer is async (tokio); the SQL engine is synchronous, so each query is run on a
//! blocking pool thread via [`tokio::task::spawn_blocking`], keeping the reactor free for I/O.
//!
//! Auth is currently trust-on-startup; the SCRAM-SHA-256 handshake ([`auth`](crate::auth)) and
//! TLS upgrade ([`tls`](crate::tls)) slot in before `AuthOk` in a later batch.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::BytesMut;
use nusadb_core::{IsolationLevel, StorageEngine, TableSchema, TxnId};
use nusadb_sql::ast::{OwnedKind, RenamedAs, Value};
use nusadb_sql::executor::{deferred, read_only};
use nusadb_sql::{
    Catalog, ExecutionResult, INTERNAL_ERROR, IndexInfo, RowSink, RowsCommand, StreamOutcome,
    analyze, bind_parameters_typed, describe_column_types, describe_columns,
    execute_in_txn_as_streaming_with_settings, execute_in_txn_as_with_settings, parameter_count,
    parse, plan, show_session_variable,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::PROTOCOL_VERSION;
use crate::auth::{AuthStore, scram};
use crate::cancel;
use crate::cluster::DatabaseCluster;
use crate::frame::Frame;
use crate::messages::{BackendMessage, DescribeTarget, FrontendMessage, TxnStatus};
use crate::metrics::Metrics;
use crate::notify;

/// Queued output beyond this many bytes is transmitted immediately rather than held for the next
/// coalescing point, so a large result set (or `COPY TO STDOUT`) streams in bounded chunks instead
/// of accumulating in memory.
const OUT_FLUSH_THRESHOLD: usize = 64 * 1024;

/// A framed connection over an async byte stream: incremental frame reads + coalesced frame writes.
///
/// Writes are buffered: [`write_frame`](Self::write_frame) queues a frame and the queue is
/// transmitted as **one** write+flush at the next [`flush_now`](Self::flush_now) or — automatically
/// — the moment [`read_frame`](Self::read_frame) would wait for input. One logical response
/// (e.g. `RowDescription → DataRow… → CommandComplete → ReadyForQuery`) therefore leaves as a
/// single TCP segment instead of one segment per frame, which avoids the client's delayed-ACK
/// ping-pong that put a ~40ms floor under every query. The read-side auto-flush makes the scheme
/// deadlock-free by construction: this end never waits for the peer while holding bytes the peer
/// is waiting for.
#[derive(Debug)]
pub struct Connection<S> {
    stream: S,
    buf: BytesMut,
    out: BytesMut,
    /// How many times queued output has been transmitted: output queued after a reading of this
    /// count is still in hand while the count is unchanged.
    sent: u64,
    /// How many error replies have been queued, less those taken back by
    /// [`replay`](Self::replay). The reply to a request that holds no statement is not
    /// counted (see [`write_empty_query_error`](Self::write_empty_query_error)) unless
    /// [`count_error_reply`](Self::count_error_reply) counts it later.
    errors: u64,
    /// Set once the session has been told to end (`nusadb_terminate_session`): the error reply of
    /// the statement that stops then is sent as the session's end instead.
    terminating: Option<Arc<AtomicBool>>,
    /// Woken when the session is told to end, so a wait on the client (a `COPY FROM STDIN` read,
    /// or a write the client does not take) gives up instead of holding the session's block.
    terminate_wake: Option<Arc<tokio::sync::Notify>>,
    /// Whether the session's end has been queued; nothing is queued after it.
    ended: bool,
}

/// The error a session told to end closes with.
const TERMINATED_MESSAGE: &str = "terminating connection due to administrator command";

/// Its SQLSTATE (`admin_shutdown`).
const TERMINATED_CODE: &str = "57P01";

/// How long a session told to end waits for its client to take output still queued before the
/// connection is dropped without it.
const TERMINATED_WRITE_GRACE: Duration = Duration::from_secs(5);

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    /// Wrap a stream.
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            buf: BytesMut::with_capacity(8 * 1024),
            out: BytesMut::with_capacity(8 * 1024),
            sent: 0,
            errors: 0,
            terminating: None,
            terminate_wake: None,
            ended: false,
        }
    }

    /// Whether the session has been told to end.
    fn terminating(&self) -> bool {
        self.terminating
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Queue the session's end (`57P01`) and transmit everything queued; nothing is queued after
    /// it.
    ///
    /// # Errors
    /// Propagates encode and write errors.
    async fn end_terminated(&mut self) -> io::Result<()> {
        if !self.ended {
            error_response_coded(TERMINATED_MESSAGE, TERMINATED_CODE)
                .encode()?
                .encode(&mut self.out);
            self.errors += 1;
            self.ended = true;
        }
        self.flush_now().await
    }

    /// Read the next frame, or `Ok(None)` at a clean end-of-stream.
    ///
    /// Any queued output is flushed before waiting on the socket, so the peer — which may be
    /// blocked on exactly those bytes — can always make progress.
    ///
    /// # Errors
    /// I/O errors, or a malformed/oversized frame (surfaced as `io::Error`).
    pub async fn read_frame(&mut self) -> io::Result<Option<Frame>> {
        loop {
            if let Some(frame) = Frame::decode(&mut self.buf).map_err(io::Error::other)? {
                return Ok(Some(frame));
            }
            // Bytes the peer has already sent are read without transmitting the queue first: the
            // peer is not waiting on it yet, and holding it keeps a pipeline's replies in hand.
            match self.read_ready() {
                Some(Ok(0)) | None => {},
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e),
            }
            self.flush_now().await?;
            if self.stream.read_buf(&mut self.buf).await? == 0 {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "partial frame at EOF",
                    ))
                };
            }
        }
    }

    /// Whether the next frame from the peer is a `Sync`, judged from the bytes received so far plus
    /// any the socket holds ready, without waiting for more. `false` when it cannot tell yet.
    fn sync_is_next(&mut self) -> bool {
        if self.buf.is_empty() {
            let _ready = self.read_ready();
        }
        self.buf.first() == Some(&crate::messages::T_SYNC)
    }

    /// Read what the socket already holds, without waiting: `None` when nothing is there yet.
    fn read_ready(&mut self) -> Option<io::Result<usize>> {
        // One poll with a no-op waker reads what is already there and never waits: a pending read
        // leaves the socket's readiness to the next real read.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut read = std::pin::pin!(self.stream.read_buf(&mut self.buf));
        match read.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(result) => Some(result),
            std::task::Poll::Pending => None,
        }
    }

    /// Where the queued output stands: replies queued from here on can be taken back with
    /// [`replay`](Self::replay) until the queue is next transmitted.
    fn output_mark(&self) -> OutputMark {
        OutputMark {
            len: self.out.len(),
            sent: self.sent,
            errors: self.errors,
        }
    }

    /// Whether the replies queued since `mark` are all still in hand.
    fn output_in_hand(&self, mark: OutputMark) -> bool {
        self.sent == mark.sent && self.out.len() >= mark.len
    }

    /// The SQLSTATE of the first error reply queued since `mark`, while those replies are in hand.
    fn first_error_since(&self, mark: OutputMark) -> Option<String> {
        if !self.output_in_hand(mark) {
            return None;
        }
        let mut rest = BytesMut::from(self.out.get(mark.len..)?);
        while let Ok(Some(frame)) = Frame::decode(&mut rest) {
            if let Ok(BackendMessage::Error { code, .. }) = BackendMessage::decode(&frame) {
                return Some(code);
            }
        }
        None
    }

    /// Put `reply` in place of the first error reply queued since `mark`, while those replies are
    /// all in hand; the replies before and after it stay as they are.
    fn replace_error_since(&mut self, mark: OutputMark, reply: &Frame) {
        if !self.output_in_hand(mark) {
            return;
        }
        let Some(queued) = self.out.get(mark.len..) else {
            return;
        };
        let mut rest = BytesMut::from(queued);
        let mut at = mark.len;
        while let Ok(Some(frame)) = Frame::decode(&mut rest) {
            let next = self.out.len() - rest.len();
            if matches!(
                BackendMessage::decode(&frame),
                Ok(BackendMessage::Error { .. })
            ) {
                let tail = self.out.split_off(next);
                self.out.truncate(at);
                reply.encode(&mut self.out);
                self.out.extend_from_slice(&tail);
                return;
            }
            at = next;
        }
    }

    /// Drop the replies queued since `mark` and put `frames` back in front of the unread input,
    /// so they are read again in order. Returns `false`, changing nothing, once any reply queued
    /// since `mark` has been transmitted.
    fn replay(&mut self, mark: OutputMark, frames: &[Frame]) -> bool {
        if !self.output_in_hand(mark) {
            return false;
        }
        // Nothing queued since `mark` has been transmitted, so the errors counted since then are
        // exactly those among the dropped replies.
        self.errors = mark.errors;
        self.out.truncate(mark.len);
        let mut input = BytesMut::new();
        for frame in frames {
            frame.encode(&mut input);
        }
        input.extend_from_slice(&self.buf);
        self.buf = input;
        true
    }

    /// Queue one frame for output. It is transmitted at the next [`flush_now`](Self::flush_now)
    /// (or automatically when [`read_frame`](Self::read_frame) is about to wait), except that a
    /// queue past the 64 KiB flush threshold is flushed here so a large streamed result never
    /// accumulates without bound.
    ///
    /// # Errors
    /// Propagates write/flush errors from a threshold flush.
    pub async fn write_frame(&mut self, frame: &Frame) -> io::Result<()> {
        if self.ended {
            return Ok(());
        }
        if frame.message_type == crate::messages::T_ERROR && self.terminating() {
            return self.end_terminated().await;
        }
        if frame.message_type == crate::messages::T_ERROR {
            self.errors += 1;
        }
        frame.encode(&mut self.out);
        if self.out.len() >= OUT_FLUSH_THRESHOLD {
            self.flush_now().await?;
        }
        Ok(())
    }

    /// How many error replies the connection has queued so far (see the `errors` field).
    const fn error_replies(&self) -> u64 {
        self.errors
    }

    /// Queue the error reply to a request that holds no statement, without counting it among
    /// [`error_replies`](Self::error_replies). The protocol has no message for an empty query,
    /// so it is answered with an error, but one that leaves an open transaction block as it was,
    /// unless [`count_error_reply`](Self::count_error_reply) counts it later.
    ///
    /// # Errors
    /// Propagates write/flush errors from a threshold flush.
    async fn write_empty_query_error(&mut self, frame: &Frame) -> io::Result<()> {
        frame.encode(&mut self.out);
        if self.out.len() >= OUT_FLUSH_THRESHOLD {
            self.flush_now().await?;
        }
        Ok(())
    }

    /// Count an error reply queued by [`write_empty_query_error`](Self::write_empty_query_error)
    /// after all, once a message it made the server skip shows that part of what the client sent
    /// did not run.
    const fn count_error_reply(&mut self) {
        self.errors += 1;
    }

    /// Transmit everything queued by [`write_frame`](Self::write_frame) as one write, then flush.
    /// No-op when nothing is queued. Cancellation-safe: a partial write consumes exactly the
    /// written bytes from the queue, so a resumed call picks up where it left off.
    ///
    /// # Errors
    /// Propagates write/flush errors.
    pub async fn flush_now(&mut self) -> io::Result<()> {
        if self.out.is_empty() {
            return Ok(());
        }
        self.sent += 1;
        let Some(wake) = self.terminate_wake.clone() else {
            self.stream.write_all_buf(&mut self.out).await?;
            return self.stream.flush().await;
        };
        // A client that stops reading must not keep a session told to end, and the block it
        // holds, open: once told, the write gets a short grace, then the connection drops (its
        // block is rolled back on the way out).
        if !self.terminating() {
            let write = async {
                self.stream.write_all_buf(&mut self.out).await?;
                self.stream.flush().await
            };
            tokio::select! {
                result = write => return result,
                () = wake.notified() => {},
            }
        }
        let write = async {
            self.stream.write_all_buf(&mut self.out).await?;
            self.stream.flush().await
        };
        tokio::time::timeout(TERMINATED_WRITE_GRACE, write)
            .await
            .unwrap_or_else(|_elapsed| {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "session ended while its client was not reading",
                ))
            })
    }
}

/// A point in a connection's queued output (see [`Connection::output_mark`]).
#[derive(Debug, Clone, Copy)]
struct OutputMark {
    len: usize,
    sent: u64,
    errors: u64,
}

/// Tunables for [`serve_with_shutdown`].
///
/// [`Default`] is **safe-by-default**: [`handshake_timeout`](Self::handshake_timeout) and
/// [`copy_from_max_bytes`](Self::copy_from_max_bytes) carry non-`None` guards so the shipped
/// configuration is not trivially DoS-able even when every other field is left unset.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Close a connection that has been idle (awaiting a request) for longer than this. `None`
    /// disables the idle timeout (a connection may wait indefinitely).
    pub idle_timeout: Option<Duration>,
    /// On shutdown, how long to wait for in-flight connections to drain before forcibly aborting
    /// the stragglers. `None` waits indefinitely.
    pub drain_timeout: Option<Duration>,
    /// Maximum number of connections served concurrently. Excess connections wait (queued in the
    /// kernel backlog) until a slot frees. `None` is unbounded.
    pub max_connections: Option<usize>,
    /// What happens to a connection past [`max_connections`](Self::max_connections):
    /// `false` (default) queues it until a slot frees — graceful, but a connection storm shows up
    /// as client-side hangs; `true` refuses it immediately with SQLSTATE `53300`
    /// (`too_many_connections`, the reference engine's behaviour), so a pool sees an honest error instead of a
    /// stall. No effect when `max_connections` is `None`.
    pub reject_excess_connections: bool,
    /// Shared counters to update as connections open/close and queries run. `None` disables
    /// metrics.
    pub metrics: Option<Arc<Metrics>>,
    /// When set, every accepted connection is wrapped in a rustls server session before any frame
    /// is read (implicit TLS). `None` serves plaintext. Build one with
    /// [`tls::server_config`](crate::tls::server_config).
    pub tls: Option<Arc<rustls::ServerConfig>>,
    /// When set, every connection must complete a SCRAM-SHA-256 handshake against this credential
    /// store before any query. `None` is trust-on-startup (the connection's declared user
    /// is accepted without a password — suitable for local/dev or a trusted network).
    pub auth: Option<Arc<AuthStore>>,
    /// Cancel a statement that runs longer than this. Enforced cooperatively — the executor
    /// aborts at the next scan/loop boundary — so the wall-clock cap is approximate. `None` = no
    /// limit.
    pub statement_timeout: Option<Duration>,
    /// Bound the pre-query handshake — reading the `Startup` frame plus completing authentication.
    /// Unlike [`idle_timeout`](Self::idle_timeout), this **always** caps how long a connection may
    /// occupy a slot before it reaches the query loop, so an unauthenticated client that connects
    /// and then stalls (slowloris) cannot hold a slot indefinitely. `None` disables it (not
    /// recommended; reintroduces the pre-Startup DoS).
    pub handshake_timeout: Option<Duration>,
    /// Maximum cumulative bytes buffered for a single `COPY ... FROM STDIN`. A load that streams
    /// more than this is aborted with an error instead of being buffered without bound (which an
    /// authenticated client could otherwise exploit to OOM the server). `None` is unbounded (not
    /// recommended).
    pub copy_from_max_bytes: Option<usize>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            idle_timeout: None,
            drain_timeout: None,
            max_connections: None,
            reject_excess_connections: false,
            metrics: None,
            tls: None,
            auth: None,
            statement_timeout: None,
            // Safe-by-default DoS guards: these apply even when the operator leaves
            // everything else unset, so the shipped default is not trivially DoS-able. A real
            // handshake (Startup + TLS + SCRAM) completes in well under a minute; a legitimate bulk
            // COPY rarely exceeds a gibibyte in one statement (split larger loads).
            handshake_timeout: Some(Duration::from_mins(1)),
            copy_from_max_bytes: Some(1 << 30), // 1 GiB
        }
    }
}

/// Accept connections forever, serving each against `engine` (no idle timeout, never shuts down).
///
/// # Errors
/// Propagates listener accept errors. Per-connection errors are logged, not propagated.
pub async fn serve(listener: TcpListener, engine: Arc<dyn StorageEngine>) -> io::Result<()> {
    serve_with_shutdown(
        listener,
        engine,
        ServerConfig::default(),
        std::future::pending::<()>(),
    )
    .await
}

/// Accept and serve connections until `shutdown` resolves, then drain and return.
///
/// On shutdown the server **stops accepting**, signals every in-flight connection to finish its
/// current exchange, and **drains** — waiting for them to complete (bounded by
/// [`ServerConfig::drain_timeout`]) before returning. Each connection also honours
/// [`ServerConfig::idle_timeout`].
///
/// # Errors
/// Propagates listener accept errors. Per-connection errors are logged, not propagated.
pub async fn serve_with_shutdown<F>(
    listener: TcpListener,
    engine: Arc<dyn StorageEngine>,
    config: ServerConfig,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send,
{
    // A bare engine is single-database mode: serve it as a one-database cluster.
    serve_cluster_with_shutdown(
        listener,
        Arc::new(crate::cluster::SingleDatabase::new(engine)),
        config,
        shutdown,
    )
    .await
}

/// Like [`serve_with_shutdown`], but over a [`DatabaseCluster`].
///
/// Each connection resolves its startup database to one engine, so the server hosts
/// physically-isolated multiple databases. The single-engine [`serve_with_shutdown`] is this with a
/// one-database cluster.
///
/// # Errors
/// Propagates listener accept errors. Per-connection errors are logged, not propagated.
#[allow(
    clippy::too_many_lines,
    reason = "one linear accept loop: slot policy (queue vs fast-reject), accept, and \
              the per-connection spawn; splitting it would scatter the loop's shutdown/permit \
              interplay across helpers"
)]
#[allow(
    clippy::significant_drop_tightening,
    reason = "the queue-mode permit is deliberately held across the accept and moved into the \
              connection task (it IS the connection slot); the lint's suggested early drop would \
              release the slot before the connection ends"
)]
pub async fn serve_cluster_with_shutdown<F>(
    listener: TcpListener,
    cluster: Arc<dyn DatabaseCluster>,
    config: ServerConfig,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send,
{
    // `false` while running; flipped to `true` to tell every connection to wind down.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks: JoinSet<()> = JoinSet::new();
    // Connection limiter: a permit per in-flight connection, held for its lifetime.
    let limiter = config.max_connections.map(|n| Arc::new(Semaphore::new(n)));
    if let Some(n) = config.max_connections {
        // Expose the effective limit + policy so an operator can see what a
        // connection storm will do without reading the source.
        tracing::info!(
            max_connections = n,
            policy = if config.reject_excess_connections {
                "reject (53300)"
            } else {
                "queue"
            },
            "connection limit active"
        );
    }
    tokio::pin!(shutdown);

    loop {
        // In queue mode, reserve a connection slot first: when the limit is reached this
        // waits here, so a surplus connection simply stays in the kernel accept backlog until a
        // slot frees. In reject mode the slot is probed *after* accept, so the surplus connection
        // can be refused with an honest error instead of queueing.
        let queued_permit = match &limiter {
            Some(sem) if !config.reject_excess_connections => {
                let acquired = tokio::select! {
                    biased;
                    () = &mut shutdown => break,
                    p = Arc::clone(sem).acquire_owned() => p,
                };
                match acquired {
                    Ok(permit) => Some(permit),
                    Err(_closed) => break, // semaphore is never closed; treat as shutdown
                }
            },
            _ => None,
        };

        let (socket, peer) = tokio::select! {
            // Prefer shutdown over accepting a fresh connection when both are ready.
            biased;
            () = &mut shutdown => break,
            accept = listener.accept() => accept?,
        };

        let permit = match (&limiter, queued_permit) {
            (Some(sem), None) if config.reject_excess_connections => {
                match Arc::clone(sem).try_acquire_owned() {
                    Ok(permit) => Some(permit),
                    Err(_no_slot) => {
                        // Fast-reject: tell the client `53300 too many clients` and
                        // close, exactly what the reference engine does — a pool retries/backs off instead of
                        // hanging in the backlog. Runs in its own task (the TLS handshake, when
                        // configured, must complete before the error is readable) so a slow
                        // client cannot stall the accept loop; it holds no connection slot.
                        tokio::spawn(reject_connection(
                            socket,
                            config.tls.clone(),
                            config.handshake_timeout,
                        ));
                        continue;
                    },
                }
            },
            (_, queued) => queued,
        };

        // Disable Nagle's algorithm so a small request/response is not delayed waiting to coalesce
        // with more data — the protocol is request/response, so Nagle (interacting with delayed-ACK)
        // adds tens of milliseconds per round trip to a point query. A failure to set the
        // option is non-fatal: the connection still works, just with Nagle left on.
        if let Err(e) = socket.set_nodelay(true) {
            tracing::debug!("set_nodelay failed on accepted connection: {e}");
        }

        let cluster = Arc::clone(&cluster);
        let rx = shutdown_rx.clone();
        let idle = config.idle_timeout;
        let metrics = config.metrics.clone();
        let tls = config.tls.clone();
        let auth = config.auth.clone();
        let stmt_timeout = config.statement_timeout;
        let handshake = config.handshake_timeout;
        let copy_max = config.copy_from_max_bytes;
        tasks.spawn(async move {
            let _permit = permit; // released (slot freed) when the connection task ends
            // RAII gauge: increment now, decrement on drop — so the active-connection count stays
            // balanced even if this task panics mid-connection, where a manual
            // `connection_closed()` after the await would be skipped.
            let _conn_guard = ConnectionGuard::new(metrics.clone());
            // Run the (optional) TLS handshake inside the per-connection task so a slow handshake
            // never stalls the accept loop. A handshake failure drops the connection.
            let result = match tls {
                Some(cfg) => {
                    serve_tls(
                        socket,
                        peer,
                        cfg,
                        cluster,
                        idle,
                        rx,
                        metrics.clone(),
                        auth,
                        stmt_timeout,
                        handshake,
                        copy_max,
                    )
                    .await
                },
                None => {
                    serve_connection(
                        socket,
                        Some(peer),
                        cluster,
                        idle,
                        Some(rx),
                        metrics.clone(),
                        auth,
                        stmt_timeout,
                        handshake,
                        copy_max,
                    )
                    .await
                },
            };
            if let Err(e) = result {
                tracing::warn!("connection error: {e}");
            }
        });
        // Reap finished connection tasks so the set doesn't grow without bound.
        while tasks.try_join_next().is_some() {}
    }

    tracing::info!(
        in_flight = tasks.len(),
        "shutdown requested, draining connections"
    );
    let _ = shutdown_tx.send(true); // wake idle connections so they close promptly
    drain(tasks, config.drain_timeout).await;
    Ok(())
}

/// Wait for every connection task to finish, bounded by `timeout`; abort the stragglers if it
/// elapses.
async fn drain(mut tasks: JoinSet<()>, timeout: Option<Duration>) {
    match timeout {
        Some(d) => {
            let drained =
                tokio::time::timeout(d, async { while tasks.join_next().await.is_some() {} }).await;
            if drained.is_err() {
                tracing::warn!(
                    remaining = tasks.len(),
                    "drain timeout, aborting connections"
                );
                tasks.shutdown().await;
            }
        },
        None => while tasks.join_next().await.is_some() {},
    }
}

/// Drive one client connection through its full lifecycle (no idle timeout, no shutdown signal).
///
/// The safe-by-default DoS guards from [`ServerConfig::default`] still apply: the handshake is
/// bounded by a timeout and a `COPY ... FROM STDIN` is capped at a cumulative byte limit.
///
/// # Errors
/// I/O or protocol errors that terminate the connection. SQL errors are reported to the client
/// as an `Error` message, not returned here.
pub async fn handle_client<S>(stream: S, engine: Arc<dyn StorageEngine>) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // Inherit the safe-by-default DoS guards (handshake timeout + COPY cap) from `ServerConfig`.
    let defaults = ServerConfig::default();
    handle_client_with(
        stream,
        engine,
        None,
        None,
        None,
        None,
        None,
        defaults.handshake_timeout,
        defaults.copy_from_max_bytes,
    )
    .await
}

/// Refuse a connection that arrived past `max_connections` in reject mode (fast-reject):
/// complete the (optional) TLS handshake so the error is readable by the client's
/// protocol stack, send SQLSTATE `53300` (`too_many_connections`, the reference engine's message), and close.
/// Best-effort and bounded by the handshake timeout: any failure just drops the socket, which is
/// where this connection was headed anyway.
async fn reject_connection(
    socket: tokio::net::TcpStream,
    tls: Option<Arc<rustls::ServerConfig>>,
    handshake_timeout: Option<Duration>,
) {
    async fn refuse<S: AsyncRead + AsyncWrite + Unpin>(stream: S) {
        let mut conn = Connection::new(stream);
        let Ok(frame) = error_response_coded("sorry, too many clients already", "53300").encode()
        else {
            return;
        };
        let _ = conn.write_frame(&frame).await;
        let _ = conn.flush_now().await;
    }
    let work = async {
        match tls {
            Some(cfg) => {
                if let Ok(stream) = tokio_rustls::TlsAcceptor::from(cfg).accept(socket).await {
                    refuse(stream).await;
                }
            },
            None => refuse(socket).await,
        }
    };
    // Even a refusal must not be stallable indefinitely by a slow client.
    let _ = tokio::time::timeout(
        handshake_timeout.unwrap_or_else(|| Duration::from_secs(30)),
        work,
    )
    .await;
}

/// Complete the TLS handshake on `socket`, then serve the encrypted stream. The
/// per-connection handler is generic, so it runs unchanged over the rustls stream.
///
/// # Errors
/// A handshake failure (untrusted client, protocol mismatch) returns the I/O error, which the
/// caller logs before dropping the connection.
#[allow(
    clippy::too_many_arguments,
    reason = "per-connection settings forwarded verbatim to handle_client_with after the TLS accept"
)]
async fn serve_tls(
    socket: tokio::net::TcpStream,
    peer: std::net::SocketAddr,
    tls: Arc<rustls::ServerConfig>,
    cluster: Arc<dyn DatabaseCluster>,
    idle: Option<Duration>,
    shutdown: watch::Receiver<bool>,
    metrics: Option<Arc<Metrics>>,
    auth: Option<Arc<AuthStore>>,
    statement_timeout: Option<Duration>,
    handshake_timeout: Option<Duration>,
    copy_from_max_bytes: Option<usize>,
) -> io::Result<()> {
    // The TLS handshake is also pre-Startup, so bound it by the same timeout: a client that
    // opens a socket and then stalls the rustls handshake must not hold a connection slot forever.
    // This window is separate from the Startup+auth one below, so the TLS path's total pre-query
    // budget is up to twice `handshake_timeout` — still bounded, which is what matters here.
    let accept = tokio_rustls::TlsAcceptor::from(tls).accept(socket);
    let stream = match handshake_timeout {
        Some(d) => match tokio::time::timeout(d, accept).await {
            Ok(stream) => stream?,
            Err(_elapsed) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TLS handshake did not complete within the handshake timeout",
                ));
            },
        },
        None => accept.await?,
    };
    serve_connection(
        stream,
        Some(peer),
        cluster,
        idle,
        Some(shutdown),
        metrics,
        auth,
        statement_timeout,
        handshake_timeout,
        copy_from_max_bytes,
    )
    .await
}

/// Read the next frame, returning `Ok(None)` to close the connection on a clean EOF, an idle
/// timeout, or a shutdown-while-idle. A request already in progress is never
/// interrupted — only the wait for the *next* request is cancellable, so in-flight work drains.
async fn read_next<S>(
    conn: &mut Connection<S>,
    idle_timeout: Option<Duration>,
    shutdown: &mut Option<watch::Receiver<bool>>,
) -> io::Result<Option<Frame>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Shutdown already in progress — close before blocking on a read.
    if let Some(rx) = shutdown.as_ref()
        && *rx.borrow()
    {
        return Ok(None);
    }
    match shutdown.as_mut() {
        Some(rx) => {
            tokio::select! {
                biased;
                _ = rx.changed() => Ok(None), // shutdown signalled while idle → graceful close
                frame = read_with_idle(conn, idle_timeout) => frame,
            }
        },
        None => read_with_idle(conn, idle_timeout).await,
    }
}

/// The next frame of a `COPY FROM STDIN` stream, or the failure that ends the statement: the
/// connection closed (`08006`), or the session was told to end while it waited (`57P01`), which
/// stops the wait; the connection then closes and its block rolls back.
async fn next_copy_frame<S>(
    conn: &mut Connection<S>,
    idle_timeout: Option<Duration>,
    shutdown: &mut Option<watch::Receiver<bool>>,
) -> io::Result<Result<Frame, Failure>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let read = loop {
        if conn.terminating() {
            return Ok(Err((TERMINATED_MESSAGE.to_owned(), TERMINATED_CODE.into())));
        }
        let Some(wake) = conn.terminate_wake.clone() else {
            break read_next(conn, idle_timeout, shutdown).await?;
        };
        tokio::select! {
            () = wake.notified() => {},
            frame = read_next(conn, idle_timeout, shutdown) => break frame?,
        }
    };
    Ok(read.ok_or_else(|| {
        (
            "connection closed during COPY FROM".to_owned(),
            "08006".into(), // connection_failure
        )
    }))
}

/// The session's `idle_in_transaction_session_timeout`, or `None` when it is 0 or unset.
fn idle_in_transaction_timeout(
    settings: &std::sync::Mutex<HashMap<String, String>>,
) -> Option<Duration> {
    let value = settings
        .lock()
        .ok()?
        .get("idle_in_transaction_session_timeout")
        .cloned()?;
    nusadb_sql::cancel::parse_statement_timeout(&value).filter(|d| !d.is_zero())
}

/// Sleep for `duration`, or forever when there is none.
async fn sleep_for(duration: Option<Duration>) {
    match duration {
        Some(d) => tokio::time::sleep(d).await,
        None => std::future::pending().await,
    }
}

/// `read_frame` bounded by an optional idle timeout; an elapsed timeout closes the connection.
async fn read_with_idle<S>(
    conn: &mut Connection<S>,
    idle_timeout: Option<Duration>,
) -> io::Result<Option<Frame>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match idle_timeout {
        Some(d) => match tokio::time::timeout(d, conn.read_frame()).await {
            Ok(frame) => frame,
            Err(_elapsed) => {
                tracing::debug!("closing connection after idle timeout");
                Ok(None)
            },
        },
        None => conn.read_frame().await,
    }
}

/// The run-time parameters reported to a client during the startup handshake (via
/// [`BackendMessage::ParameterStatus`]). `server_version` is the engine's own version (the wire
/// protocol is the Nusa protocol — the honest engine version is the right answer); the rest mirror
/// the SQL `SHOW` / `current_setting` built-in defaults so a client sees one consistent story.
const fn startup_parameter_status() -> [(&'static str, &'static str); 6] {
    [
        ("server_version", nusadb_sql::VERSION),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("standard_conforming_strings", "on"),
        ("DateStyle", "ISO, MDY"),
        ("TimeZone", "UTC"),
    ]
}

/// Drive one client connection, honouring an optional idle timeout and shutdown signal.
///
/// # Errors
/// I/O or protocol errors that terminate the connection. SQL errors are reported to the client
/// as an `Error` message, not returned here.
#[allow(
    clippy::too_many_lines,
    reason = "flat per-message protocol dispatch (simple + extended query); length scales with \
              the message taxonomy, not branching depth"
)]
#[allow(
    clippy::too_many_arguments,
    reason = "per-connection settings forwarded verbatim from ServerConfig; bundling them into a \
              struct would only move the field list, not shrink it"
)]
pub async fn handle_client_with<S>(
    stream: S,
    engine: Arc<dyn StorageEngine>,
    idle_timeout: Option<Duration>,
    shutdown: Option<watch::Receiver<bool>>,
    metrics: Option<Arc<Metrics>>,
    auth: Option<Arc<AuthStore>>,
    statement_timeout: Option<Duration>,
    handshake_timeout: Option<Duration>,
    copy_from_max_bytes: Option<usize>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // A bare engine is single-database mode: wrap it so every requested database resolves to it.
    serve_connection(
        stream,
        None,
        Arc::new(crate::cluster::SingleDatabase::new(engine)),
        idle_timeout,
        shutdown,
        metrics,
        auth,
        statement_timeout,
        handshake_timeout,
        copy_from_max_bytes,
    )
    .await
}

/// Drive one client connection against a [`DatabaseCluster`]: after the startup handshake, the
/// connection's requested database name is resolved to one engine (the connection then only ever
/// touches that engine, for physical isolation). A request for a database that does not exist is
/// refused with a fatal `3D000` before the query loop.
#[allow(
    clippy::too_many_lines,
    reason = "flat per-message protocol dispatch (simple + extended query); length scales with \
              the message taxonomy, not branching depth"
)]
#[allow(
    clippy::too_many_arguments,
    reason = "per-connection settings forwarded verbatim from ServerConfig; bundling them into a \
              struct would only move the field list, not shrink it"
)]
async fn serve_connection<S>(
    stream: S,
    peer: Option<std::net::SocketAddr>,
    cluster: Arc<dyn DatabaseCluster>,
    idle_timeout: Option<Duration>,
    mut shutdown: Option<watch::Receiver<bool>>,
    metrics: Option<Arc<Metrics>>,
    auth: Option<Arc<AuthStore>>,
    statement_timeout: Option<Duration>,
    handshake_timeout: Option<Duration>,
    copy_from_max_bytes: Option<usize>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // The database this connection reaches may be new to the process.
    deferred::session_started();
    let mut conn = Connection::new(stream);

    // --- Startup + authentication (bounded by `handshake_timeout`) ---
    //
    // This whole phase has a deadline that applies independently of `idle_timeout`, so a client
    // that connects and then stalls — never finishing Startup or the SCRAM handshake — cannot hold
    // a connection slot indefinitely (an unauthenticated slowloris). The future yields `Ok(None)`
    // to close the connection cleanly, or `Ok(Some(user))` to proceed to the query loop.
    let handshake = async {
        let Some(frame) = read_next(&mut conn, idle_timeout, &mut shutdown).await? else {
            return io::Result::Ok(None); // disconnected before sending anything
        };
        let (user, client_minor, database) =
            match FrontendMessage::decode(&frame).map_err(io::Error::other)? {
                FrontendMessage::Startup {
                    major,
                    minor,
                    user,
                    database,
                } => {
                    if major != PROTOCOL_VERSION.0 {
                        conn.write_frame(
                            &error_response("unsupported protocol major version").encode()?,
                        )
                        .await?;
                        conn.flush_now().await?;
                        return Ok(None);
                    }
                    (user, minor, database)
                },
                // An out-of-band cancel request: trip the target connection's statement and
                // close — no response, the requester just disconnects (matching the cancel protocol).
                FrontendMessage::CancelRequest { pid, secret } => {
                    cancel::cancel(pid, secret);
                    return Ok(None);
                },
                _ => {
                    conn.write_frame(&error_response("expected Startup message").encode()?)
                        .await?;
                    conn.flush_now().await?;
                    return Ok(None);
                },
            };
        // Authenticate: SCRAM-SHA-256 when an `AuthStore` is configured, else trust-on-startup. A
        // failed/abandoned handshake drops the connection without reaching the query loop.
        match &auth {
            None => conn.write_frame(&BackendMessage::AuthOk.encode()?).await?,
            Some(store) => {
                if !authenticate(&mut conn, &user, store, idle_timeout, &mut shutdown).await? {
                    return Ok(None);
                }
            },
        }
        Ok(Some((user, client_minor, database)))
    };
    let negotiated = match handshake_timeout {
        Some(d) => match tokio::time::timeout(d, handshake).await {
            Ok(result) => result?,
            Err(_elapsed) => {
                tracing::debug!("closing connection: handshake not completed within timeout");
                return Ok(());
            },
        },
        None => handshake.await?,
    };
    let Some((user, client_minor, database)) = negotiated else {
        return Ok(());
    };
    // Resolve the connection's database: an empty startup database lands in the cluster default.
    // The connection binds to exactly this engine for its lifetime — it never touches another, so
    // databases are physically isolated. A request for a database that does not exist is fatal.
    let database = if database.is_empty() {
        cluster.default_database()
    } else {
        database
    };
    let engine = match cluster.open(&database) {
        Ok(Some(engine)) => engine,
        Ok(None) => {
            conn.write_frame(
                &error_response_coded(&format!("database \"{database}\" does not exist"), "3D000")
                    .encode()?,
            )
            .await?;
            conn.flush_now().await?;
            return Ok(());
        },
        Err(e) => {
            conn.write_frame(&error_response_coded(&e.to_string(), e.sqlstate()).encode()?)
                .await?;
            conn.flush_now().await?;
            return Ok(());
        },
    };
    deferred::connection_bound(&*engine);
    if let Some(reason) = cluster.superusers_only() {
        // An unreadable role catalog admits no one but the bootstrap superuser.
        let superuser = nusadb_sql::rbac::is_superuser_now(&*engine, &user).unwrap_or(false);
        if !superuser {
            conn.write_frame(&error_response_coded(&reason, "57P03").encode()?)
                .await?;
            conn.flush_now().await?;
            return Ok(());
        }
    }
    // Effective protocol minor for this connection: the lower of what the client asked for and what
    // this server supports. `typed >= 1` opts the client into the typed `RowDescriptionTyped`
    // metadata; `minor = 0` keeps the byte-identical 1.0 surface.
    let typed_row_description = client_minor.min(PROTOCOL_VERSION.1) >= 1;
    // `minor >= 2` additionally carries an ARRAY column's element type in its tag (protocol 1.2), so a
    // client decodes the elements at their real type rather than as text.
    let array_element_types = client_minor.min(PROTOCOL_VERSION.1) >= 2;
    // `minor >= 3` receives the notices a statement raises (protocol 1.3), each a `NoticeResponse`
    // ahead of the statement's completion. An older client never sees one.
    let notices_enabled = client_minor.min(PROTOCOL_VERSION.1) >= 3;
    // `minor >= 4` describes result columns with their source, nullability, type modifier and
    // identity flag, and a described statement with its parameter types and row (protocol 1.4).
    let column_meta = client_minor.min(PROTOCOL_VERSION.1) >= 4;

    // Register this connection's cancel token and hand the client its key. The token is
    // checked by the executor; the registration deregisters on drop at connection end.
    let cancel_token: nusadb_sql::cancel::CancelToken = Arc::new(AtomicBool::new(false));
    let (key, _registration) = cancel::register(Arc::clone(&cancel_token));
    // List the session in the server's session registry (`nusadb_sessions`) until it ends. Every
    // connection of one server shares its cluster, so the cluster's address names the server.
    // `nusadb_terminate_session` ends the connection through this hook: it stops the running
    // statement as a cancel does, marks the connection ending, and wakes the query loop if it waits
    // for the client.
    let terminating = Arc::new(AtomicBool::new(false));
    let terminate_wake = Arc::new(tokio::sync::Notify::new());
    let terminate = {
        let (terminating, wake, cancel) = (
            Arc::clone(&terminating),
            Arc::clone(&terminate_wake),
            Arc::clone(&cancel_token),
        );
        nusadb_sql::sessions::TerminateHook::new(move |stop_statement| {
            terminating.store(true, Ordering::Release);
            if stop_statement {
                cancel.store(true, Ordering::Relaxed);
            }
            // Wake every wait of the connection now, and leave a permit for the next one.
            wake.notify_waiters();
            wake.notify_one();
        })
    };
    #[cfg(test)]
    let terminate_on_read = terminate.clone();
    conn.terminating = Some(Arc::clone(&terminating));
    conn.terminate_wake = Some(Arc::clone(&terminate_wake));
    let session = nusadb_sql::sessions::register(nusadb_sql::sessions::SessionStart {
        pid: key.pid,
        server: Arc::as_ptr(&cluster).cast::<()>().addr(),
        user: user.clone(),
        database: database.clone(),
        client_addr: peer.map(|addr| addr.to_string()),
        cancel: Arc::clone(&cancel_token),
        terminate,
    });
    conn.write_frame(
        &BackendMessage::BackendKeyData {
            pid: key.pid,
            secret: key.secret,
        }
        .encode()?,
    )
    .await?;

    // Report the run-time parameters a client reads during startup (server_version, the encodings,
    // standard_conforming_strings, …) so drivers configure themselves without a round-trip query. The
    // values mirror the SQL `SHOW`/`current_setting` built-in defaults (honest engine version).
    for (name, value) in startup_parameter_status() {
        conn.write_frame(
            &BackendMessage::ParameterStatus {
                name: name.to_owned(),
                value: value.to_owned(),
            }
            .encode()?,
        )
        .await?;
    }

    conn.write_frame(&BackendMessage::ReadyForQuery(TxnStatus::Idle).encode()?)
        .await?;

    // --- Query loop (simple query + extended query) ---
    //
    // Extended query: `Parse` stores a prepared statement, `Bind` makes a portal,
    // `Describe`/`Execute` lazily run the portal once (caching its result) and stream it, and
    // `Sync` ends the pipeline with `ReadyForQuery`. After an error the server skips messages until
    // the next `Sync` (skip-until-Sync error semantics), tracked by `failed`.
    // Each prepared statement's SQL and the parameter type tags its `Parse` declared.
    let mut statements: HashMap<String, PreparedEntry> = HashMap::new();
    let mut portals = PortalStore::default();
    let mut failed = false;
    // Set while `failed` comes from the uncounted error of a portal that holds no statement and no
    // message skipped since has left out part of what the client sent (see `skips_a_statement`);
    // it holds the names whose `Close` was skipped since. The first such message counts that error
    // after all, so that it fails an open block.
    let mut empty_uncounted: Option<SkippedCloses> = None;
    // Per-connection `ON COMMIT` registry for temporary tables (`DELETE ROWS` / `DROP`). Populated
    // when such a table is created and consumed after each successful commit; the connection loop owns
    // it because it is the only place that observes every transaction boundary.
    let mut on_commit = OnCommitRegistry::default();
    // Per-connection session GUC store (session-state-over-wire): `SET name = value`
    // records here, `RESET` clears, `SHOW name` / `current_setting(name)` read it back. Scoped to this
    // connection so one client's settings never leak to another, and read into every statement so a
    // later `current_setting` reflects an earlier `SET`. Shared into each `spawn_blocking` task via the
    // `Arc`; statements on one connection run strictly serially, so the `Mutex` is never contended.
    let settings: Arc<std::sync::Mutex<HashMap<String, String>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    // This connection's temporary schema (non-durable, per-connection): named by the unique backend
    // pid so no two live connections collide, and never after a schema that already exists. Stamped into the GUC store under a reserved key so every
    // per-statement snapshot carries it — analysis (`EngineCatalog::temp_schema`) and execution (the
    // pinned session context read from the same snapshot) then agree which temp schema this connection
    // owns. A `CREATE TEMP TABLE` creates it on demand; the disconnect handler below drops it.
    let temp_schema_name = nusadb_sql::session_temp_schema_name(&*engine, key.pid);
    if let Ok(mut store) = settings.lock() {
        store.insert(
            nusadb_sql::CONNECTION_TEMP_SCHEMA_SETTING.to_owned(),
            temp_schema_name.clone(),
        );
        // The role the connection logged in as, which `SET ROLE` leaves unchanged.
        store.insert(
            nusadb_sql::CONNECTION_SESSION_USER_SETTING.to_owned(),
            user.clone(),
        );
        // The connection's process id, for `nusadb_backend_pid()` and `nusadb_sessions`.
        store.insert(
            nusadb_sql::CONNECTION_PID_SETTING.to_owned(),
            key.pid.to_string(),
        );
        if column_meta {
            store.insert(COLUMN_META_SETTING.to_owned(), String::new());
        }
    }
    // Per-connection plan cache: reuses a planned read query when the same SQL is issued again
    // and none of its tables changed schema. Scoped to this connection (hence this user), so a cached
    // plan — which bakes RLS predicates for the analyzing user — is never served across users.
    let mut plan_cache = nusadb_sql::PlanCache::new();
    // Per-connection open cursors (`DECLARE ... CURSOR`). Behind an `Arc<Mutex>` like `settings` so it
    // can be shared into each statement's `spawn_blocking` task; statements on one connection run
    // serially, so the lock is never contended. Private to this connection. A cursor without
    // `WITH HOLD` closes when its transaction ends (`settle_cursors_after_stmt`); a held one stays
    // open after its transaction commits.
    let cursors: Arc<std::sync::Mutex<nusadb_sql::CursorStore>> =
        Arc::new(std::sync::Mutex::new(nusadb_sql::CursorStore::new()));
    // Per-connection prepared statements (`PREPARE`/`EXECUTE`/`DEALLOCATE` as SQL). Shared into each
    // statement's task behind an `Arc<Mutex>` exactly like `cursors`, and private to this connection —
    // the SQL-level spelling of the extended-query protocol's per-connection Parse/Bind store.
    let prepared: Arc<std::sync::Mutex<nusadb_sql::PreparedStore>> =
        Arc::new(std::sync::Mutex::new(nusadb_sql::PreparedStore::new()));
    // Both stores together, for the extended-query paths that describe and buffer statements.
    let stores = SessionStores {
        cursors: Arc::clone(&cursors),
        prepared: Arc::clone(&prepared),
        in_flight: InFlight::default(),
    };
    // What the session holds in the engine, given back when the connection ends, whichever way it
    // ends (see `SessionTeardown`). It owns the explicit-transaction state across statements
    // (transaction-over-wire), which the simple- and extended-query paths both thread so that
    // `BEGIN ... COMMIT` spans either; keeping it there means the teardown always sees the block
    // that is open at the moment the connection ends.
    let mut teardown = SessionTeardown::new(
        Arc::clone(&engine),
        temp_schema_name.clone(),
        Arc::clone(&cancel_token),
        stores.in_flight.clone(),
    );
    let txn_state = &mut teardown.state;
    // LISTEN/NOTIFY (async pub/sub): this connection's notification mailbox. `LISTEN` subscribes its
    // pid in the process-global registry; a `NOTIFY` from any connection in the same database pushes a
    // `Notification` here, which the loop below drains and writes as a `NotificationResponse` while the
    // connection is idle. The registration removes the pid (and its subscriptions) when it ends.
    let (notif_tx, mut notif_rx) = tokio::sync::mpsc::unbounded_channel::<notify::Notification>();
    let _notif_registration = notify::register(key.pid, database.clone(), notif_tx);
    // NOTIFY is transactional, like the reference engine: a NOTIFY issued inside an explicit transaction is queued here
    // and delivered only when the transaction COMMITs; ROLLBACK (or ROLLBACK TO SAVEPOINT) discards
    // the queued notifications. Empty (and untouched) in autocommit, where NOTIFY delivers eagerly.
    let mut pending_notify = PendingNotifications::default();
    // Whether the statements of the extended-query pipeline since the last `Sync` share the
    // implicit transaction that `Sync` ends: opened by the first of them that runs outside a
    // transaction block with more of the pipeline after it, committed at `Sync`, rolled back there
    // after an error.
    let mut pipeline_implicit = false;
    // The messages of that implicit transaction so far, kept while none of its replies has been
    // sent, so that a write conflict can run it again (see `PipelineGroup`), and how many times
    // the current one has been run again.
    let mut group: Option<PipelineGroup> = None;
    let mut group_attempt = 0_u32;
    // When the first attempt of the current group began: the statement timeout of its retries
    // counts from there.
    let mut group_began: Option<tokio::time::Instant> = None;

    // `idle` is true whenever the connection sits at a `ReadyForQuery` boundary (after startup, a
    // simple query, or a `Sync`) — the only safe point to inject an unsolicited notification, never
    // mid-extended-query-pipeline. While idle the `select!` delivers a queued notification (then loops
    // back, still idle); otherwise it reads the next client frame.
    let mut idle = true;
    // The statement context of the connection, as the implicit transactions of a multi-statement
    // query and of a pipeline open and end in it.
    macro_rules! session_batch {
        () => {
            SimpleBatch {
                conn: &mut conn,
                engine: &engine,
                cluster: &cluster,
                database: &database,
                user: &user,
                pid: key.pid,
                cancel: &cancel_token,
                group_attempt,
                statement_timeout,
                typed: typed_row_description,
                array_elements: array_element_types,
                notices: notices_enabled,
                settings: &settings,
                cursors: &cursors,
                prepared: &prepared,
                in_flight: &stores.in_flight,
                temp_schema: &temp_schema_name,
                metrics: metrics.as_ref(),
                txn_state: &mut *txn_state,
                plan_cache: &mut plan_cache,
                on_commit: &mut on_commit,
                pending_notify: &mut pending_notify,
                portals: &mut portals,
            }
        };
    }
    // At the end of a pipeline group (its `Sync`, or the simple query that ends it): run the group
    // again when it failed on a write conflict the engine raised and none of its replies has been
    // sent, with the budget and back-off of the auto-commit retry, unless the attempt did something
    // a rollback does not undo (see `nusadb_sql::retry`). Its replies are dropped, the prepared
    // statements and portals are put back as they were when it began, and its messages are read
    // again. A cancel request, or the statement timeout counted from the group's first attempt,
    // stops the retries: the group then fails with `57014` instead of its conflict. Evaluates to
    // whether it ran the group again.
    macro_rules! replay_group {
        () => {{
            let mut replayed = false;
            if let Some(g) = group.take() {
                let conflict = conn
                    .first_error_since(g.mark)
                    .is_some_and(|code| code == "40001" || code == "40P01");
                // Asked whatever the outcome, so that what this attempt noted is forgotten.
                let lasting = nusadb_sql::retry::take_lasting_effect(&temp_schema_name);
                let budget = nusadb_sql::retry::budget(
                    settings
                        .lock()
                        .ok()
                        .and_then(|s| s.get(nusadb_sql::retry::MAX_AUTOCOMMIT_RETRIES).cloned())
                        .as_deref(),
                );
                if conflict
                    && !lasting
                    && group_attempt < budget
                    && matches!(*txn_state, TxnState::Auto)
                    && conn.output_in_hand(g.mark)
                {
                    let deadline = group_began.and_then(|began| {
                        effective_statement_timeout(&settings, statement_timeout)
                            .map(|timeout| began + timeout)
                    });
                    let delay = nusadb_sql::retry::back_off_delay(group_attempt + 1);
                    if pause_before_retry(delay, &cancel_token, deadline).await {
                        if conn.replay(g.mark, &g.frames) {
                            for (name, previous) in g.statements.into_iter().rev() {
                                match previous {
                                    Some(entry) => {
                                        statements.insert(name, entry);
                                    },
                                    None => {
                                        statements.remove(&name);
                                    },
                                }
                            }
                            portals = g.portals;
                            failed = false;
                            empty_uncounted = None;
                            group_attempt += 1;
                            replayed = true;
                        }
                    } else {
                        let cancelled = nusadb_sql::Error::Cancelled;
                        let reply =
                            error_response_coded(&cancelled.to_string(), cancelled.sqlstate());
                        conn.replace_error_since(g.mark, &reply.encode()?);
                    }
                }
            }
            if !replayed {
                group_attempt = 0;
                group_began = None;
            }
            replayed
        }};
    }
    // How many error replies the connection had sent at its last `ReadyForQuery`.
    let mut errors_at_ready = conn.error_replies();
    // End a request with `ReadyForQuery`. An error reply sent since the last one fails an open
    // transaction block, whichever path answered with it (a statement, `SET`, `SHOW`, a Bind or a
    // Describe, a refusal the server makes itself): later statements then get `25P02` until the
    // block ends, `COMMIT` rolls it back, and `ROLLBACK TO SAVEPOINT` recovers it. The reply to a
    // request that holds no statement is not counted, so it leaves the block as it was, unless the
    // server then skipped a message that left out part of what the client sent.
    macro_rules! ready_for_query {
        () => {{
            // Each statement path opens the transaction a `COMMIT AND CHAIN` asked for once it
            // has settled the old one; this only makes sure no request ends with one still due.
            *txn_state = begin_chained(engine.as_ref(), &settings, *txn_state);
            if conn.error_replies() != errors_at_ready {
                *txn_state = txn_state.aborted();
            }
            conn.write_frame(&BackendMessage::ReadyForQuery(txn_state.status()).encode()?)
                .await?;
            errors_at_ready = conn.error_replies();
        }};
    }
    // Whether the session registry already shows the connection waiting at this boundary.
    let mut listed_waiting = true;
    loop {
        // A session told to end closes before it reads another request; its block is rolled back
        // below.
        if conn.terminating() {
            conn.end_terminated().await?;
            break;
        }
        if idle && !listed_waiting {
            let (state, block_start) = waiting_state(*txn_state);
            session.waiting(state, block_start);
            listed_waiting = true;
        }
        // A session waiting inside a transaction block longer than its
        // `idle_in_transaction_session_timeout` is ended; its block is rolled back below.
        let idle_in_txn = if idle && txn_state.open_txn().is_some() {
            idle_in_transaction_timeout(&settings)
        } else {
            None
        };
        let frame = tokio::select! {
            () = terminate_wake.notified() => continue,
            () = sleep_for(idle_in_txn), if idle_in_txn.is_some() => {
                conn.write_frame(
                    &error_response_coded(
                        "terminating connection due to idle-in-transaction timeout",
                        "25P03", // idle_in_transaction_session_timeout
                    )
                    .encode()?,
                )
                .await?;
                break;
            },
            maybe_notif = notif_rx.recv(), if idle => {
                match maybe_notif {
                    Some(n) => {
                        conn.write_frame(
                            &BackendMessage::NotificationResponse {
                                pid: n.pid,
                                channel: n.channel,
                                payload: n.payload,
                            }
                            .encode()?,
                        )
                        .await?;
                        continue;
                    },
                    // The sender is only dropped when our own registration drops (connection end),
                    // which cannot happen while this loop runs; treat a close defensively as no-op.
                    None => continue,
                }
            },
            frame = read_next(&mut conn, idle_timeout, &mut shutdown) => frame?,
        };
        let Some(frame) = frame else { break };
        idle = false;
        if let Some(g) = group.as_mut()
            && !g.record(&conn, &frame)
        {
            group = None;
        }
        let message = FrontendMessage::decode(&frame).map_err(io::Error::other)?;
        // The error of a portal that holds no statement leaves an open block as it was only until
        // the server skips a message that leaves out part of what the client sent: then the error
        // counts after all, and the block fails at the `Sync`. A skipped `Close` that does not
        // count is noted, so that a later `Describe` or `Execute` of its name counts.
        if failed && let Some(closed) = empty_uncounted.as_mut() {
            if skips_a_statement(&message, &statements, &portals, closed) {
                conn.count_error_reply();
                empty_uncounted = None;
            } else if let FrontendMessage::Close { target, name } = &message {
                closed.note(*target, name);
            }
        }
        match message {
            FrontendMessage::Query { sql } => {
                // After an error the server skips every message up to `Sync`, a simple query too.
                if failed {
                    continue;
                }
                session.statement_started(&sql, block_start(*txn_state));
                listed_waiting = false;
                // A simple query runs in the unnamed portal, so the client's unnamed portal is gone.
                portals.portals.remove("");
                #[cfg(test)]
                fault::in_task(&sql);
                #[cfg(test)]
                fault::terminate_on_read(&sql, &terminate_on_read);
                // A session told to end after its request was read runs none of it, whichever
                // path it would take (statements, `COPY`, `LISTEN`/`NOTIFY`): the request fails
                // with `57P01`, the connection closes and its block rolls back.
                if conn.terminating() {
                    *txn_state = txn_state.aborted();
                    conn.end_terminated().await?;
                    break;
                }
                let pieces = nusadb_sql::split_statements(&sql);
                // A query that holds no statement gets its error and leaves an open block as it
                // was. Inside a pipeline it ends the pipeline's implicit transaction below
                // instead, as a query that succeeds would.
                if pieces.is_empty()
                    && !pipeline_implicit
                    && let Some(reply) = empty_query_reply(&sql)
                {
                    if let Some(m) = &metrics {
                        m.query(false);
                    }
                    conn.write_empty_query_error(&reply.encode()?).await?;
                    end_implicit_portals(&mut portals, *txn_state);
                    ready_for_query!();
                    idle = true;
                    continue;
                }
                // A simple query sent before the pipeline's `Sync` runs in the pipeline's implicit
                // transaction and ends it, as `Sync` would: committed when every statement
                // succeeded, rolled back with everything since the last `Sync` otherwise. A lone
                // `COPY` or `LISTEN`/`NOTIFY` runs below, in the same transaction.
                let own_path = pieces.len() == 1
                    && (copy_statement(&sql).is_some() || pubsub_statement(&sql).is_some());
                if pipeline_implicit && !own_path {
                    pipeline_implicit = false;
                    if !pieces.iter().all(|piece| replays_safely(piece)) {
                        group = None;
                    }
                    let mut batch = session_batch!();
                    run_simple_batch(&mut batch, &pieces, true).await?;
                    end_implicit_portals(&mut portals, *txn_state);
                    if replay_group!() {
                        continue;
                    }
                    ready_for_query!();
                    idle = true;
                    continue;
                }
                if own_path {
                    group = None;
                }
                if pieces.len() > 1 {
                    let mut batch = session_batch!();
                    run_simple_batch(&mut batch, &pieces, false).await?;
                    end_implicit_portals(&mut portals, *txn_state);
                    ready_for_query!();
                    idle = true;
                    continue;
                }
                if let Some(copy) = copy_statement(&sql) {
                    // COPY ... FROM STDIN / TO STDOUT drives the COPY sub-protocol. The table form
                    // does not pass through the RLS-aware analyzer, so refuse it on an RLS-enabled
                    // table for a non-superuser — fail closed, never bypass the policy. The query
                    // form (`COPY (<query>) TO STDOUT`) DOES go through analysis — which enforces
                    // per-table privileges and row-level security as the COPY user, exactly like a
                    // direct SELECT — so the flat table-level check (keyed on an empty table name
                    // for the query form) is neither applicable nor sufficient and is skipped here.
                    // Checked as the role the session currently acts as, so a `SET ROLE` does not
                    // leave COPY evaluating against the login role's privileges.
                    let copy_actor = effective_user(&user, &settings);
                    // Inside a transaction block COPY runs in the block's transaction, so it sees
                    // what the block created and is undone by its ROLLBACK.
                    let copy_txn = txn_state.open_txn();
                    // The gate opens a short read transaction; while the engine holds new
                    // transactions back for a checkpoint, take it on the blocking pool rather
                    // than parking this reactor thread.
                    let mut snapshot = settings_snapshot(&settings, &database);
                    stamp_transaction_state(engine.as_ref(), &mut snapshot, *txn_state);
                    let (copy, gate) =
                        if copy.query.is_some() || matches!(txn_state, TxnState::Failed { .. }) {
                            (copy, None)
                        } else if engine.admission_paused() {
                            let (engine, actor, session) =
                                (Arc::clone(&engine), copy_actor.clone(), snapshot.clone());
                            let fallback = copy.clone();
                            tokio::task::spawn_blocking(move || {
                                copy_rls_block(engine.as_ref(), copy, &session, &actor, copy_txn)
                            })
                            .await
                            .unwrap_or_else(|_| {
                                let denied = "could not verify access for COPY".to_owned();
                                (fallback, Some(denied))
                            })
                        } else {
                            copy_rls_block(engine.as_ref(), copy, &snapshot, &copy_actor, copy_txn)
                        };
                    let outcome = if matches!(txn_state, TxnState::Failed { .. }) {
                        Err((
                            "current transaction is aborted, commands ignored until end of \
                             transaction block"
                                .to_owned(),
                            "25P02".into(),
                        ))
                    } else if let Some(msg) = gate {
                        // The COPY access gate refuses on privilege / RLS / reserved-namespace
                        // grounds — an access-control refusal (`42501`), not an engine fault.
                        Err((msg, "42501".into()))
                    } else if matches!(copy.direction, nusadb_sql::ast::CopyDirection::From)
                        && copy.schema.as_deref() != Some(temp_schema_name.as_str())
                        && copy_txn.map_or_else(
                            || session_read_only(&snapshot),
                            |txn| read_only::is_read_only(engine.as_ref(), txn),
                        )
                    {
                        // A read-only transaction loads only into a temporary table: refused
                        // before the client starts sending data.
                        let refused = read_only::refusal("COPY FROM");
                        Err((refused.to_string(), refused.code()))
                    } else {
                        match copy.direction {
                            nusadb_sql::ast::CopyDirection::From => {
                                handle_copy_in(
                                    &mut conn,
                                    &engine,
                                    copy,
                                    idle_timeout,
                                    &mut shutdown,
                                    copy_from_max_bytes,
                                    &copy_actor,
                                    snapshot,
                                    txn_state.open_txn(),
                                    &stores.in_flight,
                                )
                                .await?
                            },
                            nusadb_sql::ast::CopyDirection::To => {
                                handle_copy_out(
                                    &mut conn,
                                    &engine,
                                    copy,
                                    &copy_actor,
                                    snapshot,
                                    txn_state.open_txn(),
                                    &stores.in_flight,
                                )
                                .await?
                            },
                        }
                    };
                    if let Some(m) = &metrics {
                        m.query(outcome.is_ok());
                    }
                    // A COPY inside a transaction block is one of its statements: it dirties the
                    // block, and a failure aborts it like any other statement's would.
                    if let TxnState::Active { txn, isolation, started, .. } = *txn_state {
                        *txn_state = if outcome.is_ok() {
                            TxnState::Active {
                                txn,
                                dirty: true,
                                isolation,
                                started,
                            }
                        } else {
                            TxnState::Failed { txn, isolation, started }
                        };
                    }
                    match outcome {
                        Ok(count) => {
                            conn.write_frame(&command_complete(&format!("COPY {count}")).encode()?)
                                .await?;
                        },
                        Err((message, code)) => {
                            conn.write_frame(&error_response_coded(&message, &code).encode()?)
                                .await?;
                        },
                    }
                } else if let Some(stmt) = pubsub_statement(&sql) {
                    // A transaction that ran LISTEN/UNLISTEN/NOTIFY cannot be prepared: its
                    // effects belong to this connection, which the prepared transaction leaves.
                    if in_transaction_block(txn_state)
                        && let Ok(mut store) = settings.lock()
                    {
                        store.insert(TXN_PUBSUB_SETTING.to_owned(), "1".to_owned());
                    }
                    // LISTEN / UNLISTEN / NOTIFY (async pub/sub): intercepted here because the channel
                    // registry spans connections and lives in the wire server, not the SQL engine. The
                    // reply is a bare command tag; any actual notification arrives asynchronously via
                    // the `select!` above. NOTIFY inside a transaction is queued in `pending_notify`
                    // and flushed on COMMIT below (transactional NOTIFY).
                    let ok = handle_pubsub(
                        &mut conn,
                        key.pid,
                        &database,
                        txn_state.notify_phase(),
                        &mut pending_notify,
                        stmt,
                    )
                    .await?;
                    if let Some(m) = &metrics {
                        m.query(ok);
                    }
                } else {
                    // Classify a transaction-control statement before the SQL text is moved into the
                    // streaming call, and note whether a transaction was actually open: a COMMIT of an
                    // *active* transaction flushes the queued NOTIFYs, but a COMMIT of a *failed* one
                    // rolls back (so it must discard them instead).
                    let control = txn_control_kind(&sql);
                    let was_active = matches!(txn_state, TxnState::Active { .. });
                    // Capture the transaction state and any `ON COMMIT` registration before `sql` is
                    // moved into the streaming call, so the temp-table hook can fire after the commit.
                    let old_state = *txn_state;
                    let on_commit_create = detect_on_commit_create(&sql, &temp_schema_name);
                    // Stream the result's rows to the socket as they are produced:
                    // `RowDescription`, then each `DataRow` as the executor yields it, then
                    // `CommandComplete` — bounding the wire layer's memory to the channel capacity
                    // instead of buffering the whole result set. The frame sequence and bytes are
                    // identical to the buffered path.
                    clear_cancel(&cancel_token, group_attempt, conn.terminating());
                    let (ok, new_state, new_cache) = stream_query_to_conn(
                        &mut conn,
                        &engine,
                        &cluster,
                        &database,
                        sql,
                        &BoundParams::default(), // simple query: no bound parameters
                        user.clone(),
                        Arc::clone(&cancel_token),
                        statement_timeout,
                        &mut *txn_state,
                        typed_row_description,
                        array_element_types,
                        notices_enabled,
                        plan_cache,
                        &settings,
                        &cursors,
                        &prepared,
                        false, // simple query sends its own RowDescription
                        &stores.in_flight,
                    )
                    .await?;
                    *txn_state = new_state;
                    plan_cache = new_cache;
                    settle_cursors_after_stmt(&cursors, control.as_ref(), ok, old_state, new_state);
                    settle_portals_after_stmt(
                        &mut portals,
                        control.as_ref(),
                        ok,
                        old_state,
                        new_state,
                    );
                    // Fire any temporary-table ON COMMIT actions this commit triggered, before the
                    // `ReadyForQuery` boundary so a following statement observes the effect.
                    let on_commit_fire = on_commit_after_stmt(
                        &mut on_commit,
                        engine.as_ref(),
                        on_commit_create,
                        control.as_ref(),
                        ok,
                        old_state,
                        new_state,
                    );
                    fire_on_commit_actions(
                        &engine,
                        &database,
                        &effective_user(&user, &settings),
                        &settings,
                        on_commit_fire,
                        &mut on_commit,
                    )
                    .await;
                    // Apply the queued-NOTIFY effect of a transaction-control statement that ran ok.
                    if ok {
                        match control {
                            Some(TxnControl::Commit) if was_active => {
                                pending_notify.flush(key.pid, &database);
                            },
                            // COMMIT of a failed transaction is a rollback; ROLLBACK and a fresh BEGIN
                            // both drop anything queued.
                            Some(
                                TxnControl::Commit
                                | TxnControl::Rollback
                                | TxnControl::Begin
                                | TxnControl::Prepare,
                            ) => {
                                pending_notify.discard();
                            },
                            Some(TxnControl::Savepoint(name)) => pending_notify.savepoint(name),
                            Some(TxnControl::Release(name)) => pending_notify.release(&name),
                            Some(TxnControl::RollbackTo(name)) => pending_notify.rollback_to(&name),
                            None => {},
                        }
                    }
                    *txn_state = begin_chained(engine.as_ref(), &settings, *txn_state);
                    if let Some(m) = &metrics {
                        m.query(ok);
                    }
                }
                // A lone `COPY` or `LISTEN`/`NOTIFY` ran in the pipeline's implicit transaction.
                if pipeline_implicit {
                    pipeline_implicit = false;
                    let commit = matches!(*txn_state, TxnState::Active { .. });
                    let mut batch = session_batch!();
                    end_implicit(&mut batch, commit).await?;
                }
                end_implicit_portals(&mut portals, *txn_state);
                ready_for_query!();
                idle = true;
            },
            FrontendMessage::Parse {
                name,
                sql,
                param_types,
            } => {
                if failed {
                    continue;
                }
                if let Some(g) = group.as_mut() {
                    g.statements.push((name.clone(), statements.get(&name).cloned()));
                }
                statements.insert(name, (sql, param_types));
                conn.write_frame(&BackendMessage::ParseComplete.encode()?)
                    .await?;
            },
            FrontendMessage::Bind {
                portal,
                statement,
                params,
                result_formats,
            } => {
                if failed {
                    continue;
                }
                if let Some((sql, types)) = statements.get(&statement) {
                    portals.bind(
                        portal,
                        Portal {
                            sql: sql.clone(),
                            params: BoundParams {
                                values: params,
                                types: types.clone(),
                            },
                            result_formats,
                            result: None,
                            serial: 0,
                        },
                    );
                    conn.write_frame(&BackendMessage::BindComplete.encode()?)
                        .await?;
                } else {
                    let msg = format!("unknown prepared statement {statement:?}");
                    fail_coded(&mut conn, &mut failed, &msg, INVALID_SQL_STATEMENT_NAME).await?;
                }
            },
            FrontendMessage::Describe { target, name } => {
                if failed {
                    continue;
                }
                let described = match target {
                    DescribeTarget::Statement => statements.get(&name).map(|(sql, _)| sql),
                    DescribeTarget::Portal => portals.portals.get(&name).map(|p| &p.sql),
                };
                if let Some(sql) = described {
                    session.statement_started(sql, block_start(*txn_state));
                    listed_waiting = false;
                }
                // A portal that holds no statement is answered with the error its `Execute`
                // would give, which leaves an open block as it was unless a message skipped after
                // it leaves out part of what the client sent (see `skips_a_statement`).
                if matches!(target, DescribeTarget::Portal)
                    && let Some(reply) = portals
                        .portals
                        .get(&name)
                        .filter(|p| p.result.is_none())
                        .and_then(|p| empty_query_reply(&p.sql))
                {
                    if let Some(m) = &metrics {
                        m.query(false);
                    }
                    failed = true;
                    empty_uncounted = Some(SkippedCloses::default());
                    conn.write_empty_query_error(&reply.encode()?).await?;
                    continue;
                }
                match target {
                    DescribeTarget::Statement => {
                        if let Some((sql, declared)) = statements.get(&name) {
                            // Report the real number of `$n` placeholders, not a hard-coded 0.
                            // A statement that fails to parse describes as 0 params — its parse
                            // error surfaces later at Execute. Row metadata stays per-portal (NoData).
                            let count = match parse(sql).ok().map(|stmt| parameter_count(&stmt)) {
                                None => 0,
                                Some(n) => {
                                    if let Ok(c) = u16::try_from(n) {
                                        c
                                    } else {
                                        // More `$n` placeholders than the wire's u16 count can
                                        // carry: fail cleanly rather than silently saturating to
                                        // u16::MAX, which would under-report the real count.
                                        let msg = format!(
                                            "prepared statement {name:?} declares {n} parameters, \
                                             exceeding the protocol limit of {}",
                                            u16::MAX
                                        );
                                        fail_coded(
                                            &mut conn,
                                            &mut failed,
                                            &msg,
                                            PROGRAM_LIMIT_EXCEEDED,
                                        )
                                        .await?;
                                        // Like any Describe error, it fails an open block.
                                        *txn_state = txn_state.aborted();
                                        continue;
                                    }
                                },
                            };
                            if column_meta {
                                // Protocol 1.4: each parameter's type, then the row the
                                // statement returns, when analysis without values settles them.
                                let (types, row) = describe_statement(
                                    &engine,
                                    sql,
                                    declared,
                                    count,
                                    &stores,
                                    &effective_user(&user, &settings),
                                    &settings.lock().map(|g| g.clone()).unwrap_or_default(),
                                    *txn_state,
                                )
                                .await;
                                conn.write_frame(
                                    &BackendMessage::ParameterDescriptionTyped { types }.encode()?,
                                )
                                .await?;
                                let msg = row.map_or(BackendMessage::NoData, |columns| {
                                    BackendMessage::RowDescriptionMeta { columns }
                                });
                                conn.write_frame(&msg.encode()?).await?;
                            } else {
                                conn.write_frame(
                                    &BackendMessage::ParameterDescription { count }.encode()?,
                                )
                                .await?;
                                conn.write_frame(&BackendMessage::NoData.encode()?).await?;
                            }
                        } else {
                            let msg = format!("unknown prepared statement {name:?}");
                            fail_coded(&mut conn, &mut failed, &msg, INVALID_SQL_STATEMENT_NAME)
                                .await?;
                        }
                    },
                    // Plan-only: report the row shape without executing (side effects wait for
                    // Execute).
                    DescribeTarget::Portal => match describe_portal(
                        &engine,
                        &portals.portals,
                        &stores,
                        &name,
                        &effective_user(&user, &settings),
                        &settings.lock().map(|g| g.clone()).unwrap_or_default(),
                        *txn_state,
                        column_meta,
                    )
                    .await
                    {
                        Ok((columns, _types, _)) if columns.is_empty() => {
                            conn.write_frame(&BackendMessage::NoData.encode()?).await?;
                        },
                        Ok((columns, types, origins)) => {
                            // At protocol minor >= 1 emit the typed metadata when types are known
                            // (a Describe-before-Execute resolves them from the plan); otherwise the
                            // classic names-only RowDescription (byte-identical to 1.0). At minor
                            // >= 4, the column metadata of protocol 1.4.
                            let msg = if column_meta {
                                BackendMessage::RowDescriptionMeta {
                                    columns: columns
                                        .iter()
                                        .enumerate()
                                        .map(|(i, name)| {
                                            described_column(
                                                name,
                                                types.get(i).copied(),
                                                origins.get(i).and_then(Option::as_ref),
                                            )
                                        })
                                        .collect(),
                                }
                            } else if typed_row_description && columns.len() == types.len() {
                                BackendMessage::RowDescriptionTyped {
                                    columns: columns
                                        .into_iter()
                                        .zip(types)
                                        .map(|(name, ty)| (name, type_tag_for(ty, array_element_types)))
                                        .collect(),
                                }
                            } else {
                                BackendMessage::RowDescription { columns }
                            };
                            conn.write_frame(&msg.encode()?).await?;
                        },
                        Err((msg, code)) => {
                            // The statement is answered here, with its error: the pipeline's
                            // Execute of it is skipped.
                            if let Some(m) = &metrics {
                                m.query(false);
                            }
                            fail_coded(&mut conn, &mut failed, &msg, &code).await?;
                        },
                    },
                }
                // A Describe that failed inside a transaction block aborts the block, exactly as a
                // failed Execute does: the client saw an error, so later statements must not run.
                if failed {
                    *txn_state = txn_state.aborted();
                }
            },
            FrontendMessage::Execute { portal, max_rows } => {
                if failed {
                    continue;
                }
                // While the server runs a group again, a cancel request that came between its
                // statements stops it before the next one runs.
                if group_attempt > 0 && cancel_token.load(Ordering::Relaxed) {
                    let cancelled = nusadb_sql::Error::Cancelled;
                    fail_coded(
                        &mut conn,
                        &mut failed,
                        &cancelled.to_string(),
                        cancelled.sqlstate(),
                    )
                    .await?;
                    continue;
                }
                #[cfg(test)]
                if let Some(p) = portals.portals.get(&portal) {
                    fault::terminate_on_read(&p.sql, &terminate_on_read);
                }
                clear_cancel(&cancel_token, group_attempt, conn.terminating());
                // The same for an `Execute`, before either the streaming or the buffered path
                // (a row limit or a binary result) can start its statement.
                if conn.terminating() {
                    *txn_state = txn_state.aborted();
                    conn.end_terminated().await?;
                    break;
                }
                if let Some(p) = portals.portals.get(&portal) {
                    session.statement_started(&p.sql, block_start(*txn_state));
                    listed_waiting = false;
                }
                // A portal that holds no statement gets its error, and the messages up to `Sync`
                // are skipped as after any error. An open block is left as it was unless one of
                // them leaves out part of what the client sent (see `skips_a_statement`).
                if let Some(reply) = portals
                    .portals
                    .get(&portal)
                    .filter(|p| p.result.is_none())
                    .and_then(|p| empty_query_reply(&p.sql))
                {
                    if let Some(m) = &metrics {
                        m.query(false);
                    }
                    failed = true;
                    empty_uncounted = Some(SkippedCloses::default());
                    conn.write_empty_query_error(&reply.encode()?).await?;
                    continue;
                }
                let fresh = portals
                    .portals
                    .get(&portal)
                    .filter(|p| p.result.is_none())
                    .map(|p| p.sql.clone());
                if let Some(sql) = fresh {
                    let control = txn_control_kind(&sql);
                    if !replays_safely(&sql) {
                        group = None;
                    }
                    if pipeline_implicit {
                        match control {
                            // `BEGIN` makes the implicit transaction a transaction block that
                            // keeps the statements already run in it.
                            Some(TxnControl::Begin) => {
                                let plain = matches!(
                                    parse(&sql),
                                    Ok(nusadb_sql::ast::Statement::BeginTransaction(b))
                                        if b.is_default()
                                );
                                if plain {
                                    pipeline_implicit = false;
                                    conn.write_frame(&command_complete("BEGIN").encode()?)
                                        .await?;
                                    if let Some(p) = portals.portals.get_mut(&portal) {
                                        p.result = Some(PortalResult {
                                            columns: Vec::new(),
                                            rows: VecDeque::new(),
                                            tag: String::new(),
                                            completed: true,
                                            notices: Vec::new(),
                                        });
                                    }
                                } else {
                                    let msg = "transaction characteristics must be set before \
                                               any statement; put BEGIN with options first in \
                                               the pipeline";
                                    fail_coded(&mut conn, &mut failed, msg, "25001").await?;
                                    *txn_state = txn_state.aborted();
                                }
                                continue;
                            },
                            Some(
                                TxnControl::Savepoint(_)
                                | TxnControl::Release(_)
                                | TxnControl::RollbackTo(_)
                                | TxnControl::Prepare,
                            ) => {
                                let e = needs_block(control.as_ref());
                                fail_coded(&mut conn, &mut failed, &e.to_string(), &e.code())
                                    .await?;
                                *txn_state = txn_state.aborted();
                                continue;
                            },
                            // `AND CHAIN` needs a transaction block, which this is not.
                            Some(ref c @ (TxnControl::Commit | TxnControl::Rollback))
                                if chain_requested(&sql) =>
                            {
                                let e = chain_refusal(c);
                                fail_coded(&mut conn, &mut failed, &e.to_string(), &e.code())
                                    .await?;
                                *txn_state = txn_state.aborted();
                                continue;
                            },
                            // `COMMIT` and `ROLLBACK` end it, and run as they do in a block.
                            Some(TxnControl::Commit | TxnControl::Rollback) => {
                                pipeline_implicit = false;
                            },
                            None => {},
                        }
                    } else if control.is_none()
                        && matches!(*txn_state, TxnState::Auto)
                        && joins_pipeline_transaction(&sql)
                        // A statement whose `Sync` follows it is the whole pipeline: it runs as a
                        // statement on its own, which is the same all or nothing.
                        && !conn.sync_is_next()
                    {
                        let mark = conn.output_mark();
                        let mut batch = session_batch!();
                        if !begin_implicit(&mut batch).await? {
                            failed = true;
                            continue;
                        }
                        pipeline_implicit = true;
                        if group_attempt == 0 {
                            group_began = Some(tokio::time::Instant::now());
                        }
                        // Start clean: only what this attempt does may keep it from running again.
                        let _ = nusadb_sql::retry::take_lasting_effect(&temp_schema_name);
                        group = replays_safely(&sql).then(|| PipelineGroup {
                            frames: vec![frame.clone()],
                            bytes: frame.payload.len(),
                            mark,
                            portals: portals.clone(),
                            statements: Vec::new(),
                        });
                    }
                }
                // A fresh fetch-all `Execute` (`max_rows == 0`) over a text-format portal
                // streams its rows straight to the socket instead of
                // materializing the whole result set in memory first — this closes the driver
                // fetch-all OOM. Anything else (already executed, paginated `max_rows > 0`, or a
                // binary result format we cannot stream text for) keeps the buffered
                // materialize-then-drain path below unchanged.
                let stream_job = (max_rows == 0)
                    .then(|| portals.portals.get(&portal))
                    .flatten()
                    .filter(|p| p.result.is_none() && p.result_formats.iter().all(|&f| f == 0))
                    .map(|p| (p.sql.clone(), p.params.clone()));
                if let Some((sql, params)) = stream_job {
                    portals.note_first_run(&portal);
                    let old_state = *txn_state;
                    let on_commit_control = txn_control_kind(&sql);
                    let on_commit_create = detect_on_commit_create(&sql, &temp_schema_name);
                    let (ok, new_state, new_cache) = stream_query_to_conn(
                        &mut conn,
                        &engine,
                        &cluster,
                        &database,
                        sql,
                        &params,
                        user.clone(),
                        Arc::clone(&cancel_token),
                        statement_timeout,
                        &mut *txn_state,
                        typed_row_description,
                        array_element_types,
                        notices_enabled,
                        plan_cache,
                        &settings,
                        &cursors,
                        &prepared,
                        true, // portal path: `Describe` already sent `RowDescription`
                        &stores.in_flight,
                    )
                    .await?;
                    *txn_state = new_state;
                    plan_cache = new_cache;
                    settle_cursors_after_stmt(
                        &cursors,
                        on_commit_control.as_ref(),
                        ok,
                        old_state,
                        new_state,
                    );
                    let on_commit_fire = on_commit_after_stmt(
                        &mut on_commit,
                        engine.as_ref(),
                        on_commit_create,
                        on_commit_control.as_ref(),
                        ok,
                        old_state,
                        new_state,
                    );
                    fire_on_commit_actions(
                        &engine,
                        &database,
                        &effective_user(&user, &settings),
                        &settings,
                        on_commit_fire,
                        &mut on_commit,
                    )
                    .await;
                    if let Some(m) = &metrics {
                        m.query(ok);
                    }
                    if ok {
                        // Mark the portal drained so a re-`Execute` before `Sync` is a no-op
                        // rather than re-running the query against the (now advanced) transaction.
                        if let Some(p) = portals.portals.get_mut(&portal) {
                            p.result = Some(PortalResult {
                                columns: Vec::new(),
                                rows: VecDeque::new(),
                                tag: String::new(),
                                completed: true,
                                notices: Vec::new(),
                            });
                        }
                    } else {
                        // The stream already wrote its `ErrorResponse`; enter the failed state so
                        // frames up to the next `Sync` are skipped (matching the buffered error
                        // path). Leave `result` unset so a post-`Sync` re-`Execute` re-runs.
                        failed = true;
                    }
                    settle_portals_after_stmt(
                        &mut portals,
                        on_commit_control.as_ref(),
                        ok,
                        old_state,
                        new_state,
                    );
                    *txn_state = begin_chained(engine.as_ref(), &settings, *txn_state);
                    continue;
                }
                // Count the query exactly once — on the execution itself, not on every `Execute` of
                // the same portal (a re-`Execute` after the rows were drained must not re-count).
                let already_executed = portals
                    .portals
                    .get(&portal)
                    .is_some_and(|p| p.result.is_some());
                // The portal's SQL, captured only on the first (real) execution, drives the ON COMMIT
                // temp-table hook after the commit.
                let on_commit_sql = (!already_executed)
                    .then(|| portals.portals.get(&portal).map(|p| p.sql.clone()))
                    .flatten();
                if on_commit_sql.is_some() {
                    portals.note_first_run(&portal);
                }
                let old_state = *txn_state;
                let (executed, new_state, raised) = ensure_executed(
                    &engine,
                    &cluster,
                    &database,
                    &mut portals.portals,
                    &portal,
                    &user,
                    Arc::clone(&cancel_token),
                    statement_timeout,
                    *txn_state,
                    &settings,
                    &stores,
                    notices_enabled,
                )
                .await;
                *txn_state = new_state;
                // Only a failed statement's notices are left here, to go right before its error;
                // a successful one's are sent by `drain_portal` right before its completion.
                for notice in raised {
                    conn.write_frame(&notice.encode()?).await?;
                }
                let control = on_commit_sql.as_deref().and_then(txn_control_kind);
                settle_cursors_after_stmt(
                    &cursors,
                    control.as_ref(),
                    executed.is_ok(),
                    old_state,
                    new_state,
                );
                if let Some(sql) = on_commit_sql {
                    let on_commit_fire = on_commit_after_stmt(
                        &mut on_commit,
                        engine.as_ref(),
                        detect_on_commit_create(&sql, &temp_schema_name),
                        txn_control_kind(&sql).as_ref(),
                        executed.is_ok(),
                        old_state,
                        new_state,
                    );
                    fire_on_commit_actions(
                        &engine,
                        &database,
                        &effective_user(&user, &settings),
                        &settings,
                        on_commit_fire,
                        &mut on_commit,
                    )
                    .await;
                }
                let ok = executed.is_ok();
                match executed {
                    Ok(_columns) => {
                        if !already_executed && let Some(m) = &metrics {
                            m.query(true);
                        }
                        if let Some(p) = portals.portals.get_mut(&portal) {
                            for msg in drain_portal(p, max_rows) {
                                conn.write_frame(&msg.encode()?).await?;
                            }
                        }
                    },
                    Err((msg, code)) => {
                        if !already_executed && let Some(m) = &metrics {
                            m.query(false);
                        }
                        fail_coded(&mut conn, &mut failed, &msg, &code).await?;
                    },
                }
                settle_portals_after_stmt(&mut portals, control.as_ref(), ok, old_state, new_state);
                *txn_state = begin_chained(engine.as_ref(), &settings, *txn_state);
            },
            FrontendMessage::Sync => {
                // The pipeline's implicit transaction commits, or rolls back after an error, so
                // the statements since the last `Sync` take effect together or not at all.
                if pipeline_implicit {
                    pipeline_implicit = false;
                    let commit = !failed && matches!(*txn_state, TxnState::Active { .. });
                    let mut batch = session_batch!();
                    end_implicit(&mut batch, commit).await?;
                }
                end_implicit_portals(&mut portals, *txn_state);
                if replay_group!() {
                    continue;
                }
                failed = false;
                empty_uncounted = None;
                ready_for_query!();
                idle = true;
            },
            FrontendMessage::Close { target, name } => {
                if failed {
                    continue;
                }
                match target {
                    DescribeTarget::Statement => {
                        if let Some(g) = group.as_mut() {
                            g.statements.push((name.clone(), statements.get(&name).cloned()));
                        }
                        statements.remove(&name);
                    },
                    DescribeTarget::Portal => {
                        portals.portals.remove(&name);
                    },
                }
                conn.write_frame(&BackendMessage::CloseComplete.encode()?)
                    .await?;
            },
            // COPY and SASL messages are consumed by their own handlers (`handle_copy_in` /
            // `authenticate`); any that arrive outside that exchange are stray (e.g. a client error)
            // and are harmlessly dropped — each frame is length-delimited, so ignoring one cannot
            // desync the stream.
            FrontendMessage::CopyData { .. }
            | FrontendMessage::CopyDone
            | FrontendMessage::CopyFail { .. }
            | FrontendMessage::SaslInitialResponse { .. }
            | FrontendMessage::SaslResponse { .. }
            // A CancelRequest is only meaningful as the first frame of a fresh connection; one
            // arriving mid-session is stray and harmlessly ignored.
            | FrontendMessage::CancelRequest { .. } => {},
            // Terminate ends the session normally; Startup mid-session is a
            // protocol violation we treat as termination rather than crash.
            FrontendMessage::Terminate | FrontendMessage::Startup { .. } => break,
        }
    }

    // The connection is ending: push out anything still queued (e.g. a response to the frame that
    // preceded `Terminate`) before the socket drops.
    conn.flush_now().await?;

    // Roll back the block left open, if any, drop the temporary schema and release the advisory
    // locks, and wait for that to finish. Every other way out of this function leaves the same
    // work to the guard's `Drop`.
    teardown.finish().await;
    Ok(())
}

/// Gives back what a session holds in the engine when its connection ends, however it ends.
///
/// The connection task owns one, and the query loop keeps the session's transaction state in it,
/// so it always knows the block open at this moment. What it gives back: that block, rolled back
/// (with the row locks it holds); the connection's temporary schema and every table in it; and the
/// advisory locks keyed by that schema's name. A transaction the session prepared for two-phase
/// commit is not touched: `PREPARE TRANSACTION` hands it off and leaves the session in autocommit.
///
/// The ordinary end of the query loop calls [`finish`](Self::finish) and waits for the work. Every
/// other way out drops the guard instead: an I/O or protocol error returned early, a panic anywhere
/// in the task, or the task being aborted by a shutdown that stopped waiting for it. `Drop` cannot
/// wait and must not block the reactor, so it hands the same work to the blocking pool and returns.
/// The work is best-effort: a failure is logged or ignored, never raised, and a session that made
/// no temporary table and holds nothing finds nothing to do.
struct SessionTeardown {
    engine: Arc<dyn StorageEngine>,
    temp_schema: String,
    cancel: nusadb_sql::cancel::CancelToken,
    in_flight: InFlight,
    /// The connection's transaction state, threaded through the query loop by reference.
    state: TxnState,
    /// Set once the work has been handed out, so it runs exactly once.
    done: bool,
}

impl SessionTeardown {
    const fn new(
        engine: Arc<dyn StorageEngine>,
        temp_schema: String,
        cancel: nusadb_sql::cancel::CancelToken,
        in_flight: InFlight,
    ) -> Self {
        Self {
            engine,
            temp_schema,
            cancel,
            in_flight,
            state: TxnState::Auto,
            done: false,
        }
    }

    /// The cleanup, the first time it is asked for.
    fn take_work(&mut self) -> Option<impl FnOnce() + Send + 'static> {
        if std::mem::replace(&mut self.done, true) {
            return None;
        }
        let engine = Arc::clone(&self.engine);
        let temp_schema = std::mem::take(&mut self.temp_schema);
        let cancel = Arc::clone(&self.cancel);
        let in_flight = self.in_flight.clone();
        let open = self.state.open_txn();
        Some(move || {
            // A task aborted while it waited on the blocking pool leaves that statement running in
            // the session's transaction. Ask it to stop and wait until it has, so the rollback
            // below never runs alongside a statement of the same transaction.
            cancel.store(true, Ordering::Relaxed);
            let _idle = in_flight.enter();
            if let Some(txn) = open {
                let _ = deferred::rollback(engine.as_ref(), txn);
            }
            drop_temp_schema(engine.as_ref(), &temp_schema);
            nusadb_sql::release_advisory_locks(&temp_schema);
        })
    }

    /// Run the cleanup on the blocking pool and wait for it.
    async fn finish(mut self) {
        if let Some(work) = self.take_work() {
            let _ = tokio::task::spawn_blocking(work).await;
        }
    }
}

impl Drop for SessionTeardown {
    fn drop(&mut self) {
        let Some(work) = self.take_work() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            // Not awaited: the connection is already gone, and nothing here may wait. A runtime
            // that is shutting down may never run it, but then the process is ending and an
            // unfinished transaction does not survive a restart.
            Ok(runtime) => drop(runtime.spawn_blocking(work)),
            // Outside any runtime there is no reactor to keep free.
            Err(_) => work(),
        }
    }
}

/// Held by a blocking-pool job for as long as it works in a connection's transaction, so the
/// connection's teardown can wait for it. Uncontended in normal operation: a connection runs one
/// statement at a time, and its teardown only competes with a job when the task was aborted
/// while waiting on one.
#[derive(Clone, Debug, Default)]
struct InFlight(Arc<std::sync::Mutex<()>>);

impl InFlight {
    /// Mark the current job as working in the connection's transaction until the guard drops. A
    /// job that panicked while holding it poisons nothing that matters, so poison is ignored.
    fn enter(&self) -> std::sync::MutexGuard<'_, ()> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Rolls back a transaction a statement began for itself when the statement unwinds before ending
/// it, so a panic cannot leave that transaction active in the engine, with the row locks it took,
/// for the rest of the process. On every ordinary path the statement commits or rolls back on its
/// own and the guard does nothing.
struct RollbackOnUnwind<'a> {
    engine: &'a dyn StorageEngine,
    txn: TxnId,
}

impl<'a> RollbackOnUnwind<'a> {
    const fn new(engine: &'a dyn StorageEngine, txn: TxnId) -> Self {
        Self { engine, txn }
    }
}

impl Drop for RollbackOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = deferred::rollback(self.engine, self.txn);
        }
    }
}

/// Log a panic caught while a statement ran. The statement reports `XX000` to its client.
fn log_statement_panic(payload: &(dyn std::any::Any + Send)) {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    tracing::error!(panic = message, "a statement panicked; it fails with XX000");
}

/// Drop a connection's temporary schema on disconnect — best-effort, in a fresh transaction.
///
/// A no-op when the schema was never created (no `CREATE TEMP TABLE` ran). Any error is rolled back
/// and swallowed: a connection teardown must not surface a failure, and a leaked non-durable schema
/// is reclaimed on the next restart regardless (it never reaches the WAL or checkpoint).
fn drop_temp_schema(engine: &dyn StorageEngine, name: &str) {
    // The same teardown as `DROP SCHEMA ... CASCADE`: every temporary table with its foreign keys
    // (one into a permanent table included), triggers, policies and other catalog rows. A temp
    // schema name is minted from a counter that restarts with the process, so a row left behind
    // here could be inherited by a later session handed the same name.
    if let Err(e) = nusadb_sql::drop_temp_schema(engine, name) {
        tracing::warn!(schema = %name, error = %e, "failed to drop temporary schema on disconnect");
    }
}

/// If `sql` is a `COPY ... FROM STDIN` / `TO STDOUT`, parse and return it; otherwise `None` (the
/// normal execute path handles every other statement). The cheap prefix check avoids parsing every
/// simple query twice.
fn copy_statement(sql: &str) -> Option<nusadb_sql::ast::Copy> {
    if !nusadb_sql::skip_leading_comments(sql)
        .get(..4)?
        .eq_ignore_ascii_case("copy")
    {
        return None;
    }
    match parse(sql) {
        Ok(nusadb_sql::ast::Statement::Copy(copy)) => Some(copy),
        _ => None,
    }
}

/// If `sql` is a `LISTEN` / `UNLISTEN` / `NOTIFY` statement, parse and return it; otherwise `None`
/// (the normal execute path handles everything else). The cheap prefix check avoids parsing every
/// simple query twice; a false-positive prefix (e.g. an identifier starting with `listen`) parses to
/// some other statement and returns `None`.
fn pubsub_statement(sql: &str) -> Option<nusadb_sql::ast::Statement> {
    use nusadb_sql::ast::Statement;
    let head = nusadb_sql::skip_leading_comments(sql);
    let looks_pubsub = ["listen", "unlisten", "notify"].iter().any(|kw| {
        head.get(..kw.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(kw))
    });
    if !looks_pubsub {
        return None;
    }
    match parse(sql) {
        Ok(s @ (Statement::Listen(_) | Statement::Unlisten(_) | Statement::Notify { .. })) => {
            Some(s)
        },
        _ => None,
    }
}

/// Handle an intercepted `LISTEN` / `UNLISTEN` / `NOTIFY` against the process-global notification
/// registry ([`crate::notify`]), then reply with the bare command tag. `pid` is this connection's
/// backend id and `database` the database it is bound to (notifications are delivered only within a
/// database, like the reference engine). `phase` gates `NOTIFY` for transactional delivery: in autocommit it delivers
/// immediately; inside an active transaction it is queued in `pending` (flushed by the caller on
/// COMMIT, discarded on ROLLBACK). Inside a failed transaction all three are rejected with `25P02`,
/// like any other command.
/// `LISTEN`/`UNLISTEN` take effect immediately (a minor deviation from the reference engine, which also undoes them on
/// rollback) — they have no external side effect a rollback must take back.
/// Returns whether the statement succeeded, for the statement counters.
async fn handle_pubsub<S>(
    conn: &mut Connection<S>,
    pid: u32,
    database: &str,
    phase: NotifyPhase,
    pending: &mut PendingNotifications,
    stmt: nusadb_sql::ast::Statement,
) -> io::Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use nusadb_sql::ast::Statement;
    let outcome: Result<&str, (String, &str)> = match stmt {
        Statement::Listen(_) | Statement::Unlisten(_) if phase == NotifyPhase::Aborted => Err((
            "current transaction is aborted, commands ignored until end of transaction block"
                .to_owned(),
            "25P02", // in_failed_sql_transaction
        )),
        Statement::Listen(channel) => {
            notify::listen(pid, channel);
            Ok("LISTEN")
        },
        Statement::Unlisten(channel) => {
            notify::unlisten(pid, channel.as_deref());
            Ok("UNLISTEN")
        },
        Statement::Notify { channel, payload } => {
            let payload = payload.unwrap_or_default();
            match phase {
                NotifyPhase::Aborted => Err((
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .to_owned(),
                    "25P02", // in_failed_sql_transaction
                )),
                // Queue until COMMIT: a later ROLLBACK must not leave a notification sent for work
                // that never committed.
                NotifyPhase::InTransaction => {
                    pending.enqueue(channel, payload);
                    Ok("NOTIFY")
                },
                NotifyPhase::Autocommit => {
                    let notification = notify::Notification {
                        pid,
                        channel: channel.clone(),
                        payload,
                    };
                    notify::notify(database, &channel, &notification);
                    Ok("NOTIFY")
                },
            }
        },
        _ => unreachable!("handle_pubsub called with a non-pubsub statement"),
    };
    let ok = outcome.is_ok();
    let frame = match outcome {
        Ok(tag) => BackendMessage::CommandComplete {
            tag: tag.to_owned(),
        },
        Err((message, code)) => error_response_coded(&message, code),
    };
    conn.write_frame(&frame.encode()?).await?;
    Ok(ok)
}

/// The overall-format byte of a `CopyInResponse` / `CopyOutResponse`: `1` for a binary stream,
/// `0` for text and CSV.
fn copy_wire_format(copy: &nusadb_sql::ast::Copy) -> u8 {
    u8::from(copy.format.kind == nusadb_sql::ast::CopyFormatKind::Binary)
}

/// Drive the `COPY ... FROM STDIN` sub-protocol: send `CopyInResponse`, gather the client's
/// `CopyData` stream until `CopyDone` (or `CopyFail`), then bulk-load it. Returns the row count, or
/// an error message to relay to the client. Wire I/O errors propagate; a load failure (bad row,
/// constraint, client abort) returns `Err(message)` without tearing down the connection.
#[allow(
    clippy::too_many_arguments,
    reason = "the COPY sub-protocol's per-statement context (connection, engine, statement,               timeouts, size cap, actor, session zone) — each a distinct concern"
)]
async fn handle_copy_in<S>(
    conn: &mut Connection<S>,
    engine: &Arc<dyn StorageEngine>,
    copy: nusadb_sql::ast::Copy,
    idle_timeout: Option<Duration>,
    shutdown: &mut Option<watch::Receiver<bool>>,
    max_bytes: Option<usize>,
    actor: &str,
    settings: HashMap<String, String>,
    open_txn: Option<TxnId>,
    in_flight: &InFlight,
) -> io::Result<Result<usize, Failure>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let columns = copy_in_column_count(engine, &copy, open_txn, in_flight).await;
    let format = copy_wire_format(&copy);
    conn.write_frame(&BackendMessage::CopyInResponse { format, columns }.encode()?)
        .await?;

    // Accumulate the client's `CopyData` stream, but cap the cumulative size: without a cap
    // an authenticated client could stream without bound and OOM the server. Once the cap is
    // exceeded we stop buffering and free what we held, yet keep reading until `CopyDone`/`CopyFail`
    // so the connection stays in protocol sync (the leftover frames don't desync the next query),
    // then report the error.
    let mut buf: Vec<u8> = Vec::new();
    let mut overflow = false;
    loop {
        let frame = match next_copy_frame(conn, idle_timeout, shutdown).await? {
            Ok(frame) => frame,
            Err(failure) => return Ok(Err(failure)),
        };
        match FrontendMessage::decode(&frame).map_err(io::Error::other)? {
            FrontendMessage::CopyData { data } => {
                if overflow {
                    continue; // already over the cap — drain and discard
                }
                match max_bytes {
                    Some(max) if buf.len().saturating_add(data.len()) > max => {
                        overflow = true;
                        buf = Vec::new(); // release the buffered data promptly
                    },
                    _ => buf.extend_from_slice(&data),
                }
            },
            FrontendMessage::CopyDone => break,
            FrontendMessage::CopyFail { message } => {
                return Ok(Err((
                    format!("COPY aborted by client: {message}"),
                    "57014".into(), // query_canceled — the client asked to stop
                )));
            },
            // Any other message mid-copy is a protocol violation; abort the load.
            _ => {
                return Ok(Err((
                    "unexpected message during COPY FROM".to_owned(),
                    "08P01".into(), // protocol_violation
                )));
            },
        }
    }
    if overflow {
        // `overflow` is only set in the `Some(max)` arm, so the cap is known.
        return Ok(Err((
            format!(
                "COPY data exceeds the {}-byte limit",
                max_bytes.unwrap_or(0)
            ),
            "53400".into(), // configuration_limit_exceeded
        )));
    }

    // The payload goes to the loader as bytes: a binary stream is length-framed, and a text or CSV
    // one is checked for UTF-8 there (`22021`).
    let data = buf;
    let engine = Arc::clone(engine);
    let actor = actor.to_owned();
    let in_flight = in_flight.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _busy = in_flight.enter();
        // The access check runs in the SAME transaction as the load, so a REVOKE that lands after
        // the pre-upload fast-fail check still bites — there is no window between "allowed" and
        // "written" for a concurrent change to slip through. Inside a transaction block that is
        // the block's transaction, left open for the block to commit or roll back.
        let (txn, owned) = copy_transaction(engine.as_ref(), open_txn, &settings)?;
        let _unwind = owned.then(|| RollbackOnUnwind::new(engine.as_ref(), txn));
        if let Some(msg) = copy_access_verdict(
            engine.as_ref(),
            txn,
            &copy,
            &actor,
            nusadb_sql::ast::CopyDirection::From,
        ) {
            if owned {
                let _ = deferred::rollback(&*engine, txn);
            }
            return Err((msg, "42501".into())); // access-control refusal
        }
        // A load failure — a value the column type rejects (`22P02`), a duplicate key (`23505`),
        // and so on — carries its own SQLSTATE, so the client sees the real class rather than the
        // generic internal-error code. The load pins the session itself: a column default and a
        // trigger see the role, zone, `search_path` and block start of the connection.
        match nusadb_sql::copy_from_bytes_with_settings_in(
            engine.as_ref(),
            &copy,
            &data,
            &actor,
            &settings,
            txn,
        ) {
            Ok(count) if !owned => Ok(count),
            Ok(count) => match deferred::commit(engine.as_ref(), txn) {
                Ok(()) => Ok(count),
                Err(e) => {
                    let _ = deferred::rollback(&*engine, txn);
                    Err((e.to_string(), e.code()))
                },
            },
            Err(e) => {
                if owned {
                    let _ = deferred::rollback(&*engine, txn);
                }
                Err((e.to_string(), e.code()))
            },
        }
    })
    .await
    .unwrap_or_else(|_join| Err(("internal execution error".to_owned(), INTERNAL_ERROR.into())));
    Ok(result)
}

/// The advisory column count a `CopyInResponse` announces: the listed columns, or the target
/// table's width. The real load arity is validated against the table in `copy_from`, so a table
/// that cannot be read here (its error is reported by the load) or an implausible >65535-column
/// overflow reports 0. Inside a transaction block the table is read in the block's transaction,
/// so a table the block created reports its real width.
async fn copy_in_column_count(
    engine: &Arc<dyn StorageEngine>,
    copy: &nusadb_sql::ast::Copy,
    open_txn: Option<TxnId>,
    in_flight: &InFlight,
) -> u16 {
    let columns = if copy.columns.is_empty() {
        let engine = Arc::clone(engine);
        let probe = copy.clone();
        let in_flight = in_flight.clone();
        tokio::task::spawn_blocking(move || {
            let _busy = in_flight.enter();
            if let Some(txn) = open_txn {
                return nusadb_sql::copy_column_count_in(engine.as_ref(), &probe, txn).ok();
            }
            let txn = engine.begin(IsolationLevel::default()).ok()?;
            let _unwind = RollbackOnUnwind::new(engine.as_ref(), txn);
            let count = nusadb_sql::copy_column_count_in(engine.as_ref(), &probe, txn).ok();
            let _ = deferred::rollback(&*engine, txn);
            count
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(0)
    } else {
        copy.columns.len()
    };
    u16::try_from(columns).unwrap_or(0)
}

/// The transaction a `COPY` runs in, and whether the `COPY` owns it: inside a transaction block
/// the block's own (with a new statement begun in it, so a `READ COMMITTED` block sees what has
/// committed since its last statement), otherwise a fresh one the caller commits or rolls back.
fn copy_transaction(
    engine: &dyn StorageEngine,
    open_txn: Option<TxnId>,
    settings: &HashMap<String, String>,
) -> Result<(TxnId, bool), Failure> {
    open_txn
        .map_or_else(
            || {
                engine.begin(IsolationLevel::default()).map(|txn| {
                    read_only::set_read_only(engine, txn, session_read_only(settings));
                    (txn, true)
                })
            },
            |txn| {
                deferred::new_statement();
                engine.begin_statement(txn).map(|()| (txn, false))
            },
        )
        .map_err(|e| (e.to_string(), e.sqlstate().into()))
}

/// Drive the `COPY ... TO STDOUT` sub-protocol: render the rows, then stream them as
/// `CopyOutResponse` + one `CopyData` + `CopyDone`. Returns the row count, or an error message to
/// relay (sent before any copy-out frame, so a failed render never starts a half-stream).
async fn handle_copy_out<S>(
    conn: &mut Connection<S>,
    engine: &Arc<dyn StorageEngine>,
    copy: nusadb_sql::ast::Copy,
    actor: &str,
    settings: HashMap<String, String>,
    open_txn: Option<TxnId>,
    in_flight: &InFlight,
) -> io::Result<Result<usize, Failure>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let format = copy_wire_format(&copy);
    let engine = Arc::clone(engine);
    let actor = actor.to_owned();
    let in_flight = in_flight.clone();
    let rendered = tokio::task::spawn_blocking(move || {
        let _busy = in_flight.enter();
        // Check and render in one transaction, so the rows streamed out are exactly the ones the
        // access check was evaluated against. Inside a transaction block that is the block's
        // transaction, so the rows include what the block wrote and it stays open.
        let (txn, owned) = copy_transaction(engine.as_ref(), open_txn, &settings)?;
        let _unwind = owned.then(|| RollbackOnUnwind::new(engine.as_ref(), txn));
        // The table form's SELECT-privilege check is raised here because table COPY never reaches the
        // analyzer. The query form (`COPY (<query>) TO STDOUT`) DOES go through analysis — which
        // enforces per-table privileges and row-level security as the COPY user — so the flat
        // table-level check is neither applicable nor sufficient there and is skipped.
        if copy.query.is_none()
            && let Some(msg) = copy_access_verdict(
                engine.as_ref(),
                txn,
                &copy,
                &actor,
                nusadb_sql::ast::CopyDirection::To,
            )
        {
            if owned {
                let _ = deferred::rollback(&*engine, txn);
            }
            return Err((msg, "42501".into())); // access-control refusal
        }
        // The render pins the session itself: `timestamptz` fields come out on the session-local
        // wall clock like every other output, and a query runs under the connection's settings.
        let out = nusadb_sql::copy_to_bytes_with_settings_in(
            engine.as_ref(),
            &copy,
            &actor,
            &settings,
            txn,
        )
        .map_err(|e| (e.to_string(), e.code()));
        if owned {
            let _ = deferred::rollback(&*engine, txn); // read-only: nothing to commit
        }
        out
    })
    .await
    .unwrap_or_else(|_join| Err(("internal execution error".to_owned(), INTERNAL_ERROR.into())));

    let (count, columns, payload) = match rendered {
        Ok(out) => out,
        Err(err) => return Ok(Err(err)),
    };
    // The number of columns each copied row carries (the listed ones, the table's, or the query's
    // output); an implausible >65535-column overflow reports 0.
    let columns = u16::try_from(columns).unwrap_or(0);
    conn.write_frame(&BackendMessage::CopyOutResponse { format, columns }.encode()?)
        .await?;
    conn.write_frame(&BackendMessage::CopyData { data: payload }.encode()?)
        .await?;
    conn.write_frame(&BackendMessage::CopyDone.encode()?)
        .await?;
    Ok(Ok(count))
}

/// RAII guard for the active-connection gauge: increments on construction and decrements on drop,
/// so the count is balanced even if the connection task unwinds on a panic.
struct ConnectionGuard(Option<Arc<Metrics>>);

impl ConnectionGuard {
    fn new(metrics: Option<Arc<Metrics>>) -> Self {
        if let Some(m) = &metrics {
            m.connection_opened();
        }
        Self(metrics)
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(m) = &self.0 {
            m.connection_closed();
        }
    }
}

/// A portal's `$n` parameter values as `Bind` supplied them, with the type tags the statement's
/// `Parse` declared (empty when it declared none, so each value's type is inferred from its text).
#[derive(Debug, Clone, Default)]
struct BoundParams {
    values: Vec<Option<Vec<u8>>>,
    types: Vec<u8>,
}

impl BoundParams {
    /// Substitute the values into `stmt`'s placeholders, each bound as its declared type.
    fn bind(
        &self,
        stmt: nusadb_sql::ast::Statement,
    ) -> Result<nusadb_sql::ast::Statement, nusadb_sql::Error> {
        bind_parameters_typed(stmt, &self.values, &self.types)
    }

    /// Whether no parameter is bound.
    const fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// A bound portal: the resolved SQL, its bound parameters, and its lazily-executed result.
#[derive(Clone)]
struct Portal {
    /// SQL resolved from the prepared statement at `Bind` time.
    sql: String,
    /// The `$n` parameter values `Bind` supplied, with their declared types.
    params: BoundParams,
    /// Per-column result format codes from `Bind`: `0` = text, `1` = binary. Empty = all
    /// text; a single entry applies to every column.
    result_formats: Vec<u16>,
    /// Filled on the first `Describe`/`Execute`; `Execute` drains its rows.
    result: Option<PortalResult>,
    /// Where the portal stands among the transaction's savepoints: stamped by [`PortalStore`] when
    /// the portal is bound and again when it first runs, since that is when its rows are read and
    /// any row locks taken.
    serial: u64,
}

/// The connection's bound portals, kept in step with its transaction.
///
/// A portal lives until the transaction it was made in ends: the open transaction block, or,
/// outside one, the implicit transaction that a `Sync` or a simple query ends. A `ROLLBACK TO
/// SAVEPOINT` drops every portal made since that savepoint, and a later `Execute` of one is
/// refused with `34000`, as is one after the transaction ends. Prepared statements are not
/// portals and outlive both.
///
/// A portal's result is computed in full by its first `Execute`, row locks included, so for
/// savepoints a portal counts as made when it first runs: one bound before a savepoint but first
/// executed after it is dropped by a `ROLLBACK TO` that savepoint, because the locks its rows were
/// read under are gone.
#[derive(Default, Clone)]
struct PortalStore {
    portals: HashMap<String, Portal>,
    /// The serial the next stamp gets.
    next_serial: u64,
    /// The open transaction block's savepoints, oldest first, each with the first serial stamped
    /// after it.
    savepoints: Vec<(String, u64)>,
}

impl PortalStore {
    const fn stamp(&mut self) -> u64 {
        let serial = self.next_serial;
        self.next_serial += 1;
        serial
    }

    /// Bind `portal` under `name`, replacing any portal of that name.
    fn bind(&mut self, name: String, mut portal: Portal) {
        portal.serial = self.stamp();
        self.portals.insert(name, portal);
    }

    /// The named portal is about to run for the first time.
    fn note_first_run(&mut self, name: &str) {
        let serial = self.stamp();
        if let Some(portal) = self.portals.get_mut(name) {
            portal.serial = serial;
        }
    }

    fn note_savepoint(&mut self, name: &str) {
        let since = self.next_serial;
        self.savepoints.push((name.to_owned(), since));
    }

    /// The savepoint and every later one are gone; the portals made under them now belong to the
    /// enclosing level.
    fn note_release(&mut self, name: &str) {
        if let Some(at) = self.savepoints.iter().rposition(|(n, _)| n == name) {
            self.savepoints.truncate(at);
        }
    }

    /// Every portal made since the newest savepoint of that name is dropped. The savepoint stays;
    /// later ones are gone.
    fn note_rollback_to(&mut self, name: &str) {
        if let Some(at) = self.savepoints.iter().rposition(|(n, _)| n == name)
            && let Some(&(_, since)) = self.savepoints.get(at)
        {
            self.portals.retain(|_, portal| portal.serial < since);
            self.savepoints.truncate(at + 1);
        }
    }

    /// The transaction the portals belong to has ended.
    fn end_transaction(&mut self) {
        self.portals.clear();
        self.savepoints.clear();
    }
}

/// Keep the portals in step with one statement, as [`settle_cursors_after_stmt`] does for cursors:
/// a savepoint statement that succeeded in the block is noted, and leaving the block drops every
/// portal. A caller running the statement from a portal settles after that portal's reply is sent.
fn settle_portals_after_stmt(
    portals: &mut PortalStore,
    control: Option<&TxnControl>,
    ok: bool,
    old_state: TxnState,
    new_state: TxnState,
) {
    if ok && in_transaction_block(&new_state) {
        match control {
            Some(TxnControl::Savepoint(name)) => return portals.note_savepoint(name),
            Some(TxnControl::Release(name)) => return portals.note_release(name),
            Some(TxnControl::RollbackTo(name)) => return portals.note_rollback_to(name),
            _ => {},
        }
    }
    if in_transaction_block(&old_state) && !in_transaction_block(&new_state) {
        portals.end_transaction();
    }
}

/// A `Sync` or a simple query ends the implicit transaction when no transaction block is open, and
/// the portals made in it go with it.
fn end_implicit_portals(portals: &mut PortalStore, state: TxnState) {
    if !in_transaction_block(&state) {
        portals.end_transaction();
    }
}

/// A portal's executed result, ready to stream.
#[derive(Clone)]
struct PortalResult {
    /// Output column names (empty for a non-row command).
    columns: Vec<String>,
    /// Rows still to emit (drained by `Execute`).
    rows: VecDeque<Vec<Option<Vec<u8>>>>,
    /// The `CommandComplete` tag, computed once at execution.
    tag: String,
    /// Set once the portal has been fully drained and its `CommandComplete` emitted, so a second
    /// `Execute` on the same portal does not replay rows or re-send the command tag.
    completed: bool,
    /// The statement's notices (protocol 1.3), sent right before its `CommandComplete`: after its
    /// last row, and so on the `Execute` that drains the portal.
    notices: Vec<BackendMessage>,
}

/// The statement-effective timeout: a session `SET statement_timeout` overrides the server's
/// `--statement-timeout` default, and a session `0` disables the timeout entirely. An absent —
/// or, defensively, unparseable — session value falls back to the server default (`SET`-time
/// validation in [`apply_set_variable`] rejects unparseable values, so the fallback is defense in
/// depth, not policy). Read once per statement, right before the cancel timer is armed.
fn effective_statement_timeout(
    settings: &std::sync::Mutex<HashMap<String, String>>,
    server_default: Option<Duration>,
) -> Option<Duration> {
    let session = settings
        .lock()
        .ok()
        .and_then(|s| s.get("statement_timeout").cloned());
    match session
        .as_deref()
        .and_then(nusadb_sql::cancel::parse_statement_timeout)
    {
        Some(timeout) if timeout.is_zero() => None, // session opted out of any timeout
        Some(timeout) => Some(timeout),
        None => server_default,
    }
}

/// Run one statement on the blocking pool, flattening the join error.
#[allow(
    clippy::too_many_arguments,
    reason = "threads engine, cluster, database, statement, params, user, cancellation, timeout, \
              txn state, and the per-connection GUC and session stores, each a distinct \
              per-statement concern"
)]
async fn run_blocking(
    engine: &Arc<dyn StorageEngine>,
    cluster: &Arc<dyn DatabaseCluster>,
    database: &str,
    sql: String,
    params: BoundParams,
    user: String,
    cancel: nusadb_sql::cancel::CancelToken,
    statement_timeout: Option<Duration>,
    state: TxnState,
    settings: &Arc<std::sync::Mutex<HashMap<String, String>>>,
    stores: &SessionStores,
    notices: bool,
) -> (
    Result<ExecutionResult, Failure>,
    TxnState,
    Vec<BackendMessage>,
) {
    // The per-connection cancel flag, which the caller cleared for this statement (see
    // `clear_cancel`). It is tripped by the statement-timeout timer below or by an out-of-band
    // `CancelRequest` mid-statement.
    let timer = effective_statement_timeout(settings, statement_timeout).map(|deadline| {
        let token = Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(deadline).await;
            token.store(true, Ordering::Relaxed);
        })
    });

    let engine = Arc::clone(engine);
    let cluster = Arc::clone(cluster);
    let database = database.to_owned();
    let settings = Arc::clone(settings);
    let stores = stores.clone();
    let (result, new_state, raised) = tokio::task::spawn_blocking(move || {
        let _busy = stores.in_flight.enter();
        let _cancel_guard = nusadb_sql::cancel::scope(cancel);
        // A pool thread may hold notices an earlier statement left behind; this one's start clean.
        nusadb_sql::notice::clear();
        let (outcome, new_state) = run_query_txn(
            engine.as_ref(),
            &cluster,
            &database,
            &sql,
            &params,
            &user,
            state,
            &settings,
            &stores,
        );
        (
            outcome.map_err(|e| (e.to_string(), e.code())),
            new_state,
            notice_messages(notices),
        )
    })
    .await
    .unwrap_or_else(|join| {
        if let Ok(payload) = join.try_into_panic() {
            log_statement_panic(&*payload);
        }
        // The statement panicked. Whatever it did in an open block is not to be committed, so the
        // block is aborted, as after any failed statement.
        (
            Err(("internal execution error".to_owned(), INTERNAL_ERROR.into())),
            state.aborted(),
            Vec::new(),
        )
    });

    // The statement finished (or failed); stop the timer so it cannot trip a later statement.
    if let Some(timer) = timer {
        timer.abort();
    }
    (result, new_state, raised)
}

/// Take the notices the statement just run on this thread raised, as `NoticeResponse` messages for
/// a connection that negotiated protocol minor 3 (`enabled`); for an older one they are dropped,
/// so its byte stream is exactly what it was before notices existed.
fn notice_messages(enabled: bool) -> Vec<BackendMessage> {
    let raised = nusadb_sql::notice::take();
    if !enabled {
        return Vec::new();
    }
    raised
        .into_iter()
        .map(|n| BackendMessage::NoticeResponse {
            severity: n.severity.as_str().to_owned(),
            code: n.code,
            message: n.message,
        })
        .collect()
}

/// `Describe` of a prepared statement at protocol 1.4: the type tag of each of its `count`
/// parameters and the metadata of the row it returns, from an analysis of the statement without
/// parameter values (in the open block's transaction, else a short one rolled back). A parameter
/// the statement does not type keeps the tag its `Parse` declared, else `0x00`. A statement whose
/// shape the analysis cannot settle (it fails, or names a cursor or prepared statement) describes
/// as no rows; its error, if any, is reported when it is executed.
#[allow(
    clippy::too_many_arguments,
    reason = "the statement's context (engine, text, declared tags, count, stores, role, settings, \
              transaction)"
)]
async fn describe_statement(
    engine: &Arc<dyn StorageEngine>,
    sql: &str,
    declared: &[u8],
    count: u16,
    stores: &SessionStores,
    acting_user: &str,
    settings: &HashMap<String, String>,
    state: TxnState,
) -> (Vec<u8>, Option<Vec<crate::messages::ColumnMeta>>) {
    let fallback: Vec<u8> = (0..usize::from(count))
        .map(|i| declared.get(i).copied().unwrap_or(0))
        .collect();
    let txn_state = match state {
        TxnState::Active { txn, .. } => Some(txn),
        TxnState::Failed { .. } => return (fallback, None),
        TxnState::Auto => None,
    };
    let engine = Arc::clone(engine);
    let in_flight = stores.in_flight.clone();
    let acting_user = acting_user.to_owned();
    let settings = settings.clone();
    let sql = sql.to_owned();
    let declared = declared.to_vec();
    let described = tokio::task::spawn_blocking(move || {
        let _busy = in_flight.enter();
        let stmt = parse(&sql).ok()?;
        let (txn, owned) = match txn_state {
            Some(txn) => (txn, false),
            None => (engine.begin(IsolationLevel::default()).ok()?, true),
        };
        let _unwind = owned.then(|| RollbackOnUnwind::new(engine.as_ref(), txn));
        let declared_types: Vec<Option<nusadb_core::ColumnType>> = declared
            .iter()
            .map(|tag| nusadb_sql::params::declared_type(*tag))
            .collect();
        let catalog = EngineCatalog::new(engine.as_ref(), txn, &acting_user, &settings);
        let described = nusadb_sql::describe_statement(stmt, &catalog, declared_types)
            .ok()
            .map(|(params, physical)| {
                let columns = describe_columns(&physical);
                let types = describe_column_types(&physical);
                let origins = if matches!(
                    physical,
                    nusadb_sql::PhysicalPlan::FetchCursor { .. }
                        | nusadb_sql::PhysicalPlan::Execute { .. }
                ) {
                    None
                } else {
                    nusadb_sql::plan_column_origins(&physical, engine.as_ref(), txn).ok()
                };
                (params, columns, types, origins)
            });
        if owned {
            let _ = deferred::rollback(&*engine, txn);
        }
        described
    })
    .await
    .ok()
    .flatten();
    let Some((params, columns, types, origins)) = described else {
        return (fallback, None);
    };
    let tags = fallback
        .iter()
        .enumerate()
        .map(|(i, declared)| {
            params
                .get(i)
                .copied()
                .flatten()
                .map_or(*declared, |ty| type_tag_for(ty, true))
        })
        .collect();
    let Some(origins) = origins.filter(|_| !columns.is_empty() && columns.len() == types.len())
    else {
        return (tags, None);
    };
    let row = columns
        .iter()
        .zip(&types)
        .enumerate()
        .map(|(i, (name, ty))| {
            described_column(name, Some(*ty), origins.get(i).and_then(Option::as_ref))
        })
        .collect();
    (tags, Some(row))
}

/// The output shape a `Describe` reports: column names, their types (empty when unknown), and,
/// when the connection asked for them (protocol 1.4), each column's source.
type DescribedShape = (
    Vec<String>,
    Vec<nusadb_core::ColumnType>,
    Vec<Option<nusadb_sql::ColumnOrigin>>,
);

/// Compute a portal's output column names **without executing it**: parse → bind → analyze →
/// plan, then read the plan's output shape. `Describe(Portal)` must report row metadata without
/// running the statement, so its side effects are deferred to `Execute`. With `with_origins` the
/// shape also says where each column comes from.
#[allow(
    clippy::too_many_arguments,
    reason = "the portal's context (engine, portals, stores, name, role, settings, transaction) plus \
              whether column sources are wanted"
)]
async fn describe_portal(
    engine: &Arc<dyn StorageEngine>,
    portals: &HashMap<String, Portal>,
    stores: &SessionStores,
    name: &str,
    acting_user: &str,
    settings: &HashMap<String, String>,
    state: TxnState,
    with_origins: bool,
) -> Result<DescribedShape, Failure> {
    let (sql, params) = match portals.get(name) {
        // A portal already executed (its rows are cached) reuses the executed column names. Types are
        // not cached, so a Describe after Execute falls back to the untyped form (empty type list).
        Some(p) => match &p.result {
            Some(result) => return Ok((result.columns.clone(), Vec::new(), Vec::new())),
            None => (p.sql.clone(), p.params.clone()),
        },
        // A protocol-level client mistake, not an engine fault — see `INVALID_CURSOR_NAME`.
        None => {
            return Err((
                format!("portal \"{name}\" does not exist"),
                INVALID_CURSOR_NAME.into(),
            ));
        },
    };
    let engine = Arc::clone(engine);
    let stores = stores.clone();
    let acting_user = acting_user.to_owned();
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || {
        let _busy = stores.in_flight.enter();
        let stmt = params.bind(parse(&sql)?)?;
        // Describe resolves the row shape without running the statement, but analysis still
        // needs a transaction to resolve schema visibility. Inside an open transaction block that
        // is the block's own transaction: Execute analyzes there too, so Describe must see the
        // same catalog, including tables, owners and grants the block created but has not yet
        // committed. A fresh transaction would not see them and would refuse what Execute allows.
        // Analysis only reads, so it leaves the block's transaction as it was. Outside a block, use
        // a short transaction and roll it back. The **acting** user (the assumed role after
        // `SET ROLE`, not the login role) and the connection's settings are carried so column
        // visibility and search-path resolution match execution exactly; otherwise Describe would
        // report columns of tables the acting role cannot read.
        let (txn, owned) = match state {
            TxnState::Active { txn, .. } => (txn, false),
            // A statement that ends the failed transaction, or rolls it back to a savepoint, is
            // still allowed in it, and it returns no rows.
            TxnState::Failed { .. }
                if matches!(
                    stmt,
                    nusadb_sql::ast::Statement::Commit { .. }
                        | nusadb_sql::ast::Statement::Rollback { .. }
                        | nusadb_sql::ast::Statement::RollbackToSavepoint(_)
                        | nusadb_sql::ast::Statement::PrepareTransaction(_)
                ) =>
            {
                return Ok((Vec::new(), Vec::new(), Vec::new()));
            },
            TxnState::Failed { .. } => {
                return Err(nusadb_sql::Error::TransactionAborted(
                    "current transaction is aborted, commands ignored until end of transaction \
                     block"
                        .to_owned(),
                ));
            },
            TxnState::Auto => (engine.begin(IsolationLevel::default())?, true),
        };
        let _unwind = owned.then(|| RollbackOnUnwind::new(engine.as_ref(), txn));
        let catalog = EngineCatalog::new(engine.as_ref(), txn, &acting_user, &settings);
        let result = analyze(stmt, &catalog).and_then(|logical| {
            let physical = plan(logical);
            // A `FETCH` returns the rows of a cursor declared by an earlier statement, so its shape
            // is the cursor's, read from this connection's cursor store. `MOVE` returns no rows.
            if let nusadb_sql::PhysicalPlan::FetchCursor {
                name,
                is_move: false,
                ..
            } = &physical
            {
                let (columns, types) = stores.cursors()?.describe(name)?;
                return Ok((columns, types, Vec::new()));
            }
            // An `EXECUTE` returns the rows of a statement stored by an earlier `PREPARE`.
            let prepared_shape = {
                let prepared = stores.prepared()?;
                nusadb_sql::describe_prepared_execute(&physical, &prepared, &catalog)?
            };
            if let Some((columns, types)) = prepared_shape {
                return Ok((columns, types, Vec::new()));
            }
            let origins = if with_origins {
                nusadb_sql::plan_column_origins(&physical, engine.as_ref(), txn)?
            } else {
                Vec::new()
            };
            Ok((
                describe_columns(&physical),
                describe_column_types(&physical),
                origins,
            ))
        });
        if owned {
            let _ = deferred::rollback(&*engine, txn);
        }
        result
    })
    .await
    // Carry the engine's own SQLSTATE instead of flattening every analysis failure to the
    // internal-error class: a Describe that fails because the table does not exist is the client's
    // error to read, and the engine already classified it.
    .map_or_else(
        // The worker panicked: name the internal class outright rather than borrowing it from
        // whatever `Unsupported` happens to map to, which is due to change.
        |_join| Err(("internal error".to_owned(), INTERNAL_ERROR.into())),
        |result| result.map_err(|e: nusadb_sql::Error| (e.to_string(), e.code())),
    )
}

/// Ensure the named portal has been executed (running it once, lazily), returning its output
/// column names. Side effects of the statement happen here, exactly once.
#[allow(
    clippy::too_many_arguments,
    reason = "per-connection context threaded into the portal execution (engine, cluster, database, \
              portals, portal name, user, cancellation, timeout, txn state, GUC and session stores)"
)]
async fn ensure_executed(
    engine: &Arc<dyn StorageEngine>,
    cluster: &Arc<dyn DatabaseCluster>,
    database: &str,
    portals: &mut HashMap<String, Portal>,
    name: &str,
    user: &str,
    cancel: nusadb_sql::cancel::CancelToken,
    statement_timeout: Option<Duration>,
    state: TxnState,
    settings: &Arc<std::sync::Mutex<HashMap<String, String>>>,
    stores: &SessionStores,
    notices: bool,
) -> (Result<Vec<String>, Failure>, TxnState, Vec<BackendMessage>) {
    let job = match portals.get(name) {
        Some(p) if p.result.is_none() => {
            Some((p.sql.clone(), p.params.clone(), p.result_formats.clone()))
        },
        // A failed transaction block hands out nothing more, not even rows already computed.
        Some(_) if matches!(state, TxnState::Failed { .. }) => {
            return (
                Err((
                    "current transaction is aborted, commands ignored until end of transaction \
                     block"
                        .to_owned(),
                    "25P02".into(),
                )),
                state,
                Vec::new(),
            );
        },
        Some(_) => None, // already executed
        // Like any failed statement, it fails an open block.
        None => {
            return (
                Err((
                    format!("portal \"{name}\" does not exist"),
                    INVALID_CURSOR_NAME.into(),
                )),
                state.aborted(),
                Vec::new(),
            );
        },
    };
    let mut state = state;
    let mut raised = Vec::new();
    if let Some((sql, params, formats)) = job {
        // The borrow on `portals` is dropped before this await (we cloned `sql`/`params`).
        let (outcome, new_state, notices) = run_blocking(
            engine,
            cluster,
            database,
            sql,
            params,
            user.to_owned(),
            cancel,
            statement_timeout,
            state,
            settings,
            stores,
            notices,
        )
        .await;
        state = new_state;
        raised = notices;
        match outcome {
            Ok(exec_result) => {
                let mut result = into_portal_result(exec_result, &formats);
                // Kept for the `Execute` that sends the completion; an error's go out with it.
                result.notices = std::mem::take(&mut raised);
                if let Some(p) = portals.get_mut(name) {
                    p.result = Some(result);
                }
            },
            Err(message) => return (Err(message), state, raised),
        }
    }
    let columns = portals
        .get(name)
        .and_then(|p| p.result.as_ref())
        .map(|r| r.columns.clone())
        .unwrap_or_default();
    (Ok(columns), state, raised)
}

/// Emit up to `max_rows` (`0` = all) buffered rows of `portal` as `DataRow`s, then either
/// `CommandComplete` (drained) or `PortalSuspended` (rows remain). Extended-protocol `Execute`
/// does not repeat `RowDescription` — that comes from `Describe`.
fn drain_portal(portal: &mut Portal, max_rows: u32) -> Vec<BackendMessage> {
    let Some(result) = portal.result.as_mut() else {
        return Vec::new();
    };
    let limit = if max_rows == 0 {
        usize::MAX
    } else {
        max_rows as usize
    };
    // A portal already fully drained must not replay its rows or re-send `CommandComplete`.
    if result.completed {
        return Vec::new();
    }
    let mut msgs = Vec::new();
    while msgs.len() < limit {
        match result.rows.pop_front() {
            Some(values) => msgs.push(BackendMessage::DataRow { values }),
            None => break,
        }
    }
    if result.rows.is_empty() {
        result.completed = true;
        msgs.append(&mut result.notices);
        msgs.push(command_complete(&result.tag));
    } else {
        msgs.push(BackendMessage::PortalSuspended);
    }
    msgs
}

/// Convert an executed result into the portal's drainable form (columns + row fields + tag).
fn into_portal_result(result: ExecutionResult, result_formats: &[u16]) -> PortalResult {
    let tag = command_tag(&result);
    match result {
        ExecutionResult::Rows { columns, rows, .. } => PortalResult {
            columns,
            rows: rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .enumerate()
                        .map(|(col, value)| encode_field(value, column_format(result_formats, col)))
                        .collect()
                })
                .collect(),
            tag,
            completed: false,
            notices: Vec::new(),
        },
        _ => PortalResult {
            columns: Vec::new(),
            rows: VecDeque::new(),
            tag,
            completed: false,
            notices: Vec::new(),
        },
    }
}

/// Run the SCRAM-SHA-256 SASL handshake. Returns `Ok(true)` on success (the client proved
/// it knows the password) or `Ok(false)` if the handshake fails or is abandoned — in which case an
/// error has been sent and the caller drops the connection. Wire I/O errors propagate.
///
/// The flow is: server offers `SCRAM-SHA-256` → client sends `client-first` → server replies
/// `server-first` (combined nonce + the user's salt + iteration count) → client sends `client-final`
/// (its proof) → server verifies the proof in constant time and replies `server-final` + `AuthOk`.
async fn authenticate<S>(
    conn: &mut Connection<S>,
    user: &str,
    auth: &AuthStore,
    idle_timeout: Option<Duration>,
    shutdown: &mut Option<watch::Receiver<bool>>,
) -> io::Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    const MECHANISM: &str = "SCRAM-SHA-256";

    conn.write_frame(
        &BackendMessage::AuthSasl {
            mechanisms: vec![MECHANISM.to_owned()],
        }
        .encode()?,
    )
    .await?;

    // --- client-first ---
    let Some(frame) = read_next(conn, idle_timeout, shutdown).await? else {
        return Ok(false);
    };
    let FrontendMessage::SaslInitialResponse { mechanism, data } =
        FrontendMessage::decode(&frame).map_err(io::Error::other)?
    else {
        return auth_fail(conn, "expected a SASLInitialResponse").await;
    };
    if mechanism != MECHANISM {
        return auth_fail(conn, "unsupported SASL mechanism").await;
    }
    let Some(client_first) = std::str::from_utf8(&data)
        .ok()
        .and_then(|s| scram::ClientFirst::parse(s).ok())
    else {
        return auth_fail(conn, "malformed client-first message").await;
    };
    // The SCRAM username must match the connection's declared user (no cross-user auth). Refusing
    // early here is safe where it would not be below: the caller chose both names, so a mismatch
    // tells it nothing it did not already know. That does not generalise — an early refusal keyed
    // on anything the server knows and the caller does not is the very leak this path avoids.
    if client_first.username != user {
        return auth_fail(conn, "authentication failed").await;
    }
    // A name that is not configured gets stand-in credentials rather than an early refusal, so the
    // exchange runs to the same length whether or not the user exists and only the proof decides.
    // Refusing here would name the absent user by the shape of the reply alone.
    let creds = auth.credentials_for(user);
    let creds = creds.as_ref();

    // --- server-first ---
    let Ok(server_nonce) = scram::generate_nonce() else {
        return auth_fail(conn, "internal authentication error").await;
    };
    let server_first = scram::ServerFirst::build(
        &client_first,
        creds.salt.clone(),
        creds.iterations,
        &server_nonce,
    );
    let server_first_msg = server_first.to_message();
    conn.write_frame(
        &BackendMessage::AuthSaslContinue {
            data: server_first_msg.clone().into_bytes(),
        }
        .encode()?,
    )
    .await?;

    // --- client-final ---
    let Some(frame) = read_next(conn, idle_timeout, shutdown).await? else {
        return Ok(false);
    };
    let FrontendMessage::SaslResponse { data } =
        FrontendMessage::decode(&frame).map_err(io::Error::other)?
    else {
        return auth_fail(conn, "expected a SASLResponse").await;
    };
    let Some(client_final) = std::str::from_utf8(&data)
        .ok()
        .and_then(|s| scram::ClientFinal::parse(s).ok())
    else {
        return auth_fail(conn, "malformed client-final message").await;
    };
    // The nonce must echo the combined nonce, and the channel-binding `c=` must echo the GS2 header
    // (no channel binding in this build). Either mismatch fails authentication.
    if client_final.combined_nonce != server_first.combined_nonce
        || client_final.channel_binding != client_first.gs2_header.as_bytes()
    {
        return auth_fail(conn, "authentication failed").await;
    }
    let auth_msg = scram::auth_message(
        &client_first.bare,
        &server_first_msg,
        &client_final.without_proof,
    );
    let Ok(server_final) = scram::verify_client_proof(creds, &auth_msg, &client_final.proof) else {
        return auth_fail(conn, "authentication failed").await;
    };
    conn.write_frame(
        &BackendMessage::AuthSaslFinal {
            data: server_final.into_bytes(),
        }
        .encode()?,
    )
    .await?;
    conn.write_frame(&BackendMessage::AuthOk.encode()?).await?;
    Ok(true)
}

/// Send an authentication error and return `Ok(false)` (the handshake failed).
///
/// The connection closes right after, so the error is flushed here — it would otherwise die in
/// the output queue.
async fn auth_fail<S>(conn: &mut Connection<S>, message: &str) -> io::Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    conn.write_frame(&error_response(message).encode()?).await?;
    conn.flush_now().await?;
    Ok(false)
}

/// SQLSTATE `26000` — *`invalid_sql_statement_name`*: the client named a prepared statement that does
/// not exist on this connection. A client mistake in the extended-query protocol, not an engine
/// fault, so it must not carry the internal-error class.
const INVALID_SQL_STATEMENT_NAME: &str = "26000";

/// SQLSTATE `34000` — *`invalid_cursor_name`*: the client named a portal that does not exist on this
/// connection. Like [`INVALID_SQL_STATEMENT_NAME`], a protocol-level client mistake.
const INVALID_CURSOR_NAME: &str = "34000";

/// SQLSTATE `54000` — *`program_limit_exceeded`*: the statement exceeds a protocol limit (more
/// `$n` placeholders than the wire's `u16` count can carry). A limit of the interface, not a fault.
const PROGRAM_LIMIT_EXCEEDED: &str = "54000";

/// The reply to SQL that holds no statement (nothing but whitespace, `;` and comments), or `None`
/// when it holds one. The protocol has no message for an empty query, so the reply is the parser's
/// error, `42601`; it is sent with [`Connection::write_empty_query_error`], so that unlike any other
/// error it leaves an open transaction block as it was, as long as no message skipped after it
/// leaves out part of what the client sent (see [`skips_a_statement`]).
fn empty_query_reply(sql: &str) -> Option<BackendMessage> {
    if !nusadb_sql::split_statements(sql).is_empty() {
        return None;
    }
    let e = parse(sql).err()?;
    Some(error_response_coded(&e.to_string(), &e.code()))
}

/// Whether skipping `message` after the error of a portal that holds no statement leaves out part
/// of what the client sent: every `Query`, `Parse` and `Bind` does, and so does a `Describe`,
/// `Execute` or `Close` unless the statement or portal it names exists and holds no statement.
/// `Sync` does not. A `Describe` or `Execute` of a name in `closed` does too, since the client has
/// closed that statement or portal earlier in the same pipeline. Within one pipeline, the server's
/// statements and portals can come to differ from the client's after the error only through a
/// skipped `Query`, `Parse`, `Bind` or `Close`, or an `Execute` of a portal that holds a statement.
/// All but a `Close` answer `true`, and the caller notes in `closed` each skipped `Close` that
/// answers `false`, until `Sync`. So until this answers `true`, a `Describe` or `Execute` is
/// judged as the client sees the names, with one exception: a name whose `Close` was skipped in
/// an earlier pipeline is judged by what the server holds under it now, since that `Close` never
/// ran. A `Close` is judged by the server's maps alone: a second `Close` of a name in
/// `closed` closes nothing the client still has, so it does not count.
fn skips_a_statement(
    message: &FrontendMessage,
    statements: &HashMap<String, PreparedEntry>,
    portals: &PortalStore,
    closed: &SkippedCloses,
) -> bool {
    let holds = |sql: &str| empty_query_reply(sql).is_none();
    let statement = |name: &str| statements.get(name).is_none_or(|(sql, _)| holds(sql));
    let portal = |name: &str| portals.portals.get(name).is_none_or(|p| holds(&p.sql));
    match message {
        FrontendMessage::Query { .. }
        | FrontendMessage::Parse { .. }
        | FrontendMessage::Bind { .. } => true,
        FrontendMessage::Describe {
            target: DescribeTarget::Statement,
            name,
        } => closed.statements.contains(name) || statement(name),
        FrontendMessage::Close {
            target: DescribeTarget::Statement,
            name,
        } => statement(name),
        FrontendMessage::Describe {
            target: DescribeTarget::Portal,
            name,
        }
        | FrontendMessage::Execute { portal: name, .. } => {
            closed.portals.contains(name) || portal(name)
        },
        FrontendMessage::Close {
            target: DescribeTarget::Portal,
            name,
        } => portal(name),
        _ => false,
    }
}

/// The statements and portals whose `Close` the server skipped after the error of a portal that
/// holds no statement, without counting that error. The client has closed them, but the skipped
/// `Close` left them in the connection's maps, so [`skips_a_statement`] treats a `Describe` or
/// `Execute` of one as naming something that does not exist.
#[derive(Default)]
struct SkippedCloses {
    statements: HashSet<String>,
    portals: HashSet<String>,
}

impl SkippedCloses {
    /// Note a skipped `Close` of `name`.
    fn note(&mut self, target: DescribeTarget, name: &str) {
        let names = match target {
            DescribeTarget::Statement => &mut self.statements,
            DescribeTarget::Portal => &mut self.portals,
        };
        names.insert(name.to_owned());
    }
}

/// Write an error response with an explicit SQLSTATE and enter the "skip until Sync" state.
///
/// Every extended-query failure names its own class here. There is deliberately no variant that
/// defaults to the internal-error class: the helper that once did had only misclassified callers,
/// and every one of them was a client mistake reported to drivers as a server fault.
async fn fail_coded<S>(
    conn: &mut Connection<S>,
    failed: &mut bool,
    message: &str,
    code: &str,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    *failed = true;
    conn.write_frame(&error_response_coded(message, code).encode()?)
        .await
}

/// Refuse `COPY` on an RLS-enabled or system-catalog `table` for a non-superuser.
///
/// `COPY` does not pass through the RLS-aware analyzer, so — like writes and joins over an RLS table
/// — it fails closed rather than read or write rows a policy would restrict. The reserved
/// `nusadb_*` namespace is likewise refused here, or COPY would be the one remaining path a user
/// could read or rewrite the policy/RLS catalogs through. If the RLS flag cannot be read, it fails
/// closed.
///
/// Returns `copy` naming the schema its table resolved to under `settings`, so what was checked
/// here is what the transfer touches, and an error message to relay, or `None` to proceed.
fn copy_rls_block(
    engine: &dyn StorageEngine,
    mut copy: nusadb_sql::ast::Copy,
    settings: &HashMap<String, String>,
    user: &str,
    open_txn: Option<nusadb_core::TxnId>,
) -> (nusadb_sql::ast::Copy, Option<String>) {
    let check = |copy: &mut nusadb_sql::ast::Copy, txn| {
        if nusadb_sql::resolve_copy_table(engine, copy, settings, user, txn).is_err() {
            return Some("could not verify access for COPY".to_owned());
        }
        copy_access_verdict(engine, txn, copy, user, copy.direction)
    };
    // Inside a transaction block, check under the block's own transaction: the table, its owner
    // and its grants may have been created there and not committed yet.
    if let Some(txn) = open_txn {
        let verdict = check(&mut copy, txn);
        return (copy, verdict);
    }
    let Ok(txn) = engine.begin(IsolationLevel::default()) else {
        return (copy, Some("could not verify access for COPY".to_owned()));
    };
    let _unwind = RollbackOnUnwind::new(engine, txn);
    let verdict = check(&mut copy, txn);
    let _ = deferred::rollback(engine, txn);
    (copy, verdict)
}

/// The access decision for a `COPY`, evaluated under `txn`. Split out so the transaction is closed
/// on every path.
fn copy_access_verdict(
    engine: &dyn StorageEngine,
    txn: nusadb_core::TxnId,
    copy: &nusadb_sql::ast::Copy,
    user: &str,
    direction: nusadb_sql::ast::CopyDirection,
) -> Option<String> {
    // Taken as the whole statement rather than a name, because the name alone cannot be checked:
    // the qualifier decides which object the load will touch, and a check keyed without it grants
    // access to `app.orders` on the strength of owning `public.orders`.
    let table = &copy.table;
    // Superuser is read from the role catalog rather than from the bootstrap name alone, so a role
    // holding the attribute through a membership is recognised too. A failed read answers "not a
    // superuser", which is the restrictive direction.
    if nusadb_sql::rbac::principal(engine, txn, user).is_ok_and(|p| p.superuser) {
        return None;
    }
    if table.starts_with(nusadb_sql::SYSTEM_TABLE_PREFIX) {
        return Some(format!(
            "`{table}` is in the reserved system-catalog namespace (`{}*`); only a superuser may \
             reference it",
            nusadb_sql::SYSTEM_TABLE_PREFIX
        ));
    }
    // COPY never reaches the analyzer, so the privilege check the analyzer would have raised has to
    // be raised here instead — otherwise COPY is a complete read/write bypass of the feature these
    // privileges exist to provide. Reading needs SELECT, loading needs INSERT.
    let privilege = match direction {
        nusadb_sql::ast::CopyDirection::To => nusadb_sql::ast::Privilege::Select,
        nusadb_sql::ast::CopyDirection::From => nusadb_sql::ast::Privilege::Insert,
    };
    // The privilege catalog keys tables by canonical `schema.name`, so this has to name the exact
    // object the load will resolve: the schema the session's lookup found, or the default namespace
    // when it found none, which is also what `lookup_copy_table` does.
    let object = match &copy.schema {
        Some(schema) => format!("{schema}.{table}"),
        // A dot already inside an unqualified name — a flat `information_schema.x`, or a quoted
        // identifier like `"a.b"`. Kept verbatim, as it always was. This does NOT agree with the
        // load, which resolves such a name inside `public`; it is safe only because no writer ever
        // records an owner or grant under a dot-bearing bare name, so the lookup falls back to the
        // superuser and a lesser role is denied. Fail-closed by accident of the key form, not by
        // agreement — do not read this arm as the qualified one above it.
        None if table.contains('.') => table.clone(),
        None => format!("{}.{table}", nusadb_core::engine::PUBLIC_SCHEMA),
    };
    match nusadb_sql::rbac::has_privilege(
        engine,
        txn,
        user,
        nusadb_sql::ast::ObjectKind::Table,
        &object,
        privilege,
    ) {
        Ok(true) => {},
        Ok(false) => {
            return Some(format!(
                "permission denied: {} on table `{object}`",
                privilege.as_str()
            ));
        },
        Err(_) => return Some("could not verify access for COPY".to_owned()),
    }
    // The namespace the load will resolve in, matching `lookup_copy_table` and the privilege key
    // above. A marker is per `(schema, table)` now, so asking by bare name would consult the wrong
    // one.
    let rls_schema = copy
        .schema
        .as_deref()
        .unwrap_or(nusadb_core::engine::PUBLIC_SCHEMA);
    match nusadb_sql::rls_table_enabled(engine, txn, rls_schema, table) {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "row-level security is enabled on `{table}`; COPY is not yet supported under RLS, so it \
             is allowed only for a superuser"
        )),
        Err(_) => Some("could not verify row-level security for COPY".to_owned()),
    }
}

/// Bound on the number of result frames buffered in flight between the blocking executor thread and
/// the async socket writer. A full channel back-pressures the executor (its
/// `blocking_send` parks) until the writer drains, so a large result set never piles up in memory.
const ROW_STREAM_CHANNEL_CAP: usize = 16;

/// Messages buffered in the [`ChannelSink`] before a chunk crosses the channel: one
/// cross-thread send per chunk instead of per message, and a result smaller than one chunk
/// crosses ZERO times — it returns with the outcome. In-flight bound stays
/// `ROW_STREAM_CHANNEL_CAP × SINK_CHUNK` messages (~2048, the old per-message cap's order).
const SINK_CHUNK: usize = 128;

/// The `RowDescriptionTyped` type tag for column type `ty`: the protocol-1.2 element-typed array tag
/// when `array_elements` (negotiated `minor >= 2`), else the plain tag (an `ARRAY` stays `0x0F`).
const fn type_tag_for(ty: nusadb_core::ColumnType, array_elements: bool) -> u8 {
    if array_elements {
        crate::column_type_tag_v2(ty)
    } else {
        crate::column_type_tag(ty)
    }
}

/// A [`RowSink`] that forwards a statement's output rows to the async socket writer as backend
/// A streamed statement's outcome: the `CommandComplete` tag (or error), the buffered message
/// tail (see [`ChannelSink::into_tail`]), the connection's next transaction state, and the
/// moved-back plan cache.
type StreamedOutcome = (
    Result<String, Failure>,
    Vec<BackendMessage>,
    TxnState,
    nusadb_sql::PlanCache,
);

/// The result of [`run_query_streaming`] under an optional inline plan-shape gate:
/// either the statement ran (`Done`), or the caller must re-dispatch it to the blocking pool
/// (`Punt` — guaranteed side-effect-free: no state changed, any probe transaction was rolled back,
/// and nothing buffered for the client survives). Two things punt: the plan-shape gate refusing
/// before execution, and an inline statement that hit a serialization conflict, which is retried on
/// the pool rather than on the reactor.
enum StreamedRun {
    /// The statement ran to an outcome (success or error) — the ordinary result.
    Done(StreamedOutcome),
    /// The plan-shape gate refused inline execution; re-dispatch to the pool. Carries the
    /// moved-in plan cache back (now holding the statement's plan, so the pool re-plan is a
    /// cache hit).
    Punt(nusadb_sql::PlanCache),
}

/// frames over a bounded channel. Runs on the `spawn_blocking`
/// executor thread, so it uses `blocking_send`; a closed receiver (the writer stopped — client gone
/// or a socket write failed) surfaces as an error that aborts the statement.
/// How a [`ChannelSink`]'s overflow chunks travel. `Pool` is the ordinary blocking-thread
/// path; `Inline` backs the reactor-inline statements, whose gate guarantees at
/// most one output row — a flush there is an internal-invariant breach reported loudly (a
/// `blocking_send` on the reactor would panic the runtime instead).
enum SinkTx {
    Pool(mpsc::Sender<Vec<BackendMessage>>),
    Inline,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one negotiated protocol revision or the flush state, read independently"
)]
struct ChannelSink {
    /// Messages buffered until [`SINK_CHUNK`] is reached (then flushed as one channel send) or
    /// the statement ends (then returned to the async side with the outcome).
    buf: Vec<BackendMessage>,
    tx: SinkTx,
    /// When the connection negotiated protocol `minor >= 1`, emit the typed `RowDescriptionTyped`
    /// Otherwise the classic names-only `RowDescription` (byte-identical to 1.0).
    typed: bool,
    /// When the connection negotiated protocol `minor >= 2`, an `ARRAY` column's tag carries its
    /// element type (protocol 1.2). Implies `typed`.
    array_elements: bool,
    /// When the connection negotiated protocol `minor >= 4`, columns are described by
    /// `RowDescriptionMeta` (protocol 1.4). Implies `array_elements`.
    meta: bool,
    /// Whether any chunk has been handed to the channel — that is, whether output has passed the
    /// point where this side can still take it back. Read by the auto-commit retry: what is merely
    /// *buffered* can be discarded and produced again, what has been sent cannot.
    flushed: bool,
}

impl ChannelSink {
    fn send(&mut self, msg: BackendMessage) -> Result<(), nusadb_sql::Error> {
        self.buf.push(msg);
        if self.buf.len() >= SINK_CHUNK {
            match &self.tx {
                SinkTx::Pool(tx) => {
                    self.flushed = true;
                    tx.blocking_send(std::mem::replace(
                        &mut self.buf,
                        Vec::with_capacity(SINK_CHUNK),
                    ))
                    .map_err(|_| {
                        nusadb_sql::Error::Coded {
                            message: "client connection closed".to_owned(),
                            sqlstate: "08006", // connection_failure
                        }
                    })?;
                },
                SinkTx::Inline => {
                    return Err(nusadb_sql::Error::Internal(
                        "inline statement exceeded its buffered output".to_owned(),
                    ));
                },
            }
        }
        Ok(())
    }

    /// The buffered tail — everything since the last chunk flush — handed back to the async
    /// side with the statement outcome, so a small result never crosses the channel at all.
    fn into_tail(self) -> Vec<BackendMessage> {
        self.buf
    }

    /// Discard what this statement produced, reporting whether that was possible.
    ///
    /// `false` means a chunk already went to the client, so the output cannot be unsaid and the
    /// statement must not be run a second time — the client would receive those rows twice. The
    /// auto-commit retry asks this before every re-attempt, which is why a large streaming `SELECT`
    /// that conflicts part-way through is reported rather than retried, while a DML statement (no
    /// rows at all) and a small result that never filled a chunk still can be.
    fn reset_if_unsent(&mut self) -> bool {
        if self.flushed {
            return false;
        }
        self.buf.clear();
        true
    }
}

impl RowSink for ChannelSink {
    fn columns(&mut self, columns: &[String]) -> Result<(), nusadb_sql::Error> {
        if self.meta {
            let described = columns
                .iter()
                .map(|name| described_column(name, None, None))
                .collect();
            return self.send(BackendMessage::RowDescriptionMeta { columns: described });
        }
        self.send(BackendMessage::RowDescription {
            columns: columns.to_vec(),
        })
    }

    fn wants_origins(&self) -> bool {
        self.meta
    }

    fn columns_described(
        &mut self,
        names: &[String],
        types: &[nusadb_core::ColumnType],
        origins: &[Option<nusadb_sql::ColumnOrigin>],
    ) -> Result<(), nusadb_sql::Error> {
        if !self.meta || names.len() != types.len() || names.len() != origins.len() {
            return self.columns_typed(names, types);
        }
        let columns = names
            .iter()
            .zip(types)
            .zip(origins)
            .map(|((name, ty), origin)| described_column(name, Some(*ty), origin.as_ref()))
            .collect();
        self.send(BackendMessage::RowDescriptionMeta { columns })
    }

    fn columns_typed(
        &mut self,
        names: &[String],
        types: &[nusadb_core::ColumnType],
    ) -> Result<(), nusadb_sql::Error> {
        if self.meta && names.len() == types.len() {
            let columns = names
                .iter()
                .zip(types)
                .map(|(name, ty)| described_column(name, Some(*ty), None))
                .collect();
            return self.send(BackendMessage::RowDescriptionMeta { columns });
        }
        if self.typed && names.len() == types.len() {
            let columns = names
                .iter()
                .zip(types)
                .map(|(name, ty)| (name.clone(), type_tag_for(*ty, self.array_elements)))
                .collect();
            self.send(BackendMessage::RowDescriptionTyped { columns })
        } else {
            self.columns(names)
        }
    }

    fn row(&mut self, row: &[Value]) -> Result<(), nusadb_sql::Error> {
        let values = row.iter().map(|v| value_to_field(v.clone())).collect();
        self.send(BackendMessage::DataRow { values })
    }
}

/// One column of a `RowDescriptionMeta` (protocol 1.4): its name, the type tag and type modifier
/// of `ty` (`UNKNOWN` and none without a type), and what `origin` says of its source table column,
/// nullability and identity (unknown, empty and no without one).
fn described_column(
    name: &str,
    ty: Option<nusadb_core::ColumnType>,
    origin: Option<&nusadb_sql::ColumnOrigin>,
) -> crate::messages::ColumnMeta {
    use crate::messages::{FLAG_IDENTITY, NULLABILITY_NOT_NULL, NULLABILITY_NULLABLE};
    // A table column's declared type carries its length or precision; an expression's own type
    // carries what the expression has.
    let declared = origin.map(|o| o.declared).or(ty);
    let mut flags = 0;
    if let Some(origin) = origin {
        flags |= if origin.nullable {
            NULLABILITY_NULLABLE
        } else {
            NULLABILITY_NOT_NULL
        };
        if origin.identity {
            flags |= FLAG_IDENTITY;
        }
    }
    crate::messages::ColumnMeta {
        name: name.to_owned(),
        type_tag: ty.map_or(0, |ty| type_tag_for(ty, true)),
        type_modifier: declared.map_or(-1, crate::type_modifier),
        flags,
        schema: origin.map(|o| o.schema.clone()).unwrap_or_default(),
        table: origin.map(|o| o.table.clone()).unwrap_or_default(),
        column: origin.map(|o| o.column.clone()).unwrap_or_default(),
    }
}

/// The `CommandComplete` tag for a streamed statement: the row result reports its statement kind
/// (`SELECT n`, or `INSERT`/`UPDATE`/`DELETE n` for a `... RETURNING`, the rows already having gone
/// to the sink); otherwise the ordinary [`command_tag`].
fn stream_command_tag(outcome: &StreamOutcome) -> String {
    match outcome {
        StreamOutcome::Rows { count, command, .. } => match command {
            RowsCommand::Select => format!("SELECT {count}"),
            RowsCommand::Insert => format!("INSERT {count}"),
            RowsCommand::Update => format!("UPDATE {count}"),
            RowsCommand::Delete => format!("DELETE {count}"),
            RowsCommand::Fetch => format!("FETCH {count}"),
        },
        StreamOutcome::Other(result) => command_tag(result),
    }
}

/// Run one statement against `engine` as `user`, streaming any output rows into `tx` as backend
/// frames. Mirrors [`run_query`]'s one-transaction-per-statement discipline (analyze
/// and execute share a snapshot, then auto-commit or roll back). Returns the `CommandComplete` tag on
/// success. Runs on a blocking thread; `tx` is dropped on return, closing the channel.
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "per-connection context (engine, cluster, database, statement text, params, user, the \
              row channel, txn state, and the move-in/move-out plan cache) plus independent output \
              and gating flags (typed, array-elements, point-get gate, plan-cache bypass)"
)]
fn run_query_streaming(
    engine: &dyn StorageEngine,
    cluster: &Arc<dyn DatabaseCluster>,
    database: &str,
    sql: &str,
    stmt: nusadb_sql::ast::Statement,
    user: &str,
    tx: SinkTx,
    state: TxnState,
    typed: bool,
    array_elements: bool,
    notices: bool,
    plan_cache: nusadb_sql::PlanCache,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    cursors: &std::sync::Mutex<nusadb_sql::CursorStore>,
    prepared: &std::sync::Mutex<nusadb_sql::PreparedStore>,
    point_get_gate: bool,
    bypass_cache: bool,
) -> StreamedRun {
    // A thread may hold notices an earlier statement left behind; this one's start clean.
    nusadb_sql::notice::clear();
    let run = run_statement_streaming(
        engine,
        cluster,
        database,
        sql,
        stmt,
        user,
        tx,
        state,
        typed,
        array_elements,
        plan_cache,
        settings,
        cursors,
        prepared,
        point_get_gate,
        bypass_cache,
    );
    match run {
        // The notices go last in the buffered tail: after every row, before the completion.
        StreamedRun::Done((outcome, mut tail, new_state, cache)) => {
            tail.extend(notice_messages(notices));
            StreamedRun::Done((outcome, tail, new_state, cache))
        },
        // Nothing ran that the pool will not run again.
        StreamedRun::Punt(cache) => {
            nusadb_sql::notice::clear();
            StreamedRun::Punt(cache)
        },
    }
}

/// The body of [`run_query_streaming`], which wraps it with the statement's notices.
#[allow(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    clippy::too_many_lines,
    reason = "the streaming statement's context, unchanged from the wrapper that passes it on"
)]
fn run_statement_streaming(
    engine: &dyn StorageEngine,
    cluster: &Arc<dyn DatabaseCluster>,
    database: &str,
    sql: &str,
    stmt: nusadb_sql::ast::Statement,
    user: &str,
    tx: SinkTx,
    state: TxnState,
    typed: bool,
    array_elements: bool,
    mut plan_cache: nusadb_sql::PlanCache,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    cursors: &std::sync::Mutex<nusadb_sql::CursorStore>,
    prepared: &std::sync::Mutex<nusadb_sql::PreparedStore>,
    point_get_gate: bool,
    bypass_cache: bool,
) -> StreamedRun {
    use nusadb_sql::ast::Statement;
    // Parsed (and parameter-bound) by the caller on the reactor — a parse error never reaches
    // this function.
    let mut stmt = stmt;
    // CREATE/DROP/ALTER DATABASE are cluster operations handled by the server, not the engine.
    // They produce a command tag (no rows), like a transaction-control statement.
    if let Some((result, state)) = intercept_database_stmt(
        cluster.as_ref(),
        engine,
        database,
        state,
        effective_read_only(engine, state, settings),
        user,
        settings,
        &stmt,
    ) {
        return StreamedRun::Done((
            result
                .map(|r| command_tag(&r))
                .map_err(|e| (e.to_string(), e.code())),
            Vec::new(),
            state,
            plan_cache,
        ));
    }
    let _owners = database_owners_for(&stmt, cluster);
    // `SELECT ... FROM nusadb_databases` lists the cluster (cross-engine wire-layer state); rewrite
    // it to an inline VALUES relation so the executor streams it with full SQL semantics.
    rewrite_database_catalog(&mut stmt, cluster.as_ref());
    // Transaction-control statements produce no rows; run them through the same state machine the
    // buffered (extended-query) path uses, then report the tag. The channel sender is dropped
    // unused, so the connection side immediately sees an empty row stream.
    let control = match &stmt {
        Statement::BeginTransaction(ts) => Some(begin_txn(engine, state, settings, ts)),
        Statement::Commit { chain } => Some(commit_txn(engine, state, settings, *chain)),
        Statement::Rollback { chain } => Some(rollback_txn(engine, state, settings, *chain)),
        Statement::PrepareTransaction(gid) => Some(prepare_txn(
            engine,
            state,
            settings,
            Some(cursors),
            gid,
            &effective_user(user, settings),
            database,
        )),
        Statement::CommitPrepared(gid) => Some(finish_prepared_txn(
            engine,
            state,
            gid,
            true,
            &effective_user(user, settings),
        )),
        Statement::RollbackPrepared(gid) => Some(finish_prepared_txn(
            engine,
            state,
            gid,
            false,
            &effective_user(user, settings),
        )),
        Statement::Checkpoint => Some(checkpoint_txn(
            engine,
            state,
            &effective_user(user, settings),
        )),
        Statement::Reindex(
            target @ (nusadb_sql::ast::ReindexTarget::Database(_)
            | nusadb_sql::ast::ReindexTarget::Schema(_)),
        ) => Some(reindex_each_table_txn(
            engine,
            target,
            &effective_user(user, settings),
            &settings_snapshot(settings, database),
            state,
        )),
        Statement::SetConstraints(_) if !in_transaction_block(&state) => {
            Some((Ok(set_constraints_outside_block()), state))
        },
        // `SET TRANSACTION ...`: re-begin in an untouched transaction, refused after any query
        // or outside a transaction. `SET SESSION CHARACTERISTICS ...` sets the session default.
        Statement::SetTransaction(ts) => Some(set_transaction_txn(engine, ts, state)),
        Statement::SetSessionCharacteristics(ts) => Some(session_default(settings, ts, state)),
        savepoint @ (Statement::Savepoint(_)
        | Statement::RollbackToSavepoint(_)
        | Statement::ReleaseSavepoint(_)) => {
            Some(savepoint_txn_and_gucs(engine, settings, savepoint, state))
        },
        // `SET ROLE` produces no rows either, and must land on the same settings store the
        // buffered path writes — otherwise which of the two paths served the statement would
        // decide whether the switch took effect. Authorized as the login role (see the buffered
        // arm for why), and recorded only once the executor has approved it.
        Statement::SetRole(_) => {
            let (result, new_state) =
                run_stmt_in_state(engine, database, stmt.clone(), user, state, settings);
            if let Ok(ExecutionResult::RoleSet(role)) = &result {
                record_assumed_role(settings, role.as_deref());
            }
            Some((result, new_state))
        },
        _ => None,
    };
    if let Some((result, new_state)) = control {
        return StreamedRun::Done((
            result
                .map(|r| command_tag(&r))
                .map_err(|e| (e.to_string(), e.code())),
            Vec::new(),
            new_state,
            plan_cache,
        ));
    }
    // Session-variable control over-wire: handled against this connection's GUC store.
    match stmt {
        Statement::SetVariable(sv) => {
            let (result, new_state) = set_variable_txn(engine, settings, sv, state);
            return StreamedRun::Done((
                result
                    .map(|r| command_tag(&r))
                    .map_err(|e| (e.to_string(), e.code())),
                Vec::new(),
                new_state,
                plan_cache,
            ));
        },
        // `SHOW name` produces one row; render it straight into the sink (the executor has no
        // per-connection session to run it), then report the `SHOW` tag.
        Statement::Show(name) => {
            let (result, tail) =
                run_show_streaming(engine, &name, settings, state, tx, typed, array_elements);
            return StreamedRun::Done((result, tail, state, plan_cache));
        },
        _ => {},
    }

    // A row/DML statement: stream it within the connection's transaction context. The snapshot
    // carries the connection database for `CURRENT_DATABASE()` and the effective
    // transaction isolation.
    let mut snapshot = settings_snapshot(settings, database);
    stamp_transaction_state(engine, &mut snapshot, state);
    let mut sink = ChannelSink {
        buf: Vec::with_capacity(SINK_CHUNK),
        tx,
        typed,
        array_elements,
        meta: array_elements && column_meta_negotiated(settings),
        flushed: false,
    };
    // Everything past the control statements runs as the assumed role when `SET ROLE` set one, so
    // a switched session's reads and writes are checked against the role it switched to.
    let acting = effective_user(user, settings);
    // A `set_config` of an earlier statement on this thread is never this statement's.
    drop(nusadb_sql::take_session_writes());
    let run = stream_stmt_in_state(
        engine,
        stmt,
        sql,
        &acting,
        state,
        &mut sink,
        &mut plan_cache,
        &snapshot,
        cursors,
        prepared,
        point_get_gate,
        bypass_cache,
    );
    // What `set_config` set lasts once the statement succeeded, as `SET` would have set it.
    let writes = nusadb_sql::take_session_writes();
    let (outcome, new_state) = match run {
        StmtRun::Done(outcome, new_state) => (outcome, new_state),
        // Nothing survives to the client and state is unchanged — either the gate refused before
        // execution, or a conflicting inline statement rolled back and recalled its buffer for the
        // pool to retry. A cacheable statement left its plan in the cache for the pool's re-plan; a
        // parameterized one bypasses the cache and the pool simply re-plans it fresh.
        StmtRun::Punt => return StreamedRun::Punt(plan_cache),
    };
    if outcome.is_ok() {
        let in_txn = matches!(state, TxnState::Active { .. });
        for write in writes {
            store_setting(settings, write.name, write.value, write.local, in_txn);
        }
    }
    StreamedRun::Done((
        outcome
            .map(|o| stream_command_tag(&o))
            .map_err(|e| (e.to_string(), e.code())),
        sink.into_tail(),
        new_state,
        plan_cache,
    ))
}

/// `SHOW name` over the streaming path: render the one-row result into a fresh sink and hand
/// back its buffered tail with the `SHOW` tag (the body of `run_query_streaming`'s Show arm).
fn run_show_streaming(
    engine: &dyn StorageEngine,
    name: &str,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    state: TxnState,
    tx: SinkTx,
    typed: bool,
    array_elements: bool,
) -> (Result<String, Failure>, Vec<BackendMessage>) {
    let mut snapshot = settings.lock().map(|s| s.clone()).unwrap_or_default();
    stamp_transaction_state(engine, &mut snapshot, state);
    let mut sink = ChannelSink {
        buf: Vec::with_capacity(SINK_CHUNK),
        tx,
        typed,
        array_elements,
        meta: array_elements && column_meta_negotiated(settings),
        flushed: false,
    };
    let pushed = show_result(name, &snapshot).and_then(|r| push_result_rows(r, &mut sink));
    (
        pushed
            .map(|()| "SHOW".to_owned())
            .map_err(|e| (e.to_string(), e.code())),
        sink.into_tail(),
    )
}

/// Push a server-rendered row result (`SHOW ...`) into the streaming sink; any other
/// [`ExecutionResult`] carries no rows and is a no-op.
fn push_result_rows(
    result: ExecutionResult,
    sink: &mut ChannelSink,
) -> Result<(), nusadb_sql::Error> {
    let ExecutionResult::Rows { columns, rows, .. } = result else {
        return Ok(());
    };
    if sink.meta {
        // A setting's value is text.
        let types = vec![nusadb_core::ColumnType::Text; columns.len()];
        sink.columns_typed(&columns, &types)?;
    } else {
        sink.columns(&columns)?;
    }
    for row in &rows {
        sink.row(row)?;
    }
    Ok(())
}

/// Streaming counterpart of [`run_stmt_in_state`]: rejected in a failed transaction, streamed into
/// the open transaction (no commit, abort-to-`Failed` on error), or auto-committed in `Auto`.
#[allow(
    clippy::too_many_arguments,
    reason = "threads engine, statement, statement text, user, txn state, the row sink, the plan \
              cache, and the per-connection GUC snapshot — each a distinct per-statement concern"
)]
/// The result of [`stream_stmt_in_state`]: the statement ran (`Done`), or it must be re-dispatched
/// to the blocking pool (`Punt` — the connection state is unchanged and any auto-commit transaction
/// was rolled back). Punting happens when the inline plan-shape gate refuses a statement before any
/// execution side effect, and when an inline statement hits a serialization conflict it must not
/// retry on the reactor.
enum StmtRun {
    /// The statement executed; the ordinary (outcome, next-state) pair.
    Done(Result<StreamOutcome, nusadb_sql::Error>, TxnState),
    /// The plan-shape gate refused inline execution; nothing ran.
    Punt,
}

/// Plan a streamed statement, consulting the per-connection plan cache only when it is safe.
///
/// The cache keys on the SQL text. A statement carrying bound parameters has had its `$n`
/// placeholders replaced with the supplied values before it reaches the planner, so two executions
/// of one prepared statement share the same text yet require different plans. Serving the second
/// from the first's cache entry would return the first parameter set's rows. Such a statement plans
/// fresh (`bypass_cache`), matching how the pooled path has always run parameterized work. A simple
/// query carries no parameters, so its text fully determines its plan and it caches normally.
fn plan_streamed_stmt(
    bypass_cache: bool,
    plan_cache: &mut nusadb_sql::PlanCache,
    sql: &str,
    stmt: nusadb_sql::ast::Statement,
    catalog: &dyn nusadb_sql::Catalog,
    engine: &dyn StorageEngine,
) -> Result<nusadb_sql::PhysicalPlan, nusadb_sql::Error> {
    if bypass_cache {
        Ok(nusadb_sql::plan(nusadb_sql::analyze(stmt, catalog)?))
    } else {
        nusadb_sql::plan_cached(plan_cache, sql, stmt, catalog, engine)
    }
}

/// Execute a streamed statement, routing per-connection session-state plans through the right store —
/// a cursor plan (`DECLARE`/`FETCH`/`CLOSE`) through this connection's
/// [`CursorStore`](nusadb_sql::CursorStore), a `PREPARE`/`EXECUTE`/`DEALLOCATE` through its
/// [`PreparedStore`](nusadb_sql::PreparedStore) — and everything else through the ordinary
/// settings-aware path. Only a session-state plan takes a lock, so the hot path for normal statements
/// is byte-for-byte unchanged.
#[allow(
    clippy::too_many_arguments,
    reason = "the per-statement execution context (plan, engine, txn, user, settings snapshot, sink) \
              plus this connection's two session-state stores (cursors, prepared) — each a distinct \
              concern, not worth bundling"
)]
fn execute_streamed_with_session_state(
    physical: nusadb_sql::PhysicalPlan,
    engine: &dyn StorageEngine,
    txn: TxnId,
    in_transaction_block: bool,
    user: &str,
    snapshot: &HashMap<String, String>,
    cursors: &std::sync::Mutex<nusadb_sql::CursorStore>,
    prepared: &std::sync::Mutex<nusadb_sql::PreparedStore>,
    sink: &mut ChannelSink,
) -> Result<StreamOutcome, nusadb_sql::Error> {
    if nusadb_sql::is_cursor_plan(&physical) {
        let mut store = cursors
            .lock()
            .map_err(|_| nusadb_sql::Error::Internal("cursor store lock poisoned".to_owned()))?;
        return nusadb_sql::execute_in_txn_as_streaming_with_cursors(
            physical,
            engine,
            txn,
            user,
            snapshot,
            &mut store,
            in_transaction_block,
            sink,
        );
    }
    if nusadb_sql::is_prepare_plan(&physical) {
        let mut store = prepared
            .lock()
            .map_err(|_| nusadb_sql::Error::Internal("prepared store lock poisoned".to_owned()))?;
        return nusadb_sql::execute_in_txn_as_streaming_with_prepared(
            physical, engine, txn, user, snapshot, &mut store, sink,
        );
    }
    execute_in_txn_as_streaming_with_settings(physical, engine, txn, user, snapshot, sink)
}

#[allow(
    clippy::too_many_arguments,
    reason = "threads the per-statement transaction context, the inline point-get gate flag, and \
              the plan-cache bypass for parameterized statements; each is a distinct concern"
)]
fn stream_stmt_in_state(
    engine: &dyn StorageEngine,
    stmt: nusadb_sql::ast::Statement,
    sql: &str,
    user: &str,
    state: TxnState,
    sink: &mut ChannelSink,
    plan_cache: &mut nusadb_sql::PlanCache,
    snapshot: &HashMap<String, String>,
    cursors: &std::sync::Mutex<nusadb_sql::CursorStore>,
    prepared: &std::sync::Mutex<nusadb_sql::PreparedStore>,
    point_get_gate: bool,
    bypass_cache: bool,
) -> StmtRun {
    match state {
        TxnState::Failed { .. } => StmtRun::Done(
            Err(nusadb_sql::Error::TransactionAborted(
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
            )),
            state,
        ),
        TxnState::Active {
            txn,
            isolation,
            started,
            ..
        } => {
            // The RC/RU statement snapshot is refreshed at the execution choke-point
            // (`execute_in_txn_as_streaming_with_settings` → `execute_in_txn` / `stream_select_rows`),
            // identically for the simple- and extended-query paths, so no protocol can drift onto a
            // stale snapshot. Planning below reads the catalog under the
            // transaction's current view, matching the simple-query path which also plans pre-refresh.
            let physical = match plan_streamed_stmt(
                bypass_cache,
                plan_cache,
                sql,
                stmt,
                &EngineCatalog::new(engine, txn, user, snapshot),
                engine,
            ) {
                Ok(physical) => physical,
                // A plan error is reported identically on either path — no reason to punt.
                Err(e) => {
                    return StmtRun::Done(
                        Err(e),
                        TxnState::Failed {
                            txn,
                            isolation,
                            started,
                        },
                    );
                },
            };
            // Inline point-get gate: admit only a bounded unique-key point lookup onto the reactor. The
            // check runs where the plan already exists, so an admitted statement pays ZERO
            // extra work over the pool path. Nothing has executed yet — punting leaves the
            // open transaction exactly as it was.
            if point_get_gate && !nusadb_sql::plan_is_inline_point_get(&physical) {
                return StmtRun::Punt;
            }
            let outcome = execute_streamed_with_session_state(
                physical, engine, txn, true, user, snapshot, cursors, prepared, sink,
            );
            #[cfg(test)]
            fault::after_execute(sql, matches!(sink.tx, SinkTx::Inline));
            match outcome {
                Ok(o) => StmtRun::Done(
                    Ok(o),
                    TxnState::Active {
                        txn,
                        dirty: true,
                        isolation,
                        started,
                    },
                ),
                Err(e) => StmtRun::Done(
                    Err(e),
                    TxnState::Failed {
                        txn,
                        isolation,
                        started,
                    },
                ),
            }
        },
        TxnState::Auto => stream_stmt_autocommit(
            engine,
            stmt,
            sql,
            user,
            sink,
            plan_cache,
            snapshot,
            cursors,
            prepared,
            point_get_gate,
            bypass_cache,
        ),
    }
}

/// The auto-commit arm of [`stream_stmt_in_state`]: one transaction per statement, retried on a
/// serialization conflict.
///
/// A single auto-commit statement committed nothing and has shown the application no intermediate
/// result, so re-running it is what a correct client retry loop would do (see
/// [`nusadb_sql::retry`]). Streaming adds a second condition the buffered path does not have: rows
/// are produced *towards* the client, so a re-run is sound only while everything produced so far can
/// still be discarded. [`ChannelSink::reset_if_unsent`] decides that — a long `SELECT` that has
/// already flushed a chunk reports its conflict instead, and only statements whose output is still
/// recallable are attempted again.
#[allow(
    clippy::too_many_arguments,
    reason = "the arm's own context, unchanged from the caller it was split out of"
)]
fn stream_stmt_autocommit(
    engine: &dyn StorageEngine,
    stmt: nusadb_sql::ast::Statement,
    sql: &str,
    user: &str,
    sink: &mut ChannelSink,
    plan_cache: &mut nusadb_sql::PlanCache,
    snapshot: &HashMap<String, String>,
    cursors: &std::sync::Mutex<nusadb_sql::CursorStore>,
    prepared: &std::sync::Mutex<nusadb_sql::PreparedStore>,
    point_get_gate: bool,
    bypass_cache: bool,
) -> StmtRun {
    let budget = nusadb_sql::retry::budget(
        snapshot
            .get(nusadb_sql::retry::MAX_AUTOCOMMIT_RETRIES)
            .map(String::as_str),
    );
    // An inline statement runs on the reactor rather than a blocking thread, so it must not retry
    // *here*: the back-off sleeps, and sleeping on the reactor stalls every other connection sharing
    // that thread. The statement timeout is armed after the inline attempt returns, too, so a retry
    // here would also be the one place nothing bounds it. Such a statement punts back to the pool
    // instead (below) and is retried there, where both problems are already solved.
    let inline = matches!(sink.tx, SinkTx::Inline);
    // Each attempt re-plans from the statement, so the spare kept here is the AST — cheaper to copy
    // than a plan, and re-planning under the new transaction's catalog view is what a fresh attempt
    // should do anyway. It is `None` once no attempt is left, which is how the budget is enforced;
    // an inline statement keeps none at all, so the path built to skip a dispatch hop pays nothing.
    let mut spare = (!inline && budget > 0).then(|| stmt.clone());
    let mut current = stmt;
    let mut attempt = 0_u32;
    let _ = nusadb_sql::retry::take_lasting_effect(lasting_effect_key(snapshot));
    loop {
        // A re-attempt reports only its own notices, not the abandoned attempt's.
        nusadb_sql::notice::clear();
        let txn = match begin_auto(engine, snapshot) {
            Ok(txn) => txn,
            Err(e) => return StmtRun::Done(Err(e.into()), TxnState::Auto),
        };
        let _unwind = RollbackOnUnwind::new(engine, txn);
        let physical = match plan_streamed_stmt(
            bypass_cache,
            plan_cache,
            sql,
            current,
            &EngineCatalog::new(engine, txn, user, snapshot),
            engine,
        ) {
            Ok(physical) => physical,
            Err(e) => {
                let _ = deferred::rollback(engine, txn);
                return StmtRun::Done(Err(e), TxnState::Auto);
            },
        };
        // Inline point-get (see the Active arm): plan-only so far — roll the probe transaction back
        // and punt with no visible effect.
        if point_get_gate && !nusadb_sql::plan_is_inline_point_get(&physical) {
            let _ = deferred::rollback(engine, txn);
            return StmtRun::Punt;
        }
        // A cursor statement is settled with its one-statement transaction, so a `WITH HOLD`
        // cursor declared by an attempt that then fails to commit does not linger (and does not make
        // the retry below collide with its own name).
        let settle = nusadb_sql::is_cursor_plan(&physical).then_some(cursors);
        let outcome = execute_streamed_with_session_state(
            physical, engine, txn, false, user, snapshot, cursors, prepared, sink,
        );
        #[cfg(test)]
        fault::after_execute(sql, inline);
        let failure = match outcome {
            Ok(o) => match deferred::commit(engine, txn) {
                Ok(()) => {
                    end_cursor_transaction(settle, true);
                    return StmtRun::Done(Ok(o), TxnState::Auto);
                },
                Err(e) => {
                    let _ = deferred::rollback(engine, txn);
                    e
                },
            },
            Err(err) => {
                let _ = deferred::rollback(engine, txn);
                err
            },
        };
        end_cursor_transaction(settle, false);
        // A failure re-running cannot resolve, or one there is no attempt left for: reported exactly
        // as it arrived, so an application's own retry loop still sees its `40001`.
        if !nusadb_sql::retry::is_retryable_conflict(&failure) {
            return StmtRun::Done(Err(failure), TxnState::Auto);
        }
        // An attempt that did something a rollback does not undo is not run again, here or on
        // the pool.
        if nusadb_sql::retry::take_lasting_effect(lasting_effect_key(snapshot)) {
            return StmtRun::Done(Err(failure), TxnState::Auto);
        }
        // Rows already on their way to the client cannot be unsaid, so the conflict stands.
        if !sink.reset_if_unsent() {
            return StmtRun::Done(Err(failure), TxnState::Auto);
        }
        // An inline statement hands the retry to the pool rather than doing it on the reactor. The
        // transaction is rolled back and the buffer has just been recalled, so this satisfies the
        // same "nothing ran, nothing was sent" contract the point-get gate's punt relies on. A
        // session that switched the retry off is not punted: it asked to be told about the first
        // conflict, and the pool would retry it.
        if inline && budget > 0 {
            return StmtRun::Punt;
        }
        let Some(next) = spare.take() else {
            return StmtRun::Done(Err(failure), TxnState::Auto);
        };
        // A statement out of time, or one the client asked to cancel, stops retrying and reports the
        // cancellation — the same answer the buffered path gives, so a client cannot tell which path
        // served it. Checking here also means a `statement_timeout` bounds the whole sequence rather
        // than each attempt.
        if let Err(cancelled) = nusadb_sql::cancel::check() {
            return StmtRun::Done(Err(cancelled), TxnState::Auto);
        }
        attempt += 1;
        spare = (attempt < budget).then(|| next.clone());
        current = next;
        nusadb_sql::retry::back_off(attempt);
    }
}

/// Execute `sql` and stream its result frames to `conn` as they are produced (simple
/// query path). The statement runs on a blocking thread feeding a bounded channel; this side writes
/// each `RowDescription`/`DataRow` to the socket as it arrives, then a final `CommandComplete` (on
/// success) or `Error` (on failure). Returns whether the statement succeeded, for metrics.
///
/// A statement-timeout timer trips the cancel token exactly as [`run_blocking`] does. A socket write
/// failure mid-stream aborts: the channel is dropped (unblocking the producer) and the error is
/// returned to the connection loop.
///
/// # Errors
/// Propagates socket write/encode errors.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::fn_params_excessive_bools,
    reason = "a streaming simple-query handler threads connection, engine, statement, user, \
              cancellation, timeout, txn state, and the typed-RowDescription flag — each a distinct \
              concern not worth bundling into a parameter struct; the length is the linear \
              parse → inline-gate → pool-dispatch → frame-pump protocol script"
)]
async fn stream_query_to_conn<S>(
    conn: &mut Connection<S>,
    engine: &Arc<dyn StorageEngine>,
    cluster: &Arc<dyn DatabaseCluster>,
    database: &str,
    sql: String,
    // Bound `$n` parameters. Empty for the simple-query path; the extended-query (portal) path passes
    // the values `Bind` supplied, which `BoundParams::bind` binds as their declared types.
    params: &BoundParams,
    user: String,
    cancel: nusadb_sql::cancel::CancelToken,
    statement_timeout: Option<Duration>,
    // The connection's transaction state. It is set to the state the statement leaves before the
    // statement's outcome is written, so a connection that fails while writing still ends the
    // transaction the statement left open, not the one it found.
    txn_state: &mut TxnState,
    typed: bool,
    array_elements: bool,
    // Protocol minor 3: the statement's notices are sent ahead of its completion.
    notices: bool,
    mut plan_cache: nusadb_sql::PlanCache,
    settings: &Arc<std::sync::Mutex<HashMap<String, String>>>,
    cursors: &Arc<std::sync::Mutex<nusadb_sql::CursorStore>>,
    prepared: &Arc<std::sync::Mutex<nusadb_sql::PreparedStore>>,
    // Extended-query `Execute` must NOT repeat `RowDescription` (that is `Describe`'s job) — set for
    // the portal path so the streamed frames carry only `DataRow`s + `CommandComplete`.
    suppress_row_description: bool,
    // Held by the blocking-pool run for as long as it works, for the connection's teardown.
    in_flight: &InFlight,
) -> io::Result<(bool, TxnState, nusadb_sql::PlanCache)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let state = *txn_state;

    // A session told to end runs nothing more: the statement fails before it starts, and its
    // error is sent as the session's end (`57P01`); the block it leaves rolls back as the
    // connection closes.
    if conn.terminating() {
        *txn_state = state.aborted();
        conn.write_frame(&error_response_coded(TERMINATED_MESSAGE, TERMINATED_CODE).encode()?)
            .await?;
        return Ok((false, *txn_state, plan_cache));
    }

    // Parse on the reactor (pure CPU, microseconds) — the parse error path writes its response
    // here exactly as the blocking path used to after the join, and the parsed statement drives
    // the inline gate below.
    let stmt = match parse(&sql).and_then(|s| params.bind(s)) {
        Ok(stmt) => stmt,
        Err(e) => {
            // A statement refused before it runs fails an open block like any other error.
            *txn_state = state.aborted();
            conn.write_frame(&error_response_coded(&e.to_string(), &e.code()).encode()?)
                .await?;
            return Ok((false, *txn_state, plan_cache));
        },
    };
    if let Some(refused) = refused_in_failed_block(state, &stmt) {
        conn.write_frame(&error_response_coded(&refused.to_string(), &refused.code()).encode()?)
            .await?;
        return Ok((false, state, plan_cache));
    }

    // Reactor-inline statements skip the measured ~36us spawn_blocking dispatch+join hop:
    // FROM-less pure SELECTs (bounded CPU over one synthesized row) and unique-key
    // point lookups (at most one row off a few B-tree pages — the descent may
    // fault pages in from disk on the reactor, the accepted trade for skipping the hop). Both
    // gates are default-deny. A point-get candidate is admitted INSIDE the execution path, where
    // its plan exists anyway (`plan_is_inline_point_get` — a unique-index point bound): an
    // admitted statement pays zero extra work over the pool path, and a refused one PUNTS
    // side-effect-free back to the pool below (its plan cached when cacheable; a parameterized
    // statement re-plans fresh).
    let mut stmt = stmt;
    // Bound parameters were substituted into `stmt` above, so this plan is specific to these values
    // and must not be cached under the shared SQL text (a reused prepared statement would then get
    // the previous parameter set's rows). The simple-query path passes no parameters and caches.
    //
    // Once this connection owns a temporary schema, an unqualified name can be shadowed by a temp
    // table the plan cache's per-table fingerprint cannot track (creating `temp.t` does not change
    // `public.t`'s version, so a plan cached for `public.t` would be served stale). Bypass the cache
    // for the whole connection while its temp schema exists — correct, and paid only by the niche
    // sessions that use temp tables; the common no-temp connection keeps full caching.
    let bypass_plan_cache =
        !params.is_empty() || connection_temp_schema_exists(engine.as_ref(), settings);
    let from_less = nusadb_sql::ast::from_less_pure_select(&stmt);
    let point_get = !from_less && nusadb_sql::ast::point_get_candidate(&stmt);
    // While the engine holds new transactions back (a checkpoint draining the active set), an
    // inline statement would park this reactor thread in `begin`, and with it every other
    // connection sharing the thread, including the ones whose COMMIT the checkpoint is waiting
    // for. Such a statement takes the pool path instead, where waiting is harmless. A pause that
    // starts between this check and the inline `begin` still parks the thread, but for a bounded
    // time: the pause budget plus one checkpoint.
    if (from_less || point_get) && !engine.admission_paused() {
        // Keep the parsed statement for the (rare) punt re-dispatch; candidates that don't
        // punt pay one small AST clone.
        let backup = point_get.then(|| stmt.clone());
        // A panic here would otherwise unwind the connection task from the reactor. Caught, it fails
        // just this statement with `XX000` and aborts an open block, as the pool path does when a
        // statement panics there; the connection stays usable. A transaction the statement began
        // for itself was rolled back on the way out (`RollbackOnUnwind`).
        let run = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _cancel_guard = nusadb_sql::cancel::scope(Arc::clone(&cancel));
            run_query_streaming(
                engine.as_ref(),
                cluster,
                database,
                &sql,
                stmt,
                &user,
                SinkTx::Inline,
                state,
                typed,
                array_elements,
                notices,
                plan_cache,
                settings,
                cursors,
                prepared,
                point_get,
                bypass_plan_cache,
            )
        }));
        let run = match run {
            Ok(run) => run,
            Err(payload) => {
                log_statement_panic(&*payload);
                // Notices raised before the panic belong to a statement that reports none.
                nusadb_sql::notice::clear();
                *txn_state = state.aborted();
                let ok = write_statement_outcome(
                    conn,
                    Err(("internal execution error".to_owned(), INTERNAL_ERROR.into())),
                    Vec::new(),
                    suppress_row_description,
                )
                .await?;
                // The plan cache went down with the statement; resume with an empty one.
                return Ok((ok, state.aborted(), nusadb_sql::PlanCache::new()));
            },
        };
        match run {
            StreamedRun::Done((outcome, tail, new_state, new_cache)) => {
                if point_get {
                    INLINE_POINT_GET_RUNS.fetch_add(1, Ordering::Relaxed);
                }
                *txn_state = new_state;
                let ok =
                    write_statement_outcome(conn, outcome, tail, suppress_row_description).await?;
                return Ok((ok, new_state, new_cache));
            },
            StreamedRun::Punt(cache) => {
                plan_cache = cache;
                stmt = match backup {
                    Some(stmt) => stmt,
                    // Reachable: the `from_less` gate keeps no backup, and a serialization
                    // conflict punts from either gate. Re-parsing is the fallback — do NOT turn
                    // this arm into a panic on the assumption that only point-gets punt.
                    None => match parse(&sql).and_then(|s| params.bind(s)) {
                        Ok(stmt) => stmt,
                        Err(e) => {
                            conn.write_frame(
                                &error_response_coded(&e.to_string(), &e.code()).encode()?,
                            )
                            .await?;
                            return Ok((false, state, plan_cache));
                        },
                    },
                };
            },
        }
    }

    let timer = effective_statement_timeout(settings, statement_timeout).map(|deadline| {
        let token = Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(deadline).await;
            token.store(true, Ordering::Relaxed);
        })
    });

    let (tx, mut rx) = mpsc::channel::<Vec<BackendMessage>>(ROW_STREAM_CHANNEL_CAP);
    let engine = Arc::clone(engine);
    let cluster = Arc::clone(cluster);
    let database = database.to_owned();
    let settings = Arc::clone(settings);
    let cursors = Arc::clone(cursors);
    let prepared = Arc::clone(prepared);
    let in_flight = in_flight.clone();
    let task = tokio::task::spawn_blocking(move || {
        let _busy = in_flight.enter();
        let _cancel_guard = nusadb_sql::cancel::scope(cancel);
        match run_query_streaming(
            engine.as_ref(),
            &cluster,
            &database,
            &sql,
            stmt,
            &user,
            SinkTx::Pool(tx),
            state,
            typed,
            array_elements,
            notices,
            plan_cache,
            &settings,
            &cursors,
            &prepared,
            false,
            bypass_plan_cache,
        ) {
            StreamedRun::Done(outcome) => outcome,
            // Structurally unreachable: only the point-get gate punts, and the pool path runs
            // with the gate off.
            StreamedRun::Punt(plan_cache) => (
                Err((
                    "internal: the pool path cannot punt".to_owned(),
                    nusadb_sql::INTERNAL_ERROR.into(),
                )),
                Vec::new(),
                state,
                plan_cache,
            ),
        }
    });

    // Write frames to the socket as the executor produces them — one channel hop per
    // SINK_CHUNK-message chunk, bounded by the channel capacity.
    let mut write_err: Option<io::Error> = None;
    'chunks: while let Some(chunk) = rx.recv().await {
        for msg in chunk {
            // The portal path suppresses `RowDescription` — `Describe` already sent it.
            if suppress_row_description
                && matches!(
                    msg,
                    BackendMessage::RowDescription { .. }
                        | BackendMessage::RowDescriptionTyped { .. }
                        | BackendMessage::RowDescriptionMeta { .. }
                )
            {
                continue;
            }
            let frame = match msg.encode() {
                Ok(frame) => frame,
                Err(e) => {
                    write_err = Some(io::Error::other(format!("frame encode failed: {e}")));
                    break 'chunks;
                },
            };
            if let Err(e) = conn.write_frame(&frame).await {
                write_err = Some(e);
                break 'chunks;
            }
        }
    }
    // Drop the receiver so a producer parked on a full channel (or still running after a write
    // error) unblocks, then collect its outcome.
    drop(rx);
    let (outcome, tail, new_state, new_cache) = task.await.unwrap_or_else(|join| {
        if let Ok(payload) = join.try_into_panic() {
            log_statement_panic(&*payload);
        }
        // The blocking task panicked: its moved-in plan cache is gone, so resume with an empty one
        // (cold but correct). The statement may have done part of its work in an open block, which
        // must not be committed, so the block is aborted as after any failed statement.
        (
            Err(("internal execution error".to_owned(), INTERNAL_ERROR.into())),
            Vec::new(),
            state.aborted(),
            nusadb_sql::PlanCache::new(),
        )
    });
    if let Some(timer) = timer {
        timer.abort();
    }

    *txn_state = new_state;
    if let Some(err) = write_err {
        return Err(err);
    }
    let ok = write_statement_outcome(conn, outcome, tail, suppress_row_description).await?;
    Ok((ok, new_state, new_cache))
}

/// Write a streamed statement's buffered tail (strictly after every flushed chunk) and its
/// closing `CommandComplete`/`Error` frame; returns whether the statement succeeded. Shared by
/// the blocking-pool path and the reactor-inline path.
async fn write_statement_outcome<S>(
    conn: &mut Connection<S>,
    outcome: Result<String, Failure>,
    tail: Vec<BackendMessage>,
    // The portal path suppresses `RowDescription` in the buffered tail too (see the reactor loop).
    suppress_row_description: bool,
) -> io::Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for msg in tail {
        if suppress_row_description
            && matches!(
                msg,
                BackendMessage::RowDescription { .. }
                    | BackendMessage::RowDescriptionTyped { .. }
                    | BackendMessage::RowDescriptionMeta { .. }
            )
        {
            continue;
        }
        conn.write_frame(&msg.encode()?).await?;
    }
    match outcome {
        Ok(tag) => {
            conn.write_frame(&command_complete(&tag).encode()?).await?;
            Ok(true)
        },
        Err((message, code)) => {
            conn.write_frame(&error_response_coded(&message, &code).encode()?)
                .await?;
            Ok(false)
        },
    }
}

/// The wire connection's transaction state across statements (transaction-over-wire).
///
/// `Auto` means every statement is its own auto-committed transaction (the historical behaviour);
/// `Active`/`Failed` hold the explicit transaction opened by `BEGIN` until `COMMIT`/`ROLLBACK`.
/// `Failed` is an errored transaction that, per standard SQL semantics, only `COMMIT`/`ROLLBACK` can
/// leave (intervening statements are rejected).
#[derive(Clone, Copy, Debug)]
enum TxnState {
    Auto,
    Active {
        txn: TxnId,
        /// Whether any statement (or savepoint operation) has run inside this transaction. The
        /// engine fixes isolation at `begin`, so `SET TRANSACTION ISOLATION LEVEL` is honored by
        /// re-beginning the transaction, observably equivalent **only** while it is untouched (the
        /// reference engine likewise requires it "before any query"); afterwards it is refused.
        dirty: bool,
        /// The level the engine transaction was begun with, carried so `SHOW
        /// transaction_isolation` / `current_setting` report the level actually enforced,
        /// not the session default.
        isolation: IsolationLevel,
        /// When the block began (`BEGIN`, or the first statement of a multi-statement query),
        /// in microseconds since the Unix epoch: the instant `NOW()` reports in every statement
        /// of the block. Kept when `SET TRANSACTION` re-begins the engine transaction.
        started: i64,
    },
    Failed {
        txn: TxnId,
        /// Kept through failure so a `ROLLBACK TO SAVEPOINT` recovery (back to `Active`) and
        /// introspection still know the transaction's level.
        isolation: IsolationLevel,
        /// The block's start time, kept so a `ROLLBACK TO SAVEPOINT` recovery still reports it.
        started: i64,
    },
}

impl TxnState {
    /// The `ReadyForQuery` status byte (`I`/`T`/`E`) for this state.
    const fn status(self) -> TxnStatus {
        match self {
            Self::Auto => TxnStatus::Idle,
            Self::Active { .. } => TxnStatus::InTransaction,
            Self::Failed { .. } => TxnStatus::Failed,
        }
    }

    /// The state after an error: an open transaction block becomes failed, anything else is kept.
    const fn aborted(self) -> Self {
        match self {
            Self::Active {
                txn,
                isolation,
                started,
                ..
            } => Self::Failed {
                txn,
                isolation,
                started,
            },
            other => other,
        }
    }

    /// The open transaction (if any) — used to roll back at connection teardown.
    const fn open_txn(self) -> Option<TxnId> {
        match self {
            Self::Auto => None,
            Self::Active { txn, .. } | Self::Failed { txn, .. } => Some(txn),
        }
    }

    /// The open transaction block and the time it began, or `None` in autocommit.
    const fn open_block(self) -> Option<(TxnId, i64)> {
        match self {
            Self::Auto => None,
            Self::Active { txn, started, .. } | Self::Failed { txn, started, .. } => {
                Some((txn, started))
            },
        }
    }

    /// How a `NOTIFY` issued in this state is handled (transactional NOTIFY): delivered eagerly in
    /// `Auto`, queued in an active transaction, rejected in a failed one.
    const fn notify_phase(self) -> NotifyPhase {
        match self {
            Self::Auto => NotifyPhase::Autocommit,
            Self::Active { .. } => NotifyPhase::InTransaction,
            Self::Failed { .. } => NotifyPhase::Aborted,
        }
    }
}

/// The start of the transaction block `state` holds open, if any, for the session registry.
const fn block_start(state: TxnState) -> Option<i64> {
    match state.open_block() {
        Some((_, started)) => Some(started),
        None => None,
    }
}

/// How the session registry lists a connection waiting for its client in `state`, with the start
/// of the block it holds open.
const fn waiting_state(state: TxnState) -> (nusadb_sql::sessions::SessionState, Option<i64>) {
    use nusadb_sql::sessions::SessionState;
    match state {
        TxnState::Auto => (SessionState::Idle, None),
        TxnState::Active { started, .. } => (SessionState::IdleInTransaction, Some(started)),
        TxnState::Failed { started, .. } => (SessionState::IdleInFailedTransaction, Some(started)),
    }
}

/// Stamp the connection's transaction state into a GUC snapshot.
///
/// The **effective** isolation: inside a transaction block, the level the engine transaction was
/// begun with; in autocommit, the session default the next statement's transaction will use.
/// Written after the store copy, so it always wins: `SHOW transaction_isolation` /
/// `current_setting` cannot misreport the enforced level.
///
/// The block's start time, so `NOW()` reports the same instant in every statement of the block;
/// in autocommit the key is removed and `NOW()` reads the statement's own start.
fn stamp_transaction_state(
    engine: &dyn StorageEngine,
    snapshot: &mut HashMap<String, String>,
    state: TxnState,
) {
    let level = match state {
        TxnState::Active { isolation, .. } | TxnState::Failed { isolation, .. } => isolation,
        TxnState::Auto => session_isolation(snapshot),
    };
    snapshot.insert(
        "transaction_isolation".to_owned(),
        isolation_guc_text(level).to_owned(),
    );
    let read_only = state.open_txn().map_or_else(
        || session_read_only(snapshot),
        |txn| read_only::is_read_only(engine, txn),
    );
    snapshot.insert(
        "transaction_read_only".to_owned(),
        if read_only { "on" } else { "off" }.to_owned(),
    );
    nusadb_sql::stamp_transaction_start(snapshot, state.open_block());
}

/// The isolation level the connection's next transaction begins with: an explicit
/// `SET default_transaction_isolation` / `SET [SESSION CHARACTERISTICS AS] TRANSACTION ISOLATION
/// LEVEL` recorded in the GUC store wins; otherwise the engine default. An unparseable stored
/// value cannot happen ([`apply_set_variable`] validates the GUC on `SET`), but fail safe to the
/// default anyway.
fn session_isolation(snapshot: &HashMap<String, String>) -> IsolationLevel {
    snapshot
        .get("default_transaction_isolation")
        .and_then(|text| parse_isolation_guc(text))
        .unwrap_or_default()
}

/// The access mode the connection's next transaction begins with: `default_transaction_read_only`
/// (which `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY` also sets), off by default.
fn session_read_only(snapshot: &HashMap<String, String>) -> bool {
    snapshot
        .get("default_transaction_read_only")
        .is_some_and(|v| v == "on")
}

/// Whether the statement about to run is in a read-only transaction: the open block's mode, or in
/// autocommit the session's default.
fn effective_read_only(
    engine: &dyn StorageEngine,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
) -> bool {
    state.open_txn().map_or_else(
        || settings.lock().is_ok_and(|store| session_read_only(&store)),
        |txn| read_only::is_read_only(engine, txn),
    )
}

/// Begin the one-statement transaction of an auto-committed statement, at the session's default
/// isolation and access mode.
fn begin_auto(
    engine: &dyn StorageEngine,
    snapshot: &HashMap<String, String>,
) -> nusadb_core::Result<TxnId> {
    let txn = engine.begin(session_isolation(snapshot))?;
    read_only::set_read_only(engine, txn, session_read_only(snapshot));
    Ok(txn)
}

/// The engine-level isolation for a parsed `BEGIN`/`SET TRANSACTION` level (the AST keeps its own
/// enum so the parser does not depend on `nusadb-core` types).
const fn core_isolation(level: nusadb_sql::ast::IsolationLevel) -> IsolationLevel {
    match level {
        nusadb_sql::ast::IsolationLevel::ReadUncommitted => IsolationLevel::ReadUncommitted,
        nusadb_sql::ast::IsolationLevel::ReadCommitted => IsolationLevel::ReadCommitted,
        nusadb_sql::ast::IsolationLevel::RepeatableRead => IsolationLevel::RepeatableRead,
        nusadb_sql::ast::IsolationLevel::Serializable => IsolationLevel::Serializable,
    }
}

/// Parse the GUC spelling of an isolation level (case-insensitive, the reference engine's forms).
fn parse_isolation_guc(text: &str) -> Option<IsolationLevel> {
    match text.trim().to_ascii_lowercase().as_str() {
        "read uncommitted" => Some(IsolationLevel::ReadUncommitted),
        "read committed" => Some(IsolationLevel::ReadCommitted),
        "repeatable read" => Some(IsolationLevel::RepeatableRead),
        "serializable" => Some(IsolationLevel::Serializable),
        _ => None,
    }
}

/// The GUC spelling of an isolation level (what `SHOW`/`current_setting` report).
const fn isolation_guc_text(level: IsolationLevel) -> &'static str {
    match level {
        IsolationLevel::ReadUncommitted => "read uncommitted",
        IsolationLevel::ReadCommitted => "read committed",
        IsolationLevel::RepeatableRead => "repeatable read",
        IsolationLevel::Serializable => "serializable",
    }
}

/// `SET TRANSACTION ...` over the wire.
///
/// - Outside a transaction: refused with SQLSTATE `25P01`; there is no transaction to configure
///   (`SET SESSION CHARACTERISTICS AS TRANSACTION` sets the default later ones begin with).
/// - `ISOLATION LEVEL` in an **untouched** transaction re-begins the engine transaction at the
///   requested level (observably equivalent: nothing has run). After the transaction has run a
///   statement it is refused with `25001` and the transaction aborts.
/// - `READ ONLY` makes the transaction read-only at any point. `READ WRITE` makes a read-only
///   transaction writable again only before its first query (`25001` after it), and never inside a
///   savepoint taken while it was read-only (`25001`), which would give the mode back on `RELEASE`.
/// - The session default is left alone, so a later transaction reverts.
fn set_transaction_txn(
    engine: &dyn StorageEngine,
    ts: &nusadb_sql::ast::TransactionSettings,
    state: TxnState,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    let (txn, dirty, isolation, started) = match state {
        TxnState::Failed { .. } => {
            return (
                Err(nusadb_sql::Error::TransactionAborted(
                    "current transaction is aborted, commands ignored until end of transaction \
                     block"
                        .to_owned(),
                )),
                state,
            );
        },
        TxnState::Auto => {
            return (
                Err(nusadb_sql::Error::NoActiveTransaction(
                    "SET TRANSACTION can only be used inside a transaction; use SET SESSION \
                     CHARACTERISTICS AS TRANSACTION to change the session's default"
                        .to_owned(),
                )),
                TxnState::Auto,
            );
        },
        TxnState::Active {
            txn,
            dirty,
            isolation,
            started,
        } => (txn, dirty, isolation, started),
    };
    let failed = |message: &str| {
        (
            Err(nusadb_sql::Error::Coded {
                message: message.to_owned(),
                sqlstate: "25001", // active_sql_transaction
            }),
            TxnState::Failed {
                txn,
                isolation,
                started,
            },
        )
    };
    let wants_read_only = ts
        .access_mode
        .map(|mode| matches!(mode, nusadb_sql::ast::AccessMode::ReadOnly));
    if wants_read_only == Some(false) && read_only::is_read_only(engine, txn) {
        if read_only::in_read_only_savepoint(engine, txn) {
            return failed("cannot set transaction read-write mode inside a read-only transaction");
        }
        if dirty {
            return failed("transaction read-write mode must be set before any query");
        }
    }
    let mut txn = txn;
    let mut isolation = isolation;
    if let Some(level) = ts.isolation {
        if dirty {
            return failed("SET TRANSACTION ISOLATION LEVEL must be called before any query");
        }
        // Nothing ran yet: an engine transaction at the new level is indistinguishable from this
        // one, so swap them, keeping the access mode.
        let was_read_only = read_only::is_read_only(engine, txn);
        let _ = deferred::rollback(engine, txn);
        let level = core_isolation(level);
        match engine.begin(level) {
            Ok(new_txn) => {
                read_only::set_read_only(engine, new_txn, was_read_only);
                txn = new_txn;
                isolation = level;
            },
            Err(e) => return (Err(e.into()), TxnState::Auto),
        }
    }
    if let Some(read_only) = wants_read_only {
        read_only::set_read_only(engine, txn, read_only);
    }
    (
        Ok(ExecutionResult::TransactionCharacteristicsSet),
        TxnState::Active {
            txn,
            dirty,
            isolation,
            started,
        },
    )
}

/// `SET SESSION CHARACTERISTICS AS TRANSACTION ...` over the wire: records the isolation as the
/// connection's `default_transaction_isolation` and the access mode as its
/// `default_transaction_read_only`, so every later `BEGIN` / auto-committed statement begins with
/// them. An open transaction keeps its own.
fn session_default(
    settings: &std::sync::Mutex<HashMap<String, String>>,
    ts: &nusadb_sql::ast::TransactionSettings,
    state: TxnState,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    if let TxnState::Failed { .. } = state {
        return (
            Err(nusadb_sql::Error::TransactionAborted(
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
            )),
            state,
        );
    }
    if let Ok(mut store) = settings.lock() {
        let in_txn = in_transaction_block(&state);
        if let Some(level) = ts.isolation {
            let value = isolation_guc_text(core_isolation(level));
            if in_txn {
                record_txn_guc(
                    &mut store,
                    "default_transaction_isolation",
                    Some(value),
                    false,
                );
            }
            store.insert("default_transaction_isolation".to_owned(), value.to_owned());
        }
        if let Some(mode) = ts.access_mode {
            let value = if matches!(mode, nusadb_sql::ast::AccessMode::ReadOnly) {
                "on"
            } else {
                "off"
            };
            if in_txn {
                record_txn_guc(
                    &mut store,
                    "default_transaction_read_only",
                    Some(value),
                    false,
                );
            }
            store.insert("default_transaction_read_only".to_owned(), value.to_owned());
        }
    }
    (Ok(ExecutionResult::TransactionCharacteristicsSet), state)
}

/// `SET transaction_read_only = on | off` (plain or `LOCAL`): inside a transaction it is
/// `SET TRANSACTION READ ONLY | READ WRITE`; outside one it has no transaction to set and does
/// nothing. It cannot be `RESET` (`0A000`). Any other parameter is set in the connection's store.
fn set_variable_txn(
    engine: &dyn StorageEngine,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    sv: nusadb_sql::ast::SetVariable,
    state: TxnState,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    if !sv.name.eq_ignore_ascii_case("transaction_read_only") {
        let result = apply_set_variable(settings, sv, in_transaction_block(&state));
        return (result, state);
    }
    let Some(value) = sv.value else {
        return (
            Err(nusadb_sql::Error::Coded {
                message: "parameter \"transaction_read_only\" cannot be reset".to_owned(),
                sqlstate: "0A000", // feature_not_supported
            }),
            state.aborted(),
        );
    };
    let read_only = match nusadb_sql::canonicalize_bool_setting("transaction_read_only", &value) {
        Ok(v) => v == "on",
        Err(e) => return (Err(e), state.aborted()),
    };
    if !in_transaction_block(&state) {
        return (Ok(ExecutionResult::VariableSet), state);
    }
    let ts = nusadb_sql::ast::TransactionSettings {
        isolation: None,
        access_mode: Some(if read_only {
            nusadb_sql::ast::AccessMode::ReadOnly
        } else {
            nusadb_sql::ast::AccessMode::ReadWrite
        }),
    };
    let (result, new_state) = set_transaction_txn(engine, &ts, state);
    (result.map(|_| ExecutionResult::VariableSet), new_state)
}

/// How the current transaction state treats a `NOTIFY` (see [`TxnState::notify_phase`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotifyPhase {
    /// No explicit transaction: deliver immediately.
    Autocommit,
    /// Inside an active transaction: queue until COMMIT.
    InTransaction,
    /// Inside a failed transaction: reject (commands are ignored until the block ends).
    Aborted,
}

/// A transaction-control statement, classified from its SQL so the connection loop can apply its
/// effect on the queued `NOTIFY`s ([`PendingNotifications`]) after the statement runs.
enum TxnControl {
    Begin,
    Commit,
    Rollback,
    /// `PREPARE TRANSACTION`: the transaction leaves the connection, committed or not, so what the
    /// connection queued for it is dropped like a rollback's.
    Prepare,
    Savepoint(String),
    Release(String),
    RollbackTo(String),
}

/// Classify `sql` as a transaction-control statement, or `None` for anything else. A cheap first-word
/// guard avoids parsing every simple query twice; only a `BEGIN`/`COMMIT`/`ROLLBACK`/`SAVEPOINT`/
/// `RELEASE`/`START`/`END`/`ABORT` prefix reaches the parse.
fn txn_control_kind(sql: &str) -> Option<TxnControl> {
    use nusadb_sql::ast::Statement;
    let head = nusadb_sql::skip_leading_comments(sql);
    let looks = [
        "begin",
        "start",
        "commit",
        "end",
        "rollback",
        "abort",
        "savepoint",
        "release",
        "prepare",
    ]
    .iter()
    .any(|kw| {
        head.get(..kw.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(kw))
    });
    if !looks {
        return None;
    }
    match parse(sql).ok()? {
        Statement::BeginTransaction(_) => Some(TxnControl::Begin),
        Statement::Commit { .. } => Some(TxnControl::Commit),
        Statement::Rollback { .. } => Some(TxnControl::Rollback),
        Statement::Savepoint(name) => Some(TxnControl::Savepoint(name)),
        Statement::ReleaseSavepoint(name) => Some(TxnControl::Release(name)),
        Statement::RollbackToSavepoint(name) => Some(TxnControl::RollbackTo(name)),
        Statement::PrepareTransaction(_) => Some(TxnControl::Prepare),
        _ => None,
    }
}

/// A temporary table registered for a non-default `ON COMMIT` action on this connection.
#[derive(Clone)]
struct OnCommitEntry {
    /// The connection's temporary schema (`nusadb_temp_<pid>`).
    schema: String,
    /// The (case-folded) table name.
    table: String,
    /// The table the statement created, tracked once it is known (see
    /// [`nusadb_sql::executor::tracked_tables`]). The action follows that table under whatever
    /// name it has by then, and goes with it when it is dropped, so a later table that takes the
    /// name is never touched.
    tracked: Option<u64>,
    /// The action to apply at commit — [`DeleteRows`](nusadb_sql::ast::OnCommit::DeleteRows) or
    /// [`Drop`](nusadb_sql::ast::OnCommit::Drop) (never `PreserveRows`).
    action: nusadb_sql::ast::OnCommit,
}

/// A connection's `ON COMMIT` registry for temporary tables.
///
/// The connection loop owns it because it is the only place that sees every transaction boundary
/// (autocommit statement commits *and* explicit `COMMIT`/`ROLLBACK`). `ON COMMIT DELETE ROWS` empties
/// a table's rows at the end of **every** transaction; `ON COMMIT DROP` drops the table at the end of
/// the transaction that created it. Neither fires on `ROLLBACK`.
#[derive(Default)]
struct OnCommitRegistry {
    /// Registrations whose creating transaction has committed. A `DELETE ROWS` entry persists (fired
    /// at every later commit); a `DROP` entry is fired once, then removed.
    committed: Vec<OnCommitEntry>,
    /// Registrations made by `CREATE TEMP ... ON COMMIT` inside the *current* explicit transaction —
    /// promoted to `committed` on its `COMMIT`, discarded on `ROLLBACK` (the table never existed).
    pending: Vec<OnCommitEntry>,
}

impl OnCommitRegistry {
    /// Forget `entries`, and the tables they track.
    fn release(entries: impl IntoIterator<Item = OnCommitEntry>) {
        for entry in entries {
            if let Some(token) = entry.tracked {
                nusadb_sql::executor::tracked_tables::untrack(token);
            }
        }
    }
}

impl Drop for OnCommitRegistry {
    fn drop(&mut self) {
        Self::release(self.committed.drain(..).chain(self.pending.drain(..)));
    }
}

/// If `sql` is a `CREATE TEMPORARY TABLE ... ON COMMIT {DELETE ROWS | DROP}`, return the registration
/// it should produce (qualified by this connection's temp schema). `None` for anything else — an
/// ordinary create, `ON COMMIT PRESERVE ROWS`, or a non-temp table (which the analyzer rejects
/// anyway). A cheap prefix/substring guard avoids parsing every statement.
fn detect_on_commit_create(sql: &str, temp_schema: &str) -> Option<OnCommitEntry> {
    let head = nusadb_sql::skip_leading_comments(sql);
    if !head
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("create"))
    {
        return None;
    }
    // A loose guard (`ON` and `COMMIT` may be split by a line break or a comment); the parse
    // below decides.
    if !sql.to_ascii_lowercase().contains("commit") {
        return None;
    }
    let nusadb_sql::ast::Statement::CreateTable(ct) = parse(sql).ok()? else {
        return None;
    };
    if !ct.temporary {
        return None;
    }
    match ct.on_commit {
        nusadb_sql::ast::OnCommit::DeleteRows | nusadb_sql::ast::OnCommit::Drop => {
            Some(OnCommitEntry {
                schema: temp_schema.to_owned(),
                table: ct.name,
                tracked: None,
                action: ct.on_commit,
            })
        },
        nusadb_sql::ast::OnCommit::PreserveRows => None,
    }
}

/// Keep the cursors in step with one statement of an explicit transaction. A `SAVEPOINT`,
/// `RELEASE SAVEPOINT` or `ROLLBACK TO SAVEPOINT` that succeeded is noted, the last closing the
/// cursors declared since its savepoint. Otherwise the cursors that end with the transaction close:
/// `old_state`/`new_state` bracket one statement: when it left the transaction block, the transaction committed only if it was active,
/// the statement was a `COMMIT` and it succeeded. A `COMMIT` of a failed transaction, one the engine
/// refused, and a `ROLLBACK` all roll back. Auto-commit statements settle their own cursors in
/// [`stream_stmt_autocommit`].
fn settle_cursors_after_stmt(
    cursors: &std::sync::Mutex<nusadb_sql::CursorStore>,
    control: Option<&TxnControl>,
    ok: bool,
    old_state: TxnState,
    new_state: TxnState,
) {
    // A savepoint statement that succeeded inside the block: the cursors follow the savepoints.
    if ok
        && in_transaction_block(&new_state)
        && let Some(
            control @ (TxnControl::Savepoint(_)
            | TxnControl::Release(_)
            | TxnControl::RollbackTo(_)),
        ) = control
    {
        if let Ok(mut store) = cursors.lock() {
            match control {
                TxnControl::Savepoint(name) => store.note_savepoint(name),
                TxnControl::Release(name) => store.note_release(name),
                TxnControl::RollbackTo(name) => store.note_rollback_to(name),
                _ => {},
            }
        }
        return;
    }
    if !in_transaction_block(&old_state) || in_transaction_block(&new_state) {
        return;
    }
    let committed = ok
        && matches!(old_state, TxnState::Active { .. })
        && matches!(control, Some(TxnControl::Commit));
    end_cursor_transaction(Some(cursors), committed);
}

/// Apply [`CursorStore::end_transaction`](nusadb_sql::CursorStore::end_transaction) to `cursors`,
/// when given. A poisoned lock is skipped: the connection is already being torn down.
fn end_cursor_transaction(
    cursors: Option<&std::sync::Mutex<nusadb_sql::CursorStore>>,
    committed: bool,
) {
    if let Some(mut store) = cursors.and_then(|c| c.lock().ok()) {
        store.end_transaction(committed);
    }
}

/// Fold a statement's ON COMMIT effect into the connection registry and return the actions to fire
/// **now** (empty unless a transaction just committed with registered tables).
///
/// `create` is the registration this statement produced (from [`detect_on_commit_create`], `None`
/// otherwise); `control` classifies a transaction-control statement; `ok` is whether the statement
/// succeeded; `old_state`/`new_state` bracket the connection's transaction state across it.
#[allow(
    clippy::too_many_arguments,
    reason = "the registry, the engine that resolves a new entry's table, and the statement's outcome"
)]
fn on_commit_after_stmt(
    reg: &mut OnCommitRegistry,
    engine: &dyn StorageEngine,
    create: Option<OnCommitEntry>,
    control: Option<&TxnControl>,
    ok: bool,
    old_state: TxnState,
    new_state: TxnState,
) -> Vec<OnCommitEntry> {
    let old_active = matches!(old_state, TxnState::Active { .. });
    let old_failed = matches!(old_state, TxnState::Failed { .. });
    let now_auto = matches!(new_state, TxnState::Auto);
    // 1) Register a just-created ON COMMIT temp table: inside an explicit transaction it is pending
    //    (takes effect only if that transaction commits); in autocommit its own commit fires it below.
    //    The table is told by its id from here on (seen by the transaction that created it).
    if ok && let Some(mut entry) = create {
        let found = match new_state.open_txn() {
            Some(txn) => engine.lookup_table_as_of_in(txn, &entry.schema, &entry.table),
            None => engine.lookup_table_in(&entry.schema, &entry.table),
        };
        entry.tracked = found
            .ok()
            .flatten()
            .map(|table| nusadb_sql::executor::tracked_tables::track(engine, table.id));
        if old_active {
            reg.pending.push(entry);
        } else {
            reg.committed.push(entry);
        }
    }
    // 2) End-of-explicit-transaction bookkeeping. A COMMIT of a *failed* transaction is a rollback.
    let explicit_commit =
        ok && old_active && matches!(control, Some(TxnControl::Commit)) && now_auto;
    let explicit_abort = matches!(control, Some(TxnControl::Rollback | TxnControl::Prepare))
        || (old_failed && matches!(control, Some(TxnControl::Commit)));
    if explicit_commit {
        reg.committed.append(&mut reg.pending);
    } else if explicit_abort {
        OnCommitRegistry::release(reg.pending.drain(..));
    }
    // 3) Fire on any real commit: an explicit COMMIT, or an autocommit statement's own commit (a
    //    BEGIN opens a transaction rather than committing, so it never fires).
    let autocommit_commit = ok
        && matches!(old_state, TxnState::Auto)
        && now_auto
        && !matches!(control, Some(TxnControl::Begin));
    if (explicit_commit || autocommit_commit) && !reg.committed.is_empty() {
        let to_fire = reg.committed.clone();
        // DELETE ROWS entries persist across commits; a DROP fires exactly once, then is removed
        // (its table, still tracked by the copy being fired, is released once the action ran).
        reg.committed
            .retain(|e| matches!(e.action, nusadb_sql::ast::OnCommit::DeleteRows));
        to_fire
    } else {
        Vec::new()
    }
}

/// Apply one temporary-table `ON COMMIT` action in a fresh autocommit transaction, run *after* the
/// user's own commit. `DELETE ROWS` empties the table; `DROP` removes it (`IF EXISTS`, so a redundant
/// fire is harmless). Reuses the ordinary execute path so index / catalog upkeep is identical.
///
/// The action applies to the table the entry was made for, under the name it has now (it may have
/// been renamed since). `Ok(false)` when that table is gone, so the entry is spent.
fn fire_on_commit_action(
    engine: &dyn StorageEngine,
    database: &str,
    user: &str,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    entry: &OnCommitEntry,
) -> Result<bool, nusadb_sql::Error> {
    let (schema, table) = match entry.tracked {
        Some(token) => {
            let txn = engine.begin(IsolationLevel::default())?;
            let found = nusadb_sql::executor::tracked_tables::resolve(engine, txn, token);
            let _ = deferred::rollback(engine, txn);
            match found? {
                Some(table) => (table.schema, table.name),
                None => return Ok(false),
            }
        },
        None => (entry.schema.clone(), entry.table.clone()),
    };
    let schema = schema.replace('"', "\"\"");
    let table = table.replace('"', "\"\"");
    let qname = format!("\"{schema}\".\"{table}\"");
    let sql = match entry.action {
        nusadb_sql::ast::OnCommit::DeleteRows => format!("TRUNCATE TABLE {qname}"),
        nusadb_sql::ast::OnCommit::Drop => format!("DROP TABLE IF EXISTS {qname}"),
        nusadb_sql::ast::OnCommit::PreserveRows => return Ok(true),
    };
    let stmt = parse(&sql)?;
    let (result, _state) =
        run_stmt_in_state(engine, database, stmt, user, TxnState::Auto, settings);
    result.map(|_| true)
}

/// Fire every queued temporary-table `ON COMMIT` action on a blocking thread (the actions run engine
/// transactions). A failure is logged rather than surfaced, since the user's own statement has already
/// committed and its `CommandComplete` has been sent — but a non-durable temp table left with stale
/// rows is never silently accepted as correct. The entries of tables that are gone (dropped by the
/// session, or by a superuser in another session) leave the registry.
async fn fire_on_commit_actions(
    engine: &Arc<dyn StorageEngine>,
    database: &str,
    user: &str,
    settings: &Arc<std::sync::Mutex<HashMap<String, String>>>,
    to_fire: Vec<OnCommitEntry>,
    reg: &mut OnCommitRegistry,
) {
    if to_fire.is_empty() {
        return;
    }
    let engine = Arc::clone(engine);
    let database = database.to_owned();
    let user = user.to_owned();
    let settings = Arc::clone(settings);
    let fired = to_fire.clone();
    let gone = tokio::task::spawn_blocking(move || {
        let mut gone = Vec::new();
        for entry in to_fire {
            match fire_on_commit_action(engine.as_ref(), &database, &user, &settings, &entry) {
                Ok(true) => {},
                Ok(false) => gone.extend(entry.tracked),
                Err(e) => tracing::warn!(
                    schema = %entry.schema,
                    table = %entry.table,
                    action = ?entry.action,
                    error = %e,
                    "failed to apply ON COMMIT action for a temporary table"
                ),
            }
        }
        gone
    })
    .await
    .unwrap_or_default();
    // A table that is gone takes its entry with it; a `DROP` entry has done its one action.
    let spent = |entry: &OnCommitEntry| {
        matches!(entry.action, nusadb_sql::ast::OnCommit::Drop)
            || entry.tracked.is_some_and(|token| gone.contains(&token))
    };
    reg.committed.retain(|entry| !spent(entry));
    OnCommitRegistry::release(fired.into_iter().filter(spent));
}

/// A connection's queue of `NOTIFY`s issued inside the current explicit transaction (transactional
/// NOTIFY, like the reference engine). Notifications are delivered only on `COMMIT` ([`flush`](Self::flush)) and
/// discarded on `ROLLBACK` ([`discard`](Self::discard)). Savepoint marks let `ROLLBACK TO SAVEPOINT`
/// discard only the notifications queued *after* that savepoint, mirroring the reference engine.
#[derive(Default)]
struct PendingNotifications {
    /// Queued `(channel, payload)` in issue order.
    queue: Vec<(String, String)>,
    /// `(savepoint name, queue length when the savepoint was established)`, innermost last.
    marks: Vec<(String, usize)>,
}

impl PendingNotifications {
    /// Queue a `NOTIFY` issued in the current transaction.
    fn enqueue(&mut self, channel: String, payload: String) {
        self.queue.push((channel, payload));
    }

    /// Record a `SAVEPOINT`, remembering the queue length so a later `ROLLBACK TO` can trim back to it.
    fn savepoint(&mut self, name: String) {
        self.marks.push((name, self.queue.len()));
    }

    /// `RELEASE SAVEPOINT name`: drop the named savepoint and any established after it; the queued
    /// notifications stay (they merge into the enclosing transaction, like the reference engine).
    fn release(&mut self, name: &str) {
        if let Some(pos) = self.marks.iter().rposition(|(n, _)| n == name) {
            self.marks.truncate(pos);
        }
    }

    /// `ROLLBACK TO SAVEPOINT name`: discard notifications queued after the savepoint; keep the
    /// savepoint itself (it can be rolled back to again) and drop any established after it.
    fn rollback_to(&mut self, name: &str) {
        if let Some(pos) = self.marks.iter().rposition(|(n, _)| n == name)
            && let Some(&(_, len)) = self.marks.get(pos)
        {
            self.queue.truncate(len);
            self.marks.truncate(pos + 1);
        }
    }

    /// Discard the whole queue (`ROLLBACK`, or a fresh `BEGIN`).
    fn discard(&mut self) {
        self.queue.clear();
        self.marks.clear();
    }

    /// Deliver the queued notifications to their listeners and clear the queue (`COMMIT`).
    /// Identical `(channel, payload)` pairs are collapsed to a single delivery, like the reference engine.
    fn flush(&mut self, pid: u32, database: &str) {
        let mut seen = std::collections::HashSet::new();
        for (channel, payload) in self.queue.drain(..) {
            if seen.insert((channel.clone(), payload.clone())) {
                let notification = notify::Notification {
                    pid,
                    channel: channel.clone(),
                    payload,
                };
                notify::notify(database, &channel, &notification);
            }
        }
        self.marks.clear();
    }
}

/// Run one statement honouring the connection's transaction state, returning the result and the new
/// state. Explicit `BEGIN`/`COMMIT`/`ROLLBACK` open/close the transaction; every other statement
/// runs in the open transaction (no commit) or, in `Auto`, in its own auto-committed transaction.
#[allow(
    clippy::too_many_arguments,
    reason = "per-connection context (engine, cluster, database, user, settings, session stores) \
              threaded verbatim"
)]
fn run_query_txn(
    engine: &dyn StorageEngine,
    cluster: &Arc<dyn DatabaseCluster>,
    database: &str,
    sql: &str,
    params: &BoundParams,
    user: &str,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    stores: &SessionStores,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    use nusadb_sql::ast::Statement;
    let mut stmt = match parse(sql).and_then(|s| params.bind(s)) {
        Ok(stmt) => stmt,
        // A statement refused before it runs fails an open block like any other error.
        Err(e) => return (Err(e), state.aborted()),
    };
    if let Some(refused) = refused_in_failed_block(state, &stmt) {
        return (Err(refused), state);
    }
    // CREATE/DROP/ALTER DATABASE are cluster operations handled by the server, not the engine.
    if let Some(outcome) = intercept_database_stmt(
        cluster.as_ref(),
        engine,
        database,
        state,
        effective_read_only(engine, state, settings),
        user,
        settings,
        &stmt,
    ) {
        return outcome;
    }
    let _owners = database_owners_for(&stmt, cluster);
    // `SELECT ... FROM nusadb_databases` lists the cluster (cross-engine wire-layer state); rewrite
    // it to an inline VALUES relation so the executor serves it with full SQL semantics.
    rewrite_database_catalog(&mut stmt, cluster.as_ref());
    match stmt {
        Statement::BeginTransaction(ts) => begin_txn(engine, state, settings, &ts),
        Statement::Commit { chain } => commit_txn(engine, state, settings, chain),
        Statement::Rollback { chain } => rollback_txn(engine, state, settings, chain),
        Statement::PrepareTransaction(gid) => prepare_txn(
            engine,
            state,
            settings,
            Some(stores.cursors.as_ref()),
            &gid,
            &effective_user(user, settings),
            database,
        ),
        Statement::CommitPrepared(gid) => {
            finish_prepared_txn(engine, state, &gid, true, &effective_user(user, settings))
        },
        Statement::RollbackPrepared(gid) => {
            finish_prepared_txn(engine, state, &gid, false, &effective_user(user, settings))
        },
        Statement::SetConstraints(_) if !in_transaction_block(&state) => {
            (Ok(set_constraints_outside_block()), state)
        },
        // `SET TRANSACTION ...`: re-begin in an untouched transaction, refused after any query
        // or outside a transaction. `SET SESSION CHARACTERISTICS ...` sets the session default.
        Statement::SetTransaction(ts) => set_transaction_txn(engine, &ts, state),
        Statement::SetSessionCharacteristics(ts) => session_default(settings, &ts, state),
        savepoint @ (Statement::Savepoint(_)
        | Statement::RollbackToSavepoint(_)
        | Statement::ReleaseSavepoint(_)) => {
            savepoint_txn_and_gucs(engine, settings, &savepoint, state)
        },
        // Session-variable control: handled against this connection's GUC store, not the
        // executor (which has no per-connection session). `SET` records / `RESET` clears; `SHOW` reads
        // back the value (with built-in defaults) — kept consistent with `current_setting`.
        Statement::SetVariable(sv) => set_variable_txn(engine, settings, sv, state),
        Statement::Show(name) => {
            let mut snapshot = settings.lock().map(|s| s.clone()).unwrap_or_default();
            stamp_transaction_state(engine, &mut snapshot, state);
            (show_result(&name, &snapshot), state)
        },
        // `SET ROLE` is authorized against the role the connection *logged in as*, never against a
        // role it has already assumed — otherwise switching to a weaker role would be one-way, and
        // a chain of switches could reach somewhere the login role was never a member of.
        set_role @ Statement::SetRole(_) => {
            let (result, state) =
                run_stmt_in_state(engine, database, set_role, user, state, settings);
            if let Ok(ExecutionResult::RoleSet(role)) = &result {
                record_assumed_role(settings, role.as_deref());
            }
            (result, state)
        },
        // Cursor and SQL-level prepared statements need this connection's session stores, which the
        // plain path lacks.
        session @ (Statement::DeclareCursor(_)
        | Statement::FetchCursor(_)
        | Statement::CloseCursor(_)
        | Statement::Prepare { .. }
        | Statement::Execute { .. }
        | Statement::Deallocate(_)) => {
            let acting = effective_user(user, settings);
            run_session_stmt_in_state(engine, database, session, &acting, state, settings, stores)
        },
        other => {
            let acting = effective_user(user, settings);
            run_stmt_in_state(engine, database, other, &acting, state, settings)
        },
    }
}

/// Collects a cursor statement's output rows for the buffered extended-query path, which encodes
/// them per the portal's result formats once the statement has run.
#[derive(Default)]
struct CollectSink {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

impl RowSink for CollectSink {
    fn columns(&mut self, columns: &[String]) -> Result<(), nusadb_sql::Error> {
        self.columns = columns.to_vec();
        Ok(())
    }

    fn row(&mut self, row: &[Value]) -> Result<(), nusadb_sql::Error> {
        self.rows.push(row.to_vec());
        Ok(())
    }
}

/// A connection's cursor and SQL-level prepared-statement stores, shared into each statement's
/// blocking task, with the marker that task holds while it works in the connection's transaction.
#[derive(Clone)]
struct SessionStores {
    cursors: Arc<std::sync::Mutex<nusadb_sql::CursorStore>>,
    prepared: Arc<std::sync::Mutex<nusadb_sql::PreparedStore>>,
    in_flight: InFlight,
}

impl SessionStores {
    fn cursors(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, nusadb_sql::CursorStore>, nusadb_sql::Error> {
        self.cursors
            .lock()
            .map_err(|_| nusadb_sql::Error::Internal("cursor store lock poisoned".to_owned()))
    }

    fn prepared(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, nusadb_sql::PreparedStore>, nusadb_sql::Error> {
        self.prepared
            .lock()
            .map_err(|_| nusadb_sql::Error::Internal("prepared store lock poisoned".to_owned()))
    }
}

/// Plan and run one cursor or prepared-statement command in `txn` against `stores`, collecting its
/// rows. `in_block` says whether `txn` is an explicit transaction block.
#[allow(
    clippy::too_many_arguments,
    reason = "the statement's execution context plus the connection's session stores"
)]
fn run_session_stmt_once(
    engine: &dyn StorageEngine,
    stmt: nusadb_sql::ast::Statement,
    txn: TxnId,
    in_block: bool,
    user: &str,
    snapshot: &HashMap<String, String>,
    stores: &SessionStores,
) -> Result<ExecutionResult, nusadb_sql::Error> {
    let physical = plan(analyze(
        stmt,
        &EngineCatalog::new(engine, txn, user, snapshot),
    )?);
    let mut sink = CollectSink::default();
    let outcome = if nusadb_sql::is_prepare_plan(&physical) {
        let mut store = stores.prepared()?;
        nusadb_sql::execute_in_txn_as_streaming_with_prepared(
            physical, engine, txn, user, snapshot, &mut store, &mut sink,
        )
    } else {
        let mut store = stores.cursors()?;
        nusadb_sql::execute_in_txn_as_streaming_with_cursors(
            physical, engine, txn, user, snapshot, &mut store, in_block, &mut sink,
        )
    }?;
    Ok(match outcome {
        StreamOutcome::Rows { command, .. } => ExecutionResult::Rows {
            columns: sink.columns,
            rows: sink.rows,
            command,
        },
        StreamOutcome::Other(result) => result,
    })
}

/// [`run_stmt_in_state`] for `DECLARE` / `FETCH` / `MOVE` / `CLOSE` and SQL-level `PREPARE` /
/// `EXECUTE` / `DEALLOCATE`: the statement is served from this connection's session stores, and its
/// rows are collected so the caller can apply a row limit or binary result formats. In auto-commit
/// the statement runs in its own transaction, retried on a serialization conflict like any other
/// buffered statement, and a cursor statement settles the cursors with it, so a `WITH HOLD` cursor
/// outlives it and any other cursor does not.
fn run_session_stmt_in_state(
    engine: &dyn StorageEngine,
    database: &str,
    stmt: nusadb_sql::ast::Statement,
    user: &str,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    stores: &SessionStores,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    use nusadb_sql::ast::Statement;
    let mut snapshot = settings_snapshot(settings, database);
    stamp_transaction_state(engine, &mut snapshot, state);
    match state {
        TxnState::Failed { .. } => (
            Err(nusadb_sql::Error::TransactionAborted(
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
            )),
            state,
        ),
        TxnState::Active {
            txn,
            isolation,
            started,
            ..
        } => match run_session_stmt_once(engine, stmt, txn, true, user, &snapshot, stores) {
            Ok(result) => (
                Ok(result),
                TxnState::Active {
                    txn,
                    dirty: true,
                    isolation,
                    started,
                },
            ),
            Err(e) => (
                Err(e),
                TxnState::Failed {
                    txn,
                    isolation,
                    started,
                },
            ),
        },
        TxnState::Auto => {
            let settles_cursors = matches!(
                stmt,
                Statement::DeclareCursor(_) | Statement::FetchCursor(_) | Statement::CloseCursor(_)
            )
            .then_some(&*stores.cursors);
            let budget = nusadb_sql::retry::budget(
                snapshot
                    .get(nusadb_sql::retry::MAX_AUTOCOMMIT_RETRIES)
                    .map(String::as_str),
            );
            let mut spare = (budget > 0).then(|| stmt.clone());
            let mut current = stmt;
            let mut attempt = 0_u32;
            let _ = nusadb_sql::retry::take_lasting_effect(lasting_effect_key(&snapshot));
            loop {
                let txn = match begin_auto(engine, &snapshot) {
                    Ok(txn) => txn,
                    Err(e) => return (Err(e.into()), TxnState::Auto),
                };
                let _unwind = RollbackOnUnwind::new(engine, txn);
                let outcome =
                    run_session_stmt_once(engine, current, txn, false, user, &snapshot, stores)
                        .and_then(|result| deferred::commit(engine, txn).map(|()| result));
                // A failed statement, or a commit that did not go through, leaves the transaction
                // to roll back.
                let failure = match outcome {
                    Ok(result) => {
                        end_cursor_transaction(settles_cursors, true);
                        return (Ok(result), TxnState::Auto);
                    },
                    Err(e) => {
                        let _ = deferred::rollback(engine, txn);
                        end_cursor_transaction(settles_cursors, false);
                        e
                    },
                };
                if !retries_after(&failure, &snapshot) {
                    return (Err(failure), TxnState::Auto);
                }
                let Some(next) = spare.take() else {
                    return (Err(failure), TxnState::Auto);
                };
                if let Err(cancelled) = nusadb_sql::cancel::check() {
                    return (Err(cancelled), TxnState::Auto);
                }
                attempt += 1;
                spare = (attempt < budget).then(|| next.clone());
                current = next;
                nusadb_sql::retry::back_off(attempt);
            }
        },
    }
}

/// Apply `SET name = value` / `RESET name` to a connection's GUC store: `Some` records the
/// value, `None` (RESET) clears it. A poisoned lock is treated as empty (the connection is already
/// being torn down on any panic that would poison it).
///
/// `default_transaction_isolation` is validated on write: the value steers what
/// isolation later transactions actually begin with, so a typo must fail loudly here rather than
/// silently fall back to the default level at `BEGIN`.
/// The reserved settings key holding the role a `SET ROLE` switched this connection to.
///
/// It lives in the connection's settings store rather than in a field so that it needs no change
/// to the signatures threading a statement through the query loop. The name is not a settable
/// parameter, so a client cannot reach it with `SET` and assume a role that way — the only writer
/// is [`record_assumed_role`], reached only after the executor authorized the switch.
const ASSUMED_ROLE_SETTING: &str = "nusadb.assumed_role";

/// The reserved settings key marking that the open transaction ran `LISTEN`, `UNLISTEN` or
/// `NOTIFY`, which `PREPARE TRANSACTION` then refuses. Set by the connection loop, cleared at
/// `BEGIN`; the leading NUL keeps it out of reach of `SET`.
const TXN_PUBSUB_SETTING: &str = "\u{0}txn_pubsub";

/// The reserved settings key holding the isolation level and access mode of the transaction a
/// `COMMIT AND CHAIN` or `ROLLBACK AND CHAIN` just ended, until [`begin_chained`] opens the next
/// one. The leading NUL keeps it out of reach of `SET`.
const TXN_CHAIN_SETTING: &str = "\u{0}txn_chain";

/// Reserved settings key present when the connection negotiated protocol `minor >= 4`, so the
/// statement paths describe result columns with `RowDescriptionMeta`.
const COLUMN_META_SETTING: &str = "\u{0}column_meta";

/// Whether the connection negotiated protocol `minor >= 4` (see [`COLUMN_META_SETTING`]).
fn column_meta_negotiated(settings: &std::sync::Mutex<HashMap<String, String>>) -> bool {
    settings
        .lock()
        .is_ok_and(|store| store.contains_key(COLUMN_META_SETTING))
}

/// The role this connection currently acts as, if `SET ROLE` switched it.
fn assumed_role(settings: &std::sync::Mutex<HashMap<String, String>>) -> Option<String> {
    settings
        .lock()
        .ok()
        .and_then(|store| store.get(ASSUMED_ROLE_SETTING).cloned())
}

/// Record (or, for `None`, clear) the role a `SET ROLE` / `RESET ROLE` selected.
fn record_assumed_role(settings: &std::sync::Mutex<HashMap<String, String>>, role: Option<&str>) {
    if let Ok(mut store) = settings.lock() {
        match role {
            Some(role) => store.insert(ASSUMED_ROLE_SETTING.to_owned(), role.to_owned()),
            None => store.remove(ASSUMED_ROLE_SETTING),
        };
    }
}

/// The identity a statement runs under: the assumed role when one is set, else the login role.
fn effective_user(
    login_user: &str,
    settings: &std::sync::Mutex<HashMap<String, String>>,
) -> String {
    assumed_role(settings).unwrap_or_else(|| login_user.to_owned())
}

/// Key prefix for the pre-transaction value of a parameter touched inside the open transaction
/// block (`ROLLBACK` restores these; `COMMIT` restores what `SET LOCAL` left). The `\u{0}`
/// prefix keeps the key out of a client's reach, like the reserved connection keys.
const TXN_GUC_BACKUP_PREFIX: &str = "\u{0}txn_guc_backup.";

/// Key prefix for the last *session-scoped* (plain `SET`/`RESET`) value per parameter inside the
/// open transaction block — the value `COMMIT` keeps.
const TXN_GUC_PENDING_PREFIX: &str = "\u{0}txn_guc_pending.";

/// Encode an optional parameter value for a reserved transaction-state key (`s<value>` = was
/// set, `n` = was unset) — the store holds plain strings.
fn encode_guc_state(value: Option<&str>) -> String {
    value.map_or_else(|| "n".to_owned(), |v| format!("s{v}"))
}

/// Decode [`encode_guc_state`].
fn decode_guc_state(encoded: &str) -> Option<String> {
    encoded.strip_prefix('s').map(ToOwned::to_owned)
}

/// Settle the connection's transaction-scoped parameter state at transaction end: on commit a
/// parameter whose last write was session-scoped keeps that value and everything `SET LOCAL`
/// left reverts; on rollback every touched parameter reverts to its pre-transaction value.
fn end_txn_gucs(settings: &std::sync::Mutex<HashMap<String, String>>, committed: bool) {
    let Ok(mut store) = settings.lock() else {
        return;
    };
    let touched: Vec<(String, String)> = store
        .iter()
        .filter_map(|(k, v)| {
            k.strip_prefix(TXN_GUC_BACKUP_PREFIX)
                .map(|name| (name.to_owned(), v.clone()))
        })
        .collect();
    for (name, backup) in touched {
        let pending = store
            .get(&format!("{TXN_GUC_PENDING_PREFIX}{name}"))
            .cloned();
        let settled = if committed {
            pending.map_or_else(|| decode_guc_state(&backup), |p| decode_guc_state(&p))
        } else {
            decode_guc_state(&backup)
        };
        match settled.or_else(|| nusadb_sql::unset_parameter_value(&name)) {
            Some(v) => {
                store.insert(name, v);
            },
            None => {
                store.remove(&name);
            },
        }
    }
    store.retain(|k, _| {
        !k.starts_with(TXN_GUC_BACKUP_PREFIX)
            && !k.starts_with(TXN_GUC_PENDING_PREFIX)
            && !k.starts_with(TXN_GUC_SAVEPOINT_PREFIX)
    });
}

/// Key prefix for what the transaction's parameters held at each savepoint of the open block:
/// `<prefix><depth>.name` is the savepoint's name, and for each parameter the block had touched by
/// then, `<prefix><depth>.v.<name>`, `.b.<name>` and `.p.<name>` hold its value, its
/// pre-transaction value and its session-scoped value.
const TXN_GUC_SAVEPOINT_PREFIX: &str = "\u{0}txn_guc_savepoint.";

/// The key prefix of the savepoint at `depth` (zero-padded, so keys sort by depth).
fn savepoint_guc_prefix(depth: usize) -> String {
    format!("{TXN_GUC_SAVEPOINT_PREFIX}{depth:08}.")
}

/// The depth of the newest savepoint named `name` the parameters were recorded at, and how many
/// are recorded.
fn savepoint_guc_depth(store: &HashMap<String, String>, name: &str) -> (Option<usize>, usize) {
    let mut count = 0;
    let mut found = None;
    while let Some(at) = store.get(&format!("{}name", savepoint_guc_prefix(count))) {
        if at == name {
            found = Some(count);
        }
        count += 1;
    }
    (found, count)
}

/// Forget the parameters recorded at the savepoint of `depth` and every later one.
fn forget_savepoint_gucs(store: &mut HashMap<String, String>, depth: usize) {
    store.retain(|k, _| {
        k.strip_prefix(TXN_GUC_SAVEPOINT_PREFIX)
            .and_then(|rest| rest.get(..8))
            .and_then(|d| d.parse::<usize>().ok())
            .is_none_or(|d| d < depth)
    });
}

/// After a savepoint statement succeeded in the open block: `SAVEPOINT` records what the
/// transaction's parameters hold, `ROLLBACK TO SAVEPOINT` puts back what they held then (a
/// parameter first set since holds its pre-transaction value again), and `RELEASE SAVEPOINT`
/// keeps them as they are, as the reference does.
fn savepoint_gucs(
    settings: &std::sync::Mutex<HashMap<String, String>>,
    stmt: &nusadb_sql::ast::Statement,
) {
    use nusadb_sql::ast::Statement;
    let Ok(mut store) = settings.lock() else {
        return;
    };
    match stmt {
        Statement::Savepoint(name) => {
            let (_, count) = savepoint_guc_depth(&store, name);
            let prefix = savepoint_guc_prefix(count);
            let touched: Vec<(String, String)> = store
                .iter()
                .filter_map(|(k, v)| {
                    k.strip_prefix(TXN_GUC_BACKUP_PREFIX)
                        .map(|name| (name.to_owned(), v.clone()))
                })
                .collect();
            for (guc, backup) in touched {
                let value = encode_guc_state(store.get(&guc).map(String::as_str));
                store.insert(format!("{prefix}v.{guc}"), value);
                store.insert(format!("{prefix}b.{guc}"), backup);
                if let Some(pending) = store
                    .get(&format!("{TXN_GUC_PENDING_PREFIX}{guc}"))
                    .cloned()
                {
                    store.insert(format!("{prefix}p.{guc}"), pending);
                }
            }
            store.insert(format!("{prefix}name"), name.clone());
        },
        Statement::ReleaseSavepoint(name) => {
            if let (Some(depth), _) = savepoint_guc_depth(&store, name) {
                forget_savepoint_gucs(&mut store, depth);
            }
        },
        Statement::RollbackToSavepoint(name) => {
            let (Some(depth), _) = savepoint_guc_depth(&store, name) else {
                return;
            };
            let prefix = savepoint_guc_prefix(depth);
            let touched: Vec<(String, String)> = store
                .iter()
                .filter_map(|(k, v)| {
                    k.strip_prefix(TXN_GUC_BACKUP_PREFIX)
                        .map(|name| (name.to_owned(), v.clone()))
                })
                .collect();
            for (guc, backup) in touched {
                let pending_key = format!("{TXN_GUC_PENDING_PREFIX}{guc}");
                // Touched before the savepoint: what it held then. Touched since: as before the
                // transaction, and untouched.
                let (value, kept) = store.get(&format!("{prefix}v.{guc}")).map_or_else(
                    || (decode_guc_state(&backup), false),
                    |value| (decode_guc_state(value), true),
                );
                match value {
                    Some(value) => store.insert(guc.clone(), value),
                    None => store.remove(&guc),
                };
                if kept {
                    match store.get(&format!("{prefix}p.{guc}")).cloned() {
                        Some(pending) => store.insert(pending_key, pending),
                        None => store.remove(&pending_key),
                    };
                } else {
                    store.remove(&format!("{TXN_GUC_BACKUP_PREFIX}{guc}"));
                    store.remove(&pending_key);
                }
            }
            // The savepoint stays; the later ones are gone.
            forget_savepoint_gucs(&mut store, depth + 1);
        },
        _ => {},
    }
}

/// [`savepoint_txn`], then [`savepoint_gucs`] when the statement succeeded.
fn savepoint_txn_and_gucs(
    engine: &dyn StorageEngine,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    stmt: &nusadb_sql::ast::Statement,
    state: TxnState,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    let (result, state) = savepoint_txn(engine, stmt, state);
    if result.is_ok() {
        savepoint_gucs(settings, stmt);
    }
    (result, state)
}

/// Record the pre-transaction value of `name` (first write wins) and, for a session-scoped
/// write, the value that survives `COMMIT`. The caller holds the lock.
fn record_txn_guc(
    store: &mut HashMap<String, String>,
    name: &str,
    new_value: Option<&str>,
    local: bool,
) {
    let backup_key = format!("{TXN_GUC_BACKUP_PREFIX}{name}");
    if !store.contains_key(&backup_key) {
        let original = encode_guc_state(store.get(name).map(String::as_str));
        store.insert(backup_key, original);
    }
    if !local {
        store.insert(
            format!("{TXN_GUC_PENDING_PREFIX}{name}"),
            encode_guc_state(new_value),
        );
    }
}

/// `RESET ALL`: clear every parameter the connection set. The reserved connection keys are
/// stamped by the server, not by the client, so they survive — resetting the database would make
/// `current_database()` lie, and resetting the temp-schema key would strand this connection's
/// temp tables (analysis would stop resolving them). Inside a transaction block the wipe is
/// itself transactional (the reference engine reverts a `RESET ALL` when the transaction
/// aborts); the NUL-prefix check also keeps the transaction-scoped parameter state recorded here.
fn reset_all_gucs(settings: &std::sync::Mutex<HashMap<String, String>>, in_txn: bool) {
    let Ok(mut store) = settings.lock() else {
        return;
    };
    if in_txn {
        let names: Vec<String> = store
            .keys()
            .filter(|k| !k.starts_with('\u{0}'))
            .cloned()
            .collect();
        for name in names {
            record_txn_guc(&mut store, &name, None, false);
        }
    }
    store.retain(|k, _| k.starts_with('\u{0}'));
}

fn apply_set_variable(
    settings: &std::sync::Mutex<HashMap<String, String>>,
    sv: nusadb_sql::ast::SetVariable,
    in_txn: bool,
) -> Result<ExecutionResult, nusadb_sql::Error> {
    // The reserved connection-state keys are written only by the server itself. Letting a
    // client `SET` one would forge connection state — `SET "nusadb.assumed_role" = …` must not
    // become a role switch that skipped the executor's authorization.
    if sv.name.eq_ignore_ascii_case(ASSUMED_ROLE_SETTING) || sv.name.starts_with('\u{0}') {
        return Err(nusadb_sql::Error::Coded {
            message: format!("parameter \"{}\" cannot be changed", sv.name),
            sqlstate: "55P02", // cant_change_runtime_param
        });
    }
    // `RESET ALL` clears every parameter the connection set, rather than naming one.
    if sv.value.is_none() && sv.name.eq_ignore_ascii_case("all") {
        reset_all_gucs(settings, in_txn);
        return Ok(ExecutionResult::VariableSet);
    }
    // A client sets parameters over this path rather than through `Session`, so the same
    // recognition check has to run here — otherwise an unknown parameter would be stored and
    // silently ignored for every real connection, which is exactly the case being fixed.
    nusadb_sql::check_settable_parameter(&sv.name)?;
    // A parameter name is case-insensitive; store it folded so it reaches the slot the engine
    // reads (a quoted `"TimeZone"` keeps its case through the parser).
    let mut sv = nusadb_sql::ast::SetVariable {
        name: sv.name.to_ascii_lowercase(),
        ..sv
    };
    // Each value is checked, and brought to the form `SHOW` reports, at SET time (shared with the
    // embedded session): a typo is refused rather than stored and silently ignored.
    if let Some(value) = &sv.value {
        sv.value = Some(nusadb_sql::canonical_setting_value(&sv.name, value)?);
    }
    // `SET LOCAL` outside a transaction block has no effect (the reference engine warns and
    // applies nothing; this engine sends no sub-error messages).
    store_setting(settings, sv.name, sv.value, sv.local, in_txn);
    Ok(ExecutionResult::VariableSet)
}

/// Store parameter `name`'s new `value` (`None` resets it) in the connection's settings, as
/// `SET`, or with `local` as `SET LOCAL`, does: inside a transaction block the change is recorded
/// so the block's end keeps or undoes it, and `SET LOCAL` outside one does nothing. An application's
/// own parameter that is reset, or named by such a `SET LOCAL`, stays defined, empty.
fn store_setting(
    settings: &std::sync::Mutex<HashMap<String, String>>,
    name: String,
    value: Option<String>,
    local: bool,
    in_txn: bool,
) {
    let Ok(mut store) = settings.lock() else {
        return;
    };
    // Outside a block a local change does nothing, but an application's parameter it names is
    // defined from then on.
    if local && !in_txn {
        if let Some(empty) = nusadb_sql::unset_parameter_value(&name) {
            store.entry(name).or_insert(empty);
        }
        return;
    }
    if in_txn {
        record_txn_guc(&mut store, &name, value.as_deref(), local);
    }
    match value.or_else(|| nusadb_sql::unset_parameter_value(&name)) {
        Some(value) => {
            store.insert(name, value);
        },
        None => {
            store.remove(&name);
        },
    }
}

/// The name of the wire-level system catalog that lists the cluster's databases, following the
/// engine's own `nusadb_*` catalog convention (`nusadb_functions`/`nusadb_policies`/…). A query
/// `SELECT name FROM nusadb_databases` is the supported way to list the cluster (see
/// [`rewrite_database_catalog`]).
const DATABASES_CATALOG: &str = "nusadb_databases";

/// Render `SHOW name`. `SHOW` reads only a configuration parameter (a GUC), so `SHOW DATABASES` —
/// a non-standard listing statement, not a parameter — is rejected loudly here, exactly as an
/// unrecognized parameter is rejected; the cluster's databases are listed instead via
/// `SELECT name FROM nusadb_databases` (see [`rewrite_database_catalog`]). Every other name reads
/// back the connection's session variable, as before.
fn show_result(
    name: &str,
    snapshot: &HashMap<String, String>,
) -> Result<ExecutionResult, nusadb_sql::Error> {
    // The reserved keys stamped into the snapshot (transaction start, temp schema, database) are
    // the server's own state; a quoted name with a leading NUL must not read them.
    if nusadb_sql::is_reserved_setting(name) {
        return Err(nusadb_sql::Error::Coded {
            message: format!(
                "unrecognized configuration parameter \"{}\"",
                name.escape_default()
            ),
            sqlstate: "42704", // undefined_object
        });
    }
    if name.eq_ignore_ascii_case("databases") {
        return Err(nusadb_sql::Error::Coded {
            message: format!(
                "unrecognized configuration parameter \"{name}\" \
                 (SHOW DATABASES is not supported; use SELECT name FROM {DATABASES_CATALOG})"
            ),
            sqlstate: "42704", // undefined_object
        });
    }
    if name == "all" {
        return Ok(nusadb_sql::show_all_session_variables(snapshot));
    }
    let set = snapshot.contains_key(name) && !nusadb_sql::is_reserved_setting(name);
    nusadb_sql::check_showable_parameter(name, set)?;
    Ok(show_session_variable(name, snapshot))
}

/// Rewrite a query's reference to the [`DATABASES_CATALOG`] (`nusadb_databases`) system catalog
/// into an inline `(VALUES ...) AS nusadb_databases(name, owner)` derived table sourced from
/// `cluster.list_owners()`: each database and its owner, NULL for a database with no recorded
/// owner.
///
/// The cluster's database list is wire-layer state (cross-database, spanning every engine), not
/// any single engine's catalog, so a `SELECT ... FROM nusadb_databases` cannot resolve through the
/// SQL executor. Rewriting the `FROM` reference to a literal `VALUES` relation before the executor
/// runs gives the query full SQL semantics — projection, `WHERE`, `ORDER BY`, aliases — for free.
/// Rewrites the top-level `SELECT`'s `FROM` base and its joins; returns `true` if anything changed.
fn rewrite_database_catalog(
    stmt: &mut nusadb_sql::ast::Statement,
    cluster: &dyn DatabaseCluster,
) -> bool {
    use nusadb_sql::ast::Statement;
    let Statement::Select(select) = stmt else {
        return false;
    };
    let Some(from) = select.from.as_mut() else {
        return false;
    };
    let mut rewrote = rewrite_databases_table_ref(&mut from.base, cluster);
    for join in &mut from.joins {
        rewrote |= rewrite_databases_table_ref(&mut join.table, cluster);
    }
    rewrote
}

/// Replace a bare `nusadb_databases` table reference with a `VALUES` relation of the cluster's
/// databases (`name`, and `owner`, NULL when none is recorded). A no-op for anything else
/// (including a derived table that merely shares the name). Never rewrites to an empty `VALUES`
/// (unsupported): there is always at least the default database, but the guard keeps it correct
/// if the list is somehow empty.
fn rewrite_databases_table_ref(
    table: &mut nusadb_sql::ast::TableRef,
    cluster: &dyn DatabaseCluster,
) -> bool {
    let is_plain_named = table.schema.is_none()
        && table.subquery.is_none()
        && table.values.is_none()
        && table.set_op.is_none()
        && table.name.eq_ignore_ascii_case(DATABASES_CATALOG);
    if !is_plain_named {
        return false;
    }
    let rows: Vec<Vec<nusadb_sql::ast::Expr>> = cluster
        .list_owners()
        .into_iter()
        .map(|(db, owner)| {
            vec![
                nusadb_sql::ast::Expr::Literal(Value::Text(db)),
                // Typed, so a list where no database has an owner still has a text column.
                nusadb_sql::ast::Expr::Cast {
                    expr: Box::new(nusadb_sql::ast::Expr::Literal(
                        owner.map_or(Value::Null, Value::Text),
                    )),
                    target: nusadb_core::ColumnType::Text,
                    try_cast: false,
                },
            ]
        })
        .collect();
    if rows.is_empty() {
        return false;
    }
    // The alias the query qualifies columns with (`nusadb_databases.name` or the `AS` alias).
    let alias = table
        .alias
        .clone()
        .unwrap_or_else(|| DATABASES_CATALOG.to_owned());
    table.schema = None;
    table.name.clone_from(&alias);
    table.alias = Some(alias);
    table.values = Some(rows);
    table.column_aliases = vec!["name".to_owned(), "owner".to_owned()];
    true
}

/// Snapshot the connection's GUC store for a statement, stamping in the connection `database` under
/// the reserved key the session reads for `CURRENT_DATABASE()`. The stamp is written into the
/// fresh clone after copying the store, so it always wins over any value a `SET` may have placed
/// there — a client cannot make `current_database()` lie.
fn settings_snapshot(
    settings: &std::sync::Mutex<HashMap<String, String>>,
    database: &str,
) -> HashMap<String, String> {
    let mut snapshot = settings.lock().map(|s| s.clone()).unwrap_or_default();
    snapshot.insert(
        nusadb_sql::CONNECTION_DATABASE_SETTING.to_owned(),
        database.to_owned(),
    );
    snapshot
}

/// Whether this connection's temporary schema currently exists in the engine — i.e. a `CREATE TEMP
/// TABLE` has run on it and it has not been dropped. A cheap in-memory catalog lookup; used to
/// bypass the per-connection plan cache while temp tables can shadow unqualified names (the cache's
/// per-table fingerprint cannot see a newly created shadowing temp table). Returns `false` when the
/// connection has no temp-schema key (defensive) or the schema does not (yet) exist.
fn connection_temp_schema_exists(
    engine: &dyn StorageEngine,
    settings: &std::sync::Mutex<HashMap<String, String>>,
) -> bool {
    let name = settings
        .lock()
        .ok()
        .and_then(|s| s.get(nusadb_sql::CONNECTION_TEMP_SCHEMA_SETTING).cloned());
    name.is_some_and(|n| matches!(engine.lookup_schema(&n), Ok(Some(_))))
}

/// How many statements have run on the reactor-inline point-get path, process-wide.
/// Observability for tests: the integration pins assert it advances across a unique-key lookup
/// round trip, proving the inline path actually fired (anti-vacuous-gate discipline). Tests run
/// in parallel in one process, so pins assert a monotonic increase, never an exact value.
static INLINE_POINT_GET_RUNS: AtomicU64 = AtomicU64::new(0);

/// The current [`INLINE_POINT_GET_RUNS`] reading (see its doc; test observability only).
#[doc(hidden)]
#[must_use]
pub fn inline_point_get_count() -> u64 {
    INLINE_POINT_GET_RUNS.load(Ordering::Relaxed)
}

/// Whether the connection is inside an open transaction block — either active or
/// aborted-but-still-open (`Failed`). A non-transactional statement (`CREATE`/`DROP DATABASE`) must
/// be refused in **both**, so the predicate is "not auto-commit", computed in one place so the two
/// call sites cannot drift (a `Failed`-block miss would let an irreversible drop run mid-transaction).
const fn in_transaction_block(state: &TxnState) -> bool {
    !matches!(state, TxnState::Auto)
}

/// The refusal of `stmt` inside a failed transaction block: there only a statement that ends the
/// block (`COMMIT`, which then rolls back, `ROLLBACK`, `PREPARE TRANSACTION`, which also rolls
/// back) or `ROLLBACK TO SAVEPOINT` runs. Every other statement, the ones the server answers
/// itself (`SET`, `SHOW`, `BEGIN`, `CHECKPOINT`, database statements) included, is refused with
/// `25P02` before anything else is checked. `None` outside a failed block.
fn refused_in_failed_block(
    state: TxnState,
    stmt: &nusadb_sql::ast::Statement,
) -> Option<nusadb_sql::Error> {
    use nusadb_sql::ast::Statement;
    let ends_block = matches!(
        stmt,
        Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::PrepareTransaction(_)
            | Statement::RollbackToSavepoint(_)
    );
    (matches!(state, TxnState::Failed { .. }) && !ends_block).then(|| {
        nusadb_sql::Error::TransactionAborted(
            "current transaction is aborted, commands ignored until end of transaction block"
                .to_owned(),
        )
    })
}

/// Intercept `CREATE`, `DROP` and `ALTER DATABASE` at the wire: these act on the
/// [`DatabaseCluster`], which a single-engine SQL executor cannot reach, so the server runs them
/// itself, mirroring the `SET`/`SHOW` interception. Returns `Some((result, state))` when `stmt` is a
/// database statement (the caller skips the executor), `None` otherwise. `connected` is the
/// connection's database (a connection cannot drop the database it is in); `CREATE` and `DROP` are
/// refused inside a transaction block (active or aborted), since they are non-transactional.
///
/// Each is allowed only as [`Requester`](crate::cluster::Requester) says: `login` is the role the
/// connection logged in as, and the role it acts as (`SET ROLE`) is read from `settings`; both are
/// looked up in `engine`'s role catalog, under the open transaction block when there is one.
#[allow(
    clippy::too_many_arguments,
    reason = "the statement's connection context: cluster, engine, database, state, user, settings"
)]
fn intercept_database_stmt(
    cluster: &dyn DatabaseCluster,
    engine: &dyn StorageEngine,
    connected: &str,
    state: TxnState,
    read_only: bool,
    login: &str,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    stmt: &nusadb_sql::ast::Statement,
) -> Option<(Result<ExecutionResult, nusadb_sql::Error>, TxnState)> {
    use nusadb_sql::ast::Statement;
    let verb = match stmt {
        Statement::CreateDatabase(_) => "CREATE DATABASE",
        Statement::DropDatabase(_) => "DROP DATABASE",
        Statement::AlterDatabase(ad) => {
            return Some(alter_database_txn(
                cluster, engine, state, read_only, login, settings, ad,
            ));
        },
        _ => return None,
    };
    if read_only {
        return Some((Err(read_only::refusal(verb)), state));
    }
    if in_transaction_block(&state) {
        return Some((
            Err(nusadb_sql::Error::Coded {
                message: format!("{verb} cannot run inside a transaction block"),
                sqlstate: "25001", // active_sql_transaction
            }),
            state,
        ));
    }
    let outcome = match stmt {
        // The creator, which the new database records as its owner, is held while it is checked
        // and recorded, so the role cannot be dropped or renamed in the connected database meanwhile.
        Statement::CreateDatabase(cd) => {
            let role = effective_user(login, settings);
            holding_role_name(engine, &role, |txn| {
                let (requester, _) = database_requester_in(engine, txn, login, &role, None)?;
                requester
                    .may_create()
                    .and_then(|()| {
                        cluster.create_owned(
                            &cd.name,
                            cd.if_not_exists,
                            &requester.role,
                            public_owner_of_new_database(&requester.role),
                        )
                    })
                    .map_err(|e| cluster_error(&e))
            })
            .map(|_| ExecutionResult::DatabaseCreated)
        },
        Statement::DropDatabase(dd) => database_requester(engine, state, login, settings, None)
            .and_then(|(requester, _)| {
                cluster
                    .drop_database(&dd.name, dd.if_exists, connected, &requester)
                    .map(|_| ExecutionResult::DatabaseDropped)
                    .map_err(|e| cluster_error(&e))
            }),
        _ => return None,
    };
    Some((outcome, state))
}

/// For `DROP ROLE` and `ALTER ROLE ... RENAME TO`, make the cluster's recorded database owners
/// readable to the statement while it runs
/// ([`database_owners_scope`](nusadb_sql::rbac::database_owners_scope)): it reads them once it
/// holds the names, and refuses to drop or rename a role a database is recorded under, or to give a
/// role such a name. `None` for every other statement.
fn database_owners_for(
    stmt: &nusadb_sql::ast::Statement,
    cluster: &Arc<dyn DatabaseCluster>,
) -> Option<nusadb_sql::rbac::DatabaseOwnersGuard> {
    if !matches!(
        stmt,
        nusadb_sql::ast::Statement::RenameRole(_) | nusadb_sql::ast::Statement::DropRole(_)
    ) {
        return None;
    }
    let cluster = Arc::clone(cluster);
    Some(nusadb_sql::rbac::database_owners_scope(Arc::new(
        move || {
            cluster
                .list_owners()
                .into_iter()
                .filter_map(|(database, owner)| owner.map(|owner| (database, owner)))
                .collect()
        },
    )))
}

/// Run `work` in a short transaction of `engine`'s own that writes nothing and holds the role name
/// `role` shared until `work` returns (see [`claim_role_names`](nusadb_sql::rbac::claim_role_names)):
/// a statement that records `role` as the owner of a database does it while no transaction in the
/// connected database creates, drops or renames that name (`40001` for whichever comes second).
fn holding_role_name<T>(
    engine: &dyn StorageEngine,
    role: &str,
    work: impl FnOnce(TxnId) -> Result<T, nusadb_sql::Error>,
) -> Result<T, nusadb_sql::Error> {
    let txn = engine.begin(IsolationLevel::default())?;
    let _unwind = RollbackOnUnwind::new(engine, txn);
    let answer = nusadb_sql::rbac::claim_role_names(
        engine,
        txn,
        [role],
        nusadb_core::engine::RowLockMode::Shared,
    )
    .and_then(|()| work(txn));
    let _ = deferred::rollback(engine, txn);
    answer
}

/// A cluster refusal as the SQL error the client sees, with its SQLSTATE.
fn cluster_error(e: &crate::cluster::ClusterError) -> nusadb_sql::Error {
    nusadb_sql::Error::Coded {
        message: e.to_string(),
        sqlstate: e.sqlstate(),
    }
}

/// Who runs a database statement on this connection ([`Requester`](crate::cluster::Requester)):
/// the login, the role it acts as, and that role's own `SUPERUSER` and `CREATEDB` attributes in the
/// connected database. With `role_named`, also whether a role of that name exists there (the
/// bootstrap superuser always does). Read as [`role_attributes`] reads them.
fn database_requester(
    engine: &dyn StorageEngine,
    state: TxnState,
    login: &str,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    role_named: Option<&str>,
) -> Result<(crate::cluster::Requester, bool), nusadb_sql::Error> {
    let role = effective_user(login, settings);
    let ((superuser, createdb), exists) = role_attributes(engine, state, &role, role_named)?;
    Ok((
        crate::cluster::Requester {
            login: login.to_owned(),
            role,
            superuser,
            createdb,
        },
        exists,
    ))
}

/// `role`'s own `(SUPERUSER, CREATEDB)` attributes in `engine`'s role catalog
/// ([`database_attributes`](nusadb_sql::rbac::database_attributes)), and with `role_named` whether
/// a role of that name exists there (the bootstrap superuser always does). Read under the open
/// transaction block when there is one, so a role changed earlier in the block counts as the block
/// sees it; otherwise under a short transaction of its own that writes nothing.
fn role_attributes(
    engine: &dyn StorageEngine,
    state: TxnState,
    role: &str,
    role_named: Option<&str>,
) -> Result<((bool, bool), bool), nusadb_sql::Error> {
    if let Some(txn) = state.open_txn() {
        return role_attributes_in(engine, txn, role, role_named);
    }
    let txn = engine.begin(IsolationLevel::default())?;
    let _unwind = RollbackOnUnwind::new(engine, txn);
    let answer = role_attributes_in(engine, txn, role, role_named);
    let _ = deferred::rollback(engine, txn);
    answer
}

/// [`role_attributes`] read in `txn`.
fn role_attributes_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    role: &str,
    role_named: Option<&str>,
) -> Result<((bool, bool), bool), nusadb_sql::Error> {
    let attributes = nusadb_sql::rbac::database_attributes(engine, txn, role)?;
    let exists = match role_named {
        Some(name) => nusadb_sql::rbac::role_exists(engine, txn, name)?,
        None => false,
    };
    Ok((attributes, exists))
}

/// [`database_requester`] for a statement that runs outside any transaction block, read in `txn`:
/// the requester's role is held by [`holding_role_name`] while it is read and acted on.
fn database_requester_in(
    engine: &dyn StorageEngine,
    txn: TxnId,
    login: &str,
    role: &str,
    role_named: Option<&str>,
) -> Result<(crate::cluster::Requester, bool), nusadb_sql::Error> {
    let ((superuser, createdb), exists) = role_attributes_in(engine, txn, role, role_named)?;
    Ok((
        crate::cluster::Requester {
            login: login.to_owned(),
            role: role.to_owned(),
            superuser,
            createdb,
        },
        exists,
    ))
}

/// `ALTER DATABASE` ([`alter_database`]) in the connection's transaction state: nothing runs in an
/// aborted block, and inside an open one a refusal fails the block as any failed statement does.
fn alter_database_txn(
    cluster: &dyn DatabaseCluster,
    engine: &dyn StorageEngine,
    state: TxnState,
    read_only: bool,
    login: &str,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    ad: &nusadb_sql::ast::AlterDatabase,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    if matches!(state, TxnState::Failed { .. }) {
        return (
            Err(nusadb_sql::Error::TransactionAborted(
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
            )),
            state,
        );
    }
    let outcome = alter_database(cluster, engine, state, read_only, login, settings, ad);
    match state {
        TxnState::Active {
            txn,
            isolation,
            started,
            ..
        } => match outcome {
            Ok(result) => (
                Ok(result),
                TxnState::Active {
                    txn,
                    dirty: true,
                    isolation,
                    started,
                },
            ),
            Err(e) => (
                Err(e),
                TxnState::Failed {
                    txn,
                    isolation,
                    started,
                },
            ),
        },
        _ => (outcome, state),
    }
}

/// `ALTER DATABASE name ...`. `OWNER TO` records the new owner (outside a transaction block only:
/// the record is not part of any transaction); every other form changes nothing. Each is allowed
/// only as [`Requester`](crate::cluster::Requester) says for it, against the database's recorded
/// owner: a missing database answers `3D000` first, and a role `OWNER TO` names must exist in the
/// connected database (`42704`).
fn alter_database(
    cluster: &dyn DatabaseCluster,
    engine: &dyn StorageEngine,
    state: TxnState,
    read_only: bool,
    login: &str,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    ad: &nusadb_sql::ast::AlterDatabase,
) -> Result<ExecutionResult, nusadb_sql::Error> {
    use nusadb_sql::ast::{AlterDatabaseAction, RoleSpec};
    if read_only {
        return Err(read_only::refusal("ALTER DATABASE"));
    }
    match &ad.action {
        AlterDatabaseAction::Owner(spec) => {
            if in_transaction_block(&state) {
                return Err(nusadb_sql::Error::Coded {
                    message: "ALTER DATABASE ... OWNER TO cannot run inside a transaction block"
                        .to_owned(),
                    sqlstate: "25001", // active_sql_transaction
                });
            }
            let assumed = effective_user(login, settings);
            let named = match spec {
                RoleSpec::Named(name) => name.clone(),
                RoleSpec::CurrentUser => assumed.clone(),
                RoleSpec::SessionUser => login.to_owned(),
            };
            // The new owner's name is held while it is checked and recorded, so the role cannot be
            // dropped or renamed in the connected database meanwhile.
            holding_role_name(engine, &named, |txn| {
                let (requester, exists) =
                    database_requester_in(engine, txn, login, &assumed, Some(&named))?;
                if !exists {
                    return Err(nusadb_sql::Error::Coded {
                        message: format!("role \"{named}\" does not exist"),
                        sqlstate: "42704", // undefined_object
                    });
                }
                cluster
                    .set_owner(&ad.name, &named, &requester)
                    .map_err(|e| cluster_error(&e))
            })?;
        },
        AlterDatabaseAction::Rename(_) => {
            let (requester, _) = database_requester(engine, state, login, settings, None)?;
            let owner = cluster.owner(&ad.name).map_err(|e| cluster_error(&e))?;
            requester
                .may_rename(&ad.name, owner.as_deref())
                .map_err(|e| cluster_error(&e))?;
        },
        AlterDatabaseAction::Other => {
            let (requester, _) = database_requester(engine, state, login, settings, None)?;
            let owner = cluster.owner(&ad.name).map_err(|e| cluster_error(&e))?;
            requester
                .may_alter(&ad.name, owner.as_deref())
                .map_err(|e| cluster_error(&e))?;
        },
    }
    Ok(ExecutionResult::DatabaseAltered)
}

/// The role recorded as the owner of the `public` schema of a database `owner` creates: `owner`
/// itself, the role recorded as the new database's owner (a superuser or a role with its own
/// `CREATEDB`, as [`Requester::may_create`](crate::cluster::Requester::may_create) requires), so it
/// creates in its new database's `public` and grants that right. `None` for the bootstrap
/// superuser, which bypasses every check anyway; its new database keeps the bootstrap superuser as
/// the owner of `public`.
fn public_owner_of_new_database(owner: &str) -> Option<&str> {
    (owner != nusadb_sql::BOOTSTRAP_SUPERUSER).then_some(owner)
}

/// `BEGIN [ISOLATION LEVEL ...] [READ ONLY | READ WRITE]`: open a transaction in `Auto`, at the
/// explicitly requested isolation and access mode, falling back to the connection's
/// `default_transaction_isolation` / `default_transaction_read_only`, then the engine default.
/// Otherwise keep the open one (a redundant `BEGIN` is a no-op, not an error; the reference
/// engine ignores its characteristics with a warning).
fn begin_txn(
    engine: &dyn StorageEngine,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    requested: &nusadb_sql::ast::TransactionSettings,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    match state {
        TxnState::Auto => {
            let snapshot = settings.lock().map(|s| s.clone()).unwrap_or_default();
            let level = requested
                .isolation
                .map_or_else(|| session_isolation(&snapshot), core_isolation);
            let read_only = requested.access_mode.map_or_else(
                || session_read_only(&snapshot),
                |mode| matches!(mode, nusadb_sql::ast::AccessMode::ReadOnly),
            );
            if let Ok(mut store) = settings.lock() {
                store.remove(TXN_PUBSUB_SETTING);
            }
            match engine.begin(level) {
                Ok(txn) => {
                    read_only::set_read_only(engine, txn, read_only);
                    (
                        Ok(ExecutionResult::TransactionBegun),
                        TxnState::Active {
                            txn,
                            dirty: false,
                            isolation: level,
                            started: nusadb_sql::wall_clock_micros(),
                        },
                    )
                },
                Err(e) => (Err(e.into()), TxnState::Auto),
            }
        },
        already_open => (Ok(ExecutionResult::TransactionBegun), already_open),
    }
}

/// `COMMIT`: commit an active transaction; roll back an aborted one (standard SQL semantics); no-op
/// in `Auto`. With `chain` (`COMMIT AND CHAIN`) the transaction that ended, committed or rolled
/// back, is followed by a new one with its isolation level and access mode, which
/// [`begin_chained`] opens once the end of the old one has been settled; outside a transaction
/// block `AND CHAIN` is an error (`25P01`), and a commit that fails chains nothing.
fn commit_txn(
    engine: &dyn StorageEngine,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    chain: bool,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    if chain {
        note_chain(engine, state, settings);
    }
    match state {
        TxnState::Active { txn, .. } => match deferred::commit(engine, txn) {
            Ok(()) => {
                end_txn_gucs(settings, true);
                (Ok(ExecutionResult::TransactionCommitted), TxnState::Auto)
            },
            Err(e) => {
                let _ = deferred::rollback(engine, txn);
                end_txn_gucs(settings, false);
                take_chain(settings);
                (Err(e), TxnState::Auto)
            },
        },
        // Committing a failed transaction rolls it back — parameters revert with it.
        TxnState::Failed { txn, .. } => {
            let _ = deferred::rollback(engine, txn);
            end_txn_gucs(settings, false);
            (Ok(ExecutionResult::TransactionRolledBack), TxnState::Auto)
        },
        TxnState::Auto if chain => (Err(chain_outside_block("COMMIT")), TxnState::Auto),
        TxnState::Auto => (Ok(ExecutionResult::TransactionCommitted), TxnState::Auto),
    }
}

/// `SET CONSTRAINTS` outside a transaction block: there is no transaction for it to apply to, so it
/// warns and does nothing. Inside one it runs in the transaction like any other statement.
fn set_constraints_outside_block() -> ExecutionResult {
    nusadb_sql::notice::raise(
        nusadb_sql::notice::Severity::Warning,
        "25P01",
        "SET CONSTRAINTS can only be used in transaction blocks",
    );
    ExecutionResult::ConstraintsSet
}

/// `ROLLBACK`: roll back any open transaction; no-op in `Auto`. With `chain` (`ROLLBACK AND
/// CHAIN`) a new transaction follows, as for [`commit_txn`].
fn rollback_txn(
    engine: &dyn StorageEngine,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    chain: bool,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    if chain && matches!(state, TxnState::Auto) {
        return (Err(chain_outside_block("ROLLBACK")), TxnState::Auto);
    }
    if chain {
        note_chain(engine, state, settings);
    }
    if let Some(txn) = state.open_txn() {
        let _ = deferred::rollback(engine, txn);
    }
    end_txn_gucs(settings, false);
    (Ok(ExecutionResult::TransactionRolledBack), TxnState::Auto)
}

/// The `25P01` refusal of `COMMIT AND CHAIN` or `ROLLBACK AND CHAIN` where no transaction block is
/// open: outside one, or in the implicit transaction of a pipeline or of a query of several
/// statements, which is not a transaction block.
fn chain_outside_block(what: &str) -> nusadb_sql::Error {
    nusadb_sql::Error::NoActiveTransaction(format!(
        "{what} AND CHAIN can only be used in transaction blocks"
    ))
}

/// [`chain_outside_block`] for the `COMMIT` or `ROLLBACK` that `control` classifies.
fn chain_refusal(control: &TxnControl) -> nusadb_sql::Error {
    chain_outside_block(if matches!(control, TxnControl::Commit) {
        "COMMIT"
    } else {
        "ROLLBACK"
    })
}

/// Send the refusal `e` of a statement of a multi-statement query; returns `false`, the statement's
/// outcome.
async fn refuse_in_batch<S>(
    batch: &mut SimpleBatch<'_, S>,
    e: &nusadb_sql::Error,
) -> io::Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    batch
        .conn
        .write_frame(&error_response_coded(&e.to_string(), &e.code()).encode()?)
        .await?;
    Ok(false)
}

/// The error a statement of a session told to end fails with (`57P01`).
fn terminated_error() -> nusadb_sql::Error {
    nusadb_sql::Error::Coded {
        message: TERMINATED_MESSAGE.to_owned(),
        sqlstate: TERMINATED_CODE,
    }
}

/// Whether `sql` is `COMMIT AND CHAIN` or `ROLLBACK AND CHAIN` (also as `END AND CHAIN`).
fn chain_requested(sql: &str) -> bool {
    matches!(
        parse(sql),
        Ok(nusadb_sql::ast::Statement::Commit { chain: true }
            | nusadb_sql::ast::Statement::Rollback { chain: true })
    )
}

/// Note, before the open transaction of `state` ends, the isolation level and access mode the
/// transaction chained after it begins with. Nothing is noted in `Auto`.
fn note_chain(
    engine: &dyn StorageEngine,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
) {
    let (TxnState::Active { txn, isolation, .. } | TxnState::Failed { txn, isolation, .. }) = state
    else {
        return;
    };
    let read_only = read_only::is_read_only(engine, txn);
    if let Ok(mut store) = settings.lock() {
        store.insert(
            TXN_CHAIN_SETTING.to_owned(),
            format!(
                "{}|{}",
                isolation_guc_text(isolation),
                if read_only { "on" } else { "off" }
            ),
        );
    }
}

/// Take the note [`note_chain`] left: the isolation level and access mode of the transaction to
/// chain, or `None` when no chain is due.
fn take_chain(
    settings: &std::sync::Mutex<HashMap<String, String>>,
) -> Option<(IsolationLevel, bool)> {
    let note = settings.lock().ok()?.remove(TXN_CHAIN_SETTING)?;
    let (level, read_only) = note.split_once('|')?;
    Some((parse_isolation_guc(level)?, read_only == "on"))
}

/// Open the transaction `COMMIT AND CHAIN` or `ROLLBACK AND CHAIN` asked for, once the connection
/// has settled the end of the one before it (its cursors, portals, `ON COMMIT` actions and queued
/// notifications), so the new one starts after all of that, as a transaction block with the
/// isolation level and access mode of the old one. Returns `state` unchanged when no chain is due.
fn begin_chained(
    engine: &dyn StorageEngine,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    state: TxnState,
) -> TxnState {
    let Some((isolation, read_only)) = take_chain(settings) else {
        return state;
    };
    if !matches!(state, TxnState::Auto) {
        return state;
    }
    if let Ok(mut store) = settings.lock() {
        store.remove(TXN_PUBSUB_SETTING);
    }
    match engine.begin(isolation) {
        Ok(txn) => {
            read_only::set_read_only(engine, txn, read_only);
            TxnState::Active {
                txn,
                dirty: false,
                isolation,
                started: nusadb_sql::wall_clock_micros(),
            }
        },
        Err(e) => {
            tracing::warn!(error = %e, "could not begin the chained transaction");
            TxnState::Auto
        },
    }
}

/// `PREPARE TRANSACTION 'gid'`: the open transaction becomes a prepared transaction owned by
/// `owner` and the connection returns to `Auto` whatever the outcome (a refused prepare rolls the
/// transaction back). Outside a transaction block it is an error (`25P01`), not a warning: a
/// coordinator that believes it prepared must not go on to `COMMIT PREPARED` a name that does not
/// exist. In a failed transaction it rolls back and reports `ROLLBACK`, as `COMMIT` does there.
fn prepare_txn(
    engine: &dyn StorageEngine,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
    cursors: Option<&std::sync::Mutex<nusadb_sql::CursorStore>>,
    gid: &str,
    owner: &str,
    database: &str,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    match state {
        TxnState::Auto => (
            Err(nusadb_sql::Error::NoActiveTransaction(
                "PREPARE TRANSACTION can only be used in transaction blocks".to_owned(),
            )),
            TxnState::Auto,
        ),
        TxnState::Failed { txn, .. } => {
            let _ = deferred::rollback(engine, txn);
            end_txn_gucs(settings, false);
            (Ok(ExecutionResult::TransactionRolledBack), TxnState::Auto)
        },
        TxnState::Active { txn, .. } => {
            let pubsub = settings
                .lock()
                .is_ok_and(|s| s.contains_key(TXN_PUBSUB_SETTING));
            let hold = cursors
                .and_then(|c| c.lock().ok())
                .is_some_and(|c| c.has_pending_hold());
            let refusal = if pubsub {
                Some("executed LISTEN, UNLISTEN or NOTIFY")
            } else if hold {
                Some("declared a cursor WITH HOLD")
            } else {
                None
            };
            let result = refusal.map_or_else(
                || nusadb_sql::two_phase::prepare(engine, txn, gid, owner, database),
                |what| {
                    let _ = deferred::rollback(&*engine, txn);
                    Err(nusadb_sql::two_phase::session_refusal(what))
                },
            );
            end_txn_gucs(settings, result.is_ok());
            (result, TxnState::Auto)
        },
    }
}

/// `COMMIT PREPARED 'gid'` (`commit`) or `ROLLBACK PREPARED 'gid'`, run by `user`. Only outside a
/// transaction block: inside one it is refused (`25001`) and, like any error there, fails the
/// transaction.
fn finish_prepared_txn(
    engine: &dyn StorageEngine,
    state: TxnState,
    gid: &str,
    commit: bool,
    user: &str,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    match state {
        TxnState::Auto => (
            nusadb_sql::two_phase::finish(engine, gid, commit, user),
            TxnState::Auto,
        ),
        TxnState::Active {
            txn,
            isolation,
            started,
            ..
        } => (
            Err(nusadb_sql::Error::ActiveTransaction(format!(
                "{} PREPARED cannot run inside a transaction block",
                if commit { "COMMIT" } else { "ROLLBACK" }
            ))),
            TxnState::Failed {
                txn,
                isolation,
                started,
            },
        ),
        TxnState::Failed { .. } => (
            Err(nusadb_sql::Error::TransactionAborted(
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
            )),
            state,
        ),
    }
}

/// `REINDEX DATABASE` / `REINDEX SCHEMA`: rebuilt table by table, each in a transaction of its own,
/// so it is refused inside a transaction block (`25001`).
fn reindex_each_table_txn(
    engine: &dyn StorageEngine,
    target: &nusadb_sql::ast::ReindexTarget,
    user: &str,
    settings: &HashMap<String, String>,
    state: TxnState,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    if in_transaction_block(&state) {
        return (Err(nusadb_sql::reindex_in_block()), state);
    }
    (
        nusadb_sql::reindex_each_table(engine, target, Some((user, settings))),
        state,
    )
}

/// `CHECKPOINT` — fold the log into an image and truncate it. It runs *outside* any data
/// transaction (the engine's checkpoint needs a quiesced engine), so it is intercepted here rather
/// than executed against a statement transaction. If this connection holds an open transaction the
/// engine refuses it (that transaction is active) with the active-count in the message, which is
/// the correct answer; the connection's transaction state is left unchanged either way.
///
/// It holds up every other session of the database while it runs, so only a superuser (`user`'s
/// own attribute, as for a statement on a whole database) may ask for one; anyone else is refused
/// with `42501`. The server's own checkpoints run on their schedule whoever is connected.
fn checkpoint_txn(
    engine: &dyn StorageEngine,
    state: TxnState,
    user: &str,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    match role_attributes(engine, state, user, None) {
        Ok(((true, _), _)) => {},
        Ok(_) => {
            return (
                Err(nusadb_sql::Error::PermissionDenied(
                    "must be a superuser to run CHECKPOINT".to_owned(),
                )),
                state,
            );
        },
        Err(e) => return (Err(e), state),
    }
    let result = match engine.checkpoint() {
        Ok(()) => Ok(ExecutionResult::CheckpointDone),
        // The engine needs a quiesced state; a connection with its own open transaction is exactly
        // why it cannot quiesce. That is a prerequisite-state failure the caller can act on (commit
        // or roll back, then retry), not an engine fault — report `55000` rather than the generic
        // internal-error class the raw I/O error would map to.
        Err(_) if in_transaction_block(&state) => Err(nusadb_sql::Error::Coded {
            message: "CHECKPOINT requires a quiesced engine; it cannot run inside a transaction \
                      block (COMMIT or ROLLBACK first)"
                .to_owned(),
            sqlstate: "55000", // object_not_in_prerequisite_state
        }),
        Err(e) => Err(e.into()),
    };
    (result, state)
}

/// `SAVEPOINT` / `RELEASE SAVEPOINT` / `ROLLBACK TO SAVEPOINT` against the connection's open
/// transaction. Outside a transaction block (`Auto`) all three error, like the standard. In a failed
/// transaction only `ROLLBACK TO SAVEPOINT` is allowed — and on success it *recovers* the transaction
/// (back to `Active`), undoing the statement that aborted it; the others stay rejected until the block
/// ends. `name` is the savepoint identifier carried by the statement.
fn savepoint_txn(
    engine: &dyn StorageEngine,
    stmt: &nusadb_sql::ast::Statement,
    state: TxnState,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    use nusadb_sql::ast::Statement;
    let aborted = || {
        nusadb_sql::Error::TransactionAborted(
            "current transaction is aborted, commands ignored until end of transaction block"
                .to_owned(),
        )
    };
    match state {
        TxnState::Active {
            txn,
            isolation,
            started,
            ..
        } => {
            let result = match stmt {
                Statement::Savepoint(name) => deferred::savepoint(engine, txn, name)
                    .map(|()| ExecutionResult::SavepointCreated)
                    .map_err(Into::into),
                Statement::ReleaseSavepoint(name) => deferred::release_savepoint(engine, txn, name)
                    .map(|()| ExecutionResult::SavepointReleased)
                    .map_err(|e| deferred::savepoint_error(e, name)),
                Statement::RollbackToSavepoint(name) => deferred::rollback_to(engine, txn, name)
                    .map(|()| ExecutionResult::RolledBackToSavepoint)
                    .map_err(|e| deferred::savepoint_error(e, name)),
                _ => unreachable!("savepoint_txn called with a non-savepoint statement"),
            };
            // A savepoint pins transaction structure a re-begin could not reproduce, so the
            // transaction no longer accepts `SET TRANSACTION` (dirty), whatever it was before. A
            // refused one (an unknown savepoint name, say) fails the block like any other error.
            match result {
                Ok(result) => (
                    Ok(result),
                    TxnState::Active {
                        txn,
                        dirty: true,
                        isolation,
                        started,
                    },
                ),
                Err(e) => (
                    Err(e),
                    TxnState::Failed {
                        txn,
                        isolation,
                        started,
                    },
                ),
            }
        },
        // A failed transaction can be recovered by rolling back to a savepoint taken before the error.
        TxnState::Failed {
            txn,
            isolation,
            started,
        } => match stmt {
            Statement::RollbackToSavepoint(name) => {
                match deferred::rollback_to(engine, txn, name)
                    .map_err(|e| deferred::savepoint_error(e, name))
                {
                    Ok(()) => (
                        Ok(ExecutionResult::RolledBackToSavepoint),
                        TxnState::Active {
                            txn,
                            dirty: true,
                            isolation,
                            started,
                        },
                    ),
                    Err(e) => (
                        Err(e),
                        TxnState::Failed {
                            txn,
                            isolation,
                            started,
                        },
                    ),
                }
            },
            _ => (
                Err(aborted()),
                TxnState::Failed {
                    txn,
                    isolation,
                    started,
                },
            ),
        },
        TxnState::Auto => (
            Err(nusadb_sql::Error::NoActiveTransaction(
                "SAVEPOINT can only be used in transaction blocks".to_owned(),
            )),
            TxnState::Auto,
        ),
    }
}

/// Run a non-transaction-control statement: rejected in a failed transaction; executed in the open
/// transaction (no commit, abort-to-`Failed` on error); auto-committed in `Auto` (the historical
/// one-transaction-per-statement path — schema resolution and execution share one snapshot,
/// both as the connection `user` so row-level security agrees).
fn run_stmt_in_state(
    engine: &dyn StorageEngine,
    database: &str,
    stmt: nusadb_sql::ast::Statement,
    user: &str,
    state: TxnState,
    settings: &std::sync::Mutex<HashMap<String, String>>,
) -> (Result<ExecutionResult, nusadb_sql::Error>, TxnState) {
    // Snapshot the connection's SET variables so `current_setting(name)` reflects them, with
    // the connection database stamped in for `CURRENT_DATABASE()` and the effective
    // transaction isolation stamped in. Cheap (the map is tiny); cloned so the
    // store lock is not held across execution.
    let mut snapshot = settings_snapshot(settings, database);
    stamp_transaction_state(engine, &mut snapshot, state);
    // CHECKPOINT runs outside any data transaction (it needs a quiesced engine), so intercept it
    // before a statement transaction is opened — the same reason the streaming path routes it
    // through its control block. An open transaction on this connection makes the engine refuse.
    if matches!(stmt, nusadb_sql::ast::Statement::Checkpoint) {
        return checkpoint_txn(engine, state, user);
    }
    if let nusadb_sql::ast::Statement::Reindex(
        target @ (nusadb_sql::ast::ReindexTarget::Database(_)
        | nusadb_sql::ast::ReindexTarget::Schema(_)),
    ) = &stmt
    {
        return reindex_each_table_txn(engine, target, user, &snapshot, state);
    }
    match state {
        TxnState::Failed { .. } => (
            Err(nusadb_sql::Error::TransactionAborted(
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
            )),
            state,
        ),
        TxnState::Active {
            txn,
            isolation,
            started,
            ..
        } => {
            let outcome = analyze(stmt, &EngineCatalog::new(engine, txn, user, &snapshot))
                .and_then(|logical| {
                    execute_in_txn_as_with_settings(plan(logical), engine, txn, user, &snapshot)
                });
            match outcome {
                Ok(result) => (
                    Ok(result),
                    TxnState::Active {
                        txn,
                        dirty: true,
                        isolation,
                        started,
                    },
                ),
                // A failed statement aborts the transaction until COMMIT/ROLLBACK.
                Err(e) => (
                    Err(e),
                    TxnState::Failed {
                        txn,
                        isolation,
                        started,
                    },
                ),
            }
        },
        TxnState::Auto => {
            // A single auto-commit statement retries its own serialization conflicts (see
            // [`nusadb_sql::retry`]): it committed nothing, and on this path the whole result is
            // materialized before anything reaches the client, so a re-attempt is invisible to it.
            let budget = nusadb_sql::retry::budget(
                snapshot
                    .get(nusadb_sql::retry::MAX_AUTOCOMMIT_RETRIES)
                    .map(String::as_str),
            );
            // The spare copy a re-attempt needs, kept only while an attempt is left — so its absence
            // is what "out of attempts" means, and a session with the retry off copies nothing.
            let mut spare = (budget > 0).then(|| stmt.clone());
            let mut current = stmt;
            let mut attempt = 0_u32;
            let _ = nusadb_sql::retry::take_lasting_effect(lasting_effect_key(&snapshot));
            loop {
                // A re-attempt reports only its own notices, not the abandoned attempt's.
                nusadb_sql::notice::clear();
                let txn = match begin_auto(engine, &snapshot) {
                    Ok(txn) => txn,
                    Err(e) => return (Err(e.into()), TxnState::Auto),
                };
                let _unwind = RollbackOnUnwind::new(engine, txn);
                let outcome = analyze(current, &EngineCatalog::new(engine, txn, user, &snapshot))
                    .and_then(|logical| {
                        execute_in_txn_as_with_settings(plan(logical), engine, txn, user, &snapshot)
                    });
                let failure = match outcome {
                    Ok(result) => match deferred::commit(engine, txn) {
                        Ok(()) => return (Ok(result), TxnState::Auto),
                        Err(e) => {
                            let _ = deferred::rollback(engine, txn);
                            e
                        },
                    },
                    Err(err) => {
                        let _ = deferred::rollback(engine, txn);
                        err
                    },
                };
                if !retries_after(&failure, &snapshot) {
                    return (Err(failure), TxnState::Auto);
                }
                let Some(next) = spare.take() else {
                    return (Err(failure), TxnState::Auto);
                };
                // A statement out of time, or one the client asked to cancel, stops retrying — so a
                // `statement_timeout` bounds the whole sequence rather than each attempt.
                if let Err(cancelled) = nusadb_sql::cancel::check() {
                    return (Err(cancelled), TxnState::Auto);
                }
                attempt += 1;
                spare = (attempt < budget).then(|| next.clone());
                current = next;
                nusadb_sql::retry::back_off(attempt);
            }
        },
    }
}

/// Adapts the engine's schema lookup to the analyzer's narrower [`Catalog`] port, resolving names
/// under `txn`'s snapshot so analysis sees the same schema visibility execution will.
///
/// Carries the connection's authenticated `user` so row-level security is enforced for real
/// connections: a non-superuser's policy selection and superuser bypass here agree with the
/// `CURRENT_USER` the predicate evaluates against at execution (the wire runs the statement with the
/// same user via [`execute_in_txn_as`](nusadb_sql::execute_in_txn_as)).
///
/// It answers every question the analyzer asks: privileges, row-level security, views, routines,
/// types, sequences, indexes and statistics, inheritance and partitions. An application that runs
/// statements on an engine without the server analyzes them with it, so a query on a partitioned
/// table reads its partitions and is checked as a connection's would be. Build one per statement,
/// over the transaction the statement runs in.
pub struct EngineCatalog<'a> {
    engine: &'a dyn StorageEngine,
    txn: TxnId,
    user: &'a str,
    /// The session's ordered `search_path` schemas, derived from `SET search_path`; `[public]`
    /// when unset. An unqualified name is created in the first entry and resolved through the list.
    search_path: Vec<String>,
    /// The connection's temporary schema (`nusadb_temp_<pid>`), read from the reserved settings key
    /// the wire stamps. An unqualified name resolves here before the search path. Analysis runs before
    /// the session context is pinned, so the catalog reads it from its own settings rather than the
    /// thread-local — otherwise a temp table would be invisible to the statement that queries it.
    temp_schema: Option<String>,
    /// The connection's `timezone` setting (canonical form), forwarded to the analyzer so
    /// plan-time constant evaluation pins THIS connection's zone (the thread-local session
    /// context may hold another connection's on a reused pool thread).
    timezone: Option<String>,
    /// The connection's process id, read from the reserved settings key the wire stamps: the
    /// `nusadb_sessions` view finds the connection's server and database through it.
    pid: Option<u32>,
    /// The resolved session (effective roles + superuser flag), computed once and reused for every
    /// privilege question this statement asks. A fresh `EngineCatalog` is built per statement over a
    /// fixed transaction snapshot, so the cache is exactly statement-scoped and never outlives the
    /// snapshot it was resolved against — a role or grant change lands in the next statement's
    /// catalog, not this one. Without it a statement touching several tables re-scanned the role
    /// catalogs once per table reference (and again for each `is_superuser` + `has_privilege` pair).
    resolved: std::cell::RefCell<Option<nusadb_sql::rbac::ResolvedSession>>,
    /// The sessions of the owners of the views the statement reads, for the relations their bodies
    /// read (see [`nusadb_sql::analyzer::view_role`]).
    view_roles: nusadb_sql::rbac::ViewRoleSessions,
}

impl std::fmt::Debug for EngineCatalog<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineCatalog")
            .field("txn", &self.txn)
            .field("user", &self.user)
            .field("search_path", &self.search_path)
            .finish_non_exhaustive()
    }
}

impl<'a> EngineCatalog<'a> {
    /// The catalog for one statement of `user` run under `txn`, with the session settings
    /// `settings` (`search_path` and `timezone` among them; an empty map for the defaults).
    ///
    /// Building it marks the start of a statement in `txn` (see
    /// [`StorageEngine::begin_statement`]), so build it once per statement, before the statement
    /// is analyzed.
    #[must_use]
    pub fn new(
        engine: &'a dyn StorageEngine,
        txn: TxnId,
        user: &'a str,
        settings: &HashMap<String, String>,
    ) -> Self {
        let search_path = nusadb_sql::search_path_schemas_for(
            settings.get("search_path").map(String::as_str),
            || nusadb_sql::role_schema(engine, user),
        );
        let temp_schema = settings
            .get(nusadb_sql::CONNECTION_TEMP_SCHEMA_SETTING)
            .cloned();
        let timezone = settings.get("timezone").cloned();
        let pid = settings
            .get(nusadb_sql::CONNECTION_PID_SETTING)
            .and_then(|pid| pid.parse().ok());
        // A catalog is built once per statement, before it is analyzed: mark the start of the
        // statement so the engine can tell this statement's table resolutions from the previous
        // statement's (the snapshot is refreshed again when the statement runs). A failure only
        // costs that distinction, which the engine then makes conservatively.
        let _ = engine.begin_statement(txn);
        deferred::new_statement();
        Self {
            engine,
            txn,
            user,
            search_path,
            temp_schema,
            timezone,
            pid,
            resolved: std::cell::RefCell::new(None),
            view_roles: nusadb_sql::rbac::ViewRoleSessions::default(),
        }
    }

    /// The resolved session for this statement — computed on first use, cached for the rest. Cloned
    /// out (a small in-memory copy) rather than borrowed, to avoid holding the `RefCell` across the
    /// catalog scans the returned session then drives.
    fn resolved(&self) -> Result<nusadb_sql::rbac::ResolvedSession, nusadb_sql::Error> {
        if let Some(resolved) = self.resolved.borrow().as_ref() {
            return Ok(resolved.clone());
        }
        let resolved =
            nusadb_sql::rbac::ResolvedSession::resolve(self.engine, self.txn, self.user)?;
        *self.resolved.borrow_mut() = Some(resolved.clone());
        Ok(resolved)
    }

    /// The resolved session the relations analyzed now are read as: the statement's, or the owner
    /// of the view whose body is being analyzed.
    fn relation_session(&self) -> Result<nusadb_sql::rbac::ResolvedSession, nusadb_sql::Error> {
        match nusadb_sql::analyzer::view_role() {
            Some(role) if role != self.user => {
                self.view_roles.session(self.engine, self.txn, &role)
            },
            _ => self.resolved(),
        }
    }

    /// The resolved session that answers for an object of `kind`: a relation is read as
    /// [`Self::relation_session`], anything else (a function, a sequence, a schema) as the
    /// statement's role, as it is when the statement runs.
    fn session_for(
        &self,
        kind: nusadb_sql::ast::ObjectKind,
    ) -> Result<nusadb_sql::rbac::ResolvedSession, nusadb_sql::Error> {
        if kind == nusadb_sql::ast::ObjectKind::Table {
            return self.relation_session();
        }
        self.resolved()
    }
}

impl Catalog for EngineCatalog<'_> {
    fn catalog_for_stored_sql(&self) -> &dyn Catalog {
        self
    }

    fn view_definer(&self, key: &str) -> Result<Option<String>, nusadb_sql::Error> {
        nusadb_sql::lookup_view_definer(self.engine, self.txn, key)
    }

    fn search_path(&self) -> Vec<String> {
        nusadb_sql::executor::temp_schemas::visible_search_path(
            self.engine,
            self.search_path.clone(),
            self.temp_schema.as_deref(),
            || self.is_superuser(),
        )
    }

    fn temp_schema(&self) -> Option<String> {
        self.temp_schema.clone()
    }

    fn session_timezone(&self) -> Option<String> {
        self.timezone.clone()
    }

    fn lookup_table(&self, name: &str) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        nusadb_sql::executor::temp_schemas::catalog_lookup_table(
            self.engine,
            self.txn,
            name,
            self.temp_schema.as_deref(),
            || self.is_superuser(),
        )
    }

    fn lookup_table_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<TableSchema>, nusadb_sql::Error> {
        nusadb_sql::executor::temp_schemas::catalog_lookup_table_in(
            self.engine,
            self.txn,
            schema,
            name,
            self.temp_schema.as_deref(),
            || self.is_superuser(),
        )
    }

    fn list_indexes(&self, name: &str) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        // The shared production adapter body: every complete engine index — since the backing-index unification
        // including the PK/UNIQUE constraint-backing ones, which are now maintained on every
        // write — so a point-get by PRIMARY KEY plans an IndexScan. Execution re-resolves the
        // chosen index by name, and the full WHERE filter is always kept, so an index the planner
        // picks here only narrows the scan.
        nusadb_sql::catalog_list_indexes(self.engine, self.txn, name)
    }

    fn table_stats(
        &self,
        name: &str,
    ) -> Result<Option<nusadb_core::TableStats>, nusadb_sql::Error> {
        // The shared production adapter body: the planner gets the table's ANALYZE stats for
        // cost-based plan selection. `None` (never analyzed) leaves planning heuristic.
        nusadb_sql::catalog_table_stats(self.engine, self.txn, name)
    }

    fn approx_row_count(&self, name: &str) -> Result<u64, nusadb_sql::Error> {
        // The O(1) approximate row count — the vectorized-routing cardinality fallback when the
        // table was never analyzed, so a large un-analyzed table still vectorizes.
        nusadb_sql::catalog_approx_row_count(self.engine, self.txn, name)
    }

    fn list_indexes_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Vec<IndexInfo>, nusadb_sql::Error> {
        nusadb_sql::catalog_list_indexes_in(self.engine, self.txn, schema, name)
    }

    fn table_stats_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<nusadb_core::TableStats>, nusadb_sql::Error> {
        nusadb_sql::catalog_table_stats_in(self.engine, self.txn, schema, name)
    }

    fn approx_row_count_in(&self, schema: &str, name: &str) -> Result<u64, nusadb_sql::Error> {
        nusadb_sql::catalog_approx_row_count_in(self.engine, self.txn, schema, name)
    }

    fn lookup_view(&self, name: &str) -> Result<Option<String>, nusadb_sql::Error> {
        // Non-materialized views: read the stored defining SQL so the analyzer can inline it.
        nusadb_sql::lookup_view_definition(self.engine, self.txn, name)
    }

    fn view_filed_in(&self, key: &str) -> Result<Option<String>, nusadb_sql::Error> {
        nusadb_sql::view_filed_in(self.engine, self.txn, key)
    }

    fn sequence_filed_in(&self, key: &str) -> Result<Option<String>, nusadb_sql::Error> {
        nusadb_sql::sequence_filed_in(self.engine, self.txn, key)
    }

    fn has_instead_of_trigger(
        &self,
        name: &str,
        event: nusadb_sql::ast::TriggerEvent,
    ) -> Result<bool, nusadb_sql::Error> {
        nusadb_sql::view_has_instead_of_trigger(self.engine, self.txn, name, event)
    }

    fn lookup_view_columns(&self, name: &str) -> Result<Vec<String>, nusadb_sql::Error> {
        // Explicit `CREATE VIEW name (cols)` list, so the inlined view body is renamed positionally.
        nusadb_sql::lookup_view_columns(self.engine, self.txn, name)
    }

    fn lookup_view_check_option(&self, name: &str) -> Result<bool, nusadb_sql::Error> {
        // `WITH CHECK OPTION`, so a write through the view is checked against its `WHERE`.
        nusadb_sql::lookup_view_check_option(self.engine, self.txn, name)
    }

    fn lookup_view_bindings(
        &self,
        key: &str,
        definition: &str,
    ) -> Result<Option<nusadb_sql::NameBindings>, nusadb_sql::Error> {
        // What the view's names were bound to when it was made.
        nusadb_sql::lookup_view_bindings(self.engine, self.txn, key, definition)
    }

    fn lookup_policy_bindings(
        &self,
        schema: &str,
        table: &str,
        policy: &nusadb_sql::PolicyDef,
    ) -> Result<Option<nusadb_sql::NameBindings>, nusadb_sql::Error> {
        nusadb_sql::lookup_policy_bindings(self.engine, self.txn, schema, table, policy)
    }

    fn sequence_in(&self, schema: &str, name: &str) -> Result<bool, nusadb_sql::Error> {
        nusadb_sql::sequence_in(self.engine, self.txn, schema, name)
    }

    fn sequence_id(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<nusadb_sql::analyzer::SequenceMark>, nusadb_sql::Error> {
        nusadb_sql::sequence_id(self.engine, self.txn, schema, name)
    }

    fn any_inheritance(&self) -> Result<bool, nusadb_sql::Error> {
        // Whether any table inherits from another — the cheap gate for parent→descendant expansion.
        nusadb_sql::inheritance_any(self.engine, self.txn)
    }

    fn inheritance_descendants(&self, table: &str) -> Result<Vec<String>, nusadb_sql::Error> {
        // A query on a parent expands to a union over it and these descendants.
        nusadb_sql::session_inheritance_descendants(
            self.engine,
            self.txn,
            table,
            self.temp_schema.as_deref(),
        )
    }

    fn partition_key_columns(&self, table: &str) -> Result<Option<Vec<String>>, nusadb_sql::Error> {
        // The partition-key columns of a partitioned parent — which WHERE predicates can prune.
        nusadb_sql::partition_key_columns(self.engine, self.txn, table)
    }

    fn inheritance_fingerprint(&self) -> Result<u64, nusadb_sql::Error> {
        // The plan cache records this for a plan that consulted inheritance metadata and re-checks
        // it on reuse, so such plans stay cacheable while any edge/bound change invalidates them.
        nusadb_sql::inheritance_partition_fingerprint(self.engine, self.txn)
    }

    // User-defined type registries. Without these forwards a composite/enum type resolves in-process
    // but silently "does not exist" over the wire — a cast, a composite column write, or `(col).field`
    // would be refused on a connection while the same SQL works embedded.
    fn lookup_composite(
        &self,
        name: &str,
    ) -> Result<Option<Vec<(String, nusadb_sql::composite::FieldType)>>, nusadb_sql::Error> {
        nusadb_sql::lookup_composite(self.engine, self.txn, name)
    }

    fn lookup_composite_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, nusadb_sql::Error> {
        nusadb_sql::lookup_composite_column(self.engine, self.txn, schema, table, column)
    }

    fn lookup_enum_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, nusadb_sql::Error> {
        nusadb_sql::lookup_enum_column(self.engine, self.txn, schema, table, column)
    }

    fn enum_labels(&self, name: &str) -> Result<Option<Vec<String>>, nusadb_sql::Error> {
        nusadb_sql::lookup_enum(self.engine, self.txn, name)
    }

    fn domain_base_type(
        &self,
        name: &str,
    ) -> Result<Option<nusadb_core::ColumnType>, nusadb_sql::Error> {
        nusadb_sql::domain_base_type(self.engine, self.txn, name)
    }

    fn type_schema(&self, key: &str) -> Result<Option<String>, nusadb_sql::Error> {
        nusadb_sql::type_schema(self.engine, self.txn, key)
    }

    fn type_identity(&self, key: &str) -> Result<Option<(String, String)>, nusadb_sql::Error> {
        nusadb_sql::type_identity(self.engine, self.txn, key)
    }

    fn partitions_to_prune(
        &self,
        parent: &str,
        constraints: &[nusadb_sql::PruneConstraint],
    ) -> Result<Vec<String>, nusadb_sql::Error> {
        // The partitions a query with these key constraints need not scan.
        nusadb_sql::partitions_to_prune(self.engine, self.txn, parent, constraints)
    }

    fn lookup_function(
        &self,
        name: &str,
    ) -> Result<Option<nusadb_sql::FunctionDef>, nusadb_sql::Error> {
        // SQL functions: read the stored definition so the analyzer can inline the call. An
        // unqualified name resolves through the session's search path.
        nusadb_sql::resolve_function_definition(
            self.engine,
            self.txn,
            &nusadb_sql::routine_search_path(self.search_path()),
            name,
        )
    }

    fn lookup_function_in(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Option<nusadb_sql::FunctionDef>, nusadb_sql::Error> {
        nusadb_sql::lookup_function_definition_in(self.engine, self.txn, schema, name)
    }

    fn lookup_procedure(
        &self,
        schema: Option<&str>,
        name: &str,
    ) -> Result<Option<nusadb_sql::ProcedureDef>, nusadb_sql::Error> {
        nusadb_sql::lookup_procedure_def(
            self.engine,
            self.txn,
            schema,
            &nusadb_sql::routine_search_path(self.search_path()),
            name,
        )
    }

    fn is_superuser(&self) -> bool {
        // The bootstrap user is always a superuser; any other role is one only when the role
        // catalog says so, directly or through a membership. A failed catalog read answers
        // `false`, which is the restrictive direction for every caller (RLS applies, privileges
        // are checked).
        self.relation_session().is_ok_and(|r| r.is_superuser())
    }

    fn has_privilege(
        &self,
        kind: nusadb_sql::ast::ObjectKind,
        object: &str,
        privilege: nusadb_sql::ast::Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        self.session_for(kind)?
            .has_privilege(self.engine, self.txn, kind, object, privilege)
    }

    fn has_column_privilege(
        &self,
        object: &str,
        column: &str,
        privilege: nusadb_sql::ast::Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        self.relation_session()?.has_column_privilege(
            self.engine,
            self.txn,
            object,
            column,
            privilege,
        )
    }

    fn has_any_column_privilege(
        &self,
        object: &str,
        privilege: nusadb_sql::ast::Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        self.relation_session()?
            .has_any_column_privilege(self.engine, self.txn, object, privilege)
    }

    fn may_grant_object(
        &self,
        kind: nusadb_sql::ast::ObjectKind,
        object: &str,
        privilege: nusadb_sql::ast::Privilege,
    ) -> Result<bool, nusadb_sql::Error> {
        self.resolved()?
            .may_grant(self.engine, self.txn, kind, object, privilege)
    }

    fn may_create_role(&self) -> Result<bool, nusadb_sql::Error> {
        nusadb_sql::rbac::may_create_role(self.engine, self.txn, self.user)
    }

    fn may_create_database(&self) -> Result<bool, nusadb_sql::Error> {
        nusadb_sql::rbac::may_create_database(self.engine, self.txn, self.user)
    }

    fn may_administer_role(&self, role: &str) -> Result<bool, nusadb_sql::Error> {
        nusadb_sql::rbac::may_administer_role(self.engine, self.txn, self.user, role)
    }

    fn may_assume_role(&self, role: &str) -> Result<bool, nusadb_sql::Error> {
        Ok(self.resolved()?.may_assume_role(role))
    }

    fn role_exists(&self, name: &str) -> Result<bool, nusadb_sql::Error> {
        Ok(name == nusadb_sql::BOOTSTRAP_SUPERUSER
            || nusadb_sql::rbac::lookup_role(self.engine, self.txn, name)?.is_some())
    }

    fn owns_object(
        &self,
        kind: nusadb_sql::ast::ObjectKind,
        object: &str,
    ) -> Result<bool, nusadb_sql::Error> {
        self.session_for(kind)?
            .owns_object(self.engine, self.txn, kind, object)
    }

    fn object_owner(
        &self,
        kind: nusadb_sql::ast::ObjectKind,
        schema: &str,
        name: &str,
    ) -> Result<String, nusadb_sql::Error> {
        nusadb_sql::rbac::owner_of(self.engine, self.txn, kind, schema, name)
    }

    fn role_is_superuser(&self, role: &str) -> Result<bool, nusadb_sql::Error> {
        Ok(nusadb_sql::rbac::role_is_superuser(
            self.engine,
            self.txn,
            role,
        ))
    }

    fn current_user(&self) -> String {
        self.user.to_owned()
    }

    fn policy_roles(&self) -> Result<Vec<String>, nusadb_sql::Error> {
        Ok(self.relation_session()?.privileged_roles().to_vec())
    }

    fn prepared_transactions(
        &self,
    ) -> Result<Vec<nusadb_core::PreparedTransaction>, nusadb_sql::Error> {
        self.engine.list_prepared().map_err(Into::into)
    }

    fn sessions(&self) -> Result<Vec<nusadb_sql::sessions::SessionRow>, nusadb_sql::Error> {
        Ok(nusadb_sql::sessions::visible_rows(
            self.pid,
            &self.resolved()?,
        ))
    }

    fn rls_enabled(&self, schema: &str, name: &str) -> Result<bool, nusadb_sql::Error> {
        // Row-level security: whether the table's policies filter this session, under `txn`'s
        // snapshot: enabled, and the session is not the table's owner unless the table is forced.
        // Consulted only for a non-superuser (`is_superuser` short-circuits first).
        nusadb_sql::rls_filters_session(self.engine, self.txn, schema, name, |object| {
            self.owns_object(nusadb_sql::ast::ObjectKind::Table, object)
        })
    }

    fn lookup_policies(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<Vec<nusadb_sql::PolicyDef>, nusadb_sql::Error> {
        // Row-level security policies for `schema.name` under `txn`'s snapshot. Reached only for a
        // non-superuser whose query targets this RLS-enabled table.
        nusadb_sql::lookup_policies_for(self.engine, self.txn, schema, name)
    }
}

/// The per-connection state a multi-statement simple query reads and updates, borrowed from the
/// connection loop for the length of one `Query` message.
struct SimpleBatch<'a, S> {
    conn: &'a mut Connection<S>,
    engine: &'a Arc<dyn StorageEngine>,
    cluster: &'a Arc<dyn DatabaseCluster>,
    database: &'a str,
    user: &'a str,
    pid: u32,
    cancel: &'a nusadb_sql::cancel::CancelToken,
    // The attempt of the pipeline group the batch runs in, zero for a first attempt: a cancel
    // request that arrived since the group's first attempt still applies (see `clear_cancel`).
    group_attempt: u32,
    statement_timeout: Option<Duration>,
    typed: bool,
    array_elements: bool,
    /// Protocol minor 3: each statement's notices go ahead of its completion.
    notices: bool,
    settings: &'a Arc<std::sync::Mutex<HashMap<String, String>>>,
    cursors: &'a Arc<std::sync::Mutex<nusadb_sql::CursorStore>>,
    prepared: &'a Arc<std::sync::Mutex<nusadb_sql::PreparedStore>>,
    in_flight: &'a InFlight,
    temp_schema: &'a str,
    metrics: Option<&'a Arc<Metrics>>,
    txn_state: &'a mut TxnState,
    plan_cache: &'a mut nusadb_sql::PlanCache,
    on_commit: &'a mut OnCommitRegistry,
    pending_notify: &'a mut PendingNotifications,
    /// The connection's portals, which follow the statements' savepoints and transaction ends.
    portals: &'a mut PortalStore,
}

/// Run a simple query that holds more than one statement.
///
/// The statements run in order and each sends its own result frames; the caller sends the one
/// `ReadyForQuery` that ends the message. Every statement is parsed before any runs, so a syntax
/// error anywhere runs nothing. `COPY` is refused in a multi-statement query: its data sub-protocol
/// needs a query of its own.
///
/// Outside a transaction block the statements share one implicit transaction, committed after the
/// last one. The first error stops the query and rolls the implicit transaction back. Inside the
/// string, `BEGIN` turns the implicit transaction into an ordinary transaction block that keeps the
/// statements already run; `COMMIT` or `ROLLBACK` ends the implicit transaction early, and the
/// statements after it start a new one. `SAVEPOINT`, `RELEASE` and `ROLLBACK TO` need a transaction
/// block and fail in an implicit transaction. Inside an explicit transaction block the statements
/// simply run in it, and an error leaves the block failed, as a single statement's would.
///
/// `in_pipeline` says the query arrived while the implicit transaction of an extended-query
/// pipeline was open: the statements then run in that transaction, which ends with them as above.
async fn run_simple_batch<S>(
    batch: &mut SimpleBatch<'_, S>,
    pieces: &[&str],
    in_pipeline: bool,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Refuse COPY and any syntax error before running anything.
    for piece in pieces {
        let refusal = if copy_statement(piece).is_some() && pieces.len() > 1 {
            Some(error_response_coded(
                "COPY cannot be combined with other statements in one simple query; send it as a \
                 query of its own",
                "0A000",
            ))
        } else {
            parse(piece)
                .err()
                .map(|e| error_response_coded(&e.to_string(), &e.code()))
        };
        if let Some(refusal) = refusal {
            // Nothing runs, but the error ends the pipeline's transaction, or fails an open
            // block, as any error does.
            batch.conn.write_frame(&refusal.encode()?).await?;
            if in_pipeline {
                end_implicit(batch, false).await?;
            } else {
                *batch.txn_state = batch.txn_state.aborted();
            }
            return Ok(());
        }
    }
    let mut implicit = in_pipeline;
    for piece in pieces {
        let control = txn_control_kind(piece);
        let ok = match (&control, implicit) {
            // A session told to end, by another session or by a statement before this one, runs
            // no further statement of the request; the implicit transaction rolls back below.
            _ if batch.conn.terminating() => refuse_in_batch(batch, &terminated_error()).await?,
            // `BEGIN` inside an implicit transaction makes it a transaction block. Its
            // characteristics could only apply before the first statement, which has run.
            (Some(TxnControl::Begin), true) => {
                let plain = matches!(
                    parse(piece),
                    Ok(nusadb_sql::ast::Statement::BeginTransaction(s)) if s.is_default()
                );
                if plain {
                    implicit = false;
                    batch
                        .conn
                        .write_frame(&command_complete("BEGIN").encode()?)
                        .await?;
                    true
                } else {
                    let msg = "transaction characteristics must be set before any statement; put \
                               BEGIN with options first in the query";
                    batch
                        .conn
                        .write_frame(&error_response_coded(msg, "25001").encode()?)
                        .await?;
                    false
                }
            },
            // `AND CHAIN` needs a transaction block, which the implicit transaction is not.
            (Some(c @ (TxnControl::Commit | TxnControl::Rollback)), true)
                if chain_requested(piece) =>
            {
                refuse_in_batch(batch, &chain_refusal(c)).await?
            },
            (
                Some(
                    TxnControl::Savepoint(_)
                    | TxnControl::Release(_)
                    | TxnControl::RollbackTo(_)
                    | TxnControl::Prepare,
                ),
                true,
            ) => {
                // An implicit transaction is not a transaction block, so there is nothing to
                // prepare, exactly as for a single `PREPARE TRANSACTION` outside one.
                refuse_in_batch(batch, &needs_block(control.as_ref())).await?
            },
            _ => {
                if control.is_none() && matches!(batch.txn_state, TxnState::Auto) {
                    if !begin_implicit(batch).await? {
                        break;
                    }
                    implicit = true;
                }
                let ends = matches!(
                    control,
                    Some(TxnControl::Commit | TxnControl::Rollback | TxnControl::Prepare)
                );
                let ok = run_batch_statement(batch, piece, control).await?;
                if ends {
                    implicit = false;
                }
                ok
            },
        };
        if let Some(m) = batch.metrics {
            m.query(ok);
        }
        if !ok {
            if implicit {
                end_implicit(batch, false).await?;
            }
            return Ok(());
        }
    }
    if implicit {
        end_implicit(batch, true).await?;
    }
    Ok(())
}

/// The messages of a pipeline's implicit transaction, from the `Execute` that opened it, kept so the
/// server can run the transaction again after a write conflict (`40001`, `40P01`).
///
/// It is all or nothing and nothing of it was committed, so running it again is what a client's
/// own retry would do, as long as the client has seen none of its replies: the group is dropped
/// (and not retried) once any reply queued since it began has been sent, once its messages pass
/// [`PipelineGroup::MAX_BYTES`], and when it runs a statement [`replays_safely`] refuses.
#[derive(Clone)]
struct PipelineGroup {
    /// The messages read since the group began, the one that began it first.
    frames: Vec<Frame>,
    /// Their payload bytes.
    bytes: usize,
    /// The queued output when the group began.
    mark: OutputMark,
    /// The portals as they were when the group began.
    portals: PortalStore,
    /// Each prepared statement the group created, replaced or closed, with what it was before,
    /// in order.
    statements: Vec<(String, Option<PreparedEntry>)>,
}

/// A prepared statement of the extended-query protocol: its SQL and the parameter types `Parse`
/// declared.
type PreparedEntry = (String, Vec<u8>);

impl PipelineGroup {
    /// The most message bytes a group may hold and still be run again.
    const MAX_BYTES: usize = 8 * 1024 * 1024;

    /// Keep `frame`, just read; `false` when the group can no longer be run again.
    fn record<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        conn: &Connection<S>,
        frame: &Frame,
    ) -> bool {
        self.bytes += frame.payload.len();
        self.frames.push(frame.clone());
        self.bytes <= Self::MAX_BYTES && conn.output_in_hand(self.mark)
    }
}

/// Whether a statement of a pipeline group may run again when the server retries the group: a
/// query or a row change, whose rows the group's rollback undoes. Anything else (transaction
/// control, DDL, `SET`, `PREPARE`, cursors) keeps the group from being retried. What a query or a
/// row change calls is judged as it runs: a call whose effect a rollback does not undo, wherever it
/// is made, notes a lasting effect that stops the retry (see `nusadb_sql::retry`).
fn replays_safely(sql: &str) -> bool {
    let head = nusadb_sql::skip_leading_comments(sql).trim_start_matches('(');
    let word: String = head
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        word.as_str(),
        "select" | "insert" | "update" | "delete" | "with" | "values" | "table"
    )
}

/// Clear the connection's cancel flag before a statement runs: a cancel request that arrived while
/// nothing was running must not stop the next statement. While a pipeline group runs again
/// (`group_attempt` above zero) the flag is kept, since the client is still waiting on that group
/// and a cancel request it sent since the first attempt is meant for it. A session told to end
/// (`terminating`) keeps it set instead, so whatever still runs stops at its next check point.
fn clear_cancel(cancel: &nusadb_sql::cancel::CancelToken, group_attempt: u32, terminating: bool) {
    if terminating {
        cancel.store(true, Ordering::Relaxed);
    } else if group_attempt == 0 {
        cancel.store(false, Ordering::Relaxed);
    }
}

/// Whether an auto-commit statement that failed with `failure` may run again: the engine reported a
/// conflict and the failed attempt left no effect a rollback does not undo.
fn retries_after(failure: &nusadb_sql::Error, snapshot: &HashMap<String, String>) -> bool {
    nusadb_sql::retry::is_retryable_conflict(failure)
        && !nusadb_sql::retry::take_lasting_effect(lasting_effect_key(snapshot))
}

/// The key a session's lasting effects are noted under (see `nusadb_sql::retry`): its temporary
/// schema's name, which every statement's settings carry.
fn lasting_effect_key(snapshot: &HashMap<String, String>) -> &str {
    snapshot
        .get(nusadb_sql::CONNECTION_TEMP_SCHEMA_SETTING)
        .map_or("", String::as_str)
}

/// Wait `delay` before a pipeline group runs again, watching the connection's cancel flag and the
/// group's `deadline` (its statement timeout, counted from its first attempt). `false` when a
/// cancel request arrived, at once, or when the deadline comes before the wait ends, at the
/// deadline: the group is not to run again.
async fn pause_before_retry(
    delay: Duration,
    cancel: &nusadb_sql::cancel::CancelToken,
    deadline: Option<tokio::time::Instant>,
) -> bool {
    /// How often the wait looks at the cancel flag, which nothing wakes it for.
    const STEP: Duration = Duration::from_millis(1);
    let mut end = tokio::time::Instant::now() + delay;
    let timed_out = deadline.is_some_and(|deadline| deadline <= end);
    if let Some(deadline) = deadline.filter(|_| timed_out) {
        end = deadline;
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let now = tokio::time::Instant::now();
        if now >= end {
            return !timed_out;
        }
        tokio::time::sleep(STEP.min(end - now)).await;
    }
}

/// Whether an `Execute` of `sql` outside a transaction block opens the implicit transaction of the
/// pipeline. Every statement does but transaction control, which the pipeline handles itself, and
/// the statements that act outside any transaction or need a transaction block of their own: those
/// run as a statement on their own while no implicit transaction is open, and as in a block once
/// one is.
fn joins_pipeline_transaction(sql: &str) -> bool {
    use nusadb_sql::ast::{ReindexTarget, Statement};
    let head = nusadb_sql::skip_leading_comments(sql);
    let word: String = head
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    if !matches!(
        word.as_str(),
        "begin"
            | "start"
            | "commit"
            | "end"
            | "rollback"
            | "abort"
            | "savepoint"
            | "release"
            | "prepare"
            | "create"
            | "drop"
            | "alter"
            | "checkpoint"
            | "reindex"
            | "declare"
            | "set"
            | "vacuum"
    ) {
        return true;
    }
    let Ok(stmt) = parse(sql) else {
        return true;
    };
    !matches!(
        stmt,
        Statement::BeginTransaction(_)
            | Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Savepoint(_)
            | Statement::ReleaseSavepoint(_)
            | Statement::RollbackToSavepoint(_)
            | Statement::PrepareTransaction(_)
            | Statement::CommitPrepared(_)
            | Statement::RollbackPrepared(_)
            | Statement::CreateDatabase(_)
            | Statement::DropDatabase(_)
            | Statement::AlterDatabase(_)
            | Statement::Checkpoint
            | Statement::Vacuum { .. }
            | Statement::SetTransaction(_)
            | Statement::SetConstraints(_)
            | Statement::Reindex(ReindexTarget::Schema(_) | ReindexTarget::Database(_))
    ) && !matches!(stmt, Statement::DeclareCursor(ref d) if !d.hold)
}

/// The `25P01` refusal of a savepoint statement or `PREPARE TRANSACTION` in the implicit
/// transaction of a multi-statement query, which is not a transaction block.
fn needs_block(control: Option<&TxnControl>) -> nusadb_sql::Error {
    let what = if matches!(control, Some(TxnControl::Prepare)) {
        "PREPARE TRANSACTION"
    } else {
        "SAVEPOINT"
    };
    nusadb_sql::Error::NoActiveTransaction(format!("{what} can only be used in transaction blocks"))
}

/// Open the implicit transaction of a multi-statement query. Returns whether it opened; on failure
/// the error has been sent.
async fn begin_implicit<S>(batch: &mut SimpleBatch<'_, S>) -> io::Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let engine = Arc::clone(batch.engine);
    let settings = Arc::clone(batch.settings);
    let state = *batch.txn_state;
    let in_flight = batch.in_flight.clone();
    let (result, new_state) = tokio::task::spawn_blocking(move || {
        let _busy = in_flight.enter();
        begin_txn(
            engine.as_ref(),
            state,
            &settings,
            &nusadb_sql::ast::TransactionSettings::default(),
        )
    })
    .await
    .unwrap_or_else(|_join| {
        (
            Err(nusadb_sql::Error::Unsupported(
                "internal execution error".to_owned(),
            )),
            state,
        )
    });
    *batch.txn_state = new_state;
    if let Err(e) = result {
        batch
            .conn
            .write_frame(&error_response_coded(&e.to_string(), &e.code()).encode()?)
            .await?;
        return Ok(false);
    }
    Ok(true)
}

/// Commit (or roll back) the implicit transaction of a multi-statement query, with the same
/// cursor, `ON COMMIT` and `NOTIFY` bookkeeping an explicit `COMMIT` or `ROLLBACK` gets. Nothing is
/// sent for it unless the commit fails.
async fn end_implicit<S>(batch: &mut SimpleBatch<'_, S>, commit: bool) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // A session told to end commits nothing more: the transaction rolls back and the client is
    // sent the session's end.
    let commit = if commit && batch.conn.terminating() {
        batch
            .conn
            .write_frame(&error_response_coded(TERMINATED_MESSAGE, TERMINATED_CODE).encode()?)
            .await?;
        false
    } else {
        commit
    };
    let old_state = *batch.txn_state;
    let engine = Arc::clone(batch.engine);
    let settings = Arc::clone(batch.settings);
    let in_flight = batch.in_flight.clone();
    let (result, new_state) = tokio::task::spawn_blocking(move || {
        let _busy = in_flight.enter();
        if commit {
            commit_txn(engine.as_ref(), old_state, &settings, false)
        } else {
            rollback_txn(engine.as_ref(), old_state, &settings, false)
        }
    })
    .await
    .unwrap_or_else(|_join| {
        // The commit or rollback panicked, leaving the transaction in an unknown state. Roll it
        // back so it does not stay active; one that did commit refuses the rollback harmlessly.
        if let Some(txn) = old_state.open_txn() {
            let engine = Arc::clone(batch.engine);
            drop(tokio::task::spawn_blocking(move || {
                deferred::rollback(engine.as_ref(), txn)
            }));
        }
        (
            Err(nusadb_sql::Error::Unsupported(
                "internal execution error".to_owned(),
            )),
            TxnState::Auto,
        )
    });
    *batch.txn_state = new_state;
    let committed = commit && result.is_ok() && matches!(old_state, TxnState::Active { .. });
    let control = if committed {
        TxnControl::Commit
    } else {
        TxnControl::Rollback
    };
    settle_cursors_after_stmt(batch.cursors, Some(&control), true, old_state, new_state);
    settle_portals_after_stmt(batch.portals, Some(&control), true, old_state, new_state);
    let fire = on_commit_after_stmt(
        batch.on_commit,
        batch.engine.as_ref(),
        None,
        Some(&control),
        true,
        old_state,
        new_state,
    );
    fire_on_commit_actions(
        batch.engine,
        batch.database,
        &effective_user(batch.user, batch.settings),
        batch.settings,
        fire,
        batch.on_commit,
    )
    .await;
    if committed {
        batch.pending_notify.flush(batch.pid, batch.database);
    } else {
        batch.pending_notify.discard();
    }
    if let Err(e) = result {
        batch
            .conn
            .write_frame(&error_response_coded(&e.to_string(), &e.code()).encode()?)
            .await?;
    }
    Ok(())
}

/// Run one statement of a multi-statement query exactly as a single-statement simple query runs
/// it, with its cursor, `ON COMMIT` and `NOTIFY` bookkeeping. Returns whether it succeeded.
async fn run_batch_statement<S>(
    batch: &mut SimpleBatch<'_, S>,
    piece: &str,
    control: Option<TxnControl>,
) -> io::Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if let Some(stmt) = pubsub_statement(piece) {
        return handle_pubsub(
            batch.conn,
            batch.pid,
            batch.database,
            batch.txn_state.notify_phase(),
            batch.pending_notify,
            stmt,
        )
        .await;
    }
    let was_active = matches!(batch.txn_state, TxnState::Active { .. });
    let old_state = *batch.txn_state;
    let on_commit_create = detect_on_commit_create(piece, batch.temp_schema);
    let cache = std::mem::replace(batch.plan_cache, nusadb_sql::PlanCache::new());
    clear_cancel(batch.cancel, batch.group_attempt, batch.conn.terminating());
    let (ok, new_state, new_cache) = stream_query_to_conn(
        batch.conn,
        batch.engine,
        batch.cluster,
        batch.database,
        piece.to_owned(),
        &BoundParams::default(),
        batch.user.to_owned(),
        Arc::clone(batch.cancel),
        batch.statement_timeout,
        &mut *batch.txn_state,
        batch.typed,
        batch.array_elements,
        batch.notices,
        cache,
        batch.settings,
        batch.cursors,
        batch.prepared,
        false,
        batch.in_flight,
    )
    .await?;
    *batch.txn_state = new_state;
    *batch.plan_cache = new_cache;
    settle_cursors_after_stmt(batch.cursors, control.as_ref(), ok, old_state, new_state);
    settle_portals_after_stmt(batch.portals, control.as_ref(), ok, old_state, new_state);
    let fire = on_commit_after_stmt(
        batch.on_commit,
        batch.engine.as_ref(),
        on_commit_create,
        control.as_ref(),
        ok,
        old_state,
        new_state,
    );
    fire_on_commit_actions(
        batch.engine,
        batch.database,
        &effective_user(batch.user, batch.settings),
        batch.settings,
        fire,
        batch.on_commit,
    )
    .await;
    if ok {
        match control {
            Some(TxnControl::Commit) if was_active => {
                batch.pending_notify.flush(batch.pid, batch.database);
            },
            Some(
                TxnControl::Commit | TxnControl::Rollback | TxnControl::Begin | TxnControl::Prepare,
            ) => {
                batch.pending_notify.discard();
            },
            Some(TxnControl::Savepoint(name)) => batch.pending_notify.savepoint(name),
            Some(TxnControl::Release(name)) => batch.pending_notify.release(&name),
            Some(TxnControl::RollbackTo(name)) => batch.pending_notify.rollback_to(&name),
            None => {},
        }
    }
    *batch.txn_state = begin_chained(batch.engine.as_ref(), batch.settings, *batch.txn_state);
    Ok(ok)
}

/// The `CommandComplete` tag for a result (e.g. `SELECT 3`, `INSERT 1`, `CREATE TABLE`).
#[allow(
    clippy::too_many_lines,
    reason = "one arm per result, every tag spelled out where the documentation check reads them"
)]
fn command_tag(result: &ExecutionResult) -> String {
    match result {
        ExecutionResult::Rows { rows, command, .. } => match command {
            // A plain SELECT reports the row count; an INSERT/UPDATE/DELETE ... RETURNING reports the
            // affected-row count too (the same tag its non-RETURNING form would send), rather than
            // swallowing it as a bare `SELECT n`.
            RowsCommand::Select => format!("SELECT {}", rows.len()),
            RowsCommand::Insert => format!("INSERT {}", rows.len()),
            RowsCommand::Update => format!("UPDATE {}", rows.len()),
            RowsCommand::Delete => format!("DELETE {}", rows.len()),
            RowsCommand::Fetch => format!("FETCH {}", rows.len()),
        },
        ExecutionResult::Created(_) => "CREATE TABLE".to_owned(),
        ExecutionResult::Dropped => "DROP TABLE".to_owned(),
        ExecutionResult::ViewCreated => "CREATE VIEW".to_owned(),
        ExecutionResult::ViewDropped => "DROP VIEW".to_owned(),
        ExecutionResult::PolicyCreated => "CREATE POLICY".to_owned(),
        ExecutionResult::PolicyDropped => "DROP POLICY".to_owned(),
        ExecutionResult::PolicyAltered => "ALTER POLICY".to_owned(),
        ExecutionResult::TypeCreated => "CREATE TYPE".to_owned(),
        ExecutionResult::TypeDropped => "DROP TYPE".to_owned(),
        ExecutionResult::DomainCreated => "CREATE DOMAIN".to_owned(),
        ExecutionResult::DomainDropped => "DROP DOMAIN".to_owned(),
        ExecutionResult::Altered => "ALTER TABLE".to_owned(),
        ExecutionResult::Granted => "GRANT".to_owned(),
        ExecutionResult::Revoked => "REVOKE".to_owned(),
        ExecutionResult::RoleCreated => "CREATE ROLE".to_owned(),
        ExecutionResult::RoleDropped => "DROP ROLE".to_owned(),
        ExecutionResult::RoleAltered => "ALTER ROLE".to_owned(),
        ExecutionResult::RoleSet(_) => "SET".to_owned(),
        ExecutionResult::Inserted(n) => format!("INSERT {n}"),
        ExecutionResult::Updated(n) => format!("UPDATE {n}"),
        ExecutionResult::Deleted(n) => format!("DELETE {n}"),
        ExecutionResult::Truncated => "TRUNCATE TABLE".to_owned(),
        ExecutionResult::Merged(n) => format!("MERGE {n}"),
        ExecutionResult::TransactionBegun => "BEGIN".to_owned(),
        ExecutionResult::TransactionCommitted => "COMMIT".to_owned(),
        ExecutionResult::TransactionPrepared => "PREPARE TRANSACTION".to_owned(),
        ExecutionResult::PreparedCommitted => "COMMIT PREPARED".to_owned(),
        ExecutionResult::PreparedRolledBack => "ROLLBACK PREPARED".to_owned(),
        // A full ROLLBACK and a ROLLBACK TO SAVEPOINT both report the standard `ROLLBACK` tag.
        ExecutionResult::TransactionRolledBack | ExecutionResult::RolledBackToSavepoint => {
            "ROLLBACK".to_owned()
        },
        // SET TRANSACTION and SET/RESET <var> both report the standard `SET` tag.
        ExecutionResult::TransactionCharacteristicsSet | ExecutionResult::VariableSet => {
            "SET".to_owned()
        },
        ExecutionResult::SavepointCreated => "SAVEPOINT".to_owned(),
        ExecutionResult::SavepointReleased => "RELEASE".to_owned(),
        ExecutionResult::ConstraintsSet => "SET CONSTRAINTS".to_owned(),
        // The reference engine's `VACUUM` tag carries no count, regardless of how many tables ran.
        ExecutionResult::Vacuumed(_) => "VACUUM".to_owned(),
        ExecutionResult::Reindexed => "REINDEX".to_owned(),
        ExecutionResult::Clustered => "CLUSTER".to_owned(),
        ExecutionResult::CheckpointDone => "CHECKPOINT".to_owned(),
        ExecutionResult::Analyzed { .. } | ExecutionResult::AnalyzedAll { .. } => {
            "ANALYZE".to_owned()
        },
        ExecutionResult::Commented => "COMMENT".to_owned(),
        ExecutionResult::ViewAltered => "ALTER VIEW".to_owned(),
        ExecutionResult::TableLocked => "LOCK TABLE".to_owned(),
        ExecutionResult::Prepared => "PREPARE".to_owned(),
        ExecutionResult::Deallocated => "DEALLOCATE".to_owned(),
        ExecutionResult::CursorDeclared => "DECLARE CURSOR".to_owned(),
        ExecutionResult::CursorClosed => "CLOSE CURSOR".to_owned(),
        ExecutionResult::CursorMoved(count) => format!("MOVE {count}"),
        ExecutionResult::SchemaCreated => "CREATE SCHEMA".to_owned(),
        ExecutionResult::SchemaDropped => "DROP SCHEMA".to_owned(),
        ExecutionResult::DatabaseCreated => "CREATE DATABASE".to_owned(),
        ExecutionResult::DatabaseAltered => "ALTER DATABASE".to_owned(),
        ExecutionResult::DatabaseDropped => "DROP DATABASE".to_owned(),
        ExecutionResult::ExtensionCreated => "CREATE EXTENSION".to_owned(),
        ExecutionResult::SequenceCreated => "CREATE SEQUENCE".to_owned(),
        ExecutionResult::SequenceAltered => "ALTER SEQUENCE".to_owned(),
        ExecutionResult::OwnerChanged(kind) => match kind {
            OwnedKind::Table => "ALTER TABLE",
            OwnedKind::View => "ALTER VIEW",
            OwnedKind::MaterializedView => "ALTER MATERIALIZED VIEW",
            OwnedKind::Sequence => "ALTER SEQUENCE",
            OwnedKind::Function => "ALTER FUNCTION",
            OwnedKind::Procedure => "ALTER PROCEDURE",
            OwnedKind::Type => "ALTER TYPE",
            OwnedKind::Domain => "ALTER DOMAIN",
            OwnedKind::Schema => "ALTER SCHEMA",
        }
        .to_owned(),
        ExecutionResult::RelationRenamed(written) => match written {
            RenamedAs::Table => "ALTER TABLE",
            RenamedAs::View => "ALTER VIEW",
            RenamedAs::MaterializedView => "ALTER MATERIALIZED VIEW",
            RenamedAs::Sequence => "ALTER SEQUENCE",
            RenamedAs::Index => "ALTER INDEX",
        }
        .to_owned(),
        ExecutionResult::SequenceDropped => "DROP SEQUENCE".to_owned(),
        ExecutionResult::IndexCreated => "CREATE INDEX".to_owned(),
        ExecutionResult::IndexDropped => "DROP INDEX".to_owned(),
        ExecutionResult::TriggerCreated => "CREATE TRIGGER".to_owned(),
        ExecutionResult::TriggerDropped => "DROP TRIGGER".to_owned(),
        ExecutionResult::TriggerAltered => "ALTER TRIGGER".to_owned(),
        ExecutionResult::ProcedureCreated => "CREATE PROCEDURE".to_owned(),
        ExecutionResult::ProcedureDropped => "DROP PROCEDURE".to_owned(),
        ExecutionResult::ProcedureCalled => "CALL".to_owned(),
        ExecutionResult::FunctionCreated => "CREATE FUNCTION".to_owned(),
        ExecutionResult::FunctionDropped => "DROP FUNCTION".to_owned(),
        ExecutionResult::MaterializedViewCreated => "CREATE MATERIALIZED VIEW".to_owned(),
        ExecutionResult::MaterializedViewRefreshed(_) => "REFRESH MATERIALIZED VIEW".to_owned(),
        ExecutionResult::MaterializedViewDropped => "DROP MATERIALIZED VIEW".to_owned(),
    }
}

/// The format code negotiated for result column `col`. With no codes every column is
/// text; a single code applies to all columns; otherwise it is one code per column (a missing
/// entry defaults to text). Any code other than `1` (binary) is treated as text.
fn column_format(result_formats: &[u16], col: usize) -> u16 {
    match result_formats {
        [] => 0,
        [only] => *only,
        many => many.get(col).copied().unwrap_or(0),
    }
}

/// Encode one field in the negotiated format: binary (`1`) via [`encode_binary`], otherwise the
/// text rendering.
fn encode_field(value: Value, format: u16) -> Option<Vec<u8>> {
    if format == 1 {
        crate::encode_binary(&value)
    } else {
        value_to_field(value)
    }
}

/// Render a SQL value as the wire's text-format field bytes (`None` = NULL).
fn value_to_field(value: Value) -> Option<Vec<u8>> {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(if b {
            b"true".to_vec()
        } else {
            b"false".to_vec()
        }),
        Value::Int(i) => Some(i.to_string().into_bytes()),
        // The canonical float rendering (shortest round-trip, `1e+20`-style exponent form,
        // `Infinity`/`NaN`) — Rust's own `to_string` would write `inf` and never use an exponent.
        Value::Float(f) => Some(nusadb_sql::display::format_float(f).into_bytes()),
        // Full-text values render as their stored canonical text, like plain text.
        Value::Text(s) | Value::Tsvector(s) | Value::Tsquery(s) | Value::Xml(s) => {
            Some(s.into_bytes())
        },
        // An enum renders as its label text.
        Value::Enum { label, .. } => Some(label.into_bytes()),
        // JSON is sent in the spaced display form (`{"a": 1}`), matching standard jsonb text output.
        Value::Json(s) => Some(nusadb_sql::json::display_form(&s).into_bytes()),
        // A `json` value is sent as the text it was given.
        Value::JsonText(s) => Some(s.into_bytes()),
        // Temporal + UUID render in their canonical text form.
        Value::Date(d) => Some(nusadb_sql::temporal::format_date(d).into_bytes()),
        Value::Time(t) => Some(nusadb_sql::temporal::format_time(t).into_bytes()),
        Value::Timestamp(t) => Some(nusadb_sql::temporal::format_timestamp(t).into_bytes()),
        // An instant renders on the session-local wall clock, with the session zone's offset
        // (`+00` under the default UTC). The pinned zone belongs to this statement: encoding runs
        // on the same blocking task that executed it.
        Value::TimestampTz(t) => Some(
            nusadb_sql::temporal::format_timestamptz_at(t, nusadb_sql::statement_tz_offset_secs())
                .into_bytes(),
        ),
        Value::TimeTz(t) => Some(nusadb_sql::temporal::format_timetz(t).into_bytes()),
        Value::Uuid(u) => Some(nusadb_sql::temporal::format_uuid(&u).into_bytes()),
        Value::Macaddr(m) => Some(nusadb_sql::macaddr::format(m).into_bytes()),
        Value::Geometry(ref g) => Some(nusadb_sql::geometry::format(g).into_bytes()),
        Value::Macaddr8(m) => Some(nusadb_sql::macaddr8::format(m).into_bytes()),
        Value::Inet(a) => Some(a.format().into_bytes()),
        Value::Bit(ref b) => Some(nusadb_sql::bit::format(b).into_bytes()),
        Value::Range(ref r) => Some(r.format().into_bytes()),
        Value::Numeric(d) => Some(d.format().into_bytes()),
        Value::Interval(iv) => Some(iv.format().into_bytes()),
        Value::Array(ref items) => Some(nusadb_sql::display::array_text(items).into_bytes()),
        Value::Vector(ref v) => Some(nusadb_sql::vector::format(v).into_bytes()),
        // BYTEA renders in the canonical `\x<hex>` text form.
        Value::Bytes(ref b) => Some(nusadb_sql::display::bytea_hex(b).into_bytes()),
    }
}

fn command_complete(tag: &str) -> BackendMessage {
    BackendMessage::CommandComplete {
        tag: tag.to_owned(),
    }
}

/// A failed statement as its client is told it: the message and the SQLSTATE. The code is owned
/// when it is one a NusaScript `RAISE` named, which is not known for the life of the program.
type Failure = (String, Cow<'static, str>);

fn error_response(message: &str) -> BackendMessage {
    // The internal-error class. Use `error_response_coded` for an error whose SQLSTATE the engine
    // classifies (e.g. a serialization conflict → 40001).
    error_response_coded(message, INTERNAL_ERROR)
}

/// An `ErrorResponse` carrying an explicit SQLSTATE class code. A serialization
/// conflict (`40001`) / deadlock (`40P01`) reaches client retry middleware as a *retryable* error
/// rather than the opaque `XX000`.
fn error_response_coded(message: &str, code: &str) -> BackendMessage {
    BackendMessage::Error {
        code: code.to_owned(),
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::*;

    /// A statement clears a cancel request that came while nothing ran, except while a pipeline
    /// group runs again: a request that came between the statements of that run is meant for the
    /// group, and must still stop the statement that runs next.
    #[test]
    fn a_cancel_is_kept_while_a_group_runs_again() {
        let token: nusadb_sql::cancel::CancelToken = Arc::new(AtomicBool::new(true));
        clear_cancel(&token, 1, false);
        assert!(token.load(Ordering::Relaxed));
        clear_cancel(&token, 0, false);
        assert!(!token.load(Ordering::Relaxed));
        // A session told to end keeps the flag set, so a terminate that landed before the
        // statement started is not wiped.
        clear_cancel(&token, 0, true);
        assert!(token.load(Ordering::Relaxed));
    }

    /// Replies sent to the client cannot be taken back: once the queue was transmitted, the
    /// replies queued before it are no longer in hand, however much is queued after.
    #[tokio::test]
    async fn replies_sent_since_a_mark_are_not_in_hand() {
        let (client, _peer) = tokio::io::duplex(64 * 1024);
        let mut conn = Connection::new(client);
        let done = command_complete("SELECT 1").encode().unwrap();
        conn.write_frame(&done).await.unwrap();
        let mark = conn.output_mark();
        conn.write_frame(&done).await.unwrap();
        assert!(conn.output_in_hand(mark));
        assert!(conn.first_error_since(mark).is_none());
        conn.flush_now().await.unwrap();
        for _ in 0..4 {
            conn.write_frame(&error_response_coded("conflict", "40001").encode().unwrap())
                .await
                .unwrap();
        }
        assert!(!conn.output_in_hand(mark));
        assert!(conn.first_error_since(mark).is_none());
        assert!(!conn.replay(mark, &[]));
    }

    /// The reply put in place of a group's error keeps the replies around it.
    #[tokio::test]
    async fn an_error_reply_since_a_mark_can_be_replaced() {
        let (client, _peer) = tokio::io::duplex(64 * 1024);
        let mut conn = Connection::new(client);
        let done = command_complete("INSERT 0 1").encode().unwrap();
        conn.write_frame(&done).await.unwrap();
        let mark = conn.output_mark();
        conn.write_frame(&done).await.unwrap();
        conn.write_frame(&error_response_coded("conflict", "40001").encode().unwrap())
            .await
            .unwrap();
        let cancelled = error_response_coded("statement cancelled", "57014")
            .encode()
            .unwrap();
        conn.replace_error_since(mark, &cancelled);
        assert_eq!(conn.first_error_since(mark).as_deref(), Some("57014"));
        let mut expected = BytesMut::new();
        done.encode(&mut expected);
        done.encode(&mut expected);
        cancelled.encode(&mut expected);
        assert_eq!(conn.out, expected);
    }

    /// The guard the streaming auto-commit retry asks before every re-attempt.
    ///
    /// A statement may only be run again while everything it produced can still be taken back.
    /// Buffered output can; anything handed to the channel is on its way to the client and cannot,
    /// so a re-run would deliver those rows twice. Getting this backwards would corrupt results
    /// rather than merely slow them, which is why it is pinned here and not left to the one caller.
    #[test]
    fn output_is_recallable_only_until_a_chunk_is_sent() {
        let mut sink = ChannelSink {
            buf: vec![BackendMessage::CommandComplete { tag: "X".into() }],
            tx: SinkTx::Inline,
            typed: false,
            array_elements: false,
            meta: false,
            flushed: false,
        };
        assert!(sink.reset_if_unsent(), "nothing has been sent yet");
        assert!(sink.buf.is_empty(), "a reset must discard what it recalled");

        // Once a chunk has gone out, no re-attempt is permitted — regardless of what is buffered.
        sink.flushed = true;
        sink.buf
            .push(BackendMessage::CommandComplete { tag: "Y".into() });
        assert!(!sink.reset_if_unsent(), "sent output cannot be unsaid");
        assert_eq!(
            sink.buf.len(),
            1,
            "a refused reset must leave the buffer alone"
        );
    }

    /// Sending a chunk is what makes output unrecallable, so `send` must be the thing that records
    /// it — not the test above, which sets the flag by hand and would still pass if `send` stopped
    /// setting it. Deleting that one assignment silently turns the retry into duplicate-row
    /// delivery, so the assignment is pinned here, at the only place that performs it.
    /// Not a `#[tokio::test]`: `send` uses `blocking_send`, which panics inside a runtime — the very
    /// reason an inline statement must not reach this path. A plain thread is also where the real
    /// producer runs.
    #[test]
    fn filling_a_chunk_marks_the_output_as_sent() {
        let (tx, mut rx) = mpsc::channel::<Vec<BackendMessage>>(ROW_STREAM_CHANNEL_CAP);
        let mut sink = ChannelSink {
            buf: Vec::with_capacity(SINK_CHUNK),
            tx: SinkTx::Pool(tx),
            typed: false,
            array_elements: false,
            meta: false,
            flushed: false,
        };

        // One short of a chunk: still entirely in hand, so a retry is still permitted.
        for _ in 0..SINK_CHUNK - 1 {
            sink.send(BackendMessage::CommandComplete { tag: "row".into() })
                .expect("the receiver is alive");
        }
        assert!(
            !sink.flushed,
            "a partial chunk has not left this process yet"
        );

        // The message that completes the chunk is the one that puts it on the wire.
        sink.send(BackendMessage::CommandComplete { tag: "row".into() })
            .expect("the receiver is alive");
        assert!(sink.flushed, "a flushed chunk must be recorded as sent");
        assert!(
            !sink.reset_if_unsent(),
            "once a chunk is sent the statement can no longer be retried"
        );
        assert_eq!(
            rx.try_recv().map(|chunk| chunk.len()),
            Ok(SINK_CHUNK),
            "the chunk really was handed to the channel"
        );
    }

    /// A materialized view's DDL reports its own command tag, not the backing table's `CREATE
    /// TABLE` / a plain `UPDATE n` (bug-report regression).
    #[test]
    fn materialized_view_command_tags() {
        assert_eq!(
            command_tag(&ExecutionResult::MaterializedViewCreated),
            "CREATE MATERIALIZED VIEW"
        );
        assert_eq!(
            command_tag(&ExecutionResult::MaterializedViewRefreshed(7)),
            "REFRESH MATERIALIZED VIEW"
        );
    }

    fn settings_with(entries: &[(&str, &str)]) -> std::sync::Mutex<HashMap<String, String>> {
        std::sync::Mutex::new(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        )
    }

    /// A client sets parameters over this path rather than through `Session`, so the recognition
    /// check has to bite here too: an unknown parameter stored on a real connection would never be
    /// honoured, and would look like it had been. The two paths share one check, so they cannot
    /// disagree about which parameters exist.
    /// Forging connection state via `SET` must be refused: the assumed role is written only by
    /// the executor-authorized `SET ROLE` path, and the NUL-prefixed reserved keys only by the
    /// server.
    #[test]
    fn set_over_the_wire_rejects_the_reserved_connection_keys() {
        let settings = settings_with(&[]);
        for name in [
            "nusadb.assumed_role",
            "NusaDB.Assumed_Role",
            "\u{0}conn_database",
        ] {
            let err = apply_set_variable(
                &settings,
                nusadb_sql::ast::SetVariable {
                    name: (*name).to_owned(),
                    value: Some("root".to_owned()),
                    local: false,
                },
                false,
            )
            .expect_err("a reserved connection key must be refused");
            match err {
                nusadb_sql::Error::Coded { sqlstate, .. } => assert_eq!(sqlstate, "55P02"),
                other => panic!("expected 55P02 for {name}, got {other:?}"),
            }
        }
        assert!(settings.lock().expect("settings").is_empty());
    }

    /// The transaction-scoped parameter model over the wire: `SET LOCAL` reverts at transaction
    /// end, a plain `SET` survives `COMMIT` but not `ROLLBACK`, and a later session-scoped `SET`
    /// beats an earlier `SET LOCAL` at commit.
    #[test]
    fn set_local_reverts_at_transaction_end_over_the_wire() {
        let settings = settings_with(&[("timezone", "UTC")]);
        let set = |value: &str, local: bool, in_txn: bool| {
            apply_set_variable(
                &settings,
                nusadb_sql::ast::SetVariable {
                    name: "timezone".to_owned(),
                    value: Some(value.to_owned()),
                    local,
                },
                in_txn,
            )
            .expect("SET timezone");
        };
        let shown = || {
            settings
                .lock()
                .expect("settings")
                .get("timezone")
                .cloned()
                .expect("timezone present")
        };
        // SET LOCAL: visible inside the block, gone after COMMIT.
        set("+07", true, true);
        assert_eq!(shown(), "<+07>-07");
        end_txn_gucs(&settings, true);
        assert_eq!(shown(), "UTC");
        // Plain SET: survives COMMIT…
        set("+03", false, true);
        end_txn_gucs(&settings, true);
        assert_eq!(shown(), "<+03>-03");
        // …but a ROLLBACK undoes it.
        set("+05", false, true);
        end_txn_gucs(&settings, false);
        assert_eq!(shown(), "<+03>-03");
        // A later session-scoped SET beats an earlier SET LOCAL at commit.
        set("+07", true, true);
        set("+09", false, true);
        assert_eq!(shown(), "<+09>-09");
        end_txn_gucs(&settings, true);
        assert_eq!(shown(), "<+09>-09");
        // SET LOCAL outside a transaction block has no effect.
        set("+11", true, false);
        assert_eq!(shown(), "<+09>-09");
        // No transaction-state keys leak past transaction end.
        assert!(
            settings
                .lock()
                .expect("settings")
                .keys()
                .all(|k| !k.starts_with('\u{0}'))
        );
    }

    #[test]
    fn set_over_the_wire_rejects_a_parameter_the_engine_does_not_read() {
        let settings = settings_with(&[]);
        let set = |name: &str, value: Option<&str>| {
            apply_set_variable(
                &settings,
                nusadb_sql::ast::SetVariable {
                    name: name.to_owned(),
                    value: value.map(ToOwned::to_owned),
                    local: false,
                },
                false,
            )
        };
        let code = |name: &str, value: Option<&str>| match set(name, value) {
            Err(nusadb_sql::Error::Coded { sqlstate, .. }) => sqlstate,
            other => panic!("expected a coded error for {name}, got {other:?}"),
        };
        // The reported trap: a near-miss of `hnsw_ef_search`, which the engine really does read.
        assert_eq!(code("ef_search", Some("100")), "42704");
        assert_eq!(code("totally_bogus_param", Some("1")), "42704");
        assert_eq!(code("tenant", Some("acme")), "42704");
        assert_eq!(code("server_version", Some("1")), "55P02");
        // An application's own parameter carries a class prefix, and is stored.
        set("myapp.tenant", Some("acme")).expect("a dotted parameter is accepted");
        assert_eq!(
            settings.lock().expect("settings").get("myapp.tenant"),
            Some(&"acme".to_owned())
        );
        // Parameters the engine reads are still settable, in any case, and still value-checked.
        set("hnsw_ef_search", Some("100")).expect("a parameter the engine reads is accepted");
        set("TimeZone", Some("UTC")).expect("a parameter name is case-insensitive");
        assert_eq!(code("work_mem", Some("banana")), "22023");
        // A reset of an unknown parameter is refused for the same reason a set of one is.
        assert_eq!(code("ef_search", None), "42704");
        // `RESET ALL` names no parameter — it clears the ones this connection set, and must not be
        // mistaken for a parameter called "all".
        set("all", None).expect("RESET ALL is accepted");
        assert!(
            settings.lock().expect("settings").is_empty(),
            "RESET ALL must clear the parameters the connection set"
        );
        // A quoted name keeps its case through the parser, so the stored key is folded to the one
        // the engine reads.
        set("HNSW_EF_SEARCH", Some("64")).expect("a quoted parameter name is accepted");
        assert_eq!(
            settings.lock().expect("settings").get("hnsw_ef_search"),
            Some(&"64".to_owned())
        );
    }

    /// A session `SET statement_timeout` must win over the server default, `0` must disable the
    /// timeout, and an absent (or, defensively, unparseable) value must fall back to the default.
    #[test]
    fn session_statement_timeout_overrides_the_server_default() {
        let default = Some(Duration::from_secs(30));
        // Session value wins — both shorter and longer than the default.
        for (value, expect) in [
            ("100", Some(Duration::from_millis(100))),
            ("100ms", Some(Duration::from_millis(100))),
            ("5min", Some(Duration::from_mins(5))),
            // 0 = the session opts out of any timeout, even when the server has one.
            ("0", None),
        ] {
            assert_eq!(
                effective_statement_timeout(
                    &settings_with(&[("statement_timeout", value)]),
                    default
                ),
                expect,
                "session statement_timeout = {value:?}"
            );
        }
        // No session value → the server default applies.
        assert_eq!(
            effective_statement_timeout(&settings_with(&[]), default),
            default
        );
        assert_eq!(effective_statement_timeout(&settings_with(&[]), None), None);
        // Defensive: an unparseable stored value (SET-time validation normally rejects it) falls
        // back to the server default rather than silently disabling the timeout.
        assert_eq!(
            effective_statement_timeout(
                &settings_with(&[("statement_timeout", "banana")]),
                default
            ),
            default
        );
    }
}

/// Fault injection for the connection teardown tests. A statement whose text carries one of the
/// markers panics at a fixed point, so a test can drive a panic down each path without relying on
/// a real bug. Compiled into this crate's unit-test build only: a normal build has none of it.
#[cfg(test)]
mod fault {
    use std::sync::Mutex;

    /// A statement carrying this marker panics right after it executes and before its transaction
    /// commits, so any row locks it took are held at the moment of the panic.
    pub(super) const PANIC_AFTER_EXECUTE: &str = "nusadb_fault_after_execute";
    /// A simple query carrying this marker panics in the connection task itself, outside any
    /// statement, which ends the task.
    pub(super) const PANIC_IN_TASK: &str = "nusadb_fault_in_task";

    /// The text of every statement that panicked on the reactor-inline path, so a test can show
    /// its panic took that path rather than the blocking pool.
    pub(super) static INLINE_PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(super) fn after_execute(sql: &str, inline: bool) {
        if sql.contains(PANIC_AFTER_EXECUTE) {
            if inline && let Ok(mut seen) = INLINE_PANICS.lock() {
                seen.push(sql.to_owned());
            }
            panic!("injected fault after executing: {sql}");
        }
    }

    /// A request carrying this marker is told to end the moment the server has read it, before
    /// its statement starts, as a `nusadb_terminate_session` landing right then would.
    pub(super) const TERMINATE_ON_READ: &str = "nusadb_fault_terminate_on_read";

    pub(super) fn terminate_on_read(sql: &str, hook: &nusadb_sql::sessions::TerminateHook) {
        if sql.contains(TERMINATE_ON_READ) {
            hook.terminate(true);
        }
    }

    pub(super) fn in_task(sql: &str) {
        assert!(
            !sql.contains(PANIC_IN_TASK),
            "injected fault in the connection task: {sql}"
        );
    }

    /// Whether `sql` panicked on the reactor-inline path.
    pub(super) fn panicked_inline(sql: &str) -> bool {
        INLINE_PANICS
            .lock()
            .is_ok_and(|seen| seen.iter().any(|s| s == sql))
    }
}

/// What a session leaves behind when its connection ends in a panic: the open transaction, its row
/// locks, its advisory locks and its temporary schema must all go, and a prepared transaction must
/// stay. Driven through the test-only faults in [`fault`].
#[cfg(test)]
mod teardown_tests {
    use super::*;
    use nusadb_btree::BtreeEngine;
    use tokio::io::DuplexStream;

    type Client = Connection<DuplexStream>;

    /// How long a test waits for a teardown that runs on another thread to take effect.
    const SETTLE: Duration = Duration::from_secs(3);

    async fn send(conn: &mut Client, msg: FrontendMessage) {
        conn.write_frame(&msg.encode().unwrap()).await.unwrap();
        conn.flush_now().await.unwrap();
    }

    /// The next backend message, or `None` once the server closed the connection.
    async fn next(conn: &mut Client) -> Option<BackendMessage> {
        let frame = conn.read_frame().await.ok().flatten()?;
        Some(BackendMessage::decode(&frame).unwrap())
    }

    async fn connect(engine: &Arc<dyn StorageEngine>) -> Client {
        let (client, server) = tokio::io::duplex(64 * 1024);
        drop(tokio::spawn(handle_client(server, Arc::clone(engine))));
        let mut conn = Connection::new(client);
        send(
            &mut conn,
            FrontendMessage::Startup {
                major: 1,
                minor: 0,
                user: "u".to_owned(),
                database: String::new(),
            },
        )
        .await;
        while !matches!(
            next(&mut conn).await,
            Some(BackendMessage::ReadyForQuery(_))
        ) {}
        conn
    }

    /// One statement's result as a client sees it.
    #[derive(Debug, PartialEq, Eq)]
    enum Reply {
        /// The command tag, the first column of each row, and the status that followed.
        Done(String, Vec<String>, TxnStatus),
        /// The SQLSTATE, and the status that followed.
        Failed(String, TxnStatus),
        /// The server closed the connection.
        Closed,
    }

    impl Reply {
        fn code(&self) -> Option<&str> {
            match self {
                Self::Failed(code, _) => Some(code),
                _ => None,
            }
        }

        fn is_ok(&self) -> bool {
            matches!(self, Self::Done(..))
        }
    }

    /// Read replies up to the next `ReadyForQuery`.
    async fn reply(conn: &mut Client) -> Reply {
        let mut tag = None;
        let mut code = None;
        let mut rows = Vec::new();
        loop {
            match next(conn).await {
                None => return Reply::Closed,
                Some(BackendMessage::CommandComplete { tag: t }) => tag = Some(t),
                Some(BackendMessage::Error { code: c, .. }) => code = Some(c),
                Some(BackendMessage::DataRow { values }) => rows.push(
                    values
                        .first()
                        .cloned()
                        .flatten()
                        .map(|v| String::from_utf8(v).unwrap())
                        .unwrap_or_default(),
                ),
                Some(BackendMessage::ReadyForQuery(status)) => {
                    return code.map_or_else(
                        || Reply::Done(tag.unwrap_or_default(), rows, status),
                        |code| Reply::Failed(code, status),
                    );
                },
                Some(_) => {},
            }
        }
    }

    async fn run(conn: &mut Client, sql: &str) -> Reply {
        send(
            conn,
            FrontendMessage::Query {
                sql: sql.to_owned(),
            },
        )
        .await;
        reply(conn).await
    }

    /// Run `sql` until it succeeds or [`SETTLE`] passes, returning the last reply.
    async fn eventually(conn: &mut Client, sql: &str) -> Reply {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let reply = run(conn, sql).await;
            if reply.is_ok() || tokio::time::Instant::now() >= deadline {
                return reply;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Run `sql` until it replies `expected` or [`SETTLE`] passes, returning the last reply. The
    /// teardown releases the row lock first and the advisory locks last, so a check of a later
    /// step must wait for it too.
    async fn eventually_eq(conn: &mut Client, sql: &str, expected: &Reply) -> Reply {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let reply = run(conn, sql).await;
            if reply == *expected || tokio::time::Instant::now() >= deadline {
                return reply;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn engine_with_row() -> (Arc<dyn StorageEngine>, Client) {
        let engine: Arc<dyn StorageEngine> = Arc::new(BtreeEngine::new());
        let mut setup = connect(&engine).await;
        assert!(
            run(&mut setup, "CREATE TABLE t (id INT PRIMARY KEY, n INT)")
                .await
                .is_ok()
        );
        assert!(run(&mut setup, "INSERT INTO t VALUES (1, 0)").await.is_ok());
        (engine, setup)
    }

    /// Open a block on `a` that holds the row lock on `t` row 1, and show `b` is shut out by it.
    async fn hold_row_lock(a: &mut Client, b: &mut Client) {
        assert!(run(a, "BEGIN").await.is_ok());
        assert!(run(a, "UPDATE t SET n = 5 WHERE id = 1").await.is_ok());
        assert_eq!(
            run(b, "UPDATE t SET n = 6 WHERE id = 1").await.code(),
            Some("40001"),
            "the open block holds the row"
        );
    }

    /// A terminate that lands right after the server read a request, before its statement starts,
    /// stops the statement: nothing it would write is committed, the client reads `57P01` and the
    /// connection closes. Simple query, a statement batch, and an extended-query `Execute`.
    #[tokio::test]
    async fn a_terminate_landing_as_a_statement_starts_commits_nothing() {
        let (engine, mut admin) = engine_with_row().await;
        let marker = fault::TERMINATE_ON_READ;
        let mut a = connect(&engine).await;
        let single = format!("INSERT INTO t VALUES (2, 0) /* {marker} */");
        assert_eq!(run(&mut a, &single).await, Reply::Closed);
        let mut b = connect(&engine).await;
        let batch =
            format!("INSERT INTO t VALUES (3, 0); INSERT INTO t VALUES (4, 0) /* {marker} */");
        assert_eq!(run(&mut b, &batch).await, Reply::Closed);
        let mut c = connect(&engine).await;
        for msg in [
            FrontendMessage::Parse {
                name: String::new(),
                sql: format!("INSERT INTO t VALUES (5, 0) /* {marker} */"),
                param_types: Vec::new(),
            },
            FrontendMessage::Bind {
                portal: String::new(),
                statement: String::new(),
                params: Vec::new(),
                result_formats: Vec::new(),
            },
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows: 0,
            },
            FrontendMessage::Sync,
        ] {
            send(&mut c, msg).await;
        }
        assert_eq!(reply(&mut c).await, Reply::Closed);
        assert_eq!(
            eventually_eq(
                &mut admin,
                "SELECT count(*) FROM t",
                &Reply::Done("SELECT 1".to_owned(), vec!["1".to_owned()], TxnStatus::Idle)
            )
            .await,
            Reply::Done("SELECT 1".to_owned(), vec!["1".to_owned()], TxnStatus::Idle)
        );
    }

    /// Send one extended-query statement (`Parse`, `Bind`, `Execute`, `Sync`) and read the reply.
    async fn extended(
        c: &mut Client,
        sql: String,
        max_rows: u32,
        result_formats: Vec<u16>,
    ) -> Reply {
        for msg in [
            FrontendMessage::Parse {
                name: String::new(),
                sql,
                param_types: Vec::new(),
            },
            FrontendMessage::Bind {
                portal: String::new(),
                statement: String::new(),
                params: Vec::new(),
                result_formats,
            },
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows,
            },
            FrontendMessage::Sync,
        ] {
            send(c, msg).await;
        }
        reply(c).await
    }

    /// The buffered `Execute` path (a row limit, or a binary result) does not start a statement
    /// once the session is told to end either: a `COMMIT` of an open block and an autocommit DDL
    /// sent that way commit nothing.
    #[tokio::test]
    async fn a_terminate_landing_before_a_buffered_execute_commits_nothing() {
        let (engine, mut admin) = engine_with_row().await;
        let marker = fault::TERMINATE_ON_READ;
        let mut c = connect(&engine).await;
        assert!(run(&mut c, "BEGIN").await.is_ok());
        assert!(run(&mut c, "INSERT INTO t VALUES (6, 0)").await.is_ok());
        let commit = format!("COMMIT /* {marker} */");
        assert_eq!(extended(&mut c, commit, 1, Vec::new()).await, Reply::Closed);
        let mut d = connect(&engine).await;
        assert!(run(&mut d, "BEGIN").await.is_ok());
        assert!(run(&mut d, "INSERT INTO t VALUES (7, 0)").await.is_ok());
        let binary = format!("COMMIT /* {marker} binary */");
        assert_eq!(extended(&mut d, binary, 0, vec![1]).await, Reply::Closed);
        let mut e = connect(&engine).await;
        let ddl = format!("CREATE TABLE u (a INT) /* {marker} */");
        assert_eq!(extended(&mut e, ddl, 1, Vec::new()).await, Reply::Closed);
        assert_eq!(
            eventually_eq(
                &mut admin,
                "SELECT count(*) FROM t",
                &Reply::Done("SELECT 1".to_owned(), vec!["1".to_owned()], TxnStatus::Idle)
            )
            .await,
            Reply::Done("SELECT 1".to_owned(), vec!["1".to_owned()], TxnStatus::Idle)
        );
        assert_eq!(
            run(&mut admin, "SELECT count(*) FROM u").await.code(),
            Some("42P01"),
            "the DDL sent after the terminate ran"
        );
    }

    /// A `NOTIFY` read after the session is told to end is not sent to listeners.
    #[tokio::test]
    async fn a_notify_read_after_a_terminate_is_not_delivered() {
        let (engine, _admin) = engine_with_row().await;
        let marker = fault::TERMINATE_ON_READ;
        let mut listener = connect(&engine).await;
        assert!(run(&mut listener, "LISTEN ch").await.is_ok());
        let mut c = connect(&engine).await;
        let notify = format!("NOTIFY ch /* {marker} */");
        assert_eq!(run(&mut c, &notify).await, Reply::Closed);
        tokio::time::sleep(Duration::from_millis(200)).await;
        send(
            &mut listener,
            FrontendMessage::Query {
                sql: "SELECT 1".to_owned(),
            },
        )
        .await;
        let mut delivered = false;
        loop {
            match next(&mut listener).await {
                Some(BackendMessage::NotificationResponse { .. }) => delivered = true,
                Some(BackendMessage::ReadyForQuery(_)) | None => break,
                Some(_) => {},
            }
        }
        assert!(
            !delivered,
            "the NOTIFY sent after the terminate was delivered"
        );
    }

    /// The reported leak. A panic in a statement that runs on the reactor, inside a block that
    /// holds a row lock, must not leave that lock held once the session is gone.
    #[tokio::test]
    async fn an_inline_panic_does_not_leak_the_open_block() {
        let (engine, mut b) = engine_with_row().await;
        let mut a = connect(&engine).await;
        hold_row_lock(&mut a, &mut b).await;

        let sql = format!("SELECT 1 AS {} /* leak */", fault::PANIC_AFTER_EXECUTE);
        let _ = run(&mut a, &sql).await;
        assert!(
            fault::panicked_inline(&sql),
            "the panic took the inline path"
        );
        drop(a);

        assert!(
            eventually(&mut b, "UPDATE t SET n = 6 WHERE id = 1")
                .await
                .is_ok(),
            "the row lock of the panicked session is still held"
        );
    }

    /// The same panic, seen from the session that hit it: the statement fails with `XX000`, the
    /// connection stays up, the block is aborted (`25P02`) and holds its locks until `ROLLBACK`,
    /// as after any other failed statement in a block.
    #[tokio::test]
    async fn an_inline_panic_fails_the_statement_and_aborts_the_block() {
        let (engine, mut b) = engine_with_row().await;
        let mut a = connect(&engine).await;
        hold_row_lock(&mut a, &mut b).await;

        let from_less = format!("SELECT 1 AS {} /* block */", fault::PANIC_AFTER_EXECUTE);
        assert_eq!(
            run(&mut a, &from_less).await,
            Reply::Failed(INTERNAL_ERROR.to_owned(), TxnStatus::Failed)
        );
        assert!(fault::panicked_inline(&from_less));
        assert_eq!(
            run(&mut a, "SELECT 1").await,
            Reply::Failed("25P02".to_owned(), TxnStatus::Failed)
        );
        assert_eq!(
            run(&mut b, "UPDATE t SET n = 6 WHERE id = 1").await.code(),
            Some("40001"),
            "an aborted block keeps its locks until it ends"
        );
        assert_eq!(
            run(&mut a, "ROLLBACK").await,
            Reply::Done("ROLLBACK".to_owned(), Vec::new(), TxnStatus::Idle)
        );
        assert!(run(&mut b, "UPDATE t SET n = 6 WHERE id = 1").await.is_ok());

        // A point lookup on the inline path, outside a block: its own transaction is rolled back
        // and the connection carries on.
        let point_get = format!(
            "SELECT n AS {} FROM t WHERE id = 1 /* auto */",
            fault::PANIC_AFTER_EXECUTE
        );
        assert_eq!(
            run(&mut a, &point_get).await,
            Reply::Failed(INTERNAL_ERROR.to_owned(), TxnStatus::Idle)
        );
        assert!(fault::panicked_inline(&point_get));
        assert_eq!(
            run(&mut a, "SELECT n FROM t WHERE id = 1").await,
            Reply::Done("SELECT 1".to_owned(), vec!["6".to_owned()], TxnStatus::Idle)
        );
    }

    /// The extended protocol reaches the inline path too: the failing `Execute` reports `XX000`,
    /// the pipeline resumes at `Sync`, and the block is left aborted for the client to end.
    #[tokio::test]
    async fn an_inline_panic_under_the_extended_protocol_aborts_the_block() {
        let (engine, mut b) = engine_with_row().await;
        let mut a = connect(&engine).await;
        hold_row_lock(&mut a, &mut b).await;

        let sql = format!(
            "SELECT n AS {} FROM t WHERE id = $1 /* extended */",
            fault::PANIC_AFTER_EXECUTE
        );
        for msg in [
            FrontendMessage::Parse {
                name: String::new(),
                sql: sql.clone(),
                param_types: Vec::new(),
            },
            FrontendMessage::Bind {
                portal: String::new(),
                statement: String::new(),
                params: vec![Some(b"1".to_vec())],
                result_formats: Vec::new(),
            },
            FrontendMessage::Execute {
                portal: String::new(),
                max_rows: 0,
            },
            FrontendMessage::Sync,
        ] {
            send(&mut a, msg).await;
        }
        assert_eq!(
            reply(&mut a).await,
            Reply::Failed(INTERNAL_ERROR.to_owned(), TxnStatus::Failed)
        );
        assert!(run(&mut a, "ROLLBACK").await.is_ok());
        assert!(run(&mut b, "UPDATE t SET n = 6 WHERE id = 1").await.is_ok());
    }

    /// A panic after an auto-commit write executed, on the blocking pool: the statement's own
    /// transaction is rolled back, so its row lock and its change are both gone.
    #[tokio::test]
    async fn a_panic_in_an_autocommit_write_rolls_its_transaction_back() {
        let (engine, mut b) = engine_with_row().await;
        let mut a = connect(&engine).await;

        let sql = format!(
            "UPDATE t SET n = 7 WHERE id = 1 /* {} */",
            fault::PANIC_AFTER_EXECUTE
        );
        assert_eq!(
            run(&mut a, &sql).await,
            Reply::Failed(INTERNAL_ERROR.to_owned(), TxnStatus::Idle)
        );
        assert!(!fault::panicked_inline(&sql), "a write runs on the pool");
        assert!(
            eventually(&mut b, "UPDATE t SET n = 6 WHERE id = 1")
                .await
                .is_ok(),
            "the panicked statement's row lock is still held"
        );
        assert_eq!(
            run(&mut a, "SELECT n FROM t WHERE id = 1").await,
            Reply::Done("SELECT 1".to_owned(), vec!["6".to_owned()], TxnStatus::Idle)
        );
    }

    /// A panic after a write executed inside a block, on the blocking pool: the block is aborted,
    /// so a following `COMMIT` rolls back instead of committing half a statement.
    #[tokio::test]
    async fn a_panic_on_the_pool_inside_a_block_aborts_the_block() {
        let (engine, mut b) = engine_with_row().await;
        let mut a = connect(&engine).await;
        assert!(run(&mut a, "BEGIN").await.is_ok());

        let sql = format!(
            "UPDATE t SET n = 7 WHERE id = 1 /* {} block */",
            fault::PANIC_AFTER_EXECUTE
        );
        assert_eq!(
            run(&mut a, &sql).await,
            Reply::Failed(INTERNAL_ERROR.to_owned(), TxnStatus::Failed)
        );
        assert!(!fault::panicked_inline(&sql), "a write runs on the pool");
        assert_eq!(
            run(&mut a, "COMMIT").await,
            Reply::Done("ROLLBACK".to_owned(), Vec::new(), TxnStatus::Idle)
        );
        assert_eq!(
            run(&mut b, "SELECT n FROM t WHERE id = 1").await,
            Reply::Done("SELECT 1".to_owned(), vec!["0".to_owned()], TxnStatus::Idle)
        );
    }

    /// A panic that ends the connection task itself, outside any statement. Every piece of
    /// session state goes with it: the block and its row lock, the session's advisory lock and
    /// its temporary schema.
    #[tokio::test]
    async fn a_panic_that_ends_the_task_releases_every_session_resource() {
        let (engine, mut b) = engine_with_row().await;
        let mut a = connect(&engine).await;
        assert!(
            run(&mut a, "CREATE TEMP TABLE scratch (x INT)")
                .await
                .is_ok()
        );
        assert_eq!(
            run(&mut a, "SELECT nusadb_try_advisory_lock(42)").await,
            Reply::Done(
                "SELECT 1".to_owned(),
                vec!["true".to_owned()],
                TxnStatus::Idle
            )
        );
        hold_row_lock(&mut a, &mut b).await;
        assert!(run(&mut a, "INSERT INTO scratch VALUES (1)").await.is_ok());
        // Another session does not see the temporary schema, so it is looked for in the engine.
        let temp_schemas = || {
            engine
                .list_schemas()
                .unwrap()
                .into_iter()
                .filter(|(_, name)| name.starts_with("nusadb_temp_"))
                .count()
        };
        assert_eq!(temp_schemas(), 1);

        let task_panic = format!("SELECT 1 AS {}", fault::PANIC_IN_TASK);
        assert_eq!(run(&mut a, &task_panic).await, Reply::Closed);

        assert!(
            eventually(&mut b, "UPDATE t SET n = 6 WHERE id = 1")
                .await
                .is_ok(),
            "the row lock outlived the session"
        );
        let lock_taken = Reply::Done(
            "SELECT 1".to_owned(),
            vec!["true".to_owned()],
            TxnStatus::Idle,
        );
        assert_eq!(
            eventually_eq(&mut b, "SELECT nusadb_try_advisory_lock(42)", &lock_taken).await,
            lock_taken,
            "the advisory lock outlived the session"
        );
        for _ in 0..500 {
            if temp_schemas() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            temp_schemas(),
            0,
            "the temporary schema outlived the session"
        );
    }

    /// A prepared transaction belongs to no connection: neither a panic that ends the session
    /// that prepared it nor a plain disconnect may roll it back.
    #[tokio::test]
    async fn a_prepared_transaction_survives_the_session_that_prepared_it() {
        let (engine, mut b) = engine_with_row().await;
        for (gid, n, ends_in_panic) in [("by_panic", 5, true), ("by_close", 8, false)] {
            let mut a = connect(&engine).await;
            assert!(run(&mut a, "BEGIN").await.is_ok());
            assert!(
                run(&mut a, &format!("UPDATE t SET n = {n} WHERE id = 1"))
                    .await
                    .is_ok()
            );
            assert!(
                run(&mut a, &format!("PREPARE TRANSACTION '{gid}'"))
                    .await
                    .is_ok()
            );
            if ends_in_panic {
                let task_panic = format!("SELECT 1 AS {}", fault::PANIC_IN_TASK);
                assert_eq!(run(&mut a, &task_panic).await, Reply::Closed);
            } else {
                drop(a);
            }
            // Give a teardown time to run, then show the prepared transaction still holds its row.
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(
                run(&mut b, "UPDATE t SET n = 6 WHERE id = 1").await.code(),
                Some("40001"),
                "the prepared transaction {gid} was rolled back"
            );
            assert!(
                run(&mut b, &format!("COMMIT PREPARED '{gid}'"))
                    .await
                    .is_ok()
            );
            assert_eq!(
                run(&mut b, "SELECT n FROM t WHERE id = 1").await,
                Reply::Done("SELECT 1".to_owned(), vec![n.to_string()], TxnStatus::Idle)
            );
        }
    }
}
