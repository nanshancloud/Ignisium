# Open Design Gaps

Audit of the design as it stands after week 9 (rope prototype + ADR-0010
hardening). Companion to the ADRs: an ADR records a decision, this document
records the questions that are **known to be unanswered**, so that a later
week does not discover them as a surprise.

Each gap has the same shape: the situation, why it happens, which week it
starts to hurt, the candidate answers, and whether the answer changes an API
that already exists.

## How to read the table

| Column | Meaning |
|---|---|
| Decision by | The week in which the answer has to exist, not the week it is nice to have |
| Cost of waiting | What it costs if the answer arrives later than that |

## G1 - A range read copies on a chunked backend

**Situation.** `TextStore::text_in` returns text. A contiguous backend
answers with `Cow::Borrowed`, the rope with `Cow::Owned`. Measured on the
10 MiB probe: reading 10% costs 400 ns on `StringTextStore` and 611 us on
`RopeTextStore` - a factor of about 1500, in the one operation a viewport
performs most often.

**Why.** ADR-0008 decided that the trait returns text, never chunks, so that
the storage layout stays behind the boundary (R8). That decision is what makes
the second backend possible at all, and it is also what forces the copy.

**When it hurts.** Week 13 (LineIndex reads ranges), week 23 (layout builds a
viewport from ranges), week 24 (rendering). A 100 MB single line (week 12) is
the worst case: the "line" of a viewport is the whole document.

**Options.**

1. A visitor: `TextStore::for_each_in(&self, range, impl FnMut(&str))`. The
   host decides whether to copy, accumulate or measure. Works for every
   backend; a contiguous backend calls the closure once.
2. A slice list: `chunks_in(&self, range) -> Vec<Cow<str>>`. More flexible,
   allocates a vector, and invites the host to reimplement storage logic.
3. Keep the copy, and make the host read line by line. Fails on a long line
   and does not help a multi-line viewport.

**Recommendation.** Option 1, as an **addition** to `text_in`, not a
replacement: `text_in` stays the convenient call for small ranges, the
visitor is the one that does not copy. Decide in week 10, land before week 13.

**Closed (ADR-0011).** Implemented as `TextStore::for_each_in`; the rope
overrides the default to walk its chunks. Measured at 10 MiB: 548 us to
6.9 us for a 1 MiB range, and no allocation.

**Follow-up (ADR-0012, planned for week 11).** The visitor is to return
`ControlFlow<()>`, so a scan stops at the first hit instead of paying for the
rest of the range. Without it, search (week 18) could not use the non-copying
read at all, and the signature would have to change after week 13's line index
was written against it. Not in the code yet: `store.rs` and `rope.rs` still take
`&mut dyn FnMut(&str)`.

## G2 - No revision guard on an edit

**Situation.** `Document::apply_edits(&mut self, edits: &[TextEdit])` takes no
revision. A batch built against revision 5 is applied to revision 9 as long as
its offsets happen to be valid, which is silently wrong text rather than an
error.

**Why.** ADR-0006 modelled a transaction as "a batch against the current
text". Nothing in the API can express "against the text I read".

**When it hurts.** Everywhere a host holds a result for a moment: a search
result that is applied later (week 18), a queued command, a retried edit, an
undo replayed after a background change. The English plan already promises a
`Revision Check` step in its background-work model (section 9); the API
cannot currently perform it.

**Options.**

1. `apply_edits_at(&mut self, revision: RevisionId, edits: &[TextEdit])`,
   returning `TextError::StaleRevision { expected, actual }`.
2. An `EditBatch { at: RevisionId, edits: Vec<TextEdit> }` value that owns the
   revision, applied as `apply_batch(&mut self, batch: &EditBatch)`.
3. A separate `Document::check_revision(revision)` that the host calls first.
   Cheaper to add, but it is a race (check, then apply) and cannot be enforced
   by the type.

**Recommendation.** Option 2. It also gives `apply_edits` a natural place to
return more than a `RevisionId` (see G3) without growing the argument list.

**Scheduled (ADR-0013).** Pulled forward from week 15 to **week 11**. The reason
is not a feature: an edit that arrives from a transport was written against a
revision the host read some time earlier, so the guard belongs on the transfer
path. The shape is `EditBatch { at: RevisionId, edits: Vec<TextEdit> }` applied
by `Document::apply_batch`, with `TextError::StaleRevision`, checked before
validation. Not implemented: there is no `EditBatch` and no `StaleRevision` in
the code at the end of week 10.

## G3 - An edit does not report where the text moved

**Situation.** `apply_edits` returns `TextResult<RevisionId>`. A host that
holds offsets - a cursor at 100, a selection, a search hit - cannot ask what
happened to them. Week 15 needs this for multi-cursor editing, week 16 for
undo (an inverse edit has to be expressed in the coordinates *after* the
batch).

**Why.** The transaction model was built from the text's point of view
("what changes"), not the host's ("where do my marks end up").

**When it hurts.** Week 15, and every week after it. It is also the reason
undo would have to re-read the text before applying, which is impossible for
edits that arrive from outside (a paste from a background task, a replayed
macro).

**Options.**

1. Return `AppliedEdits { revision, map: OffsetMap }`, where `OffsetMap` is
   built from the applied edits and answers `map(offset) -> Offset` (and
   `map_range`) in O(log n). The edits are already sorted, so the map is a
   sorted vector of (old_start, old_end, new_start, delta) plus a binary
   search.
2. Return the applied edits only (`Vec<AppliedEdit>` with old/new ranges) and
   let the host map. Lower level, more code per host.
3. A separate `Document::offset_map_since(revision)`. Requires the document to
   remember history; that is undo's job (week 16), and it is the wrong place
   for a single transaction.

**Recommendation.** Option 1. It is the only change in this list that is
**cheap now and expensive later**: after a host exists, changing the return
type of `apply_edits` is a breaking change in the hottest API of the crate.

**Scheduled (ADR-0013), week 11.** Pulled forward from week 15 with G2, because
`apply_batch` returning only a `RevisionId` and gaining the map in week 15 would
change the return type of a brand-new API. The map is cheap where the pipeline
already stands: the claims are ordered, so it is a sorted vector plus a binary
search. Week 15 then uses it for multi-cursor and undo instead of creating it.

## G4 - Batch validation is quadratic in the number of edits

**Situation.** `Document::edit_problems` compares every edit with every
earlier edit (`effective.iter().take(position)`), so 10 000 edits in one
transaction cost 50 million comparisons. A multi-cursor paste of that size is
unusual but possible; it is also the case that must not take a second.

**Why.** The pairwise form is the direct expression of "no two edits may
claim the same text", and it was written when batches were small.

**When it hurts.** Week 15 (multi-cursor), and any bulk operation (replace
all in a selection of the document, week 18).

**Options.** Sort the claims by start and sweep: overlapping claims are
adjacent in the sorted order, so the check becomes O(n log n) (plus O(n) for
the sort). The error still names the pair.

**Recommendation.** Fix it when `edit_problems` gains its next caller (week
15), together with a large-batch benchmark so that the fix is measured, not
assumed.

**Decided (ADR-0012), week 11.** The loop is where `claim()` overflowed, so it
is to be rewritten once instead of twice: the claims are normalized, sorted by
`(start, end)` and swept, giving O(k log k + p). The benchmark the gate requires
is added with the change (`benches/edit_batch.rs`), so "cheaper" is a measurement
rather than a complexity argument. Note that the *result* is unchanged: one
`OverlappingEdits` per conflicting pair, in batch order.

Not implemented at the end of week 10: `document.rs` still runs
`effective.iter().take(position)` per edit, and `benches/edit_batch.rs` does not
exist.

## G5 - A snapshot is a deep copy

**Situation.** `Rope` derives `Clone`, and cloning it copies every chunk and
every node. Taking a snapshot for a background task therefore costs O(n), and
`Document` cannot offer a cheap one either.

**Why.** The prototype's nodes are owned values, not shared ones (ADR-0009).

**When it hurts.** Week 18 (search on a snapshot), week 17 (undo that keeps
old states), week 24 (rendering from a stable view while the user types).

**Options.**

1. Persistent nodes: `Node` children in `Arc`, so a snapshot is a pointer
   copy and an edit rebuilds only the path it touches. This is the structural
   change the rope needs to become a production backend, and it changes
   `Rope: Clone` from "deep copy" to "shared".
2. Copy-on-write at the `Document` level with an explicit snapshot type.
3. Leave it: the host clones the whole document and pays O(n) per background
   task.

**Recommendation.** Option 1, if week 10 decides the rope becomes the default
for large documents. It is a change to `Node`, not to the public API, which
is why it can wait for that decision - but it must not wait past week 18.

**Scheduled (ADR-0013), week 13.** Both conditions are now met: the rope is the
documented backend for documents at or above 1 MiB that receive machine-rate
edits (ADR-0013 decision 6), and the cost is on the transfer path rather than on
search - sending the document out is the highest-frequency operation of a
session, and every round trip currently pays O(n): 21.5 ms at 100 MiB on the
string backend, 26.5 ms on the rope, for a copy that shares nothing. Pulled
forward from week 18.

**Closed (week 13).** `Node::Internal` children are `Arc<Node>` and
`Rope::root` is an `Arc<Node>`. Cloning a `Document` copies the store's root
pointer; an edit uses `Arc::unwrap_or_clone` at each level, so only the path
from the root to the changed leaf is copied and untouched subtrees stay shared.
Measured in `docs/benchmark/snapshots-week13.md`: a 100 MiB snapshot is below
the timer's resolution on the rope and 25.6 ms on the string backend. Tests
assert the shared root count and that an edit leaves the snapshot's text and
pointer intact. `split_at`/`concat` still clone leaf text (teaching limits).

## G6 - The error types are not ready for evolution

**Situation.** `TextError` is a plain enum, and `EditProblem` is a plain
struct. A host that matches `TextError` exhaustively stops compiling when a
variant is added, so every new error is a breaking change. `EditProblem`
implements `Display` but not `std::error::Error`, so it composes with neither
`?` nor a `Box<dyn Error>` chain.

**Why.** Both types were written for the core's own use, when the only
matcher was the core itself.

**When it hurts.** Continuously: the plan's API version policy allows
breaking changes at `0.x`, and the cost grows with every host. Adding
`#[non_exhaustive]` is cheapest while nothing outside the crate matches on it.

**Options.** Mark `TextError` and `EditProblem` `#[non_exhaustive]`, and
implement `std::error::Error` for `EditProblem` (`Display` and `Debug` already
exist). Do it now: at `0.1.0` with one consumer, it is free.

**Recommendation.** Do it in week 10, before the first external host.

**Closed (ADR-0011).** Both types are `#[non_exhaustive]` and `EditProblem`
implements `std::error::Error`.

## G7 - The rope is exported while the layout is promised to be invisible

**Situation.** `lib.rs` exports `Rope`, and `RopeTextStore::rope()` hands out
`&Rope`. ADR-0008 promises that the storage layout stays behind the boundary.

**Why.** The prototype needed its diagnostics (`leaf_count`, `depth`) for the
week 9 and week 10 measurements, and exporting the type was the shortest path.

**When it hurts.** Week 10, when the public shape of the backend choice is
decided: a public `Rope` forces every future layout change to be argued as a
public API change.

**Options.**

1. Keep `Rope` public and safe (what ADR-0010 made true). Costs: the layout is
   part of the API, and `Rope`'s methods must stay compatible.
2. Make `Rope` crate-private and expose only `RopeTextStore`, with
   capability queries (`chunk_count()`, `depth()`) on the store for the
   measurements. Costs: the teaching value of the type drops, and the roadmap
   loses a public example of the data structure.
3. Keep it public behind a feature flag or a documented `experimental`
   module.

**Recommendation.** Decide in week 10 together with the default backend.
Option 2 is cleaner once the rope becomes the default, because a host then
never needs to name the rope.

**Decided (ADR-0011).** Option 1 for now: the rope stays public and
Experimental, because the string backend stays the default and the type is
where week 11's chunk model is explained. The decision is revisited when the
backend choice is closed.

## G8 - There is no cross-backend conformance suite

**Situation.** "The rope behaves like the string backend" is a unit test
inside `rope.rs` that compares two concrete types by hand. A third backend
(week 11 chunk model, later a piece table) would need the same test written
again, and nothing forces it to be as thorough.

**Why.** With one backend there was nothing to conform to.

**When it hurts.** Week 11, and every time a backend is added or changed.

**Options.** A generic test module: `fn conformance<S: TextStore>(build:
impl Fn(&str) -> S)` invoked once per backend from a small dispatch list, so
that an edit, a range read, an error and a revision are checked identically
for each. Cheap to write now, and it turns "the backends agree" from a claim
into a test that cannot be forgotten.

**Recommendation.** Do it in week 10 or 11, before the third backend exists.

## G9 - Smaller gaps, recorded so they are not lost

| Gap | Note | Handle in |
|---|---|---|
| `StringTextStore` keeps its capacity after a large delete | a document that shrinks stays large in memory | week 28 (resource policy) |
| No `Document::validate_offset` convenience call | a host must combine `len` and `is_char_boundary` and can get the order wrong | week 10, with G6 |
| `RopeTextStore::text` always allocates | a host that wants "the whole text, if cheap" cannot ask; `for_each_in` covers ranges, not the whole text | week 28 |
| No `Rope::chunk_sizes` / memory query | the overhead was measured in week 10 (1.06x) with a counting allocator in the probe, but a host cannot ask a document what it costs | week 28 (resource policy) |
| `Document` cannot be constructed from an iterator of chunks | loading a large file still requires one contiguous `&str` | still open: W12 measured the long-line baseline but added no loading API (ADR-0014 keeps the read boundary at three calls) |
| `chunk_text` cuts one byte early | **closed in W12**: the cut is at the current character, so ASCII chunks hold the full 1024 bytes; 100 MiB needs 102400 chunks instead of 102501, and the W10 read probe was re-run | — |

## G10 - A delete never merges nodes back

**Situation.** `Node::delete` drops a child that became empty and collapses an
internal node left with a single child; it never merges two neighbouring
under-full siblings. Delete all but one byte of every chunk of a 64 KiB rope and
the tree reports:

```text
len=64 bytes, leaves=64, depth=7, longest=1
```

64 bytes of text held by 64 nodes and 7 levels.

**Why.** `MAX_CHUNK` is a maximum, enforced on insert (a leaf that grows past it
is cut by `chunk_text`). Nothing enforces a minimum and no pass ever puts two
small neighbours back together, so the node count is monotone under deletion.

**When it hurts.** Every editing session, cumulatively: reads pay pointer
chasing per node, memory pays one `String` allocation per node, and the tree
that week 10 measured at 1.06x overhead is a tree shaped by *inserts*. A
document that is edited for an hour is not that tree.

**Options.**

1. Coalesce neighbouring siblings after a delete: two leaves whose combined
   length is `<= MAX_CHUNK` become one leaf; two internal siblings whose
   combined child count is `<= MAX_BRANCHING` become one internal node. The
   existing single-child collapse becomes the last step of the same pass.
   Local, no public API change.
2. Rebuild the tree from its leaves when `leaf_count` exceeds a factor of
   `len.div_ceil(MAX_CHUNK)`. Simple and restores the optimal shape, but costs
   O(remaining text) at an unpredictable moment.
3. Leave it and rely on the next insert to fill the gaps. Rejected: inserts
   split full leaves, they do not move text between under-full ones, so the
   1-byte-per-leaf case never recovers.

**Recommendation.** Option 1, in week 12 next to the long-line work (the week
with the most chunks, so the gain is measurable there), with
`len.div_ceil(MAX_CHUNK)` as the reference the regression test asserts against.
Keep option 2 as the fallback if that measurement shows coalescing alone does
not converge.

**Closed (W12).** `Node::coalesce` joins two leaves whose combined length fits
`MAX_CHUNK` and two internal siblings whose combined child count fits
`MAX_BRANCHING`; the single-child collapse is the last step of the same pass.
Poking a 1-byte hole into every chunk of a 64 KiB rope now leaves one leaf at
depth 2 instead of 64 leaves at depth 7. The header of `rope.rs` states the
honest invariant and a test asserts that sibling subtrees may end at different
depths.

**Related, and must be written down with it:** the header of `rope.rs` claims
"all leaves sit at the same depth", but collapsing a single-child internal node
already removes one level in one branch while its siblings keep theirs. The
invariant the code actually maintains is "no path is deeper than the height at
load time, and depth may differ between subtrees" (`depth()` reports the
maximum). Coalescing makes that more visible, not worse; restoring strict height
balance needs borrow/rotate, which is not worth it for the prototype. The honest
statement plus a test is enough.

## G11 - Equality on public types compares layout, not content

**Situation.** `Rope` derives `PartialEq`, and `Node` compares leaf strings and
child order, so two ropes holding the same text in a different chunk layout are
unequal. `Document<S>` derives over `store`, `metadata` and `revision`, so it
inherits both the layout comparison and "same text, different revision ->
unequal".

**Why.** The derive was the shortest path while there was one backend with one
shape.

**When it hurts.** As soon as a host compares: a dirty check after a formatting
pass, a snapshot compared with the live document (week 17/18), an undo that
restores the same text. There the inequality is silently wrong rather than
merely inconvenient, and ADR-0008 promised the layout would be invisible.

**Options.** 1. Manual `PartialEq` for `Rope` over `len` and the text, keep
`Document`'s derive but document what it means, and add `Document::text_eq` for
the content-only question. 2. Keep the derive on `Rope` and add `text_eq`
everywhere. 3. Remove `PartialEq` from `Rope`.

**Recommendation.** Option 1: the defect is in `Rope` (a layout detail in a
public type), not in `Document`, whose three-part comparison is a useful *state*
comparison once the store comparison is semantic.

**Decided (ADR-0012), week 11.** Option 1: a manual `PartialEq for Rope` over
length and text, `Document::text_eq` for the content-only question, and
`Document`'s derive documented as a three-part *state* comparison. Not
implemented at the end of week 10: `Rope` and `Node` still derive `PartialEq`,
and there is no `Document::text_eq`.

## G12 - "Validated means infallible" is a contract nobody wrote down

**Situation.** `apply_edits` validates the batch against the snapshot and then
applies it with `?` on every store call. A store call that failed after the
first edit landed would leave the batch half applied - the one thing ADR-0006
promises cannot happen. No current backend can do that (validation is their only
error source), but `TextStore` is a public trait: the next backend has only the
code as a specification. `Replace` makes it worse by being two calls
(`delete` then `insert`) whose coupling exists as a comment in `document.rs`.

**Why.** With one backend the property was obvious; with a trait it became an
unstated obligation.

**When it hurts.** The first third backend (week 11 chunk model, or any
host-provided store), and every future edit kind that is more than one store
call.

**Options.** 1. State the contract on `TextStore`, assert it in debug builds in
`apply_edit`, and test it once per backend in the conformance suite (G8).
2. Give the store a transactional API (`begin` / `commit` / `rollback`) - a
large change for a property no backend violates. 3. Buffer the result and swap
it in at the end - defeats the point of an incremental store.

**Recommendation.** Option 1, plus `TextStore::replace` so that a replacement is
one operation in one place.

**Closed (W12).** `TextStore::replace` is part of the trait, with a default of
delete + insert for hosts that cannot do better. `StringTextStore` uses one
`replace_range`, the rope walks the tree once, and `Document::apply_edit` calls
it instead of making two store calls. The conformance suite exercises `replace`
at every valid endpoint of a Unicode sample, so "validated means infallible"
now covers the whole edit pipeline.

## G13 - The edit path assumes a human writer

**Situation.** Three interfaces are written as if an edit always arrives alone,
at human rate, referring to "now": a batch carries no revision (G2), one edit is
one transaction is one revision (ADR-0010), and two insertions at one offset are
a conflict. The last one had no entry of its own before this one, and it is the
sharpest:
`claim()` gives an insertion `[p, p + 1)` (`edit.rs`), so a token stream that
writes every token at the same logical cursor cannot express two tokens at `p`
in one batch - the host must concatenate them into a `String` first.

**Why.** The model was built from a single local writer's point of view, where
"two edits at one position" is either a paste or a bug, and where a revision per
edit is the cheapest thing that can be true.

**When it hurts.** As soon as a model streams into a document: one edit per token
means one revision per token (1000-token answer = r1 to r1000, and every
revision-keyed cache invalidated 1000 times), and buffering the tokens by hand
means the host owns the text granularity it then has to define for undo.

**Options.** 1. Order same-point insertions by batch order instead of rejecting
them, and let the host batch a stream per flush (core unchanged otherwise).
2. A core streaming session (`begin` / `push` / `commit`) that owns the buffer
and the timer. 3. Leave it: the host concatenates and re-batches.

**Recommendation.** Option 1. Option 2 puts a timer and a buffer policy in a
zero-dependency library and cannot be shared with the second writer; option 3 is
what option 1 makes unnecessary for the token case without taking the decision
away from the host.

**Decided (ADR-0013); policy closed in W12.** Two insertions at one offset are
ordered, not rejected (week 11). A stream is one batch per flush and the
session is host state: `{ pending: Vec<TextEdit>, at: RevisionId }`, flushed on
a deadline, a token budget, or before a read that must see the text. The core
needs no session object and gained no API in W12. The adapter that would
measure tokens/s does not exist yet, so that part of the claim is unmeasured.

## Summary

"State" is what the code does at the end of week 13, not what an ADR says.

| Gap | Decision by | Changes an existing API | State |
|---|---|---|---|
| G1 range read copies | week 10, land by 13 | additive | **closed** for reads: `for_each_in` landed (ADR-0011) and is stoppable since week 11 (ADR-0012) |
| G2 no revision guard | week 11 | no, additive `EditBatch` | **closed**: `EditBatch` / `apply_batch` / `StaleRevision` (ADR-0013 decision 1) |
| G3 no offset map | week 11 | no, additive `AppliedEdits` | **closed**: `AppliedEdits` + `OffsetMap`, `O(log n)` per lookup |
| G4 quadratic validation | week 11 | no | **closed**: normalized claims, sorted sweep; 32 ms → 246 µs at 10 000 edits (`docs/benchmark/edit-batch-week11.md`) |
| G5 snapshot is a deep copy | week 13 | no (`Clone` semantics) | **closed**: `Arc`-shared nodes and path-copy edits; 100 MiB snapshot below 1 µs (`docs/benchmark/snapshots-week13.md`) |
| G6 error types not evolvable | week 10 | additive now | **closed**: `#[non_exhaustive]` in ADR-0011; `StaleRevision` was added without a breaking change |
| G7 rope exported | week 10 | no, stays public | **decided**: public and Experimental (ADR-0011); the chunk model stays internal (ADR-0014) |
| G8 no conformance suite | week 11 | no | **closed**: `tests/conformance.rs` runs one suite per backend |
| G9 smaller gaps | as listed | mostly no | memory **measured** (rope costs 6%); `chunk_text` fixed in W12; chunk loading still open |
| G10 delete never merges nodes | week 12 | no | **closed**: sibling coalescing; the 64-byte / 64-leaf case is now one leaf |
| G11 equality compares layout | week 11 | `Rope`'s `PartialEq` semantics | **closed**: `Rope` compares content, `Document::text_eq` added (ADR-0012 decision 7) |
| G12 validated-means-infallible unwritten | week 11 contract, week 12 `replace` | no, additive `TextStore::replace` | **closed**: contract documented, asserted and tested per backend; `replace` implemented on both backends |
| G13 the edit path assumes a human writer | week 11 ordering, week 12 flush | `OverlappingEdits` no longer covers insert vs insert | **closed**: ordering in code; flush is documented host policy, not a core API |

The one item that was cheap now and expensive later was the **return type of
`apply_edits`** (G2 + G3): it is the centre of the host-facing API, and every
week from 15 onwards wants more from it than a `RevisionId`. ADR-0011 answers
that with an additive shape - `EditBatch` carries the revision, `AppliedEdits`
carries the offset map - and leaves `apply_edits` untouched, so no host has to
be migrated. ADR-0013 then moved both to week 11, because an asynchronous writer
needs the guard before it needs the map, and both arrived in one signature.

Week 13 closed G5. The remaining gaps all have a week: the other G9 items as
listed, and the LineIndex incremental update in week 14. Week 12 closed G10,
G12's `replace`, G13's flush policy and the `chunk_text` item of G9.

### Week 13 review follow-ups

The week 13 scan found no host-triggerable panic. It closed P1-1 (a large
`replace` could create an over-wide internal node), P1-2 (same-offset
insertions in one batch were quadratic), P1-3 (`Document::text_eq`
materialised both texts), P1-6 (multi-byte chunks could exceed `MAX_CHUNK`) and
P1-7 (`OffsetMap` shifts could wrap on `usize` values above `isize::MAX`).
The P1-1 fix changes a documented semantic: a replacement larger than one
chunk is deleted then inserted chunk by chunk, not walked once (recorded in
ADR-0012 decision 6). The P1-7 clamp now also covers `LineIndex::apply_edit`,
which shifts offsets the same way. Two items remain documented rather than
fixed:

- `Rope::insert` copies the whole inserted text once more through `chunk_text`;
  `split_at`/`concat` still clone leaf text. Both are teaching-version costs
  (ADR-0009) and are bounded by the operation's own text, not by the document.
- A batch is all-or-nothing only while store calls after validation cannot
  fail (P1-5). `TextStore::replace` reduced the number of calls per edit, but
  the trait still cannot express a rollback; a future backend that can fail
  after validation needs a transaction seam before it is accepted.

### Week 14 review follow-ups

A scan against the design documents found three P0 gaps that were in the code
but not in any ADR, now closed:

- `LineIndex::from_store` swallowed a backend error on a `debug_assert`; it
  now returns `TextResult<Self>` (ADR-0015 decision 4, ADR-0014 decision 4).
- Nothing told a host in what order to update a host-owned index after a
  batch; `LineIndex::apply_edits(&[TextEdit])` now applies the same normalized,
  back-to-front order as `apply_batch`, removing the ordering from the host's
  responsibility (ADR-0015 decision 6).
- The large-replacement path was not exercised by conformance;
  `a_large_replacement_agrees_across_backends` now covers it (G12).

Three P1 document gaps were also written back: `TextStore::text_eq` (ADR-0012
decision 7, Breaking changes, Lifecycle), the `coalesce` caveat to "copies
nothing else" (ADR-0013 decision 5), and the `BTreeMap` conflict-scan note
(ADR-0012 decision 4). `MAX_CHUNK > 4` is now stated as a constant constraint
(ADR-0014 decision 3).

## Relation to the ADRs

- ADR-0006 defines the transaction rules that G2 and G3 extend, and that
  ADR-0012 restates as a pipeline.
- ADR-0008 defines the read contract that G1 extends and that G11 restores (the
  layout stays invisible, including in equality).
- ADR-0009 lists the prototype limits that G5 and G10 repeat with a schedule.
- ADR-0010 records the hardening that makes G7 a choice instead of a defect.
- ADR-0011 decides the backend, the read strategy and the edit batch shape.
- ADR-0012 normalizes edits, makes claims total, makes the read stoppable and
  makes equality semantic. Decisions 1 to 5 and 7 landed in week 11; its week
  table lives in ADR-0013.
- ADR-0013 places the pipeline in time: a batch names its revision and returns
  the offset map (G2, G3), two insertions at one offset are ordered instead of
  rejected (G13), a stream is one batch per flush (G13), snapshots share nodes
  (G5) and machine-rate edits run on the rope.
- ADR-0014 keeps the chunk model behind the boundary: chunk terms stay internal,
  the host keeps offsets and three read calls, and a new backend enters through
  the conformance suite.
- ADR-0016 fixes where a selection goes after an edit; ADR-0017 fixes where an
  undo lives: the inverse is one `Replace` per contiguous region, captured in
  `ignisium-history` before the text moves and replayed through the same edit
  pipeline with a manager-held revision guard.
- ADR-0018 answers the undo memory question: the stack is `O(edits)`, not
  `O(document)`, capped by `set_capacity` and observed through
  `retained_bytes`.
- ADR-0019 fixes where a search lives and how a boundary-straddling match is
  found: a `Matcher` trait with a streaming `scan` that carries a chunk tail,
  so a search never materialises the range.