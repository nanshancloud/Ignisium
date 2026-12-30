//! Undo and redo for an [`ignisium_core::Document`].
//!
//! An [`UndoManager`] records the batches a host applies to a document and
//! replays their inverse, so the host never computes an inverse itself. The
//! inverse of a batch lives with the batch that produced it, which is the only
//! place that knows the apply order and the offset shift the inverse has to be
//! expressed in.
//!
//! The manager does not own the document: like a selection (ADR-0016), it is
//! host state kept in step with the document by passing the same edits to both.
//! Undo and redo replay through [`Document::apply_edits`], and the manager
//! remembers the revision the document was at when it last touched it, so a
//! document that moved on behind its back (a background task, a second writer)
//! is rejected with [`TextError::StaleRevision`] instead of being edited on the
//! wrong text (ADR-0013 decision 1).
//!
//! # Memory model
//!
//! A record stores the forward edits and their inverse, both of which are
//! proportional to the size of the *edit*, not the size of the document. An
//! undo stack of `k` steps therefore costs `O(sum of edit sizes)`, independent
//! of the document length (ADR-0017).

use ignisium_core::{
    Document, RevisionId, StringTextStore, TextEdit, TextError, TextOffset, TextRange, TextResult,
    TextStore,
};

/// One undoable step: a batch and the edit that reverses it.
///
/// `forward` is the batch as the host applied it, in the coordinates of the
/// text before it. `inverse` reverses it, in the coordinates of the text after
/// it. Both are plain values, so a record holds no reference to a document.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    /// The batch, in the coordinates of the text it was applied to.
    forward: Vec<TextEdit>,

    /// The edit that turns the result back into the source text.
    inverse: Vec<TextEdit>,
}

/// A maximal run of touching edits in a batch, seen as one region.
///
/// Two edits that touch (a delete ending where the next one starts) act on one
/// contiguous piece of text, so their inverse is one replace of that region
/// rather than two edits that would overlap. Grouping is what makes the
/// inverse of "delete `[0, 2)` then insert at `2`" a single `Replace [0, 3)`
/// instead of a delete and an insert that fight over the same position.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Group {
    /// Start of the region in the text before the batch.
    start: usize,

    /// End of the region in the text before the batch.
    end: usize,

    /// Length of the text the region holds after the batch.
    after_len: usize,

    /// The text the region held before the batch, so the inverse can put it
    /// back.
    before: String,
}

/// Records and replays edits so a host can undo and redo them.
///
/// The manager is generic over the storage backend, exactly like
/// [`Document`]; the default is the contiguous [`StringTextStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoManager<S: TextStore = StringTextStore> {
    undo: Vec<Record>,
    redo: Vec<Record>,

    /// Maximum number of undo steps to keep; the oldest is dropped once the
    /// stack grows past it.
    capacity: usize,

    /// The revision the document was at after the last operation this manager
    /// performed. A document that is not there when the next undo or redo
    /// arrives has been changed behind the manager's back.
    last_seen: Option<RevisionId>,

    _store: std::marker::PhantomData<fn() -> S>,
}

impl<S: TextStore> Default for UndoManager<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: TextStore> UndoManager<S> {
    /// An empty undo manager.
    pub fn new() -> Self {
        Self {
            undo: Vec::new(),
            redo: Vec::new(),
            capacity: usize::MAX,
            last_seen: None,
            _store: std::marker::PhantomData,
        }
    }

    /// The maximum number of undo steps this manager keeps.
    ///
    /// The default is unbounded ([`usize::MAX`]).
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Caps the undo stack, dropping the oldest steps when it is exceeded.
    ///
    /// This is the compaction knob for the operation-log model (ADR-0018):
    /// because a record costs `O(edit size)` regardless of document size, a
    /// fixed step count is a fixed memory ceiling. Setting a capacity below the
    /// current stack length drops the oldest steps immediately.
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.evict();
    }

    /// Whether there is a step to undo.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Whether there is a step to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Number of undoable steps held.
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Number of redoable steps held.
    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    /// Drops every record.
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.last_seen = None;
    }

    /// Total bytes of edit payload the undo stack retains.
    ///
    /// A record stores its forward edits and their inverse, both sized by the
    /// edit, so this is the quantity that matters for memory: it grows with the
    /// number and size of the edits, not with the document length (ADR-0018).
    /// It counts the text held by each edit, not the per-record overhead of the
    /// vectors and strings, so it is a floor, not an exact heap reading.
    pub fn retained_bytes(&self) -> usize {
        self.undo
            .iter()
            .map(|record| {
                record
                    .forward
                    .iter()
                    .chain(record.inverse.iter())
                    .map(edit_bytes)
                    .sum::<usize>()
            })
            .sum()
    }

    /// Applies `edits` to `doc` and records how to reverse them.
    ///
    /// The batch is applied exactly as [`Document::apply_edits`] would apply
    /// it, and the inverse is captured so a later [`UndoManager::undo`] restores
    /// the text before the batch. A batch that changes nothing records nothing:
    /// no work means no revision (ADR-0006), so there is nothing to undo.
    ///
    /// Recording clears the redo stack, because after a new edit the history
    /// behind the current state is no longer reachable.
    pub fn record(&mut self, doc: &mut Document<S>, edits: &[TextEdit]) -> TextResult<RevisionId> {
        let before = doc.revision();

        // One intent, one spelling (ADR-0012 decision 1): a replacement of an
        // empty range is an insertion, a replacement with no text is a delete,
        // and a no-op is dropped. The inverse and the redo are built from this
        // canonical form, so the spelling the host chose cannot leak into the
        // history.
        let forward: Vec<TextEdit> = edits.iter().filter_map(canonicalize).collect();

        if forward.is_empty() {
            return Ok(before);
        }

        // The inverse has to be captured before the text moves: the old content
        // of each region is read now, while the document still holds it.
        let groups = group(&forward, doc)?;

        let revision = doc.apply_edits(&forward)?;

        if revision == before {
            // The batch normalized to nothing (a delete of an empty range
            // spelled as a replace): no revision, no record.
            return Ok(before);
        }

        let inverse = invert(&groups);

        self.undo.push(Record { forward, inverse });
        self.redo.clear();
        self.evict();
        self.last_seen = Some(revision);

        Ok(revision)
    }

    /// Drops the oldest undo steps once the stack exceeds its capacity.
    fn evict(&mut self) {
        if self.undo.len() > self.capacity {
            let excess = self.undo.len() - self.capacity;
            self.undo.drain(..excess);
        }
    }

    /// Reverses the most recent recorded step.
    ///
    /// Returns the revision the document is at afterwards, or `Ok(None)` when
    /// there is nothing to undo. If the document has moved on since the step
    /// was recorded, the replay is rejected with [`TextError::StaleRevision`]
    /// and the record is kept for a later attempt.
    pub fn undo(&mut self, doc: &mut Document<S>) -> TextResult<Option<RevisionId>> {
        if self.undo.is_empty() {
            return Ok(None);
        }

        self.guard(doc.revision())?;

        let record = self.undo.pop().expect("checked non-empty");
        let revision = match doc.apply_edits(&record.inverse) {
            Ok(revision) => revision,
            Err(error) => {
                self.undo.push(record);
                return Err(error);
            }
        };

        self.redo.push(record);
        self.last_seen = Some(revision);

        Ok(Some(revision))
    }

    /// Re-applies the most recently undone step.
    ///
    /// Returns the revision the document is at afterwards, or `Ok(None)` when
    /// there is nothing to redo. Like [`UndoManager::undo`], a stale document
    /// rejects the replay and keeps the record.
    pub fn redo(&mut self, doc: &mut Document<S>) -> TextResult<Option<RevisionId>> {
        if self.redo.is_empty() {
            return Ok(None);
        }

        self.guard(doc.revision())?;

        let record = self.redo.pop().expect("checked non-empty");
        let revision = match doc.apply_edits(&record.forward) {
            Ok(revision) => revision,
            Err(error) => {
                self.redo.push(record);
                return Err(error);
            }
        };

        self.undo.push(record);
        self.last_seen = Some(revision);

        Ok(Some(revision))
    }

    /// Rejects a document that is not where the manager left it.
    ///
    /// Undo and redo replay edits that were written against a specific text.
    /// If the document has moved on since the manager last touched it, those
    /// edits describe text that no longer exists (ADR-0013 decision 1).
    fn guard(&self, revision: RevisionId) -> TextResult<()> {
        if let Some(expected) = self.last_seen
            && expected != revision
        {
            return Err(TextError::StaleRevision {
                expected,
                actual: revision,
            });
        }

        Ok(())
    }
}

/// The canonical spelling of one edit, or `None` for a no-op.
///
/// Mirrors the normalization of `ignisium_core` (ADR-0012 decision 1) so the
/// inverse is built from one intent, one spelling. A no-op edit changes nothing
/// and therefore has no inverse.
fn canonicalize(edit: &TextEdit) -> Option<TextEdit> {
    match edit {
        TextEdit::Insert { offset, text } if !text.is_empty() => {
            Some(TextEdit::insert(*offset, text.clone()))
        }
        TextEdit::Delete { range } if !range.is_empty() => Some(TextEdit::delete(*range)),
        TextEdit::Replace { range, text } => match (range.is_empty(), text.is_empty()) {
            (true, true) => None,
            (true, false) => Some(TextEdit::insert(range.start, text.clone())),
            (false, true) => Some(TextEdit::delete(*range)),
            (false, false) => Some(TextEdit::replace(*range, text.clone())),
        },
        _ => None,
    }
}

/// Length in bytes of the text an edit puts in place of its span.
fn replacement_len(edit: &TextEdit) -> usize {
    match edit {
        TextEdit::Insert { text, .. } | TextEdit::Replace { text, .. } => text.len(),
        TextEdit::Delete { .. } => 0,
    }
}

/// The bytes an edit stores: its payload text, plus the range it acts on.
fn edit_bytes(edit: &TextEdit) -> usize {
    match edit {
        TextEdit::Insert { text, .. } => text.len(),
        TextEdit::Delete { range } => range.len(),
        TextEdit::Replace { range, text } => range.len() + text.len(),
    }
}

/// Groups the edits into maximal runs of touching regions, capturing the text
/// each region held before the batch.
///
/// The edits are visited by ascending start, so each group is one contiguous
/// piece of the before-text. Reading the before-text here, before the batch is
/// applied, is what lets the inverse put it back without the host re-reading
/// anything.
fn group<S: TextStore>(forward: &[TextEdit], doc: &Document<S>) -> TextResult<Vec<Group>> {
    let mut order: Vec<usize> = (0..forward.len()).collect();
    order.sort_by_key(|&index| forward[index].span().start.0);

    let mut groups = Vec::new();
    let mut members: Vec<usize> = Vec::new();

    for &index in &order {
        if let Some(&last) = members.last() {
            let last_end = forward[last].span().end.0;
            if forward[index].span().start.0 <= last_end {
                members.push(index);
                continue;
            }

            groups.push(capture(forward, &members, doc)?);
            members.clear();
        }

        members.push(index);
    }

    if !members.is_empty() {
        groups.push(capture(forward, &members, doc)?);
    }

    Ok(groups)
}

/// Builds one [`Group`] from the members it is made of.
fn capture<S: TextStore>(
    forward: &[TextEdit],
    members: &[usize],
    doc: &Document<S>,
) -> TextResult<Group> {
    let start = forward[members[0]].span().start.0;
    let end = members
        .iter()
        .map(|&index| forward[index].span().end.0)
        .max()
        .expect("a group has at least one member");
    let after_len = members
        .iter()
        .map(|&index| replacement_len(&forward[index]))
        .sum();

    let before = doc
        .text_in(TextRange::new(TextOffset(start), TextOffset(end)))?
        .into_owned();

    Ok(Group {
        start,
        end,
        after_len,
        before,
    })
}

/// Builds the edit that reverses the batch, one replace per group.
///
/// Every inverse edit is expressed in the coordinates of the text *after* the
/// batch, which is what makes it directly re-appliable. The groups are already
/// ordered by start, so a running shift turns each group's before-coordinate
/// into its after-coordinate: `after_start = start + shift`, where `shift` is
/// the net length change of every group in front of it. Each group then becomes
/// one `Replace [after_start, after_start + after_len)` of its before-text, so
/// adjacent edits that would otherwise produce overlapping inverses collapse
/// into a single replace.
fn invert(groups: &[Group]) -> Vec<TextEdit> {
    let mut shift: isize = 0;
    let mut inverse = Vec::with_capacity(groups.len());

    for group in groups {
        let after_start = (group.start as isize + shift) as usize;
        let range = TextRange::new(
            TextOffset(after_start),
            TextOffset(after_start + group.after_len),
        );

        inverse.push(TextEdit::replace(range, group.before.clone()));

        shift += group.after_len as isize - (group.end - group.start) as isize;
    }

    inverse
}

#[cfg(test)]
mod tests {
    use super::*;
    use ignisium_core::RopeTextStore;

    fn doc(text: &str) -> Document<StringTextStore> {
        Document::from_text(text)
    }

    #[test]
    fn a_new_manager_has_nothing_to_undo_or_redo() {
        let manager = UndoManager::<StringTextStore>::new();

        assert!(!manager.can_undo());
        assert!(!manager.can_redo());
        assert_eq!(manager.undo_len(), 0);
        assert_eq!(manager.redo_len(), 0);
    }

    #[test]
    fn insert_undo_and_redo_round_trip() {
        let mut document = doc("abc");
        let mut manager = UndoManager::new();

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(3), "!")])
            .unwrap();
        assert_eq!(document.text(), "abc!");

        assert!(manager.undo(&mut document).unwrap().is_some());
        assert_eq!(document.text(), "abc");

        assert!(manager.redo(&mut document).unwrap().is_some());
        assert_eq!(document.text(), "abc!");
    }

    #[test]
    fn delete_undo_restores_the_text() {
        let mut document = doc("Hello");
        let mut manager = UndoManager::new();

        manager
            .record(
                &mut document,
                &[TextEdit::delete(TextRange::new(
                    TextOffset(1),
                    TextOffset(4),
                ))],
            )
            .unwrap();
        assert_eq!(document.text(), "Ho");

        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "Hello");
    }

    #[test]
    fn replace_undo_restores_the_original() {
        let mut document = doc("Hello world");
        let mut manager = UndoManager::new();

        manager
            .record(
                &mut document,
                &[TextEdit::replace(
                    TextRange::new(TextOffset(6), TextOffset(11)),
                    "there",
                )],
            )
            .unwrap();
        assert_eq!(document.text(), "Hello there");

        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "Hello world");
    }

    #[test]
    fn several_steps_undo_in_reverse_order() {
        let mut document = doc("");
        let mut manager = UndoManager::new();

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(0), "Hello")])
            .unwrap();
        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(5), " world")])
            .unwrap();
        assert_eq!(document.text(), "Hello world");

        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "Hello");
        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "");
    }

    #[test]
    fn redo_reapplies_in_forward_order() {
        let mut document = doc("");
        let mut manager = UndoManager::new();

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(0), "a")])
            .unwrap();
        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(1), "b")])
            .unwrap();
        assert_eq!(document.text(), "ab");

        manager.undo(&mut document).unwrap();
        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "");

        manager.redo(&mut document).unwrap();
        manager.redo(&mut document).unwrap();
        assert_eq!(document.text(), "ab");
    }

    #[test]
    fn a_new_edit_clears_the_redo_stack() {
        let mut document = doc("a");
        let mut manager = UndoManager::new();

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(1), "b")])
            .unwrap();
        manager.undo(&mut document).unwrap();
        assert!(manager.can_redo());

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(1), "c")])
            .unwrap();
        assert!(!manager.can_redo());
        assert_eq!(document.text(), "ac");
    }

    #[test]
    fn undo_and_redo_on_an_empty_stack_return_none() {
        let mut document = doc("abc");
        let mut manager = UndoManager::new();

        assert_eq!(manager.undo(&mut document).unwrap(), None);
        assert_eq!(manager.redo(&mut document).unwrap(), None);
        assert_eq!(document.text(), "abc");
    }

    #[test]
    fn a_no_op_edit_records_nothing() {
        let mut document = doc("abc");
        let mut manager = UndoManager::new();

        let revision = manager
            .record(&mut document, &[TextEdit::insert(TextOffset(1), "")])
            .unwrap();

        assert_eq!(revision, RevisionId::INITIAL);
        assert!(!manager.can_undo());
        assert_eq!(document.text(), "abc");
    }

    #[test]
    fn unicode_text_round_trips() {
        let mut document = doc("你好");
        let mut manager = UndoManager::new();

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(6), "世界")])
            .unwrap();
        assert_eq!(document.text(), "你好世界");

        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "你好");
    }

    #[test]
    fn a_batch_is_one_undoable_unit() {
        let mut document = doc("  if x {");
        let mut manager = UndoManager::new();

        manager
            .record(
                &mut document,
                &[
                    TextEdit::delete(TextRange::new(TextOffset(0), TextOffset(2))),
                    TextEdit::insert(TextOffset(2), "\n  "),
                ],
            )
            .unwrap();
        assert_eq!(document.text(), "\n  if x {");
        assert_eq!(manager.undo_len(), 1);

        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "  if x {");
    }

    #[test]
    fn two_insertions_at_one_offset_undo_together() {
        let mut document = doc("abc");
        let mut manager = UndoManager::new();

        manager
            .record(
                &mut document,
                &[
                    TextEdit::insert(TextOffset(1), "X"),
                    TextEdit::insert(TextOffset(1), "Y"),
                ],
            )
            .unwrap();
        assert_eq!(document.text(), "aXYbc");

        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "abc");
    }

    #[test]
    fn adjacent_deletes_undo_in_the_right_order() {
        let mut document = doc("abcd");
        let mut manager = UndoManager::new();

        // The host writes the batch right-to-left; the inverse still has to
        // restore "ab" before "cd".
        manager
            .record(
                &mut document,
                &[
                    TextEdit::delete(TextRange::new(TextOffset(2), TextOffset(4))),
                    TextEdit::delete(TextRange::new(TextOffset(0), TextOffset(2))),
                ],
            )
            .unwrap();
        assert_eq!(document.text(), "");

        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "abcd");
    }

    #[test]
    fn a_spelling_of_an_insertion_is_canonicalized() {
        let mut direct = doc("abc");
        let mut spelled = doc("abc");
        let mut direct_manager = UndoManager::new();
        let mut spelled_manager = UndoManager::new();

        direct_manager
            .record(&mut direct, &[TextEdit::insert(TextOffset(1), "x")])
            .unwrap();
        spelled_manager
            .record(
                &mut spelled,
                &[TextEdit::replace(
                    TextRange::new(TextOffset(1), TextOffset(1)),
                    "x",
                )],
            )
            .unwrap();

        assert_eq!(direct.text(), spelled.text());

        direct_manager.undo(&mut direct).unwrap();
        spelled_manager.undo(&mut spelled).unwrap();

        assert_eq!(direct.text(), spelled.text());
        assert_eq!(direct.text(), "abc");
    }

    #[test]
    fn a_stale_document_rejects_undo_and_keeps_the_record() {
        let mut document = doc("abc");
        let mut manager = UndoManager::new();

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(3), "!")])
            .unwrap();
        assert_eq!(document.text(), "abc!");

        // A second writer moves the document on, behind the manager's back.
        document.insert(TextOffset(0), "X").unwrap();

        assert!(matches!(
            manager.undo(&mut document),
            Err(TextError::StaleRevision { .. })
        ));
        assert!(manager.can_undo());
        assert_eq!(document.text(), "Xabc!");
    }

    #[test]
    fn works_on_the_rope_backend() {
        let mut document = Document::<RopeTextStore>::from_store(RopeTextStore::from_text("Hello"));
        let mut manager = UndoManager::new();

        manager
            .record(
                &mut document,
                &[TextEdit::replace(
                    TextRange::new(TextOffset(0), TextOffset(5)),
                    "Goodbye",
                )],
            )
            .unwrap();
        assert_eq!(document.text(), "Goodbye");

        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "Hello");
    }

    #[test]
    fn clear_drops_everything() {
        let mut document = doc("a");
        let mut manager = UndoManager::new();

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(1), "b")])
            .unwrap();
        assert!(manager.can_undo());

        manager.clear();

        assert!(!manager.can_undo());
        assert!(!manager.can_redo());
    }

    #[test]
    fn capacity_is_unbounded_by_default() {
        let manager = UndoManager::<StringTextStore>::new();

        assert_eq!(manager.capacity(), usize::MAX);
    }

    #[test]
    fn capacity_evicts_the_oldest_steps() {
        let mut document = doc("a");
        let mut manager = UndoManager::new();
        manager.set_capacity(2);

        for ch in ["b", "c", "d"] {
            let offset = document.len();
            manager
                .record(&mut document, &[TextEdit::insert(TextOffset(offset), ch)])
                .unwrap();
        }

        // Only the two most recent steps survive; the oldest is gone.
        assert_eq!(manager.undo_len(), 2);
        assert_eq!(document.text(), "abcd");
    }

    #[test]
    fn lowering_capacity_evicts_immediately() {
        let mut document = doc("a");
        let mut manager = UndoManager::new();

        for ch in ["b", "c", "d"] {
            let offset = document.len();
            manager
                .record(&mut document, &[TextEdit::insert(TextOffset(offset), ch)])
                .unwrap();
        }
        assert_eq!(manager.undo_len(), 3);

        manager.set_capacity(1);
        assert_eq!(manager.undo_len(), 1);
    }

    #[test]
    fn evicted_steps_cannot_be_reached_by_undo() {
        let mut document = doc("");
        let mut manager = UndoManager::new();
        manager.set_capacity(1);

        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(0), "a")])
            .unwrap();
        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(1), "b")])
            .unwrap();
        assert_eq!(document.text(), "ab");

        // Undoing twice would want the first insert, which capacity dropped.
        manager.undo(&mut document).unwrap();
        assert_eq!(document.text(), "a");
        assert_eq!(manager.undo(&mut document).unwrap(), None);
        assert_eq!(document.text(), "a");
    }

    #[test]
    fn undo_after_a_new_edit_on_a_fresh_manager_still_works() {
        let mut document = doc("a");
        let mut manager = UndoManager::new();

        // The document was edited before the manager was created; the manager
        // simply records from the state it first sees.
        manager
            .record(&mut document, &[TextEdit::insert(TextOffset(1), "b")])
            .unwrap();
        manager.undo(&mut document).unwrap();

        assert_eq!(document.text(), "a");
    }
}
