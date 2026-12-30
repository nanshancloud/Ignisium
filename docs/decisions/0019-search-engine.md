# ADR-0019: Search Engine

Status: Accepted, week 18.

## Context

Week 18 introduces text search: a literal match, a case-insensitive match and a
range-limited search. The plan also promises the search *backend* stays
replaceable, so a future regex or aho-corasick engine can slot in without a
host rewriting its search call sites.

Two pieces are already in place. The read path is stoppable
(`for_each_in`'s visitor returns `ControlFlow`, ADR-0012 decision 5), and a
stable view for background search exists (G5, closed in week 13). What is not
in place is the search itself: the one rule that has to be right on the first
attempt is **how a match that straddles a chunk boundary is found**, because a
host cannot fix it afterwards without re-reading the text.

## Decision

1. **Search is a separate crate, `ignisium-search`.** It depends only on the
   public read API of `ignisium-core` (`Document::for_each_in`, `TextRange`).
   Nothing in the core knows about search, so a document without a search host
   does not pay for it.
2. **The pattern is behind a `Matcher` trait.** A matcher answers two
   questions: where its matches are (`scan`) and how many trailing bytes of one
   chunk it needs again before the next (`window`). The week-18 baseline is a
   `LiteralMatcher`; a regex or aho-corasick backend implements the same trait,
   which is the replaceability the plan asks for without leaking a third-party
   type into the public API (section 15).
3. **The scan streams and never materialises the range.** `find_all` and
   `find_first` walk the range through `for_each_in`, carrying a tail of one
   piece into the next so a match straddling a boundary is found. A search over
   a 100 MiB document costs the scan, not a copy.
4. **A straddling match is found by carrying `window` bytes, and de-duplication
   is a start-position rule, not a sort.** The tail of one chunk is prepended
   to the next and scanned together; a match that ends inside the carried tail
   was already reported against the previous chunk, so only matches that reach
   into the new chunk are kept. `window` is an upper bound on the longest match
   minus one, so over-carrying is harmless and under-carrying drops a match.
5. **Case folding is per character, not full Unicode.** The case-insensitive
   match folds with `char::to_lowercase` on both sides, which covers ASCII and
   accented letters. Full folding (`ß` with `SS`, full-width `Ａ` with `a`) is
   out of scope and documented, not silently wrong.
6. **An empty needle matches nothing.** There is no meaningful "match at every
   position", so the matcher reports none rather than a surprise.

## Consequences

- The boundary rule lives in one place (the shared `scan`), so neither the
  literal matcher nor a future backend re-derives it.
- `find_first` exercises the stoppable read: it ends the walk at the first hit
  instead of paying for the rest of the range (ADR-0012 decision 5).
- No new error surface: an invalid range is the existing `TextError`, and an
  empty needle is a total answer, not an error.
- The `tail` cut sits on a character boundary, so a carry never splits a
  multi-byte character and the next slice cannot panic.

## Not decided here

- Incremental and streaming search over partial input (week 19).
- Regex, whole-word, and multi-pattern (aho-corasick) backends.
- How search results map through an edit (a hit's offset after the document
  changes) - the host pairs a result with its `RevisionId` (ADR-0013) today.
