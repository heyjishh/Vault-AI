//! Text utilities: name normalization, party matching, date parsing,
//! sentence splitting. All deterministic, std-only.
//!
//! Design rule enforced here: the engine never guesses. A match that is
//! ambiguous produces no edge rather than a wrong one.

use crate::types::SimpleDate;

/// Normalize a case name for comparison: lowercase, collapse punctuation and
/// whitespace, drop honorifics and filler words that vary between citations.
pub fn normalize_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut last_space = true;
    for ch in lower.chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    let trimmed = out.trim();
    // Drop leading "the " and filler tokens that vary between citations.
    let mut tokens: Vec<&str> = trimmed.split(' ').collect();
    while tokens.first().map_or(false, |t| *t == "the") {
        tokens.remove(0);
    }
    tokens.retain(|t| !matches!(*t, "and" | "ors" | "ltd" | "limited" | "pvt"));
    tokens.join(" ")
}

/// Split a case name into (party_a, party_b) on " v. " / " v " / " vs. ".
/// Returns None when the name is not a two-party name.
pub fn split_parties(name: &str) -> Option<(String, String)> {
    let normalized = normalize_name(name);
    for sep in [" v ", " vs "] {
        if let Some(idx) = normalized.find(sep) {
            let a = normalized[..idx].trim().to_string();
            let b = normalized[idx + sep.len()..].trim().to_string();
            if !a.is_empty() && !b.is_empty() {
                return Some((a, b));
            }
        }
    }
    None
}

/// True when two case names denote the same matter, allowing the
/// appellant/respondent swap that happens on appeal: "A v. B" in the trial
/// court becomes "B v. A" in the appellate court. Also true for exact
/// normalized equality (including single-party / short-form names).
pub fn same_matter(a: &str, b: &str) -> bool {
    let na = normalize_name(a);
    let nb = normalize_name(b);
    if na == nb {
        return true;
    }
    if let (Some((a1, a2)), Some((b1, b2))) = (split_parties(a), split_parties(b)) {
        // Exact party match, or the appeal swap.
        if (a1 == b1 && a2 == b2) || (a1 == b2 && a2 == b1) {
            return true;
        }
        // Short-form tolerance: one side may be abbreviated to a surname.
        // Require both parties to match on at least the last token to avoid
        // false positives like "State v. Kumar" matching "State v. Sharma".
        let last = |s: &str| s.split(' ').last().unwrap_or("").to_string();
        let pair_ok = |x1: &str, x2: &str, y1: &str, y2: &str| {
            (x1 == y1 || last(x1) == last(y1)) && (x2 == y2 || last(x2) == last(y2))
        };
        if pair_ok(&a1, &a2, &b1, &b2) || pair_ok(&a1, &a2, &b2, &b1) {
            // Guard: bare "state" on one side must not match any state.
            if a1 == "state" || a2 == "state" || b1 == "state" || b2 == "state" {
                let state_ok = |x: &str, y: &str| x == y;
                return (state_ok(&a1, &b1) && a2 == b2)
                    || (state_ok(&a1, &b2) && a2 == b1)
                    || (state_ok(&a2, &b1) && a1 == b2)
                    || (state_ok(&a2, &b2) && a1 == b1);
            }
            return true;
        }
    }
    false
}

/// Tokenize text into lowercase words (letters/digits), keeping positions.
pub fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Split text into sentences, without breaking on initials ("M.P."), "v.",
/// or common abbreviations ("No.", "Sec.", "Art.", "Anr.").
///
/// A single-letter token counts as an initial only inside a run of initials:
/// the previous word was also a single letter with a period ("M." before
/// "P."), or the next word is a single letter with a period ("P." after
/// "M."). A lone single letter ("held X.") is a sentence end, not an initial.
pub fn split_sentences(text: &str) -> Vec<String> {
    let abbreviations = ["no", "sec", "art", "anr", "ord", "vs", "v"];
    let mut sentences = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        cur.push(ch);
        if ch == '.' || ch == '!' || ch == '?' {
            // Peek ahead: sentence boundary needs whitespace + uppercase,
            // or end of input.
            let mut lookahead = chars.clone();
            let mut spaces = 0;
            while matches!(lookahead.peek(), Some(' ') | Some('\n') | Some('\t')) {
                lookahead.next();
                spaces += 1;
            }
            let next = lookahead.peek().copied();
            // The next whole word, for the initial-run check.
            let mut next_word = String::new();
            for c in lookahead {
                if c.is_whitespace() {
                    break;
                }
                next_word.push(c);
            }
            let boundary = match next {
                None => true,
                Some(n) if spaces > 0 && n.is_uppercase() => true,
                _ => false,
            };
            if boundary {
                // Guard: the token before the period must not be an initial
                // in a run, or a known abbreviation.
                let words_so_far: Vec<&str> = cur.split_whitespace().collect();
                let last_raw = words_so_far.last().copied().unwrap_or("");
                let token = last_raw
                    .trim_end_matches(['.', '!', '?'])
                    .trim_matches(|c: char| !c.is_alphanumeric())
                    .to_lowercase();
                let prev_raw = words_so_far.get(words_so_far.len().saturating_sub(2)).copied().unwrap_or("");
                let prev_clean = prev_raw
                    .trim_end_matches(['.', '!', '?'])
                    .trim_matches(|c: char| !c.is_alphanumeric());
                let prev_is_initial = prev_clean.len() == 1 && prev_raw.ends_with('.');
                let next_clean = next_word
                    .trim_end_matches(['.', '!', '?'])
                    .trim_matches(|c: char| !c.is_alphanumeric());
                let next_is_initial = next_clean.len() == 1 && next_word.ends_with('.');
                let is_initial = token.len() == 1 && (prev_is_initial || next_is_initial);
                if !is_initial && !abbreviations.contains(&token.as_str()) {
                    let s = cur.trim().to_string();
                    if !s.is_empty() {
                        sentences.push(s);
                    }
                    cur.clear();
                }
            }
        }
    }
    let tail = cur.trim().to_string();
    if !tail.is_empty() {
        sentences.push(tail);
    }
    sentences
}

fn month_number(name: &str) -> Option<u32> {
    match name {
        "january" | "jan" => Some(1),
        "february" | "feb" => Some(2),
        "march" | "mar" => Some(3),
        "april" | "apr" => Some(4),
        "may" => Some(5),
        "june" | "jun" => Some(6),
        "july" | "jul" => Some(7),
        "august" | "aug" => Some(8),
        "september" | "sep" | "sept" => Some(9),
        "october" | "oct" => Some(10),
        "november" | "nov" => Some(11),
        "december" | "dec" => Some(12),
        _ => None,
    }
}

/// Parse a date from a short string: "12.03.2021", "12/03/2021",
/// "12 March 2021", "12th March, 2021", "2021-03-12".
pub fn parse_date(text: &str) -> Option<SimpleDate> {
    let t = text.trim().trim_matches(|c| c == ',' || c == '.');
    // ISO form first.
    let parts: Vec<&str> = t.split('-').collect();
    if parts.len() == 3 && parts[0].len() == 4 {
        if let (Ok(y), Ok(m), Ok(d)) = (
            parts[0].parse::<u32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
        ) {
            if (1..=12).contains(&m) && (1..=31).contains(&d) {
                return Some(SimpleDate::new(y, m, d));
            }
        }
    }
    // Numeric d.m.yyyy or d/m/yyyy.
    for sep in ['.', '/'] {
        let p: Vec<&str> = t.split(sep).collect();
        if p.len() == 3 {
            let d = p[0].trim().trim_end_matches(|c: char| !c.is_ascii_digit());
            let y = p[2].trim();
            if let (Ok(d), Ok(m), Ok(y)) = (d.parse::<u32>(), p[1].trim().parse::<u32>(), y.parse::<u32>()) {
                if (1..=12).contains(&m) && (1..=31).contains(&d) && y > 1900 {
                    return Some(SimpleDate::new(y, m, d));
                }
            }
        }
    }
    // "12 March 2021" / "12th March, 2021".
    let toks: Vec<&str> = t.split_whitespace().collect();
    if toks.len() == 3 {
        let d = toks[0].trim_end_matches(|c: char| !c.is_ascii_digit());
        let m = month_number(&toks[1].trim_matches(',').to_lowercase());
        let y = toks[2].trim_matches(',').parse::<u32>().ok();
        if let (Ok(d), Some(m), Some(y)) = (d.parse::<u32>(), m, y) {
            if (1..=31).contains(&d) {
                return Some(SimpleDate::new(y, m, d));
            }
        }
    }
    None
}

/// Find all date mentions in a sentence, as (date, byte_span).
pub fn find_dates(sentence: &str) -> Vec<(SimpleDate, std::ops::Range<usize>)> {
    let mut out = Vec::new();
    let bytes = sentence.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || bytes[i] == b'.'
                    || bytes[i] == b'/'
                    || bytes[i] == b'-')
            {
                i += 1;
            }
            let token = &sentence[start..i];
            if let Some(d) = parse_date(token) {
                out.push((d, start..i));
            }
        } else {
            i += 1;
        }
    }
    // Month-name dates: scan word triples.
    let toks: Vec<&str> = sentence.split_whitespace().collect();
    let mut idx = 0;
    while idx + 2 < toks.len() {
        let joined = format!("{} {} {}", toks[idx], toks[idx + 1], toks[idx + 2]);
        if let Some(d) = parse_date(&joined) {
            // Only add if not already covered by a numeric match.
            if !out.iter().any(|(dd, _)| *dd == d) {
                out.push((d, 0..0));
            }
        }
        idx += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_is_stable() {
        assert_eq!(normalize_name("Smith  v.  Jones"), "smith v jones");
        assert_eq!(normalize_name("The State of U.P. v. Sharma"), "state of u p v sharma");
    }

    #[test]
    fn party_swap_matches_on_appeal() {
        assert!(same_matter("A v. B", "B v. A"));
        assert!(same_matter("Smith v. Jones", "Jones v. Smith"));
        assert!(same_matter("State of U.P. v. Sharma", "Sharma v. State of U.P."));
        assert!(!same_matter("State v. Kumar", "State v. Sharma"));
        assert!(!same_matter("Smith v. Jones", "Smith v. Patel"));
    }

    #[test]
    fn sentence_split_keeps_initials_and_v() {
        let s = split_sentences("In M. P. Sharma v. Satish Chandra, the court held X. We overrule Smith v. Jones. The appeal is allowed.");
        assert_eq!(s.len(), 3, "got: {s:?}");
        assert!(s[1].contains("overrule"));
    }

    #[test]
    fn dates_parse_in_common_forms() {
        assert_eq!(parse_date("12.03.2021"), Some(SimpleDate::new(2021, 3, 12)));
        assert_eq!(parse_date("12/03/2021"), Some(SimpleDate::new(2021, 3, 12)));
        assert_eq!(parse_date("12th March, 2021"), Some(SimpleDate::new(2021, 3, 12)));
        assert_eq!(parse_date("2021-03-12"), Some(SimpleDate::new(2021, 3, 12)));
        assert_eq!(parse_date("not a date"), None);
    }
}
