# ADR-0015: Line Index

Status: Accepted, week 13 (initial implementation), week 14 (incremental
updates).

## Context

A viewport, a scrollbar and a search result all need to map between a byte
offset and a line. The position model (ADR-0001) makes the byte offset the only
coordinate; a line number is a display convenience that must not become a
second source of truth.

The index has to work with both backends without materialising the text, and
it has to be correct around the boundaries that cost time later: a trailing
newline, CRLF, multi-byte characters, and the end of the text.

## Decision

1. **A line number is zero-based and derived.** Every offset passed in or out
   of `LineIndex` is still a byte offset. No API accepts a column, a grapheme
   index or a line-and-column pair.
2. **A line range excludes its break.** `line_range(line)` returns the bytes
   before `\n`, and for `\r\n` also before the `\r`. A host that wants the
   break asks for the range from `line_start` to the next line start.
3. **Boundaries are defined, not incidental.**
   - an empty text has one empty line;
   - a trailing newline leaves an empty last line;
   - consecutive newlines are empty lines;
   - an offset on a break belongs to the line that break ends;
   - the end of the text belongs to the last line.
4. **The index stores byte offsets only.** It holds `starts` and `ends`, one
   entry per line, and nothing about the storage. It can be built from a
   borrowed `&str` (`new`) or from any `TextStore` through `for_each_in`
   (`from_store`), so a rope is scanned chunk by chunk and is never
   materialised. `from_store` returns `TextResult<Self>`: a backend that
   errors on the full range is surfaced, never silently indexed wrong
   (ADR-0014 decision 4).
5. **A lookup past the end is `None`, not an error.** Querying is not an edit;
   a scrollbar that asks for a line that no longer exists should not have to
   handle a `Result`.
6. **The index is host-owned and week 14 makes it incremental.** `Document`
   does not own an index: a host that never displays lines pays no build cost.
   A host that does owns the `LineIndex` value and calls `apply_edits` with the
   same `TextEdit`s it handed to `apply_batch`, after the batch succeeded. The
   index normalizes and applies them back to front exactly like the document,
   so the host does not reproduce the ordering or the no-op rules. Week 13
   could only rebuild; week 14 updates without reading the store. A 100 MiB
   rebuild takes 30–85 ms, while one edit takes about 2 µs
   (`docs/benchmark/incremental-index-week14.md`).

## Consequences

- Line lookups are `O(log lines)`; line ranges are `O(1)`.
- Building is `O(n)` on both backends and allocates two `usize` per line.
- The CRLF rule is covered across a chunk boundary, so a per-chunk scan cannot
  lose the `\r` of a pair split between two pieces.
- The incremental update is exact except when an edit splits a `\r\n` pair
  (an edit landing between `\r` and `\n`): then the affected line's end can be
  off by one byte, and a host that edits CRLF text at that byte must rebuild
  the index from the text rather than trust the incremental result.
- The index is a pure function of the text and the byte offsets, so the week
  14 incremental update is checked against a full rebuild after every step of
  a 500-edit random sequence.
- An update scans only the inserted text and shifts the offsets behind the
  edit: `O(lines)`, not `O(bytes)`, and `O(1)` for a single line.
- Multi-byte characters need no special case: the index records byte offsets
  and never slices, so it cannot cut a character.
- Offsets shift through `i128` and saturate, matching `OffsetMap` (P1-7); a
  shift that would overflow clamps instead of wrapping.

## Not decided here

- `Document` ownership was decided against in week 14: a convenience handle
  would force a build for hosts that never show lines. The host owns the
  `LineIndex` and the update call.
- Folding, soft wrap and a grapheme column (later).
- How the index interacts with a multi-cursor selection (later).
