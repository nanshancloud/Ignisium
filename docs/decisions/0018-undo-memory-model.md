# ADR-0018: Undo Memory Model

Status: Accepted, week 17.

## Context

Week 17 asks one question about the undo stack ADR-0017 introduced: does it
grow with the document size? Four models are on the table - Copy, Snapshot,
Delta and Operation Log - and they differ in what a single undo step costs.

Copy and Snapshot store a whole copy of the text per step, so they grow
linearly with the document. Delta and Operation Log store the change, so they
grow with the edit. Week 16 already built the Operation Log shape: a record is
the forward edits and their inverse, both sized by the edit.

The question that remains is not "which shape" but "does the shape deliver the
bound, and how is the bound enforced". An operation log that grows with the
edits is still unbounded if the host edits forever, so the answer has to say
both what the memory is proportional to and how it is capped.

## Decision

1. **The undo stack is `O(sum of edits)`, independent of document length.** A
   step that changes `e` bytes retains `O(e)` bytes - the forward edit and its
   inverse - whether the document is 1 MiB or 100 MiB. Measured in
   `docs/benchmark/undo-memory-week17.md`: 10 000 one-byte insertions retain
   20 000 bytes on both sizes. This is the property Copy and Snapshot fail, and
   the reason they are rejected: the snapshot alternatives would store a whole
   document copy per step.
2. **The memory is capped by step count, not by a byte budget.** A record's
   size varies with its edit, so the manager caps the *number* of steps:
   `UndoManager::set_capacity(k)` drops the oldest step once the stack exceeds
   `k`. A fixed step count is a fixed ceiling for the common case where edits
   are human-sized; it is not a hard byte guarantee, because one step can still
   be one large paste.
3. **The cap evicts the oldest step.** Undo is LIFO, so the oldest step is the
   one furthest from the current state and the cheapest to lose. Eviction never
   touches the document or the revision: it only forgets how to undo an edit
   that has already happened.
4. **Coalescing stays host policy.** Merging a run of consecutive edits into
   one step (a burst of keystrokes as a single record) reduces step count
   further, but it needs the host's notion of a "gesture", so the core does not
   take it over. It is documented as the second knob, not implemented as a
   mechanism.
5. **`retained_bytes()` is the observable.** The manager reports the payload it
   retains so a host can watch its own ceiling and tune the capacity. It counts
   edit text, not the per-record `Vec`/`String` overhead, so it is a floor, not
   an exact heap reading.

## Consequences

- The week-17 question is answered with a measurement, not an assertion, and
  the answer is reproducible (`undo_memory_probe.rs`).
- A host can bound undo memory with one call and observe the bound with another.
- No new error surface: eviction is total, and a capacity below the current
  stack length drops the oldest steps immediately.

## Not decided here

- Whether to store a *byte* budget alongside the step count (the step cap is
  not a hard byte guarantee for very large single edits).
- Whether a host wants a "memory warning" callback as the stack approaches the
  cap.
