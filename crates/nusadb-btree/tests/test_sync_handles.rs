//! A file is made durable through a handle that may write it.
//!
//! A handle opened for reading cannot be flushed on every platform, and a directory cannot be
//! opened as a file on every platform. So a handle from `File::open` (or an `OpenOptions` that
//! neither writes nor appends) may be synced only where the build is for a Unix platform, which is
//! how a directory's entries are made durable. Every other sync goes through a handle opened for
//! writing. This scan reads the sources of every crate in the workspace and fails on a read-only
//! handle that is synced outside a `#[cfg(unix)]` item.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test asserts via unwrap/panic"
)]

use std::path::Path;

/// How many lines a binding is followed to find a sync on it.
const BINDING_REACH: usize = 40;

/// How many lines above an open the `#[cfg(unix)]` that guards its statement may sit.
const GUARD_REACH: usize = 3;

/// Every `.rs` file under `dir`, recursively, as `(path, text)`, the path with `/` between its
/// parts on every platform.
fn rust_files(dir: &Path, out: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            out.push((path.to_string_lossy().replace('\\', "/"), text));
        }
    }
}

/// The name a statement binds the value it opens to: `let f =`, `let mut f =`, `let Ok(f) =` or
/// `&& let Ok(f) =`, read from the text before the open on its line.
fn bound_name(before: &str) -> Option<&str> {
    let before = before
        .strip_suffix("std::fs::")
        .or_else(|| before.strip_suffix("fs::"))
        .unwrap_or(before);
    let lhs = before.trim_end().strip_suffix('=')?.trim_end();
    let lhs = lhs.rsplit("let ").next()?.trim();
    let lhs = lhs.strip_prefix("mut ").unwrap_or(lhs);
    let lhs = lhs
        .strip_prefix("Ok(")
        .and_then(|l| l.strip_suffix(')'))
        .unwrap_or(lhs);
    let name = lhs.split(':').next()?.trim();
    (!name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')).then_some(name)
}

/// Whether `line` syncs `name`: `name.sync_all()` or `name.sync_data()`.
fn syncs(line: &str, name: &str) -> bool {
    [".sync_all()", ".sync_data()"]
        .iter()
        .any(|call| line.contains(&format!("{name}{call}")))
}

/// Where a read-only open starts on line `at` of `lines`: a `File::open(`, or an `OpenOptions` builder
/// that reaches `.open(` within a few lines with neither `.write(true)` nor `.append(true)`.
fn read_only_open(lines: &[&str], at: usize) -> Option<usize> {
    let line = lines[at];
    if let Some(pos) = line.find("File::open(") {
        return Some(pos);
    }
    let pos = line.find("OpenOptions::new()")?;
    let builder: String = lines[at..lines.len().min(at + 8)].concat();
    let end = builder.find(".open(")?;
    let options = &builder[..end];
    (!options.contains(".write(true)") && !options.contains(".append(true)")).then_some(pos)
}

/// The places in `sources` where a read-only handle is synced outside a `#[cfg(unix)]` guard, as
/// `path:line`.
fn offenders(sources: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (path, text) in sources {
        let lines: Vec<&str> = text.lines().collect();
        for at in 0..lines.len() {
            let Some(pos) = read_only_open(&lines, at) else {
                continue;
            };
            // The statement the open starts, up to its `;`, which a long chain spreads over lines.
            let mut statement = lines[at][pos..].to_owned();
            for next in lines.iter().skip(at + 1).take(3) {
                if statement.contains(';') {
                    break;
                }
                statement.push_str(next.trim());
            }
            let statement = statement.split(';').next().unwrap_or_default();
            let chained = statement.contains(".sync_all()") || statement.contains(".sync_data()");
            let line = lines[at];
            let bound = bound_name(&line[..pos]).is_some_and(|name| {
                lines[at..lines.len().min(at + BINDING_REACH)]
                    .iter()
                    .any(|l| syncs(l, name))
            });
            if !chained && !bound {
                continue;
            }
            let guarded = lines[at.saturating_sub(GUARD_REACH)..=at]
                .iter()
                .any(|l| l.trim_start().starts_with("#[cfg(unix)]"));
            if !guarded {
                out.push(format!("{path}:{}", at + 1));
            }
        }
    }
    out
}

fn source(text: &str) -> Vec<(String, String)> {
    vec![("x.rs".to_owned(), text.to_owned())]
}

#[test]
fn the_scan_tells_a_read_only_sync_from_a_guarded_one() {
    // Synced through a handle opened for reading: refused.
    for text in [
        "fn f(p: &Path) -> R { std::fs::write(p, b\"x\")?;\n    File::open(p)?.sync_all()?;\n}",
        "fn f(p: &Path) -> R {\n    std::fs::File::open(p)?.sync_data()?;\n}",
        "fn f(p: &Path) -> R {\n    File::open(p)?\n        .sync_all()?;\n}",
        "fn f(p: &Path) -> R {\n    let file = File::open(p)?;\n    file.sync_all()?;\n}",
        "fn f(p: &Path) -> R {\n    let mut f = std::fs::File::open(p)?;\n    f.sync_data()?;\n}",
        "fn f(p: &Path) -> R {\n    let f = OpenOptions::new()\n        .read(true)\n        .open(p)?;\n    f.sync_all()?;\n}",
        "fn f(p: &Path) {\n    if let Ok(dir) = File::open(p) {\n        let _ = dir.sync_all();\n    }\n}",
    ] {
        assert_eq!(offenders(&source(text)).len(), 1, "{text}");
    }
    // A directory synced under the Unix guard, a handle that writes, or an open never synced.
    for text in [
        "fn f(d: &Path) -> R {\n    #[cfg(unix)]\n    File::open(d)?.sync_all()?;\n}",
        "fn f(d: &Path) {\n    #[cfg(unix)]\n    if let Some(d) = d.parent()\n        && let Ok(dir) = File::open(d)\n    {\n        let _ = dir.sync_all();\n    }\n}",
        "fn f(p: &Path) -> R {\n    OpenOptions::new().write(true).open(p)?.sync_all()?;\n}",
        "fn f(p: &Path) -> R {\n    let f = OpenOptions::new()\n        .append(true)\n        .open(p)?;\n    f.sync_all()?;\n}",
        "fn f(p: &Path) -> R {\n    let f = File::open(p)?;\n    read(f)?;\n}",
        "fn f(p: &Path) -> R {\n    let out = File::create(p)?;\n    out.sync_all()?;\n}",
    ] {
        assert!(offenders(&source(text)).is_empty(), "{text}");
    }
}

#[test]
fn no_handle_opened_for_reading_is_synced_outside_a_unix_guard() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    rust_files(crates, &mut files);
    // This file spells the refused shapes as samples.
    files.retain(|(path, _)| !path.ends_with("tests/test_sync_handles.rs"));
    assert!(
        files
            .iter()
            .any(|(p, _)| p.ends_with("nusadb-btree/src/engine.rs"))
            && files
                .iter()
                .any(|(p, _)| p.ends_with("nusadb-server/src/backup.rs"))
            && files
                .iter()
                .any(|(p, _)| p.ends_with("nusadb-wal/src/writer.rs")),
        "the scan did not find the sources"
    );
    let found = offenders(&files);
    assert!(
        found.is_empty(),
        "a handle opened for reading is synced (open it for writing, or guard a directory sync \
         with #[cfg(unix)]):\n{}",
        found.join("\n")
    );
}
