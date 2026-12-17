//! Pluggable context orchestration, curation seams, and auditable provenance.
//!
//! Specific context representations (such as graph-based curation vs. linear
//! slicing) sit behind [`ContextCurator`] and [`ContextAssembler`] so strategies
//! can evolve experimentally without breaking runtime invariants.

#![forbid(unsafe_code)]

mod assembler;
mod compaction;
mod curator;
mod instructions;

pub use assembler::AssembledContext;
pub use assembler::ContextAssembler;
pub use assembler::ContextAssemblyOptions;
pub use assembler::LinearContextAssembler;
pub use compaction::CompactionCandidate;
pub use compaction::CompactionOutput;
pub use compaction::CompactionPlan;
pub use compaction::ContextBudgetRequest;
pub use compaction::ContextBudgetSpec;
pub use compaction::ContextCompactor;
pub use compaction::DEFAULT_COMPACTION_TRIGGER_PERCENT;
pub use compaction::DEFAULT_KEEP_RECENT_MESSAGES;
pub use compaction::DEFAULT_MAX_SUMMARY_BYTES;
pub use compaction::DeterministicLocalCompactor;
pub use compaction::MIN_CONTEXT_WINDOW_TOKENS;
pub use compaction::estimate_message_tokens;
pub use compaction::estimate_messages_tokens;
pub use compaction::estimate_text_tokens;
pub use compaction::plan_compaction;
pub use curator::AcceptEligibleCurator;
pub use curator::ContextCurator;
pub use curator::ContextError;
pub use curator::ContextItemSource;
pub use curator::ContextSelectionRecord;
pub use curator::CurationDirective;
pub use hameo_session::InstructionSourceKind;
pub use instructions::EMPTY_SHA256_DIGEST;
pub use instructions::InstructionLoadContext;
pub use instructions::InstructionProvider;
pub use instructions::LoadedInstruction;
pub use instructions::StaticInstructionProvider;
pub use instructions::diff_instructions_against_events;
