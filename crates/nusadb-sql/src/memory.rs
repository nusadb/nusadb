//! The large heap blocks running statements hold.
//!
//! A value a statement makes, the copies and operands it is made from, and the rows its stages hold
//! all live in heap blocks. The stages answer to their work memory and to the statement's and the
//! server's shares, and one value to the size limit of one value; what neither sees is how many such
//! values, copies and rows one statement keeps alive at once. With [`Counted`] as the process
//! allocator, every block of [`LARGE_BLOCK`] bytes or more that a thread allocates while it runs a
//! statement is counted against that statement until the block is freed or the statement ends, and
//! against the total of every running statement. [`room_for`] and [`within_share`] refuse a
//! statement once either passes its share ([`set_large_block_shares`]).
//!
//! Blocks below [`LARGE_BLOCK`] are never counted: they cost one comparison on the allocator's path.
//! A block a statement leaves behind when it ends (a row it returns, a value a cursor or a cache
//! keeps, a structure the engine keeps) stops counting then. Without [`Counted`] installed (a test
//! binary, a library user) nothing is counted and nothing is refused.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// The size from which a heap block is counted.
pub const LARGE_BLOCK: usize = 1 << 20;

/// How many statements can be counted at once; a statement started while every account is taken runs
/// uncounted.
const ACCOUNTS: usize = 4096;
/// How many counted blocks can be live at once; a block allocated while the table is full is not
/// counted.
const BLOCKS: usize = 1 << 15;
const BLOCK_MASK: usize = BLOCKS - 1;
/// No statement runs on this thread.
const NONE: usize = usize::MAX;

/// What one statement holds.
struct Account {
    /// The bytes of its counted blocks still live.
    held: AtomicUsize,
    /// Bumped when the statement ends, so a block it left behind no longer counts against it.
    generation: AtomicU64,
    taken: AtomicBool,
}

impl Account {
    const fn new() -> Self {
        Self {
            held: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            taken: AtomicBool::new(false),
        }
    }
}

static ACCOUNT: [Account; ACCOUNTS] = [const { Account::new() }; ACCOUNTS];
/// Where the search for a free account starts.
static NEXT_ACCOUNT: AtomicUsize = AtomicUsize::new(0);
/// The bytes every running statement's counted blocks hold together.
static HELD: AtomicUsize = AtomicUsize::new(0);
/// What one statement, and every running statement together, may hold (`0`: no share).
static STATEMENT_SHARE: AtomicUsize = AtomicUsize::new(0);
static TOTAL_SHARE: AtomicUsize = AtomicUsize::new(0);
/// How many running statements hold more than their own share now: while none does, [`poll`] costs
/// one load.
static OVER: AtomicUsize = AtomicUsize::new(0);
/// The most every running statement held together since [`take_peak`] last read it.
static PEAK: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// The account of the statement this thread runs.
    static CURRENT: Cell<usize> = const { Cell::new(NONE) };
}

/// The counted blocks: an open-addressed table keyed by address (`0`: empty), with the size and the
/// owner (account and generation) of each. Changed only under [`LOCK`].
static ADDR: [AtomicUsize; BLOCKS] = [const { AtomicUsize::new(0) }; BLOCKS];
static SIZE: [AtomicUsize; BLOCKS] = [const { AtomicUsize::new(0) }; BLOCKS];
static OWNER: [AtomicU64; BLOCKS] = [const { AtomicU64::new(0) }; BLOCKS];
static LOCK: AtomicBool = AtomicBool::new(false);
static SPARE_USIZE: AtomicUsize = AtomicUsize::new(0);
static SPARE_U64: AtomicU64 = AtomicU64::new(0);

/// Set what one statement's counted blocks, and every running statement's together, may hold
/// (`0`: no share). Past either, [`room_for`] and [`within_share`] refuse.
pub fn set_large_block_shares(statement: usize, total: usize) {
    STATEMENT_SHARE.store(statement, Ordering::Relaxed);
    TOTAL_SHARE.store(total, Ordering::Relaxed);
}

/// A statement asked for more than its share of large blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    /// What it, or every running statement together, holds now.
    pub held: usize,
    /// The bytes it asked for more.
    pub asked: usize,
    /// The share it would pass.
    pub share: usize,
    /// Whether the share is every running statement's, not its own.
    pub shared: bool,
}

/// Whether the statement this thread runs may hold `bytes` more in a block of its own: a value it is
/// about to make, a copy it is about to take. A smaller ask than [`LARGE_BLOCK`] is never refused.
pub fn room_for(bytes: usize) -> Result<(), Refused> {
    if bytes < LARGE_BLOCK {
        return Ok(());
    }
    check(bytes)
}

/// Whether the statement this thread runs, and every running statement together, still hold no more
/// than their shares.
pub fn within_share() -> Result<(), Refused> {
    check(0)
}

/// Count `held` bytes kept in blocks too small to count one by one as one large block, while the
/// guard returned lives.
///
/// What the statement this thread runs is about to hold that way (a document read into a tree of
/// small blocks), with `beside` bytes it is about to hold in large blocks that are counted as they
/// are made, is refused like blocks of that size ([`room_for`]) when the statement, or every running
/// statement, has no room for them. Less than [`LARGE_BLOCK`] in all is neither refused nor counted.
pub fn hold(held: usize, beside: usize) -> Result<Held, Refused> {
    let asked = held.saturating_add(beside);
    if asked < LARGE_BLOCK {
        return Ok(Held(None));
    }
    check(asked)?;
    let current = CURRENT.try_with(Cell::get).unwrap_or(NONE);
    let Some(account) = ACCOUNT.get(current) else {
        return Ok(Held(None));
    };
    if held == 0 {
        return Ok(Held(None));
    }
    lock();
    let generation = account.generation.load(Ordering::Relaxed);
    let before = account.held.fetch_add(held, Ordering::Relaxed);
    let total = HELD.fetch_add(held, Ordering::Relaxed).saturating_add(held);
    PEAK.fetch_max(total, Ordering::Relaxed);
    crossed(before, before.saturating_add(held));
    unlock();
    Ok(Held(Some((held, owner(current, generation)))))
}

/// What [`hold`] counts, until it drops.
#[derive(Debug)]
#[must_use = "the bytes are counted only while the guard lives"]
pub struct Held(Option<(usize, u64)>);

impl Held {
    /// A guard that counts nothing.
    pub const fn nothing() -> Self {
        Self(None)
    }

    /// The bytes it counts.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.0.map_or(0, |(bytes, _)| bytes)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some((bytes, owner)) = self.0.take() {
            lock();
            release(bytes, owner);
            unlock();
        }
    }
}

/// Whether the statement this thread runs still holds no more than its own share.
///
/// What a stage asks as it goes (the cooperative checks of [`crate::cancel::check`], a spilling
/// stage's admission): one load while no running statement is past its share.
#[inline]
pub fn poll() -> Result<(), Refused> {
    if OVER.load(Ordering::Relaxed) == 0 {
        return Ok(());
    }
    let share = STATEMENT_SHARE.load(Ordering::Relaxed);
    let held = held_by_statement();
    if share != 0 && held > share {
        return Err(Refused {
            held,
            asked: 0,
            share,
            shared: false,
        });
    }
    Ok(())
}

impl From<Refused> for crate::error::Error {
    fn from(refused: Refused) -> Self {
        let Refused {
            held,
            asked,
            share,
            shared,
        } = refused;
        Self::Core(nusadb_core::Error::OutOfMemory(if shared {
            format!(
                "the memory the running statements hold in large blocks (values, rows, documents \
                 and write buffers of a megabyte or more) would pass their share of {share} bytes \
                 ({held} bytes held, {asked} more asked); run the statement again later, or raise \
                 --mem-budget"
            )
        } else {
            format!(
                "the memory this statement holds in large blocks (values, rows, documents and \
                 write buffers of a megabyte or more) would pass its share of {share} bytes \
                 ({held} bytes held, {asked} more asked); make fewer large values at once, change \
                 fewer rows in one statement, or raise --mem-budget"
            )
        }))
    }
}

/// Note that an account went from holding `before` to `after` (under the lock): count it in [`OVER`]
/// while it is past the statement share.
fn crossed(before: usize, after: usize) {
    let share = STATEMENT_SHARE.load(Ordering::Relaxed);
    if share == 0 {
        return;
    }
    let over = OVER.load(Ordering::Relaxed);
    if before <= share && after > share {
        OVER.store(over.saturating_add(1), Ordering::Relaxed);
    } else if before > share && after <= share {
        OVER.store(over.saturating_sub(1), Ordering::Relaxed);
    }
}

fn check(bytes: usize) -> Result<(), Refused> {
    let statement = STATEMENT_SHARE.load(Ordering::Relaxed);
    let total = TOTAL_SHARE.load(Ordering::Relaxed);
    if statement == 0 && total == 0 {
        return Ok(());
    }
    decide(
        held_by_statement(),
        HELD.load(Ordering::Relaxed),
        bytes,
        statement,
        total,
    )
}

/// Whether `bytes` more fit beside what the statement (`held`) and every running statement
/// (`total_held`) hold, under the shares `statement` and `total` (`0`: none).
const fn decide(
    held: usize,
    total_held: usize,
    bytes: usize,
    statement: usize,
    total: usize,
) -> Result<(), Refused> {
    if statement != 0 && held.saturating_add(bytes) > statement {
        return Err(Refused {
            held,
            asked: bytes,
            share: statement,
            shared: false,
        });
    }
    if total != 0 && total_held.saturating_add(bytes) > total {
        return Err(Refused {
            held: total_held,
            asked: bytes,
            share: total,
            shared: true,
        });
    }
    Ok(())
}

/// What the statement this thread runs holds in counted blocks.
#[must_use]
pub fn held_by_statement() -> usize {
    CURRENT
        .try_with(Cell::get)
        .ok()
        .and_then(|current| ACCOUNT.get(current))
        .map_or(0, |account| account.held.load(Ordering::Relaxed))
}

/// What every running statement holds in counted blocks.
#[must_use]
pub fn held_by_statements() -> usize {
    HELD.load(Ordering::Relaxed)
}

/// The most every running statement held together in counted blocks since the last call, which
/// starts the next count from what they hold now.
pub fn take_peak() -> usize {
    PEAK.swap(HELD.load(Ordering::Relaxed), Ordering::Relaxed)
}

/// Count the large blocks this thread allocates against a statement until the returned guard drops.
///
/// Inside a statement already counted (a statement a routine runs), the blocks count against that
/// one.
#[must_use]
pub fn enter() -> Entered {
    if CURRENT.try_with(Cell::get).unwrap_or(NONE) != NONE {
        return Entered(None);
    }
    for _ in 0..ACCOUNTS {
        let index = NEXT_ACCOUNT.fetch_add(1, Ordering::Relaxed) % ACCOUNTS;
        if let Some(account) = ACCOUNT.get(index)
            && account
                .taken
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            if CURRENT.try_with(|c| c.set(index)).is_err() {
                account.taken.store(false, Ordering::Release);
                return Entered(None);
            }
            return Entered(Some(index));
        }
    }
    Entered(None)
}

/// The statement this thread runs, for a worker thread it starts to count against ([`Lent::join`]).
#[derive(Debug, Clone, Copy)]
pub struct Lent(usize);

/// The statement this thread runs, lent to a worker thread that runs part of it. The worker must
/// end before the statement does.
#[must_use]
pub fn lend() -> Lent {
    Lent(CURRENT.try_with(Cell::get).unwrap_or(NONE))
}

impl Lent {
    /// Count the large blocks this thread allocates against the lent statement until the returned
    /// guard drops.
    #[must_use]
    pub fn join(self) -> Joined {
        Joined(CURRENT.try_with(|c| c.replace(self.0)).unwrap_or(NONE))
    }
}

/// Ends what [`Lent::join`] started.
#[derive(Debug)]
pub struct Joined(usize);

impl Drop for Joined {
    fn drop(&mut self) {
        let _ = CURRENT.try_with(|c| c.set(self.0));
    }
}

/// Ends the count [`enter`] started.
#[derive(Debug)]
pub struct Entered(Option<usize>);

impl Drop for Entered {
    fn drop(&mut self) {
        let Some(index) = self.0 else {
            return;
        };
        let _ = CURRENT.try_with(|c| c.set(NONE));
        let Some(account) = ACCOUNT.get(index) else {
            return;
        };
        // Only this thread adds to the account, and frees elsewhere only lower it: once it holds
        // nothing, no live block names this generation and it can be used again as it is.
        if account.held.load(Ordering::Relaxed) != 0 {
            lock();
            account.generation.fetch_add(1, Ordering::Relaxed);
            let held = account.held.swap(0, Ordering::Relaxed);
            HELD.fetch_sub(held, Ordering::Relaxed);
            crossed(held, 0);
            unlock();
        }
        account.taken.store(false, Ordering::Release);
    }
}

fn lock() {
    while LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        std::hint::spin_loop();
    }
}

fn unlock() {
    LOCK.store(false, Ordering::Release);
}

fn addr_at(slot: usize) -> &'static AtomicUsize {
    ADDR.get(slot & BLOCK_MASK).unwrap_or(&SPARE_USIZE)
}

fn size_at(slot: usize) -> &'static AtomicUsize {
    SIZE.get(slot & BLOCK_MASK).unwrap_or(&SPARE_USIZE)
}

fn owner_at(slot: usize) -> &'static AtomicU64 {
    OWNER.get(slot & BLOCK_MASK).unwrap_or(&SPARE_U64)
}

/// The slot an address is looked up from.
const fn home(addr: usize) -> usize {
    ((addr as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 49) as usize & BLOCK_MASK
}

const fn owner(index: usize, generation: u64) -> u64 {
    ((index as u64) << 48) | (generation & 0xFFFF_FFFF_FFFF)
}

/// Record a block under `owner` (under the lock): `false` when the table is full.
fn insert(addr: usize, size: usize, owner: u64) -> bool {
    let start = home(addr);
    for step in 0..BLOCKS {
        let slot = (start + step) & BLOCK_MASK;
        if addr_at(slot).load(Ordering::Relaxed) == 0 {
            addr_at(slot).store(addr, Ordering::Relaxed);
            size_at(slot).store(size, Ordering::Relaxed);
            owner_at(slot).store(owner, Ordering::Relaxed);
            return true;
        }
    }
    false
}

/// Forget the block at `addr` (under the lock), returning its size and owner, and close the gap it
/// leaves so every other block stays reachable from its home slot.
fn remove(addr: usize) -> Option<(usize, u64)> {
    let start = home(addr);
    let mut found = None;
    for step in 0..BLOCKS {
        let slot = (start + step) & BLOCK_MASK;
        let here = addr_at(slot).load(Ordering::Relaxed);
        if here == 0 {
            return None;
        }
        if here == addr {
            found = Some(slot);
            break;
        }
    }
    let mut hole = found?;
    let taken = (
        size_at(hole).load(Ordering::Relaxed),
        owner_at(hole).load(Ordering::Relaxed),
    );
    let mut next = hole;
    loop {
        next = (next + 1) & BLOCK_MASK;
        let moved = addr_at(next).load(Ordering::Relaxed);
        if moved == 0 || next == hole {
            break;
        }
        let from = home(moved);
        // The block at `next` stays where it is when its home lies after the hole, up to `next`.
        let stays = if hole <= next {
            hole < from && from <= next
        } else {
            hole < from || from <= next
        };
        if !stays {
            addr_at(hole).store(moved, Ordering::Relaxed);
            size_at(hole).store(size_at(next).load(Ordering::Relaxed), Ordering::Relaxed);
            owner_at(hole).store(owner_at(next).load(Ordering::Relaxed), Ordering::Relaxed);
            hole = next;
        }
    }
    addr_at(hole).store(0, Ordering::Relaxed);
    Some(taken)
}

/// Count a block just allocated against the statement this thread runs, if any.
fn note_alloc(addr: usize, size: usize) {
    let current = CURRENT.try_with(Cell::get).unwrap_or(NONE);
    let Some(account) = ACCOUNT.get(current) else {
        return;
    };
    lock();
    let generation = account.generation.load(Ordering::Relaxed);
    if insert(addr, size, owner(current, generation)) {
        let before = account.held.fetch_add(size, Ordering::Relaxed);
        let total = HELD.fetch_add(size, Ordering::Relaxed).saturating_add(size);
        PEAK.fetch_max(total, Ordering::Relaxed);
        crossed(before, before.saturating_add(size));
    }
    unlock();
}

/// Stop counting the block at `addr`, about to be freed or moved; returns what it was counted as.
fn note_free(addr: usize) -> Option<(usize, u64)> {
    lock();
    let removed = remove(addr);
    if let Some((size, owner)) = removed {
        release(size, owner);
    }
    unlock();
    removed
}

/// Take `size` off the account `owner` names, if that statement still runs (under the lock).
fn release(size: usize, owner: u64) {
    let index = (owner >> 48) as usize;
    if let Some(account) = ACCOUNT.get(index)
        && account.generation.load(Ordering::Relaxed) & 0xFFFF_FFFF_FFFF == owner & 0xFFFF_FFFF_FFFF
    {
        let before = account.held.fetch_sub(size, Ordering::Relaxed);
        HELD.fetch_sub(size, Ordering::Relaxed);
        crossed(before, before.saturating_sub(size));
    }
}

/// Count `size` again against `owner` for the block at `addr` (a move that failed).
fn restore(addr: usize, size: usize, owner: u64) {
    lock();
    let index = (owner >> 48) as usize;
    if let Some(account) = ACCOUNT.get(index)
        && account.generation.load(Ordering::Relaxed) & 0xFFFF_FFFF_FFFF == owner & 0xFFFF_FFFF_FFFF
        && insert(addr, size, owner)
    {
        let before = account.held.fetch_add(size, Ordering::Relaxed);
        HELD.fetch_add(size, Ordering::Relaxed);
        crossed(before, before.saturating_add(size));
    }
    unlock();
}

/// A process allocator that counts the large blocks running statements allocate (see the module
/// documentation) and otherwise passes every call to `A`.
#[derive(Debug)]
pub struct Counted<A>(pub A);

// SAFETY: every call is passed to the wrapped allocator with the arguments it was given, and what
// it returns is returned unchanged; the bookkeeping beside it allocates nothing.
unsafe impl<A: GlobalAlloc> GlobalAlloc for Counted<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract for `alloc` is passed on unchanged.
        let ptr = unsafe { self.0.alloc(layout) };
        if layout.size() >= LARGE_BLOCK && !ptr.is_null() {
            note_alloc(ptr as usize, layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract for `alloc_zeroed` is passed on unchanged.
        let ptr = unsafe { self.0.alloc_zeroed(layout) };
        if layout.size() >= LARGE_BLOCK && !ptr.is_null() {
            note_alloc(ptr as usize, layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() >= LARGE_BLOCK {
            // Before the block is freed, so no other thread can be handed its address meanwhile.
            note_free(ptr as usize);
        }
        // SAFETY: the caller's contract for `dealloc` is passed on unchanged.
        unsafe { self.0.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let was = if layout.size() >= LARGE_BLOCK {
            note_free(ptr as usize)
        } else {
            None
        };
        // SAFETY: the caller's contract for `realloc` is passed on unchanged.
        let moved = unsafe { self.0.realloc(ptr, layout, new_size) };
        if moved.is_null() {
            // The block is still where it was, as large as it was.
            if let Some((size, owner)) = was {
                restore(ptr as usize, size, owner);
            }
        } else if new_size >= LARGE_BLOCK {
            note_alloc(moved as usize, new_size);
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the tests that change the shared table and shares.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn addresses_colliding(count: usize) -> Vec<usize> {
        // Addresses that share one home slot, the case the gap closing has to get right.
        let mut out = Vec::new();
        let want = home(0x10_0000);
        let mut addr = 0x10_0000usize;
        while out.len() < count {
            if home(addr) == want {
                out.push(addr);
            }
            addr += 0x1000;
        }
        out
    }

    #[test]
    fn a_block_removed_from_a_run_leaves_the_others_reachable() {
        let _serial = SERIAL.lock().unwrap();
        let addrs = addresses_colliding(6);
        lock();
        for (i, addr) in addrs.iter().enumerate() {
            assert!(insert(*addr, 1000 + i, 7));
        }
        // Remove from the middle, the front and the end of the run; the rest stay found.
        assert_eq!(remove(addrs[2]), Some((1002, 7)));
        assert_eq!(remove(addrs[0]), Some((1000, 7)));
        assert_eq!(remove(addrs[5]), Some((1005, 7)));
        assert_eq!(remove(addrs[2]), None);
        for (i, addr) in addrs.iter().enumerate() {
            if ![0, 2, 5].contains(&i) {
                assert_eq!(remove(*addr), Some((1000 + i, 7)), "{i}");
            }
        }
        unlock();
    }

    #[test]
    fn a_statement_counts_its_blocks_until_it_ends() {
        let _serial = SERIAL.lock().unwrap();
        let entered = enter();
        let index = CURRENT.with(Cell::get);
        assert_ne!(index, NONE);
        note_alloc(0x7000_0000, 4 * LARGE_BLOCK);
        note_alloc(0x7100_0000, 4 * LARGE_BLOCK);
        assert_eq!(held_by_statement(), 8 * LARGE_BLOCK);
        note_free(0x7000_0000);
        assert_eq!(held_by_statement(), 4 * LARGE_BLOCK);
        // A nested statement counts against the one it runs in.
        drop(enter());
        assert_eq!(CURRENT.with(Cell::get), index);
        drop(entered);
        assert_eq!(CURRENT.with(Cell::get), NONE);
        assert_eq!(held_by_statement(), 0);
        // The block the statement left behind no longer counts when it is freed later.
        let before = held_by_statements();
        note_free(0x7100_0000);
        assert_eq!(held_by_statements(), before);
    }

    /// A refusal names what was counted: every block of a megabyte or more, a value's, a row's, a
    /// document's or a transaction's write buffer, not the values alone.
    #[test]
    fn a_refusal_names_the_large_blocks_it_counts() {
        for shared in [false, true] {
            let text = crate::error::Error::from(Refused {
                held: 7,
                asked: 8,
                share: 9,
                shared,
            })
            .to_string();
            assert!(text.contains("in large blocks"), "{text}");
            assert!(
                text.contains("write buffers of a megabyte or more"),
                "{text}"
            );
            assert!(
                text.contains("share of 9 bytes (7 bytes held, 8 more asked)"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_statement_and_every_statement_answer_to_their_shares() {
        let m = LARGE_BLOCK;
        assert!(decide(8 * m, 8 * m, 2 * m, 10 * m, 0).is_ok());
        let own = decide(8 * m, 8 * m, 3 * m, 10 * m, 0).unwrap_err();
        assert!(!own.shared);
        assert_eq!((own.held, own.asked, own.share), (8 * m, 3 * m, 10 * m));
        // Within its own share, past what every statement may hold together.
        let all = decide(m, 9 * m, 2 * m, 10 * m, 10 * m).unwrap_err();
        assert!(all.shared);
        assert_eq!(all.held, 9 * m);
        // Holding exactly the share is within it; no share refuses nothing.
        assert!(decide(10 * m, 10 * m, 0, 10 * m, 10 * m).is_ok());
        assert!(decide(usize::MAX, usize::MAX, usize::MAX, 0, 0).is_ok());
    }

    #[test]
    fn a_block_grown_by_the_allocator_is_counted_at_its_new_size() {
        let _serial = SERIAL.lock().unwrap();
        let alloc = Counted(std::alloc::System);
        let entered = enter();
        let start = held_by_statement();
        let small = Layout::from_size_align(4096, 8).unwrap();
        // SAFETY: the layouts are valid and every block is freed with the layout it has.
        unsafe {
            let ptr = alloc.alloc(small);
            assert_eq!(held_by_statement(), start);
            let grown = alloc.realloc(ptr, small, 3 * LARGE_BLOCK);
            assert_eq!(held_by_statement(), start + 3 * LARGE_BLOCK);
            let big = Layout::from_size_align(3 * LARGE_BLOCK, 8).unwrap();
            let regrown = alloc.realloc(grown, big, 5 * LARGE_BLOCK);
            assert_eq!(held_by_statement(), start + 5 * LARGE_BLOCK);
            let shrunk = alloc.realloc(
                regrown,
                Layout::from_size_align(5 * LARGE_BLOCK, 8).unwrap(),
                100,
            );
            assert_eq!(held_by_statement(), start);
            alloc.dealloc(shrunk, Layout::from_size_align(100, 8).unwrap());
            let zeroed = alloc.alloc_zeroed(big);
            assert_eq!(held_by_statement(), start + 3 * LARGE_BLOCK);
            alloc.dealloc(zeroed, big);
        }
        assert_eq!(held_by_statement(), start);
        drop(entered);
    }
}
