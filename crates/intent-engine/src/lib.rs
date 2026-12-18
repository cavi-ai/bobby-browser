mod code_entry;
mod compiler;
mod corpus;
mod corpus_line;
#[doc(hidden)]
pub use corpus_line::CorpusLine;
mod engine;
pub mod frame;
mod http_vision;
mod stuck;
mod verify;
mod vision;

pub use compiler::{compile_intent, CompileError, ExtractFieldPlan, IntentPlan};
pub use corpus::{
    same_selector_label, sanitize_corpus_action, sanitize_corpus_label, sanitize_corpus_model,
    sanitize_corpus_url, selector_label, selector_target_exclusion, CorpusCandidate, CorpusHealth,
    CorpusRecord, ResolvedElement, VisionCorpus,
};
pub use engine::{
    follow_order, near_miss_order, submit_settlement, vision_gate_closed, IntentBrowser,
    IntentEngine, IntentOutcome, VisionContext, VISION_CAPABILITY_GATE_MESSAGE,
    VISION_SESSION_GATE_MESSAGE,
};
pub use http_vision::{
    HttpVisionAssist, StructuredExtractRequest, StructuredExtractor, VISION_TEXT_TIER_HEADER,
};
pub use stuck::{never_escalates, StuckKind};
pub use verify::{
    compatible, execution_record, same_phone_number, summarize_target, verify_fill,
    TYPED_VALUE_VERIFIED,
};
pub use vision::{
    collect_vision_training_data, compile_vision_packet, instrument_vision_assist, proposal_sha256,
    text_tier_answers, validate_backend_result, CachedProposal, CachedProposalAction,
    ProposalGeneration, ProposalLookup, ScreenControl, VisionAction, VisionAssist,
    VisionBackendResult, VisionContextBudget, VisionImageRegion, VisionPacketError,
    VisionPacketInput, VisionPromptCandidate, VisionPromptContext, VisionProposal,
    VisionProposeRequest, VisionTaskPacket, MAX_CACHED_PROPOSALS, VISION_CONFIDENCE_FLOOR,
};
