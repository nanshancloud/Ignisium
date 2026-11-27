# ADR-0015: Line Index

Status: Accepted, week 13 (initial implementation). Incremental updates are
week 14.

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
   borrowed `&str` or from any `TextStore` through `for_each_in`, so a rope is
   scanned chunk by chunk and is never materialised.
5. **A lookup past the end is `None`, not an error.** Querying is not an edit;
   a scrollbar that asks for a line that no longer exists should not have to
   handle a `Result`.
6. **Week 13 builds the whole index; week 14 makes it incremental.** A
   single-line 100 MiB document takes about 85 ms to index on the rope, which
   is too much to repeat per keystroke. `Document` does not own an index yet:
   the host builds one and rebuilds it, until week 14 decides where the
   incremental state lives.

## Consequences

- Line lookups are `O(log lines)`; line ranges are `O(1)`.
- Building is `O(n)` on both backends and allocates two `usize` per line.
- The CRLF rule is covered across a chunk boundary, so a per-chunk scan cannot
  lose the `\r` of a pair split between two pieces.
- The index is a pure function of the text and the byte offsets, so a future
  incremental update can be checked against a full rebuild in tests.
- Multi-byte characters need no special case: the index records byte offsets
  and never slices, so it cannot cut a character.

## Not decided here

- Whether `Document` owns the index and how an edit updates it (week 14).
- Folding, soft wrap and a grapheme column (later).
- How the index interacts with a multi-cursor selection (later).
