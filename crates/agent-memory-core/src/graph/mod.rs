//! Workspace-local graph construction and bounded retrieval.

mod chains;
mod index;
mod pack;
pub(crate) mod publication;
mod view;

pub(crate) use chains::trace_ranked;
pub use chains::trace_roots;
pub use chains::{
    Chain, Definition, Hop, constant_declaration, evidence_definitions, evidence_dependencies,
    proof_sites, supported_hop, trace,
};
pub use index::{
    ChunkLinks, IndexStage, index, index_with_progress, index_with_protocols,
    index_with_ready_chunks, project_history,
};
pub use pack::{
    EvidencePage, EvidenceSource, Excerpt, PackCursorError, PackOptions, evidence_pack,
    evidence_pack_prioritized, evidence_pack_with, evidence_scope, excerpt_candidates, pack_refs,
    render_excerpt,
};
pub(crate) use pack::{code_path, comment_line};
pub use publication::GraphDelta;
pub(crate) use view::{Neighborhoods, related_cached};
pub use view::{Related, ShowLinks, evidence_windows, related, show_links, stats};
