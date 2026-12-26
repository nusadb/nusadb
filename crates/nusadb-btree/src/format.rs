//! The data format version of a database directory.
//!
//! Every database directory records, beside its log, the version of the data format its files
//! are written in and the release that last opened it: the file `<wal>.format`, holding
//!
//! ```text
//! nusadb data format 1
//! written by nusadb 0.1.0
//! ```
//!
//! The format version covers every file of the database: the log's frames and record kinds, the
//! checkpoint image, the page segments and the page and row layouts. A release that changes any of
//! them in a way an older release cannot read raises [`FORMAT_VERSION`]. An engine checks the file
//! before it reads anything else, so a directory written in a newer format is refused untouched; in
//! particular a log record an older release does not know is never mistaken for a torn tail and
//! cut off. A directory in an older format is brought up to date by the release's upgrade steps,
//! before it is opened. A directory with no format file was written before the version was
//! recorded, in format 1.
//!
//! A checkpoint archive records the same in `<archive>/format`: the newest format written into it.
//! A release refuses to restore, seed or ship from an archive in a newer format than it reads.

use std::path::{Path, PathBuf};

use nusadb_core::{Error, Result};

use crate::crypt::{io_at, io_from_to};

/// The newest data format this release reads and writes.
pub const FORMAT_VERSION: u32 = ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION;

/// The data format of an unencrypted directory.
///
/// Format 2 adds the records of prepared transactions (`PREPARE TRANSACTION`) to the log and
/// the checkpoint image. A format-1 directory is a valid format-2 one, so its upgrade only
/// records the new number.
pub const PLAIN_FORMAT_VERSION: u32 = 2;

/// The data format of an encrypted directory (see [`crate::crypt`]).
///
/// Format 3 is format 2 with every file sealed: the log and image records, the image's page
/// directory and the page segments, with the data key's envelope beside the log. An unencrypted
/// directory stays in format 2, so a release that reads format 2 keeps opening it; only an
/// encrypted directory is out of its reach, and it refuses it by number instead of misreading it.
/// A directory is encrypted only when it is created, so no directory is ever upgraded from 2 to 3.
pub const ENCRYPTED_FORMAT_VERSION: u32 = 3;

/// The data format of an unencrypted directory in which two schemas have held indexes of one name.
///
/// Format 4 is format 2 whose index names may repeat across schemas: an index takes its name in
/// the schema of its table. Nothing in the files changes, but a release that reads format 2 keeps
/// one index of each name and would read and write a table through another schema's index of the
/// same name. A directory is raised to format 4, before the index is made, when an index takes a
/// name another schema's index holds, and stays there; a directory that never held such a pair
/// stays in format 2, which older releases keep opening.
pub const PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION: u32 = 4;

/// Format 5 is to the encrypted format 3 what format 4 is to format 2.
pub const ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION: u32 = 5;

/// The data format of an unencrypted directory that holds a table with a `json` column.
///
/// Format 6 is format 4 whose `json` columns may hold a document as the text it was given rather
/// than in the normalized form earlier releases store for `json` and `jsonb` alike. The row slot
/// of such a value starts with a byte an earlier release would take for part of the document, so
/// a release that reads only formats up to 5 must refuse the directory instead of reading it. A
/// directory is raised to format 6 before a table with a `json` column is created or given one,
/// and when it opens while it holds such a table; it stays there. A directory that never held a
/// `json` column keeps its format, which older releases keep opening. Format 6 also allows index
/// names that repeat across schemas, as format 4 does: no release that reads format 6 needs the
/// two told apart.
pub const PLAIN_JSON_TEXT_FORMAT_VERSION: u32 = 6;

/// Format 7 is to the encrypted formats 3 and 5 what format 6 is to formats 2 and 4.
pub const ENCRYPTED_JSON_TEXT_FORMAT_VERSION: u32 = 7;

/// The data format of an unencrypted directory whose SQL catalogs file types, domains or
/// materialized views in schemas other than the default one.
///
/// Format 8 is format 6 whose SQL catalogs may name a type, a domain or a materialized view by its
/// schema, and whose views and policies may record the schema each type name they use was bound
/// to. Nothing in the files' layout changes, but a release that reads only formats up to 7 takes
/// such a binding record for one it cannot read and resolves the definition's names through the
/// reader's search path instead, and reads a type or materialized view filed in a schema as one of
/// the default schema. The SQL layer creates the catalog table
/// [`nusadb_core::engine::SCHEMA_TYPE_NAMES_CATALOG`] before it first writes any of these, and a
/// directory is raised to format 8 before that table is created and when it opens while it holds
/// it; it stays there. A directory that never held such an object keeps its format, which older
/// releases keep opening. Format 8 also allows what formats 4 and 6 allow.
pub const PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION: u32 = 8;

/// Format 9 is to the encrypted formats 3, 5 and 7 what format 8 is to formats 2, 4 and 6.
pub const ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION: u32 = 9;

/// Whether data format `version` is one of an encrypted directory.
#[must_use]
pub const fn is_encrypted_format(version: u32) -> bool {
    matches!(
        version,
        ENCRYPTED_FORMAT_VERSION
            | ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION
            | ENCRYPTED_JSON_TEXT_FORMAT_VERSION
            | ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
    )
}

/// Whether data format `version` allows index names that repeat across schemas.
#[must_use]
pub const fn has_schema_index_names(version: u32) -> bool {
    matches!(
        version,
        PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION
            | ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION
            | PLAIN_JSON_TEXT_FORMAT_VERSION
            | ENCRYPTED_JSON_TEXT_FORMAT_VERSION
            | PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION
            | ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
    )
}

/// Whether data format `version` allows `json` values kept as their input text.
#[must_use]
pub const fn has_json_text(version: u32) -> bool {
    matches!(
        version,
        PLAIN_JSON_TEXT_FORMAT_VERSION
            | ENCRYPTED_JSON_TEXT_FORMAT_VERSION
            | PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION
            | ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
    )
}

/// Whether data format `version` allows SQL catalogs that file types, domains and materialized
/// views by schema.
#[must_use]
pub const fn has_schema_type_names(version: u32) -> bool {
    matches!(
        version,
        PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION | ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
    )
}

/// Data format `version` with SQL catalogs that file types, domains and materialized views by
/// schema allowed.
#[must_use]
pub const fn with_schema_type_names(version: u32) -> u32 {
    if is_encrypted_format(version) {
        ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
    } else {
        PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION
    }
}

/// Data format `version` with `json` values kept as their input text allowed.
#[must_use]
pub const fn with_json_text(version: u32) -> u32 {
    if has_schema_type_names(version) {
        version
    } else if is_encrypted_format(version) {
        ENCRYPTED_JSON_TEXT_FORMAT_VERSION
    } else {
        PLAIN_JSON_TEXT_FORMAT_VERSION
    }
}

/// Data format `version` with index names that repeat across schemas allowed.
#[must_use]
pub const fn with_schema_index_names(version: u32) -> u32 {
    match version {
        PLAIN_FORMAT_VERSION => PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION,
        ENCRYPTED_FORMAT_VERSION => ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION,
        // Formats 4 to 9 allow them already.
        other => other,
    }
}

/// One step bringing a directory from format `from` to `from + 1`, given its log path.
pub(crate) struct Upgrade {
    pub(crate) from: u32,
    pub(crate) run: fn(&Path) -> Result<()>,
}

/// The upgrade steps, in order.
pub(crate) const UPGRADES: &[Upgrade] = &[Upgrade {
    from: 1,
    run: upgrade_1_to_2,
}];

/// Format 1 to 2: nothing on disk changes. Format 2 only adds record kinds, which a format-1
/// directory does not contain; the number is raised so that a release reading format 1 alone
/// refuses a directory that may now hold them.
#[allow(
    clippy::unnecessary_wraps,
    reason = "an upgrade step's signature is fallible"
)]
const fn upgrade_1_to_2(_: &Path) -> Result<()> {
    Ok(())
}

/// The format file beside the log: `<wal>.format`.
pub(crate) fn format_path(wal: &Path) -> PathBuf {
    beside(wal, ".format")
}

/// The path `<wal><suffix>`.
fn beside(wal: &Path, suffix: &str) -> PathBuf {
    let mut name = wal.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The text of the format file for `version`, written by this release.
fn format_text(version: u32) -> String {
    format!(
        "nusadb data format {version}\nwritten by nusadb {}\n",
        env!("CARGO_PKG_VERSION")
    )
}

fn invalid(message: String) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message,
    ))
}

/// The format and writer recorded in `text`, or `None` if it is not a format file.
fn parse(text: &str) -> Option<(u32, Option<&str>)> {
    let mut lines = text.lines();
    let version = lines
        .next()?
        .strip_prefix("nusadb data format ")?
        .trim()
        .parse()
        .ok()?;
    let writer = lines
        .next()
        .and_then(|line| line.strip_prefix("written by "))
        .map(str::trim);
    Some((version, writer))
}

/// The format the directory of the log at `wal` is in: the recorded one, format 1 for an existing
/// directory written before the format was recorded, or `None` for a database not yet created.
///
/// # Errors
/// A format file that cannot be read or is not a format file.
pub fn read_format(wal: &Path) -> Result<Option<u32>> {
    let path = format_path(wal);
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text)
            .map(|(version, _)| Some(version))
            .ok_or_else(|| {
                invalid(format!(
                    "nusadb-btree: {} is not a data format file; restore it from a backup of the \
                 database (it names the format the database's files are written in)",
                    path.display()
                ))
            }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The log, its checkpoint image `<wal>.ckpt` or its page segments `<wal>.pages/`.
            let existing =
                wal.exists() || beside(wal, ".ckpt").exists() || beside(wal, ".pages").exists();
            Ok(existing.then_some(1))
        },
        Err(e) => Err(io_at("read", &path)(e)),
    }
}

/// Check the directory of the log at `wal` before anything else of it is read: refuse a format
/// newer than this release writes, upgrade an older one step by step, and record the format and
/// this release as its writer. `encrypted` says whether the directory is encrypted (the caller
/// has checked its key envelope): it is then recorded as format 3, which only a directory that
/// holds no data yet can become. The caller holds the database lock.
///
/// # Errors
/// A newer format, an unreadable format file, a failed upgrade step, or an I/O error.
pub(crate) fn check_format(wal: &Path, encrypted: bool) -> Result<()> {
    if encrypted {
        return check_encrypted(wal);
    }
    let found = read_format(wal)?;
    if let Some(version) = found.filter(|v| is_encrypted_format(*v)) {
        return Err(invalid(format!(
            "nusadb-btree: the database at {} is in data format {version} (encrypted) but its key \
             envelope {} is missing; restore the envelope from a backup",
            wal.display(),
            crate::crypt::envelope_path(wal).display()
        )));
    }
    // Index names that repeat across schemas keep the directory in format 4, and so on.
    if let Some(
        version @ (PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION
        | PLAIN_JSON_TEXT_FORMAT_VERSION
        | PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION),
    ) = found
    {
        return record(wal, version);
    }
    check_with(wal, PLAIN_FORMAT_VERSION, UPGRADES)
}

/// [`check_format`] for an encrypted directory: format 3, recorded as such.
fn check_encrypted(wal: &Path) -> Result<()> {
    let found = read_format(wal)?;
    if let Some(version) = found
        && version > FORMAT_VERSION
    {
        // Let the general check word the refusal.
        return check_with(wal, FORMAT_VERSION, UPGRADES);
    }
    if let Some(
        version @ (ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION
        | ENCRYPTED_JSON_TEXT_FORMAT_VERSION
        | ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION),
    ) = found
    {
        return record(wal, version);
    }
    // Only a directory that holds nothing yet becomes format 3: data written in an older format
    // is unencrypted, and recording it as encrypted would make it unreadable.
    if found != Some(ENCRYPTED_FORMAT_VERSION) && crate::crypt::holds_data(wal) {
        return Err(invalid(format!(
            "nusadb-btree: the database at {} holds data in format {}, which is not encrypted; \
             it cannot become encrypted in place. Nothing was changed",
            wal.display(),
            found.unwrap_or(1)
        )));
    }
    record(wal, ENCRYPTED_FORMAT_VERSION)
}

/// Record format `version` with this release as its writer, unless the file already says so.
fn record(wal: &Path, version: u32) -> Result<()> {
    let text = format_text(version);
    if std::fs::read_to_string(format_path(wal)).ok().as_deref() != Some(text.as_str()) {
        write_format(wal, version)?;
    }
    Ok(())
}

/// [`check_format`] for a release that writes format `current` with upgrade `steps`.
fn check_with(wal: &Path, current: u32, steps: &[Upgrade]) -> Result<()> {
    let path = format_path(wal);
    let found = read_format(wal)?;
    let version = found.unwrap_or(current);
    let newest = current.max(FORMAT_VERSION);
    if version > newest {
        let writer = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| parse(&text).and_then(|(_, w)| w.map(str::to_owned)))
            .unwrap_or_else(|| "a newer release".to_owned());
        return Err(invalid(format!(
            "nusadb-btree: the database at {} is in data format {version}, written by {writer}; \
             this release (nusadb {}) reads data format {newest} and older. Open it with \
             the release that wrote it or a newer one; its files were left untouched",
            wal.display(),
            env!("CARGO_PKG_VERSION"),
        )));
    }
    let mut at = version;
    while at < current {
        let step = steps.iter().find(|u| u.from == at).ok_or_else(|| {
            invalid(format!(
                "nusadb-btree: the database at {} is in data format {at}, which this release \
                 cannot upgrade; dump it with a release that reads it and restore it here",
                wal.display()
            ))
        })?;
        (step.run)(wal)?;
        at += 1;
        // Record each step as it completes, so an upgrade that stops resumes where it was.
        write_format(wal, at)?;
    }
    let text = format_text(current);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        write_format(wal, current)?;
    }
    Ok(())
}

/// The format file of a checkpoint archive directory: `<archive>/format`.
pub(crate) fn archive_format_path(archive: &Path) -> PathBuf {
    archive.join("format")
}

/// Refuse a checkpoint archive written in a newer format than this release reads: restoring or
/// shipping from it would read log segments with records this release does not know. An archive
/// with no format file was written before the format was recorded.
///
/// # Errors
/// A newer format, a format file that is not one, or an I/O error.
pub(crate) fn check_archive(archive: &Path) -> Result<()> {
    let path = archive_format_path(archive);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_at("read", &path)(e)),
    };
    let Some((version, writer)) = parse(&text) else {
        return Err(invalid(format!(
            "nusadb-btree: {} is not a data format file",
            path.display()
        )));
    };
    if version > FORMAT_VERSION {
        return Err(invalid(format!(
            "nusadb-btree: the archive at {} is in data format {version}, written by {}; this \
             release (nusadb {}) reads data format {FORMAT_VERSION} and older. Use the release \
             that wrote it or a newer one",
            archive.display(),
            writer.unwrap_or("a newer release"),
            env!("CARGO_PKG_VERSION"),
        )));
    }
    Ok(())
}

/// The format a checkpoint archive records: format 1 when it has no format file (written before
/// the format was recorded).
///
/// # Errors
/// As [`check_archive`].
pub(crate) fn archive_format(archive: &Path) -> Result<u32> {
    check_archive(archive)?;
    let path = archive_format_path(archive);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(parse(&text).map_or(1, |(version, _)| version)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(1),
        Err(e) => Err(io_at("read", &path)(e)),
    }
}

/// Check a checkpoint archive an engine is about to write to and record the format of what it
/// will hold, `version`.
///
/// # Errors
/// As [`check_archive`], or an I/O error writing the file.
pub(crate) fn stamp_archive(archive: &Path, version: u32) -> Result<()> {
    check_archive(archive)?;
    std::fs::create_dir_all(archive).map_err(io_at("create the directory", archive))?;
    let path = archive_format_path(archive);
    let text = format_text(version);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        write_file(&path, &text)?;
    }
    Ok(())
}

/// Write the format file for `version`.
pub(crate) fn write_format(wal: &Path, version: u32) -> Result<()> {
    write_file(&format_path(wal), &format_text(version))
}

/// Write `text` to `path` atomically: a scratch file of its own, synced, renamed over it.
fn write_file(path: &Path, text: &str) -> Result<()> {
    let path = path.to_path_buf();
    let mut scratch = path.clone().into_os_string();
    scratch.push(".tmp");
    let scratch = PathBuf::from(scratch);
    crate::crypt::write_fresh(&scratch, text.as_bytes())?;
    std::fs::rename(&scratch, &path).map_err(io_from_to("rename", &scratch, &path))?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        #[cfg(unix)]
        std::fs::File::open(dir)
            .map_err(io_at("open the directory", dir))?
            .sync_all()
            .map_err(io_at("sync the directory", dir))?;
        #[cfg(not(unix))]
        let _ = dir;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static RAN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    #[allow(
        clippy::unnecessary_wraps,
        reason = "an upgrade step's signature is fallible"
    )]
    fn step_1(_: &Path) -> Result<()> {
        RAN.lock().unwrap().push(1);
        Ok(())
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "an upgrade step's signature is fallible"
    )]
    fn step_2(_: &Path) -> Result<()> {
        RAN.lock().unwrap().push(2);
        Ok(())
    }

    fn failing_step_2(_: &Path) -> Result<()> {
        Err(invalid("step 2 failed".to_owned()))
    }

    #[test]
    fn unencrypted_data_is_never_recorded_as_encrypted() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        std::fs::write(&wal, b"records").unwrap();
        write_format(&wal, PLAIN_FORMAT_VERSION).unwrap();
        let err = check_format(&wal, true).unwrap_err().to_string();
        assert!(err.contains("cannot become encrypted"), "{err}");
        assert_eq!(read_format(&wal).unwrap(), Some(PLAIN_FORMAT_VERSION));
        // An empty directory may.
        let empty = dir.path().join("empty.wal");
        check_format(&empty, true).unwrap();
        assert_eq!(read_format(&empty).unwrap(), Some(ENCRYPTED_FORMAT_VERSION));
    }

    #[test]
    fn repeated_index_names_keep_their_format() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        std::fs::write(&wal, b"records").unwrap();
        write_format(&wal, PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION).unwrap();
        check_format(&wal, false).unwrap();
        assert_eq!(
            read_format(&wal).unwrap(),
            Some(PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION)
        );
        // Format 5 is encrypted: without its key envelope it is refused, not read as plain.
        write_format(&wal, ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION).unwrap();
        let err = check_format(&wal, false).unwrap_err().to_string();
        assert!(err.contains("key envelope"), "{err}");
        assert_eq!(
            with_schema_index_names(PLAIN_FORMAT_VERSION),
            PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION
        );
        assert_eq!(
            with_schema_index_names(ENCRYPTED_FORMAT_VERSION),
            ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION
        );
    }

    #[test]
    fn json_text_formats_keep_their_number_and_cover_repeated_index_names() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        std::fs::write(&wal, b"records").unwrap();
        write_format(&wal, PLAIN_JSON_TEXT_FORMAT_VERSION).unwrap();
        check_format(&wal, false).unwrap();
        assert_eq!(
            read_format(&wal).unwrap(),
            Some(PLAIN_JSON_TEXT_FORMAT_VERSION)
        );
        // Format 7 is encrypted: without its key envelope it is refused, not read as plain.
        write_format(&wal, ENCRYPTED_JSON_TEXT_FORMAT_VERSION).unwrap();
        let err = check_format(&wal, false).unwrap_err().to_string();
        assert!(err.contains("key envelope"), "{err}");
        for (from, to) in [
            (PLAIN_FORMAT_VERSION, PLAIN_JSON_TEXT_FORMAT_VERSION),
            (
                PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION,
                PLAIN_JSON_TEXT_FORMAT_VERSION,
            ),
            (ENCRYPTED_FORMAT_VERSION, ENCRYPTED_JSON_TEXT_FORMAT_VERSION),
            (
                ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION,
                ENCRYPTED_JSON_TEXT_FORMAT_VERSION,
            ),
            (
                PLAIN_JSON_TEXT_FORMAT_VERSION,
                PLAIN_JSON_TEXT_FORMAT_VERSION,
            ),
        ] {
            assert_eq!(with_json_text(from), to, "{from}");
            assert!(has_json_text(to) && has_schema_index_names(to));
            assert!(!has_json_text(from) || from == to);
        }
        assert_eq!(
            with_schema_index_names(PLAIN_JSON_TEXT_FORMAT_VERSION),
            PLAIN_JSON_TEXT_FORMAT_VERSION
        );
        assert!(is_encrypted_format(ENCRYPTED_JSON_TEXT_FORMAT_VERSION));
        assert!(!is_encrypted_format(PLAIN_JSON_TEXT_FORMAT_VERSION));
        // A format past the newest this release reads is refused untouched.
        write_format(&wal, FORMAT_VERSION + 1).unwrap();
        let err = check_format(&wal, false).unwrap_err().to_string();
        assert!(err.contains("reads data format 9 and older"), "{err}");
        assert_eq!(read_format(&wal).unwrap(), Some(FORMAT_VERSION + 1));
    }

    #[test]
    fn schema_type_name_formats_keep_their_number_and_cover_the_earlier_ones() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        std::fs::write(&wal, b"records").unwrap();
        write_format(&wal, PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION).unwrap();
        check_format(&wal, false).unwrap();
        assert_eq!(
            read_format(&wal).unwrap(),
            Some(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION)
        );
        // Format 9 is encrypted: without its key envelope it is refused, not read as plain.
        write_format(&wal, ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION).unwrap();
        let err = check_format(&wal, false).unwrap_err().to_string();
        assert!(err.contains("key envelope"), "{err}");
        for from in [
            PLAIN_FORMAT_VERSION,
            PLAIN_SCHEMA_INDEX_NAMES_FORMAT_VERSION,
            PLAIN_JSON_TEXT_FORMAT_VERSION,
            PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION,
        ] {
            assert_eq!(
                with_schema_type_names(from),
                PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION
            );
        }
        for from in [
            ENCRYPTED_FORMAT_VERSION,
            ENCRYPTED_SCHEMA_INDEX_NAMES_FORMAT_VERSION,
            ENCRYPTED_JSON_TEXT_FORMAT_VERSION,
            ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION,
        ] {
            assert_eq!(
                with_schema_type_names(from),
                ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
            );
        }
        for version in [
            PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION,
            ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION,
        ] {
            assert!(has_schema_type_names(version));
            assert!(has_json_text(version) && has_schema_index_names(version));
            // Raising for json or repeated index names never lowers it.
            assert_eq!(with_json_text(version), version);
            assert_eq!(with_schema_index_names(version), version);
        }
        assert!(!has_schema_type_names(PLAIN_JSON_TEXT_FORMAT_VERSION));
        assert!(is_encrypted_format(
            ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION
        ));
        assert!(!is_encrypted_format(PLAIN_SCHEMA_TYPE_NAMES_FORMAT_VERSION));
        assert_eq!(FORMAT_VERSION, ENCRYPTED_SCHEMA_TYPE_NAMES_FORMAT_VERSION);
    }

    #[test]
    fn an_older_format_is_upgraded_step_by_step_and_resumes_after_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("btree.wal");
        write_format(&wal, 1).unwrap();

        // Step 2 fails: step 1 is recorded as done, the directory stays at format 2.
        let failing = [
            Upgrade {
                from: 1,
                run: step_1,
            },
            Upgrade {
                from: 2,
                run: failing_step_2,
            },
        ];
        assert!(check_with(&wal, 3, &failing).is_err());
        assert_eq!(read_format(&wal).unwrap(), Some(2));
        assert_eq!(*RAN.lock().unwrap(), vec![1]);

        // The next open resumes at step 2 and finishes at format 3.
        let steps = [
            Upgrade {
                from: 1,
                run: step_1,
            },
            Upgrade {
                from: 2,
                run: step_2,
            },
        ];
        check_with(&wal, 3, &steps).unwrap();
        assert_eq!(read_format(&wal).unwrap(), Some(3));
        assert_eq!(*RAN.lock().unwrap(), vec![1, 2]);

        // A format with no step to upgrade it is refused.
        write_format(&wal, 1).unwrap();
        let err = check_with(&wal, 3, &steps[1..]).unwrap_err().to_string();
        assert!(err.contains("cannot upgrade"), "{err}");
    }
}
