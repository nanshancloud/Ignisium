//! Text search over an [`ignisium_core::Document`].
//!
//! Search streams the text through [`Document::for_each_in`], which hands it
//! over piece by piece without materialising the range, and which is stoppable
//! (ADR-0012 decision 5). A match that straddles two pieces is found by
//! carrying a tail of one piece into the next, so a search never copies the
//! whole document and never misses a boundary (ADR-0019).
//!
//! The pattern is behind a [`Matcher`] trait, so the week-18 [`LiteralMatcher`]
//! is the baseline a regex or aho-corasick backend can later replace without
//! changing the search API (the plan's "search backend is replaceable"
//! principle). The matcher is a value; the document stays where the host keeps
//! it, and nothing here owns or borrows it beyond the call.

use ignisium_core::{Document, TextOffset, TextRange, TextResult, TextStore};

/// How the needle is compared against the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Case {
    /// `"a"` matches only `"a"`.
    #[default]
    Sensitive,

    /// `"a"` matches `"a"` and `"A"`. Folding is per-character
    /// [`char::to_lowercase`], not full Unicode case folding: it covers ASCII
    /// and accented letters, but not equivalences such as `ß` with `SS` or
    /// full-width `Ａ` with `a` (ADR-0019).
    Insensitive,
}

/// A compiled search pattern that reports the matches it finds in a chunk of
/// text.
///
/// A matcher answers two questions: where its matches are (in [`Matcher::scan`])
/// and how many trailing bytes of one chunk it needs to see again before the
/// next, so a match that straddles a chunk boundary is not missed
/// ([`Matcher::window`]). A matcher is a value with no lifetime: it does not
/// borrow the document or the text.
pub trait Matcher {
    /// A conservative upper bound on `max_match_length - 1`.
    ///
    /// The search driver keeps this many trailing bytes of each chunk and
    /// prepends them to the next, so the start of a boundary-straddling match
    /// is still in view. Over-estimating is harmless; under-estimating drops
    /// a straddling match.
    fn window(&self) -> usize;

    /// Pushes every match the pattern finds in `haystack` into `out`.
    ///
    /// `base` is the document offset of `haystack`'s first byte, so the ranges
    /// are absolute. The caller decides how to use the result, so `scan` never
    /// filters or sorts: it reports what it finds, in start order.
    fn scan(&self, haystack: &str, base: usize, out: &mut Vec<TextRange>);
}

/// A matcher for an exact, literal needle.
///
/// The baseline backend for week 18. It finds every occurrence of its needle,
/// case-sensitively or case-insensitively.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteralMatcher {
    needle: String,
    case: Case,
}

impl LiteralMatcher {
    /// A matcher for the exact `needle`.
    pub fn new(needle: impl Into<String>) -> Self {
        Self {
            needle: needle.into(),
            case: Case::Sensitive,
        }
    }

    /// A matcher that folds case before comparing.
    pub fn case_insensitive(needle: impl Into<String>) -> Self {
        Self {
            needle: needle.into(),
            case: Case::Insensitive,
        }
    }

    /// The needle this matcher looks for.
    pub fn needle(&self) -> &str {
        &self.needle
    }
}

impl Matcher for LiteralMatcher {
    fn window(&self) -> usize {
        if self.needle.is_empty() {
            return 0;
        }

        match self.case {
            // A match is exactly the needle, so a straddling match needs the
            // last `needle.len() - 1` bytes carried over.
            Case::Sensitive => self.needle.len() - 1,
            // Case folding can widen a match: one needle character may match
            // several, wider haystack characters. A match of `c` needle
            // characters is at most `c * 8` bytes (each character folding to
            // at most two, each at most four UTF-8 bytes). A loose bound is
            // fine - over-carrying only wastes a little buffer, never a match.
            Case::Insensitive => self.needle.chars().count() * 8,
        }
    }

    fn scan(&self, haystack: &str, base: usize, out: &mut Vec<TextRange>) {
        if self.needle.is_empty() {
            return;
        }

        match self.case {
            Case::Sensitive => {
                for (index, _) in haystack.match_indices(&self.needle) {
                    push(out, base + index, self.needle.len());
                }
            }
            Case::Insensitive => {
                for (index, matched) in haystack.char_indices().filter_map(|(index, _)| {
                    matches_ignore_case(&haystack[index..], &self.needle).map(|m| (index, m))
                }) {
                    push(out, base + index, matched);
                }
            }
        }
    }
}

fn push(out: &mut Vec<TextRange>, start: usize, len: usize) {
    out.push(TextRange::new(TextOffset(start), TextOffset(start + len)));
}

/// Whether `haystack` starts with `needle`, folding case per character, and how
/// many bytes of `haystack` the match consumes if it does.
///
/// The byte count is the haystack's, not the needle's: a full-width `Ａ` is
/// three bytes, so the needle `"a"` matching it consumes three.
fn matches_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let mut hay = haystack.chars();
    let mut ned = needle.chars();
    let mut bytes = 0;

    loop {
        match (ned.next(), hay.next()) {
            (Some(n), Some(h)) => {
                if !n.to_lowercase().eq(h.to_lowercase()) {
                    return None;
                }
                bytes += h.len_utf8();
            }
            (None, _) => return Some(bytes),
            (Some(_), None) => return None,
        }
    }
}

/// Every match of `matcher` in `range` of `doc`, in start order.
///
/// The text is walked piece by piece and never materialised as a whole, so a
/// search over a 100 MiB document costs the scan, not a copy. An empty needle
/// matches nothing.
pub fn find_all<S: TextStore>(
    doc: &Document<S>,
    range: TextRange,
    matcher: &dyn Matcher,
) -> TextResult<Vec<TextRange>> {
    let mut matches = Vec::new();
    scan(doc, range, matcher, &mut |m| matches.push(m))?;
    Ok(matches)
}

/// The first match of `matcher` in `range` of `doc`, or `None`.
///
/// Uses the stoppable read: the walk ends at the first match instead of paying
/// for the rest of the range (ADR-0012 decision 5).
pub fn find_first<S: TextStore>(
    doc: &Document<S>,
    range: TextRange,
    matcher: &dyn Matcher,
) -> TextResult<Option<TextRange>> {
    let mut found = None;
    scan(doc, range, matcher, &mut |m| {
        if found.is_none() {
            found = Some(m);
        }
    })?;
    Ok(found)
}

/// The shared streaming scan behind `find_all` and `find_first`.
///
/// Each piece from `for_each_in` is scanned together with the tail of the
/// previous piece, so a match straddling the boundary is found. Only matches
/// that reach into the new piece are kept - one fully inside the carried tail
/// was already reported against the previous piece - which is how the scan
/// stays correct without deduplicating or sorting.
fn scan<S: TextStore>(
    doc: &Document<S>,
    range: TextRange,
    matcher: &dyn Matcher,
    emit: &mut dyn FnMut(TextRange),
) -> TextResult<()> {
    let window = matcher.window();
    let mut carry = String::new();
    let mut consumed = 0usize;

    doc.for_each_in(range, &mut |chunk| {
        let chunk_base = range.start.0 + consumed;
        let carry_len = carry.len();

        let mut haystack = carry.clone();
        haystack.push_str(chunk);

        let mut found = Vec::new();
        matcher.scan(&haystack, chunk_base - carry_len, &mut found);

        for m in found {
            if m.end.0 > chunk_base {
                emit(m);
            }
        }

        carry = tail(chunk, window);
        consumed += chunk.len();

        std::ops::ControlFlow::Continue(())
    })
}

/// The last `n` bytes of `chunk`, or all of it when it is shorter.
///
/// The cut sits on a character boundary, so the carry never starts in the
/// middle of a multi-byte character: over-carrying a few bytes is harmless, but
/// a carry that splits a character would panic the next `haystack[index..]`
/// slice.
fn tail(chunk: &str, n: usize) -> String {
    if chunk.len() <= n {
        return chunk.to_string();
    }

    let cut = chunk
        .char_indices()
        .rev()
        .find(|&(index, _)| index <= chunk.len() - n)
        .map(|(index, _)| index)
        .unwrap_or(0);

    chunk[cut..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ignisium_core::RopeTextStore;

    fn doc(text: &str) -> Document {
        Document::from_text(text)
    }

    fn range(start: usize, end: usize) -> TextRange {
        TextRange::new(TextOffset(start), TextOffset(end))
    }

    #[test]
    fn finds_every_literal_occurrence() {
        let document = doc("a cat and a hat");
        let matcher = LiteralMatcher::new("at");

        let matches = find_all(&document, range(0, 15), &matcher).unwrap();

        assert_eq!(matches, vec![range(3, 5), range(13, 15)]);
    }

    #[test]
    fn finds_nothing_when_the_needle_is_absent() {
        let document = doc("hello");
        let matcher = LiteralMatcher::new("xyz");

        assert!(
            find_all(&document, range(0, 5), &matcher)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_empty_needle_matches_nothing() {
        let document = doc("hello");
        let matcher = LiteralMatcher::new("");

        assert!(
            find_all(&document, range(0, 5), &matcher)
                .unwrap()
                .is_empty()
        );
        assert_eq!(find_first(&document, range(0, 5), &matcher).unwrap(), None);
    }

    #[test]
    fn case_sensitive_matches_only_the_exact_case() {
        let document = doc("Cat CAT cat");
        let matcher = LiteralMatcher::new("Cat");

        let matches = find_all(&document, range(0, 11), &matcher).unwrap();

        assert_eq!(matches, vec![range(0, 3)]);
    }

    #[test]
    fn case_insensitive_folds_case() {
        let document = doc("Cat CAT cat");
        let matcher = LiteralMatcher::case_insensitive("cat");

        let matches = find_all(&document, range(0, 11), &matcher).unwrap();

        assert_eq!(matches, vec![range(0, 3), range(4, 7), range(8, 11)]);
    }

    #[test]
    fn case_insensitive_folds_accented_letters() {
        let document = doc("café CAFÉ Café");
        let matcher = LiteralMatcher::case_insensitive("café");

        let matches = find_all(&document, range(0, document.len()), &matcher).unwrap();

        assert_eq!(matches.len(), 3);
    }

    #[test]
    fn a_range_limits_the_search() {
        let document = doc("cat cat cat");
        let matcher = LiteralMatcher::new("cat");

        // Only the middle "cat" is inside [4, 8).
        let matches = find_all(&document, range(4, 8), &matcher).unwrap();

        assert_eq!(matches, vec![range(4, 7)]);
    }

    #[test]
    fn find_first_stops_at_the_first_match() {
        let document = doc("one two three");
        let matcher = LiteralMatcher::new("t");

        assert_eq!(
            find_first(&document, range(0, 13), &matcher).unwrap(),
            Some(range(4, 5))
        );
    }

    #[test]
    fn find_first_returns_none_without_a_match() {
        let document = doc("hello");
        let matcher = LiteralMatcher::new("z");

        assert_eq!(find_first(&document, range(0, 5), &matcher).unwrap(), None);
    }

    #[test]
    fn a_match_straddling_the_rope_chunk_boundary_is_found() {
        // A rope whose chunks are much shorter than the needle, so the needle
        // is guaranteed to cross at least one boundary.
        let text = "The needle appears here: needle.";
        let document = Document::<RopeTextStore>::from_store(RopeTextStore::from_text(text));
        let matcher = LiteralMatcher::new("needle");

        let matches = find_all(&document, range(0, text.len()), &matcher).unwrap();

        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0], range(4, 10));
        assert_eq!(matches[1], range(25, 31));
    }

    #[test]
    fn unicode_needle_matches_at_byte_offsets() {
        let document = doc("你好世界你好");
        let matcher = LiteralMatcher::new("世界");

        let matches = find_all(&document, range(0, 18), &matcher).unwrap();

        // "世界" starts at byte 6.
        assert_eq!(matches, vec![range(6, 12)]);
    }

    #[test]
    fn an_invalid_range_is_an_error() {
        let document = doc("hello");
        let matcher = LiteralMatcher::new("h");

        let result = find_all(&document, range(3, 1), &matcher);

        assert!(result.is_err());
    }
}
