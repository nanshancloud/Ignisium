//! Week 17: the undo stack costs O(edits), not O(document).
//!
//! The operation-log model stores the inverse of each batch, so a record is
//! sized by the edit, not by the text it was applied to. This probe records the
//! same batch on documents of very different sizes and reports the bytes the
//! undo stack retains, to show the two are unrelated.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ignisium-history --test undo_memory_probe -- --ignored --nocapture
//! ```

use std::env;
use std::time::Instant;

use ignisium_core::{Document, TextEdit, TextOffset};
use ignisium_history::UndoManager;

const MIB: usize = 1024 * 1024;

/// Default document sizes; `IGNISIUM_UNDO_BYTES` runs one exact size instead.
fn sizes() -> Vec<usize> {
    env::var("IGNISIUM_UNDO_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|size| vec![size])
        .unwrap_or_else(|| vec![MIB, 100 * MIB])
}

/// Number of edits recorded into each undo stack.
fn edits() -> usize {
    env::var("IGNISIUM_UNDO_EDITS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(10_000)
}

#[test]
#[ignore = "run manually: measures undo-stack retention, not a unit invariant"]
fn undo_stack_retention_is_independent_of_document_size() {
    let edits = edits();

    println!(
        "{:<12} {:>12} {:>14} {:>14} {:>12}",
        "doc size", "record (ms)", "retained B", "retained/step", "steps"
    );

    for size in sizes() {
        // A long single line, so the document is large but the edits are small.
        let mut document = Document::from_text(&"a".repeat(size));
        let mut manager = UndoManager::new();

        let start = Instant::now();
        for i in 0..edits {
            // One single-character insertion near the front, every edit the
            // same size, so the stack is a clean product of edit count and
            // edit size.
            let offset = TextOffset((i * 997) % (size + i + 1));
            manager
                .record(&mut document, &[TextEdit::insert(offset, "x")])
                .unwrap();
        }
        let elapsed = start.elapsed();

        let retained = manager.retained_bytes();
        println!(
            "{:>10} MiB {:>10.1} {:>14} {:>14} {:>12}",
            size / MIB,
            elapsed.as_secs_f64() * 1000.0,
            retained,
            retained / edits,
            manager.undo_len(),
        );
    }
}
