# Undo memory model (week 17)

## Question

Week 17 asks one question: **does the undo stack grow with the document size?**

The four candidate models are Copy, Snapshot, Delta and Operation Log. Copy and
Snapshot store a whole copy of the text per step, so they grow linearly with
the document; Delta and Operation Log store the change, so they grow with the
edit. Week 16 already chose the Operation Log shape (`ignisium-history` stores
the forward edits and their inverse), so this report measures whether that
choice delivers the promise, and what bounds it.

## Method

`crates/ignisium-history/tests/undo_memory_probe.rs` builds a single-line
document before the timer starts, then records 10 000 one-byte insertions into
an `UndoManager`. `retained_bytes()` sums the payload of every forward and
inverse edit the stack holds - the quantity that actually grows, excluding the
per-record `Vec`/`String` overhead. The same batch is recorded against a 1 MiB
and a 100 MiB document; if the stack is independent of the document, the
retained bytes are identical.

```text
cargo test -p ignisium-history --test undo_memory_probe -- --ignored --nocapture
```

## Results

| Document | record (ms) | retained bytes | bytes / step | steps |
|---:|---:|---:|---:|---:|
| 1 MiB | 132 | 20 000 | 2 | 10 000 |
| 100 MiB | 113 864 | 20 000 | 2 | 10 000 |

`retained bytes` is identical at both document sizes: each one-byte insertion
retains two bytes (the inserted `"x"` in the forward edit and the delete of it
in the inverse). A step costs the edit, not the document.

`record (ms)` does grow with the document, but that is the *edit* cost - the
contiguous `StringTextStore` shifts every byte after the insertion point - not
the undo cost. The stack itself is the same two bytes per step either way.

## Answer

**No.** An undo stack of `k` steps costs `O(sum of the k edits)`, independent of
the document length. A step that changes `e` bytes retains `O(e)` bytes; the
document can be 1 MiB or 100 MiB and the step still costs `O(e)`.

The memory is bounded by the edits the host has made, not by the text it edited.
That is the property Copy and Snapshot fail and Operation Log delivers: the
alternatives would store a 100 MiB copy per step, while the log stores a
pointer-sized edit record.

## Bounding the bound

"Proportional to the edits" still grows without limit if the host edits forever.
`UndoManager::set_capacity` caps the number of steps, so a fixed step count is
a fixed memory ceiling: with a capacity of `k`, no document can make the stack
exceed `k` steps regardless of how large it is. Coalescing consecutive edits
into one step (a run of keystrokes as a single record) is the other knob, and
stays host policy rather than a core mechanism (ADR-0018).
