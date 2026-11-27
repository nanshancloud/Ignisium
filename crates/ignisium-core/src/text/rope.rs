//! A simplified rope: the text as a tree of chunks.
//!
//! A B+ tree: the leaves hold the text (at most `MAX_CHUNK` bytes) and the
//! internal nodes hold children. The height at load time is an upper bound,
//! not a promise that all leaves sit at the same depth: collapsing a
//! single-child internal node leaves one branch shallower than its siblings
//! (G10). `depth()` reports the maximum, and delete coalescing keeps the tree
//! from accumulating one node per surviving byte.
//!
//! This is a prototype, its limits are listed in ADR-0009.

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::sync::Arc;

use super::{TextStore, validate_offset, validate_range};
use crate::error::TextResult;
use crate::{TextOffset, TextRange};

/// Maximum number of bytes in one leaf.
const MAX_CHUNK: usize = 1024;

/// Maximum number of children in one internal node.
const MAX_BRANCHING: usize = 8;

/// One node of the rope.
///
/// Children are `Arc`-shared: cloning a rope clones the root pointer, and an
/// edit copies only the path from the root to the changed leaf. That is what
/// makes a snapshot O(1) instead of a deep copy (G5, ADR-0013).
#[derive(Debug, Clone)]
enum Node {
    /// A chunk of text.
    Leaf { text: String },

    /// A group of children, with the length of the text below them.
    Internal {
        children: Vec<Arc<Node>>,
        len: usize,
    },
}

impl Node {
    /// Length of the text below this node.
    fn len(&self) -> usize {
        match self {
            Node::Leaf { text } => text.len(),
            Node::Internal { len, .. } => *len,
        }
    }

    /// Number of leaves below this node.
    fn leaf_count(&self) -> usize {
        match self {
            Node::Leaf { .. } => 1,
            Node::Internal { children, .. } => {
                children.iter().map(|child| child.leaf_count()).sum()
            }
        }
    }

    /// Depth of the tree below this node; a leaf has depth 1.
    fn depth(&self) -> usize {
        match self {
            Node::Leaf { .. } => 1,
            Node::Internal { children, .. } => {
                1 + children
                    .iter()
                    .map(|child| child.depth())
                    .max()
                    .unwrap_or(0)
            }
        }
    }

    /// Builds an internal node from its children.
    ///
    /// An internal node always has at least one child; an empty one would be
    /// a level without content. Every constructor goes through here, so the
    /// invariant is checked once, where it is created.
    fn internal(children: Vec<Arc<Node>>) -> Node {
        assert!(
            !children.is_empty(),
            "an internal node always has at least one child"
        );
        debug_assert!(
            children.len() <= MAX_BRANCHING,
            "an internal node holds at most MAX_BRANCHING children"
        );

        let len = children.iter().map(|child| child.len()).sum();

        Node::Internal { children, len }
    }

    /// Joins neighbouring under-full siblings back together (G10).
    ///
    /// Nothing enforces a minimum size on insert, so a long editing session
    /// tends towards one node per byte. One pass over the survivors restores
    /// the shape: two leaves fit when together they stay within `MAX_CHUNK`,
    /// two internal nodes when their child counts fit in one node. A single
    /// child left after the pass is collapsed by the caller, which makes the
    /// old "collapse" step the last step of the same pass.
    fn coalesce(nodes: Vec<Arc<Node>>) -> Vec<Arc<Node>> {
        let mut out: Vec<Arc<Node>> = Vec::with_capacity(nodes.len());

        for node in nodes {
            let Some(last) = out.pop() else {
                out.push(node);
                continue;
            };

            match (&*last, &*node) {
                (Node::Leaf { text: left }, Node::Leaf { text: right })
                    if left.len() + right.len() <= MAX_CHUNK =>
                {
                    let mut merged = left.clone();
                    merged.push_str(right);
                    out.push(Arc::new(Node::Leaf { text: merged }));
                }
                (
                    Node::Internal { children: left, .. },
                    Node::Internal {
                        children: right, ..
                    },
                ) if left.len() + right.len() <= MAX_BRANCHING => {
                    let mut children = left.clone();
                    children.extend(right.iter().cloned());
                    out.push(Arc::new(Node::internal(children)));
                }
                _ => {
                    out.push(last);
                    out.push(node);
                }
            }
        }

        out
    }

    /// Builds a tree from leaves, all at the same depth.
    fn from_leaves(leaves: Vec<Node>) -> Option<Node> {
        match leaves.len() {
            0 => None,
            1 => leaves.into_iter().next(),
            _ => {
                let middle = leaves.len() / 2;
                let mut iter = leaves.into_iter();
                let left: Vec<Node> = iter.by_ref().take(middle).collect();
                let right: Vec<Node> = iter.collect();

                let left = Node::from_leaves(left).expect("the left half is not empty");
                let right = Node::from_leaves(right).expect("the right half is not empty");

                Some(Node::internal(vec![Arc::new(left), Arc::new(right)]))
            }
        }
    }

    /// The child that contains `offset`, and the offset inside that child.
    ///
    /// An offset at the very end of the text belongs to the last child.
    ///
    /// `children` is never empty: see [`Node::internal`]. The assertion is a
    /// programming error check, not input validation - a host can never reach
    /// it, because `Rope` validates every offset before it looks at the tree.
    fn locate(children: &[Arc<Node>], offset: usize) -> (usize, usize) {
        assert!(
            !children.is_empty(),
            "an internal node always has at least one child"
        );

        let mut start = 0;

        for (index, child) in children.iter().enumerate() {
            let child_len = child.len();

            if offset < start + child_len {
                return (index, offset - start);
            }

            start += child_len;
        }

        let last = children.len() - 1;

        (last, children[last].len())
    }
}

/// The result of inserting into a node.
enum Inserted {
    /// The node still fits.
    Fits(Arc<Node>),

    /// The node had to be split into several nodes of the same level.
    Split(Vec<Arc<Node>>),
}

/// Splits text into chunks of at most `MAX_CHUNK` bytes, on character
/// boundaries.
fn chunk_text(text: &str) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut start = 0;

    while start < text.len() {
        // A byte budget, pulled back to the nearest character boundary. A
        // 3-byte character can leave a chunk slightly under `MAX_CHUNK`, but
        // never over it: the old cut landed on the first boundary past the
        // limit and produced 1026-byte CJK leaves (P1-6).
        let mut end = (start + MAX_CHUNK).min(text.len());

        while !text.is_char_boundary(end) {
            end -= 1;
        }

        debug_assert!(end > start, "MAX_CHUNK is larger than any character");

        chunks.push(text[start..end].to_string());
        start = end;
    }

    chunks
}
impl Node {
    /// Inserts `text` at `offset`, which has to be a character boundary.
    fn insert(self, offset: usize, text: &str) -> Inserted {
        match self {
            Node::Leaf { text: leaf_text } => {
                let mut merged = String::with_capacity(leaf_text.len() + text.len());
                merged.push_str(&leaf_text[..offset]);
                merged.push_str(text);
                merged.push_str(&leaf_text[offset..]);

                if merged.len() <= MAX_CHUNK {
                    return Inserted::Fits(Arc::new(Node::Leaf { text: merged }));
                }

                // The chunk is full: cut it into pieces that fit again.
                let pieces: Vec<Arc<Node>> = chunk_text(&merged)
                    .into_iter()
                    .map(|text| Arc::new(Node::Leaf { text }))
                    .collect();

                Inserted::Split(pieces)
            }
            Node::Internal { mut children, .. } => {
                let (index, local) = Node::locate(&children, offset);
                let child = Arc::unwrap_or_clone(children.remove(index));

                match child.insert(local, text) {
                    Inserted::Fits(new_child) => {
                        children.insert(index, new_child);

                        Inserted::Fits(Arc::new(Node::internal(children)))
                    }
                    Inserted::Split(pieces) => {
                        for (offset, piece) in pieces.into_iter().enumerate() {
                            children.insert(index + offset, piece);
                        }

                        if children.len() > MAX_BRANCHING {
                            // The node is full: split it in the middle. The
                            // children are moved, not copied, and an even
                            // split never leaves a group of one behind.
                            let middle = children.len() / 2;
                            let right = children.split_off(middle);

                            Inserted::Split(vec![
                                Arc::new(Node::internal(children)),
                                Arc::new(Node::internal(right)),
                            ])
                        } else {
                            Inserted::Fits(Arc::new(Node::internal(children)))
                        }
                    }
                }
            }
        }
    }

    /// Removes the text in `range`, in local coordinates. Returns the
    /// remaining node and the number of removed bytes.
    fn delete(self, range: TextRange) -> (Option<Arc<Node>>, usize) {
        match self {
            Node::Leaf { text } => {
                let from = range.start.0.min(text.len());
                let to = range.end.0.min(text.len());

                let mut remaining = String::with_capacity(text.len() - (to - from));
                remaining.push_str(&text[..from]);
                remaining.push_str(&text[to..]);

                let removed = to - from;

                if remaining.is_empty() {
                    (None, removed)
                } else {
                    (Some(Arc::new(Node::Leaf { text: remaining })), removed)
                }
            }
            Node::Internal { children, .. } => {
                let mut kept: Vec<Arc<Node>> = Vec::with_capacity(children.len());
                let mut start = 0;
                let mut removed = 0;
                let mut rest = children.into_iter();

                while let Some(child) = rest.next() {
                    let child_len = child.len();
                    let child_start = start;

                    // Everything behind the range is untouched, so the walk
                    // stops here: the cost of a delete is proportional to what
                    // the range touches, not to the size of the tree.
                    if child_start >= range.end.0 {
                        kept.push(child);
                        kept.extend(rest);
                        break;
                    }

                    start += child_len;

                    // Everything in front of the range is untouched.
                    if child_start + child_len <= range.start.0 {
                        kept.push(child);
                        continue;
                    }

                    let from = range.start.0.saturating_sub(child_start).min(child_len);
                    let to = range.end.0.saturating_sub(child_start).min(child_len);
                    let local = TextRange::new(TextOffset(from), TextOffset(to));

                    let (new_child, removed_bytes) = Arc::unwrap_or_clone(child).delete(local);
                    removed += removed_bytes;

                    if let Some(new_child) = new_child {
                        kept.push(new_child);
                    }
                }

                // Join the survivors first: a node left with a single child
                // after that is the last step of the same pass (G10).
                let kept = Node::coalesce(kept);

                match kept.len() {
                    0 => (None, removed),
                    // A node left with a single child is a level without a
                    // branch. Collapsing it keeps the tree shallow instead of
                    // leaving empty levels behind after a large delete.
                    1 => (kept.into_iter().next(), removed),
                    _ => (Some(Arc::new(Node::internal(kept))), removed),
                }
            }
        }
    }

    /// Replaces `range` with `text` in one traversal, returning the nodes at
    /// this level and the number of removed bytes.
    ///
    /// `text` is inserted into the first child the range touches, so a
    /// replacement is a single walk of the tree rather than a delete followed
    /// by an insert (ADR-0012 decision 6).
    fn replace(self, range: TextRange, text: &str) -> (Vec<Arc<Node>>, usize) {
        match self {
            Node::Leaf { text: leaf_text } => {
                let from = range.start.0.min(leaf_text.len());
                let to = range.end.0.min(leaf_text.len());
                let removed = to - from;

                let mut merged = String::with_capacity(leaf_text.len() - removed + text.len());
                merged.push_str(&leaf_text[..from]);
                merged.push_str(text);
                merged.push_str(&leaf_text[to..]);

                if merged.is_empty() {
                    (Vec::new(), removed)
                } else if merged.len() <= MAX_CHUNK {
                    (vec![Arc::new(Node::Leaf { text: merged })], removed)
                } else {
                    (
                        chunk_text(&merged)
                            .into_iter()
                            .map(|text| Arc::new(Node::Leaf { text }))
                            .collect(),
                        removed,
                    )
                }
            }
            Node::Internal { children, .. } => {
                let mut kept: Vec<Arc<Node>> = Vec::with_capacity(children.len());
                let mut start = 0;
                let mut removed = 0;
                let mut text_to_insert = Some(text);
                let mut rest = children.into_iter();

                while let Some(child) = rest.next() {
                    let child_len = child.len();
                    let child_start = start;

                    if child_start >= range.end.0 {
                        kept.push(child);
                        kept.extend(rest);
                        break;
                    }

                    start += child_len;

                    if child_start + child_len <= range.start.0 {
                        kept.push(child);
                        continue;
                    }

                    let local = TextRange::new(
                        TextOffset(range.start.0.saturating_sub(child_start).min(child_len)),
                        TextOffset(range.end.0.saturating_sub(child_start).min(child_len)),
                    );

                    // The first child touched by the range carries the whole
                    // replacement; the rest only lose their covered text.
                    let insert = text_to_insert.take().unwrap_or("");
                    let (pieces, removed_bytes) =
                        Arc::unwrap_or_clone(child).replace(local, insert);
                    removed += removed_bytes;
                    kept.extend(pieces);
                }

                let mut kept = Node::coalesce(kept);

                match kept.len() {
                    0 => (Vec::new(), removed),
                    1 => (kept, removed),
                    n if n > MAX_BRANCHING => {
                        let middle = n / 2;
                        let right = kept.split_off(middle);

                        (
                            vec![
                                Arc::new(Node::internal(kept)),
                                Arc::new(Node::internal(right)),
                            ],
                            removed,
                        )
                    }
                    _ => (vec![Arc::new(Node::internal(kept))], removed),
                }
            }
        }
    }

    /// The text below this node.
    fn collect_text(&self, out: &mut String) {
        match self {
            Node::Leaf { text } => out.push_str(text),
            Node::Internal { children, .. } => {
                for child in children {
                    child.collect_text(out);
                }
            }
        }
    }

    /// The text of `range`, in local coordinates, handed to `visit` chunk by
    /// chunk.
    ///
    /// The break of `visit` travels back up the tree, so the chunks behind it
    /// are never walked (ADR-0012 decision 5).
    fn visit_range(
        &self,
        range: TextRange,
        start: usize,
        visit: &mut dyn FnMut(&str) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let node_start = start;
        let node_end = start + self.len();

        if node_end <= range.start.0 || node_start >= range.end.0 {
            return ControlFlow::Continue(());
        }

        match self {
            Node::Leaf { text } => {
                let from = range.start.0.max(node_start) - node_start;
                let to = range.end.0.min(node_end) - node_start;

                visit(&text[from..to])
            }
            Node::Internal { children, .. } => {
                let mut child_start = node_start;

                for child in children {
                    child.visit_range(range, child_start, visit)?;
                    child_start += child.len();
                }

                ControlFlow::Continue(())
            }
        }
    }

    /// Whether `offset` is on a character boundary.
    fn boundary_at(&self, offset: usize, start: usize) -> bool {
        match self {
            Node::Leaf { text } => text.is_char_boundary(offset - start),
            Node::Internal { children, .. } => {
                // `locate` works on coordinates relative to the node, so the
                // absolute offset has to be made relative first.
                let (index, _) = Node::locate(children, offset - start);
                let child_start = start
                    + children[..index]
                        .iter()
                        .map(|child| child.len())
                        .sum::<usize>();

                children[index].boundary_at(offset, child_start)
            }
        }
    }

    /// The chunks of this node, in order.
    fn collect_leaves(&self, out: &mut Vec<String>) {
        match self {
            Node::Leaf { text } => out.push(text.clone()),
            Node::Internal { children, .. } => {
                for child in children {
                    child.collect_leaves(out);
                }
            }
        }
    }

    /// The length of the longest leaf below this node.
    fn longest_leaf(&self) -> usize {
        match self {
            Node::Leaf { text } => text.len(),
            Node::Internal { children, .. } => children
                .iter()
                .map(|child| child.longest_leaf())
                .max()
                .unwrap_or(0),
        }
    }
}
/// Walks the leaves of a tree in order, without materialising the text.
struct LeafCursor<'a> {
    stack: Vec<&'a Node>,
    current: Option<&'a str>,
}

impl<'a> LeafCursor<'a> {
    fn new(root: Option<&'a Node>) -> Self {
        let mut cursor = Self {
            stack: Vec::new(),
            current: None,
        };

        if let Some(root) = root {
            cursor.push(root);
        }

        cursor
    }

    fn push(&mut self, node: &'a Node) {
        match node {
            Node::Leaf { text } => self.current = Some(text),
            Node::Internal { children, .. } => {
                for child in children.iter().rev() {
                    self.stack.push(child.as_ref());
                }
            }
        }
    }

    fn next_piece(&mut self) -> Option<&'a str> {
        loop {
            if let Some(piece) = self.current.take().filter(|piece| !piece.is_empty()) {
                return Some(piece);
            }

            let node = self.stack.pop()?;
            self.push(node);
        }
    }
}

/// A rope: the text as a tree of chunks.
///
/// A prototype, its limits are documented in ADR-0009.
///
/// # Equality
///
/// Two ropes are equal when they hold the same characters, whatever their
/// chunk layout. The layout is a storage detail and stays behind the
/// boundary (ADR-0008); a host that needs it asks `leaf_count` and
/// `longest_leaf` explicitly (ADR-0012 decision 7).
#[derive(Debug, Clone, Default)]
pub struct Rope {
    /// A clone of a rope clones this pointer, not the tree. Editing a shared
    /// tree copies only the path from the root to the changed leaf (G5).
    root: Option<Arc<Node>>,
    len: usize,
}

impl PartialEq for Rope {
    fn eq(&self, other: &Self) -> bool {
        self.text_eq(other)
    }
}

impl Eq for Rope {}

impl Rope {
    /// An empty rope.
    pub fn new() -> Self {
        Self::default()
    }

    /// A rope holding `text`.
    pub fn from_text(text: &str) -> Self {
        let leaves: Vec<Node> = chunk_text(text)
            .into_iter()
            .map(|text| Node::Leaf { text })
            .collect();

        Self {
            root: Node::from_leaves(leaves).map(Arc::new),
            len: text.len(),
        }
    }

    /// Length of the text in UTF-8 bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The whole text.
    pub fn text(&self) -> String {
        let mut out = String::with_capacity(self.len);

        if let Some(root) = &self.root {
            root.collect_text(&mut out);
        }

        out
    }

    /// Compares the characters of two ropes chunk by chunk, with no
    /// allocation.
    ///
    /// Two ropes with the same text compare equal whatever their layouts are.
    /// The old implementation materialised both texts, so a comparison could
    /// double the memory of two large documents (W12).
    pub fn text_eq(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }

        let mut left = LeafCursor::new(self.root.as_deref());
        let mut right = LeafCursor::new(other.root.as_deref());
        let (mut a, mut b) = (left.next_piece(), right.next_piece());
        let (mut ai, mut bi) = (0, 0);

        loop {
            match (a, b) {
                (None, None) => return true,
                (Some(x), Some(y)) => {
                    if x.as_bytes()[ai] != y.as_bytes()[bi] {
                        return false;
                    }

                    ai += 1;
                    bi += 1;

                    if ai == x.len() {
                        a = left.next_piece();
                        ai = 0;
                    }
                    if bi == y.len() {
                        b = right.next_piece();
                        bi = 0;
                    }
                }
                _ => return false,
            }
        }
    }

    /// A range of the text. Only the chunks the range touches are copied.
    ///
    /// An invalid range is a `TextError`, never a panic.
    pub fn text_in(&self, range: TextRange) -> TextResult<String> {
        // Reserve before walking: a whole-document read otherwise grows
        // through a handful of reallocations (P1-4).
        let mut out = String::with_capacity(range.len());

        self.for_each_in(range, &mut |piece| {
            out.push_str(piece);

            ControlFlow::Continue(())
        })?;

        Ok(out)
    }

    /// Hands the text of `range` to `visit`, chunk by chunk, without copying.
    ///
    /// `visit` may return [`ControlFlow::Break`] to end the walk; the call
    /// still returns `Ok` (ADR-0012 decision 5). An invalid range is a
    /// `TextError`, never a panic.
    pub fn for_each_in(
        &self,
        range: TextRange,
        visit: &mut dyn FnMut(&str) -> ControlFlow<()>,
    ) -> TextResult<()> {
        validate_range(self.len, range, |offset| self.is_char_boundary(offset))?;

        // An empty range has no pieces, on any backend (W12). The range is
        // still validated above, so a bad empty range remains an error.
        if range.is_empty() {
            return Ok(());
        }

        if let Some(root) = &self.root {
            let _ = root.visit_range(range, 0, visit);
        }

        Ok(())
    }

    /// Whether `offset` is on a UTF-8 character boundary.
    ///
    /// An offset past the end of the text is not a boundary.
    pub fn is_char_boundary(&self, offset: TextOffset) -> bool {
        if offset.0 > self.len {
            return false;
        }

        match &self.root {
            Some(root) => root.boundary_at(offset.0, 0),
            None => offset.0 == 0,
        }
    }

    /// Inserts `text` at `offset`.
    ///
    /// The offset has to be a character boundary; an invalid offset is a
    /// `TextError`, never a panic.
    pub fn insert(&mut self, offset: TextOffset, text: &str) -> TextResult<()> {
        validate_offset(self.len, self.is_char_boundary(offset), offset)?;

        if text.is_empty() {
            return Ok(());
        }

        let mut at = offset.0;

        // A large text is inserted chunk by chunk, so that no leaf grows
        // beyond the chunk limit.
        for chunk in chunk_text(text) {
            self.insert_chunk(at, &chunk);
            at += chunk.len();
        }

        Ok(())
    }

    /// Deletes `range`.
    ///
    /// An invalid range is a `TextError`, never a panic.
    pub fn delete(&mut self, range: TextRange) -> TextResult<()> {
        validate_range(self.len, range, |offset| self.is_char_boundary(offset))?;

        let root = match self.root.take() {
            Some(root) => root,
            None => return Ok(()),
        };

        let (new_root, removed) = Arc::unwrap_or_clone(root).delete(range);

        self.root = new_root;
        self.len -= removed;

        Ok(())
    }

    /// Replaces `range` with `text` in one traversal of the tree.
    ///
    /// An invalid range is a `TextError`, never a panic. An empty range is an
    /// insert and an empty replacement is a delete, so those two cases reuse
    /// their existing single-pass paths.
    pub fn replace(&mut self, range: TextRange, text: &str) -> TextResult<()> {
        validate_range(self.len, range, |offset| self.is_char_boundary(offset))?;

        if range.is_empty() {
            return self.insert(range.start, text);
        }
        if text.is_empty() {
            return self.delete(range);
        }

        // A large replacement is inserted chunk by chunk after the delete.
        // Walking the tree once would hand one parent every chunk of the
        // replacement at the same time, producing an internal node with
        // thousands of children and turning the next lookup into a linear
        // scan (P1-1). Below one chunk the single walk is kept.
        if text.len() > MAX_CHUNK {
            self.delete(range)?;

            let mut at = range.start.0;
            for chunk in chunk_text(text) {
                self.insert_chunk(at, &chunk);
                at += chunk.len();
            }

            return Ok(());
        }

        let root = match self.root.take() {
            Some(root) => root,
            None => return Ok(()),
        };

        let (nodes, removed) = Arc::unwrap_or_clone(root).replace(range, text);

        self.root = match nodes.len() {
            0 => None,
            1 => nodes.into_iter().next(),
            _ => Some(Arc::new(Node::internal(nodes))),
        };
        self.len = self.len - removed + text.len();

        Ok(())
    }

    /// Splits the rope into two ropes at `offset`.
    ///
    /// The teaching version: it rebuilds both sides from the chunks, which
    /// costs O(n) (ADR-0009). An invalid offset is a `TextError`.
    pub fn split_at(&self, offset: TextOffset) -> TextResult<(Rope, Rope)> {
        validate_offset(self.len, self.is_char_boundary(offset), offset)?;

        let mut leaves: Vec<String> = Vec::new();

        if let Some(root) = &self.root {
            root.collect_leaves(&mut leaves);
        }

        let mut left: Vec<Node> = Vec::new();
        let mut right: Vec<Node> = Vec::new();
        let mut start = 0;
        let split = offset.0;

        for leaf in leaves {
            let leaf_len = leaf.len();

            if start + leaf_len <= split {
                left.push(Node::Leaf { text: leaf });
            } else if start >= split {
                right.push(Node::Leaf { text: leaf });
            } else {
                let local = split - start;
                let (a, b) = leaf.split_at(local);

                left.push(Node::Leaf {
                    text: a.to_string(),
                });
                right.push(Node::Leaf {
                    text: b.to_string(),
                });
            }

            start += leaf_len;
        }

        Ok((
            Rope {
                root: Node::from_leaves(left).map(Arc::new),
                len: split,
            },
            Rope {
                root: Node::from_leaves(right).map(Arc::new),
                len: self.len - split,
            },
        ))
    }

    /// The text of `other` appended to this rope.
    ///
    /// The teaching version: it appends chunk by chunk (ADR-0009).
    pub fn concat(&self, other: &Rope) -> Rope {
        let mut result = self.clone();
        let mut leaves: Vec<String> = Vec::new();

        if let Some(root) = &other.root {
            root.collect_leaves(&mut leaves);
        }

        for leaf in leaves {
            let at = result.len();
            result.insert_chunk(at, &leaf);
        }

        result
    }

    /// Number of chunks the text is stored in.
    pub fn leaf_count(&self) -> usize {
        match &self.root {
            Some(root) => root.leaf_count(),
            None => 0,
        }
    }

    /// Depth of the tree.
    pub fn depth(&self) -> usize {
        match &self.root {
            Some(root) => root.depth(),
            None => 0,
        }
    }

    /// Length of the longest chunk.
    pub fn longest_leaf(&self) -> usize {
        match &self.root {
            Some(root) => root.longest_leaf(),
            None => 0,
        }
    }

    fn insert_chunk(&mut self, offset: usize, text: &str) {
        let root = match self.root.take() {
            Some(root) => root,
            None => {
                self.root = Some(Arc::new(Node::Leaf {
                    text: text.to_string(),
                }));
                self.len += text.len();

                return;
            }
        };

        // A shared root is copied once; an unshared one is edited in place.
        let node = Arc::unwrap_or_clone(root);

        self.root = Some(match node.insert(offset, text) {
            Inserted::Fits(node) => node,
            Inserted::Split(nodes) => Arc::new(Node::internal(nodes)),
        });
        self.len += text.len();
    }
}
/// A [`TextStore`] backed by a rope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RopeTextStore {
    rope: Rope,
}

impl RopeTextStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// A store holding `text`.
    pub fn from_text(text: &str) -> Self {
        Self {
            rope: Rope::from_text(text),
        }
    }

    /// The rope behind this store.
    pub fn rope(&self) -> &Rope {
        &self.rope
    }
}

impl From<Rope> for RopeTextStore {
    fn from(rope: Rope) -> Self {
        Self { rope }
    }
}

impl TextStore for RopeTextStore {
    fn len(&self) -> usize {
        self.rope.len()
    }

    fn text(&self) -> Cow<'_, str> {
        // A rope cannot hand out a borrowed whole text: it lives in many
        // chunks, so the caller gets a snapshot.
        Cow::Owned(self.rope.text())
    }

    fn text_in(&self, range: TextRange) -> TextResult<Cow<'_, str>> {
        self.rope.text_in(range).map(Cow::Owned)
    }

    fn text_eq(&self, other: &Self) -> bool {
        self.rope.text_eq(&other.rope)
    }

    fn for_each_in(
        &self,
        range: TextRange,
        visit: &mut dyn FnMut(&str) -> ControlFlow<()>,
    ) -> TextResult<()> {
        self.rope.for_each_in(range, visit)
    }

    fn insert(&mut self, offset: TextOffset, text: &str) -> TextResult<()> {
        self.rope.insert(offset, text)
    }

    fn delete(&mut self, range: TextRange) -> TextResult<()> {
        self.rope.delete(range)
    }

    fn replace(&mut self, range: TextRange, text: &str) -> TextResult<()> {
        self.rope.replace(range, text)
    }

    fn is_char_boundary(&self, offset: TextOffset) -> bool {
        self.rope.is_char_boundary(offset)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::TextError;
    use crate::text::StringTextStore;

    /// G5: a snapshot is a pointer copy, not a deep copy. The clone shares the
    /// root until one side is edited.
    #[test]
    fn cloning_a_rope_shares_its_nodes() {
        let rope = Rope::from_text(&"a".repeat(100 * MAX_CHUNK));
        let copy = rope.clone();

        assert_eq!(copy, rope);
        assert_eq!(copy.leaf_count(), rope.leaf_count());

        let root = rope.root.as_ref().expect("a non-empty rope has a root");

        assert_eq!(Arc::strong_count(root), 2);
    }

    /// G5: editing a shared rope copies only the path to the changed leaf; the
    /// snapshot keeps the text it was taken from.
    #[test]
    fn editing_a_clone_leaves_the_snapshot_alone() {
        let mut live = Rope::from_text(&"a".repeat(10 * MAX_CHUNK));
        let snapshot = live.clone();
        let shared_root = live.root.clone().expect("a non-empty rope has a root");

        live.insert(TextOffset(0), "X").unwrap();

        assert_eq!(snapshot.text(), "a".repeat(10 * MAX_CHUNK));
        assert!(live.text().starts_with('X'));
        assert!(!Arc::ptr_eq(
            &shared_root,
            live.root.as_ref().expect("still non-empty")
        ));
        // The snapshot and the saved pointer still share the old root.
        assert_eq!(Arc::strong_count(&shared_root), 2);
    }

    /// A deterministic pseudo random number generator, so that a failure can
    /// be reproduced.
    fn next_random(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);

        *state >> 33
    }

    /// A random offset that is on a character boundary of `text`.
    fn random_boundary(text: &str, state: &mut u64) -> usize {
        let mut offset = (next_random(state) as usize) % (text.len() + 1);

        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }

        offset
    }

    /// A short random text, sometimes with multi-byte characters.
    fn random_text(state: &mut u64) -> String {
        let samples = ["a", "bc", "中", "文", "x", "hello", "你好"];

        samples[(next_random(state) as usize) % samples.len()].to_string()
    }

    #[test]
    fn an_empty_rope_has_no_text() {
        let rope = Rope::new();

        assert!(rope.is_empty());
        assert_eq!(rope.len(), 0);
        assert_eq!(rope.text(), "");
        assert_eq!(rope.leaf_count(), 0);
        assert_eq!(rope.depth(), 0);
    }

    #[test]
    fn a_rope_keeps_the_text_it_was_built_from() {
        let rope = Rope::from_text("Hello");

        assert_eq!(rope.text(), "Hello");
        assert_eq!(rope.len(), 5);
        assert_eq!(rope.leaf_count(), 1);
    }

    #[test]
    fn text_is_inserted_at_the_right_place() {
        let mut rope = Rope::from_text("Hllo");

        rope.insert(TextOffset(1), "e").unwrap();

        assert_eq!(rope.text(), "Hello");
    }

    #[test]
    fn text_is_appended_at_the_end() {
        let mut rope = Rope::from_text("Hello");

        rope.insert(TextOffset(5), " world").unwrap();

        assert_eq!(rope.text(), "Hello world");
    }

    #[test]
    fn a_range_is_deleted() {
        let mut rope = Rope::from_text("Hello world");

        rope.delete(TextRange::new(TextOffset(5), TextOffset(11)))
            .unwrap();

        assert_eq!(rope.text(), "Hello");
        assert_eq!(rope.len(), 5);
    }

    #[test]
    fn a_replacement_spanning_chunks_keeps_the_text() {
        let original = "a".repeat(8 * MAX_CHUNK);
        let replacement = "b".repeat(3 * MAX_CHUNK);
        let mut rope = Rope::from_text(&original);

        rope.replace(
            TextRange::new(TextOffset(MAX_CHUNK), TextOffset(7 * MAX_CHUNK)),
            &replacement,
        )
        .unwrap();

        let expected = format!(
            "{}{}{}",
            &original[..MAX_CHUNK],
            replacement,
            &original[7 * MAX_CHUNK..]
        );

        assert_eq!(rope.text(), expected);
        assert_eq!(rope.len(), expected.len());
        assert!(rope.longest_leaf() <= MAX_CHUNK);
        assert!(rope.depth() <= 8, "depth was {}", rope.depth());
    }

    fn assert_branching(node: &Node) {
        match node {
            Node::Leaf { .. } => {}
            Node::Internal { children, .. } => {
                assert!(
                    children.len() <= MAX_BRANCHING,
                    "internal node has {} children",
                    children.len()
                );

                for child in children {
                    assert_branching(child);
                }
            }
        }
    }

    /// P1-1: replacing a small document with a large text must not collapse
    /// the tree into one wide root. The replacement is inserted chunk by
    /// chunk, so the tree stays logarithmic.
    #[test]
    fn replacing_a_small_document_with_large_text_keeps_the_tree_bounded() {
        let mut rope = Rope::from_text("abc");
        let replacement = "x".repeat(1024 * MAX_CHUNK);

        rope.replace(TextRange::new(TextOffset(1), TextOffset(2)), &replacement)
            .unwrap();

        assert_eq!(rope.len(), 1 + replacement.len() + 1);
        assert!(rope.depth() > 2, "depth was {}", rope.depth());

        if let Some(root) = &rope.root {
            assert_branching(root);
        }
    }

    #[test]
    fn replace_rejects_a_range_that_cuts_a_character() {
        let mut rope = Rope::from_text("你好世界");

        assert_eq!(
            rope.replace(TextRange::new(TextOffset(1), TextOffset(4)), "X"),
            Err(TextError::NotCharBoundary { offset: 1 })
        );
        assert_eq!(rope.text(), "你好世界");
    }

    #[test]
    fn deleting_everything_leaves_an_empty_rope() {
        let mut rope = Rope::from_text("Hello");

        rope.delete(TextRange::new(TextOffset(0), TextOffset(5)))
            .unwrap();

        assert!(rope.is_empty());
        assert_eq!(rope.text(), "");
        assert_eq!(rope.leaf_count(), 0);
    }

    #[test]
    fn a_range_of_the_text_is_read_without_the_rest() {
        let rope = Rope::from_text("Hello world");

        assert_eq!(
            rope.text_in(TextRange::new(TextOffset(0), TextOffset(5)))
                .unwrap(),
            "Hello"
        );
        assert_eq!(
            rope.text_in(TextRange::new(TextOffset(6), TextOffset(11)))
                .unwrap(),
            "world"
        );
        assert_eq!(
            rope.text_in(TextRange::new(TextOffset(3), TextOffset(3)))
                .unwrap(),
            ""
        );
    }

    #[test]
    fn character_boundaries_follow_the_utf8_layout() {
        let rope = Rope::from_text("你好");

        assert!(rope.is_char_boundary(TextOffset(0)));
        assert!(rope.is_char_boundary(TextOffset(3)));
        assert!(rope.is_char_boundary(TextOffset(6)));
        assert!(!rope.is_char_boundary(TextOffset(1)));
        assert!(!rope.is_char_boundary(TextOffset(2)));
        assert!(!rope.is_char_boundary(TextOffset(7)));
    }

    /// The boundary check has to work on a tree with more than one level.
    #[test]
    fn boundaries_are_found_in_a_tree_with_several_levels() {
        let rope = Rope::from_text(&"a".repeat(64 * MAX_CHUNK));

        assert!(rope.depth() > 2, "the tree should have several levels");

        // Every chunk edge is a character boundary, and in ASCII text every
        // other offset is one too.
        for chunk in 0..64 {
            let edge = chunk * MAX_CHUNK;

            assert!(rope.is_char_boundary(TextOffset(edge)));
            assert!(rope.is_char_boundary(TextOffset(edge + MAX_CHUNK)));
        }

        assert!(rope.is_char_boundary(TextOffset(MAX_CHUNK + 1)));
        assert!(rope.is_char_boundary(TextOffset(32 * MAX_CHUNK)));
        assert!(rope.is_char_boundary(TextOffset(64 * MAX_CHUNK)));
    }

    /// The same, with multi-byte characters: the bytes inside a character are
    /// not boundaries, wherever the character sits in the tree.
    #[test]
    fn boundaries_of_multi_byte_text_are_found_in_a_large_tree() {
        // "中" is three bytes, so the chunk edges do not fall on character
        // boundaries.
        let rope = Rope::from_text(&"中".repeat(40 * MAX_CHUNK));

        assert!(rope.depth() > 2, "the tree should have several levels");

        let middle = rope.len() / 2;

        assert!(rope.is_char_boundary(TextOffset(0)));
        assert!(rope.is_char_boundary(TextOffset(middle / 3 * 3)));
        assert!(rope.is_char_boundary(TextOffset(middle)));
        assert!(rope.is_char_boundary(TextOffset(rope.len())));

        assert!(!rope.is_char_boundary(TextOffset(1)));
        assert!(!rope.is_char_boundary(TextOffset(middle + 1)));
        assert!(!rope.is_char_boundary(TextOffset(middle + 2)));
    }
    #[test]
    fn a_large_text_is_stored_in_chunks() {
        let mut rope = Rope::new();
        let text = "a".repeat(10_000);

        rope.insert(TextOffset(0), &text).unwrap();

        assert_eq!(rope.len(), 10_000);
        assert_eq!(rope.text().len(), 10_000);
        assert!(rope.leaf_count() > 1);
        assert!(rope.longest_leaf() <= MAX_CHUNK);
    }

    /// G9: the old cut used the previous character boundary and made ASCII
    /// leaves one byte short, so 4 KiB needed five leaves and a 1-byte tail.
    #[test]
    fn ascii_chunks_use_the_full_limit() {
        let rope = Rope::from_text(&"a".repeat(4 * MAX_CHUNK));

        assert_eq!(rope.leaf_count(), 4);
        assert_eq!(rope.longest_leaf(), MAX_CHUNK);
    }

    /// The cut is pulled back to a character boundary, so a 3-byte character
    /// cannot push a leaf past the limit (P1-6).
    #[test]
    fn multibyte_chunks_never_exceed_the_limit() {
        let rope = Rope::from_text(&"中".repeat(2 * MAX_CHUNK));

        assert_eq!(rope.len(), 6 * MAX_CHUNK);
        assert!(
            rope.longest_leaf() <= MAX_CHUNK,
            "longest leaf was {}",
            rope.longest_leaf()
        );
    }

    #[test]
    fn a_chunk_never_grows_beyond_the_limit() {
        let mut rope = Rope::from_text(&"a".repeat(MAX_CHUNK - 10));

        for _ in 0..50 {
            rope.insert(TextOffset(0), &"b".repeat(100)).unwrap();
        }

        assert!(rope.longest_leaf() <= MAX_CHUNK);
    }

    #[test]
    fn the_tree_stays_shallow_while_it_grows() {
        let mut rope = Rope::new();

        for index in 0..2_000 {
            rope.insert(TextOffset(0), &index.to_string()).unwrap();
        }

        // A tree over 2000 chunks with a branching factor of 8 needs about
        // four levels; it must not degenerate into a list.
        assert!(rope.depth() <= 8, "depth was {}", rope.depth());
    }

    #[test]
    fn splitting_cuts_the_text_in_two() {
        let rope = Rope::from_text("Hello world");

        let (left, right) = rope.split_at(TextOffset(5)).unwrap();

        assert_eq!(left.text(), "Hello");
        assert_eq!(right.text(), " world");
        assert_eq!(left.len() + right.len(), rope.len());
    }

    #[test]
    fn splitting_at_the_start_or_the_end() {
        let rope = Rope::from_text("Hello");

        let (left, right) = rope.split_at(TextOffset(0)).unwrap();
        assert_eq!(left.text(), "");
        assert_eq!(right.text(), "Hello");

        let (left, right) = rope.split_at(TextOffset(5)).unwrap();
        assert_eq!(left.text(), "Hello");
        assert_eq!(right.text(), "");
    }

    #[test]
    fn concatenating_appends_the_text() {
        let left = Rope::from_text("Hello ");
        let right = Rope::from_text("world");

        let joined = left.concat(&right);

        assert_eq!(joined.text(), "Hello world");
        assert_eq!(joined.len(), 11);
    }

    /// The rope has to behave like the string backend: it is only useful as a
    /// drop-in replacement.
    #[test]
    fn the_rope_behaves_like_the_string_backend() {
        let mut state = 0x5eed_1234_u64;
        let mut rope = Rope::new();
        let mut mirror = String::new();

        for _ in 0..500 {
            if mirror.is_empty() || next_random(&mut state).is_multiple_of(3) {
                let offset = random_boundary(&mirror, &mut state);
                let text = random_text(&mut state);

                rope.insert(TextOffset(offset), &text).unwrap();
                mirror.insert_str(offset, &text);
            } else {
                let first = random_boundary(&mirror, &mut state);
                let second = random_boundary(&mirror, &mut state);
                let (start, end) = if first <= second {
                    (first, second)
                } else {
                    (second, first)
                };

                rope.delete(TextRange::new(TextOffset(start), TextOffset(end)))
                    .unwrap();
                mirror.replace_range(start..end, "");
            }

            assert_eq!(rope.text(), mirror);
            assert_eq!(rope.len(), mirror.len());
        }
    }

    #[test]
    fn the_store_reads_and_writes_the_text() {
        let mut store = RopeTextStore::from_text("Hello");

        store.insert(TextOffset(5), " world").unwrap();

        assert_eq!(store.text(), "Hello world");
        assert_eq!(store.len(), 11);
        assert_eq!(
            store
                .text_in(TextRange::new(TextOffset(0), TextOffset(5)))
                .unwrap(),
            "Hello"
        );
    }

    #[test]
    fn the_store_reports_invalid_positions() {
        let mut store = RopeTextStore::from_text("你好");

        assert_eq!(
            store.insert(TextOffset(1), "x"),
            Err(TextError::NotCharBoundary { offset: 1 })
        );
        assert_eq!(
            store.insert(TextOffset(99), "x"),
            Err(TextError::OffsetOutOfRange { offset: 99, len: 6 })
        );
        assert_eq!(store.text(), "你好");
    }

    #[test]
    fn both_backends_answer_the_same_questions() {
        let mut string_store = StringTextStore::new();
        let mut rope_store = RopeTextStore::new();

        for store in [
            &mut string_store as &mut dyn TextStore,
            &mut rope_store as &mut dyn TextStore,
        ] {
            store.insert(TextOffset(0), "Hello").unwrap();
            store.insert(TextOffset(5), " 世界").unwrap();
        }

        assert_eq!(string_store.text(), rope_store.text());
        assert_eq!(string_store.len(), rope_store.len());
        assert_eq!(
            string_store
                .text_in(TextRange::new(TextOffset(0), TextOffset(5)))
                .unwrap(),
            rope_store
                .text_in(TextRange::new(TextOffset(0), TextOffset(5)))
                .unwrap()
        );
    }

    // -- invalid input ----------------------------------------------------
    //
    // `Rope` is a public type, so a host can call it without going through
    // `Document`. Every positional method has to answer with a `TextError`
    // instead of slicing a `String` in the middle of a character.

    #[test]
    fn insert_rejects_an_offset_inside_a_character() {
        let mut rope = Rope::from_text("你好");

        assert_eq!(
            rope.insert(TextOffset(1), "x"),
            Err(TextError::NotCharBoundary { offset: 1 })
        );
        assert_eq!(rope.text(), "你好");
        assert_eq!(rope.len(), 6);
    }

    #[test]
    fn insert_rejects_an_offset_past_the_end() {
        let mut rope = Rope::from_text("Hello");

        assert_eq!(
            rope.insert(TextOffset(99), "x"),
            Err(TextError::OffsetOutOfRange { offset: 99, len: 5 })
        );
        assert_eq!(rope.text(), "Hello");
    }

    #[test]
    fn insert_into_an_empty_rope_rejects_every_offset_but_zero() {
        let mut rope = Rope::new();

        assert_eq!(
            rope.insert(TextOffset(1), "x"),
            Err(TextError::OffsetOutOfRange { offset: 1, len: 0 })
        );
        assert!(rope.is_empty());

        rope.insert(TextOffset(0), "x").unwrap();
        assert_eq!(rope.text(), "x");
    }

    #[test]
    fn delete_rejects_a_range_that_cuts_a_character() {
        let mut rope = Rope::from_text("你好");

        assert_eq!(
            rope.delete(TextRange::new(TextOffset(1), TextOffset(2))),
            Err(TextError::NotCharBoundary { offset: 1 })
        );
        assert_eq!(rope.text(), "你好");
    }

    #[test]
    fn delete_rejects_an_inverted_or_out_of_range_range() {
        let mut rope = Rope::from_text("Hello");

        assert_eq!(
            rope.delete(TextRange::new(TextOffset(3), TextOffset(1))),
            Err(TextError::InvalidRange { start: 3, end: 1 })
        );
        assert_eq!(
            rope.delete(TextRange::new(TextOffset(0), TextOffset(99))),
            Err(TextError::OffsetOutOfRange { offset: 99, len: 5 })
        );
        assert_eq!(rope.text(), "Hello");
    }

    #[test]
    fn split_at_rejects_an_offset_inside_a_character() {
        let rope = Rope::from_text("你好");

        assert_eq!(
            rope.split_at(TextOffset(1)),
            Err(TextError::NotCharBoundary { offset: 1 })
        );
        assert_eq!(
            rope.split_at(TextOffset(99)),
            Err(TextError::OffsetOutOfRange { offset: 99, len: 6 })
        );
    }

    #[test]
    fn for_each_in_visits_the_chunks_of_the_range() {
        let rope = Rope::from_text(&"a".repeat(4 * MAX_CHUNK + 10));
        let mut pieces = 0;
        let mut text = String::new();

        let start = MAX_CHUNK / 2;
        let end = 4 * MAX_CHUNK + 10;

        rope.for_each_in(
            TextRange::new(TextOffset(start), TextOffset(end)),
            &mut |piece| {
                pieces += 1;
                text.push_str(piece);

                ControlFlow::Continue(())
            },
        )
        .unwrap();

        // The range spans five chunks, so it is visited in several pieces and
        // never materialised as one string inside the rope.
        assert!(pieces >= 4, "pieces: {pieces}");
        assert_eq!(text.len(), end - start);
        assert_eq!(
            text,
            rope.text_in(TextRange::new(TextOffset(start), TextOffset(end)))
                .unwrap()
        );
    }

    #[test]
    fn for_each_in_rejects_an_invalid_range() {
        let rope = Rope::from_text("你好");
        let mut visited = 0;

        assert_eq!(
            rope.for_each_in(TextRange::new(TextOffset(0), TextOffset(1)), &mut |_| {
                visited += 1;

                ControlFlow::Continue(())
            }),
            Err(TextError::NotCharBoundary { offset: 1 })
        );
        assert_eq!(visited, 0);
    }

    /// A search does not need the rest of the range once it has a hit
    /// (ADR-0012 decision 5).
    #[test]
    fn for_each_in_stops_at_the_first_break() {
        let rope = Rope::from_text(&"a".repeat(8 * MAX_CHUNK));
        let mut pieces = 0;

        let outcome = rope.for_each_in(
            TextRange::new(TextOffset(0), TextOffset(8 * MAX_CHUNK)),
            &mut |_| {
                pieces += 1;

                ControlFlow::Break(())
            },
        );

        // A stop is not an error, and it costs exactly one chunk.
        assert_eq!(outcome, Ok(()));
        assert_eq!(pieces, 1);
    }

    #[test]
    fn for_each_in_walks_the_whole_range_without_a_break() {
        let rope = Rope::from_text(&"a".repeat(8 * MAX_CHUNK));
        let mut pieces = 0;

        rope.for_each_in(
            TextRange::new(TextOffset(0), TextOffset(8 * MAX_CHUNK)),
            &mut |_| {
                pieces += 1;

                ControlFlow::Continue(())
            },
        )
        .unwrap();

        assert!(pieces >= 8, "pieces: {pieces}");
    }

    // -- equality ---------------------------------------------------------

    /// Same text, different chunk layout: equal. The layout is a storage
    /// detail (ADR-0012 decision 7).
    ///
    /// Inserting at the front leaves a trail of one-byte chunks behind, which
    /// is exactly the layout this test needs: same characters, a different
    /// tree.
    #[test]
    fn equality_ignores_the_chunk_layout() {
        let mut spread = Rope::new();

        for _ in 0..1100 {
            spread.insert(TextOffset(0), "a").unwrap();
        }

        let packed = Rope::from_text(&"a".repeat(1100));

        assert_eq!(spread.text(), packed.text());
        assert_ne!(spread.leaf_count(), packed.leaf_count());
        assert_eq!(spread, packed);
    }

    /// The lockstep walk compares bytes across chunk boundaries, with no
    /// intermediate string on either side (W12).
    #[test]
    fn lockstep_equality_handles_different_chunk_boundaries() {
        let mut spread = Rope::new();
        for _ in 0..1100 {
            spread.insert(TextOffset(0), "a").unwrap();
        }
        let packed = Rope::from_text(&"a".repeat(1100));
        assert!(spread.text_eq(&packed));

        // Multi-byte characters cross chunk edges here; the comparison must
        // stay byte-exact without slicing a character in half.
        let mut unicode_spread = Rope::new();
        for _ in 0..400 {
            unicode_spread.insert(TextOffset(0), "中").unwrap();
        }
        let unicode_packed = Rope::from_text(&"中".repeat(400));
        assert!(unicode_spread.text_eq(&unicode_packed));
        assert!(!unicode_spread.text_eq(&packed));

        let split = Rope::from_text("abc");
        let joined = Rope::from_text("ab").concat(&Rope::from_text("c"));
        assert!(split.text_eq(&joined));
    }

    #[test]
    fn different_text_is_not_equal() {
        assert_ne!(Rope::from_text("abc"), Rope::from_text("abd"));
        assert_ne!(Rope::from_text("abc"), Rope::from_text("ab"));
    }

    #[test]
    fn text_in_rejects_a_range_that_cuts_a_character() {
        let rope = Rope::from_text("你好");

        assert_eq!(
            rope.text_in(TextRange::new(TextOffset(0), TextOffset(1))),
            Err(TextError::NotCharBoundary { offset: 1 })
        );
        assert_eq!(
            rope.text_in(TextRange::new(TextOffset(4), TextOffset(2))),
            Err(TextError::InvalidRange { start: 4, end: 2 })
        );
    }

    /// No sequence of raw offsets may take the process down: every method
    /// either succeeds or reports an error, and the rope stays consistent.
    #[test]
    fn no_offset_can_make_the_rope_panic() {
        let text = "a中b文c";
        let len = text.len();

        for start in 0..=len + 2 {
            for end in 0..=len + 2 {
                let range = TextRange::new(TextOffset(start), TextOffset(end));
                let mut rope = Rope::from_text(text);

                // Every call may fail; none of them may panic.
                let _ = rope.insert(TextOffset(start), "x");
                let _ = rope.delete(range);
                let _ = rope.split_at(TextOffset(start));
                let _ = rope.text_in(range);

                // Whatever the four calls decided, the rope is still usable
                // and still describes exactly the text it reports.
                assert_eq!(rope.len(), rope.text().len());
                assert!(
                    rope.text_in(TextRange::new(TextOffset(0), TextOffset(rope.len())))
                        .is_ok()
                );
            }
        }
    }

    /// G10: deleting most of every chunk used to leave 64 one-byte leaves and
    /// seven levels to hold 64 bytes. Coalescing has to restore a shape that
    /// matches the surviving text.
    #[test]
    fn poking_holes_does_not_leave_one_byte_per_leaf() {
        let mut rope = Rope::from_text(&"a".repeat(64 * MAX_CHUNK));

        for index in (0..64).rev() {
            let start = index * MAX_CHUNK;

            rope.delete(TextRange::new(
                TextOffset(start),
                TextOffset(start + MAX_CHUNK - 1),
            ))
            .unwrap();
        }

        assert_eq!(rope.len(), 64);
        assert_eq!(rope.text(), "a".repeat(64));
        assert!(rope.leaf_count() <= 2, "leaves: {}", rope.leaf_count());
        assert!(rope.depth() <= 2, "depth: {}", rope.depth());
    }

    /// The header no longer promises equal leaf depths: collapsing a branch
    /// with one child leaves that subtree shallower than its siblings.
    #[test]
    fn a_collapsed_branch_can_be_shallower_than_its_siblings() {
        fn leaf_depths(node: &Node, depth: usize, out: &mut Vec<usize>) {
            match node {
                Node::Leaf { .. } => out.push(depth),
                Node::Internal { children, .. } => {
                    for child in children {
                        leaf_depths(child, depth + 1, out);
                    }
                }
            }
        }

        let mut rope = Rope::from_text(&"a".repeat(64 * MAX_CHUNK));
        let loaded_depth = rope.depth();

        // Leave one leaf in the left half while the right half keeps its full
        // depth, so one branch has to collapse and the other does not.
        rope.delete(TextRange::new(
            TextOffset(MAX_CHUNK),
            TextOffset(32 * MAX_CHUNK),
        ))
        .unwrap();

        assert_eq!(rope.len(), 33 * MAX_CHUNK);
        assert!(rope.depth() <= loaded_depth, "depth was {}", rope.depth());

        let mut depths = Vec::new();
        if let Some(root) = &rope.root {
            leaf_depths(root, 0, &mut depths);
        }

        assert!(
            depths.windows(2).any(|pair| pair[0] != pair[1]),
            "expected leaves at different depths, got {depths:?}"
        );
    }

    /// A delete has to keep the tree tight: a node left with one child is
    /// collapsed instead of leaving an empty level behind.
    #[test]
    fn a_large_delete_does_not_leave_empty_levels() {
        let mut rope = Rope::from_text(&"a".repeat(64 * MAX_CHUNK));

        let before = rope.depth();

        // Remove everything except the first chunk, then check the text and
        // the shape of what is left.
        rope.delete(TextRange::new(
            TextOffset(MAX_CHUNK),
            TextOffset(rope.len()),
        ))
        .unwrap();

        assert_eq!(rope.len(), MAX_CHUNK);
        assert_eq!(rope.text(), "a".repeat(MAX_CHUNK));
        assert!(
            rope.depth() <= before,
            "depth grew from {before} to {}",
            rope.depth()
        );
        assert!(rope.leaf_count() <= 2, "leaves: {}", rope.leaf_count());
    }

    /// The same, from the middle: the tree must stay usable and correct.
    #[test]
    fn deleting_a_hole_in_the_middle_keeps_the_tree_correct() {
        let mut rope = Rope::from_text(&"a".repeat(32 * MAX_CHUNK));
        let mut mirror = "a".repeat(32 * MAX_CHUNK);

        for _ in 0..8 {
            let middle = rope.len() / 2;
            let start = middle - MAX_CHUNK;
            let end = middle + MAX_CHUNK;

            rope.delete(TextRange::new(TextOffset(start), TextOffset(end)))
                .unwrap();
            mirror.replace_range(start..end, "");

            assert_eq!(rope.text(), mirror);
            assert_eq!(rope.len(), mirror.len());
        }

        assert!(rope.depth() <= 6, "depth was {}", rope.depth());
    }
}
