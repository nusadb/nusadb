//! The stack a statement runs on, and the check that keeps the statement from running out of it.
//!
//! Parsing, analysis, planning and execution recurse over what a statement holds and reaches: its
//! nested expressions and subqueries, the views, CTEs and SQL functions folded into it, the
//! NusaScript routines and triggers it runs, and the values it walks. Each step of such a recursion
//! calls [`check`] first. It compares the stack still free on the current thread with a margin and
//! refuses the statement with `54001` (stack depth limit exceeded) once less is free, so a
//! statement nested or composed in any way is answered or refused, and never runs its thread out
//! of stack.
//!
//! The limit is the stack the statement really runs on: [`check`] reads the bounds of the current
//! thread's stack from the operating system (through `stacker`, once per thread), so it holds on a
//! thread of any size, in any build. The margin it keeps free is larger than anything between two
//! checks uses: the few frames of a phase between two recursive steps, a library call at a leaf.
//!
//! [`with_statement_stack`] gives a statement a stack of at least [`statement_stack_size`]: on a
//! thread with less (a test harness's thread, a program embedding the engine), the statement runs
//! on a stack of that size allocated for it, on the same thread. The server starts every thread
//! that runs statements with that size, so there a statement runs in place.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::error::Error;

/// The stack a statement runs on unless the server is told otherwise ([`set_statement_stack_size`]).
///
/// A build with debug assertions makes larger frames (less inlining, fewer reused slots), so it gives
/// a statement more stack to reach at least the same depths.
pub const DEFAULT_STATEMENT_STACK_SIZE: usize = if cfg!(debug_assertions) {
    32 << 20
} else {
    16 << 20
};

/// The smallest statement stack [`set_statement_stack_size`] accepts.
pub const MIN_STATEMENT_STACK_SIZE: usize = 2 << 20;

/// The stack [`check`] keeps free below the deepest step it lets through, at most: more than any
/// stretch between two checks uses. A stack of less than four times this keeps a quarter of itself.
const MARGIN: usize = if cfg!(debug_assertions) {
    1 << 20
} else {
    512 << 10
};

static STATEMENT_STACK_SIZE: AtomicUsize = AtomicUsize::new(DEFAULT_STATEMENT_STACK_SIZE);

thread_local! {
    /// The lowest stack address [`check`] lets a step start at on the stack this thread runs on now:
    /// that stack's low end plus its margin. `usize::MAX` until the first check on a thread's own
    /// stack reads its bounds; a stack [`with_statement_stack`] allocates sets its own.
    static FLOOR: Cell<usize> = const { Cell::new(usize::MAX) };
    /// The low end of the stack this thread runs on now, read with [`FLOOR`]: `usize::MAX` until
    /// read, or where the bounds cannot be read. [`with_statement_stack`] measures what is left
    /// against it without asking the operating system again.
    static LOW: Cell<usize> = const { Cell::new(usize::MAX) };
    /// Whether this thread is inside [`with_statement_stack`], so a nested entry runs in place.
    static IN_STATEMENT: Cell<bool> = const { Cell::new(false) };
}

/// The stack each statement runs on: [`DEFAULT_STATEMENT_STACK_SIZE`] unless set.
#[must_use]
pub fn statement_stack_size() -> usize {
    STATEMENT_STACK_SIZE.load(Ordering::Relaxed)
}

/// Run every later statement on a stack of `bytes` (at least [`MIN_STATEMENT_STACK_SIZE`]).
///
/// The server calls this once, before it starts the threads that run statements, and starts each
/// of them with [`statement_stack_size`].
pub fn set_statement_stack_size(bytes: usize) {
    STATEMENT_STACK_SIZE.store(bytes.max(MIN_STATEMENT_STACK_SIZE), Ordering::Relaxed);
}

/// The margin a stack of `size` bytes keeps free.
const fn margin_for(size: usize) -> usize {
    let quarter = size / 4;
    if quarter < MARGIN { quarter } else { MARGIN }
}

/// An address in the caller's frame: where its stack pointer about is. Stacks grow down on every
/// platform the engine runs on.
#[inline]
fn here() -> usize {
    let marker = 0u8;
    std::ptr::from_ref(std::hint::black_box(&marker)).addr()
}

/// The low end and the floor of the stack the caller runs on, read from the operating system: the
/// floor is the low end plus the margin for the stack's size, which is about what is left above
/// `here` at a stack's first check. `None` where the bounds cannot be read.
fn read_bounds(here: usize, size: Option<usize>) -> Option<(usize, usize)> {
    let left = stacker::remaining_stack()?;
    let low = here.saturating_sub(left);
    Some((low, low + margin_for(size.unwrap_or(left))))
}

/// Read the bounds of the thread's own stack into [`FLOOR`] and [`LOW`], returning the floor: `0`,
/// which lets every step through, where they cannot be read.
fn read_own(here: usize) -> usize {
    let (low, floor) = read_bounds(here, None).unwrap_or((usize::MAX, 0));
    LOW.with(|l| l.set(low));
    FLOOR.with(|f| f.set(floor));
    floor
}

/// How much stack is left below the caller on the stack it runs on now; `0` where the bounds
/// cannot be read.
fn stack_left() -> usize {
    let here = here();
    if FLOOR.with(Cell::get) == usize::MAX {
        read_own(here);
    }
    match LOW.with(Cell::get) {
        usize::MAX => 0,
        low => here.saturating_sub(low),
    }
}

/// Refuse to go one step deeper when the stack left on this thread is within the margin.
///
/// Called at each recursive step over what a statement holds or reaches, before the step uses any
/// stack of its own. Always `Ok` on a platform whose stack bounds cannot be read.
///
/// # Errors
///
/// [`Error::StackDepthExceeded`] (`54001`) when less than the margin is left.
#[inline]
pub fn check() -> Result<(), Error> {
    let here = here();
    if here > FLOOR.with(Cell::get) {
        return Ok(());
    }
    check_first_or_refuse(here)
}

/// The rest of [`check`]: read this thread's stack on its first check, or refuse.
#[cold]
#[inline(never)]
fn check_first_or_refuse(here: usize) -> Result<(), Error> {
    let mut floor = FLOOR.with(Cell::get);
    if floor == usize::MAX {
        floor = read_own(here);
    }
    if here > floor {
        Ok(())
    } else {
        Err(Error::StackDepthExceeded {
            stack_kib: statement_stack_size() / 1024,
        })
    }
}

/// The stack a step of a walk that cannot fail continues on when its thread runs short
/// ([`grow_if_short`]).
const SEGMENT: usize = MARGIN * 4;

/// Run `step`, one step of a walk that cannot fail, with at least the margin of stack free.
///
/// Such a step (lowering a plan, rewriting or inspecting a tree) runs in place when there is, and
/// otherwise on a further stack of its own on this thread.
///
/// Such a walk goes over a tree whose building [`check`] bounded, so it reaches no deeper than that
/// building did; this keeps the walk from running out of stack where its frames, or where it runs,
/// differ from the building's.
#[inline]
pub fn grow_if_short<R>(step: impl FnOnce() -> R) -> R {
    if here() > FLOOR.with(Cell::get) {
        return step();
    }
    grow_slow(step)
}

/// The rest of [`grow_if_short`]: read this thread's stack on its first walk, or move on to a further
/// stack.
#[cold]
#[inline(never)]
fn grow_slow<R>(step: impl FnOnce() -> R) -> R {
    let here = here();
    let mut floor = FLOOR.with(Cell::get);
    if floor == usize::MAX {
        floor = read_own(here);
    }
    if here > floor {
        return step();
    }
    stacker::grow(SEGMENT, move || {
        let _restore = RestoreFloor::switch(read_bounds(self::here(), Some(SEGMENT)));
        step()
    })
}

/// Run `walk` with `bytes` of stack free: in place when this thread has that much left (or where
/// its stack's bounds cannot be read), otherwise on a further stack of that size on this thread.
///
/// For a walk that cannot check the stack as it goes, such as a clone the compiler derives, with
/// `bytes` reckoned from the size of what it walks.
pub fn with_room<R>(bytes: usize, walk: impl FnOnce() -> R) -> R {
    let here = here();
    if FLOOR.with(Cell::get) == usize::MAX {
        read_own(here);
    }
    match LOW.with(Cell::get) {
        usize::MAX => walk(),
        low if here.saturating_sub(low) >= bytes => walk(),
        _ => {
            let size = bytes.saturating_add(MARGIN);
            stacker::grow(size, move || {
                let _restore = RestoreFloor::switch(read_bounds(self::here(), Some(size)));
                walk()
            })
        },
    }
}

/// Clears [`IN_STATEMENT`] again when the outermost [`with_statement_stack`] ends, however it ends.
struct InStatement;

impl Drop for InStatement {
    fn drop(&mut self) {
        IN_STATEMENT.with(|s| s.set(false));
    }
}

/// Puts back the floor and the low end of the stack a further stack was switched to from.
struct RestoreFloor(usize, usize);

impl RestoreFloor {
    /// Make `bounds` (the low end and floor of the stack now switched to) this thread's, until the
    /// returned guard drops.
    fn switch(bounds: Option<(usize, usize)>) -> Self {
        let (low, floor) = bounds.unwrap_or((usize::MAX, 0));
        Self(
            FLOOR.with(|f| f.replace(floor)),
            LOW.with(|l| l.replace(low)),
        )
    }
}

impl Drop for RestoreFloor {
    fn drop(&mut self) {
        FLOOR.with(|f| f.set(self.0));
        LOW.with(|l| l.set(self.1));
    }
}

/// Run `statement` (parsing, analysis, planning or execution of one statement, or all of them) with
/// at least [`statement_stack_size`] of stack.
///
/// In place when the current thread has that much left, as every thread the server runs statements
/// on does; otherwise on a stack of that size allocated for it on this thread and freed after. A
/// call inside another runs in place: a statement's nested statements share its stack, and
/// [`check`] bounds them all.
pub fn with_statement_stack<R>(statement: impl FnOnce() -> R) -> R {
    if IN_STATEMENT.with(Cell::get) {
        return statement();
    }
    IN_STATEMENT.with(|s| s.set(true));
    let _in_statement = InStatement;
    // The stages the statement runs share one statement share of memory.
    let _statement_memory = crate::executor::enter_statement();
    let size = statement_stack_size();
    if stack_left() >= size - size / 8 {
        return statement();
    }
    stacker::grow(size, move || {
        let _restore = RestoreFloor::switch(read_bounds(here(), Some(size)));
        statement()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recurse until the check refuses, returning how deep it got.
    fn descend(depth: usize) -> Result<usize, (usize, Error)> {
        if let Err(e) = check() {
            return Err((depth, e));
        }
        // Some stack of its own per step, as a real recursive step has.
        let pad = std::hint::black_box([0u8; 512]);
        let below = descend(depth + 1);
        std::hint::black_box(pad);
        below
    }

    #[test]
    fn a_runaway_recursion_is_refused_not_overflowed() {
        let (depth, err) = with_statement_stack(|| descend(0)).unwrap_err();
        assert_eq!(err.sqlstate(), "54001");
        assert!(
            err.to_string().starts_with("stack depth limit exceeded"),
            "{err}"
        );
        // A statement's stack holds thousands of such steps before the margin.
        assert!(depth > 1000, "{depth}");
    }

    #[test]
    fn a_small_thread_runs_a_statement_on_a_full_size_stack() {
        let small = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(|| {
                // On the thread's own small stack the check refuses early, but never overflows it.
                let (own, _) = descend(0).unwrap_err();
                let (moved, _) = with_statement_stack(|| descend(0)).unwrap_err();
                // And the thread's own stack is checked as before once the statement is done.
                let (again, _) = descend(0).unwrap_err();
                (own, moved, again)
            })
            .unwrap();
        let (own, moved, again) = small.join().unwrap();
        assert!(moved > own * 8, "{own} {moved}");
        assert!(own.abs_diff(again) <= 2, "{own} {again}");
    }

    /// A walk that cannot fail, deeper than its thread's stack, finishes on further stacks.
    fn walk(depth: usize) -> usize {
        if depth == 0 {
            return 0;
        }
        let pad = std::hint::black_box([0u8; 512]);
        let below = grow_if_short(|| walk(depth - 1));
        std::hint::black_box(pad);
        below + 1
    }

    #[test]
    fn a_walk_that_cannot_fail_never_runs_out_of_stack() {
        let small = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(|| walk(20_000))
            .unwrap();
        assert_eq!(small.join().unwrap(), 20_000);
    }

    /// A walk that checks nothing: one frame of about a kilobyte per level.
    fn unchecked(depth: usize) -> usize {
        if depth == 0 {
            return 0;
        }
        let pad = std::hint::black_box([0u8; 1024]);
        let below = unchecked(depth - 1);
        std::hint::black_box(pad);
        below + 1
    }

    #[test]
    fn a_walk_given_room_runs_on_a_stack_that_has_it() {
        let small = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(|| {
                // Far more than the thread's own stack holds, given as room it needs.
                let deep = with_room(64 << 20, || unchecked(4000));
                // Room the thread has: in place, a few frames below the caller.
                let outer = stacker::remaining_stack().unwrap_or(0);
                let near = with_room(16 << 10, || {
                    outer.abs_diff(stacker::remaining_stack().unwrap_or(0))
                });
                (deep, near)
            })
            .unwrap();
        let (deep, near) = small.join().unwrap();
        assert_eq!(deep, 4000);
        assert!(near < 16 << 10, "{near}");
    }

    #[test]
    fn a_nested_entry_shares_the_statement_stack() {
        let depth = with_statement_stack(|| {
            let outer = stacker::remaining_stack().unwrap_or(0);
            with_statement_stack(|| outer.abs_diff(stacker::remaining_stack().unwrap_or(0)))
        });
        // The inner entry did not switch stacks: it is a few frames below the outer one.
        assert!(depth < 64 << 10, "{depth}");
    }
}
