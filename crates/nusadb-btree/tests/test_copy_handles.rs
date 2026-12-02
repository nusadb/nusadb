//! On Windows a file is copied through handles the engine opens itself, never by the platform's
//! copy call.
//!
//! There `std::fs::copy` is the system's file copy, which is documented to need a source that no
//! handle has open for writing (the live log always is while a checkpoint archives it), and which
//! gives the copy the attributes of its source: a read-only source makes a read-only copy, which
//! Windows then refuses ("access is denied") to open for writing, to flush, or to have a new
//! image renamed over. So `std::fs::copy` may appear in this crate's sources only where the build
//! is not for Windows: under a `#[cfg(unix)]` or `#[cfg(not(windows))]` item, or in the `else`
//! branch of an `if cfg!(windows)`. This scan reads the crate's sources and fails on any other.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "integration test asserts via unwrap/panic"
)]

use std::path::Path;

/// How many lines above a copy the attribute that keeps it off Windows may sit.
const GUARD_REACH: usize = 3;

/// How many lines above an `else` its `if cfg!(windows)` may sit.
const BRANCH_REACH: usize = 12;

/// Every `.rs` file under `dir`, recursively, as `(path, text)`, the path with `/` between its
/// parts on every platform.
fn rust_files(dir: &Path, out: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            out.push((path.to_string_lossy().replace('\\', "/"), text));
        }
    }
}

/// The lines of `text` up to its `#[cfg(test)]` test module: a test may copy as it likes.
fn production_lines(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    let end = lines
        .windows(2)
        .position(|pair| pair[0].trim() == "#[cfg(test)]" && pair[1].trim() == "mod tests {")
        .unwrap_or(lines.len());
    lines[..end].to_vec()
}

/// Whether `line` is a comment.
fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with("//")
}

/// Whether the copy on line `at` runs only where the build is not for Windows.
fn kept_off_windows(lines: &[&str], at: usize) -> bool {
    let attribute = lines[at.saturating_sub(GUARD_REACH)..at].iter().any(|l| {
        let l = l.trim_start();
        l.starts_with("#[cfg(unix)]") || l.starts_with("#[cfg(not(windows))]")
    });
    if attribute {
        return true;
    }
    // The line that opens the copy's block, past any comment.
    let Some(open) = (0..at).rev().find(|&n| !is_comment(lines[n])) else {
        return false;
    };
    if lines[open].trim() != "} else {" {
        return false;
    }
    let indent = lines[open].len() - lines[open].trim_start().len();
    (open.saturating_sub(BRANCH_REACH)..open).rev().any(|n| {
        let line = lines[n];
        line.len() - line.trim_start().len() == indent
            && line.trim_start().starts_with("if cfg!(windows)")
    })
}

/// The places in `sources` where `std::fs::copy` may run on Windows, as `path:line`.
fn offenders(sources: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (path, text) in sources {
        let lines = production_lines(text);
        for (at, line) in lines.iter().enumerate() {
            if line.contains("fs::copy(") && !is_comment(line) && !kept_off_windows(&lines, at) {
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
fn the_scan_tells_a_copy_kept_off_windows_from_one_that_is_not() {
    // A copy that runs on Windows: refused.
    for text in [
        "fn f(a: &Path, b: &Path) -> R {\n    std::fs::copy(a, b)?;\n}",
        "fn f(a: &Path, b: &Path) -> R {\n    fs::copy(a, b).map_err(e)?;\n}",
        "fn f(a: &Path, b: &Path) -> R {\n    if cfg!(windows) {\n        std::fs::copy(a, b)?;\n    \
         } else {\n        g(a, b)?;\n    }\n}",
        "fn f(a: &Path, b: &Path) -> R {\n    if cfg!(unix) {\n        g(a, b)?;\n    } else {\n        \
         std::fs::copy(a, b)?;\n    }\n}",
        "fn f(a: &Path, b: &Path) -> R {\n    #[cfg(windows)]\n    std::fs::copy(a, b)?;\n}",
    ] {
        assert_eq!(offenders(&source(text)).len(), 1, "{text}");
    }
    // A copy kept off Windows, a copy through handles, a comment, or a test: accepted.
    for text in [
        "fn f(a: &Path, b: &Path) -> R {\n    #[cfg(unix)]\n    std::fs::copy(a, b)?;\n}",
        "fn f(a: &Path, b: &Path) -> R {\n    #[cfg(not(windows))]\n    std::fs::copy(a, b)?;\n}",
        "fn f(a: &Path, b: &Path) -> R {\n    if cfg!(windows) {\n        g(a, b)?;\n    } else {\n        \
         // The platform's copy.\n        std::fs::copy(a, b).map_err(e)?;\n        s(b)?;\n    }\n}",
        "fn f(a: &mut File, b: &mut File) -> R {\n    std::io::copy(a, b)?;\n}",
        "fn f() {\n    // std::fs::copy(a, b) is not used here.\n}",
        "fn f() {}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n        std::fs::copy(a, b).unwrap();\n    }\n}",
    ] {
        assert!(offenders(&source(text)).is_empty(), "{text}");
    }
}

#[test]
fn no_file_is_copied_by_the_platform_call_on_windows() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(
        files.iter().any(|(p, _)| p.ends_with("src/engine.rs")),
        "the scan did not find the sources"
    );
    let found = offenders(&files);
    assert!(
        found.is_empty(),
        "std::fs::copy runs on Windows (copy through the engine's own handles there, and keep \
         the platform's copy to a branch that only other platforms take):\n{}",
        found.join("\n")
    );
}
