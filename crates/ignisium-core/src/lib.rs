//! Ignisium core: a platform independent text editing component.
//!
//! Everything a host application needs is re-exported at the crate root; the
//! internal module layout is not part of the public API.

mod document;
mod edit;
mod error;
mod line_index;
mod metadata;
mod offset_map;
mod revision;
mod selection;
mod text;

pub use document::Document;
pub use edit::{AppliedEdits, EditBatch, EditProblem, TextEdit};
pub use error::{TextError, TextResult};
pub use line_index::{LineIndex, LineNumber};
pub use metadata::DocumentMetadata;
pub use offset_map::OffsetMap;
pub use revision::RevisionId;
pub use selection::{Cursor, Direction, MultiSelection, Selection};
pub use text::{Rope, RopeTextStore, StringTextStore, TextOffset, TextRange, TextStore};
