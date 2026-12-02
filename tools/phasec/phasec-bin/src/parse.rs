//! Truncation-tolerant parser for merged-record extraction outputs
//! (Appendix A schema: {"items":[{"id":"c1","e":[[..]],"r":[[..]],"kw":[..]}]}).
//!
//! Ported from the Phase B gate parsers:
//! - strip_reasoning / repair_escapes / candidate-span strategy:
//!   tools/batch_gates/gates-bin/src/main.rs (parse_merged,
//!   strip_reasoning, repair_escapes) and the lenient model in
//!   tools/batch_gates/score_outputs.py (parse_merged accepts a dict
//!   whose "items" is a list, including an empty one).
//!
//! Two deliberate departures from the gates Rust parser:
//! - An empty items array is Ok(empty): a record whose chunks are all
//!   non-substantive legitimately extracts nothing. The gates parser
//!   rejected empty items; production must not (it would send every
//!   boilerplate record to fallback forever).
//! - Truncated output is salvaged item-by-item (complete item objects
//!   recovered by string-aware brace matching) instead of failing
//!   the whole record, per the plan's local-JSON-repair lever.

use serde_json::Value;

/// One chunk's extraction from a merged record.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedItem {
    pub id: String,
    /// (name, kind); kind may be "" when the model emitted a bare name.
    pub e: Vec<(String, String)>,
    /// (subject, predicate, object).
    pub r: Vec<(String, String, String)>,
    pub kw: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParseOutcome {
    /// Well-formed output; every item valid. Missing chunk ids in an
    /// Ok outcome are deliberate omissions (empty extraction).
    Ok(Vec<ParsedItem>),
    /// Usable items recovered, but the output was damaged (truncation,
    /// malformed/duplicate/unknown items). Missing chunk ids here
    /// mean "unknown", not "empty" — they go to fallback.
    Salvaged(Vec<ParsedItem>, String),
    /// Nothing usable.
    Failed(String),
}

impl ParseOutcome {
    pub fn items(&self) -> &[ParsedItem] {
        match self {
            ParseOutcome::Ok(items) | ParseOutcome::Salvaged(items, _) => items,
            ParseOutcome::Failed(_) => &[],
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, ParseOutcome::Ok(_))
    }
}

/// Expected chunk ids for a record of `n` chunks: c1..cN.
pub fn expected_ids(n: usize) -> Vec<String> {
    (1..=n).map(|i| format!("c{i}")).collect()
}

/// Which expected ids are absent from `items`, and whether the set
/// is complete.
pub fn completeness(items: &[ParsedItem], expected: usize) -> (Vec<String>, bool) {
    let present: std::collections::HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
    let missing: Vec<String> = expected_ids(expected)
        .into_iter()
        .filter(|id| !present.contains(id.as_str()))
        .collect();
    let complete = missing.is_empty();
    (missing, complete)
}

/// Per-chunk disposition after parsing one record's output.
///
/// Decision rule (documented contract with apply.rs):
/// - Ok: ids present carry their extraction; absent ids are empty
///   extractions (the model saw the chunk and deliberately omitted
///   it per the prompt's "omit empty" rule).
/// - Salvaged: present ids carry their extraction; absent ids are
///   UNKNOWN (truncation/damage may have eaten them) and must go to
///   single-chunk fallback.
/// - Failed: every chunk goes to fallback.
#[derive(Debug, Clone, PartialEq)]
pub enum ChunkDisposition {
    Extracted(ParsedItem),
    Empty,
    NeedsFallback(String),
}

pub fn dispositions(outcome: &ParseOutcome, expected: usize) -> Vec<(String, ChunkDisposition)> {
    let mut by_id: std::collections::HashMap<&str, &ParsedItem> = std::collections::HashMap::new();
    for item in outcome.items() {
        by_id.entry(item.id.as_str()).or_insert(item);
    }
    expected_ids(expected)
        .into_iter()
        .map(|id| {
            let d = match outcome {
                ParseOutcome::Ok(_) => match by_id.get(id.as_str()) {
                    Some(item) => ChunkDisposition::Extracted((*item).clone()),
                    None => ChunkDisposition::Empty,
                },
                ParseOutcome::Salvaged(_, reason) => match by_id.get(id.as_str()) {
                    Some(item) => ChunkDisposition::Extracted((*item).clone()),
                    None => ChunkDisposition::NeedsFallback(format!(
                        "missing from salvaged output ({reason})"
                    )),
                },
                ParseOutcome::Failed(reason) => {
                    ChunkDisposition::NeedsFallback(format!("record parse failed ({reason})"))
                }
            };
            (id, d)
        })
        .collect()
}

/// Parse one merged-record output. `expected_chunks` is the record's
/// chunk count (ids c1..cN are the only valid item ids).
pub fn parse_merged_output(text: &str, expected_chunks: usize) -> ParseOutcome {
    let cleaned = clean_output(text);
    if cleaned.trim().is_empty() {
        return ParseOutcome::Failed("empty output".to_string());
    }
    let expected: std::collections::HashSet<String> =
        expected_ids(expected_chunks).into_iter().collect();

    // Strict path: locate the JSON span and parse it whole.
    if let Some(span) = json_span(&cleaned) {
        for cand in [span.clone(), repair_escapes(&span)] {
            if let Ok(value) = serde_json::from_str::<Value>(&cand) {
                return outcome_from_value(value, &expected);
            }
        }
    }

    // Salvage path: recover complete item objects from the items
    // array even when the enclosing JSON is truncated or damaged.
    let salvaged = salvage_items(&cleaned);
    let mut notes: Vec<String> = Vec::new();
    let mut items: Vec<ParsedItem> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dropped = 0usize;
    for raw in &salvaged {
        match coerce_item(raw) {
            Some(item) if expected.contains(&item.id) => {
                if seen.insert(item.id.clone()) {
                    items.push(item);
                } else {
                    notes.push(format!("duplicate item id {}", item.id));
                }
            }
            Some(item) => notes.push(format!("unknown item id {}", item.id)),
            None => dropped += 1,
        }
    }
    if dropped > 0 {
        notes.push(format!("{dropped} malformed item(s) dropped"));
    }
    if items.is_empty() {
        if salvaged.is_empty() {
            return ParseOutcome::Failed("no JSON object or items array found".to_string());
        }
        return ParseOutcome::Failed(format!(
            "no usable items salvaged ({})",
            notes.join("; ")
        ));
    }
    notes.insert(0, format!("truncated/damaged JSON: salvaged {} item(s)", items.len()));
    ParseOutcome::Salvaged(items, notes.join("; "))
}

/// Turn a successfully parsed JSON value into an outcome, applying
/// lenient per-item coercion. Any coercion loss (malformed item,
/// duplicate id, unknown id) downgrades Ok to Salvaged.
fn outcome_from_value(value: Value, expected: &std::collections::HashSet<String>) -> ParseOutcome {
    let raw_items: Vec<Value> = match &value {
        Value::Object(map) => match map.get("items") {
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return ParseOutcome::Failed("\"items\" is not an array".to_string()),
            None => return ParseOutcome::Failed("no \"items\" key".to_string()),
        },
        // A bare array is off-schema but unambiguous: salvage it.
        Value::Array(items) => items.clone(),
        _ => return ParseOutcome::Failed("top-level JSON is not an object".to_string()),
    };
    let bare_array = matches!(value, Value::Array(_));

    let mut notes: Vec<String> = Vec::new();
    if bare_array {
        notes.push("bare items array (no enclosing object)".to_string());
    }
    let mut items: Vec<ParsedItem> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dropped = 0usize;
    for raw in &raw_items {
        match coerce_item(raw) {
            Some(item) if expected.contains(&item.id) => {
                if seen.insert(item.id.clone()) {
                    items.push(item);
                } else {
                    notes.push(format!("duplicate item id {}", item.id));
                }
            }
            Some(item) => notes.push(format!("unknown item id {}", item.id)),
            None => dropped += 1,
        }
    }
    if dropped > 0 {
        notes.push(format!("{dropped} malformed item(s) dropped"));
    }
    if notes.is_empty() {
        ParseOutcome::Ok(items)
    } else {
        ParseOutcome::Salvaged(items, notes.join("; "))
    }
}

/// Lenient per-item coercion (score_outputs.py model): an item needs
/// a string id; e entries are [name, kind?] with len >= 1 (a bare
/// string entry coerces to (name, "")); r entries need exactly 3
/// elements; kw entries coerce to strings. Malformed entries inside
/// an item are skipped, not fatal to the item.
fn coerce_item(raw: &Value) -> Option<ParsedItem> {
    let obj = raw.as_object()?;
    let id = obj.get("id")?.as_str()?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let mut item = ParsedItem { id, ..Default::default() };
    if let Some(Value::Array(entries)) = obj.get("e") {
        for entry in entries {
            match entry {
                Value::Array(parts) if !parts.is_empty() => {
                    if let Some(name) = as_text(&parts[0]) {
                        let kind = parts.get(1).and_then(as_text).unwrap_or_default();
                        item.e.push((name, kind));
                    }
                }
                Value::String(name) if !name.trim().is_empty() => {
                    item.e.push((name.clone(), String::new()));
                }
                Value::Object(m) => {
                    if let Some(name) = m.get("name").and_then(as_text) {
                        let kind = m
                            .get("kind")
                            .or_else(|| m.get("type"))
                            .and_then(as_text)
                            .unwrap_or_default();
                        item.e.push((name, kind));
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(Value::Array(entries)) = obj.get("r") {
        for entry in entries {
            if let Value::Array(parts) = entry {
                if parts.len() == 3 {
                    if let (Some(s), Some(p), Some(o)) =
                        (as_text(&parts[0]), as_text(&parts[1]), as_text(&parts[2]))
                    {
                        item.r.push((s, p, o));
                    }
                }
            }
        }
    }
    if let Some(Value::Array(entries)) = obj.get("kw") {
        for entry in entries {
            if let Some(kw) = as_text(entry) {
                if !kw.trim().is_empty() {
                    item.kw.push(kw);
                }
            }
        }
    }
    Some(item)
}

fn as_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Strip reasoning wrappers and markdown fences, then trim.
/// Ported from gates strip_reasoning + parse_merged's fence handling,
/// extended to reasoning blocks that do not start the output
/// (vLLM reasoning parsers can leave them mid-stream).
fn clean_output(text: &str) -> String {
    let mut t = text.trim().to_string();
    for (open, close) in [("<reasoning>", "</reasoning>"), ("<think>", "</think>")] {
        loop {
            let Some(start) = t.find(open) else { break };
            let Some(end_rel) = t[start..].find(close) else { break };
            let end = start + end_rel + close.len();
            t = format!("{}{}", &t[..start], &t[end..]);
        }
        // Unterminated reasoning opener at the head: drop it; the
        // JSON span search below still finds the object if present.
        if let Some(rest) = t.strip_prefix(open) {
            t = rest.to_string();
        }
    }
    let t = t.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .unwrap_or(t);
    let t = t.strip_suffix("```").unwrap_or(t).trim();
    t.to_string()
}

/// The first balanced {...} span (string-aware), or None. Stronger
/// than the gates' rfind('}') span: trailing prose after the JSON
/// cannot corrupt the candidate.
fn json_span(t: &str) -> Option<String> {
    let start = t.find('{')?;
    let end = match_brace(t, start)?;
    Some(t[start..=end].to_string())
}

/// Index of the '}' matching the '{' at `start`, string- and
/// escape-aware. None when truncated (no match before EOF).
fn match_brace(t: &str, start: usize) -> Option<usize> {
    let bytes = t.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Recover complete item objects from a damaged items array: find
/// `"items"`, then its '[', then scan top-level objects by brace
/// matching. Objects cut off by truncation are skipped.
fn salvage_items(t: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(items_at) = t.find("\"items\"") else { return out };
    let Some(bracket_rel) = t[items_at..].find('[') else { return out };
    let mut i = items_at + bracket_rel + 1;
    let bytes = t.as_bytes();
    while i < bytes.len() {
        // Skip separators/whitespace between items.
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | b',') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b']' {
            break;
        }
        if bytes[i] != b'{' {
            break;
        }
        let Some(end) = match_brace(t, i) else { break }; // truncated tail item
        let obj_text = &t[i..=end];
        if let Ok(v) = serde_json::from_str::<Value>(obj_text)
            .or_else(|_| serde_json::from_str::<Value>(&repair_escapes(obj_text)))
        {
            out.push(v);
        }
        i = end + 1;
    }
    out
}

/// Escape repair, ported verbatim from gates repair_escapes:
/// backslashes not starting a valid JSON escape are doubled.
fn repair_escapes(s: &str) -> String {
    const VALID: &str = "\"\\/bfnrtu";
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some(&n) if VALID.contains(n) => {
                    out.push(c);
                    out.push(chars.next().unwrap_or(n));
                }
                _ => out.push_str("\\\\"),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_ok() {
        let out = parse_merged_output(
            r#"{"items":[{"id":"c1","e":[["Section 86","SECTION"]],"r":[["Court","APPLIES_SECTION","Section 86"]],"kw":["savings clause"]},{"id":"c2","e":[],"r":[],"kw":[]}]}"#,
            2,
        );
        match out {
            ParseOutcome::Ok(items) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].e, vec![("Section 86".into(), "SECTION".into())]);
                assert_eq!(items[0].r.len(), 1);
                assert_eq!(items[0].kw, vec!["savings clause".to_string()]);
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn empty_items_is_ok() {
        // Gates Rust rejected this; production accepts it.
        let out = parse_merged_output(r#"{"items":[]}"#, 5);
        assert!(matches!(out, ParseOutcome::Ok(ref items) if items.is_empty()));
    }

    #[test]
    fn truncated_salvage_recovers_complete_items_and_flags_missing() {
        let truncated = r#"{"items":[{"id":"c1","e":[["A","PARTY"]],"kw":["x"]},{"id":"c2","e":[["B","COURT"]],"r":[["B","HELD_AGAINST","A"]]},{"id":"c3","e":[["C","STATUTE"#;
        let out = parse_merged_output(truncated, 5);
        match &out {
            ParseOutcome::Salvaged(items, reason) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].id, "c1");
                assert_eq!(items[1].id, "c2");
                assert!(reason.contains("salvaged 2"), "{reason}");
            }
            other => panic!("expected Salvaged, got {other:?}"),
        }
        let (missing, complete) = completeness(out.items(), 5);
        assert_eq!(missing, vec!["c3", "c4", "c5"]);
        assert!(!complete);
        // Salvaged + missing -> fallback for the missing chunks.
        let d = dispositions(&out, 5);
        assert!(matches!(d[0].1, ChunkDisposition::Extracted(_)));
        assert!(matches!(d[2].1, ChunkDisposition::NeedsFallback(_)));
    }

    #[test]
    fn garbage_fails() {
        assert!(matches!(
            parse_merged_output("The court held that the appeal fails.", 5),
            ParseOutcome::Failed(_)
        ));
        assert!(matches!(parse_merged_output("", 5), ParseOutcome::Failed(_)));
        assert!(matches!(
            parse_merged_output(r#"{"nope": true}"#, 5),
            ParseOutcome::Failed(_)
        ));
    }

    #[test]
    fn duplicate_ids_first_wins_and_salvages() {
        let out = parse_merged_output(
            r#"{"items":[{"id":"c1","kw":["first"]},{"id":"c1","kw":["second"]}]}"#,
            2,
        );
        match out {
            ParseOutcome::Salvaged(items, reason) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kw, vec!["first".to_string()]);
                assert!(reason.contains("duplicate"), "{reason}");
            }
            other => panic!("expected Salvaged, got {other:?}"),
        }
    }

    #[test]
    fn unknown_ids_dropped_and_salvage() {
        let out = parse_merged_output(
            r#"{"items":[{"id":"c9","kw":["ghost"]},{"id":"c1","kw":["real"]}]}"#,
            5,
        );
        match out {
            ParseOutcome::Salvaged(items, reason) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].id, "c1");
                assert!(reason.contains("unknown item id c9"), "{reason}");
            }
            other => panic!("expected Salvaged, got {other:?}"),
        }
    }

    #[test]
    fn reasoning_and_fences_stripped() {
        let raw = "<think>Let me extract entities {\"not\": \"json\"} carefully.</think>\n```json\n{\"items\":[{\"id\":\"c1\",\"kw\":[\"k\"]}]}\n```";
        let out = parse_merged_output(raw, 1);
        assert!(matches!(out, ParseOutcome::Ok(ref items) if items.len() == 1), "{out:?}");
        let raw2 = "<reasoning>brief</reasoning>{\"items\":[]}";
        assert!(matches!(parse_merged_output(raw2, 3), ParseOutcome::Ok(_)));
    }

    #[test]
    fn escape_repair_recovers_bad_escapes() {
        // \s is not a valid JSON escape (model wrote a Windows-ish path).
        let raw = r#"{"items":[{"id":"c1","kw":["C:\section 86"]}]}"#;
        let out = parse_merged_output(raw, 1);
        match out {
            ParseOutcome::Ok(items) => {
                assert_eq!(items[0].kw, vec![r"C:\section 86".to_string()]);
            }
            other => panic!("expected Ok after repair, got {other:?}"),
        }
    }

    #[test]
    fn lenient_coercion() {
        // e entry with len 1, bare-string e entry, r entry with wrong
        // arity skipped, numeric kw coerced.
        let raw = r#"{"items":[{"id":"c1","e":[["OnlyName"],"BareName",["Bad",1,2]],"r":[["A","PRED"],["A","CITES","B"]],"kw":[42,"term"]}]}"#;
        let out = parse_merged_output(raw, 1);
        match out {
            ParseOutcome::Ok(items) => {
                assert_eq!(items[0].e.len(), 3);
                assert_eq!(items[0].e[0], ("OnlyName".into(), String::new()));
                assert_eq!(items[0].e[1], ("BareName".into(), String::new()));
                assert_eq!(items[0].r.len(), 1);
                assert_eq!(items[0].kw, vec!["42".to_string(), "term".to_string()]);
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn completeness_rule_ok_missing_is_empty_accept() {
        // Well-formed JSON omitting c2: deliberate omission -> Empty.
        let out = parse_merged_output(r#"{"items":[{"id":"c1","kw":["x"]}]}"#, 2);
        assert!(out.is_ok());
        let d = dispositions(&out, 2);
        assert!(matches!(d[0].1, ChunkDisposition::Extracted(_)));
        assert!(matches!(d[1].1, ChunkDisposition::Empty));
        let (missing, complete) = completeness(out.items(), 2);
        assert_eq!(missing, vec!["c2"]);
        assert!(!complete);
    }

    #[test]
    fn failed_outcome_sends_all_to_fallback() {
        let out = parse_merged_output("not json at all", 3);
        let d = dispositions(&out, 3);
        assert!(d.iter().all(|(_, disp)| matches!(disp, ChunkDisposition::NeedsFallback(_))));
    }

    #[test]
    fn trailing_prose_after_json_is_tolerated() {
        let raw = "{\"items\":[{\"id\":\"c1\",\"kw\":[\"a\"]}]} Hope this helps!";
        let out = parse_merged_output(raw, 1);
        assert!(matches!(out, ParseOutcome::Ok(ref items) if items.len() == 1), "{out:?}");
    }
}
