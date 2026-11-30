//! Deterministic detection over judgment text.
//!
//! Three detectors, all std-only, all conservative (ambiguity yields no edge,
//! never a guessed edge):
//! 1. [`detect_treatments`] — V1-style patterns: a case name near a treatment
//!    verb (12-word window), `(supra)` short forms, verb-following phrases,
//!    sentence-initial operative formulas. Negation creates no edge.
//! 2. [`detect_reversals`] — V2 appellate reversal: "appeal allowed" /
//!    "impugned judgment set aside" / "reversed" / "quashed", linked to the
//!    impugned judgment by appeal number, CNR, party match (including the
//!    appellant/respondent swap), or "impugned judgment dated X".
//! 3. [`detect_slp`] — special leave petitions: a bare dismissal creates NO
//!    edge (dismissal without reasons is not affirmance on the merits); a
//!    dismissal with explicit endorsement creates an Affirmed edge.

use crate::normalize::{normalize_name, same_matter, split_sentences, words};
use crate::types::{EdgeTarget, Judgment, TreatmentEdge, TreatmentKind};

/// A token in a sentence (positions come from enumeration at use sites).
#[derive(Debug, Clone)]
struct Tok {
    lower: String,
    orig: String,
}

fn tokenize(sentence: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    for raw in sentence.split_whitespace() {
        let cleaned: String = raw.chars().filter(|c| c.is_alphanumeric()).collect();
        if cleaned.is_empty() {
            continue;
        }
        toks.push(Tok {
            lower: cleaned.to_lowercase(),
            orig: raw.trim_matches(|c: char| !c.is_alphanumeric()).to_string(),
        });
    }
    toks
}

const TREATMENT_VERBS: &[(&str, TreatmentKind)] = &[
    ("overrule", TreatmentKind::Overruled),
    ("overruled", TreatmentKind::Overruled),
    ("overruling", TreatmentKind::Overruled),
    ("follow", TreatmentKind::Followed),
    ("followed", TreatmentKind::Followed),
    ("following", TreatmentKind::Followed),
    ("distinguish", TreatmentKind::Distinguished),
    ("distinguished", TreatmentKind::Distinguished),
    ("distinguishing", TreatmentKind::Distinguished),
    ("applied", TreatmentKind::Applied),
    ("apply", TreatmentKind::Applied),
    ("applying", TreatmentKind::Applied),
    ("affirm", TreatmentKind::Affirmed),
    ("affirmed", TreatmentKind::Affirmed),
    ("affirming", TreatmentKind::Affirmed),
];

fn verb_kind(word: &str) -> Option<TreatmentKind> {
    TREATMENT_VERBS
        .iter()
        .find(|(v, _)| *v == word)
        .map(|(_, k)| *k)
}

/// True when a verb token is negated or noun-ish: preceded within 4 words by
/// not/never/no, or by "declined to" / "decline to" / "refuse to" / "refused
/// to" / "do not" / "does not" / "did not", or is "the overruling" (noun).
fn is_negated(toks: &[Tok], pos: usize) -> bool {
    let start = pos.saturating_sub(4);
    let window: Vec<&str> = toks[start..pos].iter().map(|t| t.lower.as_str()).collect();
    if window.iter().any(|w| matches!(*w, "not" | "never" | "no")) {
        return true;
    }
    for pair in [
        ("declined", "to"),
        ("decline", "to"),
        ("refuse", "to"),
        ("refused", "to"),
        ("do", "not"),
        ("does", "not"),
        ("did", "not"),
    ] {
        if window.windows(2).any(|w| w == [pair.0, pair.1]) {
            return true;
        }
    }
    // Noun-ish: "the overruling (of ...)".
    if toks[pos].lower == "overruling" && pos > 0 && toks[pos - 1].lower == "the" {
        return true;
    }
    false
}

const NAME_STOP_WORDS: &[&str] = &[
    "held", "that", "the", "court", "wherein", "which", "and", "was", "is", "has", "had", "with",
    "for", "on", "in", "by", "to", "of", "a", "an", "it", "its", "this", "at",
];

/// Extract "A v. B" names from a tokenized sentence, with word indices.
fn extract_case_names(toks: &[Tok]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for (i, tok) in toks.iter().enumerate() {
        if tok.lower != "v" && tok.lower != "vs" {
            continue;
        }
        // Left: up to 3 words back, trimmed of leading stop words.
        let mut left: Vec<String> = Vec::new();
        let mut j = i;
        while j > 0 && left.len() < 3 {
            j -= 1;
            let w = &toks[j].lower;
            // Never swallow a preceding verb into the party name:
            // "We overrule Smith v. Jones" names Smith, not "overrule Smith".
            if verb_kind(w).is_some() || matches!(w.as_str(), "hold" | "holds") {
                break;
            }
            if NAME_STOP_WORDS.contains(&w.as_str()) && left.is_empty() {
                continue;
            }
            if NAME_STOP_WORDS.contains(&w.as_str()) {
                break;
            }
            left.push(toks[j].orig.clone());
        }
        left.reverse();
        // Right: up to 3 words forward, stopping at stop words.
        let mut right: Vec<String> = Vec::new();
        let mut k = i + 1;
        while k < toks.len() && right.len() < 3 {
            let w = &toks[k].lower;
            if NAME_STOP_WORDS.contains(&w.as_str()) {
                break;
            }
            right.push(toks[k].orig.clone());
            k += 1;
        }
        if !left.is_empty() && !right.is_empty() {
            let name = format!("{} v. {}", left.join(" "), right.join(" "));
            out.push((name, i));
        }
    }
    out
}

/// Extract "(supra)" short-form names: "X (supra)" -> X (up to 3 words back).
fn extract_supra_names(sentence: &str, toks: &[Tok]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    if !sentence.to_lowercase().contains("(supra)") {
        return out;
    }
    // Find the token index of the word preceding "(supra)" in the raw text.
    let lower = sentence.to_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower.get(search_from..).and_then(|s| s.find("(supra)")) {
        let abs = search_from + rel;
        let before = sentence.get(..abs).unwrap_or("");
        let words_before: Vec<&str> = before.split_whitespace().collect();
        let mut name_words: Vec<String> = Vec::new();
        for w in words_before.iter().rev().take(3) {
            let clean: String = w.chars().filter(|c| c.is_alphanumeric() || *c == '.').collect();
            if clean.is_empty() {
                break;
            }
            name_words.push(clean);
        }
        name_words.reverse();
        if !name_words.is_empty() {
            // Word index estimate: position among tokens.
            let idx = toks.len().saturating_sub(1);
            out.push((name_words.join(" "), idx));
        }
        search_from = abs + 7;
    }
    out
}

/// Bare names following a verb: "followed ADM Jabalpur" — consecutive
/// capitalized words after the verb (max 3), stopping at lowercase words.
fn extract_bare_name_after_verb(sentence: &str, verb_start: usize) -> Option<String> {
    let rest = &sentence[verb_start..];
    let mut words_after: Vec<String> = Vec::new();
    let mut seen_verb = false;
    for raw in rest.split_whitespace() {
        let clean: String = raw.chars().filter(|c| c.is_alphanumeric() || *c == '.').collect();
        if clean.is_empty() {
            continue;
        }
        if !seen_verb {
            // Skip the verb word itself (first word of rest is the verb).
            seen_verb = true;
            continue;
        }
        // Skip filler words between verb and name.
        if matches!(
            clean.to_lowercase().as_str(),
            "the" | "decision" | "judgment" | "order" | "in" | "of"
        ) {
            continue;
        }
        let first = clean.chars().next().unwrap_or(' ');
        if first.is_uppercase() {
            words_after.push(clean);
            if words_after.len() >= 3 {
                break;
            }
        } else {
            break;
        }
    }
    if words_after.is_empty() {
        None
    } else {
        Some(words_after.join(" "))
    }
}

fn push_edge(
    edges: &mut Vec<TreatmentEdge>,
    target: EdgeTarget,
    kind: TreatmentKind,
    source: &Judgment,
    passage: &str,
    linkage: Option<String>,
) {
    let edge = TreatmentEdge {
        target,
        kind,
        source_doc_id: source.id.clone(),
        source_title: source.case_name.clone(),
        passage: passage.trim().to_string(),
        linkage,
    };
    if !edges.contains(&edge) {
        edges.push(edge);
    }
}

/// V1-style treatment detection over full judgment text.
pub fn detect_treatments(text: &str, source: &Judgment) -> Vec<TreatmentEdge> {
    let mut edges = Vec::new();
    for sentence in split_sentences(text) {
        let toks = tokenize(&sentence);
        let names = extract_case_names(&toks);
        // 1. Name near a treatment verb (12-word window).
        for (vi, tok) in toks.iter().enumerate() {
            let Some(kind) = verb_kind(&tok.lower) else {
                continue;
            };
            if is_negated(&toks, vi) {
                continue;
            }
            for (name, name_idx) in &names {
                let dist = (*name_idx as isize - vi as isize).unsigned_abs();
                if dist <= 12 {
                    push_edge(
                        &mut edges,
                        EdgeTarget::CaseName(name.clone()),
                        kind,
                        source,
                        &sentence,
                        Some("name-near-verb".to_string()),
                    );
                }
            }
            // 2. Verb-following bare name. Rebuild the tail from tokens
            // (never byte-slice across case mappings) to stay panic-free
            // on non-ASCII text.
            if true {
                let tail: Vec<&str> = toks[vi..].iter().map(|t| t.orig.as_str()).collect();
                let tail = tail.join(" ");
                if let Some(bare) = extract_bare_name_after_verb(&tail, 0) {
                    // Avoid re-adding the same name already found as A v. B,
                    // including the bare first party ("Smith" of "Smith v.
                    // Jones") that the capitalized-word scan produces.
                    let bare_norm = normalize_name(&bare);
                    let already_covered = names.iter().any(|(n, _)| {
                        let nn = normalize_name(n);
                        nn == bare_norm || nn.starts_with(&format!("{bare_norm} "))
                    });
                    if !already_covered {
                        push_edge(
                            &mut edges,
                            EdgeTarget::CaseName(bare),
                            kind,
                            source,
                            &sentence,
                            Some("verb-following".to_string()),
                        );
                    }
                }
            }
        }
        // 3. (supra) short forms governed by the sentence's verb.
        for (supra_name, _) in extract_supra_names(&sentence, &toks) {
            for (vi, tok) in toks.iter().enumerate() {
                if let Some(kind) = verb_kind(&tok.lower) {
                    if !is_negated(&toks, vi) {
                        push_edge(
                            &mut edges,
                            EdgeTarget::CaseName(supra_name.clone()),
                            kind,
                            source,
                            &sentence,
                            Some("supra".to_string()),
                        );
                        break;
                    }
                }
            }
        }
        // 4. Sentence-initial operative formula: "accordingly, X stands overruled".
        let lower = sentence.to_lowercase();
        for (phrase, kind) in [
            ("stands overruled", TreatmentKind::Overruled),
            ("stand overruled", TreatmentKind::Overruled),
            ("stands affirmed", TreatmentKind::Affirmed),
            ("stand affirmed", TreatmentKind::Affirmed),
            ("stands reversed", TreatmentKind::Reversed),
            ("stand reversed", TreatmentKind::Reversed),
        ] {
            if let Some(pos) = lower.find(phrase) {
                let before = &sentence[..pos];
                let mut name_words: Vec<String> = Vec::new();
                for w in before.split_whitespace().rev() {
                    let clean: String =
                        w.chars().filter(|c| c.is_alphanumeric() || *c == '.').collect();
                    if clean.is_empty() || clean.to_lowercase() == "accordingly" {
                        if clean.to_lowercase() == "accordingly" {
                            continue;
                        }
                        break;
                    }
                    name_words.push(clean);
                    if name_words.len() >= 4 {
                        break;
                    }
                }
                name_words.reverse();
                if !name_words.is_empty() {
                    push_edge(
                        &mut edges,
                        EdgeTarget::CaseName(name_words.join(" ")),
                        kind,
                        source,
                        &sentence,
                        Some("operative-formula".to_string()),
                    );
                }
                break;
            }
        }
    }
    edges
}

/// Normalize an appeal number for comparison: type + number + year.
fn normalize_appeal_no(text: &str) -> Option<String> {
    let w = words(text);
    // Find "appeal" then optional "no(s)/number", then digits, then "of", then year.
    for (i, word) in w.iter().enumerate() {
        if word == "appeal" || word == "slp" {
            let mut j = i + 1;
            // Optional case-type words (civil / criminal / c / crl).
            let mut typ = String::new();
            if j < w.len() && matches!(w[j].as_str(), "civil" | "criminal" | "c" | "crl") {
                typ = w[j].clone();
                j += 1;
            }
            if j < w.len() && matches!(w[j].as_str(), "no" | "nos" | "number") {
                j += 1;
            }
            if j < w.len() && w[j].chars().all(|c| c.is_ascii_digit()) {
                let num = w[j].clone();
                j += 1;
                if j + 1 < w.len() && w[j] == "of" && w[j + 1].len() == 4 {
                    return Some(format!("{}:{}:{}", typ, num, w[j + 1]));
                }
                return Some(format!("{}:{}", typ, num));
            }
        }
    }
    None
}

/// Extract appeal numbers mentioned in a sentence.
fn extract_appeal_nos(sentence: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = sentence.to_lowercase();
    let mut from = 0;
    while let Some(rel) = lower.get(from..).and_then(|s| s.find("appeal")) {
        let abs = from + rel;
        let window = sentence.get(abs..(abs + 60).min(sentence.len())).unwrap_or("");
        if let Some(n) = normalize_appeal_no(window) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
        from = abs + 6;
    }
    // SLP numbers without the word "appeal".
    if lower.contains("slp") {
        if let Some(n) = normalize_appeal_no(&sentence) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

/// Extract a CNR number mentioned in a sentence ("CNR No. XXXX...").
fn extract_cnr(sentence: &str) -> Option<String> {
    let lower = sentence.to_lowercase();
    let pos = lower.find("cnr")?;
    let rest = sentence.get(pos + 3..).unwrap_or("");
    for raw in rest.split_whitespace() {
        let clean: String = raw.chars().filter(|c| c.is_alphanumeric()).collect();
        if clean.len() == 16 {
            return Some(clean.to_uppercase());
        }
        if matches!(clean.to_lowercase().as_str(), "no" | "number") {
            continue;
        }
        if !clean.is_empty() {
            break;
        }
    }
    None
}

/// Extract an "impugned ... dated D" date from a sentence.
fn extract_impugned_date(sentence: &str) -> Option<crate::types::SimpleDate> {
    let lower = sentence.to_lowercase();
    let imp = lower.find("impugned")?;
    let after = &lower[imp..];
    let dated = after.find("dated")?;
    let window = &after[dated + 5..(dated + 40).min(after.len())];
    // Try numeric dates first.
    for raw in window.split_whitespace().take(3) {
        let clean = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '/');
        if let Some(d) = crate::normalize::parse_date(clean) {
            return Some(d);
        }
    }
    // Month-name dates need three tokens.
    let toks: Vec<&str> = window.split_whitespace().collect();
    if toks.len() >= 3 {
        let joined = format!("{} {} {}", toks[0], toks[1], toks[2]);
        if let Some(d) = crate::normalize::parse_date(&joined) {
            return Some(d);
        }
    }
    None
}

const REVERSAL_NEGATIONS: &[&str] = &[
    "appeal is dismissed",
    "appeal stands dismissed",
    "appeal is disallowed",
    "appeal dismissed",
    "appeals are dismissed",
    "declined to set aside",
    "decline to set aside",
    "declined to reverse",
    "decline to reverse",
    "refuse to interfere",
    "refused to interfere",
    "no interference is called for",
];

fn sentence_has_reversal_outcome(lower: &str) -> bool {
    let has = |p: &str| lower.contains(p);
    // Appeal allowed / succeeds.
    if has("appeal is allowed")
        || has("appeal stands allowed")
        || has("appeal allowed")
        || has("appeal succeeds")
        || has("appeals are allowed")
    {
        return true;
    }
    // Set aside (requires an impugned/judicial object).
    if has("set aside")
        && (has("impugned") || has("judgment") || has("order") || has("decision"))
    {
        return true;
    }
    // Reversed.
    if (has("is reversed") || has("stands reversed") || has("we reverse") || has("reversing"))
        && !has("not reversed")
    {
        return true;
    }
    // Quashed.
    if has("quash") && (has("impugned") || has("order") || has("judgment") || has("decision")) {
        return true;
    }
    false
}

/// V2 appellate-reversal detection. `candidates` are the judgments that could
/// be the impugned one (typically lower judgments in the same matter). When
/// no candidate links but the sentence names a case, a name-based Reversed
/// edge is produced instead. Ambiguous linkage yields no edge.
pub fn detect_reversals(
    text: &str,
    source: &Judgment,
    candidates: &[Judgment],
) -> Vec<TreatmentEdge> {
    let mut edges = Vec::new();
    for sentence in split_sentences(text) {
        let lower = sentence.to_lowercase();
        if REVERSAL_NEGATIONS.iter().any(|n| lower.contains(n)) {
            continue;
        }
        if !sentence_has_reversal_outcome(&lower) {
            continue;
        }
        // Linkage signals, strongest first: appeal no / CNR (4), impugned
        // date (3), party match (2), bare "impugned" with one candidate
        // (1) — but signal 1 ONLY when the sentence names no case at
        // all. When the sentence names a case, the impugned judgment is
        // the named case: an unmatched sole candidate must not inherit
        // the reversal (live misattribution 2026-10-27: a Mehta snippet
        // linked its reversal to an unrelated tax section that happened
        // to be the only cited judgment below the source forum).
        let appeal_nos = extract_appeal_nos(&sentence);
        let cnr = extract_cnr(&sentence);
        let imp_date = extract_impugned_date(&sentence);
        let toks = tokenize(&sentence);
        let names = extract_case_names(&toks);

        let mut best_signal = 0u8;
        let mut best: Vec<&Judgment> = Vec::new();
        // NOTE: a closure cannot hold these borrows (E0521), so linkage
        // scoring is a plain function below, not a closure.
        fn consider<'a>(
            best_signal: &mut u8,
            best: &mut Vec<&'a Judgment>,
            signal: u8,
            cand: &'a Judgment,
        ) {
            if signal > *best_signal {
                *best_signal = signal;
                *best = vec![cand];
            } else if signal == *best_signal && signal > 0 && !best.iter().any(|c| c.id == cand.id) {
                best.push(cand);
            }
        }
        for cand in candidates {
            if cand.id == source.id {
                continue; // a judgment cannot reverse itself
            }
            if let Some(ref ano) = cand.appeal_no {
                if let Some(norm) = normalize_appeal_no(ano) {
                    if appeal_nos.contains(&norm) {
                        consider(&mut best_signal, &mut best, 4, cand);
                    }
                }
            }
            if let (Some(ref c1), Some(ref c2)) = (&cand.cnr, &cnr) {
                if c1.to_uppercase() == *c2 {
                    consider(&mut best_signal, &mut best, 4, cand);
                }
            }
            if let (Some(d1), Some(d2)) = (cand.date, imp_date) {
                if d1 == d2 {
                    consider(&mut best_signal, &mut best, 3, cand);
                }
            }
            for (name, _) in &names {
                if same_matter(name, &cand.case_name) {
                    consider(&mut best_signal, &mut best, 2, cand);
                }
            }
            // Signal 1, guarded: sole candidate + "impugned", but only
            // when the sentence names no case at all (see above).
            if lower.contains("impugned") && candidates.len() == 1 && names.is_empty() {
                consider(&mut best_signal, &mut best, 1, cand);
            }
        }
        if best_signal > 0 && best.len() == 1 {
            let cand = best[0];
            let linkage = match best_signal {
                4 => "appeal-no/cnr",
                3 => "impugned-date",
                2 => "party-match",
                _ => "sole-candidate-impugned",
            };
            push_edge(
                &mut edges,
                EdgeTarget::JudgmentId(cand.id.clone()),
                TreatmentKind::Reversed,
                source,
                &sentence,
                Some(linkage.to_string()),
            );
            continue;
        }
        if best_signal > 0 && best.len() > 1 {
            // Ambiguous linkage: never guess.
            continue;
        }
        // Name-based fallback: the sentence names the reversed case.
        for (name, _) in &names {
            push_edge(
                &mut edges,
                EdgeTarget::CaseName(name.clone()),
                TreatmentKind::Reversed,
                source,
                &sentence,
                Some("name-reversal".to_string()),
            );
        }
    }
    edges
}

/// SLP handling. A bare dismissal creates NO edge: dismissal without reasons
/// is not affirmance on the merits. A dismissal with explicit endorsement
/// ("affirm", "agree with the High Court / impugned judgment") creates an
/// Affirmed edge to the named impugned authority, when one is named.
pub fn detect_slp(text: &str, source: &Judgment) -> Vec<TreatmentEdge> {
    let mut edges = Vec::new();
    for sentence in split_sentences(text) {
        let lower = sentence.to_lowercase();
        let is_slp = lower.contains("special leave petition") || lower.contains("slp");
        if !is_slp {
            continue;
        }
        let dismissed = lower.contains("dismissed") || lower.contains("stands dismissed");
        if !dismissed {
            continue; // leave granted / pending: no treatment edge
        }
        let endorsed = lower.contains("affirm")
            || (lower.contains("agree with")
                && (lower.contains("high court") || lower.contains("impugned")));
        if !endorsed {
            continue; // bare dismissal: not affirmance
        }
        let toks = tokenize(&sentence);
        for (name, _) in extract_case_names(&toks) {
            push_edge(
                &mut edges,
                EdgeTarget::CaseName(name),
                TreatmentKind::Affirmed,
                source,
                &sentence,
                Some("slp-endorsement".to_string()),
            );
        }
    }
    edges
}

/// All detectors combined, deduplicated.
pub fn detect_all(text: &str, source: &Judgment, candidates: &[Judgment]) -> Vec<TreatmentEdge> {
    let mut edges = detect_treatments(text, source);
    edges.extend(detect_reversals(text, source, candidates));
    edges.extend(detect_slp(text, source));
    edges.sort_by(|a, b| {
        format!("{:?}{:?}{}", a.target, a.kind, a.source_doc_id)
            .cmp(&format!("{:?}{:?}{}", b.target, b.kind, b.source_doc_id))
    });
    edges.dedup_by(|a, b| {
        a.target == b.target && a.kind == b.kind && a.source_doc_id == b.source_doc_id
    });
    edges
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Forum;

    fn src() -> Judgment {
        Judgment::new("doc-hc", "Later Judgment", Forum::HighCourt)
    }

    #[test]
    fn v1_overrule_pattern() {
        let edges = detect_treatments("We overrule Smith v. Jones.", &src());
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].kind, TreatmentKind::Overruled);
        assert_eq!(edges[0].target, EdgeTarget::CaseName("Smith v. Jones".to_string()));
    }

    #[test]
    fn v1_negation_creates_no_edge() {
        assert!(detect_treatments("We do not follow Smith v. Jones.", &src()).is_empty());
        assert!(detect_treatments("We declined to overrule Smith v. Jones.", &src()).is_empty());
        assert!(detect_treatments("The overruling of Smith v. Jones was discussed.", &src()).is_empty());
    }

    #[test]
    fn v1_follow_distinguish_apply_affirm() {
        let t = "We follow Smith v. Jones. We distinguish Patel v. Rao. We applied Kumar v. Singh. We affirm Mehta v. Shah.";
        let edges = detect_treatments(t, &src());
        let kinds: Vec<TreatmentKind> = edges.iter().map(|e| e.kind).collect();
        assert!(kinds.contains(&TreatmentKind::Followed), "{kinds:?}");
        assert!(kinds.contains(&TreatmentKind::Distinguished), "{kinds:?}");
        assert!(kinds.contains(&TreatmentKind::Applied), "{kinds:?}");
        assert!(kinds.contains(&TreatmentKind::Affirmed), "{kinds:?}");
    }

    #[test]
    fn v1_supra_and_operative_formula() {
        let t = "M. P. Sharma (supra) was followed by this Court. Accordingly, M. P. Sharma stands overruled.";
        let edges = detect_treatments(t, &src());
        assert!(edges.iter().any(|e| e.kind == TreatmentKind::Followed), "{edges:?}");
        assert!(edges.iter().any(|e| e.kind == TreatmentKind::Overruled), "{edges:?}");
    }

    #[test]
    fn v1_far_verb_does_not_attach() {
        // Verb more than 12 words from the name: no edge.
        let t = "Smith v. Jones was a case about contract damages, foreseeability, remoteness, penalties, notices, deposits, refunds, interest, costs, fees, and timelines, and the court in a later era eventually overruled the principle.";
        let edges = detect_treatments(t, &src());
        assert!(edges.is_empty(), "{edges:?}");
    }

    #[test]
    fn reversal_appeal_allowed_with_party_swap() {
        let mut impugned = Judgment::new("doc-dist", "A v. B", Forum::DistrictCourt);
        impugned.date = crate::normalize::parse_date("12.03.2021");
        let text = "Civil Appeal No. 45 of 2023. The appeal is allowed. The impugned judgment is set aside.";
        // Party swap: appellate caption is "B v. A".
        let text2 = "In B v. A, the appeal is allowed and the impugned judgment dated 12.03.2021 is set aside.";
        let e1 = detect_reversals(text, &src(), &[impugned.clone()]);
        assert!(e1.iter().any(|e| e.kind == TreatmentKind::Reversed), "{e1:?}");
        let e2 = detect_reversals(text2, &src(), &[impugned]);
        assert!(e2.iter().any(|e| e.kind == TreatmentKind::Reversed), "{e2:?}");
        assert_eq!(e2[0].target, EdgeTarget::JudgmentId("doc-dist".to_string()));
    }

    #[test]
    fn reversal_linkage_via_appeal_number() {
        let mut impugned = Judgment::new("doc-dist", "Sharma v. State", Forum::DistrictCourt);
        impugned.appeal_no = Some("Civil Appeal No. 123 of 2024".to_string());
        let text = "In Civil Appeal No. 123 of 2024, the appeal is allowed and the impugned order is set aside.";
        let edges = detect_reversals(text, &src(), &[impugned]);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].linkage.as_deref(), Some("appeal-no/cnr"));
    }

    #[test]
    fn reversal_linkage_via_cnr() {
        let mut impugned = Judgment::new("doc-dist", "Sharma v. State", Forum::DistrictCourt);
        impugned.cnr = Some("UPHC010012342024".to_string());
        let text = "CNR No. UPHC010012342024. The appeal is allowed and the impugned judgment is set aside.";
        let edges = detect_reversals(text, &src(), &[impugned]);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target, EdgeTarget::JudgmentId("doc-dist".to_string()));
    }

    #[test]
    fn reversal_dismissal_is_not_reversal() {
        let impugned = Judgment::new("doc-dist", "A v. B", Forum::DistrictCourt);
        let text = "The appeal is dismissed. The impugned judgment stands.";
        assert!(detect_reversals(text, &src(), &[impugned]).is_empty());
    }

    #[test]
    fn reversal_ambiguous_linkage_yields_no_edge() {
        let a = Judgment::new("doc-1", "A v. B", Forum::DistrictCourt);
        let b = Judgment::new("doc-2", "A v. B", Forum::DistrictCourt);
        // Bare "impugned" with two candidates and no distinguishing signal.
        let text = "The appeal is allowed. The impugned judgment is set aside.";
        let edges = detect_reversals(text, &src(), &[a, b]);
        assert!(edges.is_empty(), "{edges:?}");
    }

    #[test]
    fn reversal_sole_unrelated_candidate_gets_no_judgment_id_edge() {
        // REGRESSION (live autonomous misattribution, 2026-10-27): a
        // "impugned" sentence NAMING Mehta v. Desai, with exactly one cited
        // candidate, used to link the reversal to that sole candidate with
        // no name/party/appeal/date evidence — so an unrelated tax section
        // inherited a civil appeal's reversal. When the sentence names a
        // case, the impugned judgment is the named case; the name-based
        // fallback (CaseName, resolved only on a real match) is the safe
        // route for it, never a JudgmentId edge to an unmatched candidate.
        let unrelated = Judgment::new("doc-s86", "Section 86 IT Act", Forum::Unknown);
        let text =
            "In Mehta v. Desai, the appeal is allowed and the impugned judgment is set aside.";
        let edges = detect_reversals(text, &src(), &[unrelated]);
        assert!(
            edges
                .iter()
                .all(|e| e.target != EdgeTarget::JudgmentId("doc-s86".to_string())),
            "{edges:?}"
        );
    }

    #[test]
    fn reversal_name_fallback_without_candidates() {
        let text = "We reverse Smith v. Jones.";
        let edges = detect_reversals(text, &src(), &[]);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].kind, TreatmentKind::Reversed);
    }

    #[test]
    fn slp_bare_dismissal_is_not_affirmance() {
        let t = "The special leave petition is dismissed.";
        assert!(detect_slp(t, &src()).is_empty());
        let t2 = "SLP dismissed in limine.";
        assert!(detect_slp(t2, &src()).is_empty());
    }

    #[test]
    fn slp_endorsement_is_affirmance() {
        let t = "The special leave petition is dismissed. We affirm the judgment in Smith v. Jones.";
        // The endorsement lives in the second sentence, which has no SLP
        // marker, so no edge is expected from the SLP detector alone.
        assert!(detect_slp(t, &src()).is_empty());
        let t2 = "The special leave petition is dismissed as we affirm Smith v. Jones.";
        let edges = detect_slp(t2, &src());
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].kind, TreatmentKind::Affirmed);
    }

    #[test]
    fn self_reversal_is_impossible() {
        let me = src();
        let text = "The appeal is allowed. The impugned judgment is set aside.";
        let me2 = me.clone();
        let edges = detect_reversals(text, &me, &[me2]);
        assert!(edges.is_empty());
    }
}
