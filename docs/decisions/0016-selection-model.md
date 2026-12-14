# ADR-0016: Selection Model

Status: Accepted, week 15.

## Context

Week 15 introduces the types a host needs to track where the user is: a cursor,
a selection and several selections at once. The plan lists them under
"Range semantics", "UTF-8 boundary" and "selection invariants".

The sharpest question is not what a selection stores - it is two byte offsets -
but **where a selection goes after an edit**. `OffsetMap` already defines the
rule for one offset (ADR-0013 decision 1). If every host re-derives it for its
anchors and heads, the rule will fork; the plan calls this the invariant most
likely to diverge between hosts.

## Decision

1. **A cursor is a plain byte offset.** `Cursor` is a newtype over
   `TextOffset`. It does not check a character boundary itself: like
   `TextOffset`, it is validated against a document when it is used
   (ADR-0003). Keeping it a value means no lifetime ties a cursor to a store.
2. **A selection is an anchor and a head.** The anchor is where the selection
   started and the head is where it is now, so `anchor < head` is forward and
   `anchor > head` backward; a collapsed selection is a caret, and its
   `direction()` is `Forward` (the head is not before the anchor). `range()`
   returns the normalized half-open range either way.
3. **A multi-selection is sorted and disjoint.** On construction and after any
   change the selections are ordered by range, no two overlap or touch, and no
   two are the same. The primary selection is the one with the right-most
   range (the last after normalization), not the most recently added. Touching
   selections merge into their union, so a caret that lands on the edge of
   another selection is absorbed, and a selection contained inside another
   does not shrink it.
4. **Moving through a batch is one rule, forwarded, not re-derived.** `Cursor`,
   `Selection` and `MultiSelection` each expose `map(&OffsetMap)`. Both
   endpoints of a selection follow `OffsetMap::map`, so a selection inside a
   replaced range collapses onto the replacement and one behind the edit
   shifts with it. `MultiSelection::map` normalizes the result, because mapping
   can collapse two carets onto one point or merge what used to be disjoint.
5. **Selections do not own or borrow a document.** They are pure values; the
   host keeps them in step with the document by passing the same batch to
   `apply_batch` and to `map`. The plain `apply_edits` path returns no
   `OffsetMap`, so a host that must move its selections uses `apply_batch`.

## Consequences

- The move rule lives in one place (`OffsetMap`) and the selection types are
  thin wrappers over it, so a host cannot invent a variant.
- Mapping a `MultiSelection` of `k` selections is `O(k log n)`, one binary
  search per endpoint, which satisfies the week 15 gate ("a 1000-cursor batch
  maps in one pass").
- The invariants are enforced by one `normalize` function, so they hold after
  construction, `add` and `map`, and the tests pin the merge and dedup rules.
- No new error surface: the types are total over their offsets, matching
  `TextOffset` and `OffsetMap`.

## Not decided here

- Block, line and word selection kinds are later.
- How a selection interacts with `LineIndex` (whole-line navigation) and with
  undo (week 16) is later.
- A host-side "empty selection set" convention; `MultiSelection` allows an
  empty set, and a host may choose to always keep one caret.
