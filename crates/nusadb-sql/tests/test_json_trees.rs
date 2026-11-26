//! The tree a JSON document is read into is counted from its text before it is read. The count is
//! at least what reading it allocates and holds, each block with the room the allocator takes beside
//! it, and not far above it, for documents of every shape: small objects, nested arrays, wide
//! objects, long strings, numbers, empty containers and mixes of them.
//!
//! An allocator of its own counts the blocks this binary holds, so this lives in its own test binary
//! and measures in one test.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test harness asserts via unwrap/panic"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use nusadb_sql::json;

/// The system allocator, counting the blocks it holds at the size the count models for each.
struct Blocks;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(size: usize) {
    let live = LIVE.fetch_add(json::block(size), Ordering::Relaxed) + json::block(size);
    PEAK.fetch_max(live, Ordering::Relaxed);
}

fn shrank(size: usize) {
    LIVE.fetch_sub(json::block(size), Ordering::Relaxed);
}

// SAFETY: every call is passed to the system allocator with the arguments it was given, and what it
// returns is returned unchanged; the counting beside it allocates nothing.
unsafe impl GlobalAlloc for Blocks {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract for `alloc` is passed on unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        shrank(layout.size());
        // SAFETY: the caller's contract for `dealloc` is passed on unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's contract for `realloc` is passed on unchanged.
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if !moved.is_null() {
            // A block that moves is held twice for a moment.
            grew(new_size);
            shrank(layout.size());
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Blocks = Blocks;

fn array(element: &str, n: usize) -> String {
    format!("[{}]", vec![element; n].join(","))
}

/// Documents of each shape, large enough that their text is read for the count.
fn shapes() -> Vec<(&'static str, String)> {
    let wide = |n: usize| {
        format!(
            "{{{}}}",
            (0..n)
                .map(|i| format!("\"key{i}\":{i}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let deep = |levels: usize, leaf: &str| {
        format!("{}{leaf}{}", "{\"a\":".repeat(levels), "}".repeat(levels))
    };
    let record = r#"{"id":12345,"name":"Ada Lovelace","tags":["math","engines"],"score":98.25,"active":true,"address":{"city":"London","zip":null},"history":[{"y":1843,"n":"notes"},{"y":1852,"n":""}]}"#;
    vec![
        ("two-key objects", array(r#"{"a":1,"b":2}"#, 50_000)),
        ("three-key objects", array(r#"{"a":1,"b":2,"c":3}"#, 50_000)),
        ("nested arrays", array("[[[1]]],[[[2]]]", 30_000)),
        ("numbers", array("1,2,3,4", 50_000)),
        ("one number", array("0", 200_000)),
        (
            "strings",
            array("\"abcdefghijklmnopqrstuvwxyz0123456789\"", 50_000),
        ),
        ("literals", array("null,true,false,null", 50_000)),
        ("empty containers", array("{},[],{},[]", 50_000)),
        ("one empty key", array(r#"{"":0}"#, 50_000)),
        ("wide object", wide(60_000)),
        ("deep objects", array(&deep(60, "1"), 500)),
        (
            "long strings",
            array(&format!("\"{}\"", "x\\n\\\"y".repeat(20_000)), 20),
        ),
        ("unicode", array("\"\\u00e9t\\u00e9 \u{1f600}\"", 50_000)),
        ("decimals", array("-12345.678901234567890", 50_000)),
        ("records", array(record, 10_000)),
        (
            "mixed nesting",
            array(r#"[{"a":[1,{"b":[2,[3,{"c":4}]]}]}]"#, 20_000),
        ),
    ]
}

#[test]
fn a_documents_tree_is_counted_at_least_at_what_reading_it_takes() {
    for (name, text) in shapes() {
        let counted = json::tree_size(&text).bytes;
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let tree = json::parse(&text).unwrap_or_else(|| panic!("{name}: does not parse"));
        let held = LIVE.load(Ordering::Relaxed) - before;
        let peak = PEAK.load(Ordering::Relaxed) - before;
        drop(tree);
        println!(
            "{name:18} text {:>9} counted {counted:>10} held {held:>10} peak {peak:>10} ({}% of held)",
            text.len(),
            counted * 100 / held.max(1)
        );
        assert!(
            counted >= held,
            "{name}: counted {counted}, the tree holds {held}"
        );
        // While it reads, the parser holds a few blocks beside the tree (a number on its way to its
        // canonical form, the scratch of an escaped string).
        assert!(
            counted.saturating_add(64 << 10) >= peak,
            "{name}: counted {counted}, reading it held {peak} at once"
        );
        assert!(
            counted <= held.saturating_mul(16) / 10,
            "{name}: counted {counted}, far above the {held} the tree holds"
        );
    }
    // A short document is counted from its length, at the most any of its length takes.
    for text in [
        r#"{"":{"":{"":{"":{"":0}}}}}"#,
        r#"[{"":0},{"":0},{"":0}]"#,
        "[[[[[[[[[[1]]]]]]]]]]",
        r#"{"a":"b"}"#,
    ] {
        let counted = json::tree_size(text).bytes;
        let before = LIVE.load(Ordering::Relaxed);
        let tree = json::parse(text).unwrap();
        let held = LIVE.load(Ordering::Relaxed) - before;
        drop(tree);
        assert!(counted >= held, "{text}: counted {counted}, held {held}");
    }
}
