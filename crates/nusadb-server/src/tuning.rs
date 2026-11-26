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
//! MVCC version metadata. The statements get a work share of it, which their buffering stages
//! (sorts, hashes, windows, CTE rows) hold together; one statement holds at most a statement share,
//! and one stage at most its work memory:
//!
//! ```text
//!   work_mem          =  10% budget   (one stage; also the statement share)
//!   stages share      =  15% budget   (every running statement's stages together, as counted)
//!   server share      =  40% budget   (those stages and the collecting aggregates together)
//!   engine pages + version store + overhead   ≈  the rest
//! ```
//!
//! A stage past its work memory, or past the statement's or the server's share while it holds more
//! than a small floor, spills, so no statement grows with its input and a crowd of statements
//! together stays within the server share; a stage that cannot spill is refused with `53200` past
//! its work memory. The page cache evicts on its own. One statement on an idle host may hold a
//! tenth of the budget, which keeps ordinary large sorts, joins and windows in memory.
//!
//! The shares are of what the stages count: their rows, keys and groups at the size they estimate
//! for each. The heap those take runs larger, by the allocator's own rounding and what it keeps
//! around the blocks freed as a stage spills and fills again: measured at about 2.7 times what was
//! counted for a sort of function-built text keys under the glibc allocator, and about 2.1 times
//! under the macOS one. So the stages share is [`STAGES_SHARE_PERCENT`] of the budget as counted,
//! which holds about 40% of it in heap, and several statements sorting at once stay within the
//! budget. What a collecting aggregate (`array_agg`, `json_agg`, `string_agg`) counts is close to
//! what its values hold, so it answers to the server share only.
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
    /// Per-stage work-memory cap (also the spill threshold). A blocking operator over this spills.
    pub(crate) work_mem: usize,
    /// What the buffering stages of one statement may hold together.
    pub(crate) statement_share: usize,
    /// What the buffering stages of every running statement may hold together, as they count it.
    pub(crate) stages_share: usize,
    /// What the buffering stages and the collecting aggregates of every running statement may hold
    /// together.
    pub(crate) server_share: usize,
    /// The size limit of one value a statement makes.
    pub(crate) max_value_bytes: usize,
    /// What one statement, and every running statement together, may hold in large values: the
    /// values they make, the copies and operands those are made from, and the rows of their stages
    /// that hold such values (every heap block of a megabyte or more they allocate).
    pub(crate) large_value_share: usize,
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

/// What the buffering stages of every running statement may hold together, as they count it, in
/// percent of the budget: about 40% of it in heap (see the module documentation).
const STAGES_SHARE_PERCENT: usize = 15;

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
/// The size limit of one value is at least this, and at most 1 GiB.
const MAX_VALUE_FLOOR: usize = 64 << 20;
const MAX_VALUE_CEILING: usize = (1 << 30) - 1;

/// Derive the memory knobs from `budget` (bytes) and the configured `max_connections`.
///
/// Uses the percentages in the module-level allocation model: the per-stage `work_mem` and the
/// statement share are `10% budget`, floored at [`WORK_MEM_FLOOR`]; the stages share is
/// [`STAGES_SHARE_PERCENT`] of the budget and the server share `40% budget` (each at least one
/// statement share); the per-transaction write ceiling is `25% budget`, floored at
/// [`TXN_WRITE_FLOOR`]. The connection count does not enter: the shares bound what the
/// connections' statements hold together, however many there are.
#[must_use]
pub(crate) fn derive(budget: usize, max_connections: usize) -> DerivedKnobs {
    let _ = max_connections;
    let work_mem = (budget / 10).max(WORK_MEM_FLOOR);
    let statement_share = work_mem;
    let stages_share = (budget / 100 * STAGES_SHARE_PERCENT).max(statement_share);
    let server_share = (budget / 100 * 40).max(stages_share);
    // One value a statement makes is held with a copy or two while it is made and passed on, so a
    // quarter of the budget leaves room for them; at most 1 GiB, at least 64 MiB.
    let max_value_bytes = (budget / 4).clamp(MAX_VALUE_FLOOR, MAX_VALUE_CEILING);
    // Half the budget, and room for at least two values of the limit: a value and what it is made
    // from, or a value a stage holds while the next is made.
    let large_value_share = (budget / 2).max(max_value_bytes.saturating_mul(2));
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
        statement_share,
        stages_share,
        server_share,
        max_value_bytes,
        large_value_share,
        max_txn_write_bytes,
        max_resident_bytes,
        max_copy_bytes,
    }
}

/// Whether the derived work memory was forced up to its floor, so a statement may hold more than
/// its tenth of `budget`. The caller warns when this holds: on a tiny budget, a large statement can
/// still take a large part of it; the operator should raise `--mem-budget`.
#[must_use]
pub(crate) const fn work_pool_overcommits(knobs: DerivedKnobs, budget: usize) -> bool {
    knobs.work_mem > budget / 10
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

/// The bytes free to this process on the filesystem that holds `dir`, where the platform reports
/// them.
#[must_use]
pub(crate) fn free_disk_bytes(dir: &std::path::Path) -> Option<u64> {
    #[cfg(unix)]
    {
        unix_free_disk_bytes(dir)
    }
    #[cfg(windows)]
    {
        windows_free_disk_bytes(dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        None
    }
}

/// [`free_disk_bytes`] from `statvfs`: the blocks free to an unprivileged process.
#[cfg(unix)]
#[allow(
    clippy::useless_conversion,
    reason = "the block counts are 32-bit on some platforms and 64-bit on others"
)]
fn unix_free_disk_bytes(dir: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a NUL-terminated C string and `stat` a writable `statvfs` the call fills.
    let rc = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: the call succeeded, so it filled `stat` in.
    let stat = unsafe { stat.assume_init() };
    u64::from(stat.f_bavail).checked_mul(u64::from(stat.f_frsize))
}

/// [`free_disk_bytes`] from `GetDiskFreeSpaceExW`: the bytes free to the calling user.
#[cfg(windows)]
fn windows_free_disk_bytes(dir: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free = 0u64;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path and `free` a writable `u64`; the two other
    // results are not asked for (null pointers, which the call allows).
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &raw mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// The derived spill limit: a quarter of the space free on the spill directory's filesystem at
/// start-up, so the spill files of every running statement together leave the rest of the disk to
/// the data directory and the host. `None` where the free space is not reported (no limit).
#[must_use]
pub(crate) fn derived_spill_limit(dir: &std::path::Path) -> Option<u64> {
    free_disk_bytes(dir).map(|free| (free / 4).max(SPILL_LIMIT_FLOOR))
}

/// The derived spill limit is at least this, so a nearly full disk does not refuse every spill.
const SPILL_LIMIT_FLOOR: u64 = 64 << 20;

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
        // At 1 GiB a stage and a statement hold a tenth of the budget, the stages of all
        // statements together 15% as counted (about 40% in heap), and with the collecting
        // aggregates 40%.
        let budget = 1 << 30; // 1 GiB
        let k = derive(budget, 25);
        assert_eq!(k.work_mem, budget / 10);
        assert_eq!(k.statement_share, k.work_mem);
        assert_eq!(k.stages_share, budget / 100 * 15);
        assert!(k.stages_share > k.statement_share);
        assert!(k.stages_share < 2 * k.statement_share);
        assert_eq!(k.server_share, budget / 100 * 40);
        assert!(!work_pool_overcommits(k, budget));
    }

    #[test]
    fn large_budget_does_not_starve_work_mem() {
        // On a big host the per-stage budget scales up (no regression: queries are not over-throttled).
        let k = derive(64usize << 30, 25); // 64 GiB
        assert!(
            k.work_mem > 100 << 20,
            "work_mem should be generous on a big host"
        );
    }

    #[test]
    fn tiny_budget_clamps_and_flags_overcommit() {
        // 8 MiB: a tenth is below the floor, so work_mem clamps up to the floor, which is more than a
        // tenth of the budget, and that must be flagged.
        let budget = 8 << 20;
        let k = derive(budget, 400);
        assert_eq!(k.work_mem, WORK_MEM_FLOOR);
        assert!(work_pool_overcommits(k, budget));
    }

    /// A host's physical memory is the budget where the platform reports it (Linux, macOS,
    /// Windows): every stage then gets a derived work memory instead of the fixed default.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn the_budget_is_detected_on_this_host() {
        let budget = detect_budget().expect("a memory budget on this platform");
        assert!(budget >= 64 << 20, "{budget}");
        let k = derive(budget, 25);
        assert_eq!(k.work_mem, (budget / 10).max(WORK_MEM_FLOOR));
    }

    /// The free space of the filesystem holding the temp directory is reported, and the derived
    /// spill limit is a quarter of it.
    #[test]
    #[cfg(any(unix, windows))]
    fn the_spill_limit_is_a_quarter_of_the_free_space() {
        let dir = std::env::temp_dir();
        let free = free_disk_bytes(&dir).expect("free space of the temp directory");
        let limit = derived_spill_limit(&dir).expect("a derived spill limit");
        assert!(limit >= SPILL_LIMIT_FLOOR);
        assert!(
            limit <= (free / 4).max(SPILL_LIMIT_FLOOR) + (1 << 30),
            "{limit} of {free}"
        );
        assert!(free_disk_bytes(&dir.join("no such directory here")).is_none());
    }

    /// The size limit of one value is a quarter of the budget, at least 64 MiB and at most 1 GiB.
    #[test]
    fn the_value_limit_is_a_quarter_of_the_budget_up_to_1_gib() {
        assert_eq!(derive(512 << 20, 25).max_value_bytes, 128 << 20);
        assert_eq!(derive(1 << 30, 25).max_value_bytes, 256 << 20);
        assert_eq!(derive(2 << 30, 25).max_value_bytes, 512 << 20);
        assert_eq!(derive(4usize << 30, 25).max_value_bytes, MAX_VALUE_CEILING);
        assert_eq!(derive(24usize << 30, 25).max_value_bytes, MAX_VALUE_CEILING);
        assert_eq!(derive(128 << 20, 25).max_value_bytes, MAX_VALUE_FLOOR);
    }

    /// What statements may hold in large values is half the budget, and at least two values of the
    /// limit.
    #[test]
    fn the_large_value_share_is_half_the_budget() {
        assert_eq!(derive(512 << 20, 25).large_value_share, 256 << 20);
        assert_eq!(derive(1 << 30, 25).large_value_share, 512 << 20);
        assert_eq!(derive(2 << 30, 25).large_value_share, 1 << 30);
        assert_eq!(derive(24usize << 30, 25).large_value_share, 12usize << 30);
        assert_eq!(derive(128 << 20, 25).large_value_share, 2 * MAX_VALUE_FLOOR);
        for budget in [64usize << 20, 256 << 20, 3 << 30, 5 << 30] {
            let k = derive(budget, 25);
            assert!(k.large_value_share >= 2 * k.max_value_bytes, "{budget}");
            assert!(k.large_value_share >= budget / 2, "{budget}");
        }
    }

    #[test]
    fn the_connection_count_does_not_divide_the_work_memory() {
        assert_eq!(derive(24usize << 30, 25), derive(24usize << 30, 400));
        let big = derive(24usize << 30, 25);
        assert_eq!(big.work_mem, (24usize << 30) / 10);
        assert_eq!(big.stages_share, (24usize << 30) / 100 * 15);
        assert_eq!(big.server_share, (24usize << 30) / 100 * 40);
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
