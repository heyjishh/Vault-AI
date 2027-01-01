//! Case summary/headnote (Phase E) + G5 whole-case analysis and
//! inferred-facet classifier: pure parsing/classification +
//! extractive fallback. Generation/cache/quota live in
//! routes/court_cases.rs, following the order-proposal pattern.

use crate::court_cases::{is_final_order, CourtCase, InferredFacet, SummaryCitation};

/// Parse + sanitise the LLM's JSON answer
/// {summary, headnote, key_facts[]}: caps applied, empty summary
/// rejected (caller falls back to extractive, never fakes AI).
pub fn parse_llm_summary(raw: &str) -> Option<(String, Option<String>, Vec<String>)> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    let v: serde_json::Value = serde_json::from_str(&raw[start..=end]).ok()?;
    let cap = |s: &str, n: usize| s.trim().chars().take(n).collect::<String>();
    let summary = cap(v["summary"].as_str()?, 4000);
    if summary.is_empty() {
        return None;
    }
    let headnote = v["headnote"].as_str().map(|s| cap(s, 1000)).filter(|s| !s.is_empty());
    let key_facts = v["key_facts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| f.as_str().map(|s| cap(s, 300)))
                .filter(|s| !s.is_empty())
                .take(10)
                .collect()
        })
        .unwrap_or_default();
    Some((summary, headnote, key_facts))
}

/// No-LLM fallback: labelled extractive summary from the latest
/// order's first lines + known next date/status. Never presented
/// as AI-generated.
pub fn extractive_summary(
    case: &CourtCase,
    latest_order_text: &str,
) -> (String, Option<String>, Vec<String>) {
    let lines: Vec<String> = latest_order_text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| l.len() > 3)
        .take(6)
        .collect();
    let mut summary = format!(
        "Extractive summary (no AI model) — first lines of the latest order{}:\n{}",
        case.last_order_date.as_deref().map(|d| format!(" dated {d}")).unwrap_or_default(),
        lines.join("\n")
    );
    if let Some(next) = &case.next_hearing_date {
        summary.push_str(&format!("\nNext hearing date on record: {next}."));
    }
    let headnote = lines.first().map(|l| {
        format!("Extractive headnote (no AI model): {}", l.chars().take(300).collect::<String>())
    });
    let mut facts = Vec::new();
    if let Some(s) = &case.status {
        facts.push(format!("Status: {s}"));
    }
    if let Some(d) = &case.last_order_date {
        facts.push(format!("Latest order date: {d}"));
    }
    if let Some(next) = &case.next_hearing_date {
        facts.push(format!("Next hearing date: {next}"));
    }
    (summary.chars().take(4000).collect(), headnote, facts)
}

// ------------------------------------------------------- G5 facets ---

/// Practice-area keyword rules: (value, [(term, weight)]). Act
/// mentions weigh 3, strong subject terms 2, weak terms 1.
/// Distinct terms only, so one repeated word cannot inflate.
const PRACTICE_AREAS: &[(&str, &[(&str, u32)])] = &[
    ("tax", &[("income tax act", 3), ("income-tax", 3), ("income tax", 3),
        ("goods and services tax", 3), ("gst act", 3), ("customs act", 3),
        ("central excise", 3), ("service tax", 2), ("assessment year", 2),
        ("commissioner of income", 2), ("tax appeal", 2), ("input tax credit", 2),
        ("excise duty", 2), ("customs duty", 2)]),
    ("insolvency", &[("insolvency and bankruptcy code", 3), ("ibc", 2),
        ("corporate insolvency resolution", 3), ("cirp", 3),
        ("resolution plan", 3), ("insolvency", 3), ("liquidation", 2),
        ("resolution professional", 2), ("operational creditor", 2),
        ("financial creditor", 2)]),
    ("company", &[("companies act", 3), ("oppression and mismanagement", 3),
        ("winding up", 2), ("shareholder", 1), ("directors", 1),
        ("company petition", 2)]),
    ("arbitration", &[("arbitration and conciliation act", 3),
        ("arbitral award", 3), ("arbitration", 2), ("arbitral tribunal", 2)]),
    ("criminal", &[("indian penal code", 3), ("bharatiya nyaya sanhita", 3),
        ("code of criminal procedure", 3), ("bail application", 2),
        ("first information report", 2), ("accused", 1),
        ("quashing", 2)]),
    ("constitutional", &[("article 226", 3), ("article 32", 3),
        ("writ petition", 2), ("fundamental right", 2), ("public interest litigation", 2)]),
    ("service", &[("service matter", 2), ("disciplinary proceedings", 2),
        ("dismissal from service", 2), ("pension", 1), ("seniority", 1),
        ("armed forces tribunal", 3)]),
    ("family", &[("hindu marriage act", 3), ("divorce", 2), ("custody", 2),
        ("maintenance", 1), ("matrimonial", 2)]),
    ("property", &[("specific performance", 2), ("agreement to sell", 2),
        ("land acquisition", 3), ("possession of the property", 2),
        ("title suit", 2), ("encroachment", 1)]),
    ("consumer", &[("consumer protection act", 3), ("consumer complaint", 2),
        ("deficiency in service", 2), ("consumer forum", 2)]),
    ("intellectual_property", &[("trade marks act", 3), ("trademark", 2),
        ("copyright act", 3), ("patent", 2), ("infringement", 1)]),
    ("banking_debt", &[("sarfaesi", 3), ("recovery of debts", 3),
        ("debt recovery tribunal", 3), ("non-performing asset", 2),
        ("loan account", 1), ("guarantor", 1)]),
    ("environment", &[("environment protection act", 3),
        ("national green tribunal", 3), ("pollution", 2), ("forest clearance", 2)]),
    ("labour", &[("industrial disputes act", 3), ("workman", 2),
        ("retrenchment", 2), ("labour court", 2), ("provident fund", 1)]),
    ("securities", &[("sebi", 3), ("securities appellate", 3),
        ("insider trading", 3), ("stock exchange", 1)]),
    ("energy_telecom", &[("electricity act", 3), ("telecom", 2),
        ("tariff", 1), ("appellate tribunal for electricity", 3)]),
];

/// Court-jurisdiction hint: (practice_area, weight). Specialist
/// forums weigh 2 (enough alone); NCLT weighs 1 (company vs
/// insolvency needs text). SC/HC give no hint.
fn court_hint(court_code: &str) -> Option<(&'static str, u32)> {
    Some(match court_code {
        "ITAT" | "GSTAT" | "CESTAT" => ("tax", 2),
        "DRT" | "DRAT" => ("banking_debt", 2),
        "CAT" | "AFT" => ("service", 2),
        "NCDRC" | "SCDRC" | "DCDRC" => ("consumer", 2),
        "SAT" => ("securities", 2),
        "APTEL" | "TDSAT" => ("energy_telecom", 2),
        "IPAB" => ("intellectual_property", 2),
        "NCLT" | "NCLAT" => ("company", 1),
        _ => return None,
    })
}

/// G5 facet classifier over title + order titles + (when given)
/// order text. Returns (practice_area, precedent_value), each
/// None when there is no signal — never invented. Confidence is
/// signal strength/margin, provenance says inferred + from what,
/// evidence lists the matched terms/signals.
pub fn classify_case_facets(
    case: &CourtCase,
    order_texts: &[String],
) -> (Option<InferredFacet>, Option<InferredFacet>) {
    let mut hay = String::new();
    if let Some(t) = &case.title { hay.push_str(t); hay.push('\n'); }
    // Global facets: final order titles only (interim is private).
    for d in case.documents.iter().filter(|d| is_final_order(d)) {
        if let Some(t) = &d.title { hay.push_str(t); hay.push('\n'); }
    }
    for t in order_texts { hay.push_str(t); hay.push('\n'); }
    let hay = hay.to_lowercase();
    let from = if order_texts.is_empty() {
        "inferred from title/order titles keywords"
    } else {
        "inferred from title/order text keywords"
    };

    // Practice area: best distinct-term score wins.
    let mut scored: Vec<(&str, u32, Vec<String>)> = PRACTICE_AREAS
        .iter()
        .map(|(value, terms)| {
            let mut score = 0;
            let mut evidence = Vec::new();
            for (term, weight) in *terms {
                if hay.contains(term) {
                    score += weight;
                    evidence.push(term.to_string());
                }
            }
            (*value, score, evidence)
        })
        .collect();
    let mut hint_used = false;
    if let Some((area, weight)) = court_hint(&case.court_code) {
        if let Some(row) = scored.iter_mut().find(|(v, _, _)| *v == area) {
            row.1 += weight;
            row.2.push(format!("court {}", case.court_code));
            hint_used = true;
        }
    }
    scored.sort_by(|a, b| b.1.cmp(&a.1));
    let practice_area = match scored.first() {
        Some((value, score, evidence)) if *score >= 2 => {
            let runner = scored.get(1).map(|r| r.1).unwrap_or(0);
            let mut confidence = (0.45 + 0.09 * *score as f64).min(0.95);
            if runner + 1 >= *score && runner > 0 {
                confidence -= 0.15; // close second area: say so
            }
            Some(InferredFacet {
                value: value.to_string(),
                confidence: (confidence * 100.0).round() / 100.0,
                provenance: if hint_used {
                    format!("{from} + court jurisdiction")
                } else {
                    from.to_string()
                },
                evidence: evidence.clone(),
            })
        }
        _ => None,
    };

    // Precedent value: final/reported/larger-bench signals vs
    // routine interim/adjournment signals. Inferred potential,
    // not a treatment/citation record.
    let status = case.status.as_deref().unwrap_or("").to_lowercase();
    let disposed = ["disposed", "decided", "allowed", "dismissed"]
        .iter().any(|w| status.contains(w));
    let mut high = 0u32;
    let mut low = 0u32;
    let mut evidence: Vec<String> = Vec::new();
    let signal = |terms: &[(&str, u32)], bucket: &mut u32, evidence: &mut Vec<String>| {
        for (term, weight) in terms {
            if hay.contains(term) {
                *bucket += weight;
                evidence.push(term.to_string());
            }
        }
    };
    if case.court_code == "SC" {
        high += 3;
        evidence.push("Supreme Court".into());
    }
    signal(&[("constitution bench", 3), ("larger bench", 3), ("landmark", 3),
        ("ratio decidendi", 3), ("overruled", 3), ("question of law", 2),
        ("held that", 1), ("reported judgment", 2), ("final judgment", 2)],
        &mut high, &mut evidence);
    if disposed {
        high += 1;
        evidence.push("disposed status".into());
    }
    let mut low_evidence: Vec<String> = Vec::new();
    signal(&[("adjourned", 2), ("part-heard", 2), ("part heard", 2),
        ("interim order", 2), ("list on", 1), ("next date", 1)],
        &mut low, &mut low_evidence);
    let precedent_value = if high >= 4 {
        Some(("high", (0.6 + 0.06 * high as f64).min(0.92), evidence))
    } else if high >= 2 {
        Some(("medium", (0.5 + 0.07 * high as f64).min(0.8), evidence))
    } else if low > 0 {
        Some(("low", (0.5 + 0.08 * low as f64).min(0.85), low_evidence))
    } else if disposed {
        Some(("medium", 0.45, evidence))
    } else {
        None
    }
    .map(|(value, confidence, evidence)| InferredFacet {
        value: value.to_string(),
        confidence: (confidence * 100.0).round() / 100.0,
        provenance: format!("{from}; inferred precedent potential, not citation treatment"),
        evidence,
    });

    (practice_area, precedent_value)
}

// ------------------------------------------------- G5 whole-case ---

/// Whole-case analysis sections (route adds citations, document
/// lists, cache/model metadata).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnalysisSections {
    pub procedural_history: String,
    pub issues: Vec<String>,
    pub arguments: Vec<String>,
    pub orders: Vec<String>,
    pub status: String,
    pub next_steps: Vec<String>,
}

/// Parse + sanitise the LLM's whole-case JSON; empty procedural
/// history rejected (caller falls back to extractive).
pub fn parse_llm_analysis(raw: &str) -> Option<AnalysisSections> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    let v: serde_json::Value = serde_json::from_str(&raw[start..=end]).ok()?;
    let cap = |s: &str, n: usize| s.trim().chars().take(n).collect::<String>();
    let list = |key: &str| -> Vec<String> {
        v[key].as_array().map(|a| {
            a.iter()
                .filter_map(|f| f.as_str().map(|s| cap(s, 500)))
                .filter(|s| !s.is_empty())
                .take(15)
                .collect()
        }).unwrap_or_default()
    };
    let procedural_history = cap(v["procedural_history"].as_str()?, 4000);
    if procedural_history.is_empty() {
        return None;
    }
    Some(AnalysisSections {
        procedural_history,
        issues: list("issues"),
        arguments: list("arguments"),
        orders: list("orders"),
        status: cap(v["status"].as_str().unwrap_or(""), 1000),
        next_steps: list("next_steps"),
    })
}

/// No-LLM whole-case fallback: labelled extractive sections from
/// hearings/status metadata + cited order lines. Issues/
/// arguments are keyword lines from the orders, or honestly
/// "not extracted" — never presented as AI analysis.
pub fn extractive_analysis(
    case: &CourtCase,
    texts: &[(SummaryCitation, String)],
) -> AnalysisSections {
    let cite = |c: &SummaryCitation| format!(
        "[{} · doc {}]",
        c.order_date.as_deref().unwrap_or("undated"),
        c.doc_id.as_deref().unwrap_or("no doc id"),
    );
    let mut history = vec![
        "Extractive analysis (no AI model) — assembled from case metadata and cited order lines.".to_string(),
    ];
    if let Some(d) = case.filing_date.as_ref().or(case.registration_date.as_ref()) {
        history.push(format!("Filed/registered: {d}."));
    }
    let mut hearings: Vec<_> = case.hearings.iter().collect();
    hearings.sort_by(|a, b| a.hearing_date.cmp(&b.hearing_date));
    for h in hearings.iter().take(20) {
        history.push(format!(
            "Hearing {}: {}",
            h.hearing_date.as_deref().or(h.business_date.as_deref()).unwrap_or("undated"),
            h.purpose.as_deref().unwrap_or("purpose not on record"),
        ));
    }
    history.push(format!(
        "{} order(s) on record, {} with text used here.",
        case.documents.len(), texts.len(),
    ));
    let lines_with = |needles: &[&str]| -> Vec<String> {
        let mut out = Vec::new();
        for (citation, text) in texts {
            for line in text.lines() {
                let clean = line.split_whitespace().collect::<Vec<_>>().join(" ");
                let lower = clean.to_lowercase();
                if clean.len() > 20 && needles.iter().any(|n| lower.contains(n)) {
                    out.push(format!("{} {}", clean.chars().take(300).collect::<String>(), cite(citation)));
                    if out.len() >= 5 { return out; }
                }
            }
        }
        out
    };
    let mut issues = lines_with(&["issue", "question whether", "whether the"]);
    if issues.is_empty() {
        issues.push("Not extracted (no AI model) — see the cited orders.".into());
    }
    let mut arguments = lines_with(&["submitted", "argued", "contended", "learned counsel"]);
    if arguments.is_empty() {
        arguments.push("Not extracted (no AI model) — see the cited orders.".into());
    }
    // Chronological order lines, each citing date + doc id.
    let mut chronological: Vec<_> = texts.iter().collect();
    chronological.sort_by(|a, b| a.0.order_date.cmp(&b.0.order_date));
    let orders = chronological.iter().map(|(citation, text)| {
        let first = text.lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .find(|l| l.len() > 3)
            .unwrap_or_default();
        format!(
            "{} (doc {}): {}",
            citation.order_date.as_deref().unwrap_or("undated"),
            citation.doc_id.as_deref().unwrap_or("no doc id"),
            first.chars().take(300).collect::<String>(),
        )
    }).collect();
    let mut status = format!(
        "Status on record: {}.",
        case.status.as_deref().unwrap_or("not on record"),
    );
    if let Some(d) = &case.disposal_nature {
        status.push_str(&format!(" Disposal: {d}."));
    }
    if let Some(d) = &case.last_order_date {
        status.push_str(&format!(" Latest order: {d}."));
    }
    let mut next_steps = Vec::new();
    if let Some(next) = &case.next_hearing_date {
        next_steps.push(format!("Next hearing on record: {next}."));
    }
    if case.last_attempt_outcome.as_deref() == Some("needs_manual") {
        next_steps.push(
            "Official portal needs a manual check (automated fetch could not read it).".into());
    }
    if next_steps.is_empty() {
        next_steps.push("No next step on record — sync or import from the official portal.".into());
    }
    AnalysisSections {
        procedural_history: history.join("\n").chars().take(4000).collect(),
        issues,
        arguments,
        orders,
        status,
        next_steps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_summary_parsed_and_capped() {
        let raw = format!(
            "{{\"summary\": \"{}\", \"headnote\": \"Held: appeal allowed.\", \
             \"key_facts\": [\"Fact one\", \"\", \"{}\"]}}",
            "s".repeat(5000),
            "f".repeat(400)
        );
        let (summary, headnote, facts) = parse_llm_summary(&raw).unwrap();
        assert_eq!(summary.chars().count(), 4000);
        assert_eq!(headnote.as_deref(), Some("Held: appeal allowed."));
        assert_eq!(facts.len(), 2, "empty fact dropped");
        assert_eq!(facts[1].chars().count(), 300);
        assert!(parse_llm_summary("{}").is_none());
        assert!(parse_llm_summary("not json").is_none());
        assert!(parse_llm_summary("{\"summary\": \"  \"}").is_none());
    }

    #[test]
    fn extractive_fallback_is_labelled() {
        let case = CourtCase {
            canonical_key: "NCLT:X:CP:1:2024".into(),
            court_code: "NCLT".into(),
            status: Some("Pending".into()),
            next_hearing_date: Some("2027-02-15".into()),
            last_order_date: Some("2027-01-10".into()),
            ..Default::default()
        };
        let text = "\nIN THE NATIONAL COMPANY LAW TRIBUNAL\n\
                    ABC Pvt Ltd vs XYZ Ltd\nArguments heard in part.\n";
        let (summary, headnote, facts) = extractive_summary(&case, text);
        assert!(summary.starts_with("Extractive summary (no AI model)"), "{summary}");
        assert!(summary.contains("Arguments heard in part."), "{summary}");
        assert!(summary.contains("2027-02-15"), "next date included: {summary}");
        assert!(headnote.unwrap().starts_with("Extractive headnote (no AI model)"));
        assert!(facts.iter().any(|f| f.contains("Pending")));
        assert!(facts.iter().any(|f| f.contains("2027-02-15")));
    }

    #[test]
    fn classifier_practice_area_and_precedent_with_confidence() {
        let case = CourtCase {
            canonical_key: "K".into(), court_code: "ITAT".into(),
            title: Some("Alpha vs Commissioner of Income Tax".into()),
            status: Some("Disposed".into()),
            documents: vec![crate::court_cases::CaseDocument {
                doc_id: Some("d1".into()), source_uri: "s3://b/a.pdf".into(),
                order_date: Some("2024-05-01".into()), content_hash: "d1".into(),
                title: Some("Income-tax appeal order".into()), order_type: Some("final".into()),
            }],
            ..Default::default()
        };
        let texts = vec!["Appeal under the Income Tax Act, 1961. \
            The question of law is answered. Held that the addition \
            under section 68 cannot stand. Appeal allowed.".to_string()];
        let (area, precedent) = classify_case_facets(&case, &texts);
        let area = area.expect("tax inferred");
        assert_eq!(area.value, "tax");
        assert!(area.confidence > 0.6 && area.confidence <= 1.0, "{}", area.confidence);
        assert!(area.provenance.contains("inferred"), "{}", area.provenance);
        assert!(!area.evidence.is_empty());
        let precedent = precedent.expect("precedent inferred");
        assert!(matches!(precedent.value.as_str(), "high" | "medium"), "{}", precedent.value);
        assert!(precedent.provenance.contains("inferred"));

        // No signal = no invented facet.
        let bare = CourtCase {
            canonical_key: "K2".into(), court_code: "HC-DELHI".into(),
            title: Some("Alpha vs Beta".into()), ..Default::default()
        };
        let (area, _) = classify_case_facets(&bare, &[]);
        assert!(area.is_none(), "no keyword/court signal, no practice area");

        // Routine adjournment = low precedent value, honestly labelled.
        let routine = CourtCase {
            canonical_key: "K3".into(), court_code: "HC-DELHI".into(),
            status: Some("Pending".into()), ..Default::default()
        };
        let (_, precedent) = classify_case_facets(
            &routine, &["Matter adjourned. List on the next date.".to_string()]);
        assert_eq!(precedent.unwrap().value, "low");
    }

    #[test]
    fn llm_analysis_parsed_and_extractive_labelled_with_citations() {
        let raw = "{\"procedural_history\":\"Filed 2024.\",\"issues\":[\"Whether tax due\"],\
            \"arguments\":[\"Petitioner: no addition\"],\"orders\":[\"2024-05-01: appeal allowed\"],\
            \"status\":\"Disposed\",\"next_steps\":[\"None on record\"]}";
        let s = parse_llm_analysis(raw).unwrap();
        assert_eq!(s.issues, vec!["Whether tax due"]);
        assert_eq!(s.next_steps.len(), 1);
        assert!(parse_llm_analysis("{}").is_none());
        assert!(parse_llm_analysis("junk").is_none());

        let case = CourtCase {
            canonical_key: "K".into(), court_code: "NCLT".into(),
            status: Some("Pending".into()),
            next_hearing_date: Some("2027-02-15".into()),
            hearings: vec![crate::court_cases::CaseHearing {
                business_date: None, hearing_date: Some("2027-01-10".into()),
                purpose: Some("Arguments".into()), judge: None, cause_list_type: None,
            }],
            ..Default::default()
        };
        let citation = crate::court_cases::SummaryCitation {
            doc_id: Some("d1".into()), chunk_ids: vec![],
            order_date: Some("2027-01-10".into()), title: Some("Order".into()),
        };
        let s = extractive_analysis(&case, &[(
            citation,
            "The issue is whether the petition is maintainable.\n\
             Learned counsel submitted that it is.\nMatter part-heard.".to_string(),
        )]);
        assert!(s.procedural_history.contains("Extractive analysis (no AI model)"),
            "{}", s.procedural_history);
        assert!(s.procedural_history.contains("2027-01-10"));
        assert!(s.issues.iter().any(|i| i.contains("maintainable")), "{:?}", s.issues);
        assert!(s.arguments.iter().any(|a| a.contains("submitted")), "{:?}", s.arguments);
        assert!(s.orders.iter().any(|o| o.contains("2027-01-10") && o.contains("d1")),
            "orders cite date + doc id: {:?}", s.orders);
        assert!(s.status.contains("Pending"));
        assert!(s.next_steps.iter().any(|n| n.contains("2027-02-15")));
    }
}
