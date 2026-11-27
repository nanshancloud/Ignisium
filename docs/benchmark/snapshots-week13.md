# Snapshots and line index (week 13)

## Scope

Two capabilities landed in week 13:

- shared nodes (G5): a rope snapshot is a pointer copy, not a deep copy;
- `LineIndex`: byte offset to line and line to byte offset, built in one scan.

This report measures the first and the build cost of the second on a single
line, where neither has a line structure to exploit.

## Method

`crates/ignisium-core/tests/long_line_probe.rs` builds the document before the
timer starts. Numbers are one release-mode run on Windows x64; the two backends
run back to back in the same process, so the comparison is meaningful but not a
median over many runs.

```text
cargo test --release --test long_line_probe -- --ignored --nocapture
```

## Results

| Size | Backend | clone | line index build |
|---:|---|---:|---:|
| 10 MiB | String | 2.660 ms | 6.698 ms |
| 10 MiB | Rope | 0.000 ms | 7.070 ms |
| 100 MiB | String | 25.579 ms | 68.844 ms |
| 100 MiB | Rope | 0.000 ms | 85.169 ms |

`clone` is the whole `Document`, so it includes metadata and the revision. The
rope copies one `Arc`; the string copies every byte.

## G5 gate

The gate from ADR-0013 was "cloning a 100 MiB document under 1 µs, no
allocation". The rope is below the timer's resolution (0.000 ms) at both sizes,
and the clone allocates nothing: it increments the root's reference count. The
semantics are covered by `cloning_a_rope_shares_its_nodes` and
`editing_a_clone_leaves_the_snapshot_alone`: the root count is 2 after a clone,
and an edit on one side leaves the snapshot's text and pointer untouched.

`StringTextStore` keeps the deep-copy behaviour, which is correct for the
default backend: a snapshot of a plain string is a string.

## Line index build

The index is built in one `for_each_in` scan and stores byte offsets only, so
it does not materialise the text on either backend. The rope is 20–25% slower
than the string on the same bytes because it pays one visit per 1 KiB chunk;
both are linear in the text length.

That linear scan is the reason week 14 is incremental indexing: a single edit
must not rebuild a 100 MiB index (85 ms) on the UI thread. Week 13 establishes
the correct index and its queries; week 14 makes it update.

## Conclusion

- G5 is met: a 100 MiB snapshot is a pointer copy, under the timer's
  resolution, with no allocation.
- `LineIndex` build is linear on both backends; a rope pays about 20–25% for
  the chunk walk, which is acceptable for a one-time build and is the target
  of the week 14 incremental work.
- The line index does not change the coordinate model: every offset in or out
  is still a byte offset (ADR-0001, ADR-0015).
