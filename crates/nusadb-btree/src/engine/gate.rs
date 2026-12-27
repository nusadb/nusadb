//! The reclamation gate: the lock around the undo arena that every chain-walking reader holds
//! while it walks and that purge, an update parking its old version, and a rollback queueing
//! one hold exclusively.
//!
//! The lock lets a returning reader overtake a waiting writer. A reader that takes the gate
//! again and again, such as a page count walking a large table in pieces, would then hold every
//! writer, and every scan queued behind that writer, for the whole walk. So a writer announces
//! itself before it waits, and such a reader lets announced writers in between its pieces. The
//! lock is private to this module and its write side is only reachable through
//! [`ReclaimGate::write`], so no writer can wait without announcing itself.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use nusadb_core::Result;

use super::{UndoDomain, poisoned};

/// How many times a piecewise reader yields its thread, at most, between two pieces while a
/// writer waits: long enough for a woken writer to take the gate, short enough that a stream of
/// writers cannot hold the reader up for long.
const HANDOFF_YIELDS: u32 = 1000;

/// The undo arena behind the reclamation gate, with the count of writers waiting for it.
#[derive(Debug, Default)]
pub(super) struct ReclaimGate {
    lock: RwLock<UndoDomain>,
    /// Threads waiting for the write side right now.
    writers: AtomicUsize,
}

impl ReclaimGate {
    /// The read side, held across a walk of version chains or tree pages.
    pub(super) fn read(&self) -> Result<RwLockReadGuard<'_, UndoDomain>> {
        self.lock.read().map_err(|_| poisoned())
    }

    /// The write side, taken after announcing the wait so a reader walking in pieces lets this
    /// writer in between them (see [`let_writers_in`](Self::let_writers_in)).
    pub(super) fn write(&self) -> Result<RwLockWriteGuard<'_, UndoDomain>> {
        self.writers.fetch_add(1, Ordering::AcqRel);
        let gate = self.lock.write();
        self.writers.fetch_sub(1, Ordering::AcqRel);
        gate.map_err(|_| poisoned())
    }

    /// Between two pieces of a walk that takes the read side again and again: while a writer
    /// waits, yield (a bounded number of times) instead of taking the gate back at once.
    pub(super) fn let_writers_in(&self) {
        for _ in 0..HANDOFF_YIELDS {
            if self.writers.load(Ordering::Acquire) == 0 {
                return;
            }
            std::thread::yield_now();
        }
    }
}
