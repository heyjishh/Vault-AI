//! Core types for the citator V2 engine.
//!
//! Everything here is plain data. The engine is deterministic: no LLM calls,
//! no network, no embeddings. Dates are a small value type so the crate has
//! zero external dependencies.

use std::cmp::Ordering;

/// A calendar date. Only what chain ordering needs: total order + parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SimpleDate {
    pub year: u32,
    pub month: u32,
    pub day: u32,
}

impl SimpleDate {
    pub fn new(year: u32, month: u32, day: u32) -> Self {
        SimpleDate { year, month, day }
    }
}

impl PartialOrd for SimpleDate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SimpleDate {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.year, self.month, self.day).cmp(&(other.year, other.month, other.day))
    }
}

/// A forum (court, tribunal, commission, authority) that can decide a matter.
///
/// Forums are a closed vocabulary; the *ordering* between them lives in the
/// ladder tables (`ladders` module), not in this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Forum {
    /// District court (civil) / District Judge.
    DistrictCourt,
    /// Judicial Magistrate / Metropolitan Magistrate.
    Magistrate,
    /// Court of Session.
    SessionsCourt,
    /// A state High Court.
    HighCourt,
    /// Supreme Court of India.
    SupremeCourt,
    /// Income Tax Appellate Tribunal.
    Itat,
    /// Authority for Advance Ruling (tax / GST).
    Aar,
    /// Appellate Authority for Advance Ruling.
    Aaar,
    /// National Company Law Tribunal.
    Nclt,
    /// National Company Law Appellate Tribunal.
    Nclat,
    /// Competition Commission of India.
    Cci,
    /// Securities Appellate Tribunal.
    Sat,
    /// District Consumer Disputes Redressal Commission.
    DistrictCommission,
    /// State Consumer Disputes Redressal Commission.
    StateCommission,
    /// National Consumer Disputes Redressal Commission.
    Ncdrc,
    /// Central Administrative Tribunal.
    Cat,
    /// National Green Tribunal.
    Ngt,
    /// A foreign court (any jurisdiction outside India).
    ForeignCourt,
    /// An international court or tribunal (e.g. ICJ).
    InternationalCourt,
    /// An arbitral tribunal (e.g. SIAC, ICC).
    ArbitralTribunal,
    /// Forum not identified.
    Unknown,
}

impl Forum {
    /// True for forums whose decisions are persuasive only in India: they can
    /// never bind an Indian court and never govern a conclusion.
    pub fn is_persuasive(self) -> bool {
        matches!(
            self,
            Forum::ForeignCourt | Forum::InternationalCourt | Forum::ArbitralTribunal
        )
    }

    /// True for AAR / AAAR, whose rulings bind only the applicant and the tax
    /// authorities for that case — never other taxpayers.
    pub fn is_applicant_only(self) -> bool {
        matches!(self, Forum::Aar | Forum::Aaar)
    }

    /// True for the Supreme Court, the only all-India forum.
    pub fn is_national(self) -> bool {
        matches!(self, Forum::SupremeCourt)
    }

    pub fn display(self) -> &'static str {
        match self {
            Forum::DistrictCourt => "District Court",
            Forum::Magistrate => "Magistrate",
            Forum::SessionsCourt => "Sessions Court",
            Forum::HighCourt => "High Court",
            Forum::SupremeCourt => "Supreme Court",
            Forum::Itat => "ITAT",
            Forum::Aar => "AAR",
            Forum::Aaar => "AAAR",
            Forum::Nclt => "NCLT",
            Forum::Nclat => "NCLAT",
            Forum::Cci => "CCI",
            Forum::Sat => "SAT",
            Forum::DistrictCommission => "District Commission",
            Forum::StateCommission => "State Commission",
            Forum::Ncdrc => "NCDRC",
            Forum::Cat => "CAT",
            Forum::Ngt => "NGT",
            Forum::ForeignCourt => "Foreign Court",
            Forum::InternationalCourt => "International Court",
            Forum::ArbitralTribunal => "Arbitral Tribunal",
            Forum::Unknown => "Unknown forum",
        }
    }
}

/// A legal domain. Each domain maps to one or more ladders in the registry.
/// The engine never branches on domain; it looks the ladder up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Domain {
    /// General civil (incl. constitutional matters in civil courts).
    GeneralCivil,
    /// Criminal law.
    Criminal,
    /// Income tax / GST (tribunal track and advance-ruling track).
    Tax,
    /// Company law.
    Company,
    /// Competition law.
    Competition,
    /// Securities law.
    Securities,
    /// Consumer protection.
    Consumer,
    /// Service / labour matters.
    Service,
    /// Environmental law.
    Environment,
}

impl Domain {
    pub fn display(self) -> &'static str {
        match self {
            Domain::GeneralCivil => "general civil",
            Domain::Criminal => "criminal",
            Domain::Tax => "tax",
            Domain::Company => "company",
            Domain::Competition => "competition",
            Domain::Securities => "securities",
            Domain::Consumer => "consumer",
            Domain::Service => "service",
            Domain::Environment => "environment",
        }
    }
}

/// A judgment (or ruling / order / award) known to the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgment {
    /// Stable id (document id in the host system).
    pub id: String,
    /// Case name as written, e.g. "Smith v. Jones".
    pub case_name: String,
    /// Deciding forum.
    pub forum: Forum,
    /// State jurisdiction, e.g. "Maharashtra". None for national forums
    /// (Supreme Court) and for forums whose jurisdiction is not state-based.
    pub state: Option<String>,
    /// Statute jurisdiction, e.g. "IN" or a state Act identifier. State Acts
    /// and state amendments match within their state only.
    pub statute_jurisdiction: Option<String>,
    /// Date of decision. None when unknown (sorts before any known date).
    pub date: Option<SimpleDate>,
    /// Appeal number as recorded, e.g. "Civil Appeal No. 123 of 2024".
    /// Used to link an appellate judgment to the impugned judgment.
    pub appeal_no: Option<String>,
    /// CNR number as recorded. Used for impugned linkage.
    pub cnr: Option<String>,
    /// For AAR / AAAR rulings: the applicant the ruling binds.
    pub applicant: Option<String>,
}

impl Judgment {
    pub fn new(id: &str, case_name: &str, forum: Forum) -> Self {
        Judgment {
            id: id.to_string(),
            case_name: case_name.to_string(),
            forum,
            state: None,
            statute_jurisdiction: None,
            date: None,
            appeal_no: None,
            cnr: None,
            applicant: None,
        }
    }

    /// Binding scope of this judgment: national (SC), one state (HC and
    /// state forums), applicant-only (AAR/AAAR), or persuasive (foreign /
    /// international / arbitral).
    pub fn binding_scope(&self) -> BindingScope {
        if self.forum.is_persuasive() {
            BindingScope::Persuasive
        } else if self.forum.is_applicant_only() {
            BindingScope::ApplicantOnly
        } else if self.forum.is_national() {
            BindingScope::National
        } else {
            BindingScope::State(self.state.clone())
        }
    }
}

/// How far a judgment's authority reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingScope {
    /// Binds all courts in India (Supreme Court).
    National,
    /// Binds within one state (High Courts, state forums). The inner value is
    /// the state, or None when the state is unknown.
    State(Option<String>),
    /// Binds only the applicant and the tax authorities for that case (AAR/AAAR).
    ApplicantOnly,
    /// Persuasive only; never binds, never governs (foreign, international, arbitral).
    Persuasive,
}

/// How a later judgment treated an earlier authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreatmentKind {
    Overruled,
    /// Appellate reversal: appeal allowed / impugned judgment set aside /
    /// reversed / quashed. New in V2; V1 had no reversal kind.
    Reversed,
    Followed,
    Distinguished,
    Applied,
    Affirmed,
}

impl TreatmentKind {
    /// Precedence rank for status resolution (lower wins). Reversed and
    /// Overruled share the top tier: both mean the authority is dead law.
    pub fn precedence(self) -> u8 {
        match self {
            TreatmentKind::Overruled | TreatmentKind::Reversed => 0,
            TreatmentKind::Distinguished => 1,
            TreatmentKind::Affirmed => 2,
            TreatmentKind::Followed => 3,
            TreatmentKind::Applied => 4,
        }
    }

    pub fn display(self) -> &'static str {
        match self {
            TreatmentKind::Overruled => "overruled",
            TreatmentKind::Reversed => "reversed",
            TreatmentKind::Followed => "followed",
            TreatmentKind::Distinguished => "distinguished",
            TreatmentKind::Applied => "applied",
            TreatmentKind::Affirmed => "affirmed",
        }
    }
}

/// What an edge points at: a known judgment, or a case name not (yet) matched
/// to a judgment in the corpus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EdgeTarget {
    JudgmentId(String),
    CaseName(String),
}

/// One treatment fact: a source judgment treated a target authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreatmentEdge {
    /// The treated authority.
    pub target: EdgeTarget,
    pub kind: TreatmentKind,
    /// Source judgment id.
    pub source_doc_id: String,
    /// Source judgment title.
    pub source_title: String,
    /// The passage evidencing the treatment. A status is never asserted
    /// without a cited passage.
    pub passage: String,
    /// How the edge was linked (for appellate reversals): appeal number,
    /// CNR, party match, impugned date, or a name-near-verb pattern.
    pub linkage: Option<String>,
}

/// The status shown on a citation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreatmentStatus {
    Overruled,
    Reversed,
    Distinguished,
    GoodLaw,
    Followed,
    Applied,
    /// Persuasive only (foreign / international / arbitral authority).
    Persuasive,
    Unknown,
}

impl TreatmentStatus {
    /// Rank for rank-down ordering: live law first, dead law last.
    pub fn rank(self) -> u8 {
        match self {
            TreatmentStatus::GoodLaw
            | TreatmentStatus::Followed
            | TreatmentStatus::Applied
            | TreatmentStatus::Unknown => 0,
            TreatmentStatus::Distinguished => 1,
            TreatmentStatus::Persuasive => 2,
            TreatmentStatus::Overruled | TreatmentStatus::Reversed => 3,
        }
    }

    pub fn is_dead(self) -> bool {
        matches!(self, TreatmentStatus::Overruled | TreatmentStatus::Reversed)
    }

    pub fn display(self) -> &'static str {
        match self {
            TreatmentStatus::Overruled => "overruled",
            TreatmentStatus::Reversed => "reversed",
            TreatmentStatus::Distinguished => "distinguished",
            TreatmentStatus::GoodLaw => "good law",
            TreatmentStatus::Followed => "followed",
            TreatmentStatus::Applied => "applied",
            TreatmentStatus::Persuasive => "persuasive",
            TreatmentStatus::Unknown => "unknown",
        }
    }
}

impl From<TreatmentKind> for TreatmentStatus {
    fn from(kind: TreatmentKind) -> Self {
        match kind {
            TreatmentKind::Overruled => TreatmentStatus::Overruled,
            TreatmentKind::Reversed => TreatmentStatus::Reversed,
            TreatmentKind::Followed => TreatmentStatus::Followed,
            TreatmentKind::Distinguished => TreatmentStatus::Distinguished,
            TreatmentKind::Applied => TreatmentStatus::Applied,
            TreatmentKind::Affirmed => TreatmentStatus::GoodLaw,
        }
    }
}

/// One step in an appellate chain, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainStep {
    pub judgment_id: String,
    pub title: String,
    pub forum: Forum,
    pub date: Option<SimpleDate>,
    /// How this step treated the previous step (None for the chain head).
    pub treatment_from_previous: Option<TreatmentKind>,
}

/// A citation as it will be shown: judgment + resolved status + chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CitedAuthority {
    pub judgment: Judgment,
    pub status: TreatmentStatus,
    /// Evidence passage for the status (None for Unknown / Persuasive).
    pub evidence: Option<TreatmentEdge>,
    /// Full appellate chain this authority belongs to, oldest first.
    /// Empty when the authority is not part of any chain.
    pub chain: Vec<ChainStep>,
}

/// Why a governing authority governs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoverningBasis {
    /// Latest judgment in the case's own appellate chain.
    LatestInChain,
    /// Highest binding forum among the candidates on this proposition.
    HighestForum,
}

/// The authority the answer's conclusion follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoverningAuthority {
    pub judgment: Judgment,
    pub basis: GoverningBasis,
    /// The chain that makes it governing, oldest first.
    pub chain: Vec<ChainStep>,
}

/// Input to a single Ask resolution.
#[derive(Debug, Clone, Default)]
pub struct AskInput {
    /// State the question is asked in (for jurisdiction applicability).
    /// None means no state context: only national (SC) authority binds.
    pub state: Option<String>,
    /// Domain of the question (selects the ladder).
    pub domain: Domain,
    /// For AAR/AAAR: the applicant the question concerns. AAR/AAAR rulings
    /// govern only when their applicant matches this.
    pub applicant: Option<String>,
    /// Opt-in only. When true, Reversed/Overruled citations are removed from
    /// the output list. Default false: nothing is ever silently dropped.
    pub good_law_only: bool,
}

impl Default for Domain {
    fn default() -> Self {
        Domain::GeneralCivil
    }
}

/// Output of a single Ask resolution.
#[derive(Debug, Clone)]
pub struct AskOutput {
    /// The authority the conclusion follows, if one could be determined.
    pub governing: Option<GoverningAuthority>,
    /// All citations, ranked live law first, dead law last. Never silently
    /// reduced unless `good_law_only` was explicitly set.
    pub citations: Vec<CitedAuthority>,
    /// Deterministic treatment-note lines, one per Reversed / Overruled /
    /// Distinguished citation, in citation order.
    pub treatment_notes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_orders_chronologically() {
        let a = SimpleDate::new(2020, 1, 5);
        let b = SimpleDate::new(2024, 3, 1);
        assert!(a < b);
        assert_eq!(a, SimpleDate::new(2020, 1, 5));
    }

    #[test]
    fn persuasive_forums_never_bind() {
        assert!(Forum::ForeignCourt.is_persuasive());
        assert!(Forum::InternationalCourt.is_persuasive());
        assert!(Forum::ArbitralTribunal.is_persuasive());
        assert!(!Forum::HighCourt.is_persuasive());
        assert!(!Forum::SupremeCourt.is_persuasive());
    }

    #[test]
    fn aar_is_applicant_only() {
        assert!(Forum::Aar.is_applicant_only());
        assert!(Forum::Aaar.is_applicant_only());
        assert!(!Forum::Itat.is_applicant_only());
    }

    #[test]
    fn reversed_shares_overruled_precedence() {
        assert_eq!(
            TreatmentKind::Reversed.precedence(),
            TreatmentKind::Overruled.precedence()
        );
        assert!(TreatmentKind::Reversed.precedence() < TreatmentKind::Distinguished.precedence());
    }

    #[test]
    fn dead_status_ranked_last() {
        assert!(TreatmentStatus::GoodLaw.rank() < TreatmentStatus::Reversed.rank());
        assert!(TreatmentStatus::Overruled.rank() > TreatmentStatus::Persuasive.rank());
        assert!(TreatmentStatus::Reversed.is_dead());
        assert!(!TreatmentStatus::Distinguished.is_dead());
    }
}
