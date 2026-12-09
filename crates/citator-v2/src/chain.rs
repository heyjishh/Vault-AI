//! Chain building and status resolution.
//!
//! Two rules govern everything here:
//! - A chain step is an *appellate outcome* only: Reversed or Affirmed
//!   edges. Followed / Distinguished / Applied edges are status evidence,
//!   not chain links.
//! - A chain step must be a valid appellate step: the source forum sits
//!   above the target forum in the domain ladder (or is the Supreme Court),
//!   and the jurisdiction lineage holds (same state, or the source is
//!   national, or both states unknown). A chain never crosses jurisdictions
//!   except upward to the Supreme Court.

use crate::index::MatterIndex;
use crate::ladders::{is_above, rank_in_domain};
use crate::normalize::same_matter;
use crate::types::{
    BindingScope, ChainStep, Domain, EdgeTarget, Judgment, TreatmentEdge, TreatmentKind,
    TreatmentStatus,
};

/// Resolve an edge target to a judgment. JudgmentId targets resolve by id.
/// CaseName targets resolve by matter match (including the appeal swap) only
/// when exactly one judgment matches; ambiguous names resolve to nothing —
/// the engine never guesses.
pub fn resolve_target<'a>(
    target: &EdgeTarget,
    judgments: &'a [Judgment],
) -> Option<&'a Judgment> {
    resolve_target_indexed(target, &MatterIndex::new(judgments))
}

/// `resolve_target` against a prebuilt matter index (identical
/// result; avoids a full same-matter scan per edge).
pub fn resolve_target_indexed<'a>(
    target: &EdgeTarget,
    index: &MatterIndex<'a>,
) -> Option<&'a Judgment> {
    match target {
        EdgeTarget::JudgmentId(id) => index.by_id(id),
        EdgeTarget::CaseName(name) => {
            let matches = index.matching(name);
            if matches.len() == 1 {
                matches.into_iter().next()
            } else {
                None
            }
        }
    }
}

/// All edges targeting a judgment (by id, or by unambiguous name match).
pub fn edges_targeting<'a>(
    judgment: &Judgment,
    edges: &'a [TreatmentEdge],
    judgments: &'a [Judgment],
) -> Vec<&'a TreatmentEdge> {
    let index = MatterIndex::new(judgments);
    edges
        .iter()
        .filter(|e| match &e.target {
            EdgeTarget::JudgmentId(id) => id == &judgment.id,
            EdgeTarget::CaseName(name) => same_matter(name, &judgment.case_name)
                && resolve_target_indexed(&e.target, &index)
                    .map_or(false, |j| j.id == judgment.id),
        })
        .collect()
}

/// Status of a judgment from its targeting edges, by kind precedence
/// (Reversed = Overruled > Distinguished > GoodLaw > Followed > Applied).
/// Ties break by latest source date, then source id (deterministic).
/// No edges: Persuasive for persuasive forums, else Unknown.
pub fn status_of(
    judgment: &Judgment,
    edges: &[TreatmentEdge],
    judgments: &[Judgment],
) -> (TreatmentStatus, Option<TreatmentEdge>) {
    let mut targeting = edges_targeting(judgment, edges, judgments);
    if targeting.is_empty() {
        if judgment.forum.is_persuasive() {
            return (TreatmentStatus::Persuasive, None);
        }
        return (TreatmentStatus::Unknown, None);
    }
    let source_date = |e: &TreatmentEdge| {
        judgments
            .iter()
            .find(|j| j.id == e.source_doc_id)
            .and_then(|j| j.date)
    };
    targeting.sort_by(|a, b| {
        a.kind
            .precedence()
            .cmp(&b.kind.precedence())
            .then_with(|| source_date(b).cmp(&source_date(a)))
            .then_with(|| a.source_doc_id.cmp(&b.source_doc_id))
    });
    let winning = targeting[0].clone();
    (TreatmentStatus::from(winning.kind), Some(winning))
}

/// True when a step from `current` to `source` is a valid appellate step:
/// upward in the ladder (or to the Supreme Court) and lineage-valid.
fn step_valid(source: &Judgment, current: &Judgment, domain: Domain) -> bool {
    if source.id == current.id {
        return false; // a judgment cannot treat itself
    }
    let upward = source.forum.is_national() || is_above(source.forum, current.forum, domain);
    if !upward {
        return false;
    }
    // Jurisdiction lineage: the only hard block is two KNOWN, different
    // states (e.g. a Maharashtra HC cannot reverse a UP district judgment).
    // An unknown side (national-track tribunals, unrecorded states) cannot
    // prove a crossing, so upward steps are allowed: this is what lets the
    // tax ladder AAR -> AAAR -> HC -> SC resolve despite AAR/AAAR carrying
    // no state.
    let lineage = if source.forum.is_national() {
        true
    } else {
        match (&source.state, &current.state) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    };
    if !lineage {
        return false;
    }
    // Statute jurisdiction: state Acts / amendments match within their state.
    if let (Some(a), Some(b)) = (&source.statute_jurisdiction, &current.statute_jurisdiction) {
        if a != b {
            return false;
        }
    }
    true
}

/// Build the appellate chain for a judgment, oldest first. Each step is the
/// judgment that treated the previous one via a Reversed / Affirmed edge.
/// Branching (several later treatments) follows the highest forum, then the
/// latest date. Cycles are cut by a visited set.
pub fn build_chain(
    judgment: &Judgment,
    judgments: &[Judgment],
    edges: &[TreatmentEdge],
    domain: Domain,
) -> Vec<ChainStep> {
    let mut steps: Vec<ChainStep> = vec![ChainStep {
        judgment_id: judgment.id.clone(),
        title: judgment.case_name.clone(),
        forum: judgment.forum,
        date: judgment.date,
        treatment_from_previous: None,
    }];
    let mut visited = vec![judgment.id.clone()];
    let mut current = judgment.clone();
    let index = MatterIndex::new(judgments);
    loop {
        // Candidate next steps: appellate-outcome edges targeting `current`.
        let mut candidates: Vec<(&TreatmentEdge, &Judgment)> = Vec::new();
        for edge in edges {
            if !matches!(edge.kind, TreatmentKind::Reversed | TreatmentKind::Affirmed) {
                continue;
            }
            let target = resolve_target_indexed(&edge.target, &index);
            if target.map_or(false, |t| t.id == current.id) {
                if let Some(src) = index.by_id(&edge.source_doc_id) {
                    if step_valid(src, &current, domain) && !visited.contains(&src.id) {
                        candidates.push((edge, src));
                    }
                }
            }
        }
        if candidates.is_empty() {
            break;
        }
        // Highest forum first, then latest date, then id (deterministic).
        candidates.sort_by(|(ea, sa), (eb, sb)| {
            let ra = rank_in_domain(sa.forum, domain).unwrap_or(0);
            let rb = rank_in_domain(sb.forum, domain).unwrap_or(0);
            rb.cmp(&ra)
                .then_with(|| sb.date.cmp(&sa.date))
                .then_with(|| sa.id.cmp(&sb.id))
                .then_with(|| ea.source_doc_id.cmp(&eb.source_doc_id))
        });
        let (edge, next) = candidates[0];
        steps.push(ChainStep {
            judgment_id: next.id.clone(),
            title: next.case_name.clone(),
            forum: next.forum,
            date: next.date,
            treatment_from_previous: Some(edge.kind),
        });
        visited.push(next.id.clone());
        current = next.clone();
    }
    steps
}

/// Binding scope helper: is this judgment's authority applicable to a
/// question asked in `question_state`? National authority always applies.
/// State authority applies only in its own state. National-track forums
/// (state None) apply everywhere. With no state context, only national
/// authority binds.
pub fn applicable_to_state(judgment: &Judgment, question_state: &Option<String>) -> bool {
    match judgment.binding_scope() {
        BindingScope::National => true,
        BindingScope::Persuasive => false,
        BindingScope::ApplicantOnly => true, // applicant rule handled separately
        BindingScope::State(state) => match (question_state, state) {
            (Some(q), Some(s)) => q == &s,
            (Some(_), None) => true, // national-track forum
            (None, _) => false,      // no state context: state law does not bind
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize::parse_date;
    use crate::types::{Forum, SimpleDate};

    fn j(id: &str, name: &str, forum: Forum, state: Option<&str>, date: Option<SimpleDate>) -> Judgment {
        let mut x = Judgment::new(id, name, forum);
        x.state = state.map(|s| s.to_string());
        x.date = date;
        x
    }

    fn edge(target: EdgeTarget, kind: TreatmentKind, src: &str, title: &str) -> TreatmentEdge {
        TreatmentEdge {
            target,
            kind,
            source_doc_id: src.to_string(),
            source_title: title.to_string(),
            passage: "passage".to_string(),
            linkage: None,
        }
    }

    #[test]
    fn name_target_resolves_only_when_unambiguous() {
        let js = vec![
            j("d1", "Smith v. Jones", Forum::DistrictCourt, Some("UP"), None),
            j("d2", "Smith v. Jones", Forum::DistrictCourt, Some("MH"), None),
        ];
        assert!(resolve_target(&EdgeTarget::CaseName("Smith v. Jones".into()), &js).is_none());
        let js1 = vec![j("d1", "Smith v. Jones", Forum::DistrictCourt, Some("UP"), None)];
        assert_eq!(
            resolve_target(&EdgeTarget::CaseName("Smith v. Jones".into()), &js1).unwrap().id,
            "d1"
        );
        // Appeal swap resolves.
        assert_eq!(
            resolve_target(&EdgeTarget::CaseName("Jones v. Smith".into()), &js1).unwrap().id,
            "d1"
        );
    }

    #[test]
    fn status_precedence_reversed_beats_affirmed() {
        let target = j("d1", "Smith v. Jones", Forum::DistrictCourt, Some("UP"), None);
        let js = vec![
            target.clone(),
            j("h1", "HC Judgment", Forum::HighCourt, Some("UP"), None),
            j("s1", "SC Judgment", Forum::SupremeCourt, None, None),
        ];
        let edges = vec![
            edge(EdgeTarget::JudgmentId("d1".into()), TreatmentKind::Affirmed, "h1", "HC"),
            edge(EdgeTarget::JudgmentId("d1".into()), TreatmentKind::Reversed, "s1", "SC"),
        ];
        let (status, _) = status_of(&target, &edges, &js);
        assert_eq!(status, TreatmentStatus::Reversed);
    }

    #[test]
    fn chain_walks_district_to_hc_to_sc() {
        let d = j("d1", "A v. B", Forum::DistrictCourt, Some("UP"), parse_date("12.03.2021"));
        let h = j("h1", "B v. A", Forum::HighCourt, Some("UP"), parse_date("05.06.2022"));
        let s = j("s1", "B v. A", Forum::SupremeCourt, None, parse_date("10.01.2024"));
        let js = vec![d.clone(), h.clone(), s.clone()];
        let edges = vec![
            edge(EdgeTarget::JudgmentId("d1".into()), TreatmentKind::Reversed, "h1", "HC"),
            edge(EdgeTarget::JudgmentId("h1".into()), TreatmentKind::Affirmed, "s1", "SC"),
        ];
        let chain = build_chain(&d, &js, &edges, Domain::GeneralCivil);
        assert_eq!(chain.len(), 3);
        assert_eq!(chain[0].judgment_id, "d1");
        assert_eq!(chain[1].treatment_from_previous, Some(TreatmentKind::Reversed));
        assert_eq!(chain[2].judgment_id, "s1");
        assert_eq!(chain[2].treatment_from_previous, Some(TreatmentKind::Affirmed));
    }

    #[test]
    fn chain_allows_national_track_into_state_hc() {
        // AAR (no state) -> HC (MH): unknown lower jurisdiction cannot prove
        // a crossing, so the upward step is allowed.
        let a = j("a1", "In re Acme", Forum::Aar, None, parse_date("10.01.2022"));
        let h = j("h1", "Acme v. UOI", Forum::HighCourt, Some("MH"), parse_date("05.06.2023"));
        let js = vec![a.clone(), h.clone()];
        let edges = vec![edge(
            EdgeTarget::JudgmentId("a1".into()),
            TreatmentKind::Reversed,
            "h1",
            "HC",
        )];
        let chain = build_chain(&a, &js, &edges, Domain::Tax);
        assert_eq!(chain.len(), 2);
    }

    #[test]
    fn chain_does_not_cross_states() {
        let d = j("d1", "A v. B", Forum::DistrictCourt, Some("UP"), parse_date("12.03.2021"));
        let h = j("h1", "B v. A", Forum::HighCourt, Some("MH"), parse_date("05.06.2022"));
        let js = vec![d.clone(), h.clone()];
        let edges = vec![edge(
            EdgeTarget::JudgmentId("d1".into()),
            TreatmentKind::Reversed,
            "h1",
            "HC",
        )];
        let chain = build_chain(&d, &js, &edges, Domain::GeneralCivil);
        assert_eq!(chain.len(), 1, "Maharashtra HC cannot reverse a UP district judgment");
    }

    #[test]
    fn chain_reaches_sc_across_states() {
        let d = j("d1", "A v. B", Forum::DistrictCourt, Some("UP"), parse_date("12.03.2021"));
        let s = j("s1", "B v. A", Forum::SupremeCourt, None, parse_date("10.01.2024"));
        let js = vec![d.clone(), s.clone()];
        let edges = vec![edge(
            EdgeTarget::JudgmentId("d1".into()),
            TreatmentKind::Reversed,
            "s1",
            "SC",
        )];
        let chain = build_chain(&d, &js, &edges, Domain::GeneralCivil);
        assert_eq!(chain.len(), 2);
    }

    #[test]
    fn persuasive_forum_has_persuasive_status_without_edges() {
        let f = j("f1", "Roe v. Wade", Forum::ForeignCourt, None, None);
        let (status, _) = status_of(&f, &[], &[]);
        assert_eq!(status, TreatmentStatus::Persuasive);
    }

    #[test]
    fn applicability_rules() {
        let sc = j("s1", "X", Forum::SupremeCourt, None, None);
        let hc_up = j("h1", "X", Forum::HighCourt, Some("UP"), None);
        let hc_mh = j("h2", "X", Forum::HighCourt, Some("MH"), None);
        assert!(applicable_to_state(&sc, &Some("UP".to_string())));
        assert!(applicable_to_state(&hc_up, &Some("UP".to_string())));
        assert!(!applicable_to_state(&hc_mh, &Some("UP".to_string())));
        assert!(applicable_to_state(&sc, &None));
        assert!(!applicable_to_state(&hc_up, &None));
    }
}
