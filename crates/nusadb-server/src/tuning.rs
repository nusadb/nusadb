//! RAM-aware auto-tuning of the engine's memory knobs (model + derivation).
//!
//! NusaDB's defaults are permissive — `work_mem = 0` (unbounded) and spill off — which is fine on a
//! big host but makes a large analytic query OOM-prone on a small one (the cloud free-tier 1 vCPU /
//! 1 GB target). The spill-to-disk machinery is the cure, but only if it is *on by default*
//! and the per-query budget is *bounded*. This module turns one input — a total **memory budget** —
//! into safe knob values so graceful degradation is the out-of-the-box behaviour.
//!
//! # The allocation model
//!
//! The budget is shared by the statements of every connection and the engine's resident pages and
//! MVCC version metadata. The work memory of one executor stage is the budget's work share divided
//! among the connections; the engine keeps the page share:
//!
//! ```text
//!   work_mem × max_connections   ≤  80% budget   (the stage memory of every session at its cap)
//!   engine pages + version store + overhead   ≈  60% budget
//! ```
//!
//! The two shares overlap on purpose: every session holding a stage at its cap while the page cache
//! is full is not the common case, and a smaller work share makes ordinary large statements on a
//! host with room spill (and run slower) for nothing. What bounds memory is that each stage spills
//! past `work_mem`, or is refused with `53200` where it cannot, so no statement grows with its
//! input; the page cache evicts on its own. Spill is enabled with `work_mem` as its threshold.
//! (The removed predecessor engine also took a write-buffer flush threshold and a footprint cap from this
//! budget; the btree engine has no such knobs — its version-store reclamation is the purge
//! scheduler, wired at the composition root.)
//!
//! All arithmetic is integer (`budget / 100 * pct`) so there is no float rounding or cast in the
//! derivation.

#![allow(
    clippy::redundant_pub_crate,
    reason = "this is a private module of the server binary; its items are `pub(crate)` so the \
              crate root (main.rs) can use them, which `unreachable_pub` requires — the two lints \
              are mutually exclusive here"
)]

/// Knob values derived from a memory budget. Bytes throughout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DerivedKnobs {
    /// Per-query work-memory cap (also the spill threshold). A blocking operator over this spills.
    pub(crate) work_mem: usize,
    /// Default per-transaction uncommitted-write ceiling (`--max-txn-write-bytes`): a single
    /// transaction whose buffered writes exceed this is failed loudly instead of growing the
    /// process until the host OOM-kills every client. Derived as 25% of the budget, floored at
    /// [`TXN_WRITE_FLOOR`], so one runaway bulk transaction cannot take the server down. This is a
    /// *per-transaction* bound, not a global one; an explicit `--max-txn-write-bytes` overrides it.
    pub(crate) max_txn_write_bytes: usize,
    /// Default global resident-memory ceiling (`--max-resident-bytes`) for the in-memory page store:
    /// once its total footprint reaches this, a row insert is failed loudly instead of the store
    /// growing until the host OOM-kills the server. Unlike [`max_txn_write_bytes`](Self::max_txn_write_bytes)
    /// (one in-flight transaction) this bounds *committed-resident* data across the whole store —
    /// the streamed-bulk-load case that accumulates past the per-transaction ceiling. Derived from
    /// the engine's ~60% page share of the budget by first reserving the parse buffer a bulk load
    /// holds alongside the store ([`max_copy_bytes`](Self::max_copy_bytes)), then dividing what's left
    /// by [`RESIDENT_RSS_FACTOR`] (the meter counts logical page bytes, but the real footprint runs
    /// larger), floored at [`RESIDENT_FLOOR`]. So the committed real footprint plus the parse buffer
    /// stay within the share and the ceiling trips before the OS kills the process, while leaving
    /// non-bulk workloads room; an explicit `--max-resident-bytes` overrides it.
    pub(crate) max_resident_bytes: usize,
    /// Default cap on the bytes the wire layer buffers for one `COPY ... FROM STDIN` before loading
    /// it (`--copy-max-bytes` when left unset). That buffer is transient and, unlike the two write
    /// ceilings above, is not charged against the store, so a fixed cap plus a near-full resident
    /// store can together exceed RAM on a memory-constrained host and get the process OOM-killed
    /// before the load's own inserts are rejected. Derived as 20% of the budget so it scales with the
    /// host, capped at [`COPY_MAX_CEILING`] (the historical fixed default, kept for roomy hosts) and
    /// floored at [`COPY_MAX_FLOOR`] so a small host still accepts a routine load; an explicit
    /// `--copy-max-bytes` (including `0` for unbounded) overrides it.
    pub(crate) max_copy_bytes: usize,
}

/// Floor for the per-query work-memory cap: below this, sort/agg/join become impractically spill-
/// bound, so a very small budget × many connections clamps here (and over-commits the work pool —
/// the caller logs a warning when that happens).
const WORK_MEM_FLOOR: usize = 1 << 20; // 1 MiB

/// Floor for the derived per-transaction write ceiling: below this a legitimate medium transaction
/// (a moderate bulk load) would be rejected, so a small budget clamps the ceiling up to here rather
/// than throttling normal work. 128 MiB leaves comfortable room while still bounding the multi-GB
/// runaways the ceiling exists to stop.
const TXN_WRITE_FLOOR: usize = 128 << 20; // 128 MiB

/// Floor for the derived global resident-memory ceiling: below this a legitimate small dataset would
/// be rejected, so a small budget clamps the ceiling up to here rather than throttling normal work.
/// 256 MiB holds a comfortably large in-memory dataset while still bounding the multi-GB runaway a
/// bulk load can become on a memory-constrained host.
const RESIDENT_FLOOR: usize = 256 << 20; // 256 MiB

/// How much larger the real resident-memory footprint runs than the logical page bytes the engine
/// meters when it decides whether to accept a write: allocator overhead, MVCC version chains, index
/// nodes, and fragmentation the logical count does not see. The derived resident ceiling is divided
/// by this so the logical ceiling trips while the real footprint is still within the budget — a
/// graceful reject beats an out-of-memory kill. Measured at roughly 2x for the committed store; the
/// separate transient buffer a bulk load holds (its parse buffer) is reserved explicitly in the
/// resident ceiling rather than folded into this factor.
const RESIDENT_RSS_FACTOR: usize = 2;

/// Upper bound for the derived single-`COPY` buffer cap: the historical fixed default. A host with
/// ample RAM keeps this cap; only a smaller budget derives a lower one.
const COPY_MAX_CEILING: usize = 1 << 30; // 1 GiB

/// Floor for the derived single-`COPY` buffer cap: below this a routine bulk load would be split
/// needlessly, so a small budget clamps up to here rather than throttling normal loads.
const COPY_MAX_FLOOR: usize = 64 << 20; // 64 MiB

/// Derive the memory knobs from `budget` (bytes) and the configured `max_connections`.
///
/// `max_connections` is treated as at least 1. Uses the percentages in the module-level allocation
/// model; the per-stage `work_mem` is `80% budget / max_connections`, floored at [`WORK_MEM_FLOOR`],
/// and the per-transaction write ceiling is `25% budget`, floored at [`TXN_WRITE_FLOOR`].
#[must_use]
pub(crate) fn derive(budget: usize, max_connections: usize) -> DerivedKnobs {
    let conns = max_connections.max(1);
    let work_pool = budget / 100 * 80;
    let work_mem = (work_pool / conns).max(WORK_MEM_FLOOR);
    // The per-transaction write ceiling is a flat 25% of the budget (not divided per connection —
    // it bounds any *one* transaction), floored so a small budget does not reject normal work.
    let max_txn_write_bytes = (budget / 100 * 25).max(TXN_WRITE_FLOOR);
    // The single-COPY buffer cap is 20% of the budget so it scales down on a small host, then bounded
    // to [`COPY_MAX_FLOOR`, `COPY_MAX_CEILING`]: the ceiling keeps the historical 1 GiB on a roomy
    // host, the floor keeps a routine load working on a small one.
    let max_copy_bytes = (budget / 100 * 20).clamp(COPY_MAX_FLOOR, COPY_MAX_CEILING);
    // The global resident ceiling bounds committed data across the whole store. Its ~60% page share
    // of the budget is spent on real resident memory: the parse buffer a bulk load holds *alongside*
    // the store (`max_copy_bytes`), which is byte-for-byte real, plus the committed pages, whose real
    // footprint runs about [`RESIDENT_RSS_FACTOR`]x the logical bytes the engine meters. So reserve
    // the parse buffer out of the share first, then divide what's left by the factor to get the
    // logical ceiling: committed real footprint (`ceiling * factor`) plus the parse buffer then fits
    // the share, so the ceiling trips (a graceful reject) before the OS kills the process — while
    // still leaving normal non-bulk workloads room. Floored so a small budget does not reject normal
    // work.
    let max_resident_bytes = ((budget / 100 * 60).saturating_sub(max_copy_bytes)
        / RESIDENT_RSS_FACTOR)
        .max(RESIDENT_FLOOR);
    DerivedKnobs {
        work_mem,
        max_txn_write_bytes,
        max_resident_bytes,
        max_copy_bytes,
    }
}

/// Whether the derived per-query `work_mem` was forced up to the floor, so the worst-case work pool
/// (`work_mem × max_connections`) over-commits its 80% share of `budget`. The caller warns when this
/// holds: on a tiny budget with many connections, concurrent large queries can still exceed the
/// budget — the operator should lower `--max-connections` or raise `--mem-budget`.
#[must_use]
pub(crate) fn work_pool_overcommits(
    knobs: DerivedKnobs,
    budget: usize,
    max_connections: usize,
) -> bool {
    let conns = max_connections.max(1);
    knobs.work_mem.saturating_mul(conns) > budget / 100 * 80
}

/// Detect the memory budget available to this process, in bytes.
///
/// On Linux this is `min(host RAM, cgroup memory limit)` — the cgroup limit is what actually bounds a
/// container, and on a cloud free-tier it is usually far below host RAM, so ignoring it would
/// over-commit and invite the OOM killer. On macOS it is the physical memory (`hw.memsize`), on
/// Windows the total physical memory `GlobalMemoryStatusEx` reports. Returns `None` when no budget
/// can be determined (another platform, or the source unreadable); the caller then leaves
/// auto-tuning off and honours only explicit flags.
#[must_use]
#[allow(
    clippy::missing_const_for_fn,
    reason = "reads the platform's memory size (not const); the lint only fires on the stub of a \
              platform with no source, which trivially returns None"
)]
pub(crate) fn detect_budget() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let host = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| parse_meminfo_total(&s));
        let cgroup = detect_cgroup_limit();
        match (host, cgroup) {
            (Some(h), Some(c)) => Some(h.min(c)),
            (Some(v), None) | (None, Some(v)) => Some(v),
            (None, None) => None,
        }
    }
    #[cfg(target_os = "macos")]
    {
        macos_physical_memory()
    }
    #[cfg(windows)]
    {
        windows_physical_memory()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// The physical memory of a macOS host, from the `hw.memsize` sysctl.
#[cfg(target_os = "macos")]
fn macos_physical_memory() -> Option<usize> {
    let mut bytes: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `hw.memsize` is a 64-bit integer. The name is a NUL-terminated C string, `bytes` is a
    // writable `u64` whose size `len` holds, and no new value is passed (null pointer, length 0).
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len != std::mem::size_of::<u64>() || bytes == 0 {
        return None;
    }
    usize::try_from(bytes).ok()
}

/// The total physical memory of a Windows host, from `GlobalMemoryStatusEx`.
#[cfg(windows)]
fn windows_physical_memory() -> Option<usize> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).ok()?,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };
    // SAFETY: `status` is a writable `MEMORYSTATUSEX` whose `dwLength` holds its size, as the call
    // requires; it is only written during the call.
    let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) };
    if ok == 0 || status.ullTotalPhys == 0 {
        return None;
    }
    usize::try_from(status.ullTotalPhys).ok()
}

/// The cgroup memory limit (v2 `memory.max`, then v1 `memory.limit_in_bytes`), or `None` if neither
/// is present or both are "unlimited".
#[cfg(target_os = "linux")]
fn detect_cgroup_limit() -> Option<usize> {
    const V2: &str = "/sys/fs/cgroup/memory.max";
    const V1: &str = "/sys/fs/cgroup/memory/memory.limit_in_bytes";
    for path in [V2, V1] {
        if let Ok(contents) = std::fs::read_to_string(path)
            && let Some(limit) = parse_cgroup_limit(&contents)
        {
            return Some(limit);
        }
    }
    None
}

/// Parse `MemTotal:` (in kB) from `/proc/meminfo` contents into bytes.
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo_total(contents: &str) -> Option<usize> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: usize = rest.split_whitespace().next()?.parse().ok()?;
            return kb.checked_mul(1024);
        }
    }
    None
}

/// Parse a cgroup memory-limit file. `"max"` (v2) or an implausibly huge sentinel (v1's
/// `PAGE_COUNTER_MAX`-derived value, ≥ 2^53) means "unlimited" → `None`; otherwise the byte value.
#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_limit(contents: &str) -> Option<usize> {
    let trimmed = contents.trim();
    if trimmed == "max" {
        return None;
    }
    let value: usize = trimmed.parse().ok()?;
    // v1 reports a near-`u64::MAX` value when unlimited; treat anything ≥ 2^53 as no real cap.
    if value >= 1 << 53 { None } else { Some(value) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo_total() {
        let sample = "MemTotal:        1024000 kB\nMemFree:          512000 kB\n";
        assert_eq!(parse_meminfo_total(sample), Some(1_024_000 * 1024));
        assert_eq!(parse_meminfo_total("MemFree: 1 kB"), None);
        assert_eq!(parse_meminfo_total("garbage"), None);
    }

    #[test]
    fn parses_cgroup_limit() {
        assert_eq!(parse_cgroup_limit("1073741824\n"), Some(1_073_741_824));
        assert_eq!(parse_cgroup_limit("max\n"), None); // v2 unlimited
        assert_eq!(parse_cgroup_limit("9223372036854771712"), None); // v1 ~unlimited sentinel
        assert_eq!(parse_cgroup_limit("not-a-number"), None);
    }

    #[test]
    fn derivation_respects_the_allocation_model() {
        // At 1 GiB / 25 connections the controllable resident total stays within budget and work_mem
        // is small enough that large queries spill.
        let budget = 1 << 30; // 1 GiB
        let k = derive(budget, 25);
        assert!(k.work_mem >= WORK_MEM_FLOOR);
        // Worst case (all connections at their cap) must stay within the work pool's budget share.
        let worst = k.work_mem * 25;
        assert!(
            worst <= budget / 100 * 80,
            "worst-case work pool {worst} exceeds its share of budget {budget}"
        );
        assert!(!work_pool_overcommits(k, budget, 25));
    }

    #[test]
    fn large_budget_does_not_starve_work_mem() {
        // On a big host the per-query budget scales up (no regression: queries are not over-throttled).
        let k = derive(64usize << 30, 25); // 64 GiB
        assert!(
            k.work_mem > 100 << 20,
            "work_mem should be generous on a big host"
        );
    }

    #[test]
    fn tiny_budget_clamps_and_flags_overcommit() {
        // 128 MiB / 400 connections: 80% / 400 ≈ 256 KiB < floor, so work_mem clamps up to the floor
        // and the worst-case pool (floor × 400) over-commits its 80% share — which must be flagged.
        let budget = 128 << 20;
        let k = derive(budget, 400);
        assert_eq!(k.work_mem, WORK_MEM_FLOOR);
        assert!(work_pool_overcommits(k, budget, 400));
    }

    /// A host's physical memory is the budget where the platform reports it (Linux, macOS,
    /// Windows): every stage then gets a derived work memory instead of the fixed default.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn the_budget_is_detected_on_this_host() {
        let budget = detect_budget().expect("a memory budget on this platform");
        assert!(budget >= 64 << 20, "{budget}");
        let k = derive(budget, 25);
        assert_eq!(k.work_mem, (budget / 100 * 80 / 25).max(WORK_MEM_FLOOR));
    }

    /// Per stage, 80% of the budget among the connections: about 33 MB at 1 GiB, about 786 MiB at
    /// 24 GiB, with 25 connections.
    #[test]
    fn the_work_memory_is_80_percent_of_the_budget_per_connection() {
        assert_eq!(derive(1 << 30, 25).work_mem, (1usize << 30) / 100 * 80 / 25);
        let big = derive(24usize << 30, 25).work_mem;
        assert!((780 << 20..790 << 20).contains(&big), "{big}");
    }

    #[test]
    fn zero_connections_is_treated_as_one() {
        let k = derive(1 << 30, 0);
        assert!(k.work_mem >= WORK_MEM_FLOOR);
    }

    #[test]
    fn derives_the_per_transaction_write_ceiling_at_25_percent_with_a_floor() {
        let ceiling = |budget: usize| derive(budget, 25).max_txn_write_bytes;
        // ~25% of the budget once above the floor (integer arithmetic, like work_mem's 80%): the
        // directive's 8 GiB→2 GiB, 64 GiB→16 GiB shape, allowing for `budget / 100 * 25` rounding.
        for &gib in &[2usize, 8, 64] {
            let budget = gib << 30;
            assert_eq!(
                ceiling(budget),
                budget / 100 * 25,
                "25% of a {gib} GiB budget"
            );
            assert!(
                ceiling(budget) > TXN_WRITE_FLOOR,
                "a {gib} GiB budget derives above the floor"
            );
        }
        // A small budget clamps up to the 128 MiB floor rather than rejecting normal work.
        assert_eq!(ceiling(512 << 20), TXN_WRITE_FLOOR, "512 MiB → floor");
        assert_eq!(ceiling(128 << 20), TXN_WRITE_FLOOR, "tiny budget → floor");
        // The ceiling bounds one transaction, so it does not depend on the connection count.
        assert_eq!(ceiling(8 << 30), derive(8 << 30, 200).max_txn_write_bytes);
    }

    #[test]
    fn derives_the_resident_ceiling_reserving_the_copy_buffer() {
        let ceiling = |budget: usize| derive(budget, 25).max_resident_bytes;
        let copy = |budget: usize| derive(budget, 25).max_copy_bytes;
        // Above the floor, the ceiling reserves the parse buffer out of the page share, then divides
        // what's left by the RSS factor.
        for &gib in &[8usize, 64] {
            let budget = gib << 30;
            let expected = ((budget / 100 * 60).saturating_sub(copy(budget)) / RESIDENT_RSS_FACTOR)
                .max(RESIDENT_FLOOR);
            assert_eq!(
                ceiling(budget),
                expected,
                "reserved-copy-buffer page share of a {gib} GiB budget"
            );
        }
        // The point of the reserve: the committed store's real footprint (~factor x the logical
        // ceiling) PLUS the parse buffer stays within the engine's ~60% page share, so a bulk load
        // rejects gracefully instead of pushing the process past the budget. (Checked above the floor.)
        for &gib in &[8usize, 16, 64] {
            let budget = gib << 30;
            let k = derive(budget, 25);
            assert!(
                k.max_resident_bytes * RESIDENT_RSS_FACTOR + k.max_copy_bytes <= budget / 100 * 60,
                "committed footprint + parse buffer exceeds the page share of a {gib} GiB budget"
            );
        }
        // A small budget clamps up to the 256 MiB floor rather than rejecting normal work.
        assert_eq!(ceiling(256 << 20), RESIDENT_FLOOR, "small budget → floor");
        // The resident ceiling bounds the whole store, so it does not depend on the connection count.
        assert_eq!(ceiling(8 << 30), derive(8 << 30, 200).max_resident_bytes);
    }

    #[test]
    fn derives_the_copy_buffer_cap_scaled_to_the_budget() {
        let copy = |budget: usize| derive(budget, 25).max_copy_bytes;
        // A roomy host keeps the historical 1 GiB cap (20% of the budget would exceed it).
        assert_eq!(
            copy(64 << 30),
            COPY_MAX_CEILING,
            "big host keeps the 1 GiB cap"
        );
        assert_eq!(copy(8 << 30), COPY_MAX_CEILING, "8 GiB: 20% > 1 GiB → cap");
        // A mid host scales the cap down to ~20% of the budget, below the fixed 1 GiB.
        let mid = 3usize << 30; // 3 GiB
        assert_eq!(copy(mid), mid / 100 * 20, "3 GiB → ~20% of the budget");
        assert!(copy(mid) < COPY_MAX_CEILING);
        // A tiny budget clamps up to the floor rather than rejecting a routine load.
        assert_eq!(copy(128 << 20), COPY_MAX_FLOOR, "tiny budget → floor");
        // The reason for scaling: the transient COPY buffer plus the resident-store ceiling must
        // leave headroom under the budget, so a bulk COPY on a constrained host is rejected
        // gracefully instead of pushing the process past the limit and being OOM-killed. (Checked on
        // budgets large enough that neither derivation hits its floor.)
        for &gib in &[2usize, 3, 4, 8] {
            let budget = gib << 30;
            let k = derive(budget, 25);
            assert!(
                k.max_copy_bytes + k.max_resident_bytes <= budget,
                "copy {} + resident {} exceeds a {gib} GiB budget",
                k.max_copy_bytes,
                k.max_resident_bytes
            );
        }
    }
}
