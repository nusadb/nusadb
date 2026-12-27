//! NusaDB server binary entry point.
//!
//! The composition root: opens a durable `nusadb-btree` engine per database over the data
//! directory, binds a TCP listener, and serves clients with the Nusa Wire Protocol via
//! [`nusadb_wire::serve`]. The wire layer is async; query execution bridges to the synchronous
//! engine inside `serve`.

use std::sync::Arc;

/// Process-wide allocator. With `--features mimalloc` the whole server runs on mimalloc
/// (faster, lower-fragmentation for the engine's allocation churn); otherwise the platform
/// system allocator is used. Feature-gated so the default build pulls in no C allocator. Either
/// way the large blocks running statements allocate are counted, so one statement cannot hold more
/// large values at once than its share ([`nusadb_sql::memory`]).
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: nusadb_sql::memory::Counted<mimalloc::MiMalloc> =
    nusadb_sql::memory::Counted(mimalloc::MiMalloc);

#[cfg(not(feature = "mimalloc"))]
#[global_allocator]
static GLOBAL: nusadb_sql::memory::Counted<std::alloc::System> =
    nusadb_sql::memory::Counted(std::alloc::System);

use std::time::Duration;

mod backup;
mod database_manager;
mod tuning;

use clap::Parser;
use nusadb_wire::{AuthStore, Metrics, ServerConfig, serve_cluster_with_shutdown};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// NusaDB server.
#[derive(Debug, Parser)]
#[command(name = "nusadb-server", version = nusadb_sql::VERSION, about)]
struct Args {
    /// TCP listen address.
    #[arg(long, default_value = "0.0.0.0:5678")]
    listen: String,

    /// Data directory (holds the durable WAL).
    #[arg(long, default_value = "./data")]
    data_dir: String,

    /// Storage engine for every database in the cluster: the clustered B-link/B+tree engine
    /// (ADR 008), the sole engine. `btree` is the only accepted
    /// value; the flag remains so existing `--storage-engine btree` invocations keep working,
    /// while the removed `lsm` value fails loudly at parse. A data directory written by the
    /// removed lsm engine is refused at open with a migration hint.
    #[arg(long, value_enum, default_value = "btree")]
    storage_engine: database_manager::EngineKind,

    /// Close a connection idle for this many seconds (0 = no idle timeout).
    #[arg(long, default_value_t = 0)]
    idle_timeout: u64,

    /// On Ctrl-C, wait up to this many seconds for in-flight connections to drain before
    /// aborting them (0 = wait indefinitely).
    #[arg(long, default_value_t = 30)]
    drain_timeout: u64,

    /// Maximum concurrent connections; excess connections queue until a slot frees (0 = unlimited).
    /// Defaults to 25 (small-safe Tier-1): an unbounded default is the fastest path to OOM
    /// on a 2 GB host, since each connection costs memory and a connection storm multiplies it.
    /// Raise it on a larger host; an app that needs many connections should front the server with a
    /// pooler.
    #[arg(long, default_value_t = 25)]
    max_connections: usize,

    /// Refuse a connection past --max-connections immediately with SQLSTATE 53300
    /// (`too many clients already`, the reference engine's behaviour) instead of queueing it until a slot frees
    /// (the default). Pick this when clients run behind a pool that should retry/back off on an
    /// honest error rather than hang in the accept backlog during a connection storm.
    #[arg(long, default_value_t = false)]
    reject_excess_connections: bool,

    /// Total memory budget in bytes that drives RAM-aware auto-tuning: the engine derives
    /// a bounded per-query `work_mem`, an engine footprint cap, and
    /// turns spill-to-disk on by default, so a large query degrades gracefully instead of OOM-killing
    /// the process. `0` (the default) detects the budget: on Linux `min(host RAM, cgroup limit)`,
    /// container-aware, so a cloud free-tier limit is honoured; on macOS and Windows the physical
    /// memory. On a platform where it cannot be detected, auto-tuning is skipped and every stage
    /// keeps the default 32 MiB work memory and spill directory unless `--work-mem` / `--spill-dir`
    /// say otherwise. Set
    /// a positive value to pin the budget. Explicit `--work-mem`/`--spill-dir` override the derived
    /// values.
    #[arg(long, default_value_t = 0)]
    mem_budget: usize,

    /// Work memory in bytes of one executor stage (a sort, an aggregate, a join's build side, a
    /// CTE's rows): past it the stage spills to the spill directory, or, where it cannot, is refused
    /// with `53200`. `0` (the default) derives it from the memory budget, or uses 32 MiB when there
    /// is none.
    #[arg(long, default_value_t = 0)]
    work_mem: usize,

    /// Maintenance-memory budget in bytes for building an index: how many bytes of index entries a
    /// `CREATE INDEX` buffers before flushing a sorted batch, so a build on a large table stays
    /// bounded rather than materializing all its entries. `0` (the default) uses a built-in bound.
    /// Raise it on a larger host to build fewer, larger sorted batches (better locality).
    #[arg(long, default_value_t = 0)]
    maintenance_work_mem: usize,

    /// Stack in bytes that each statement runs on; every thread that runs statements is started
    /// with it. A statement that nests or recurses deeper than it holds (expressions, subqueries,
    /// views, CTEs, functions, triggers) is refused with `54001` "stack depth limit exceeded"
    /// rather than running out of it. `0` (the default) uses 16 MiB; any other value must lie
    /// between 2 MiB and 1 GiB. The stack is memory a statement may use: a statement that recurses
    /// deep enough uses up to this much, on every session that runs one.
    #[arg(long, default_value_t = 0, value_parser = parse_statement_stack_size)]
    statement_stack_size: usize,

    /// Directory for transient spill-to-disk files (external sort / hash join / CTE rows / DISTINCT
    /// aggregates). Unset (the default) uses `<data-dir>/tmp`. Stale files from a prior crash are
    /// swept on startup.
    #[arg(long)]
    spill_dir: Option<String>,

    /// What the spill files of every running statement may hold on disk together, in bytes. A
    /// statement whose spill would grow past it is refused with `53400`, and its files are
    /// deleted. `0` (the default) derives it: a quarter of the space free on the spill
    /// directory's filesystem at start-up (no limit where the platform does not report it).
    #[arg(long, default_value_t = 0)]
    max_spill_bytes: u64,

    /// Serve Prometheus metrics on this address (e.g. `127.0.0.1:9100`); disabled if unset.
    #[arg(long)]
    metrics_listen: Option<String>,

    /// PEM certificate chain for TLS; enables TLS when set (requires `--tls-key`).
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<String>,

    /// PEM private key for TLS (requires `--tls-cert`).
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<String>,

    /// PEM CA certificate for mutual TLS: when set, every client must present a certificate signed
    /// by this CA (requires `--tls-cert`/`--tls-key`). (mTLS)
    #[arg(long, requires = "tls_cert")]
    tls_client_ca: Option<String>,

    /// Require SCRAM-SHA-256 authentication for a `user:password` pair (repeatable). When any are
    /// given, every connection must authenticate; otherwise auth is trust-on-startup.
    #[arg(long = "auth-user", value_name = "USER:PASSWORD")]
    auth_users: Vec<String>,

    /// Cancel any statement that runs longer than this many seconds (0 = no limit). Enforced
    /// cooperatively, so the cap is approximate.
    #[arg(long, default_value_t = 0)]
    statement_timeout: u64,

    /// Drop a connection that has not finished the Startup + authentication handshake within this
    /// many seconds (0 = no limit, not recommended). Always applies, independent of
    /// `--idle-timeout`, so an unauthenticated client cannot hold a slot by stalling the handshake
    /// (slowloris). Defaults to 60.
    #[arg(long, default_value_t = 60)]
    handshake_timeout: u64,

    /// Maximum cumulative bytes buffered for a single `COPY ... FROM STDIN`; a larger load is
    /// aborted with an error rather than buffered without bound (which could OOM the server). Left
    /// unset, it auto-derives from the memory budget (about 20%, capped at 1 GiB) so the transient
    /// buffer plus the resident store cannot exceed RAM on a constrained host; with no budget it
    /// falls back to 1 GiB. Pass an explicit value to pin it (raise it on a larger host or split the
    /// load), or `0` for unbounded (not recommended).
    #[arg(long)]
    copy_max_bytes: Option<usize>,

    /// Maximum cumulative bytes one transaction may buffer for its uncommitted writes before it is
    /// failed with an honest out-of-memory error (SQLSTATE 53200) instead of being allowed to grow
    /// the process until the host OOM-kills it. Bounds a runaway single-transaction bulk
    /// `INSERT`/`UPDATE`/`DELETE` (including `INSERT ... SELECT`), so one client cannot take the
    /// whole server down. `0` (the default) derives a protective ceiling of 25% of the memory
    /// budget (floor 128 MiB) when a budget is known — the same budget `--work-mem` uses — and is
    /// unlimited only when no budget can be determined (and no `--mem-budget` is given). A
    /// non-zero value overrides the derived default. This is a *per-transaction* bound, not a global
    /// one. Complements `--work-mem` (per-query executor memory) and `--copy-max-bytes` (single COPY
    /// load).
    #[arg(long, default_value_t = 0)]
    max_txn_write_bytes: u64,

    /// Memory bound (bytes) for each database's page cache. Clean pages are evicted first, then
    /// pages changed since the last checkpoint spill to a scratch file, so table data is bounded by
    /// disk. What cannot leave memory (index entries too large for an index page and notes of
    /// entries awaiting purge) counts against it; once that reaches the bound the next insert or
    /// update fails with an out-of-memory error instead of the process growing until the host
    /// kills it. `DELETE`/`TRUNCATE` stay available so space can be freed. `0` (the default)
    /// derives a bound from the memory budget (floor 256 MiB) when a budget is known, and is
    /// unlimited only when no budget can be determined (and no `--mem-budget` is given). A non-zero
    /// value overrides the derived default.
    #[arg(long, default_value_t = 0)]
    max_resident_bytes: u64,

    /// How often (seconds) the background auto-analyze scheduler sweeps each database for tables whose
    /// planner statistics have gone stale and re-`ANALYZE`s them, so the cost-based optimizer stays
    /// accurate on a live database without a manual `ANALYZE`. `0` disables auto-analyze. Defaults to
    /// 60 seconds.
    #[arg(long, default_value_t = 60)]
    autoanalyze_interval: u64,

    /// Auto-analyze scale factor: a table is re-analyzed once its write churn since the last analyze
    /// exceeds `--autoanalyze-threshold + this * row_count` — a fraction of the table's size.
    #[arg(long, default_value_t = 0.1)]
    autoanalyze_scale: f64,

    /// Auto-analyze churn threshold: the constant floor added to the scaled part of the auto-analyze
    /// trigger (see `--autoanalyze-scale`), so small tables are not re-analyzed on trivial churn.
    #[arg(long, default_value_t = 50)]
    autoanalyze_threshold: u64,

    /// Log length (bytes) past which the background checkpoint worker folds a database's
    /// write-ahead log into a fresh checkpoint image and truncates it, so a server that never
    /// restarts keeps its log, and its eventual recovery time, bounded. The worker reuses the same
    /// checkpoint as `CHECKPOINT`, which needs a moment with no transaction active: on a busy
    /// engine it simply retries at the next interval. `0` disables the worker. Defaults to 64 MiB.
    #[arg(long, default_value_t = 64 * 1024 * 1024)]
    checkpoint_threshold_bytes: u64,

    /// How often (seconds) the background checkpoint worker checks each database's log against
    /// `--checkpoint-threshold-bytes`. `0` disables the worker. Defaults to 5 seconds.
    #[arg(long, default_value_t = 5)]
    checkpoint_interval: u64,

    /// When the log is past its threshold and the engine has refused the worker three times in
    /// a row because transactions were always active, hold new transactions for at most this
    /// many seconds so the running ones end and the checkpoint can run; a transaction held open
    /// longer than that defeats the pause and the worker tries again later. `0` never pauses
    /// (the worker only ever waits for a quiet instant). Defaults to 2 seconds.
    #[arg(long, default_value_t = 2)]
    checkpoint_max_pause: u64,

    /// How many prepared transactions (`PREPARE TRANSACTION`) may wait at once in each database
    /// for their `COMMIT PREPARED` or `ROLLBACK PREPARED`. A prepared transaction keeps its locks
    /// and holds back the reclamation of row versions it may still need until it is finished, so
    /// the cap bounds what forgotten ones can pin. `0` disables two-phase commit: `PREPARE
    /// TRANSACTION` is refused with SQLSTATE 55000. Defaults to 64.
    #[arg(long, default_value_t = nusadb_btree::DEFAULT_MAX_PREPARED_TRANSACTIONS)]
    max_prepared_transactions: usize,

    /// Archive every checkpoint's log segment and image under this directory, one subdirectory
    /// per database, so a database can later be restored to any moment the archive covers
    /// (`--restore-database`). Unset keeps no archive.
    #[arg(long)]
    wal_archive_dir: Option<String>,

    /// Instead of serving: rebuild this database as of `--restore-to-time` or `--restore-to-lsn`
    /// from `--wal-archive-dir` into its (empty) directory under the data directory, then exit.
    #[arg(long, requires = "wal_archive_dir")]
    restore_database: Option<String>,

    /// The moment to restore to: RFC 3339 in UTC (`2026-09-26T10:30:00Z`, fractional seconds
    /// allowed) or milliseconds since the Unix epoch. Every commit stamped at or before it is
    /// kept, in commit order.
    #[arg(long, conflicts_with = "restore_to_lsn", requires = "restore_database")]
    restore_to_time: Option<String>,

    /// The log position to restore to: every record at or before it is kept.
    #[arg(long, requires = "restore_database")]
    restore_to_lsn: Option<u64>,

    /// The database's current log file, appended after the archived segments, so the target may
    /// lie past the last checkpoint. Copy it from the running or stopped source first.
    #[arg(long, requires = "restore_database")]
    restore_live_log: Option<String>,

    /// Serve as a read-only standby of the primary whose `--wal-archive-dir` root this is: every
    /// database the primary archives is seeded here from its newest archived image and kept up
    /// to date from the segments the primary's checkpoints archive. Writes, CREATE DATABASE and
    /// DROP DATABASE are refused. To promote, stop the server and start it without this flag
    /// (and with a fresh `--wal-archive-dir` of its own if it should archive).
    #[arg(long, conflicts_with_all = ["restore_database", "wal_archive_dir"])]
    standby_from: Option<String>,

    /// Open each database without the checks this release makes of what an earlier release left:
    /// giving each routine and trigger a record of what it reads, and freezing the row-level
    /// security policies that read dropped objects. Without a record, a routine or trigger refuses
    /// to run, and an unfrozen policy reads whatever has been made under the names it read. For
    /// opening a database whose checks fail, to dump it or to replace or drop what they fail on;
    /// only superusers may connect while it is set. Restart without the flag afterwards.
    #[arg(long, default_value_t = false)]
    skip_upgrade_checks: bool,

    /// Take a backup of every database into this directory on a schedule: each backup is a
    /// directory named for its UTC moment, laid out like a data directory, built under a
    /// `.partial-` name and renamed only once complete. Unset takes no scheduled backups.
    #[arg(long)]
    backup_dir: Option<String>,

    /// Time between scheduled backups, in seconds (the first one is taken one interval after
    /// start-up). Defaults to a day.
    #[arg(long, default_value_t = 86_400, requires = "backup_dir")]
    backup_interval: u64,

    /// How many complete backups to keep; older ones are removed after each new one. Defaults
    /// to 7.
    #[arg(long, default_value_t = 7, requires = "backup_dir")]
    backup_keep: usize,

    /// Prune the checkpoint archive hourly to what a restore to any moment in the last this many
    /// seconds needs, and remove the archives of databases dropped before then. `0` (the
    /// default) keeps the whole archive.
    #[arg(long, default_value_t = 0, requires = "wal_archive_dir")]
    wal_archive_retain: u64,

    /// How often (seconds) a standby looks for new archived segments. Defaults to 5 seconds.
    #[arg(long, default_value_t = 5, requires = "standby_from")]
    standby_poll: u64,

    /// How long (seconds) a standby may hold new transactions while the running ones end so a
    /// segment can be applied. Defaults to 2 seconds.
    #[arg(long, default_value_t = 2, requires = "standby_from")]
    standby_max_pause: u64,

    /// Encrypt every database at rest under the master key in this file (64 hex digits; create
    /// one with `--generate-encryption-key`). The file must not be readable by others nor
    /// writable by group or others. The `NUSADB_ENCRYPTION_KEY_FILE` environment variable is the
    /// same; `NUSADB_ENCRYPTION_KEY` may hold the hex key itself. Every database of the data
    /// directory must then be encrypted under this key: one that is not, or a key that does not
    /// match, stops the server at start-up with nothing changed.
    #[arg(long, value_name = "PATH")]
    encryption_key_file: Option<String>,

    /// Instead of serving: write a new random master key to this file (created readable by its
    /// owner only, never overwritten) and exit.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["encrypt_from", "rotate_encryption_key"])]
    generate_encryption_key: Option<String>,

    /// Instead of serving: seal the data key of every database under the master key in this
    /// file instead of the current one (`--encryption-key-file`), in the data directory, the
    /// `--wal-archive-dir` and the `--backup-dir`, then exit. The data itself is not rewritten.
    /// Run it with the server stopped; run it again with the same keys to finish an interrupted
    /// rotation.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["encrypt_from", "restore_database", "standby_from"])]
    rotate_encryption_key: Option<String>,

    /// Instead of serving: copy every database of this data directory (with no server running on
    /// it) into `--data-dir`, encrypted under `--encryption-key-file`, then exit. `--data-dir` must
    /// be new or empty, or be the target of an interrupted copy from the same source under the
    /// same key, which is then written again in full. The source is checkpointed but otherwise
    /// left as it was.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["restore_database", "standby_from"])]
    encrypt_from: Option<String>,

    /// The master key of the `--encrypt-from` data directory when it is itself encrypted: the
    /// copy then gets new data keys under `--encryption-key-file`.
    #[arg(long, value_name = "PATH", requires = "encrypt_from")]
    encrypt_from_key_file: Option<String>,
}

/// The master key the flags and the environment name: `--encryption-key-file`, else
/// `NUSADB_ENCRYPTION_KEY_FILE`, else the hex key in `NUSADB_ENCRYPTION_KEY`. `None` when none
/// is set. Pure apart from reading the file, so the precedence is unit-testable.
fn resolve_master_key(
    flag: Option<&str>,
    env_file: Option<String>,
    env_key: Option<String>,
) -> Result<Option<nusadb_btree::crypt::MasterKey>, String> {
    // The key text is wiped when it goes out of scope (the environment keeps its own copy).
    let env_key = env_key.map(zeroize::Zeroizing::new);
    let file = flag.map(str::to_owned).or(env_file);
    match (file, env_key) {
        (Some(_), Some(_)) => Err(
            "give the encryption key once: a key file (--encryption-key-file or \
             NUSADB_ENCRYPTION_KEY_FILE) or NUSADB_ENCRYPTION_KEY, not both"
                .to_owned(),
        ),
        (Some(path), None) => {
            nusadb_btree::crypt::MasterKey::from_file(std::path::Path::new(&path))
                .map(Some)
                .map_err(|e| e.to_string())
        },
        (None, Some(hex)) => nusadb_btree::crypt::MasterKey::from_text(hex.as_str())
            .map(Some)
            .map_err(|e| format!("NUSADB_ENCRYPTION_KEY: {e}")),
        (None, None) => Ok(None),
    }
}

/// Copy every database of the `--encrypt-from` data directory into `--data-dir`, encrypted.
fn encrypt_from(
    source: &str,
    args: &Args,
    master_key: Option<Arc<nusadb_btree::crypt::MasterKey>>,
    autoanalyze: database_manager::AutoAnalyzeConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let key = master_key
        .ok_or("--encrypt-from needs --encryption-key-file: the key to encrypt the copy under")?;
    let source_key = args
        .encrypt_from_key_file
        .as_deref()
        .map(|path| nusadb_btree::crypt::MasterKey::from_file(std::path::Path::new(path)))
        .transpose()?
        .map(Arc::new);
    let done = database_manager::encrypt_cluster(
        std::path::Path::new(&args.data_dir),
        std::path::Path::new(source),
        &key,
        source_key.as_ref(),
        autoanalyze,
    )
    .map_err(|e| e.to_string())?;
    println!("{} database(s) copied, encrypted", done.len());
    Ok(())
}

/// The log-bounding, archiving and standby settings the flags describe: the runtime checkpoint
/// policy that bounds each database's log on a long-lived server (0 = off), the archive root,
/// and the standby policy.
fn durability_options(args: &Args) -> database_manager::DurabilityOptions {
    database_manager::DurabilityOptions {
        checkpoint: database_manager::CheckpointConfig::from_flags(
            args.checkpoint_threshold_bytes,
            args.checkpoint_interval,
            args.checkpoint_max_pause,
        ),
        wal_archive: args.wal_archive_dir.as_ref().map(std::path::PathBuf::from),
        standby: standby_config(args),
        max_prepared_transactions: Some(args.max_prepared_transactions),
        master_key: None,
        skip_upgrade_checks: args.skip_upgrade_checks,
    }
}

/// The standby policy the `--standby-*` flags describe, announced in the log; `None` for a
/// primary.
fn standby_config(args: &Args) -> Option<database_manager::StandbyConfig> {
    let cfg = database_manager::StandbyConfig::from_flags(
        args.standby_from.as_deref(),
        args.standby_poll,
        args.standby_max_pause,
    )?;
    tracing::info!(
        archive = %cfg.root.display(),
        poll_secs = args.standby_poll,
        "serving as a read-only standby of the primary archiving into this root"
    );
    Some(cfg)
}

/// Rebuild `name` as of the requested target from the archive, into its empty directory.
fn restore_database(
    manager: &database_manager::DatabaseManager,
    name: &str,
    args: &Args,
) -> Result<(), Box<dyn std::error::Error>> {
    let target = match (&args.restore_to_time, args.restore_to_lsn) {
        (Some(time), None) => nusadb_btree::RecoveryTarget::Time {
            unix_ms: parse_target_time(time)
                .ok_or("--restore-to-time must be RFC 3339 UTC or milliseconds since the epoch")?,
        },
        (None, Some(lsn)) => nusadb_btree::RecoveryTarget::Lsn(lsn),
        (None, None) => nusadb_btree::RecoveryTarget::Latest,
        (Some(_), Some(_)) => return Err("give one restore target, not both".into()),
    };
    let wal = manager
        .registered_wal_path(name)
        .ok_or_else(|| format!("database {name} is not registered; create it first"))?;
    let archive = manager
        .archive_dir(name)
        .ok_or("--wal-archive-dir is required for a restore")?;
    if let Some(parent) = wal.parent() {
        std::fs::create_dir_all(parent)?;
    }
    nusadb_btree::BtreeEngine::restore_from_archive_with_key(
        &archive,
        target,
        &wal,
        args.restore_live_log.as_deref().map(std::path::Path::new),
        manager.master_key(),
    )?;
    tracing::info!(
        database = name,
        archive = %archive.display(),
        ?target,
        "database restored from its archive; start the server to serve it"
    );
    Ok(())
}

/// A restore moment: milliseconds since the Unix epoch, or RFC 3339 in UTC
/// (`YYYY-MM-DDTHH:MM:SS[.fff]Z`). `None` for anything else.
fn parse_target_time(text: &str) -> Option<u64> {
    let text = text.trim();
    if let Ok(ms) = text.parse::<u64>() {
        return Some(ms);
    }
    let body = text.strip_suffix('Z')?;
    let (date, clock) = body.split_once('T')?;
    let mut date_parts = date.split('-').map(|p| p.parse::<i64>().ok());
    let (year, month, day) = (
        date_parts.next()??,
        date_parts.next()??,
        date_parts.next()??,
    );
    if date_parts.next().is_some() {
        return None;
    }
    let (clock, millis) = match clock.split_once('.') {
        Some((c, frac)) => {
            let digits: String = frac.chars().take(3).collect();
            if digits.is_empty() || !frac.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let scale = 10_u64.pow(u32::try_from(3 - digits.len()).ok()?);
            (c, digits.parse::<u64>().ok()? * scale)
        },
        None => (clock, 0),
    };
    let mut clock_parts = clock.split(':').map(|p| p.parse::<u64>().ok());
    let (hour, minute, second) = (
        clock_parts.next()??,
        clock_parts.next()??,
        clock_parts.next()??,
    );
    if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=days_in_month).contains(&day) {
        return None;
    }
    // Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = u64::try_from(days).ok()? * 86_400 + hour * 3600 + minute * 60 + second;
    Some(secs * 1000 + millis)
}

/// `0` means "disabled / unbounded"; any other value is that many seconds.
fn secs(n: u64) -> Option<Duration> {
    (n > 0).then(|| Duration::from_secs(n))
}

/// The largest `--statement-stack-size`: far more than any statement the text and nesting bounds
/// admit needs, and still a size every supported platform can start a thread with.
const MAX_STATEMENT_STACK_SIZE: usize = 1 << 30;

/// Parse `--statement-stack-size`: `0` (the default size), or a byte count from
/// [`nusadb_sql::stack::MIN_STATEMENT_STACK_SIZE`] to [`MAX_STATEMENT_STACK_SIZE`].
fn parse_statement_stack_size(text: &str) -> Result<usize, String> {
    let bytes: usize = text
        .trim()
        .parse()
        .map_err(|_| format!("`{text}` is not a byte count"))?;
    let min = nusadb_sql::stack::MIN_STATEMENT_STACK_SIZE;
    if bytes == 0 || (min..=MAX_STATEMENT_STACK_SIZE).contains(&bytes) {
        Ok(bytes)
    } else {
        Err(format!(
            "{bytes} is out of range: give 0 for the default, or a size from {min} (2 MiB) to \
             {MAX_STATEMENT_STACK_SIZE} (1 GiB) bytes"
        ))
    }
}

/// The work memory of one executor stage when neither `--work-mem` nor a memory budget sets it.
const DEFAULT_WORK_MEM: usize = 32 << 20;

/// The work memory of one stage on a server with no memory budget: `--work-mem`, else the default.
const fn unbudgeted_work_mem(args: &Args) -> usize {
    if args.work_mem != 0 {
        args.work_mem
    } else {
        DEFAULT_WORK_MEM
    }
}

/// The directory spill files go to, created if missing: an explicit `--spill-dir`, else
/// `<data-dir>/tmp`. A default directory that cannot be created is logged and spill stays off (the
/// stages then refuse past their work memory); an explicit one that cannot be is an error, since the
/// operator asked for it. A directory the server creates is readable by its own user only.
fn prepare_spill_dir(
    args: &Args,
) -> Result<Option<std::path::PathBuf>, Box<dyn std::error::Error>> {
    let create = |dir: &std::path::Path| {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)
    };
    if let Some(dir) = &args.spill_dir {
        let dir = std::path::PathBuf::from(dir);
        create(&dir)?;
        return Ok(Some(dir));
    }
    let dir = std::path::Path::new(&args.data_dir).join("tmp");
    match create(&dir) {
        Ok(()) => Ok(Some(dir)),
        Err(e) => {
            tracing::warn!(path = %dir.display(), error = %e,
                "could not create default spill dir; spill disabled");
            Ok(None)
        },
    }
}

/// Remove spill files orphaned by a prior crash. Spilling operators clean up their own files
/// via RAII, so anything left in the scratch dir on startup is a leak from a hard crash. Only files
/// whose name carries the `nusadb-spill-` prefix are touched, so an operator-shared directory keeps
/// any unrelated contents.
fn sweep_stale_spill_files(dir: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("nusadb-spill-")
        {
            continue;
        }
        if let Err(e) = std::fs::remove_file(entry.path()) {
            tracing::warn!(path = %entry.path().display(), error = %e, "could not sweep stale spill file");
        }
    }
}

/// Resolve the effective `USER:PASSWORD` credential pairs. The `NUSADB_USER` + `NUSADB_PASSWORD`
/// env pair is one more credential, equivalent to a single `--auth-user`, so it is *added* to the
/// `--auth-user` list rather than replaced by it: a container can set the root credential in the
/// environment while also passing `--auth-user` for application users, and all of them can log in.
/// No pairs and no env → empty (trust-on-startup). Setting only one of the two env values is a
/// configuration error. Pure (env is read by the caller) so the merge/error logic is unit-testable.
fn resolve_auth_pairs(
    cli_pairs: &[String],
    env_user: Option<String>,
    env_password: Option<String>,
) -> Result<Vec<String>, String> {
    let env_pair = match (env_user, env_password) {
        (Some(user), Some(password)) => Some(format!("{user}:{password}")),
        (Some(_), None) | (None, Some(_)) => {
            return Err(
                "set both NUSADB_USER and NUSADB_PASSWORD (or neither), not just one".to_owned(),
            );
        },
        (None, None) => None,
    };
    let mut pairs = cli_pairs.to_vec();
    pairs.extend(env_pair);
    Ok(pairs)
}

/// How the databases this server creates start out, from its credentials (see
/// [`resolve_auth_pairs`]). A server that authenticates its users creates each database without
/// `CREATE` on `public` for `PUBLIC`; one that trusts every connection leaves it. The default
/// database's `public` is owned by the application user: `NUSADB_USER` unless it is the bootstrap
/// superuser, else the one `--auth-user` that is not, when there is exactly one. With several such
/// users and no `NUSADB_USER` none is chosen, and a superuser grants `CREATE` to the ones that
/// need it.
fn new_database_rule(
    cli_pairs: &[String],
    env_user: Option<String>,
    env_password: Option<String>,
) -> Result<database_manager::NewDatabaseRule, String> {
    let pairs = resolve_auth_pairs(cli_pairs, env_user.clone(), env_password)?;
    if pairs.is_empty() {
        return Ok(database_manager::NewDatabaseRule::default());
    }
    let application = |user: &str| user != nusadb_sql::BOOTSTRAP_SUPERUSER;
    let owner = env_user.filter(|user| application(user)).or_else(|| {
        let users: std::collections::BTreeSet<&str> = cli_pairs
            .iter()
            .filter_map(|pair| pair.split_once(':').map(|(user, _)| user))
            .filter(|user| application(user))
            .collect();
        match users.len() {
            1 => users.first().map(|user| (*user).to_owned()),
            _ => None,
        }
    });
    Ok(database_manager::NewDatabaseRule {
        revoke_public_create: true,
        default_public_owner: owner,
    })
}

/// Build the optional SCRAM credential store from the resolved credential pairs (see
/// [`resolve_auth_pairs`]). Empty → `None` (trust-on-startup).
fn build_auth(pairs: &[String]) -> Result<Option<Arc<AuthStore>>, Box<dyn std::error::Error>> {
    let pairs = resolve_auth_pairs(
        pairs,
        std::env::var("NUSADB_USER").ok(),
        std::env::var("NUSADB_PASSWORD").ok(),
    )?;
    if pairs.is_empty() {
        return Ok(None);
    }
    let mut creds = Vec::with_capacity(pairs.len());
    for pair in &pairs {
        let (user, password) = pair
            .split_once(':')
            .ok_or_else(|| format!("--auth-user must be USER:PASSWORD, got `{pair}`"))?;
        creds.push((user.to_owned(), password.to_owned()));
    }
    Ok(Some(Arc::new(AuthStore::from_passwords(creds)?)))
}

/// Start the scheduled backups and archive pruning the `--backup-*` and `--wal-archive-retain`
/// flags ask for, returning the status the metrics endpoint reports.
fn spawn_backups(
    args: &Args,
    manager: &Arc<database_manager::DatabaseManager>,
) -> Arc<backup::BackupStatus> {
    let status = Arc::new(backup::BackupStatus::default());
    backup::spawn(
        Arc::clone(manager),
        args.backup_dir.as_ref().map(|dir| backup::BackupConfig {
            dir: std::path::PathBuf::from(dir),
            interval: Duration::from_secs(args.backup_interval.max(1)),
            keep: args.backup_keep.max(1),
            max_pause: Duration::from_secs(args.checkpoint_max_pause),
        }),
        (args.wal_archive_retain > 0).then(|| Duration::from_secs(args.wal_archive_retain)),
        Arc::clone(&status),
    );
    status
}

/// A tiny Prometheus scrape endpoint: respond to any request with the current metrics in the text
/// exposition format. Runs until the task is aborted (on server shutdown).
async fn serve_metrics(
    listener: TcpListener,
    metrics: std::sync::Arc<Metrics>,
    manager: std::sync::Arc<database_manager::DatabaseManager>,
    backups: std::sync::Arc<backup::BackupStatus>,
) {
    loop {
        let mut socket = match listener.accept().await {
            Ok((socket, _peer)) => socket,
            Err(e) => {
                // Back off briefly so a persistent accept error (e.g. fd exhaustion) does not spin
                // this loop at 100% CPU.
                tracing::warn!("metrics endpoint accept error: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            },
        };
        let metrics = std::sync::Arc::clone(&metrics);
        let manager = std::sync::Arc::clone(&manager);
        let backups = std::sync::Arc::clone(&backups);
        tokio::spawn(async move {
            // Bound the whole exchange with a timeout: an unauthenticated client that connects
            // and never finishes sending (slowloris) must not park this task — and leak the socket /
            // FD — indefinitely. A real scraper sends a tiny `GET /metrics` and reads a small body
            // well within this window.
            let exchange = async move {
                // Best-effort read of the request; its contents are ignored.
                let mut scratch = [0u8; 1024];
                let _ = socket.read(&mut scratch).await;
                let mut body = metrics.render_prometheus();
                body.push_str(&render_database_health(&manager.database_health()));
                body.push_str(&backups.render());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            };
            if tokio::time::timeout(Duration::from_secs(10), exchange)
                .await
                .is_err()
            {
                tracing::warn!("metrics request timed out");
            }
        });
    }
}

/// Render the per-database stopped gauge in the Prometheus text format: `1` for a database that
/// stopped after a storage error interrupted a change (it refuses all work until a restart), `0`
/// for one that serves. Only databases opened since the server started are listed.
fn render_database_health(health: &[(String, bool)]) -> String {
    use std::fmt::Write as _;
    let mut out = String::from(
        "# HELP nusadb_database_stopped 1 when the database stopped after a storage error \
         interrupted a change and refuses work until a restart.\n\
         # TYPE nusadb_database_stopped gauge\n",
    );
    for (name, stopped) in health {
        // Database names are restricted to identifier characters, but escape what the label
        // syntax reserves anyway.
        let label = name
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        // Each write targets a String, so the formatting cannot fail.
        let _ = writeln!(
            out,
            "nusadb_database_stopped{{database=\"{label}\"}} {}",
            u8::from(*stopped)
        );
    }
    out
}

/// Apply the **process-global** memory configuration once at startup.
///
/// Picks a memory budget (an explicit `--mem-budget`, else the detected container/host limit on
/// Linux or the physical memory on macOS and Windows) and derives safe defaults from it
/// ([`tuning::derive`]): a bounded per-query `work_mem`
/// and spill-to-disk ON to `<data-dir>/tmp` (including the one-time sweep of stale spill files), so
/// a large query degrades gracefully instead of OOM-killing the process. Explicit `--work-mem` /
/// `--spill-dir` override the derived values. With no explicit budget and no detection (another
/// platform, or the source unreadable), auto-tuning is skipped and every stage gets the default work memory and spill directory.
///
/// Returns the resolved per-transaction write ceiling to hand every database's engine: an explicit
/// `--max-txn-write-bytes` (non-zero) wins; otherwise, when a budget is known, the protective 25%
/// default ([`tuning::derive`]); with no budget, `None` (unlimited), consistent with auto-tuning
/// being skipped. This is the composition root's single source of truth for the ceiling.
/// The resolved engine memory ceilings the composition root hands every database's engine: the
/// per-transaction write ceiling and the global resident-memory ceiling. `None` on either means
/// unlimited (no budget and no explicit flag).
#[allow(
    clippy::struct_field_names,
    reason = "each field carries a byte cap and mirrors the name of the `--*-bytes` flag it resolves; \
              the shared suffix is the point, not noise"
)]
struct MemoryCeilings {
    max_txn_write_bytes: Option<u64>,
    max_resident_bytes: Option<u64>,
    /// Cap for one `COPY ... FROM STDIN` wire buffer: `None` = unbounded (explicit `0`), else the
    /// byte cap. Auto-derived from the budget when the flag is unset (see [`tuning::DerivedKnobs`]).
    copy_max_bytes: Option<u64>,
}

/// Resolve the single-`COPY` buffer cap from the flag and an optional budget-derived default. An
/// explicit `--copy-max-bytes` wins verbatim (`Some(0)` = unbounded → `None`); when the flag is unset
/// the derived value applies, and with no budget it falls back to the historical 1 GiB.
fn resolve_copy_max_bytes(flag: Option<usize>, derived: Option<u64>) -> Option<u64> {
    match flag {
        Some(0) => None, // explicit opt-out: unbounded (not recommended)
        Some(explicit) => Some(explicit as u64), // explicit cap wins, even over a derived default
        None => derived.or(Some(1 << 30)), // unset: budget-derived, else the historical 1 GiB
    }
}

fn apply_memory_config(args: &Args) -> Result<MemoryCeilings, Box<dyn std::error::Error>> {
    let budget = if args.mem_budget != 0 {
        Some(args.mem_budget)
    } else {
        tuning::detect_budget()
    };
    let Some(budget) = budget else {
        // No budget to derive from (none detected and no --mem-budget): every stage still gets
        // the default work memory, and spills past it into the default scratch directory, unless
        // the flags say otherwise.
        tracing::info!(
            "auto-tuning off (no memory budget detected); pass --mem-budget to enable on this host"
        );
        let work_mem = unbudgeted_work_mem(args);
        nusadb_sql::set_work_mem(work_mem);
        if let Some(dir) = prepare_spill_dir(args)? {
            sweep_stale_spill_files(dir.to_string_lossy().as_ref());
            let max_spill_bytes = apply_spill_limit(args, &dir);
            tracing::info!(spill_dir = %dir.display(), work_mem, max_spill_bytes, "spill-to-disk enabled");
            nusadb_sql::set_spill_config(Some(nusadb_sql::SpillConfig {
                dir,
                threshold_bytes: work_mem,
            }));
        }
        // No budget to derive from: each ceiling honours only its explicit flag, else stays unlimited.
        return Ok(MemoryCeilings {
            max_txn_write_bytes: (args.max_txn_write_bytes != 0)
                .then_some(args.max_txn_write_bytes),
            max_resident_bytes: (args.max_resident_bytes != 0).then_some(args.max_resident_bytes),
            // No budget to derive from: honour an explicit flag, else the historical 1 GiB fallback.
            copy_max_bytes: resolve_copy_max_bytes(args.copy_max_bytes, None),
        });
    };

    let knobs = tuning::derive(budget, args.max_connections);
    if tuning::work_pool_overcommits(knobs, budget) {
        tracing::warn!(
            budget,
            work_mem = knobs.work_mem,
            "memory budget is small: one large statement may hold a large part of it; raise \
             --mem-budget"
        );
    }
    // Per-stage work_mem (also the spill threshold): an explicit flag wins over the derived value,
    // and a statement may then hold at least that much.
    let work_mem = if args.work_mem != 0 {
        args.work_mem
    } else {
        knobs.work_mem
    };
    nusadb_sql::set_work_mem(work_mem);
    let statement_share = knobs.statement_share.max(work_mem);
    let stages_share = knobs.stages_share.max(statement_share);
    let server_share = knobs.server_share.max(stages_share);
    nusadb_sql::set_memory_shares(statement_share, server_share);
    nusadb_sql::set_stages_share(stages_share);
    nusadb_sql::set_max_value_bytes(knobs.max_value_bytes);
    nusadb_sql::memory::set_large_block_shares(knobs.large_value_share, knobs.large_value_share);
    let mut max_spill_bytes = 0;
    if let Some(dir) = prepare_spill_dir(args)? {
        sweep_stale_spill_files(dir.to_string_lossy().as_ref());
        max_spill_bytes = apply_spill_limit(args, &dir);
        nusadb_sql::set_spill_config(Some(nusadb_sql::SpillConfig {
            dir,
            threshold_bytes: work_mem,
        }));
    }
    // Per-transaction write ceiling: an explicit flag wins; otherwise the protective derived
    // default (25% of budget). The engine fails a transaction that buffers more than this loudly,
    // so one runaway bulk write cannot OOM-kill the server and take every client down with it.
    let max_txn_write_bytes = if args.max_txn_write_bytes != 0 {
        args.max_txn_write_bytes
    } else {
        knobs.max_txn_write_bytes as u64
    };
    // Global resident ceiling: an explicit flag wins; otherwise the protective derived default (the
    // page share of the budget, reduced for the real-vs-logical footprint gap). The engine fails a
    // row insert that would grow the store past this loudly, so a bulk load bigger than RAM degrades
    // to an error instead of an OS OOM-kill of the whole server.
    let max_resident_bytes = if args.max_resident_bytes != 0 {
        args.max_resident_bytes
    } else {
        knobs.max_resident_bytes as u64
    };
    // Single-COPY buffer cap: an explicit flag wins; otherwise the derived value scaled to the budget
    // (about 20%, capped at 1 GiB), so the transient wire buffer plus the resident store leave RAM
    // headroom instead of together overrunning a constrained host.
    let copy_max_bytes =
        resolve_copy_max_bytes(args.copy_max_bytes, Some(knobs.max_copy_bytes as u64));
    tracing::info!(
        budget,
        work_mem,
        statement_share,
        stages_share,
        server_share,
        max_value_bytes = knobs.max_value_bytes,
        large_value_share = knobs.large_value_share,
        max_spill_bytes,
        max_txn_write_bytes,
        max_resident_bytes,
        copy_max_bytes = copy_max_bytes.unwrap_or(0),
        "RAM-aware auto-tuning applied"
    );
    Ok(MemoryCeilings {
        max_txn_write_bytes: Some(max_txn_write_bytes),
        max_resident_bytes: Some(max_resident_bytes),
        copy_max_bytes,
    })
}

/// Set the spill limit: `--max-spill-bytes` when given, else the one derived from the free space of
/// the filesystem that holds `dir` (none where it is not reported). Returns it (`0`: none).
fn apply_spill_limit(args: &Args, dir: &std::path::Path) -> u64 {
    let limit = if args.max_spill_bytes != 0 {
        args.max_spill_bytes
    } else {
        tuning::derived_spill_limit(dir).unwrap_or(0)
    };
    nusadb_sql::set_spill_limit(limit);
    limit
}

/// On Linux with the C library's allocator, keep at most four allocation arenas. By default it makes
/// one arena per thread, up to eight per core, and each keeps what it freed, so many sessions
/// running large statements at once keep far more memory than they hold. The size from which a
/// block is mapped on its own is left to the allocator: fixing it low would map, and then unmap,
/// every block a growing hash table or sort buffer takes. (A build with mimalloc does not need
/// this.)
#[cfg(all(target_os = "linux", target_env = "gnu", not(feature = "mimalloc")))]
fn limit_system_allocator_arenas() {
    // SAFETY: `mallopt` only sets allocator parameters; it is called once, before any thread other
    // than this one exists.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 4);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu", not(feature = "mimalloc"))))]
const fn limit_system_allocator_arenas() {}

/// A future that resolves when the process should shut down: Ctrl-C, or — on Unix — SIGTERM (the
/// signal `docker stop` and Kubernetes send), whichever arrives first. Logs which was received. A
/// SIGTERM handler that cannot be installed degrades to Ctrl-C only rather than failing start-up.
async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    r = tokio::signal::ctrl_c() => match r {
                        Ok(()) => tracing::info!("Ctrl-C received, shutting down gracefully"),
                        Err(e) => tracing::error!("failed to listen for Ctrl-C: {e}"),
                    },
                    _ = term.recv() => {
                        tracing::info!("SIGTERM received, shutting down gracefully");
                    }
                }
            },
            Err(e) => {
                tracing::error!("failed to install SIGTERM handler: {e}");
                if let Err(e) = tokio::signal::ctrl_c().await {
                    tracing::error!("failed to listen for Ctrl-C: {e}");
                } else {
                    tracing::info!("Ctrl-C received, shutting down gracefully");
                }
            },
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!("failed to listen for Ctrl-C: {e}");
        } else {
            tracing::info!("Ctrl-C received, shutting down gracefully");
        }
    }
}

/// Open the cluster under the data directory, or end the process with the reason said plainly
/// (a data directory another server is using, or one that cannot be read): the operator acts on
/// this message. The databases the cluster creates follow [`new_database_rule`].
fn open_cluster(
    args: &Args,
    ceilings: &MemoryCeilings,
    autoanalyze: database_manager::AutoAnalyzeConfig,
    master_key: Option<Arc<nusadb_btree::crypt::MasterKey>>,
) -> database_manager::DatabaseManager {
    // Credentials given by half are refused when the credential store is built, before the
    // server takes a connection; until then a database created here gets the stricter rule.
    let rule = new_database_rule(
        &args.auth_users,
        std::env::var("NUSADB_USER").ok(),
        std::env::var("NUSADB_PASSWORD").ok(),
    )
    .unwrap_or(database_manager::NewDatabaseRule {
        revoke_public_create: true,
        default_public_owner: None,
    });
    match database_manager::DatabaseManager::open(
        &args.data_dir,
        nusadb_wire::cluster::DEFAULT_DATABASE,
        ceilings.max_txn_write_bytes,
        ceilings.max_resident_bytes,
        autoanalyze,
        database_manager::DurabilityOptions {
            master_key,
            ..durability_options(args)
        },
    ) {
        Ok(manager) => manager.with_new_database_rule(rule),
        Err(e) => {
            tracing::error!(error = %e, "cannot open the data directory");
            eprintln!("nusadb-server: {e}");
            std::process::exit(1);
        },
    }
}

/// Run `--generate-encryption-key` or `--rotate-encryption-key` when one is given; `true` when
/// one ran and the process should exit.
fn run_key_command(
    args: &Args,
    master_key: Option<&nusadb_btree::crypt::MasterKey>,
) -> Result<bool, Box<dyn std::error::Error>> {
    if let Some(path) = &args.generate_encryption_key {
        let key = nusadb_btree::crypt::MasterKey::generate_file(std::path::Path::new(path))?;
        println!(
            "wrote a new encryption key to {path} (fingerprint {}); keep a copy apart from the \
             data: without it the data cannot be read",
            key.fingerprint()
        );
        return Ok(true);
    }
    if let Some(new) = &args.rotate_encryption_key {
        let old = master_key
            .ok_or("--rotate-encryption-key needs the current key (--encryption-key-file)")?;
        let new = nusadb_btree::crypt::MasterKey::from_file(std::path::Path::new(new))?;
        let extra: Vec<std::path::PathBuf> = [&args.wal_archive_dir, &args.backup_dir]
            .into_iter()
            .flatten()
            .map(std::path::PathBuf::from)
            .collect();
        let rotation = database_manager::rotate_master_key(
            std::path::Path::new(&args.data_dir),
            &extra,
            old,
            &new,
        )?;
        println!(
            "data keys sealed under the key with fingerprint {}: {} rewrapped, {} already done",
            new.fingerprint(),
            rotation.rewrapped,
            rotation.already
        );
        return Ok(true);
    }
    Ok(false)
}

/// Read the master key and run a key command when one is given. `None` when a command ran and
/// the process should exit; otherwise the key to serve with, if any, with spill sealing turned on
/// when there is one.
#[allow(
    clippy::option_option,
    reason = "the outer option says whether to go on serving, the inner whether there is a key"
)]
fn encryption_setup(
    args: &Args,
) -> Result<Option<Option<Arc<nusadb_btree::crypt::MasterKey>>>, Box<dyn std::error::Error>> {
    // A new key needs no key of its own: generated before any key is read.
    if args.generate_encryption_key.is_some() {
        run_key_command(args, None)?;
        return Ok(None);
    }
    let master_key = resolve_master_key(
        args.encryption_key_file.as_deref(),
        std::env::var("NUSADB_ENCRYPTION_KEY_FILE").ok(),
        std::env::var("NUSADB_ENCRYPTION_KEY").ok(),
    )?
    .map(Arc::new);
    if run_key_command(args, master_key.as_deref())? {
        return Ok(None);
    }
    if let Some(key) = &master_key {
        // Spill files hold rows too: seal them under a key that never leaves the process.
        nusadb_sql::set_spill_encryption()?;
        tracing::info!(
            key_fingerprint = %key.fingerprint(),
            "encryption at rest on: databases, their archive and backups, and spill files are sealed"
        );
    }
    Ok(Some(master_key))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // What `nusadb_start_time_seconds` reports: the moment the process started.
    let started = std::time::SystemTime::now();
    limit_system_allocator_arenas();
    let args = Args::parse();
    // Every thread that runs statements has the statement stack: the runtime's workers (statements
    // run inline there) and its blocking pool, and the background threads that run statements.
    if args.statement_stack_size != 0 {
        nusadb_sql::stack::set_statement_stack_size(args.statement_stack_size);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(nusadb_sql::stack::statement_stack_size())
        .build()?
        .block_on(serve_from_args(args, started))
}

/// Run the server [`main`] parsed `args` for, on the runtime it built.
async fn serve_from_args(
    args: Args,
    started: std::time::SystemTime,
) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let Some(master_key) = encryption_setup(&args)? else {
        return Ok(());
    };

    // Apply process-global memory config once (per-query work_mem + spill-to-disk), and resolve the
    // per-transaction and global resident write ceilings every database's engine will enforce.
    let ceilings = apply_memory_config(&args)?;
    // The DDL maintenance budget bounds a `CREATE INDEX` build's buffered entries; `0` keeps the
    // engine's built-in default.
    nusadb_sql::set_maintenance_work_mem(args.maintenance_work_mem);
    // Auto-analyze keeps the planner's statistics fresh on a live database (0 interval = off).
    let autoanalyze = database_manager::AutoAnalyzeConfig {
        interval: secs(args.autoanalyze_interval),
        scale: args.autoanalyze_scale,
        base: args.autoanalyze_threshold,
    };
    // The physical multi-database cluster: each database is its own engine under `base/<db>/`,
    // bootstrapping the default database on a fresh data directory. Dead-version reclamation is
    // the per-database purge scheduler the manager wires as each engine opens.
    // Offline migration: copy another data directory's databases in, encrypted, and exit.
    // Done before the cluster opens, so no database is registered here before it is marked.
    if let Some(source) = &args.encrypt_from {
        encrypt_from(source, &args, master_key, autoanalyze)?;
        return Ok(());
    }
    std::fs::create_dir_all(&args.data_dir)?;
    let manager = open_cluster(&args, &ceilings, autoanalyze, master_key);
    // Offline restore: rebuild one database from its archive and exit without serving.
    if let Some(name) = &args.restore_database {
        restore_database(&manager, name, &args)?;
        return Ok(());
    }
    let manager = Arc::new(manager);
    let backup_status = spawn_backups(&args, &manager);
    let cluster: Arc<dyn nusadb_wire::DatabaseCluster> = manager.clone();
    tracing::info!(
        data_dir = %args.data_dir,
        storage_engine = ?args.storage_engine,
        databases = ?cluster.list(),
        "opened durable database cluster catalog; per-database engines open lazily on first \
         connection; a corrupt WAL is detected and refused then (logged at ERROR), not at startup"
    );

    let listener = TcpListener::bind(&args.listen).await?;
    tracing::info!(listen = %args.listen, "nusadb-server listening");

    // TLS is enabled when both --tls-cert and --tls-key are given (clap's `requires` enforces the
    // pair). With --tls-client-ca it becomes mutual TLS (clients must present a CA-signed cert).
    // Build the rustls config up front so bad cert/key/CA material fails fast before accepting.
    let tls = match (&args.tls_cert, &args.tls_key) {
        (Some(cert), Some(key)) => {
            let config = if let Some(ca) = &args.tls_client_ca {
                let config = nusadb_wire::tls::server_config_mtls_from_files(
                    std::path::Path::new(cert),
                    std::path::Path::new(key),
                    std::path::Path::new(ca),
                )?;
                tracing::info!(cert = %cert, client_ca = %ca, "mutual TLS enabled");
                config
            } else {
                let config = nusadb_wire::tls::server_config_from_files(
                    std::path::Path::new(cert),
                    std::path::Path::new(key),
                )?;
                tracing::info!(cert = %cert, "TLS enabled");
                config
            };
            Some(config)
        },
        _ => None,
    };

    let metrics = Arc::new(Metrics::started_at(started));
    let auth = build_auth(&args.auth_users)?;
    if auth.is_none() {
        // Trust-on-startup accepts any connecting user without a password. Fine for local/dev/test,
        // but never silent in a shared or public deployment — say so loudly (the conventional
        // pattern of requiring a password via env/flag). Set --auth-user or
        // NUSADB_USER/NUSADB_PASSWORD to require SCRAM authentication.
        tracing::warn!(
            "running UNAUTHENTICATED (trust-on-startup): any client is accepted without a \
             password. For local/dev/testing only; set --auth-user USER:PASSWORD or the \
             NUSADB_USER/NUSADB_PASSWORD environment variables for any shared or public deployment."
        );
    }
    let config = ServerConfig {
        idle_timeout: secs(args.idle_timeout),
        drain_timeout: secs(args.drain_timeout),
        max_connections: (args.max_connections > 0).then_some(args.max_connections),
        reject_excess_connections: args.reject_excess_connections,
        metrics: Some(Arc::clone(&metrics)),
        tls,
        auth,
        statement_timeout: secs(args.statement_timeout),
        handshake_timeout: secs(args.handshake_timeout),
        copy_from_max_bytes: ceilings.copy_max_bytes.map(|b| b as usize),
    };

    // Optional Prometheus scrape endpoint; aborted when the server stops.
    let metrics_task = match &args.metrics_listen {
        Some(addr) => {
            let metrics_listener = TcpListener::bind(addr).await?;
            tracing::info!(metrics = %addr, "metrics endpoint listening");
            Some(tokio::spawn(serve_metrics(
                metrics_listener,
                Arc::clone(&metrics),
                Arc::clone(&manager),
                Arc::clone(&backup_status),
            )))
        },
        None => None,
    };

    // Graceful shutdown: stop accepting, drain in-flight connections, then exit. Triggered by
    // Ctrl-C and, on Unix, by SIGTERM — the signal `docker stop` and Kubernetes send, so an
    // orchestrated stop drains cleanly and exits 0 instead of being killed after the grace period.
    serve_cluster_with_shutdown(listener, cluster, config, wait_for_shutdown()).await?;

    if let Some(task) = metrics_task {
        task.abort();
    }
    tracing::info!("server stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{render_database_health, resolve_auth_pairs};

    /// With no budget, a stage gets 32 MiB of work memory unless `--work-mem` sets it.
    #[test]
    fn a_server_with_no_budget_bounds_every_stage() {
        use clap::Parser;
        let args = super::Args::parse_from(["nusadb-server"]);
        assert_eq!(super::unbudgeted_work_mem(&args), 32 << 20);
        let args = super::Args::parse_from(["nusadb-server", "--work-mem", "1048576"]);
        assert_eq!(super::unbudgeted_work_mem(&args), 1 << 20);
    }

    /// `--statement-stack-size` takes 0 or a size from 2 MiB to 1 GiB, and refuses anything else
    /// with an argument error instead of failing later when the threads start.
    #[test]
    fn the_statement_stack_size_is_checked_when_parsed() {
        use clap::Parser;
        for ok in ["0", "2097152", "16777216", "1073741824"] {
            let args = super::Args::try_parse_from(["nusadb-server", "--statement-stack-size", ok])
                .unwrap();
            assert_eq!(args.statement_stack_size.to_string(), ok);
        }
        for bad in [
            "1",
            "2097151",
            "1073741825",
            "18446744073709551615",
            "-1",
            "big",
        ] {
            let flag = format!("--statement-stack-size={bad}");
            let err = super::Args::try_parse_from(["nusadb-server", flag.as_str()])
                .err()
                .unwrap_or_else(|| panic!("{bad} was accepted"));
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{bad}");
        }
    }

    /// The start-up sweep removes the spill files a crash left, and nothing else in the directory.
    #[test]
    fn the_sweep_removes_only_spill_files() {
        let dir = std::env::temp_dir().join(format!("nusadb-sweep-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nusadb-spill-sort-1-0-0.tmp"), b"rows").unwrap();
        std::fs::write(dir.join("notes.txt"), b"keep").unwrap();
        super::sweep_stale_spill_files(dir.to_str().unwrap());
        assert!(!dir.join("nusadb-spill-sort-1-0-0.tmp").exists());
        assert!(dir.join("notes.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// With no `--spill-dir`, spill files go to `<data-dir>/tmp`, created readable by the server's
    /// own user only; an explicit directory is used as given.
    #[test]
    fn the_default_spill_dir_is_inside_the_data_dir_and_private() {
        use clap::Parser;
        let root =
            std::env::temp_dir().join(format!("nusadb-spill-dir-test-{}", std::process::id()));
        let data = root.join("data");
        let args = super::Args::parse_from(["nusadb-server", "--data-dir", data.to_str().unwrap()]);
        let dir = super::prepare_spill_dir(&args).unwrap().unwrap();
        assert_eq!(dir, data.join("tmp"));
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{mode:o}");
        }
        let own = root.join("own");
        let args = super::Args::parse_from([
            "nusadb-server",
            "--data-dir",
            data.to_str().unwrap(),
            "--spill-dir",
            own.to_str().unwrap(),
        ]);
        assert_eq!(super::prepare_spill_dir(&args).unwrap(), Some(own.clone()));
        assert!(own.is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn database_health_renders_one_gauge_per_database() {
        let text =
            render_database_health(&[("nusadb".to_owned(), false), ("shop".to_owned(), true)]);
        assert!(text.contains("# TYPE nusadb_database_stopped gauge"));
        assert!(text.contains("nusadb_database_stopped{database=\"nusadb\"} 0\n"));
        assert!(text.contains("nusadb_database_stopped{database=\"shop\"} 1\n"));
        // Well-formed exposition: every line is a comment or `name{labels} value`.
        for line in text.lines() {
            assert!(
                line.starts_with('#') || line.split(' ').count() == 2,
                "{line}"
            );
        }
        // With nothing open, only the header is rendered.
        assert_eq!(render_database_health(&[]).lines().count(), 2);
    }

    #[test]
    fn restore_time_parses_rfc3339_utc_and_epoch_millis() {
        assert_eq!(super::parse_target_time("0"), Some(0));
        assert_eq!(
            super::parse_target_time("1700000000123"),
            Some(1_700_000_000_123)
        );
        assert_eq!(super::parse_target_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            super::parse_target_time("2026-09-26T10:30:00Z"),
            Some(1_790_418_600_000)
        );
        assert_eq!(
            super::parse_target_time("2026-09-26T10:30:00.25Z"),
            Some(1_790_418_600_250)
        );
        assert_eq!(
            super::parse_target_time("2000-02-29T23:59:59Z"),
            Some(951_868_799_000)
        );
        assert_eq!(super::parse_target_time("2026-09-26T10:30:00"), None);
        assert_eq!(super::parse_target_time("2026-13-01T00:00:00Z"), None);
        assert_eq!(super::parse_target_time("2026-02-29T00:00:00Z"), None);
        assert!(super::parse_target_time("2024-02-29T00:00:00Z").is_some());
        assert_eq!(super::parse_target_time("1969-12-31T23:59:59Z"), None);
        assert_eq!(super::parse_target_time("99999-01-01T00:00:00Z"), None);
        assert_eq!(super::parse_target_time("yesterday"), None);
    }

    #[test]
    fn env_credential_is_added_to_cli_pairs() {
        // The env pair is another credential, not a fallback: with `--auth-user` present it is still
        // usable, so an env root and a CLI app user can both log in.
        let r = resolve_auth_pairs(
            &["admin:secret".to_owned()],
            Some("envuser".to_owned()),
            Some("envpass".to_owned()),
        )
        .unwrap();
        assert_eq!(
            r,
            vec!["admin:secret".to_owned(), "envuser:envpass".to_owned()]
        );
    }

    #[test]
    fn env_pair_used_when_no_cli_pairs() {
        let r =
            resolve_auth_pairs(&[], Some("alice".to_owned()), Some("secret".to_owned())).unwrap();
        assert_eq!(r, vec!["alice:secret".to_owned()]);
    }

    #[test]
    fn only_one_env_var_set_is_an_error() {
        assert!(resolve_auth_pairs(&[], Some("alice".to_owned()), None).is_err());
        assert!(resolve_auth_pairs(&[], None, Some("secret".to_owned())).is_err());
    }

    #[test]
    fn the_encryption_key_comes_from_one_place_only() {
        let hex = "ab".repeat(32);
        assert!(
            super::resolve_master_key(None, None, None)
                .unwrap()
                .is_none()
        );
        let key = super::resolve_master_key(None, None, Some(hex.clone()))
            .unwrap()
            .unwrap();
        assert_eq!(
            key.fingerprint(),
            nusadb_btree::crypt::MasterKey::from_text(&hex)
                .unwrap()
                .fingerprint()
        );
        assert!(super::resolve_master_key(Some("/k"), None, Some(hex.clone())).is_err());
        assert!(super::resolve_master_key(None, Some("/k".to_owned()), Some(hex)).is_err());
        assert!(super::resolve_master_key(None, None, Some("short".to_owned())).is_err());
        let err = super::resolve_master_key(Some("/no/such/key/file"), None, None)
            .err()
            .unwrap();
        assert!(err.contains("cannot read"), "{err}");
    }

    #[test]
    fn no_credentials_means_trust_on_startup() {
        assert!(resolve_auth_pairs(&[], None, None).unwrap().is_empty());
    }

    /// Which databases start without `CREATE` on `public` for `PUBLIC`, and who owns `public` of
    /// the default database, for each way of giving the server its users.
    #[test]
    fn the_new_database_rule_follows_the_credentials() {
        let rule = |cli: &[&str], env: Option<&str>| {
            let cli: Vec<String> = cli.iter().map(|p| (*p).to_owned()).collect();
            let env_user = env.map(str::to_owned);
            let env_password = env.map(|_| "pw".to_owned());
            let rule = super::new_database_rule(&cli, env_user, env_password).unwrap();
            (rule.revoke_public_create, rule.default_public_owner)
        };
        let owner = |name: &str| Some(name.to_owned());
        // Trust on startup: nothing changes.
        assert_eq!(rule(&[], None), (false, None));
        // The container's application user, alone or beside other users.
        assert_eq!(rule(&[], Some("app")), (true, owner("app")));
        assert_eq!(
            rule(&["nusadb-root:r", "other:o"], Some("app")),
            (true, owner("app"))
        );
        // One application user on the command line, with or without the bootstrap superuser.
        assert_eq!(rule(&["nusa_test:pw"], None), (true, owner("nusa_test")));
        assert_eq!(
            rule(&["nusadb-root:r", "app:a", "app:b"], None),
            (true, owner("app"))
        );
        assert_eq!(rule(&["app:a"], Some("nusadb-root")), (true, owner("app")));
        // Only the bootstrap superuser, or several application users: no owner is chosen.
        assert_eq!(rule(&[], Some("nusadb-root")), (true, None));
        assert_eq!(rule(&["a1:x", "a2:y"], None), (true, None));
        // A half-set environment pair is refused as it is when the credentials are built.
        assert!(super::new_database_rule(&[], Some("app".to_owned()), None).is_err());
    }

    #[test]
    fn password_may_contain_colons() {
        // The env pair is joined as user:password; build_auth's split_once(':') splits on the first
        // colon, so a password with further colons is preserved verbatim.
        let r = resolve_auth_pairs(&[], Some("u".to_owned()), Some("p:a:ss".to_owned())).unwrap();
        assert_eq!(r, vec!["u:p:a:ss".to_owned()]);
        let (user, password) = r[0].split_once(':').unwrap();
        assert_eq!(user, "u");
        assert_eq!(password, "p:a:ss");
    }
}
