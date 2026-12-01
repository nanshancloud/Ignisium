//! Week 12: a single line is not a small document with fewer newlines.
//!
//! The probe builds each document before the timer starts, so the numbers are
//! for the operation alone - `criterion`'s `iter_batched` would include a copy
//! of the whole line in every iteration (see `benches/backends.rs`).
//!
//! Run with:
//!
//! ```text
//! cargo test --release --test long_line_probe -- --ignored --nocapture
//! IGNISIUM_LONG_LINE_BYTES=524288000 cargo test --release --test long_line_probe -- --ignored --nocapture
//! ```

use std::env;
use std::hint::black_box;
use std::ops::ControlFlow;
use std::time::Instant;

use ignisium_core::{
    Document, LineIndex, RopeTextStore, StringTextStore, TextOffset, TextRange, TextStore,
};

const MIB: usize = 1024 * 1024;

/// Default sizes; `IGNISIUM_LONG_LINE_BYTES` runs one exact size instead.
fn sizes() -> Vec<usize> {
    env::var("IGNISIUM_LONG_LINE_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|size| vec![size])
        .unwrap_or_else(|| vec![10 * MIB, 100 * MIB])
}

fn measure<F: FnOnce()>(name: &str, operation: F) {
    let start = Instant::now();
    operation();
    println!(
        "    {name:<16} {:>10.3} ms",
        start.elapsed().as_secs_f64() * 1000.0
    );
}

/// The read boundary is unchanged: chunks become observable only as the
/// argument of `for_each_in`. Counting them here is a diagnostic, not a new
/// API (ADR-0014).
fn chunk_summary<S: TextStore>(document: &Document<S>) -> (usize, usize) {
    let mut pieces = 0;
    let mut longest = 0;

    document
        .for_each_in(
            TextRange::new(TextOffset(0), TextOffset(document.len())),
            &mut |piece| {
                pieces += 1;
                longest = longest.max(piece.len());

                ControlFlow::Continue(())
            },
        )
        .unwrap();

    (pieces, longest)
}

fn probe<S: TextStore + Clone>(backend: &str, text: &str, load: fn(&str) -> S) {
    let size = text.len();
    let middle = size / 2;
    let viewport = TextRange::new(TextOffset(middle), TextOffset(middle + 64 * 1024));

    println!("  [{backend}]");

    let document = Document::from_store(load(text));
    let (pieces, longest) = chunk_summary(&document);
    println!("    pieces          {pieces:>10}");
    println!("    longest piece   {longest:>10}");

    let document = Document::from_store(load(text));
    measure("clone", || {
        let copy = document.clone();
        black_box(copy.len());
    });

    // A single line has no useful line lookup, but the build still has to scan
    // every byte. That is the cost incremental indexing removes in week 14.
    let document = Document::from_store(load(text));
    measure("line_index", || {
        let index = LineIndex::from_store(document.store()).unwrap();
        black_box(index.line_count());
    });

    let mut index = LineIndex::from_store(document.store()).unwrap();
    measure("line_index_edit", || {
        let at = TextOffset(middle);
        index.apply_edit(TextRange::new(at, at), "x").unwrap();
        black_box(index.line_count());
    });

    let mut document = Document::from_store(load(text));
    measure("append", || {
        document.insert(TextOffset(size), "x").unwrap();
        black_box(document.len());
    });

    let mut document = Document::from_store(load(text));
    measure("middle_insert", || {
        document.insert(TextOffset(middle), "x").unwrap();
        black_box(document.len());
    });

    let document = Document::from_store(load(text));
    measure("viewport_64k", || {
        let mut bytes = 0;
        document
            .for_each_in(viewport, &mut |piece| {
                bytes += piece.len();

                ControlFlow::Continue(())
            })
            .unwrap();
        black_box(bytes);
    });

    let document = Document::from_store(load(text));
    measure("seek_middle", || {
        black_box(document.is_char_boundary(TextOffset(middle)));
    });

    let mut document = Document::from_store(load(text));
    measure("delete_64k", || {
        document.delete(viewport).unwrap();
        black_box(document.len());
    });
}

#[test]
#[ignore = "allocates at least 10 MiB, run it explicitly"]
fn long_line_probe() {
    for size in sizes() {
        println!("\n=== single line: {size} bytes ===");
        let text = "a".repeat(size);

        probe("string", &text, StringTextStore::from_text);
        probe("rope", &text, RopeTextStore::from_text);
    }
}
