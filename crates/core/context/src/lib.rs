//! Pluggable context orchestration, curation seams, and auditable provenance.
//!
//! Specific context representations (such as graph-based curation vs. linear
//! slicing) sit behind [`ContextCurator`] and [`ContextAssembler`] so strategies
//! can evolve experimentally without breaking runtime invariants.

#![forbid(unsafe_code)]

mod assembler;
mod curator;

pub use assembler::AssembledContext;
pub use assembler::ContextAssembler;
pub use assembler::ContextAssemblyOptions;
pub use assembler::LinearContextAssembler;
pub use curator::AcceptEligibleCurator;
pub use curator::ContextCurator;
pub use curator::ContextError;
pub use curator::ContextItemSource;
pub use curator::ContextSelectionRecord;
pub use curator::CurationDirective;
