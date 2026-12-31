//! Order-date proposal parsing (split from routes/cases.rs,
//! A14): pure text -> (outcome, next date, match score) plus the
//! LLM answer sanitiser. No state, no writes — a human confirms
//! any proposal before it becomes a hearing.

use chrono::{DateTime, Utc};

use crate::cases::ist_date;

/// Head + tail of the order text for the LLM: the operative part
/// (outcome, next date) is at the END of a long order, so reading
/// only the first 12k chars misses exactly what matters.
pub(crate) fn order_excerpt(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 12_000 {
        return text.to_string();
    }
    let head: String = chars[..6_000].iter().collect();
    let tail: String = chars[chars.len() - 6_000..].iter().collect();
    format!("{head}\n…\n{tail}")
}

/// A proposed next date must be a plausible future listing: not
/// before today (IST), not more than ~5 years out. Applies to
/// LLM and deterministic proposals alike.
pub(crate) fn sane_next_date(date: chrono::NaiveDate, today: chrono::NaiveDate) -> bool {
    date >= today && date <= today + chrono::Duration::days(5 * 366)
}

/// Parse + sanitise the LLM's JSON answer: outcome capped at 300
/// chars (like the deterministic disposition), date sanity-checked
/// instead of trusted, confidence clamped.
pub(crate) fn parse_llm_proposal(
    raw: &str,
    today: chrono::NaiveDate,
) -> Option<(Option<String>, Option<DateTime<Utc>>, f64)> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    let v: serde_json::Value = serde_json::from_str(&raw[start..=end]).ok()?;
    let outcome = v["outcome"].as_str().map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(300).collect());
    let next_date = v["next_date"].as_str().and_then(|s| {
        chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()
            .or_else(|| DateTime::parse_from_rfc3339(s.trim()).ok()
                .map(|d| ist_date(d.with_timezone(&Utc))))
    }).filter(|d| sane_next_date(*d, today)).map(order_date_to_utc);
    if outcome.is_none() && next_date.is_none() {
        return None;
    }
    let confidence = v["confidence"].as_f64().unwrap_or(0.7).clamp(0.0, 1.0);
    Some((outcome, next_date, confidence))
}

/// Court dates carry no time in orders; propose 10:30 IST (05:00
/// UTC, the usual court start) — the human edits it on confirm.
fn order_date_to_utc(d: chrono::NaiveDate) -> DateTime<Utc> {
    d.and_hms_opt(5, 0, 0).unwrap().and_utc()
}

/// Deterministic scan: every date in the text, scored by the
/// listing language just before it ("list on", "adjourned to",
/// "next date" …). No keyword = low confidence, never presented
/// as certain. Outcome is the disposition sentence when present.
pub(crate) fn extract_order_proposal(text: &str) -> (Option<String>, Option<DateTime<Utc>>, f64) {
    let today = ist_date(Utc::now());
    let mut best: Option<(f64, chrono::NaiveDate)> = None;
    for (pos, date) in find_dates(text) {
        if !sane_next_date(date, today) {
            continue;
        }
        // Keyword window from the ORIGINAL text, sliced only on a
        // char boundary: order text is untrusted and routinely
        // Hindi/accented — a raw byte slice panics mid-character.
        let mut start = pos.saturating_sub(90);
        while start > 0 && !text.is_char_boundary(start) {
            start -= 1;
        }
        let window = text[start..pos].to_lowercase();
        let window = window.as_str();
        let score = if window.contains("next date") {
            0.95
        } else if [
            "list on", "listed on", "adjourned to", "adjourn to", "post on",
            "put up on", "fixed for", "hearing on", "renotify", "come up on",
            "listed for", "post for",
        ].iter().any(|k| window.contains(k)) {
            0.85
        } else if window.contains("adjourn") {
            0.75
        } else {
            0.4
        };
        let better = match best {
            None => true,
            Some((s, d)) => score > s || (score == s && date < d),
        };
        if better {
            best = Some((score, date));
        }
    }
    let outcome = disposition_sentence(text);
    match best {
        Some((score, date)) => (outcome, Some(order_date_to_utc(date)), score),
        None => (outcome, None, 0.0),
    }
}

fn disposition_sentence(text: &str) -> Option<String> {
    text.split(['.', ';', '\n'])
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        // Last match: an order's operative outcome is at its end.
        .filter(|s| {
            let l = s.to_lowercase();
            s.len() > 8 && [
                "adjourned", "disposed", "allowed", "dismissed", "granted",
                "part-heard", "part heard", "arguments heard", "reserved",
            ].iter().any(|k| l.contains(k))
        })
        .last()
        .map(|s| s.chars().take(300).collect())
}

/// All dates in `text` with byte position: numeric d/m/Y (`.`, `/`
/// or `-` separated, Indian order) and month-name both ways
/// ("12 March 2027", "March 12, 2027", "12th March 2027").
fn find_dates(text: &str) -> Vec<(usize, chrono::NaiveDate)> {
    // Alphanumeric tokens with byte positions.
    let mut toks: Vec<(usize, usize, String)> = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in text.char_indices() {
        if c.is_alphanumeric() {
            start.get_or_insert(i);
        } else if let Some(s) = start.take() {
            toks.push((s, i, text[s..i].to_lowercase()));
        }
    }
    if let Some(s) = start {
        toks.push((s, text.len(), text[s..].to_lowercase()));
    }
    let num = |t: &str| -> Option<i64> {
        let t = t.strip_suffix("st").or_else(|| t.strip_suffix("nd"))
            .or_else(|| t.strip_suffix("rd")).or_else(|| t.strip_suffix("th"))
            .unwrap_or(t);
        t.parse().ok()
    };
    let month = |t: &str| -> Option<u32> {
        // First 3 BYTES only when they are a char boundary: a
        // multi-byte token (éé, Hindi) is not a month name.
        Some(match t.get(..3).unwrap_or("") {
            "jan" => 1, "feb" => 2, "mar" => 3, "apr" => 4, "may" => 5,
            "jun" => 6, "jul" => 7, "aug" => 8, "sep" => 9, "oct" => 10,
            "nov" => 11, "dec" => 12, _ => return None,
        })
    };
    let valid = |y: i64, m: i64, d: i64| -> Option<chrono::NaiveDate> {
        if !(2020..=2100).contains(&y) || !(1..=12).contains(&m) {
            return None;
        }
        chrono::NaiveDate::from_ymd_opt(y as i32, m as u32, d as u32)
    };
    let mut out = Vec::new();
    for i in 0..toks.len() {
        let (pos, _, ref t) = toks[i];
        // Numeric d<sep>m<sep>Y: separators are single ./- chars.
        if i + 2 < toks.len() {
            let sep = |a: usize, b: usize| {
                let s = &text[toks[a].1..toks[b].0];
                s.len() == 1 && matches!(s, "." | "/" | "-")
            };
            if sep(i, i + 1) && sep(i + 1, i + 2) {
                if let (Some(d), Some(m), Some(y)) =
                    (num(t), num(&toks[i + 1].2), num(&toks[i + 2].2))
                {
                    if toks[i + 2].2.len() == 4 {
                        if let Some(date) = valid(y, m, d) {
                            out.push((pos, date));
                            continue;
                        }
                    }
                }
            }
        }
        // Month-name: "12 March 2027" or "March 12 2027".
        if let Some(m) = month(t) {
            let prev = i.checked_sub(1).and_then(|j| num(&toks[j].2));
            let next = toks.get(i + 1).and_then(|x| num(&x.2));
            let after = toks.get(i + 2).and_then(|x| num(&x.2));
            let date = match (prev, next, after) {
                (Some(d), Some(y), _) if (2020..=2100).contains(&y) => valid(y, m as i64, d),
                (_, Some(d), Some(y)) => valid(y, m as i64, d),
                _ => None,
            };
            if let Some(date) = date {
                out.push((pos, date));
            }
        }
    }
    out
}

