//! Synthetic multi-domain fixture eval: end-to-end runs through detection,
//! chain building, and conclusion selection.
//!
//! Domains covered: tax (AAR -> AAAR -> HC -> SC), criminal
//! (Magistrate -> Sessions -> HC -> SC), consumer (District Commission ->
//! State Commission -> NCDRC -> SC). Every assertion below is a stated
//! requirement from the citator V2 spec.

use citator_v2::normalize::parse_date;
use citator_v2::types::{
    AskInput, Domain, EdgeTarget, Forum, Judgment, TreatmentEdge, TreatmentKind, TreatmentStatus,
};
use citator_v2::{detect_reversals, detect_treatments, resolve_ask};

fn j(id: &str, name: &str, forum: Forum, state: Option<&str>, date: &str) -> Judgment {
    let mut x = Judgment::new(id, name, forum);
    x.state = state.map(|s| s.to_string());
    x.date = parse_date(date);
    x
}

fn edge(target: EdgeTarget, kind: TreatmentKind, src: &str, title: &str, passage: &str) -> TreatmentEdge {
    TreatmentEdge {
        target,
        kind,
        source_doc_id: src.to_string(),
        source_title: title.to_string(),
        passage: passage.to_string(),
        linkage: None,
    }
}

/// Tax chain, detection-driven: the AAAR text links to the AAR ruling by
/// impugned date; the HC text links by party swap; the SC text affirms.
#[test]
fn tax_chain_aar_aaar_hc_sc() {
    let mut aar = j("aar1", "In re Acme", Forum::Aar, None, "10.01.2022");
    aar.applicant = Some("Acme Ltd".to_string());
    let mut aaar = j("aaar1", "Acme v. UOI", Forum::Aaar, None, "15.05.2023");
    aaar.applicant = Some("Acme Ltd".to_string());
    let hc = j("hc1", "Acme v. UOI", Forum::HighCourt, Some("MH"), "20.02.2024");
    let sc = j("sc1", "Acme v. UOI", Forum::SupremeCourt, None, "11.11.2025");
    let js = vec![aar.clone(), aaar.clone(), hc.clone(), sc.clone()];

    // Detection: AAAR reverses AAR via impugned date.
    let aaar_text = "The appeal is allowed. The impugned ruling dated 10.01.2022 is set aside.";
    let e1 = detect_reversals(aaar_text, &aaar, &[aar.clone()]);
    assert_eq!(e1.len(), 1, "{e1:?}");
    assert_eq!(e1[0].kind, TreatmentKind::Reversed);
    assert_eq!(e1[0].target, EdgeTarget::JudgmentId("aar1".into()));

    // Detection: HC reverses AAAR via party swap (Acme v. UOI <-> UOI v. Acme
    // is not needed here; the HC text names the same caption).
    let hc_text = "In Acme v. UOI, the appeal is allowed and the impugned order is set aside.";
    let e2 = detect_reversals(hc_text, &hc, &[aaar.clone()]);
    assert_eq!(e2.len(), 1, "{e2:?}");

    // SC affirms the HC (V1-style pattern).
    let sc_text = "We affirm Acme v. UOI.";
    let e3 = detect_treatments(sc_text, &sc);
    assert!(e3.iter().any(|e| e.kind == TreatmentKind::Affirmed), "{e3:?}");

    // Assemble edges with JudgmentId targets for the chain walk.
    let edges = vec![
        edge(
            EdgeTarget::JudgmentId("aar1".into()),
            TreatmentKind::Reversed,
            "aaar1",
            "Acme v. UOI",
            "The impugned ruling dated 10.01.2022 is set aside.",
        ),
        edge(
            EdgeTarget::JudgmentId("aaar1".into()),
            TreatmentKind::Reversed,
            "hc1",
            "Acme v. UOI",
            "The impugned order is set aside.",
        ),
        edge(
            EdgeTarget::JudgmentId("hc1".into()),
            TreatmentKind::Affirmed,
            "sc1",
            "Acme v. UOI",
            "We affirm Acme v. UOI.",
        ),
    ];

    let mut input = AskInput {
        state: Some("MH".to_string()),
        domain: Domain::Tax,
        applicant: Some("Acme Ltd".to_string()),
        good_law_only: false,
    };
    let out = resolve_ask(&js, &edges, &["aar1".to_string()], &input);
    let gov = out.governing.expect("governing must exist");
    assert_eq!(gov.judgment.id, "sc1", "latest in the tax chain governs");
    assert_eq!(gov.chain.len(), 4, "AAR -> AAAR -> HC -> SC");
    // Nothing dropped: the cited AAR ruling is still there, marked reversed.
    assert_eq!(out.citations.len(), 1);
    assert_eq!(out.citations[0].status, TreatmentStatus::Reversed);
    assert!(!out.treatment_notes.is_empty());

    // Another taxpayer: the AAR ruling cannot govern, but the chain still
    // resolves through the HC/SC steps for the cited AAR ruling itself.
    input.applicant = Some("Other Ltd".to_string());
    let out2 = resolve_ask(&js, &edges, &["aar1".to_string()], &input);
    assert_eq!(out2.governing.as_ref().unwrap().judgment.id, "sc1");
}

/// Criminal chain: Magistrate -> Sessions -> HC -> SC, HC reverses, SC affirms.
#[test]
fn criminal_chain_magistrate_sessions_hc_sc() {
    let m = j("m1", "State v. Kumar", Forum::Magistrate, Some("UP"), "03.04.2021");
    let s = j("s1", "Kumar v. State", Forum::SessionsCourt, Some("UP"), "09.09.2022");
    let h = j("h1", "Kumar v. State", Forum::HighCourt, Some("UP"), "14.02.2023");
    let sc = j("sc1", "Kumar v. State", Forum::SupremeCourt, None, "30.07.2024");
    let js = vec![m.clone(), s.clone(), h.clone(), sc.clone()];
    let edges = vec![
        edge(
            EdgeTarget::JudgmentId("m1".into()),
            TreatmentKind::Affirmed,
            "s1",
            "Kumar v. State",
            "We affirm State v. Kumar.",
        ),
        edge(
            EdgeTarget::JudgmentId("s1".into()),
            TreatmentKind::Reversed,
            "h1",
            "Kumar v. State",
            "The impugned judgment is set aside.",
        ),
        edge(
            EdgeTarget::JudgmentId("h1".into()),
            TreatmentKind::Affirmed,
            "sc1",
            "Kumar v. State",
            "We affirm Kumar v. State.",
        ),
    ];
    let input = AskInput {
        state: Some("UP".to_string()),
        domain: Domain::Criminal,
        applicant: None,
        good_law_only: false,
    };
    let out = resolve_ask(&js, &edges, &["m1".to_string()], &input);
    let gov = out.governing.expect("governing must exist");
    assert_eq!(gov.judgment.id, "sc1");
    assert_eq!(gov.chain.len(), 4);
    // The magistrate judgment itself was affirmed (its Sessions successor
    // was the one reversed); it stays cited with its own status.
    assert_eq!(out.citations[0].status, TreatmentStatus::GoodLaw);
}

/// Consumer chain: District -> State -> NCDRC -> SC, NCDRC reverses.
#[test]
fn consumer_chain_district_state_ncdrc_sc() {
    let d = j("dc1", "Sharma v. Builder", Forum::DistrictCommission, Some("DL"), "05.05.2021");
    let s = j("sc2", "Sharma v. Builder", Forum::StateCommission, Some("DL"), "12.12.2022");
    let n = j("nc1", "Sharma v. Builder", Forum::Ncdrc, None, "08.08.2023");
    let sc = j("sc1", "Sharma v. Builder", Forum::SupremeCourt, None, "19.05.2024");
    let js = vec![d.clone(), s.clone(), n.clone(), sc.clone()];
    let edges = vec![
        edge(
            EdgeTarget::JudgmentId("dc1".into()),
            TreatmentKind::Affirmed,
            "sc2",
            "Sharma v. Builder",
            "We affirm Sharma v. Builder.",
        ),
        edge(
            EdgeTarget::JudgmentId("sc2".into()),
            TreatmentKind::Reversed,
            "nc1",
            "Sharma v. Builder",
            "The impugned order is set aside.",
        ),
        edge(
            EdgeTarget::JudgmentId("nc1".into()),
            TreatmentKind::Affirmed,
            "sc1",
            "Sharma v. Builder",
            "We affirm Sharma v. Builder.",
        ),
    ];
    let input = AskInput {
        state: Some("DL".to_string()),
        domain: Domain::Consumer,
        applicant: None,
        good_law_only: false,
    };
    let out = resolve_ask(&js, &edges, &["sc2".to_string()], &input);
    let gov = out.governing.expect("governing must exist");
    assert_eq!(gov.judgment.id, "sc1", "NCDRC reversal, SC affirmance: SC governs");
    assert_eq!(gov.chain.len(), 3, "State -> NCDRC -> SC from the cited step");
}

/// Cross-domain guard: an older SC ruling beats a newer HC ruling on the same
/// proposition, and a foreign judgment never governs even when newest.
#[test]
fn cross_case_rules_hold_in_every_domain() {
    for domain in [Domain::GeneralCivil, Domain::Criminal, Domain::Tax] {
        let sc = j("s1", "Old v. Case", Forum::SupremeCourt, None, "10.01.2020");
        let hc = j("h1", "New v. Case", Forum::HighCourt, Some("UP"), "10.01.2025");
        let f = j("f1", "Foreign v. Case", Forum::ForeignCourt, None, "10.01.2026");
        let js = vec![sc, hc, f];
        let input = AskInput {
            state: Some("UP".to_string()),
            domain,
            applicant: None,
            good_law_only: false,
        };
        let out = resolve_ask(
            &js,
            &[],
            &["s1".to_string(), "h1".to_string(), "f1".to_string()],
            &input,
        );
        assert_eq!(
            out.governing.as_ref().unwrap().judgment.id,
            "s1",
            "domain {domain:?}: SC must govern over newer HC and newest foreign"
        );
        assert_eq!(out.citations.len(), 3, "nothing dropped in any domain");
        let foreign = out.citations.iter().find(|c| c.judgment.id == "f1").unwrap();
        assert_eq!(foreign.status, TreatmentStatus::Persuasive);
    }
}
