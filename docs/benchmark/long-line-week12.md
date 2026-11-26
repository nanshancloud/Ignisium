# Long Line Benchmark v1 (week 12)

## Scope

A single line is not a small document with fewer newlines: a viewport over one
line is a viewport over the whole text. This report measures the operations the
core can perform today on a 10 MiB and a 100 MiB line, on both backends.

Not measured here: selection, search, layout and rendering. Those capabilities
do not exist yet (W15, W18, W23+). This is the storage/edit baseline they will
have to build on.

## Method

`crates/ignisium-core/tests/long_line_probe.rs` builds each document before
starting the timer, so a measurement is the operation alone. Numbers below are
one run in release mode on Windows x64; they are an order-of-magnitude probe,
not a median over many runs. The read-strategy figures are the median of 21
runs from `tests/backend_probe.rs`.

```text
cargo test --release --test long_line_probe -- --ignored --nocapture
cargo test --release --test backend_probe read_strategy_comparison -- --ignored --nocapture
```

To probe a size that needs more memory:

```text
IGNISIUM_LONG_LINE_BYTES=524288000 cargo test --release --test long_line_probe -- --ignored --nocapture
```

## Results

### Single line, one operation each

| Size | Backend | append 1 B | insert at middle | viewport 64 KiB (`for_each_in`) | seek middle | delete 64 KiB |
|---:|---|---:|---:|---:|---:|---:|
| 10 MiB | String | 2.433 ms | 2.144 ms | 0.000 ms | 0.000 ms | 0.384 ms |
| 10 MiB | Rope | 0.014 ms | 0.004 ms | 0.002 ms | 0.000 ms | 0.014 ms |
| 100 MiB | String | 22.641 ms | 27.696 ms | 0.000 ms | 0.000 ms | 4.424 ms |
| 100 MiB | Rope | 0.010 ms | 0.007 ms | 0.003 ms | 0.001 ms | 0.016 ms |

The 100 MiB string edit takes 22–28 ms, longer than one 60 Hz frame. The rope
stays in microseconds and does not grow with the document. A viewport read is
cheap on both backends when it goes through `for_each_in`; the string backend
borrows the whole line, the rope hands over only the chunks it touches.

### Chunk count after the G9 fix

`chunk_text` used to cut at the previous character boundary, which made every
ASCII chunk 1023 bytes and added a 1-byte tail. It now cuts at the current
boundary (a UTF-8 boundary in every backend), so a chunk uses the full
`MAX_CHUNK` of 1024 bytes.

| Size | String pieces | Rope pieces | Longest piece |
|---:|---:|---:|---:|
| 10 MiB | 1 | 10 240 | 1024 B |
| 100 MiB | 1 | 102 400 | 1024 B |

At 500 MiB that is about 512 000 chunks. With `MAX_BRANCHING = 8` the tree is
about six levels deep; the 64 KiB viewport read above visits roughly 64 chunks
and costs microseconds. There is no structural reason to change the constant:
a larger chunk would trade tree height for more copied bytes per touched
chunk, and the measured read is already dominated by the visitor, not by the
walk. `MAX_CHUNK` stays 1024 (ADR-0014 decision 3).

### W10 read strategy, re-measured after the fix

Reading a tenth of the document (median of 21 runs):

| Size | String `text_in` | Rope `text_in` | Rope `for_each_in` | Visits |
|---:|---:|---:|---:|---:|
| 1 MiB | 100 ns | 42.50 µs | 900 ns | 103 |
| 10 MiB | 200 ns | 390.20 µs | 7.6 µs | 1024 |
| 100 MiB | 500 ns | 5897.1 µs | 140.3 µs | 10 240 |

The conclusion of ADR-0011 is unchanged: a viewport, a search scan and a line
index must use `for_each_in`, never `text_in` on the rope. The G9 fix lowers the
chunk count by about 1% and does not change the shape of the result.

## Conclusion

- The storage layer has no long-line-specific bottleneck: edits and viewport
  reads are bounded by the touched region, not by the line length.
- `for_each_in` is the only read path the next capabilities should use.
- `MAX_CHUNK = 1024` is kept; the off-by-one in `chunk_text` is fixed.
- A 500 MiB / 1 GiB run is supported by the probe but was not performed for
  this report; the 100 MiB data and the tree height make a qualitative change
  at those sizes unlikely, but that is a prediction, not a measurement.

## Relation to the plan

- Executes the W12 long-line task and the chunk-constant re-validation from
  ADR-0014 decision 3.
- Closes G9's `chunk_text` item; the remaining G9 items stay scheduled for W28.
- G10 (node coalescing), `TextStore::replace`, lockstep equality and the empty
  range read contract landed in the same week; see `docs/design/open-design-gaps.md`.
