//! Where a cursor or a selection is, and where it goes after an edit.
//!
//! A position in the text is a byte offset (ADR-0001). A cursor is one such
//! offset; a selection is two (a fixed anchor and a moving head); a
//! multi-selection is several, kept sorted and disjoint. The rule for moving
//! any of them through an edit batch is defined once in [`OffsetMap`], and each
//! type here forwards to it, so no host has to re-derive where its carets go
//! (ADR-0016).

use crate::{OffsetMap, TextOffset, TextRange};

/// A single insertion point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor(TextOffset);

impl Cursor {
    /// A cursor at `offset`. The document checks that it sits on a UTF-8
    /// boundary when it is used (ADR-0003); a cursor is a plain value and does
    /// not.
    pub fn at(offset: TextOffset) -> Self {
        Self(offset)
    }

    /// The byte offset this cursor points at.
    pub fn offset(self) -> TextOffset {
        self.0
    }

    /// Where this cursor points after the batch described by `map`.
    pub fn map(self, map: &OffsetMap) -> Self {
        Self(map.map(self.0))
    }
}

/// Which way a selection runs from its anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The head is at or after the anchor.
    Forward,
    /// The head is before the anchor.
    Backward,
}

/// A selection: the fixed `anchor` and the moving `head`, both byte offsets.
///
/// The anchor is where the selection started and the head is where it is now,
/// so `anchor < head` is a forward selection and `anchor > head` a backward
/// one. A collapsed selection (`anchor == head`) is a caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    anchor: TextOffset,
    head: TextOffset,
}

impl Selection {
    pub fn new(anchor: TextOffset, head: TextOffset) -> Self {
        Self { anchor, head }
    }

    /// A forward selection over `range`: anchor at the start, head at the end.
    pub fn from_range(range: TextRange) -> Self {
        Self::new(range.start, range.end)
    }

    /// A caret at `offset`.
    pub fn collapsed(offset: TextOffset) -> Self {
        Self::new(offset, offset)
    }

    pub fn anchor(self) -> TextOffset {
        self.anchor
    }

    pub fn head(self) -> TextOffset {
        self.head
    }

    /// The selection as a half-open range `[min, max)`, whatever its direction.
    pub fn range(self) -> TextRange {
        TextRange::new(self.anchor.min(self.head), self.anchor.max(self.head))
    }

    /// Whether the selection is a caret.
    pub fn is_collapsed(self) -> bool {
        self.anchor == self.head
    }

    /// Which way the selection runs from the anchor.
    pub fn direction(self) -> Direction {
        if self.head.0 >= self.anchor.0 {
            Direction::Forward
        } else {
            Direction::Backward
        }
    }

    /// Where the selection is after the batch described by `map`.
    ///
    /// Both endpoints follow [`OffsetMap::map`], so a selection that was
    /// replaced collapses onto the replacement, and one entirely behind the
    /// edit shifts with it (ADR-0016).
    pub fn map(self, map: &OffsetMap) -> Self {
        Self::new(map.map(self.anchor), map.map(self.head))
    }
}

/// Several selections at once, kept sorted and disjoint.
///
/// The invariants are restored on construction and after every change: the
/// selections are ordered by their range, no two overlap or touch, and no two
/// are the same. The last selection is the *primary* one, the target of a
/// command that acts on a single place.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiSelection {
    selections: Vec<Selection>,
}

impl MultiSelection {
    /// A multi-selection holding exactly one selection.
    pub fn single(selection: Selection) -> Self {
        Self::new(vec![selection])
    }

    /// Builds a multi-selection, normalizing whatever order or overlap the
    /// selections arrived in.
    pub fn new(selections: Vec<Selection>) -> Self {
        Self {
            selections: normalize(selections),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Selection> {
        self.selections.iter()
    }

    pub fn len(&self) -> usize {
        self.selections.len()
    }

    pub fn is_empty(&self) -> bool {
        self.selections.is_empty()
    }

    /// The primary selection: the one with the right-most range, or `None`
    /// when there are none. It is the last after normalization, not the most
    /// recently added one.
    pub fn primary(&self) -> Option<&Selection> {
        self.selections.last()
    }

    /// Where every selection is after the batch described by `map`.
    ///
    /// Mapping can collapse two carets onto one point or merge overlapping
    /// selections, so the result is normalized again.
    pub fn map(&self, map: &OffsetMap) -> Self {
        Self::new(
            self.selections
                .iter()
                .map(|selection| selection.map(map))
                .collect(),
        )
    }

    /// Adds a selection and re-normalizes. The primary selection remains the
    /// one with the right-most range, not the one just added.
    pub fn add(&mut self, selection: Selection) {
        self.selections.push(selection);
        self.selections = normalize(std::mem::take(&mut self.selections));
    }
}

/// Sorts by range and merges whatever touches, in one pass.
fn normalize(mut selections: Vec<Selection>) -> Vec<Selection> {
    selections.sort_by_key(|selection| {
        let range = selection.range();
        (range.start.0, range.end.0)
    });

    let mut out: Vec<Selection> = Vec::with_capacity(selections.len());

    for selection in selections {
        let Some(last) = out.last_mut() else {
            out.push(selection);
            continue;
        };

        // Two selections that touch or overlap (their ranges share an edge or
        // more) become one, covering the union of the two ranges. Taking the
        // extremes, not "first anchor / second head", is what keeps a
        // selection contained inside another from shrinking it, and two
        // opposite-direction selections over the same span from collapsing.
        if last.range().end.0 >= selection.range().start.0 {
            let left = last.range().start.min(selection.range().start);
            let right = last.range().end.max(selection.range().end);
            *last = Selection::new(left, right);
        } else {
            out.push(selection);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offset(value: usize) -> TextOffset {
        TextOffset(value)
    }

    fn range(start: usize, end: usize) -> TextRange {
        TextRange::new(offset(start), offset(end))
    }

    #[test]
    fn a_cursor_maps_through_a_batch() {
        // "abcdef" -> "aXYef" by replacing [1, 4).
        let map = OffsetMap::from_edits([(range(1, 4), 2)]);

        assert_eq!(Cursor::at(offset(0)).map(&map), Cursor::at(offset(0)));
        assert_eq!(Cursor::at(offset(2)).map(&map), Cursor::at(offset(1)));
        assert_eq!(Cursor::at(offset(5)).map(&map), Cursor::at(offset(4)));
    }

    #[test]
    fn a_selection_reports_its_range_and_direction() {
        let forward = Selection::new(offset(1), offset(3));
        let backward = Selection::new(offset(3), offset(1));

        assert_eq!(forward.range(), range(1, 3));
        assert_eq!(forward.direction(), Direction::Forward);
        assert!(!forward.is_collapsed());

        assert_eq!(backward.range(), range(1, 3));
        assert_eq!(backward.direction(), Direction::Backward);

        assert!(Selection::collapsed(offset(2)).is_collapsed());
        assert_eq!(Selection::collapsed(offset(2)).range(), range(2, 2));
    }

    #[test]
    fn a_replaced_selection_collapses_onto_the_replacement() {
        // "abcdef" -> "aXYef" by replacing [1, 4).
        let map = OffsetMap::from_edits([(range(1, 4), 2)]);

        // Entirely inside the replaced range: both endpoints land on the start
        // of the replacement.
        let inside = Selection::new(offset(1), offset(3)).map(&map);
        assert_eq!(inside, Selection::collapsed(offset(1)));

        // A selection behind the edit shifts by the difference.
        let behind = Selection::new(offset(4), offset(6)).map(&map);
        assert_eq!(behind, Selection::new(offset(3), offset(5)));
    }

    #[test]
    fn a_multi_selection_sorts_and_merges_what_touches() {
        let merged = MultiSelection::new(vec![
            Selection::from_range(range(3, 4)),
            Selection::from_range(range(0, 2)),
            Selection::from_range(range(1, 3)),
        ]);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged.primary(), Some(&Selection::from_range(range(0, 4))));
    }

    #[test]
    fn disjoint_selections_stay_separate_and_ordered() {
        let two = MultiSelection::new(vec![
            Selection::from_range(range(5, 8)),
            Selection::from_range(range(0, 2)),
        ]);

        assert_eq!(two.len(), 2);
        assert_eq!(two.primary(), Some(&Selection::from_range(range(5, 8))));

        let ranges: Vec<TextRange> = two.iter().map(|selection| selection.range()).collect();
        assert_eq!(ranges, vec![range(0, 2), range(5, 8)]);
    }

    #[test]
    fn mapping_can_merge_carets_that_land_on_one_point() {
        // Two carets inside one replaced range both land on its start.
        let map = OffsetMap::from_edits([(range(1, 4), 2)]);

        let mapped = MultiSelection::new(vec![
            Selection::collapsed(offset(1)),
            Selection::collapsed(offset(3)),
        ])
        .map(&map);

        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped.primary(), Some(&Selection::collapsed(offset(1))));
    }

    #[test]
    fn primary_is_the_right_most_selection_not_the_last_added() {
        let mut multi = MultiSelection::single(Selection::from_range(range(5, 8)));

        // Adding a selection to the left does not move the primary.
        multi.add(Selection::from_range(range(0, 2)));

        assert_eq!(multi.len(), 2);
        assert_eq!(multi.primary(), Some(&Selection::from_range(range(5, 8))));
    }

    /// A selection contained inside another must not shrink the result to the
    /// inner one; the merge covers the union (P0-1).
    #[test]
    fn a_contained_selection_does_not_shrink_its_parent() {
        let merged = MultiSelection::new(vec![
            Selection::from_range(range(0, 10)),
            Selection::from_range(range(2, 3)),
        ]);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged.primary(), Some(&Selection::from_range(range(0, 10))));
    }

    /// Two selections over the same span but opposite directions merge into
    /// the union, forward, instead of collapsing to a caret (P0-1).
    #[test]
    fn opposite_directions_merge_into_the_union_forward() {
        let merged = MultiSelection::new(vec![
            Selection::new(offset(1), offset(3)),
            Selection::new(offset(3), offset(1)),
        ]);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged.primary(), Some(&Selection::from_range(range(1, 3))));
    }
}
