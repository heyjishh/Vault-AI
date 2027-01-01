//! G2: public cause-list ingest (P1 forums: SC, Bombay/Delhi/
//! Allahabad/Madras/Telangana HC, NCLT, ITAT).
//!
//! Input is extracted cause-list TEXT (operator posts text taken
//! from the public PDF, or the rate-limited HTTPS fetch returns
//! text/HTML). No captcha automation, no vendor, no bulk crawl:
//! one list per bench per day, fetched at most once per adapter
//! rate-limit window, size-capped, host pinned to the adapter.
//!
//! A matched entry becomes a CaseDelta through the existing
//! apply_delta path: hearing deduped, next-date change writes a
//! change-event alert and a PENDING hearing proposal per linked
//! matter — never a silent calendar write. Fuzzy matches below
//! the apply threshold are reported for review, not applied.
//!
//! Adapter URL templates are UNVERIFIED live (url_verified=false):
//! they name the official portal + cause-list path shape for the
//! operator to confirm/correct per bench before enabling fetch;
//! posted-text ingest needs no URL at all.

use serde::Serialize;

use crate::court_cases::{normalize_case_type, normalize_name, CaseHearing, CourtCase};
use crate::court_sync::CaseDelta;

#[derive(Debug, Clone, Serialize)]
pub struct CauseListAdapter {
    pub id: &'static str,
    /// court_cases.court_code this forum's cases carry.
    pub forum: &'static str,
    /// Principal bench code (registry); lists are per bench, the
    /// matcher is forum-level because bench_code forms vary.
    pub bench: &'static str,
    /// Parser family: sc | hc | nclt | itat.
    pub family: &'static str,
    /// Public cause-list URL template; `{date}` = YYYY-MM-DD.
    pub url_template: &'static str,
    /// False until an operator confirms the template live.
    pub url_verified: bool,
    pub terms_note: &'static str,
    /// Minimum seconds between fetches for this adapter.
    pub rate_limit_secs: u64,
}

const TERMS: &str = "Public cause list published for litigant information: fetch at most once daily per bench, respect the site's terms/robots, no bulk redistribution, stop on captcha/login wall (operator posts extracted text instead).";

pub const ADAPTERS: &[CauseListAdapter] = &[
    CauseListAdapter { id: "sc", forum: "SC", bench: "SC:PB", family: "sc",
        url_template: "https://www.sci.gov.in/cause-list/{date}", url_verified: false,
        terms_note: TERMS, rate_limit_secs: 3600 },
    CauseListAdapter { id: "hc-bombay", forum: "HC-BOMBAY", bench: "HC-BOMBAY:1", family: "hc",
        url_template: "https://bombayhighcourt.nic.in/cause-list/{date}", url_verified: false,
        terms_note: TERMS, rate_limit_secs: 3600 },
    CauseListAdapter { id: "hc-delhi", forum: "HC-DELHI", bench: "HC-DELHI:1", family: "hc",
        url_template: "https://delhihighcourt.nic.in/cause-list/{date}", url_verified: false,
        terms_note: TERMS, rate_limit_secs: 3600 },
    CauseListAdapter { id: "hc-allahabad", forum: "HC-ALLAHABAD", bench: "HC-ALLAHABAD:1", family: "hc",
        url_template: "https://www.allahabadhighcourt.in/cause-list/{date}", url_verified: false,
        terms_note: TERMS, rate_limit_secs: 3600 },
    CauseListAdapter { id: "hc-madras", forum: "HC-MADRAS", bench: "HC-MADRAS:1", family: "hc",
        url_template: "https://www.mhc.tn.gov.in/cause-list/{date}", url_verified: false,
        terms_note: TERMS, rate_limit_secs: 3600 },
    CauseListAdapter { id: "hc-telangana", forum: "HC-TELANGANA", bench: "HC-TELANGANA:1", family: "hc",
        url_template: "https://tshc.gov.in/cause-list/{date}", url_verified: false,
        terms_note: TERMS, rate_limit_secs: 3600 },
    CauseListAdapter { id: "nclt", forum: "NCLT", bench: "NCLT:NEW-DELHI-PRINCIPAL-BENCH", family: "nclt",
        url_template: "https://nclt.gov.in/cause-list/{date}", url_verified: false,
        terms_note: TERMS, rate_limit_secs: 3600 },
    CauseListAdapter { id: "itat", forum: "ITAT", bench: "ITAT:DELHI", family: "itat",
        url_template: "https://itat.gov.in/cause-list/{date}", url_verified: false,
        terms_note: TERMS, rate_limit_secs: 3600 },
];

pub fn adapter(id: &str) -> Option<&'static CauseListAdapter> {
    ADAPTERS.iter().find(|a| a.id.eq_ignore_ascii_case(id.trim()))
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct CauseListEntry {
    pub item_no: Option<u32>,
    pub case_type: Option<String>,
    pub case_number: Option<String>,
    pub case_year: Option<i64>,
    pub cnr: Option<String>,
    pub petitioner: Option<String>,
    pub respondent: Option<String>,
    pub purpose: Option<String>,
    pub coram: Option<String>,
    pub courtroom: Option<String>,
    /// YYYY-MM-DD the list is for.
    pub date: Option<String>,
}

fn find_cnr(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric()).find_map(|tok| {
        let t = tok.to_uppercase();
        (t.len() == 16
            && t[..4].chars().all(|c| c.is_ascii_alphabetic())
            && t[4..].chars().all(|c| c.is_ascii_digit()))
        .then_some(t)
    })
}

/// Dates as printed on lists: 02-01-2027, 02/01/2027, 02.01.2027,
/// 2027-01-02, "2 January 2027", "January 2, 2027".
fn find_date(text: &str) -> Option<String> {
    let toks: Vec<&str> = text.split_whitespace().collect();
    for w in toks.windows(3) {
        let joined = w.join(" ").trim_matches(',').to_string();
        for fmt in ["%d %B %Y", "%d %b %Y", "%B %d %Y", "%b %d %Y"] {
            if let Ok(d) = chrono::NaiveDate::parse_from_str(&joined, fmt) {
                return Some(d.format("%Y-%m-%d").to_string());
            }
        }
    }
    for tok in toks {
        let t = tok.trim_matches(|c: char| !c.is_ascii_digit() && !"-/.".contains(c));
        for fmt in ["%d-%m-%Y", "%d/%m/%Y", "%d.%m.%Y", "%Y-%m-%d"] {
            if let Ok(d) = chrono::NaiveDate::parse_from_str(t, fmt) {
                return Some(d.format("%Y-%m-%d").to_string());
            }
        }
    }
    None
}

/// Case reference scan: `W.P.(C) 1234/2024`, `SLP(C) No. 78/2022`,
/// `CP(IB) 123/MB/2024`, `ITA 456/DEL/2023`, `Diary No. 9/2024`.
/// Returns (type, number, year). The `/YYYY` tail anchors it.
fn find_case_ref(text: &str) -> Option<(Option<String>, String, i64)> {
    let toks: Vec<&str> = text.split_whitespace().collect();
    for (i, tok) in toks.iter().enumerate() {
        let clean = tok.trim_matches(|c: char| ",;:[]()".contains(c) && !tok.contains('('));
        let parts: Vec<&str> = clean.split('/').collect();
        if parts.len() < 2 {
            continue;
        }
        let Some(year) = parts.last().and_then(|y| {
            let y = y.trim_matches(|c: char| !c.is_ascii_digit());
            (y.len() == 4).then(|| y.parse::<i64>().ok()).flatten()
        }) else { continue };
        if !(1900..=2100).contains(&year) {
            continue;
        }
        // Number = first all-digit segment; glued type prefix
        // ("WP(C)No.1234/2024") splits into type + number.
        let first = parts[0];
        let num_start = first.find(|c: char| c.is_ascii_digit())?;
        let (glued_type, number) = first.split_at(num_start);
        if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let mut ty = glued_type.trim_end_matches(|c: char| ".-".contains(c)).to_string();
        if ty.eq_ignore_ascii_case("no") || ty.is_empty() {
            // Walk back over type tokens, skipping "No." and the
            // item number; stop at party words (lowercase start
            // beyond the first token) or a CNR.
            let mut back: Vec<&str> = Vec::new();
            for prev in toks[..i].iter().rev() {
                let p = prev.trim_matches(|c: char| ",;:[]".contains(c));
                if p.eq_ignore_ascii_case("no") || p.eq_ignore_ascii_case("no.") {
                    continue;
                }
                let is_type = p.chars().any(|c| c.is_ascii_alphabetic())
                    && p.chars().all(|c| c.is_ascii_alphanumeric() || "().-&".contains(c))
                    && find_cnr(p).is_none()
                    && (back.is_empty()
                        || p.chars().next().is_some_and(|c| c.is_ascii_uppercase()));
                if !is_type || back.len() >= 3 {
                    break;
                }
                back.push(p);
                if p.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    && !p.contains('(')
                    && back.len() >= 1
                    && toks[..i].iter().rev().nth(back.len()).is_none_or(|n| {
                        !n.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    })
                {
                    break;
                }
            }
            back.reverse();
            ty = back.join(" ");
        }
        let ty = ty.trim().trim_end_matches('.').to_string();
        return Some((
            (!ty.is_empty()).then_some(ty),
            number.trim_start_matches('0').to_string(),
            year,
        ));
    }
    None
}

const PURPOSES: &[&str] = &[
    "FOR FINAL HEARING", "FINAL HEARING", "FOR ADMISSION", "FOR ORDERS",
    "FOR DIRECTIONS", "FOR ARGUMENTS", "FOR MENTIONING", "TO BE MENTIONED",
    "FOR COMPLIANCE", "FOR CONSIDERATION", "FOR HEARING", "PART HEARD",
    "ADMISSION", "FRESH",
];

fn find_purpose(text: &str) -> Option<String> {
    // Bracketed purpose wins: [FOR ADMISSION].
    if let (Some(a), Some(b)) = (text.find('['), text.find(']')) {
        if b > a + 1 {
            let inside = text[a + 1..b].trim();
            if !inside.is_empty() && inside.len() <= 60 {
                return Some(inside.to_string());
            }
        }
    }
    let upper = text.to_uppercase();
    PURPOSES.iter().find(|p| upper.contains(**p)).map(|p| p.to_string())
}

/// Split "PETITIONER vs RESPONDENT" (vs / versus / v. / VERSUS),
/// trimming item/case-ref/CNR noise off the petitioner side and
/// purpose/advocate tails off the respondent side.
fn find_parties(text: &str) -> (Option<String>, Option<String>) {
    let lower = text.to_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for sep in [" versus ", " vs. ", " vs ", " v. ", " v "] {
        if let Some(pos) = lower.find(sep) {
            if best.is_none_or(|(b, _)| pos < b) {
                best = Some((pos, sep.len()));
            }
        }
    }
    let Some((pos, len)) = best else { return (None, None) };
    let clean_side = |s: &str, is_pet: bool| -> Option<String> {
        let mut s = s.trim().trim_matches(|c: char| ".,;:|[]".contains(c)).trim().to_string();
        if is_pet {
            // Drop leading item no / case ref / CNR tokens.
            loop {
                let first = s.split_whitespace().next().unwrap_or("");
                let drop = first.chars().all(|c| c.is_ascii_digit() || ".)".contains(c))
                    || first.contains('/')
                    || find_cnr(first).is_some()
                    || first.eq_ignore_ascii_case("no.")
                    || (first.chars().any(|c| c.is_ascii_alphabetic())
                        && first.chars().all(|c| c.is_ascii_uppercase() || "().".contains(c))
                        && s.split_whitespace().count() > 1
                        && s.split_whitespace().nth(1).is_some_and(|n| {
                            n.contains('/') || n.eq_ignore_ascii_case("no.")
                        }));
                if !drop || first.is_empty() {
                    break;
                }
                s = s[first.len()..].trim().to_string();
            }
        } else {
            for tail in ["[", " FOR ", " ADV", " Advocate", " Counsel"] {
                if let Some(p) = s.to_uppercase().find(&tail.to_uppercase()) {
                    if p > 0 {
                        s.truncate(p);
                    }
                }
            }
            s = s.trim().trim_matches(|c: char| ".,;:|".contains(c)).trim().to_string();
        }
        (!s.is_empty() && s.len() <= 200).then_some(s)
    };
    (clean_side(&text[..pos], true), clean_side(&text[pos + len..], false))
}

fn item_start(line: &str) -> Option<(u32, &str)> {
    let digits: String = line.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 4 {
        return None;
    }
    let rest = line[digits.len()..].trim_start_matches(['.', ')']).trim_start();
    // An item line names a case or parties; a bare year/date line
    // or page number does not.
    let lower = rest.to_lowercase();
    (find_case_ref(rest).is_some()
        || find_cnr(rest).is_some()
        || lower.contains(" vs")
        || lower.contains(" versus"))
    .then(|| digits.parse().ok().map(|n| (n, rest)))
    .flatten()
}

/// Parse extracted cause-list text. `list_date` (operator/fetch
/// date) wins over a header date. Tolerant across forum families:
/// item-numbered entries, wrapped party lines, coram/courtroom
/// header context carried into following entries.
pub fn parse_cause_list(
    text: &str,
    list_date: Option<&str>,
) -> Vec<CauseListEntry> {
    let mut entries: Vec<CauseListEntry> = Vec::new();
    let mut raw: Vec<String> = Vec::new();
    let mut coram: Option<String> = None;
    let mut courtroom: Option<String> = None;
    let mut header_date: Option<String> = None;

    let flush = |entries: &mut Vec<CauseListEntry>, raw: &mut Vec<String>,
                 coram: &Option<String>, courtroom: &Option<String>,
                 header_date: &Option<String>| {
        if raw.is_empty() {
            return;
        }
        let joined = raw.join(" ");
        let (item_no, _) = item_start(&raw[0]).map(|(n, r)| (Some(n), r)).unwrap_or((None, ""));
        let (case_type, case_number, case_year) = match find_case_ref(&joined) {
            Some((t, n, y)) => (t, Some(n), Some(y)),
            None => (None, None, None),
        };
        let (petitioner, respondent) = find_parties(&joined);
        entries.push(CauseListEntry {
            item_no,
            case_type,
            case_number,
            case_year,
            cnr: find_cnr(&joined),
            petitioner,
            respondent,
            purpose: find_purpose(&joined),
            coram: coram.clone(),
            courtroom: courtroom.clone(),
            date: list_date.map(str::to_string).or_else(|| header_date.clone()),
        });
        raw.clear();
    };

    for line in text.lines() {
        let line = line.trim().trim_matches('|').trim();
        if line.is_empty() {
            continue;
        }
        let upper = line.to_uppercase();
        // Header context (never an entry).
        if upper.contains("COURT NO") || upper.contains("COURT ROOM") || upper.contains("COURTROOM") {
            flush(&mut entries, &mut raw, &coram, &courtroom, &header_date);
            courtroom = line
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|t| !t.is_empty())
                .last()
                .map(str::to_string);
            continue;
        }
        if upper.starts_with("CORAM") || upper.starts_with("BEFORE HON")
            || (upper.contains("HON'BLE") && item_start(line).is_none() && raw.is_empty())
        {
            flush(&mut entries, &mut raw, &coram, &courtroom, &header_date);
            let name = line
                .trim_start_matches(|c: char| c.is_ascii_alphabetic() && !"Hh".contains(c))
                .trim_start_matches([':', '-'])
                .trim()
                .trim_start_matches("CORAM")
                .trim_start_matches([':', '-'])
                .trim()
                .to_string();
            let name = name.strip_prefix("BEFORE ").unwrap_or(&name).trim().to_string();
            // "CORAM:"/"BEFORE" starts a new bench; a bare
            // HON'BLE line continues the current coram.
            let fresh = upper.starts_with("CORAM") || upper.starts_with("BEFORE");
            coram = match (fresh, coram.take(), name.is_empty()) {
                (_, _, true) => None,
                (false, Some(prev), false) => Some(format!("{prev}; {name}")),
                _ => Some(name),
            };
            continue;
        }
        if header_date.is_none()
            && item_start(line).is_none()
            && (upper.contains("DATE") || upper.contains("CAUSE LIST")
                || ["MONDAY","TUESDAY","WEDNESDAY","THURSDAY","FRIDAY","SATURDAY","SUNDAY"]
                    .iter().any(|d| upper.contains(d)))
        {
            header_date = find_date(line).or(header_date);
            if upper.contains("CAUSE LIST") || upper.contains("DATE") {
                continue;
            }
        }
        if upper.starts_with("PAGE ") || upper == "CAUSE LIST" {
            continue;
        }
        if item_start(line).is_some() {
            flush(&mut entries, &mut raw, &coram, &courtroom, &header_date);
            raw.push(line.to_string());
        } else if !raw.is_empty() {
            raw.push(line.to_string());
        }
        // Lines before the first entry that are not headers are
        // list preamble (bench name, timings): ignored.
    }
    flush(&mut entries, &mut raw, &coram, &courtroom, &header_date);
    entries
}

// ---------------------------------------------------------------------------
// Matcher
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct EntryMatch {
    pub item_no: Option<u32>,
    pub case_key: String,
    /// cnr | canonical | number_year_party | party_exact | party_fuzzy
    pub method: String,
    pub confidence: f64,
    pub applied: bool,
}

/// At/above this, a match is applied (as proposal+alert, never a
/// silent calendar write); below it is review-only.
pub const APPLY_THRESHOLD: f64 = 0.8;

fn party_sim(a: &str, b: &str) -> f64 {
    let (na, nb) = (normalize_name(a), normalize_name(b));
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    let sa: std::collections::HashSet<&str> = na.split_whitespace().collect();
    let sb: std::collections::HashSet<&str> = nb.split_whitespace().collect();
    let inter = sa.intersection(&sb).count() as f64;
    inter / sa.union(&sb).count() as f64
}

fn parties_sim(entry: &CauseListEntry, case: &CourtCase) -> f64 {
    let pet = entry.petitioner.as_deref().map(|p| {
        case.petitioners.iter().map(|c| party_sim(p, c)).fold(0.0, f64::max)
    });
    let res = entry.respondent.as_deref().map(|r| {
        case.respondents.iter().map(|c| party_sim(r, c)).fold(0.0, f64::max)
    });
    match (pet, res) {
        (Some(p), Some(r)) => (p + r) / 2.0,
        (Some(p), None) | (None, Some(p)) => p * 0.8,
        (None, None) => 0.0,
    }
}

fn num_eq(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.trim().trim_start_matches('0') == b.trim().trim_start_matches('0')
                && !a.trim().trim_start_matches('0').is_empty()
        }
        _ => false,
    }
}

/// Best match for one entry, or None (no match / ambiguous tie —
/// never guess between two equally-good cases).
pub fn match_entry(
    entry: &CauseListEntry,
    adapter: &CauseListAdapter,
    cases: &[CourtCase],
) -> Option<(String, &'static str, f64)> {
    let mut scored: Vec<(f64, &'static str, &CourtCase)> = Vec::new();
    for case in cases {
        if let (Some(cnr), Some(case_cnr)) = (&entry.cnr, &case.cnr) {
            if cnr.eq_ignore_ascii_case(case_cnr) {
                scored.push((1.0, "cnr", case));
                continue;
            }
        }
        if case.court_code != adapter.forum {
            continue;
        }
        let same_num_year = num_eq(entry.case_number.as_deref(), case.case_number.as_deref())
            && entry.case_year.is_some()
            && entry.case_year == case.case_year;
        let same_type = match (&entry.case_type, &case.case_type) {
            (Some(a), Some(b)) => normalize_case_type(a) == normalize_case_type(b),
            _ => false,
        };
        if same_num_year && same_type {
            scored.push((0.95, "canonical", case));
            continue;
        }
        let sim = parties_sim(entry, case);
        if same_num_year && sim >= 0.5 {
            scored.push((0.85, "number_year_party", case));
        } else if sim >= 0.99 {
            scored.push((0.75, "party_exact", case)); // review-only: parties alone are not identity
        } else if sim >= 0.6 {
            scored.push((0.6, "party_fuzzy", case));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let (conf, method, case) = scored.first()?;
    if scored.get(1).is_some_and(|(c, _, other)| {
        (conf - c).abs() < 0.01 && other.canonical_key != case.canonical_key
    }) {
        return None; // ambiguous
    }
    Some((case.canonical_key.clone(), method, *conf))
}

// ---------------------------------------------------------------------------
// Ingest
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct CauseListReport {
    pub adapter: String,
    pub forum: String,
    pub date: Option<String>,
    pub dry_run: bool,
    pub parsed: usize,
    pub matched: usize,
    pub applied: usize,
    pub review_only: usize,
    pub unmatched: usize,
    pub skipped_no_date: usize,
    pub new_hearings: usize,
    pub alerts: usize,
    pub proposals_created: usize,
    pub matches: Vec<EntryMatch>,
    pub unmatched_items: Vec<Option<u32>>,
}

/// Match + (unless dry_run) apply each entry via apply_delta:
/// hearing recorded with cause-list provenance, next-date change
/// -> change-event alert + pending proposal per linked matter.
/// Dry-run mutates nothing and reports would-be counts.
pub fn ingest(
    store: &crate::court_cases::CourtCaseStore,
    adapter: &CauseListAdapter,
    entries: &[CauseListEntry],
    source_url: Option<&str>,
    dry_run: bool,
    now: &str,
    today: &str,
) -> CauseListReport {
    let cases = store.all_cases();
    let mut report = CauseListReport {
        adapter: adapter.id.to_string(),
        forum: adapter.forum.to_string(),
        date: entries.first().and_then(|e| e.date.clone()),
        dry_run,
        parsed: entries.len(),
        ..Default::default()
    };
    // Dry-run would-be counts dedupe like the real apply_delta
    // path: same hearing/alert/proposal counted once.
    let mut dry_seen: std::collections::HashSet<(String, String, String)> =
        std::collections::HashSet::new();
    for entry in entries {
        let Some((case_key, method, confidence)) = match_entry(entry, adapter, &cases) else {
            report.unmatched += 1;
            if report.unmatched_items.len() < 100 {
                report.unmatched_items.push(entry.item_no);
            }
            continue;
        };
        report.matched += 1;
        let applied = confidence >= APPLY_THRESHOLD && entry.date.is_some();
        if confidence < APPLY_THRESHOLD {
            report.review_only += 1;
        }
        if entry.date.is_none() {
            report.skipped_no_date += 1;
        }
        report.matches.push(EntryMatch {
            item_no: entry.item_no,
            case_key: case_key.clone(),
            method: method.to_string(),
            confidence,
            applied: applied && !dry_run,
        });
        if !applied {
            continue;
        }
        let date = entry.date.clone().unwrap();
        let hearing = CaseHearing {
            business_date: Some(date.clone()),
            hearing_date: Some(date.clone()),
            purpose: entry.purpose.clone(),
            judge: entry.coram.clone(),
            // Provenance per hearing: adapter + item + courtroom +
            // fetch/post timestamp; source_url rides the delta.
            cause_list_type: Some(format!(
                "cause_list:{} item {} courtroom {} at {}",
                adapter.id,
                entry.item_no.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
                entry.courtroom.as_deref().unwrap_or("-"),
                now,
            )),
        };
        if dry_run {
            if let Some(case) = cases.iter().find(|c| c.canonical_key == case_key) {
                let purpose = hearing.purpose.as_deref().unwrap_or("")
                    .trim().to_lowercase();
                let dup = case.hearings.iter().any(|h| {
                    h.business_date == hearing.business_date
                        && h.hearing_date == hearing.hearing_date
                        && h.purpose.as_deref().unwrap_or("").trim().to_lowercase()
                            == purpose
                }) || !dry_seen.insert((case_key.clone(), date.clone(), purpose));
                if !dup {
                    report.new_hearings += 1;
                }
                if date.as_str() >= today
                    && case.next_hearing_date.as_deref() != Some(&date)
                    && dry_seen.insert((case_key.clone(), date.clone(), "alert".into()))
                {
                    report.alerts += 1;
                    let pending: std::collections::HashSet<String> = store
                        .proposals_for_case(&case_key).into_iter()
                        .filter(|p| p.status == "pending" && p.proposed_date == date)
                        .map(|p| p.matter_id).collect();
                    report.proposals_created += store.links_for(&case_key)
                        .iter().filter(|l| !pending.contains(&l.matter_id)).count();
                }
            }
            continue;
        }
        let proposals_before = store.proposals_for_case(&case_key).len();
        let delta = CaseDelta {
            source: format!("cause-list:{}", adapter.id),
            source_url: source_url.map(str::to_string),
            next_hearing_date: (date.as_str() >= today).then(|| date.clone()),
            hearings: vec![hearing],
            judges: entry.coram.iter().cloned().collect(),
            ..Default::default()
        };
        if let Some(merged) = store.apply_delta(&case_key, &delta, now, today) {
            report.applied += 1;
            report.new_hearings += merged.new_hearings;
            report.alerts += merged.events.len();
            report.proposals_created +=
                store.proposals_for_case(&case_key).len() - proposals_before;
        }
    }
    report
}

/// Operator/fetch URL must be public https on the adapter's
/// official host (also for a source_url posted with text, so
/// provenance never carries an arbitrary link).
pub fn url_ok(adapter: &CauseListAdapter, url: &str) -> bool {
    if !crate::court_sync::public_https_url(url) {
        return false;
    }
    let host = |u: &str| reqwest::Url::parse(u).ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()));
    host(url).is_some() && host(url) == host(adapter.url_template)
}

/// Rate-limited (per adapter), HTTPS-only, host-pinned,
/// size-capped fetch of a public cause list as text. A PDF
/// response is rejected with the operator text-extraction step:
/// shortcut: no PDF-text dep in this crate; add one when fetch
/// (not posted text) becomes the primary path.
pub async fn fetch_cause_list_text(
    adapter: &CauseListAdapter,
    url: &str,
) -> Result<String, String> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    const MAX_BYTES: usize = 16 * 1024 * 1024;
    static LAST: Mutex<Option<HashMap<&'static str, Instant>>> = Mutex::new(None);
    if !url_ok(adapter, url) {
        return Err(format!(
            "cause-list url must be public https on the {} adapter host",
            adapter.id
        ));
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("bad cause-list url: {e}"))?;
    {
        let mut guard = LAST.lock().unwrap();
        let map = guard.get_or_insert_with(HashMap::new);
        if map.get(adapter.id).is_some_and(|t| {
            t.elapsed() < Duration::from_secs(adapter.rate_limit_secs)
        }) {
            return Err(format!(
                "cause-list fetch rate-limited for {}: one fetch per {}s",
                adapter.id, adapter.rate_limit_secs
            ));
        }
        map.insert(adapter.id, Instant::now());
    }
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?
        .get(parsed)
        .send()
        .await
        .map_err(|e| format!("cause-list fetch: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("cause-list fetch: HTTP {}", resp.status()));
    }
    if resp.content_length().is_some_and(|n| n as usize > MAX_BYTES) {
        return Err("cause list too large (>16MB)".into());
    }
    let bytes = resp.bytes().await.map_err(|e| format!("cause-list fetch: {e}"))?;
    if bytes.len() > MAX_BYTES {
        return Err("cause list too large (>16MB)".into());
    }
    if bytes.starts_with(b"%PDF") {
        return Err("cause list is a PDF: extract its text and post it as `text` (no PDF parser in this crate yet)".into());
    }
    let text = String::from_utf8_lossy(&bytes).to_string();
    if crate::court_sync::captcha_or_login(&text) {
        return Err("cause-list fetch hit a captcha/login wall: operator posts extracted text instead".into());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::court_cases::{CaseLink, CourtCaseStore};

    const SC: &str = "SUPREME COURT OF INDIA\nDAILY CAUSE LIST\nDate: 05-01-2027\nCOURT NO. 3\nCORAM: HON'BLE MR. JUSTICE A. RAO\nHON'BLE MS. JUSTICE B. IYER\n1 SLP(C) No. 78/2022\nABC PRIVATE LIMITED Versus XYZ LTD\n[FOR ADMISSION]\n2 Diary No. 12345/2026\nPQR Versus STATE OF DELHI\nFOR ORDERS\n";
    const HC: &str = "HIGH COURT OF DELHI\nCause List for Monday, 05 January 2027\nCourt Room No. 12\nBEFORE HON'BLE MR. JUSTICE C. SEN\n1. W.P.(C) 1234/2024 DLHC010012342024\nABC Pvt. Ltd. vs. Union of India [FOR FINAL HEARING]\n2. CRL.A. 56/2023\nRAM KUMAR Vs. STATE\nFOR ADMISSION\n";
    const NCLT: &str = "NATIONAL COMPANY LAW TRIBUNAL, MUMBAI BENCH\nCAUSE LIST DATED 05/01/2027\nCOURT NO. 1\nCORAM: SHRI D. MEMBER, MEMBER (JUDICIAL)\n1 CP(IB) 123/MB/2024 ABC LIMITED VS XYZ INDUSTRIES LIMITED FOR HEARING\n2 CP 45/MB/2023 PQR VS RST FOR ORDERS\n";
    const ITAT: &str = "INCOME TAX APPELLATE TRIBUNAL, DELHI BENCH\nCause List Date: 05.01.2027\nCOURT ROOM NO. 4\nCORAM: SHRI E. MEMBER, ACCOUNTANT MEMBER\n1 ITA 456/DEL/2023 ABC LTD VS ACIT CIRCLE 5 FOR FINAL HEARING\n2 ITA No. 789/DEL/2022 PQR VS ITO WARD 2\n";

    #[test]
    fn parse_fixtures_per_family() {
        let sc = parse_cause_list(SC, None);
        assert_eq!(sc.len(), 2, "{sc:?}");
        assert_eq!(sc[0].item_no, Some(1));
        assert_eq!(sc[0].case_type.as_deref(), Some("SLP(C)"));
        assert_eq!(sc[0].case_number.as_deref(), Some("78"));
        assert_eq!(sc[0].case_year, Some(2022));
        assert_eq!(sc[0].petitioner.as_deref(), Some("ABC PRIVATE LIMITED"));
        assert_eq!(sc[0].respondent.as_deref(), Some("XYZ LTD"));
        assert_eq!(sc[0].purpose.as_deref(), Some("FOR ADMISSION"));
        assert_eq!(sc[0].courtroom.as_deref(), Some("3"));
        assert_eq!(sc[0].date.as_deref(), Some("2027-01-05"));
        assert!(sc[0].coram.as_deref().unwrap().contains("A. RAO"), "{:?}", sc[0].coram);
        assert_eq!(sc[1].case_type.as_deref(), Some("Diary"));

        let hc = parse_cause_list(HC, None);
        assert_eq!(hc.len(), 2, "{hc:?}");
        assert_eq!(hc[0].cnr.as_deref(), Some("DLHC010012342024"));
        assert_eq!(hc[0].case_type.as_deref(), Some("W.P.(C)"));
        assert_eq!(hc[0].petitioner.as_deref(), Some("ABC Pvt. Ltd"));
        assert_eq!(hc[0].respondent.as_deref(), Some("Union of India"));
        assert_eq!(hc[0].purpose.as_deref(), Some("FOR FINAL HEARING"));
        assert_eq!(hc[0].courtroom.as_deref(), Some("12"));
        assert_eq!(hc[0].date.as_deref(), Some("2027-01-05"));
        assert_eq!(hc[1].case_type.as_deref(), Some("CRL.A"));

        let nclt = parse_cause_list(NCLT, None);
        assert_eq!(nclt.len(), 2, "{nclt:?}");
        assert_eq!(nclt[0].case_type.as_deref(), Some("CP(IB)"));
        assert_eq!(nclt[0].case_number.as_deref(), Some("123"));
        assert_eq!(nclt[0].case_year, Some(2024));
        assert_eq!(nclt[0].respondent.as_deref(), Some("XYZ INDUSTRIES LIMITED"));
        assert_eq!(nclt[0].date.as_deref(), Some("2027-01-05"));

        let itat = parse_cause_list(ITAT, None);
        assert_eq!(itat.len(), 2, "{itat:?}");
        assert_eq!(itat[0].case_type.as_deref(), Some("ITA"));
        assert_eq!(itat[0].case_number.as_deref(), Some("456"));
        assert_eq!(itat[1].case_number.as_deref(), Some("789"));
        assert_eq!(itat[0].date.as_deref(), Some("2027-01-05"));

        // Operator date wins over header.
        assert_eq!(parse_cause_list(SC, Some("2027-01-06"))[0].date.as_deref(), Some("2027-01-06"));
        // Registry: 8 P1 adapters, all unverified-labelled.
        assert_eq!(ADAPTERS.len(), 8);
        assert!(ADAPTERS.iter().all(|a| !a.url_verified && a.rate_limit_secs > 0 && !a.terms_note.is_empty()));
    }

    fn case(key: &str, forum: &str, ty: &str, num: &str, year: i64,
            cnr: Option<&str>, pet: &str, res: &str) -> CourtCase {
        CourtCase {
            canonical_key: key.into(), court_code: forum.into(),
            case_type: Some(ty.into()), case_number: Some(num.into()),
            case_year: Some(year), cnr: cnr.map(str::to_string),
            petitioners: vec![pet.into()], respondents: vec![res.into()],
            ..Default::default()
        }
    }

    #[test]
    fn match_exact_fuzzy_none_ambiguous() {
        let delhi = adapter("hc-delhi").unwrap();
        let cases = vec![
            case("K1", "HC-DELHI", "WPC", "1234", 2024, Some("DLHC010012342024"), "ABC Private Limited", "Union of India"),
            case("K2", "HC-DELHI", "CRLA", "56", 2023, None, "Ram Kumar", "State"),
            case("K3", "HC-BOMBAY", "WPC", "1234", 2024, None, "ABC Private Limited", "Union of India"),
        ];
        let hc = parse_cause_list(HC, None);
        // CNR exact beats the same-number Bombay case.
        assert_eq!(match_entry(&hc[0], delhi, &cases),
                   Some(("K1".into(), "cnr", 1.0)));
        // Canonical type/number/year.
        assert_eq!(match_entry(&hc[1], delhi, &cases),
                   Some(("K2".into(), "canonical", 0.95)));
        // Fuzzy: number+year, type garbled, parties near.
        let mut fuzzy = hc[1].clone();
        fuzzy.case_type = Some("CRL".into());
        fuzzy.petitioner = Some("RAM KUMAR".into());
        assert_eq!(match_entry(&fuzzy, delhi, &cases).map(|m| m.1),
                   Some("number_year_party"));
        // Party-exact only: review-only, never applied (same
        // parties can have many cases; no number = no identity).
        let mut party = hc[1].clone();
        party.case_number = Some("999".into());
        let m = match_entry(&party, delhi, &cases).unwrap();
        assert_eq!(m.1, "party_exact");
        assert!(m.2 < APPLY_THRESHOLD, "party-only must not apply: {m:?}");
        // No match.
        let mut none = hc[1].clone();
        none.case_number = Some("999".into());
        none.petitioner = Some("NOBODY HERE".into());
        none.respondent = Some("NO ONE".into());
        assert_eq!(match_entry(&none, delhi, &cases), None);
        // Ambiguous party-exact tie: never guess.
        let dup = vec![cases[1].clone(),
                       case("K4", "HC-DELHI", "CRLA", "57", 2023, None, "Ram Kumar", "State")];
        assert_eq!(match_entry(&party, delhi, &dup), None);
    }

    #[test]
    fn ingest_proposal_not_silent_dedupe_and_dry_run() {
        let store = CourtCaseStore::new();
        store.upsert_shell(case("K1", "HC-DELHI", "WPC", "1234", 2024,
                                Some("DLHC010012342024"), "ABC Private Limited", "Union of India"));
        store.link(CaseLink { matter_id: "M1".into(), case_key: "K1".into(),
                              space_id: Some("S1".into()), created_by: None });
        let delhi = adapter("hc-delhi").unwrap();
        let entries = parse_cause_list(HC, None);
        let now = "2027-01-04T10:00:00Z";

        // Dry-run: counts only, store untouched.
        let dry = ingest(&store, delhi, &entries, None, true, now, "2027-01-04");
        assert_eq!((dry.parsed, dry.matched, dry.unmatched), (2, 1, 1));
        assert_eq!((dry.new_hearings, dry.alerts, dry.proposals_created), (1, 1, 1));
        assert!(store.get("K1").unwrap().hearings.is_empty());
        assert!(store.proposals_for_case("K1").is_empty());
        assert!(store.change_events(Some("K1")).is_empty());

        // Real: hearing + alert + PENDING proposal (no calendar
        // write exists in this path; confirm is the human step).
        let real = ingest(&store, delhi, &entries, Some("https://delhihighcourt.nic.in/cause-list/2027-01-05"), false, now, "2027-01-04");
        assert_eq!((real.applied, real.new_hearings, real.alerts, real.proposals_created), (1, 1, 1, 1));
        let stored = store.get("K1").unwrap();
        assert_eq!(stored.next_hearing_date.as_deref(), Some("2027-01-05"));
        assert_eq!(stored.hearings.len(), 1);
        assert!(stored.hearings[0].cause_list_type.as_deref().unwrap()
            .contains("cause_list:hc-delhi item 1 courtroom 12"));
        assert_eq!(stored.provenance["last_source"], "cause-list:hc-delhi");
        let proposals = store.proposals_for_case("K1");
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].status, "pending");
        assert_eq!(proposals[0].proposed_date, "2027-01-05");
        assert!(proposals[0].hearing_id.is_none());
        let events = store.change_events(Some("K1"));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].field, "next_date");
        assert_eq!(events[0].source, "cause-list:hc-delhi");

        // Dry-run of a duplicated entry counts once (real run
        // dedupes hearing/alert/proposal; dry-run must match).
        let dup_entries = vec![entries[0].clone(), entries[0].clone()];
        let store2 = CourtCaseStore::new();
        store2.upsert_shell(case("K1", "HC-DELHI", "WPC", "1234", 2024,
                                Some("DLHC010012342024"), "ABC Private Limited", "Union of India"));
        store2.link(CaseLink { matter_id: "M1".into(), case_key: "K1".into(),
                              space_id: Some("S1".into()), created_by: None });
        let dry_dup = ingest(&store2, delhi, &dup_entries, None, true, now, "2027-01-04");
        assert_eq!((dry_dup.new_hearings, dry_dup.alerts, dry_dup.proposals_created),
                   (1, 1, 1), "{dry_dup:?}");

        // Re-ingest same list: deduped, nothing new.
        let again = ingest(&store, delhi, &entries, None, false, now, "2027-01-04");
        assert_eq!((again.new_hearings, again.alerts, again.proposals_created), (0, 0, 0));
        assert_eq!(store.get("K1").unwrap().hearings.len(), 1);
        assert_eq!(store.proposals_for_case("K1").len(), 1);
    }
}
