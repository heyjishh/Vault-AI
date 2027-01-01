//! Case summary/headnote (Phase E): pure parsing + extractive
//! fallback. Generation/cache/quota live in routes/court_cases.rs,
//! following the order-proposal LLM pattern.

use crate::court_cases::CourtCase;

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
}
