# Incremental line index (week 14)

## Scope

Week 13 made `LineIndex` correct and linear to build. Week 14 adds
`LineIndex::apply_edit`, which updates the index for one edit without reading
the text. The gate is "one edit must not rescan the whole file".

## Method

`crates/ignisium-core/tests/long_line_probe.rs` builds a document and an index
before the timer starts, then times one operation. Numbers are one release-mode
run on Windows x64; absolute build times vary with machine load, so the useful
comparison is the ratio inside each row.

```text
cargo test --release --test long_line_probe -- --ignored --nocapture
```

| Size | Backend | full build | incremental edit |
|---:|---|---:|---:|
| 10 MiB | String | 3.218 ms | 0.011 ms |
| 10 MiB | Rope | 3.062 ms | 0.002 ms |
| 100 MiB | String | 31.854 ms | 0.002 ms |
| 100 MiB | Rope | 32.121 ms | 0.002 ms |

The edit is a 1-byte insertion in the middle of the single line. Its cost is
independent of the document size: about 2 µs, i.e. four orders of magnitude
below a rebuild of the same document.

## How it works

`apply_edit(range, replacement)` does not read the store. It:

1. finds the two lines containing the endpoints (binary search over `starts`);
2. rebuilds only those lines from the offsets already in the index and the
   line breaks in `replacement`;
3. shifts the offsets behind the edit by the length difference.

The shift is `O(lines)`, not `O(bytes)`, and it is `O(1)` for a single line.
The scan is limited to `replacement`, which is the "affected region" of the
week 14 diagram. Correctness is checked against a full rebuild after every
step of a 500-edit deterministic random sequence, plus explicit cases for
insertion, break replacement, cross-line deletion, whole-text deletion and
CRLF.

## Where the state lives

The incremental state stays in the host's `LineIndex` value. `Document` does
not own one: a host that never displays lines pays nothing, and a host that
does owns the value and calls `apply_edit` for each edit the edit pipeline
accepted. This keeps the week 13 rule (no index allocation for non-viewport
users) and makes the update an explicit, testable call (ADR-0015).

## Limits

- The edit pipeline validates byte offsets and character boundaries before
  the call; an index has no text and can only check that the range is ordered
  and inside the indexed text.
- A `\r\n` pair split across the edit boundary is treated as two breaks. A
  full rebuild resolves that case exactly if a host needs strictness.
- `apply_edit` is additive; the week 13 read API is unchanged.
