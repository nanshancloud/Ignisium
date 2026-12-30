# ADR-0017: Undo and Redo

Status: Accepted, week 16.

## Context

Week 16 introduces undo/redo. The sharp questions are not what an undo stack
stores - a list of inverse edits - but **how the inverse is expressed and how
the replay is guarded**.

The inverse of a batch cannot be written by a host. Two edits that touch (a
delete ending where an insertion begins) act on one contiguous piece of text;
their separate inverses - an insert and a delete - overlap at the boundary and
would be rejected by the batch rules (ADR-0012). The only place that knows the
apply order and the resulting offset shift is the pipeline that applied the
batch, so the inverse belongs with it, not re-derived per host.

The guard is the second question. Undo replays an edit that was written against
a specific text. If the document has moved on since then - a background task, a
second writer - applying the inverse silently produces the wrong text. But undo
and redo are themselves edits that advance the revision, so the inverse cannot
simply name the revision it was recorded at: after one undo the revision has
moved on again.

## Decision

1. **Undo is a separate crate, `ignisium-history`.** It depends only on the
   public API of `ignisium-core` (`Document`, `TextEdit`, `RevisionId`,
   `TextOffset`, `TextRange`, `TextError`). Nothing in the core knows about
   history, so a host that does not need undo does not pay for it.
2. **The inverse is one replace per contiguous region.** Edits are grouped into
   maximal runs of touching ranges; each group becomes a single
   `Replace [after_start, after_start + after_len)` of the region's before-text.
   Grouping is what makes the inverse of "delete `[0, 2)` then insert at `2`"
   a single `Replace [0, 3)` instead of an insert and a delete that overlap.
   `after_start` is computed with a running length shift over the groups, which
   are already ordered by start, so the same-offset-insertion ambiguity of
   `OffsetMap::map` never arises.
3. **The inverse is captured before the text moves.** The before-text of each
   region is read while the document still holds it, then the batch is applied,
   then the inverse is assembled. No host re-reads or re-derives anything.
4. **Undo and redo are total, guarded operations.** `undo` / `redo` return
   `Ok(None)` on an empty stack and `Err(TextError::StaleRevision)` when the
   document has moved on. The guard is the manager's own memory of the revision
   it last saw, not a revision baked into each record: because undo and redo
   advance the revision, a fixed `before`/`after` pair would go stale after the
   first replay.
5. **A record is the forward edits and their inverse.** Both are proportional
   to the size of the edit, not the document, so an undo stack of `k` steps
   costs `O(sum of edit sizes)`. Memory independence is the week 17 question;
   this crate answers the "where" so that week can answer the "how much".
6. **The redo stack clears on a new edit.** A new `record` makes the history
   behind the current state unreachable, the standard editor behaviour.
7. **The manager does not own the document.** Like a selection (ADR-0016) it is
   host state kept in step by passing the same edits to both. No lifetime ties
   the manager to a store.

## Consequences

- The inverse lives in one place, so a host cannot invent a variant, and the
  batch rules are never relaxed to admit overlapping inverses.
- `record`, `undo` and `redo` all go through `Document::apply_edits`, so they
  inherit the same validation, revision and read-only rules as every other edit.
- No new error surface: the guard reuses `TextError::StaleRevision` (ADR-0013).
- The `canonicalize` step mirrors `ignisium-core`'s normalization (ADR-0012
  decision 1) so the spelling a host chose for an edit does not leak into the
  history.

## Not decided here

- How much history to keep, and whether to compact it (week 17).
- How undo interacts with a selection: where the cursor goes after an undo, and
  whether undo/redo restore the selection that was active when the edit was
  made (later).
- Coalescing consecutive edits into a single undoable step (e.g. a run of
  keystrokes as one unit) is host policy, not a core mechanism.
