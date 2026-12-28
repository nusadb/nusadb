//! The background checkpoint policy: fold a database's log into a fresh checkpoint image once it
//! has grown past a threshold, so a process that never restarts keeps its log, and the time its
//! eventual recovery takes, bounded.
//!
//! [`spawn_checkpoint_worker`] runs the policy on a thread of its own for an engine shared in an
//! [`Arc`]; it is what the server runs for each database under `--checkpoint-interval`,
//! `--checkpoint-threshold-bytes` and `--checkpoint-max-pause`. [`CheckpointScheduler`] is the
//! same policy one tick at a time, for a caller that schedules its own work.
//!
//! The only write the policy can cause is the engine's own checkpoint, which needs a moment with
//! no transaction running. A tick first tries the plain [`BtreeEngine::checkpoint`], which a
//! running transaction refuses. After a few such refusals in a row it holds new transactions for
//! at most the pause budget so the running ones end
//! ([`BtreeEngine::checkpoint_with_admission_pause`]); a transaction that outlives the budget
//! defeats the pause, admission resumes, and the next pause waits for twice as many busy ticks.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use nusadb_core::{Error, Result};

use crate::{BtreeEngine, CheckpointOutcome};

/// The longest admission pause a policy accepts.
pub const MAX_CHECKPOINT_PAUSE: Duration = Duration::from_mins(1);

/// Consecutive busy ticks after which the policy pauses admission for a quiet instant.
///
/// Three ticks at the server's default interval is fifteen seconds of a log
/// past its threshold on an engine that never goes quiet, which is the workload the pause exists
/// for.
pub const BUSY_TICKS_BEFORE_PAUSE: u32 = 3;

/// How many times defeated pauses double the busy ticks required before the next pause.
///
/// A pause defeated by a transaction that outlives it doubles the busy ticks required before the
/// next one, up to this many doublings (192 ticks, sixteen minutes at the server's default
/// interval), so a client idle inside `BEGIN` costs the other clients a stall a few times an
/// hour, not every tick.
pub const MAX_PAUSE_BACKOFF_DOUBLINGS: u32 = 6;

/// When to checkpoint in the background.
///
/// Once the log is `threshold_bytes` long (or the page cache needs it, or a
/// full rewrite was asked for), checking every `interval`, pausing new transactions for at most
/// `max_pause` when the engine never goes quiet on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointPolicy {
    /// Log length that arms a checkpoint attempt.
    pub threshold_bytes: u64,
    /// Wait between attempts.
    pub interval: Duration,
    /// After [`BUSY_TICKS_BEFORE_PAUSE`] consecutive busy refusals, hold new transactions for at
    /// most this long so the running ones drain and the checkpoint can run; `None` never pauses.
    pub max_pause: Option<Duration>,
}

impl CheckpointPolicy {
    /// The policy the server's flags describe: `0` for the threshold or the interval turns it off
    /// (`None`), and `0` for the pause never pauses. A pause longer than
    /// [`MAX_CHECKPOINT_PAUSE`] is cut to it: a pause is a stall every client feels.
    #[must_use]
    pub const fn from_flags(
        threshold_bytes: u64,
        interval_secs: u64,
        max_pause_secs: u64,
    ) -> Option<Self> {
        match (threshold_bytes, interval_secs) {
            (0, _) | (_, 0) => None,
            (threshold_bytes, secs) => Some(Self {
                threshold_bytes,
                interval: Duration::from_secs(secs),
                max_pause: match max_pause_secs {
                    0 => None,
                    p => Some(Duration::from_secs(if p > MAX_CHECKPOINT_PAUSE.as_secs() {
                        MAX_CHECKPOINT_PAUSE.as_secs()
                    } else {
                        p
                    })),
                },
            }),
        }
    }
}

/// What one checkpoint tick observed and did.
#[derive(Debug)]
pub enum CheckpointTick {
    /// The engine has no durable log (in-memory); there is nothing to bound and the worker stops.
    NoLog,
    /// The log is still under the threshold and nothing else asks for a checkpoint.
    BelowThreshold {
        /// Current log length.
        len: u64,
    },
    /// A checkpoint ran: the log went from `before` to `after` bytes, after holding new
    /// transactions for `paused` (zero when no pause was needed).
    Done {
        /// Log length before the checkpoint.
        before: u64,
        /// Log length after the truncation.
        after: u64,
        /// How long admission was held before the checkpoint began.
        paused: Duration,
    },
    /// The engine did not go quiet: a plain refusal (transactions active, no pause attempted) or
    /// a pause whose budget ran out with transactions still running. Retried later.
    Busy {
        /// Log length at the refusal.
        len: u64,
        /// Transactions still active, when known.
        active: Option<usize>,
        /// The pause budget that was spent, when a pause was attempted.
        paused: Option<Duration>,
    },
    /// The checkpoint failed for another reason (disk full, permissions); retried later.
    Failed {
        /// The failure.
        error: Error,
    },
}

/// One evaluation of the policy.
///
/// It reads the log length and checkpoints when it is past `threshold_bytes`, when the pages
/// changed since the last checkpoint fill half the page cache, or when a full rewrite was asked
/// for. With `pause`, hold new transactions for at most that long so the running ones drain;
/// without it, try only the plain checkpoint, which running transactions refuse.
pub fn checkpoint_tick(
    engine: &BtreeEngine,
    threshold_bytes: u64,
    pause: Option<Duration>,
) -> CheckpointTick {
    let before = match engine.wal_len() {
        Ok(Some(len)) => len,
        Ok(None) => return CheckpointTick::NoLog,
        Err(error) => return CheckpointTick::Failed { error },
    };
    if before < threshold_bytes
        && !engine.page_cache_needs_checkpoint()
        && !engine.full_rewrite_pending()
    {
        return CheckpointTick::BelowThreshold { len: before };
    }
    let after = |engine: &BtreeEngine| engine.wal_len().ok().flatten().unwrap_or(0);
    let Some(budget) = pause else {
        return match engine.checkpoint() {
            Ok(()) => CheckpointTick::Done {
                before,
                after: after(engine),
                paused: Duration::ZERO,
            },
            Err(error) if is_quiesce_refusal(&error) => CheckpointTick::Busy {
                len: before,
                active: None,
                paused: None,
            },
            Err(error) => CheckpointTick::Failed { error },
        };
    };
    match engine.checkpoint_with_admission_pause(budget) {
        Ok(CheckpointOutcome::Done { waited }) => CheckpointTick::Done {
            before,
            after: after(engine),
            paused: waited,
        },
        Ok(CheckpointOutcome::StillBusy { active, waited }) => CheckpointTick::Busy {
            len: before,
            active: Some(active),
            paused: Some(waited),
        },
        Err(error) => CheckpointTick::Failed { error },
    }
}

/// The engine signals "not quiesced" as an I/O would-block error; every other error is a real
/// failure.
fn is_quiesce_refusal(error: &Error) -> bool {
    matches!(error, Error::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
}

/// Whether the next attempt should pause admission.
///
/// Only once `consecutive_busy` refusals have
/// shown the engine will not go quiet on its own, backed off by the `defeated` pauses before it,
/// and only when a pause budget is configured.
#[must_use]
pub const fn should_pause(
    consecutive_busy: u32,
    defeated: u32,
    max_pause: Option<Duration>,
) -> Option<Duration> {
    let doublings = if defeated > MAX_PAUSE_BACKOFF_DOUBLINGS {
        MAX_PAUSE_BACKOFF_DOUBLINGS
    } else {
        defeated
    };
    let required = BUSY_TICKS_BEFORE_PAUSE << doublings;
    match max_pause {
        Some(budget) if consecutive_busy >= required => Some(budget),
        _ => None,
    }
}

/// The policy one tick at a time.
///
/// It remembers the busy ticks and defeated pauses behind it, so
/// each [`tick`](Self::tick) decides whether to pause the way the worker does. Call it every
/// [`interval`](CheckpointPolicy::interval).
#[derive(Debug, Clone)]
pub struct CheckpointScheduler {
    policy: CheckpointPolicy,
    consecutive_busy: u32,
    defeated_pauses: u32,
}

impl CheckpointScheduler {
    /// A scheduler for `policy` with no history.
    #[must_use]
    pub const fn new(policy: CheckpointPolicy) -> Self {
        Self {
            policy,
            consecutive_busy: 0,
            defeated_pauses: 0,
        }
    }

    /// The policy it runs.
    #[must_use]
    pub const fn policy(&self) -> CheckpointPolicy {
        self.policy
    }

    /// Evaluate the policy once against `engine`, and log what happened under `name`.
    pub fn tick(&mut self, engine: &BtreeEngine, name: &str) -> CheckpointTick {
        let pause = should_pause(
            self.consecutive_busy,
            self.defeated_pauses,
            self.policy.max_pause,
        );
        let tick = checkpoint_tick(engine, self.policy.threshold_bytes, pause);
        match &tick {
            CheckpointTick::NoLog => {},
            CheckpointTick::BelowThreshold { len } => {
                self.consecutive_busy = 0;
                tracing::trace!(db = %name, log_bytes = len, "checkpoint tick: below threshold");
            },
            CheckpointTick::Done {
                before,
                after,
                paused,
            } => {
                self.consecutive_busy = 0;
                self.defeated_pauses = 0;
                tracing::info!(
                    db = %name,
                    before_bytes = before,
                    after_bytes = after,
                    paused_ms = paused.as_millis(),
                    "runtime checkpoint folded the log into a fresh image"
                );
            },
            CheckpointTick::Busy {
                len,
                active,
                paused: Some(waited),
            } => {
                // Start the count over and back off: the next pause waits for more busy ticks, so
                // one long transaction does not stall every client every tick.
                self.consecutive_busy = 0;
                self.defeated_pauses = self.defeated_pauses.saturating_add(1);
                tracing::warn!(
                    db = %name,
                    log_bytes = len,
                    active_transactions = active.unwrap_or(0),
                    paused_ms = waited.as_millis(),
                    "checkpoint could not drain the engine within its pause budget: a \
                     transaction is being held open (an idle client inside BEGIN?); the log \
                     keeps growing until it ends"
                );
            },
            CheckpointTick::Busy { len, .. } => {
                self.consecutive_busy = self.consecutive_busy.saturating_add(1);
                tracing::debug!(
                    db = %name,
                    log_bytes = len,
                    consecutive_busy = self.consecutive_busy,
                    "checkpoint tick: engine busy, retrying next tick"
                );
            },
            CheckpointTick::Failed { error } => {
                tracing::warn!(db = %name, error = %error, "runtime checkpoint failed");
            },
        }
        tick
    }
}

/// A running checkpoint worker (see [`spawn_checkpoint_worker`]).
///
/// Dropping it stops the worker
/// and waits for a checkpoint in progress to finish; [`detach`](Self::detach) leaves it running
/// until its engine is dropped instead.
#[derive(Debug)]
pub struct CheckpointWorker {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl CheckpointWorker {
    /// Let the worker run on its own: it stops once every other handle to its engine is gone.
    pub fn detach(mut self) {
        self.thread.take();
    }

    /// Stop the worker and wait for it to end.
    pub fn stop(mut self) {
        self.shut_down();
    }

    fn shut_down(&mut self) {
        let (flag, wake) = &*self.stop;
        if let Ok(mut stop) = flag.lock() {
            *stop = true;
        }
        wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for CheckpointWorker {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.shut_down();
        }
    }
}

/// Run `policy` for `engine` on a thread of its own.
///
/// The thread is named `checkpoint-<name>`, with `name` in its log lines. It holds only a weak
/// reference: it ends when the engine is dropped, when the engine has no log, or when the
/// returned worker is stopped or dropped.
///
/// # Errors
/// The thread could not be started.
pub fn spawn_checkpoint_worker(
    engine: &Arc<BtreeEngine>,
    name: &str,
    policy: CheckpointPolicy,
) -> Result<CheckpointWorker> {
    let weak = Arc::downgrade(engine);
    let label = name.to_owned();
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let signal = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name(format!("checkpoint-{name}"))
        .spawn(move || {
            let mut scheduler = CheckpointScheduler::new(policy);
            loop {
                {
                    let (flag, wake) = &*signal;
                    let Ok(stopped) = flag.lock() else { break };
                    let Ok((stopped, _)) =
                        wake.wait_timeout_while(stopped, policy.interval, |stop| !*stop)
                    else {
                        break;
                    };
                    if *stopped {
                        break;
                    }
                }
                let Some(engine) = weak.upgrade() else { break };
                if matches!(scheduler.tick(&engine, &label), CheckpointTick::NoLog) {
                    break;
                }
            }
        })
        .map_err(Error::Io)?;
    Ok(CheckpointWorker {
        stop,
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use nusadb_core::engine::{ColumnDef, TableDef};
    use nusadb_core::{ColumnType, IsolationLevel, StorageEngine};

    use super::*;

    #[test]
    fn zero_on_either_flag_disables_the_policy() {
        assert_eq!(CheckpointPolicy::from_flags(0, 5, 2), None);
        assert_eq!(CheckpointPolicy::from_flags(1024, 0, 2), None);
        assert_eq!(
            CheckpointPolicy::from_flags(1024, 5, 2),
            Some(CheckpointPolicy {
                threshold_bytes: 1024,
                interval: Duration::from_secs(5),
                max_pause: Some(Duration::from_secs(2)),
            })
        );
        assert_eq!(
            CheckpointPolicy::from_flags(1024, 5, 0).map(|c| c.max_pause),
            Some(None)
        );
    }

    #[test]
    fn the_pause_flag_is_capped_at_a_minute() {
        assert_eq!(
            CheckpointPolicy::from_flags(1024, 5, 3600).and_then(|c| c.max_pause),
            Some(Duration::from_mins(1))
        );
    }

    #[test]
    fn the_pause_is_used_only_after_repeated_busy_ticks_and_only_when_configured() {
        let budget = Some(Duration::from_secs(2));
        assert_eq!(should_pause(0, 0, budget), None);
        assert_eq!(should_pause(BUSY_TICKS_BEFORE_PAUSE - 1, 0, budget), None);
        assert_eq!(should_pause(BUSY_TICKS_BEFORE_PAUSE, 0, budget), budget);
        assert_eq!(should_pause(u32::MAX, 0, None), None);
    }

    #[test]
    fn a_defeated_pause_backs_off_exponentially_up_to_a_cap() {
        let budget = Some(Duration::from_secs(2));
        // One defeat doubles the busy ticks required; six defeats cap the doubling.
        assert_eq!(should_pause(BUSY_TICKS_BEFORE_PAUSE, 1, budget), None);
        assert_eq!(should_pause(BUSY_TICKS_BEFORE_PAUSE * 2, 1, budget), budget);
        assert_eq!(should_pause(BUSY_TICKS_BEFORE_PAUSE * 4, 2, budget), budget);
        let capped = BUSY_TICKS_BEFORE_PAUSE << MAX_PAUSE_BACKOFF_DOUBLINGS;
        assert_eq!(should_pause(capped - 1, 50, budget), None);
        assert_eq!(should_pause(capped, 50, budget), budget);
    }

    /// The scheduler pauses after the busy ticks the policy asks for, and a pause a transaction
    /// outlives makes the next one wait for twice as many.
    #[test]
    fn the_scheduler_pauses_after_busy_ticks_and_backs_off_when_defeated() {
        let dir = tempfile::tempdir().unwrap();
        let engine = BtreeEngine::open(dir.path().join("btree.wal")).unwrap();
        let held = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        let mut scheduler = CheckpointScheduler::new(CheckpointPolicy {
            threshold_bytes: 0,
            interval: Duration::from_millis(1),
            max_pause: Some(Duration::from_millis(20)),
        });
        let mut paused_at = Vec::new();
        for tick in 0..(BUSY_TICKS_BEFORE_PAUSE * 3 + 2) {
            match scheduler.tick(&engine, "t") {
                CheckpointTick::Busy {
                    paused: Some(_), ..
                } => paused_at.push(tick),
                CheckpointTick::Busy { paused: None, .. } => {},
                other => panic!("tick {tick}: {other:?}"),
            }
        }
        let n = BUSY_TICKS_BEFORE_PAUSE;
        assert_eq!(paused_at, vec![n, n + 1 + 2 * n], "{paused_at:?}");
        engine.commit(held).unwrap();
        assert!(matches!(
            scheduler.tick(&engine, "t"),
            CheckpointTick::Done { .. }
        ));
    }

    /// The worker checkpoints a log past its threshold on its own, and stopping it waits for it.
    #[test]
    fn the_worker_bounds_the_log_and_stops_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(BtreeEngine::open(dir.path().join("btree.wal")).unwrap());
        let txn = engine.begin(IsolationLevel::ReadCommitted).unwrap();
        let table = engine
            .create_table(
                txn,
                &TableDef {
                    schema: "public".to_owned(),
                    name: "t".to_owned(),
                    columns: vec![ColumnDef {
                        name: "v".to_owned(),
                        ty: ColumnType::Bytes,
                        nullable: false,
                    }],
                },
            )
            .unwrap();
        for i in 0u64..2000 {
            let mut row = i.to_le_bytes().to_vec();
            row.extend([7u8; 100]);
            engine.insert(txn, table, &row).unwrap();
        }
        engine.commit(txn).unwrap();
        // Grow the log past the threshold first, then start the worker, so a
        // slow runner cannot let it checkpoint before the growth is seen.
        let grown = engine.wal_len().unwrap().unwrap();
        assert!(grown > 64 * 1024);
        let worker = spawn_checkpoint_worker(
            &engine,
            "t",
            CheckpointPolicy {
                threshold_bytes: 64 * 1024,
                interval: Duration::from_millis(10),
                max_pause: None,
            },
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while engine.wal_len().unwrap().unwrap() >= 64 * 1024 {
            assert!(
                std::time::Instant::now() < deadline,
                "the worker never checkpointed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        worker.stop();
    }
}
