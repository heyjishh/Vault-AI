//! Conclusion selection for an Ask.
//!
//! The user directive, implemented exactly:
//! - NEVER drop any citation (unless `good_law_only` was explicitly opted
//!   into, and then only Reversed/Overruled citations are removed).
//! - Within one case's chain, the conclusion follows the LATEST judgment,
//!   whatever the forum.
//! - Across different cases on the same proposition, the HIGHEST binding
//!   forum within the applicable jurisdiction governs.
//! - Persuasive authorities NEVER govern; they are marked and still shown.
//! - AAR/AAAR rulings govern only for their own applicant.
//! - An SLP dismissed without reasons is never affirmance (handled in
//!   detection: no Affirmed edge is produced for it).
//! - Rank-down: live law first, dead law last.

use crate::chain::{applicable_to_state, build_chain, status_of};
use crate::ladders::rank_in_domain;
use crate::types::{
    AskInput, AskOutput, CitedAuthority, GoverningAuthority, GoverningBasis, Judgment,
    TreatmentEdge, TreatmentStatus,
};

/// Render a deterministic treatment-note line for one citation.
pub fn treatment_note(cited: &CitedAuthority) -> Option<String> {
    let edge = cited.evidence.as_ref()?;
    match cited.status {
        TreatmentStatus::Overruled | TreatmentStatus::Reversed | TreatmentStatus::Distinguished => {
            let verb = cited.status.display();
            Some(format!(
                "Treatment note: {} was {} in {}: \u{201c}{}\u{201d}.",
                cited.judgment.case_name, verb, edge.source_title, edge.passage
            ))
        }
        _ => None,
    }
}

/// Resolve one Ask: statuses, chains, governing authority, ranking, notes.
pub fn resolve_ask(
    judgments: &[Judgment],
    edges: &[TreatmentEdge],
    cited_ids: &[String],
    input: &AskInput,
) -> AskOutput {
    let mut cited: Vec<CitedAuthority> = Vec::new();
    // For governing selection we track, per citation, its effective authority
    // (latest in chain, or itself) and the chain that produced it.
    struct Candidate {
        effective: Judgment,
        chain: Vec<crate::types::ChainStep>,
        advanced: bool, // effective differs from the cited judgment
    }
    let mut candidates: Vec<Candidate> = Vec::new();

    for id in cited_ids {
        let Some(judgment) = judgments.iter().find(|j| &j.id == id) else {
            continue; // unknown citation id: skipped, never invented
        };
        let (status, evidence) = status_of(judgment, edges, judgments);
        let chain = build_chain(judgment, judgments, edges, input.domain);
        let (effective, advanced) = match chain.last() {
            Some(last) if last.judgment_id != judgment.id => {
                match judgments.iter().find(|j| j.id == last.judgment_id) {
                    Some(eff) => (eff.clone(), true),
                    None => (judgment.clone(), false),
                }
            }
            _ => (judgment.clone(), false),
        };
        candidates.push(Candidate {
            effective,
            chain: chain.clone(),
            advanced,
        });
        cited.push(CitedAuthority {
            judgment: judgment.clone(),
            status,
            evidence,
            chain,
        });
    }

    // Governing selection.
    let mut governing: Option<GoverningAuthority> = None;
    {
        // Score each candidate's effective authority.
        struct Scored<'a> {
            cand: &'a Candidate,
            rank: usize,
            date: Option<crate::types::SimpleDate>,
        }
        let mut scored: Vec<Scored> = Vec::new();
        for cand in &candidates {
            let eff = &cand.effective;
            // Persuasive authorities never govern.
            if eff.forum.is_persuasive() {
                continue;
            }
            // AAR/AAAR govern only for their own applicant.
            if eff.forum.is_applicant_only() {
                match (&eff.applicant, &input.applicant) {
                    (Some(a), Some(b)) if a == b => {}
                    _ => continue,
                }
            }
            // Dead effective authorities do not govern.
            let (eff_status, _) = status_of(eff, edges, judgments);
            if eff_status.is_dead() {
                continue;
            }
            // Jurisdiction applicability.
            if !applicable_to_state(eff, &input.state) {
                continue;
            }
            let Some(rank) = rank_in_domain(eff.forum, input.domain) else {
                continue; // forum not on this domain's ladder: cannot govern
            };
            scored.push(Scored {
                cand,
                rank,
                date: eff.date,
            });
        }
        // Highest forum, then latest date, then id (deterministic).
        scored.sort_by(|a, b| {
            b.rank
                .cmp(&a.rank)
                .then_with(|| b.date.cmp(&a.date))
                .then_with(|| a.cand.effective.id.cmp(&b.cand.effective.id))
        });
        if let Some(top) = scored.first() {
            let basis = if top.cand.advanced {
                GoverningBasis::LatestInChain
            } else {
                GoverningBasis::HighestForum
            };
            governing = Some(GoverningAuthority {
                judgment: top.cand.effective.clone(),
                basis,
                chain: top.cand.chain.clone(),
            });
        }
    }

    // Rank-down: live law first, dead law last; within a tier, higher forum
    // then later date first. The original citation order breaks all ties.
    let mut order: Vec<usize> = (0..cited.len()).collect();
    order.sort_by(|&a, &b| {
        let ca = &cited[a];
        let cb = &cited[b];
        ca.status
            .rank()
            .cmp(&cb.status.rank())
            .then_with(|| {
                let ra = rank_in_domain(ca.judgment.forum, input.domain).unwrap_or(0);
                let rb = rank_in_domain(cb.judgment.forum, input.domain).unwrap_or(0);
                rb.cmp(&ra)
            })
            .then_with(|| cb.judgment.date.cmp(&ca.judgment.date))
            .then_with(|| a.cmp(&b))
    });
    let mut ranked: Vec<CitedAuthority> = order.into_iter().map(|i| cited[i].clone()).collect();

    // Opt-in good-law-only filter: removes Reversed/Overruled only.
    // Never default, never silent: the caller set the flag explicitly.
    if input.good_law_only {
        ranked.retain(|c| !c.status.is_dead());
    }

    let treatment_notes: Vec<String> = ranked.iter().filter_map(treatment_note).collect();

    AskOutput {
        governing,
        citations: ranked,
        treatment_notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize::parse_date;
    use crate::types::{Domain, EdgeTarget, Forum, SimpleDate, TreatmentKind};

    fn j(
        id: &str,
        name: &str,
        forum: Forum,
        state: Option<&str>,
        date: Option<SimpleDate>,
    ) -> Judgment {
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
            passage: "We overrule Smith v. Jones.".to_string(),
            linkage: None,
        }
    }

    fn input(state: Option<&str>, domain: Domain) -> AskInput {
        AskInput {
            state: state.map(|s| s.to_string()),
            domain,
            applicant: None,
            good_law_only: false,
        }
    }

    #[test]
    fn latest_in_chain_governs() {
        // District A-wins, HC reverses on appeal: conclusion follows the HC.
        let d = j("d1", "A v. B", Forum::DistrictCourt, Some("UP"), parse_date("12.03.2021"));
        let h = j("h1", "B v. A", Forum::HighCourt, Some("UP"), parse_date("05.06.2022"));
        let js = vec![d, h];
        let edges = vec![edge(
            EdgeTarget::JudgmentId("d1".into()),
            TreatmentKind::Reversed,
            "h1",
            "B v. A",
        )];
        let out = resolve_ask(
            &js,
            &edges,
            &["d1".to_string()],
            &input(Some("UP"), Domain::GeneralCivil),
        );
        let gov = out.governing.expect("governing must exist");
        assert_eq!(gov.judgment.id, "h1");
        assert_eq!(gov.basis, GoverningBasis::LatestInChain);
        // Nothing dropped: the dead district judgment is still cited, last.
        assert_eq!(out.citations.len(), 1);
        assert_eq!(out.citations[0].status, TreatmentStatus::Reversed);
        assert_eq!(out.treatment_notes.len(), 1);
    }

    #[test]
    fn highest_forum_governs_across_cases() {
        // Old SC ruling vs new HC ruling on the same point: SC governs.
        let sc = j("s1", "Old v. Case", Forum::SupremeCourt, None, parse_date("10.01.2020"));
        let hc = j("h1", "New v. Case", Forum::HighCourt, Some("UP"), parse_date("10.01.2025"));
        let js = vec![sc, hc];
        let out = resolve_ask(
            &js,
            &[],
            &["s1".to_string(), "h1".to_string()],
            &input(Some("UP"), Domain::GeneralCivil),
        );
        let gov = out.governing.expect("governing must exist");
        assert_eq!(gov.judgment.id, "s1", "older SC beats newer HC");
        assert_eq!(gov.basis, GoverningBasis::HighestForum);
    }

    #[test]
    fn persuasive_never_governs() {
        let foreign = j("f1", "Roe v. Wade", Forum::ForeignCourt, None, parse_date("10.01.2025"));
        let hc = j("h1", "Local v. Case", Forum::HighCourt, Some("UP"), parse_date("10.01.2020"));
        let js = vec![foreign, hc];
        let out = resolve_ask(
            &js,
            &[],
            &["f1".to_string(), "h1".to_string()],
            &input(Some("UP"), Domain::GeneralCivil),
        );
        let gov = out.governing.expect("governing must exist");
        assert_eq!(gov.judgment.id, "h1");
        // Foreign authority still shown, marked persuasive.
        let f = out.citations.iter().find(|c| c.judgment.id == "f1").unwrap();
        assert_eq!(f.status, TreatmentStatus::Persuasive);
    }

    #[test]
    fn aar_governs_only_for_its_applicant() {
        let mut aar = j("a1", "In re Acme", Forum::Aar, None, parse_date("10.01.2023"));
        aar.applicant = Some("Acme Ltd".to_string());
        let hc = j("h1", "Tax v. Case", Forum::HighCourt, Some("MH"), parse_date("10.01.2024"));
        let js = vec![aar, hc];
        // Another taxpayer asks: AAR ruling must not govern.
        let out = resolve_ask(
            &js,
            &[],
            &["a1".to_string(), "h1".to_string()],
            &input(Some("MH"), Domain::Tax),
        );
        assert_eq!(out.governing.as_ref().unwrap().judgment.id, "h1");
        // The applicant itself asks: AAR ruling may govern (it is the only
        // authority on its own facts, and it is live).
        let mut inp = input(Some("MH"), Domain::Tax);
        inp.applicant = Some("Acme Ltd".to_string());
        let out2 = resolve_ask(&js, &[], &["a1".to_string()], &inp);
        assert_eq!(out2.governing.as_ref().unwrap().judgment.id, "a1");
    }

    #[test]
    fn rank_down_and_good_law_only() {
        let d = j("d1", "A v. B", Forum::DistrictCourt, Some("UP"), parse_date("12.03.2021"));
        let h = j("h1", "B v. A", Forum::HighCourt, Some("UP"), parse_date("05.06.2022"));
        let js = vec![d, h];
        let edges = vec![edge(
            EdgeTarget::JudgmentId("d1".into()),
            TreatmentKind::Reversed,
            "h1",
            "B v. A",
        )];
        let out = resolve_ask(
            &js,
            &edges,
            &["d1".to_string(), "h1".to_string()],
            &input(Some("UP"), Domain::GeneralCivil),
        );
        // Live HC first, dead district last.
        assert_eq!(out.citations[0].judgment.id, "h1");
        assert_eq!(out.citations[1].judgment.id, "d1");
        // Opt-in good-law-only removes the dead citation only.
        let mut inp = input(Some("UP"), Domain::GeneralCivil);
        inp.good_law_only = true;
        let out2 = resolve_ask(&js, &edges, &["d1".to_string(), "h1".to_string()], &inp);
        assert_eq!(out2.citations.len(), 1);
        assert_eq!(out2.citations[0].judgment.id, "h1");
        // Default never drops.
        assert_eq!(out.citations.len(), 2);
    }

    #[test]
    fn no_governing_when_only_dead_or_persuasive() {
        let d = j("d1", "A v. B", Forum::DistrictCourt, Some("UP"), parse_date("12.03.2021"));
        let js = vec![d];
        let edges = vec![edge(
            EdgeTarget::CaseName("A v. B".into()),
            TreatmentKind::Overruled,
            "h1",
            "HC",
        )];
        let out = resolve_ask(
            &js,
            &edges,
            &["d1".to_string()],
            &input(Some("UP"), Domain::GeneralCivil),
        );
        assert!(out.governing.is_none());
        assert_eq!(out.citations.len(), 1, "dead citation still shown");
    }
}
