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

use crate::edit::{Effective, EffectiveKind, normalize};
use crate::error::{TextError, TextResult};
use crate::text::TextStore;
use crate::{TextEdit, TextOffset, TextRange};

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
    ///
    /// A backend that returns an error for the full range breaks the read
    /// contract, so the error is surfaced instead of being swallowed: a host
    /// must never receive an index that silently disagrees with its text
    /// (ADR-0015 decision 4).
    pub fn from_store<S: TextStore>(store: &S) -> TextResult<Self> {
        let len = store.len();
        let mut read_error = None;

        let index = Self::build(len, |emit| {
            let result = store.for_each_in(
                TextRange::new(TextOffset(0), TextOffset(len)),
                &mut |piece| {
                    emit(piece);

                    ControlFlow::Continue(())
                },
            );

            read_error = result.err();
        });

        match read_error {
            Some(error) => Err(error),
            None => Ok(index),
        }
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

    /// Updates the index for one edit without reading the text.
    ///
    /// `range` and `replacement` are the same values the edit pipeline passed
    /// to the store. Byte offsets and character boundaries must already have
    /// been validated there: an index has no text to check them against, so
    /// this checks only that the range is ordered and inside the text.
    ///
    /// Only `replacement` is scanned. The lines the edit touches are rebuilt
    /// from the offsets already in the index, and the offsets behind the edit
    /// are shifted by the length difference. Editing a 100 MiB single line
    /// therefore costs the length of the inserted text, not the length of the
    /// document (ADR-0015).
    ///
    /// A `\r\n` pair split by the edit boundary is not handled exactly: when
    /// the edit lands between `\r` and `\n`, the affected line's end can be
    /// off by one byte. A host that edits CRLF text at that byte must rebuild
    /// the index from the store instead of relying on the incremental update
    /// (ADR-0015).
    pub fn apply_edit(&mut self, range: TextRange, replacement: &str) -> TextResult<()> {
        if range.start.0 > range.end.0 {
            return Err(TextError::InvalidRange {
                start: range.start.0,
                end: range.end.0,
            });
        }

        if range.end.0 > self.len {
            return Err(TextError::OffsetOutOfRange {
                offset: range.end.0,
                len: self.len,
            });
        }

        let start = range.start.0;
        let end = range.end.0;
        let inserted = replacement.len();
        let delta = (inserted as i128 - (end - start) as i128)
            .clamp(isize::MIN as i128, isize::MAX as i128) as isize;

        // The lines that contain the two endpoints are the only ones whose
        // structure can change: every break between them is inside the edit.
        let first = self
            .line_of_offset(TextOffset(start))
            .expect("start was checked above")
            .0;
        let last = self
            .line_of_offset(TextOffset(end))
            .expect("end was checked above")
            .0;

        let breaks = replacement.bytes().filter(|&byte| byte == b'\n').count();
        let mut starts = Vec::with_capacity(first + 1 + breaks + self.starts.len() - last - 1);
        let mut ends = Vec::with_capacity(starts.capacity());

        starts.extend_from_slice(&self.starts[..=first]);
        ends.extend_from_slice(&self.ends[..first]);

        let bytes = replacement.as_bytes();
        let mut index = 0;

        while index < bytes.len() {
            if bytes[index] == b'\n' {
                let break_len = if index >= 1 && bytes[index - 1] == b'\r' {
                    2
                } else {
                    1
                };

                ends.push(start + index + 1 - break_len);
                index += 1;

                if index < bytes.len() {
                    starts.push(start + index);
                }
            } else {
                index += 1;
            }
        }

        // A trailing break leaves an empty last line (ADR-0015).
        if bytes.last() == Some(&b'\n') {
            starts.push(start + inserted);
        }

        // The last touched line keeps its old end, shifted; its start came
        // from the prefix above or from a break in the replacement.
        ends.push(self.ends[last].saturating_add_signed(delta));

        starts.extend(
            self.starts[last + 1..]
                .iter()
                .map(|&offset| offset.saturating_add_signed(delta)),
        );
        ends.extend(
            self.ends[last + 1..]
                .iter()
                .map(|&offset| offset.saturating_add_signed(delta)),
        );

        self.starts = starts;
        self.ends = ends;
        self.len = self.len.saturating_add_signed(delta);

        Ok(())
    }

    /// Updates the index for a whole batch, in the same order the document
    /// applies it.
    ///
    /// A host that keeps an index next to a `Document` passes the same
    /// `edits` it handed to `apply_batch`, after the batch succeeded. The
    /// edits are normalized and applied back to front here, exactly like the
    /// document does, so the host does not have to reproduce the ordering or
    /// the no-op rules itself (ADR-0015 decision 6).
    pub fn apply_edits(&mut self, edits: &[TextEdit]) -> TextResult<()> {
        let effective = normalize(edits);
        let mut ordered: Vec<&Effective<'_>> = effective.iter().collect();

        ordered.sort_by(|left, right| {
            right
                .span()
                .start
                .cmp(&left.span().start)
                .then_with(|| left.is_insertion().cmp(&right.is_insertion()))
                .then_with(|| right.index().cmp(&left.index()))
        });

        for edit in ordered {
            match edit.kind() {
                EffectiveKind::Insert { offset, text } => {
                    self.apply_edit(TextRange::new(offset, offset), text)?;
                }
                EffectiveKind::Delete { range } => self.apply_edit(range, "")?,
                EffectiveKind::Replace { range, text } => self.apply_edit(range, text)?,
            }
        }

        Ok(())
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
    use crate::Document;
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
        let from_string = LineIndex::from_store(&StringTextStore::from_text(&text)).unwrap();
        let from_rope = LineIndex::from_store(&RopeTextStore::from_text(&text)).unwrap();

        assert_eq!(from_text, from_string);
        assert_eq!(from_text, from_rope);
        assert_eq!(from_rope.line_count(), 3);
    }

    #[test]
    fn the_crlf_state_survives_a_chunk_boundary() {
        // The `\r` and `\n` are placed across the 1 KiB chunk edge, so a
        // per-piece scan has to carry the previous byte into the next piece.
        let text = format!("{}\r\nrest", "a".repeat(1023));
        let index = LineIndex::from_store(&RopeTextStore::from_text(&text)).unwrap();

        assert_eq!(index.line_count(), 2);
        assert_eq!(line(&index, 0), Some((0, 1023)));
        assert_eq!(line(&index, 1), Some((1025, 1029)));
    }

    fn edit_range(start: usize, end: usize) -> TextRange {
        TextRange::new(TextOffset(start), TextOffset(end))
    }

    fn edit_text(text: &str, range: TextRange, replacement: &str) -> String {
        let mut out = text.to_string();
        out.replace_range(range.start.0..range.end.0, replacement);
        out
    }

    fn next_random(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);

        *state >> 33
    }

    fn random_boundary(text: &str, state: &mut u64) -> usize {
        let mut offset = (next_random(state) as usize) % (text.len() + 1);

        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }

        offset
    }

    #[test]
    fn incremental_edits_match_a_full_rebuild() {
        let original = "abc\ndef\nghi\njkl";

        // Insertion, break replacement, cross-line delete, multi-line insert,
        // whole-text delete, and a trailing break.
        for (range, replacement) in [
            (edit_range(3, 3), "X"),
            (edit_range(3, 4), "X"),
            (edit_range(2, 6), ""),
            (edit_range(0, 3), "one\ntwo\n"),
            (edit_range(7, 8), "\n"),
            (edit_range(12, 15), "z"),
            (edit_range(0, 15), ""),
            (edit_range(15, 15), "\n"),
        ] {
            let mut index = LineIndex::new(original);

            index.apply_edit(range, replacement).unwrap();

            let expected = edit_text(original, range, replacement);
            assert_eq!(
                index,
                LineIndex::new(&expected),
                "edit {range:?} with {replacement:?}"
            );
        }
    }

    /// The index is compared against a full rebuild after every step, so a
    /// wrong line count or a stale offset fails on the edit that caused it.
    #[test]
    fn a_random_edit_sequence_matches_full_rebuilds() {
        let mut text = String::from("alpha\nbeta\ngamma\n");
        let mut index = LineIndex::new(&text);
        let mut state = 0x1234_5678_9abc_def0_u64;
        let choices = ["", "x", "\n", "y\n", "zz", "a\nb\n"];

        for step in 0..500 {
            let start = random_boundary(&text, &mut state);
            let end = random_boundary(&text, &mut state).max(start);
            let replacement = choices[(next_random(&mut state) as usize) % choices.len()];
            let range = edit_range(start, end);

            index.apply_edit(range, replacement).unwrap();
            text.replace_range(start..end, replacement);

            assert_eq!(
                index,
                LineIndex::new(&text),
                "step {step}, edit {range:?}, inserted {replacement:?}"
            );
        }
    }

    #[test]
    fn incremental_edits_keep_crlf_when_the_pair_is_inside_the_edit() {
        let original = "a\r\nb\r\nc";

        for (range, replacement) in [
            (edit_range(0, 3), "q\n"),
            (edit_range(3, 6), "x\r\n"),
            (edit_range(1, 1), "Z"),
        ] {
            let mut index = LineIndex::new(original);

            index.apply_edit(range, replacement).unwrap();

            assert_eq!(
                index,
                LineIndex::new(&edit_text(original, range, replacement)),
                "edit {range:?} with {replacement:?}"
            );
        }
    }

    #[test]
    fn incremental_edits_reject_bad_offsets_without_changing_the_index() {
        let mut index = LineIndex::new("abc");

        assert_eq!(
            index.apply_edit(edit_range(2, 1), "x"),
            Err(TextError::InvalidRange { start: 2, end: 1 })
        );
        assert!(matches!(
            index.apply_edit(edit_range(0, 4), "x"),
            Err(TextError::OffsetOutOfRange { .. })
        ));
        assert_eq!(index, LineIndex::new("abc"));
    }

    /// A single line has one entry in the index, so the update cannot depend
    /// on the length of the text: no byte of the 1 MiB line is read here.
    #[test]
    fn editing_a_large_single_line_does_not_scan_it() {
        let text = "a".repeat(1024 * 1024);
        let mut index = LineIndex::new(&text);

        index
            .apply_edit(edit_range(512 * 1024, 512 * 1024), "X")
            .unwrap();

        assert_eq!(index.len_bytes(), text.len() + 1);
        assert_eq!(index.line_count(), 1);
    }

    /// `apply_edits` applies the same normalized, back-to-front order as the
    /// document, so a host does not reproduce the ordering or no-op rules.
    #[test]
    fn applying_a_batch_matches_the_document_order() {
        let text = "a\nbb\nccc\n";
        let mut document = Document::from_text(text);

        let edits = vec![
            TextEdit::insert(TextOffset(2), "X"),
            TextEdit::delete(TextRange::new(TextOffset(4), TextOffset(6))),
            TextEdit::replace(TextRange::new(TextOffset(1), TextOffset(2)), "Y\nZ"),
            TextEdit::insert(TextOffset(3), ""),
        ];

        document.apply_edits(&edits).unwrap();

        let mut index = LineIndex::new(text);
        index.apply_edits(&edits).unwrap();

        assert_eq!(index, LineIndex::new(&document.text()));
    }
}
