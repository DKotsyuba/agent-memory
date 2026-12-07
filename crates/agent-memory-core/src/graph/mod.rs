//! Workspace-local graph construction and bounded retrieval.

mod index;
mod view;

pub use index::{ChunkLinks, index};
pub use view::{Related, ShowLinks, evidence_windows, related, show_links, stats};
