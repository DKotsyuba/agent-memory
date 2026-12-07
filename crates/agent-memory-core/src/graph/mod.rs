//! Workspace-local graph construction and bounded retrieval.

mod chains;
mod index;
mod pack;
pub(crate) mod publication;
mod view;

pub(crate) use chains::trace_ranked;
pub use chains::{Chain, Hop, trace};
pub use index::{
    ChunkLinks, index, index_with_protocols, index_with_ready_chunks, project_history,
};
pub use pack::{EvidencePage, EvidenceSource, evidence_pack, pack_refs};
pub use publication::GraphDelta;
pub(crate) use view::{Neighborhoods, related_cached};
pub use view::{Related, ShowLinks, evidence_windows, related, show_links, stats};
