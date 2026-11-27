//! Line indexing: byte offset to line, line to byte offset.
//!
//! A line number is a convenience for the host, not a second coordinate:
//! every offset handed in or out is still a byte offset (ADR-0001). Lines are
//! zero-based, a line ends before its `\n`, and the `\r` of a `\r\n` pair is
//! not part of the line either (ADR-0015).
//!
//! Week 13 builds the whole index once. Incremental updates on an edit are
//! week 14; until then the host rebuilds or accepts the scan.

use std::ops::ControlFlow;

use crate::text::TextStore;
use crate::{TextOffset, TextRange};

/// A zero-based line number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineNumber(pub usize);

/// The start and end of every line of a text.
///
/// The index stores byte offsets only, so it does not depend on how the text
/// is stored: it can be built from a borrowed `&str` or from a backend by
/// walking its pieces, without materialising the whole text (ADR-0015).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    /// Byte offset where each line starts; always begins with `0`.
    starts: Vec<usize>,

    /// Byte offset where each line ends, before `\n` or `\r\n`.
    ends: Vec<usize>,

    /// Length of the indexed text.
    len: usize,
}

impl LineIndex {
    /// Builds the index of `text` in one scan.
    pub fn new(text: &str) -> Self {
        Self::build(text.len(), |emit| emit(text))
    }

    /// Builds the index of a backend without materialising it.
    ///
    /// The whole text is walked through `TextStore::for_each_in`, so a rope
    /// pays one visit per chunk and no copy (ADR-0011, ADR-0014).
    pub fn from_store<S: TextStore>(store: &S) -> Self {
        let len = store.len();

        Self::build(len, |emit| {
            let result = store.for_each_in(
                TextRange::new(TextOffset(0), TextOffset(len)),
                &mut |piece| {
                    emit(piece);

                    ControlFlow::Continue(())
                },
            );

            debug_assert!(result.is_ok(), "the whole range of a store is valid");
        })
    }

    /// Number of bytes in the indexed text.
    pub fn len_bytes(&self) -> usize {
        self.len
    }

    /// Number of lines. An empty text has one, empty line.
    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    /// Byte offset where `line` starts, or `None` if it does not exist.
    pub fn line_start(&self, line: LineNumber) -> Option<TextOffset> {
        self.starts.get(line.0).copied().map(TextOffset)
    }

    /// The content of `line`, without its line break.
    ///
    /// The result is empty for an empty line and for the empty line after a
    /// trailing newline. Unlike reading a range, this never allocates.
    pub fn line_range(&self, line: LineNumber) -> Option<TextRange> {
        let start = *self.starts.get(line.0)?;
        let end = *self.ends.get(line.0)?;

        Some(TextRange::new(TextOffset(start), TextOffset(end)))
    }

    /// The line that contains `offset`.
    ///
    /// An offset on a line break belongs to the line that break ends; the end
    /// of the text belongs to the last line. An offset past the end is `None`
    /// rather than an error, because a line lookup is a query, not an edit.
    pub fn line_of_offset(&self, offset: TextOffset) -> Option<LineNumber> {
        if offset.0 > self.len {
            return None;
        }

        // `starts[0]` is `0`, so the partition point is at least one.
        let index = self.starts.partition_point(|&start| start <= offset.0);

        Some(LineNumber(index - 1))
    }

    /// One scan over the text, shared by the borrowed and backend constructors.
    fn build(len: usize, mut emit: impl FnMut(&mut dyn FnMut(&str))) -> Self {
        let mut starts = vec![0];
        let mut ends = Vec::new();
        let mut offset = 0;
        let mut previous: Option<u8> = None;

        emit(&mut |piece: &str| {
            for (index, byte) in piece.bytes().enumerate() {
                let absolute = offset + index;

                if byte == b'\n' {
                    // `\r\n` is one break: the `\r` is not line content.
                    let end = if previous == Some(b'\r') {
                        absolute - 1
                    } else {
                        absolute
                    };

                    ends.push(end);
                    starts.push(absolute + 1);
                }

                previous = Some(byte);
            }

            offset += piece.len();
        });

        ends.push(len);

        Self { starts, ends, len }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{RopeTextStore, StringTextStore};

    fn line(index: &LineIndex, line: usize) -> Option<(usize, usize)> {
        index
            .line_range(LineNumber(line))
            .map(|range| (range.start.0, range.end.0))
    }

    #[test]
    fn an_empty_text_has_one_empty_line() {
        let index = LineIndex::new("");

        assert_eq!(index.line_count(), 1);
        assert_eq!(index.len_bytes(), 0);
        assert_eq!(line(&index, 0), Some((0, 0)));
        assert_eq!(index.line_of_offset(TextOffset(0)), Some(LineNumber(0)));
    }

    #[test]
    fn a_text_without_a_break_is_one_line() {
        let index = LineIndex::new("abc");

        assert_eq!(index.line_count(), 1);
        assert_eq!(line(&index, 0), Some((0, 3)));
    }

    #[test]
    fn every_break_starts_the_next_line() {
        let index = LineIndex::new("a\nbb\nccc");

        assert_eq!(index.line_count(), 3);
        assert_eq!(line(&index, 0), Some((0, 1)));
        assert_eq!(line(&index, 1), Some((2, 4)));
        assert_eq!(line(&index, 2), Some((5, 8)));
    }

    #[test]
    fn a_trailing_break_leaves_an_empty_last_line() {
        let index = LineIndex::new("a\nb\n");

        assert_eq!(index.line_count(), 3);
        assert_eq!(line(&index, 0), Some((0, 1)));
        assert_eq!(line(&index, 1), Some((2, 3)));
        assert_eq!(line(&index, 2), Some((4, 4)));
        assert_eq!(index.line_of_offset(TextOffset(4)), Some(LineNumber(2)));
    }

    #[test]
    fn crlf_is_one_break_and_the_cr_is_not_content() {
        let index = LineIndex::new("a\r\nb\r\n");

        assert_eq!(index.line_count(), 3);
        assert_eq!(line(&index, 0), Some((0, 1)));
        assert_eq!(line(&index, 1), Some((3, 4)));
        assert_eq!(line(&index, 2), Some((6, 6)));
    }

    #[test]
    fn consecutive_breaks_are_empty_lines() {
        let index = LineIndex::new("\n\n");

        assert_eq!(index.line_count(), 3);
        assert_eq!(line(&index, 0), Some((0, 0)));
        assert_eq!(line(&index, 1), Some((1, 1)));
        assert_eq!(line(&index, 2), Some((2, 2)));
    }

    #[test]
    fn offsets_are_utf8_bytes() {
        let index = LineIndex::new("你\n好");

        assert_eq!(index.line_count(), 2);
        // "你" is three bytes, the break is one, "好" is three.
        assert_eq!(line(&index, 0), Some((0, 3)));
        assert_eq!(line(&index, 1), Some((4, 7)));
        assert_eq!(index.line_of_offset(TextOffset(3)), Some(LineNumber(0)));
        assert_eq!(index.line_of_offset(TextOffset(4)), Some(LineNumber(1)));
    }

    #[test]
    fn an_offset_past_the_end_has_no_line() {
        let index = LineIndex::new("abc");

        assert_eq!(index.line_of_offset(TextOffset(4)), None);
        assert_eq!(index.line_of_offset(TextOffset(usize::MAX)), None);
    }

    #[test]
    fn a_line_that_does_not_exist_has_no_range() {
        let index = LineIndex::new("abc");

        assert_eq!(index.line_start(LineNumber(1)), None);
        assert_eq!(index.line_range(LineNumber(1)), None);
        assert_eq!(index.line_range(LineNumber(usize::MAX)), None);
    }

    #[test]
    fn a_rope_backend_builds_the_same_index_without_materialising() {
        let text = format!("{}\r\n{}\n{}", "a".repeat(3_000), "b".repeat(2_000), "c");

        let from_text = LineIndex::new(&text);
        let from_string = LineIndex::from_store(&StringTextStore::from_text(&text));
        let from_rope = LineIndex::from_store(&RopeTextStore::from_text(&text));

        assert_eq!(from_text, from_string);
        assert_eq!(from_text, from_rope);
        assert_eq!(from_rope.line_count(), 3);
    }

    #[test]
    fn the_crlf_state_survives_a_chunk_boundary() {
        // The `\r` and `\n` are placed across the 1 KiB chunk edge, so a
        // per-piece scan has to carry the previous byte into the next piece.
        let text = format!("{}\r\nrest", "a".repeat(1023));
        let index = LineIndex::from_store(&RopeTextStore::from_text(&text));

        assert_eq!(index.line_count(), 2);
        assert_eq!(line(&index, 0), Some((0, 1023)));
        assert_eq!(line(&index, 1), Some((1025, 1029)));
    }
}
