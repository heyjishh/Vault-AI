//! Citator V2 engine: deterministic appellate-chain resolution for Indian law.
//!
//! What it does, in one paragraph: given judgments, treatment edges, and the
//! citations of an Ask, it resolves every citation's status, builds each
//! authority's appellate chain, picks the authority the answer's conclusion
//! must follow, ranks citations live-law-first, and renders treatment notes.
//! It never drops a citation unless the caller explicitly opted into
//! `good_law_only`, and it never asserts a status without a cited passage.
//!
//! The conclusion policy (user directive, do not alter):
//! - NEVER drop any citation by default.
//! - Within one case's chain, the conclusion follows the LATEST judgment,
//!   whatever the forum (AAR -> AAAR -> HC -> SC, District -> HC -> SC, ...).
//! - Across different cases on the same proposition, the HIGHEST binding
//!   forum within the applicable jurisdiction governs. An older Supreme Court
//!   ruling still binds over a newer High Court ruling.
//! - Persuasive authorities (foreign judgments, ICJ, SIAC/ICC awards) NEVER
//!   govern: marked persuasive, excluded from governing selection, still shown.
//! - AAR/AAAR rulings bind only their own applicant.
//! - An SLP dismissed without reasons is NOT affirmance on the merits.
//!
//! The engine is deterministic and dependency-free: no LLM calls, no network,
//! no embeddings. Forum ladders are data tables in [`ladders`]; adding a
//! domain means adding a table row, not touching resolution logic.

pub mod chain;
pub mod index;
pub mod conclude;
pub mod detect;
pub mod ladders;
pub mod normalize;
pub mod types;

pub use chain::{applicable_to_state, build_chain, resolve_target, status_of};
pub use conclude::{resolve_ask, treatment_note};
pub use detect::{detect_all, detect_reversals, detect_slp, detect_treatments};
pub use types::{
    AskInput, AskOutput, BindingScope, ChainStep, CitedAuthority, Domain, EdgeTarget, Forum,
    GoverningAuthority, GoverningBasis, Judgment, SimpleDate, TreatmentEdge, TreatmentKind,
    TreatmentStatus,
};
