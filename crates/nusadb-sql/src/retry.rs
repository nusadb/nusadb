//! When a serialization conflict may be retried by the server, and how long to wait first.
//!
//! Concurrency control is optimistic and locks do not wait, so two sessions writing the same row
//! make one of them fail with SQLSTATE `40001` rather than queue. For a **single statement in
//! auto-commit** that failure need not reach the client: nothing was committed, the statement has no
//! intermediate results the application has seen, and running it again is exactly what a correct
//! client retry loop would do. Inside `BEGIN…COMMIT` the same retry would be wrong — a statement
//! there may follow others whose results the application already acted on, so replaying it silently
//! changes what those results meant, and only the application knows whether the whole transaction
//! can be replayed.
//!
//! This module holds the policy rather than the loops, because there is more than one auto-commit
//! site and a client must not be able to tell which one served it. Keeping the classification, the
//! budget and the back-off here is what makes that true by construction, rather than by several
//! implementations agreeing today and drifting tomorrow.
//!
//! The sites, and why each ends where it does:
//!
//! - The embedded [`Session`](crate::Session), for a directly submitted statement and for `EXECUTE`
//!   of a prepared one. Both materialize their result before returning, so a re-attempt is invisible.
//! - The wire server's buffered path — likewise materialized, likewise invisible.
//! - The wire server's streaming path, which additionally may only re-attempt while the rows it has
//!   produced can still be recalled. Once a batch has been sent it cannot be unsaid, and sending it
//!   twice would corrupt the result, so a large `SELECT` that conflicts part-way through reports the
//!   conflict instead.
//! - The wire server's extended-query pipeline, whose statements between two `Sync` messages run in
//!   one implicit transaction. The whole group is run again, from its saved messages, while none of
//!   its replies has been sent and every statement in it is a query or a row change.
//! - A reactor-inline statement does *not* retry in place: the back-off sleeps, and sleeping on the
//!   reactor would stall every connection sharing that thread. It hands the statement back to the
//!   pool, which retries it there.
//!
//! One path deliberately has no retry at all: [`Session::stream_select`](crate::Session), which
//! writes into a caller-supplied sink it cannot recall rows from.
//!
//! A rollback undoes the rows an attempt wrote, but not everything a statement can do: an advisory
//! lock it took stays held, a session it cancelled stays cancelled, a sequence it set stays set. Each
//! such call notes a lasting effect for its session (`note_lasting_effect`), and every site asks
//! [`take_lasting_effect`] before it runs anything again: an attempt that left a lasting effect is
//! not repeated, and its conflict reaches the client. The note is taken where the effect happens,
//! so it holds whether the call was written in the statement, in a view, a policy, a default, a
//! routine or a trigger. A routine that raises `40001` or `40P01` itself notes one too, so its own
//! decision reaches the client instead of being run again.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};

use crate::error::Error;

/// The sessions (by their unique temporary-schema name) whose current attempt left an effect a
/// rollback does not undo, since each last asked [`take_lasting_effect`].
static LASTING_EFFECTS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Whether [`LASTING_EFFECTS`] may hold a session, so that the common case, where no statement
/// anywhere made such an effect, costs a load instead of a lock.
static ANY_LASTING_EFFECT: AtomicBool = AtomicBool::new(false);

/// Note that the statement running on this thread did something a rollback does not undo. A thread
/// with no session behind it notes nothing: it runs no retry either.
pub(crate) fn note_lasting_effect() {
    if let Some(session) = crate::executor::current_temp_schema() {
        lasting_effects().insert(session);
        ANY_LASTING_EFFECT.store(true, Ordering::Release);
    }
}

/// Whether `session` made an effect a rollback does not undo since it last asked, forgetting it.
///
/// `session` is the session's unique temporary-schema name. A site that may run statements again
/// asks once before the first attempt, to start clean, and again before each retry, which it skips
/// when the answer is `true`.
#[must_use]
pub fn take_lasting_effect(session: &str) -> bool {
    if !ANY_LASTING_EFFECT.load(Ordering::Acquire) {
        return false;
    }
    let mut noted = lasting_effects();
    let taken = noted.remove(session);
    if noted.is_empty() {
        ANY_LASTING_EFFECT.store(false, Ordering::Release);
    }
    drop(noted);
    taken
}

/// The noted sessions, recovering the set from a poisoned lock: a panic elsewhere cannot leave a
/// plain set half-changed.
fn lasting_effects() -> std::sync::MutexGuard<'static, HashSet<String>> {
    LASTING_EFFECTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Session setting bounding the extra attempts: `SET max_autocommit_retries = N`.
pub const MAX_AUTOCOMMIT_RETRIES: &str = "max_autocommit_retries";

/// Extra attempts when the setting is unset.
///
/// From measurement, not taste: with eight sessions writing the *same* row in a loop — the worst
/// case a single-row counter can present — the deepest attempt actually observed was in the low
/// teens, so this leaves several times that as headroom, while the back-off below keeps the common
/// one-or-two-retry case in the sub-millisecond range.
const DEFAULT_RETRIES: u32 = 50;

/// The retry budget a `SHOW max_autocommit_retries` reports when the session has not `SET` it — the
/// same default [`budget`] applies, so the value shown matches the protection actually in force.
#[must_use]
pub const fn default_retries() -> u32 {
    DEFAULT_RETRIES
}

/// Largest budget a session may ask for. That there *is* a ceiling is part of the contract: a
/// statement nobody can win must eventually give up and say so, rather than occupying its connection
/// indefinitely while looking to the application like a slow query.
const MAX_RETRIES: u32 = 100;

/// Parse a `max_autocommit_retries` setting value, clamped to the ceiling above.
///
/// `None` for anything that is not a non-negative integer, so `SET max_autocommit_retries` can
/// reject the value loudly rather than storing a string the retry would then quietly ignore — the
/// same treatment `work_mem` and `statement_timeout` get.
#[must_use]
pub fn parse_max_autocommit_retries(value: &str) -> Option<u32> {
    value.trim().parse::<u32>().ok().map(|n| n.min(MAX_RETRIES))
}

/// The retry budget from a session's raw `max_autocommit_retries` value.
///
/// A value that does not parse falls back to the default rather than to zero: `SET` rejects such a
/// value up front, so reaching here means it arrived some other way, and a budget of zero would
/// switch the protection off — the one interpretation an unreadable value must not be given.
#[must_use]
pub fn budget(setting: Option<&str>) -> u32 {
    setting.map_or(DEFAULT_RETRIES, |v| {
        parse_max_autocommit_retries(v).unwrap_or(DEFAULT_RETRIES)
    })
}

/// Whether re-running the statement could plausibly succeed: the two failures optimistic
/// concurrency control produces under contention, and nothing else.
///
/// Deliberately narrow. A constraint violation, a type error or an I/O fault would fail the same way
/// again, so retrying them would turn one error into several while the client waits. Only the codes
/// the standard marks retryable qualify — `40001` (serialization failure) and `40P01` (deadlock
/// detected) — read through [`Error::sqlstate`], so this agrees with what the client is told by
/// construction rather than by a second, parallel classification. A NusaScript `RAISE` that names
/// one of those codes is left to the client: it is the routine's own decision, which a re-run
/// would only repeat.
#[must_use]
pub fn is_retryable_conflict(err: &Error) -> bool {
    !matches!(err, Error::RaisedWith { .. }) && matches!(err.sqlstate(), "40001" | "40P01")
}

/// Pause before attempt number `attempt` (1 for the first retry): exponential, capped, and jittered.
///
/// The cap keeps a heavily contended statement from turning a bounded attempt budget into an
/// unbounded wait. The jitter matters more than it looks: without it, sessions that collided once are
/// released in lockstep and collide again on the same tick, which preserves the contention instead of
/// resolving it.
///
/// The jitter deliberately does **not** come from the statement RNG. That generator is the one
/// `RANDOM()` reads and `SETSEED` pins, so drawing from it would make a seeded session's random
/// sequence depend on whether some unrelated statement happened to hit a conflict — silently breaking
/// the reproducibility `SETSEED` exists to provide.
///
/// The sleep is a real one rather than a [`Clock`](nusadb_core::Clock) port call, which would
/// otherwise be a gap in deterministic simulation. It is not: a deterministic run is single-threaded
/// and so produces no concurrent conflict, and a statement that never conflicts never gets here.
pub fn back_off(attempt: u32) {
    std::thread::sleep(back_off_delay(attempt));
}

/// How long [`back_off`] waits before attempt number `attempt`, for a caller that waits without
/// blocking its thread.
#[must_use]
pub fn back_off_delay(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_micros(back_off_micros(attempt))
}

/// How long [`back_off`] sleeps for `attempt`, split out so the schedule can be asserted without a
/// test that measures elapsed time.
fn back_off_micros(attempt: u32) -> u64 {
    /// First back-off — short enough to be invisible when a conflict clears on the next attempt.
    const BASE_MICROS: u64 = 200;
    /// Ceiling for a single wait. Even a full budget of capped waits stays in the sub-second range,
    /// which is what keeps the worst case a slow statement rather than a hung one.
    const CAP_MICROS: u64 = 5_000;
    /// Decorrelates the waits of sessions that collided with each other: every read hands out a
    /// distinct ticket, so two sessions backing off from the same conflict draw different jitter.
    static JITTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    // `1 << 5` × BASE already exceeds the cap, so clamping the shift keeps it from overflowing on a
    // deep attempt without changing the schedule.
    let ceiling = BASE_MICROS
        .saturating_mul(1_u64 << attempt.min(5))
        .min(CAP_MICROS);
    // SplitMix64 over the ticket, so consecutive tickets give unrelated waits rather than a ramp.
    let mut z = JITTER
        .fetch_add(0x9E37_79B9_7F4A_7C15, std::sync::atomic::Ordering::Relaxed)
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Full jitter — a wait anywhere in [0, ceiling), which spreads colliding sessions better than
    // jittering narrowly around a fixed centre.
    z % ceiling
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_or_unusable_setting_keeps_the_protection_on() {
        assert_eq!(budget(None), DEFAULT_RETRIES);
        // A typo must not read as "switch it off" — that would silently undo the feature.
        assert_eq!(budget(Some("banana")), DEFAULT_RETRIES);
        assert_eq!(budget(Some("")), DEFAULT_RETRIES);
        assert_eq!(budget(Some("-1")), DEFAULT_RETRIES);
    }

    #[test]
    fn an_explicit_budget_is_honoured_up_to_the_ceiling() {
        assert_eq!(budget(Some("0")), 0, "zero must switch the retry off");
        assert_eq!(budget(Some("7")), 7);
        assert_eq!(budget(Some(" 7 ")), 7, "surrounding space is not a typo");
        assert_eq!(budget(Some("100000")), MAX_RETRIES, "clamped, not accepted");
    }

    #[test]
    fn only_the_standard_retryable_codes_qualify() {
        let conflict = Error::Core(nusadb_core::Error::SerializationConflict {
            txn: nusadb_core::TxnId(1),
        });
        assert_eq!(conflict.sqlstate(), "40001");
        assert!(is_retryable_conflict(&conflict));

        // Everything a re-run cannot change stays a single, immediate error.
        for err in [
            Error::DivisionByZero,
            Error::IntegerOutOfRange,
            Error::Cancelled,
            Error::Empty,
            Error::RaisedWith {
                sqlstate: "40001".to_owned(),
                message: "try again later".to_owned(),
                detail: None,
                hint: None,
            },
        ] {
            assert!(
                !is_retryable_conflict(&err),
                "{} ({}) must not be retried",
                err,
                err.sqlstate()
            );
        }
    }

    #[test]
    fn a_lasting_effect_is_taken_once_and_only_by_its_session() {
        let session = "nusadb_temp_retry_effect_test";
        assert!(!take_lasting_effect(session));
        lasting_effects().insert(session.to_owned());
        ANY_LASTING_EFFECT.store(true, Ordering::Release);
        assert!(!take_lasting_effect("nusadb_temp_another_session"));
        assert!(take_lasting_effect(session));
        assert!(!take_lasting_effect(session), "taken once, then forgotten");
    }

    #[test]
    fn the_back_off_grows_then_holds_at_the_cap() {
        // Every wait stays inside the ceiling for its attempt, and the ceiling stops growing rather
        // than overflowing once the shift is clamped.
        for attempt in 1_u32..=64 {
            let ceiling = 200_u64.saturating_mul(1 << attempt.min(5)).min(5_000);
            let waited = back_off_micros(attempt);
            assert!(
                waited < ceiling,
                "attempt {attempt}: waited {waited}µs, ceiling {ceiling}µs"
            );
        }
        // A whole default budget of capped waits is bounded well under a second, so an unwinnable
        // statement is slow, never hung.
        assert!(u64::from(DEFAULT_RETRIES) * 5_000 < 1_000_000);
    }

    #[test]
    fn two_back_offs_at_the_same_attempt_differ() {
        // Sessions released in lockstep collide again; the jitter is what prevents it. Sampling a
        // deep attempt gives a wide enough ceiling that equal draws would be a real signal.
        let draws: Vec<u64> = (0..8).map(|_| back_off_micros(5)).collect();
        assert!(
            draws.iter().any(|d| *d != draws[0]),
            "back-off is not jittering: {draws:?}"
        );
    }
}
