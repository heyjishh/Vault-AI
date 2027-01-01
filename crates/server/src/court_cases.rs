//! Court cases (Phase B): group corpus documents into one case
//! entity per real case, keyed by CNR or COURT:BENCH:TYPE:NUMBER:YEAR.
//!
//! The parser is pure (S3 key / title / meta in, parsed case out) so
//! the backfill is testable and idempotent: grouping the same
//! documents twice yields the same cases/documents, new_* = 0.
//! The store is the JSON file `court_cases.json` (in-memory copy,
//! load/save like other JSON stores). The migration 011-014
//! Postgres tables are RESERVED schema only: nothing reads or
//! writes them yet, and there is no PG backfill path. The admin
//! dry-run (GET /api/v1/court-cases/backfill/dry-run) reports
//! grouping counts over the corpus and mutates nothing.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, RwLock};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CourtCase {
    pub canonical_key: String,
    pub court_code: String,
    #[serde(default)]
    pub bench_code: Option<String>,
    #[serde(default)]
    pub case_type: Option<String>,
    #[serde(default)]
    pub case_number: Option<String>,
    #[serde(default)]
    pub case_year: Option<i64>,
    #[serde(default)]
    pub cnr: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub petitioners: Vec<String>,
    #[serde(default)]
    pub respondents: Vec<String>,
    #[serde(default)]
    pub judges: Vec<String>,
    #[serde(default)]
    pub advocates: Vec<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub disposal_nature: Option<String>,
    #[serde(default)]
    pub filing_number: Option<String>,
    #[serde(default)]
    pub filing_date: Option<String>,
    #[serde(default)]
    pub registration_number: Option<String>,
    #[serde(default)]
    pub registration_date: Option<String>,
    #[serde(default)]
    pub first_hearing_date: Option<String>,
    #[serde(default)]
    pub next_hearing_date: Option<String>,
    #[serde(default)]
    pub last_order_date: Option<String>,
    #[serde(default)]
    pub last_synced_at: Option<String>,
    /// Last public-fetch attempt (any outcome) + its outcome
    /// (fresh | needs_manual | rate_limited): needs_manual backs
    /// off for 24h instead of refetching a captcha wall daily.
    #[serde(default)]
    pub last_attempt_at: Option<String>,
    #[serde(default)]
    pub last_attempt_outcome: Option<String>,
    #[serde(default = "corpus_source")]
    pub source: String,
    #[serde(default)]
    pub provenance: serde_json::Value,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub summary_generated_at: Option<String>,
    #[serde(default)]
    pub headnote: Option<String>,
    #[serde(default)]
    pub headnote_generated_at: Option<String>,
    /// Phase E analysis cache: key facts, the latest-order hash the
    /// summary was generated from, model label (None = extractive),
    /// method llm|extractive, and order/chunk citations.
    #[serde(default)]
    pub key_facts: Vec<String>,
    #[serde(default)]
    pub summary_hash: Option<String>,
    #[serde(default)]
    pub summary_model: Option<String>,
    #[serde(default)]
    pub summary_method: Option<String>,
    #[serde(default)]
    pub summary_citations: Vec<SummaryCitation>,
    /// G5 inferred facets (classifier in court_summary): value +
    /// confidence + provenance/evidence. Always labelled inferred
    /// in the UI; None = no signal, never invented.
    #[serde(default)]
    pub practice_area: Option<InferredFacet>,
    #[serde(default)]
    pub precedent_value: Option<InferredFacet>,
    /// Classifier has run over title/order titles (so a no-signal
    /// case is not rescanned on every search). Reset when new
    /// orders land; analysis/summary generation reclassifies
    /// from order text.
    #[serde(default)]
    pub facets_checked: bool,
    /// G5 consolidated whole-case analysis, cached by
    /// latest-order hash + order count (analysis_cache_key).
    #[serde(default)]
    pub analysis: Option<WholeCaseAnalysis>,
    /// Phase F alias identifiers by scheme code (filing_number,
    /// ack_number, gstin, arn, oio_number, old_case_number…).
    /// Searchable; never replace the canonical key.
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    /// Phase F linked-case relations: appeal_of | ia_of → the
    /// other case's canonical key. Each tier keeps its own number.
    #[serde(default)]
    pub relations: Vec<CaseRelation>,
    #[serde(default)]
    pub documents: Vec<CaseDocument>,
    #[serde(default)]
    pub hearings: Vec<CaseHearing>,
}

fn corpus_source() -> String {
    "corpus".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CaseDocument {
    pub doc_id: Option<String>,
    pub source_uri: String,
    pub order_date: Option<String>,
    /// Document id is content-derived in the pipeline; it doubles
    /// as the content hash for the unique(case, order_date, hash).
    pub content_hash: String,
    pub title: Option<String>,
    /// final | interim | daily | unknown (JISHAN rule: only final
    /// orders enter the corpus / global search; the rest stay
    /// private to Space-linked matter members). None on legacy
    /// records = classify on read, fail-closed.
    #[serde(default)]
    pub order_type: Option<String>,
}

/// Classify one order: explicit type wins; else title/source
/// signals; missing/unrecognised = "unknown", treated as interim
/// for every corpus/global gate (fail-closed). Interim signals
/// beat final ones in free text ("interim order, final hearing").
pub fn classify_order_type(
    explicit: Option<&str>,
    title: Option<&str>,
    source_uri: &str,
) -> &'static str {
    fn scan(text: &str) -> &'static str {
        let tokens: Vec<String> = text
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        let has = |words: &[&str]| tokens.iter().any(|t| words.contains(&t.as_str()));
        if has(&["interim", "interlocutory"]) {
            "interim"
        } else if has(&["daily", "procedural"]) {
            "daily"
        } else if has(&["final", "judgment", "judgement", "disposal", "disposed", "insc"]) {
            "final"
        } else {
            "unknown"
        }
    }
    if let Some(e) = explicit.map(str::trim).filter(|e| !e.is_empty()) {
        return scan(e);
    }
    scan(&format!("{} {}", title.unwrap_or(""), source_uri))
}

pub fn order_type_of(doc: &CaseDocument) -> &'static str {
    classify_order_type(doc.order_type.as_deref(), doc.title.as_deref(), &doc.source_uri)
}

pub fn is_final_order(doc: &CaseDocument) -> bool {
    order_type_of(doc) == "final"
}

pub fn has_final_order(case: &CourtCase) -> bool {
    case.documents.iter().any(is_final_order)
}

/// Orders a viewer may see: all for a Space-linked private
/// viewer, final only for everyone else (global).
pub fn visible_documents<'a>(case: &'a CourtCase, private: bool) -> Vec<&'a CaseDocument> {
    case.documents.iter().filter(|d| private || is_final_order(d)).collect()
}

/// Cached summary may be served globally only when every cited
/// order is final (no citations = unknown provenance, fail-closed).
pub fn summary_is_global(case: &CourtCase) -> bool {
    !case.summary_citations.is_empty()
        && case.summary_citations.iter().all(|c| {
            case.documents.iter().any(|d| {
                is_final_order(d)
                    && ((c.doc_id.is_some() && d.doc_id == c.doc_id)
                        || (c.doc_id.is_none()
                            && d.order_date == c.order_date
                            && d.title == c.title))
            })
        })
}

pub fn analysis_is_global(case: &CourtCase) -> bool {
    case.analysis.as_ref().is_some_and(|a| {
        !a.citations.is_empty()
            && a.citations.iter().all(|c| {
                case.documents.iter().any(|d| {
                    is_final_order(d) && c.doc_id.is_some() && d.doc_id == c.doc_id
                })
            })
    })
}

/// One order cited by a generated summary (Phase E): document id
/// and its chunk ids where the corpus has them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SummaryCitation {
    pub doc_id: Option<String>,
    #[serde(default)]
    pub chunk_ids: Vec<String>,
    pub order_date: Option<String>,
    pub title: Option<String>,
}

/// G5 classifier output stored on the case.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InferredFacet {
    pub value: String,
    /// 0.0..=1.0, from signal strength/margin — not a probability
    /// calibrated on labelled data; UI shows it as confidence.
    pub confidence: f64,
    /// e.g. "inferred from title/order text keywords + court".
    pub provenance: String,
    /// Matched terms/signals behind the value.
    #[serde(default)]
    pub evidence: Vec<String>,
}

/// One document in a whole-case analysis: included (text used,
/// cited) or unavailable (listed with the honest reason).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AnalysisDocument {
    pub doc_id: Option<String>,
    pub order_date: Option<String>,
    pub title: Option<String>,
    /// Why it was not used; None for included documents.
    #[serde(default)]
    pub reason: Option<String>,
}

/// G5 consolidated whole-case analysis (extends the Phase E
/// summary): sections + citations to the orders used +
/// included/unavailable document lists.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WholeCaseAnalysis {
    pub procedural_history: String,
    pub issues: Vec<String>,
    pub arguments: Vec<String>,
    /// One line per order, citing order date + doc id.
    pub orders: Vec<String>,
    pub status: String,
    pub next_steps: Vec<String>,
    pub citations: Vec<SummaryCitation>,
    pub documents_included: Vec<AnalysisDocument>,
    pub documents_unavailable: Vec<AnalysisDocument>,
    pub generated_at: Option<String>,
    /// Model label; None = extractive fallback.
    pub model: Option<String>,
    /// llm | extractive (extractive is labelled, never fake AI).
    pub method: String,
    /// Cache key at generation: latest-order hash + order count.
    pub hash: String,
    pub order_count: usize,
    /// Regenerated from the previous analysis + only the new
    /// orders (LLM path), instead of from scratch.
    #[serde(default)]
    pub incremental: bool,
    /// Orders that were new since the previous analysis.
    #[serde(default)]
    pub new_orders: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CaseRelation {
    /// appeal_of | ia_of
    pub relation: String,
    pub case_key: String,
}

/// Normalised alias value for matching: uppercase alphanumerics
/// only ("0711-1020" == "07111020", GSTIN case-insensitive).
pub fn normalize_alias(value: &str) -> String {
    value.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase()
}

/// Orders a summary is generated from: latest 3 with corpus text
/// (doc_id), newest first. Single source for route + hash.
pub fn summary_orders(case: &CourtCase) -> Vec<&CaseDocument> {
    summary_orders_for(case, false)
}

/// Latest 3 text orders visible to this viewer (private linked
/// viewers may summarise interim orders, labelled as such).
pub fn summary_orders_for(case: &CourtCase, private: bool) -> Vec<&CaseDocument> {
    let mut docs: Vec<&CaseDocument> = visible_documents(case, private)
        .into_iter().filter(|d| d.doc_id.is_some()).collect();
    docs.sort_by(|a, b| {
        b.order_date.cmp(&a.order_date).then(b.content_hash.cmp(&a.content_hash))
    });
    docs.truncate(3);
    docs
}

/// Cache key for the summary: hash of ALL summarised orders (the
/// latest-3 set above), so replacing any summarised order — not
/// just the newest — regenerates. No text orders = None.
pub fn summary_orders_hash(case: &CourtCase) -> Option<String> {
    summary_orders_hash_for(case, false)
}

pub fn summary_orders_hash_for(case: &CourtCase, private: bool) -> Option<String> {
    use sha2::{Digest, Sha256};
    let docs = summary_orders_for(case, private);
    if docs.is_empty() {
        return None;
    }
    let mut joined = docs
        .iter()
        .map(|d| format!("{}|{}", d.content_hash, d.order_date.as_deref().unwrap_or("")))
        .collect::<Vec<_>>()
        .join(";");
    // A newly imported order (no corpus text yet) still
    // invalidates: order count + latest order overall.
    let visible = visible_documents(case, private);
    if let Some(latest) = visible.iter().max_by(|a, b| {
        a.order_date.cmp(&b.order_date).then(a.content_hash.cmp(&b.content_hash))
    }) {
        joined.push_str(&format!(
            "|all:{}:{}|{}",
            visible.len(),
            latest.content_hash,
            latest.order_date.as_deref().unwrap_or("")
        ));
    }
    Some(format!("{:x}", Sha256::digest(joined.as_bytes())))
}

/// Orders a whole-case analysis reads: the 20 most recent with
/// corpus text (doc_id), newest first. Older text orders are
/// listed unavailable (reason stated), never silently dropped.
pub fn analysis_orders(case: &CourtCase) -> Vec<&CaseDocument> {
    analysis_orders_for(case, false)
}

pub fn analysis_orders_for(case: &CourtCase, private: bool) -> Vec<&CaseDocument> {
    let mut docs: Vec<&CaseDocument> = visible_documents(case, private)
        .into_iter().filter(|d| d.doc_id.is_some()).collect();
    docs.sort_by(|a, b| {
        b.order_date.cmp(&a.order_date).then(b.content_hash.cmp(&a.content_hash))
    });
    docs.truncate(20);
    docs
}

/// G5 analysis cache key: latest-order hash (summary_orders_hash,
/// which already covers the summarised set + latest order
/// overall) + total order count, so any new order — even one
/// without text yet — regenerates. No text orders: hash of the
/// latest order overall + status/next date (metadata analysis).
pub fn analysis_cache_key(case: &CourtCase) -> String {
    analysis_cache_key_for(case, false)
}

pub fn analysis_cache_key_for(case: &CourtCase, private: bool) -> String {
    use sha2::{Digest, Sha256};
    let visible = visible_documents(case, private);
    let base = summary_orders_hash_for(case, private).unwrap_or_else(|| {
        let latest = visible.iter().max_by(|a, b| {
            a.order_date.cmp(&b.order_date).then(a.content_hash.cmp(&b.content_hash))
        });
        let joined = format!(
            "{}|{}|{}|{}|{}",
            latest.map(|d| d.content_hash.as_str()).unwrap_or(""),
            latest.and_then(|d| d.order_date.as_deref()).unwrap_or(""),
            case.status.as_deref().unwrap_or(""),
            case.next_hearing_date.as_deref().unwrap_or(""),
            case.hearings.len(),
        );
        format!("{:x}", Sha256::digest(joined.as_bytes()))
    });
    // Status/next/hearings feed the status + next-steps
    // sections, so they invalidate even with text orders present.
    format!("{base}:{}:{}:{}:{}", visible.len(),
        case.status.as_deref().unwrap_or(""),
        case.next_hearing_date.as_deref().unwrap_or(""),
        case.hearings.len())
}

/// Case-type normalisation shared by grouping and lookup:
/// alphanumerics only, uppercase ("WP(C)" == "WPC",
/// "WT Appeal" == "WTAPPEAL").
pub fn normalize_case_type(raw: &str) -> String {
    let v: String = raw.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase();
    // Long-form SC types in S3 keys/titles == registry codes.
    match v.as_str() {
        "CIVILAPPEAL" | "CIVILAPPEALNO" | "CANO" => "CA".to_string(),
        "CRIMINALAPPEAL" | "CRIMINALAPPEALNO" => "CRLA".to_string(),
        _ => v,
    }
}

/// Alias schemes that do not identify one case (an assessment
/// year or a GSTIN spans many cases): stored/searchable, never
/// used to resolve a lookup to a case.
pub const NON_IDENTIFYING_SCHEMES: [&str; 2] = ["assessment_year", "gstin"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CaseHearing {
    pub business_date: Option<String>,
    pub hearing_date: Option<String>,
    pub purpose: Option<String>,
    pub judge: Option<String>,
    pub cause_list_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CaseLink {
    pub matter_id: String,
    pub case_key: String,
    pub space_id: Option<String>,
    pub created_by: Option<String>,
}

/// One corpus document fed to the grouping backfill.
#[derive(Debug, Clone)]
pub struct DocInput {
    pub id: String,
    pub title: String,
    pub source_uri: String,
    pub decided_on: Option<String>,
    /// First chunk/page text when fetched (header citation
    /// extraction); None on lean corpus rows.
    pub header_text: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct GroupingCounts {
    pub documents_seen: usize,
    pub documents_parsed: usize,
    pub documents_skipped: usize,
    pub cases: usize,
    pub case_documents: usize,
    pub new_cases: usize,
    pub new_documents: usize,
    /// Grouped cases per court code (dry-run SC/HC/tribunal split).
    #[serde(default)]
    pub cases_by_court: std::collections::BTreeMap<String, usize>,
    /// Docs whose identity came from header text; INSC shells
    /// merged into case-number cases; docs needing header fetch
    /// (INSC-only / skipped SC-HC) and how many were scanned.
    #[serde(default)] pub header_extracted: usize,
    #[serde(default)] pub insc_aliased: usize,
    #[serde(default)] pub header_candidates: usize,
    #[serde(default)] pub header_scanned: usize,
}

// ---------------------------------------------------------------------------
// Name normalisation / dedupe
// ---------------------------------------------------------------------------

/// Normalised identity of a party/judge/advocate name: case, punctuation
/// and common abbreviations collapse ("M/s. ABC Pvt. Ltd." ==
/// "ABC PRIVATE LIMITED"). Display form is kept separately.
pub fn normalize_name(name: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for tok in name
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        let tok = match tok {
            "m" | "s" | "ms" | "shri" | "smt" | "mr" | "mrs" | "dr" | "honble" | "hon" => continue,
            "pvt" => "private",
            "ltd" => "limited",
            "co" => "company",
            "corp" => "corporation",
            "ors" => "others",
            "anr" => "another",
            other => other,
        };
        out.push(tok.to_string());
    }
    out.join(" ")
}

/// Dedupe by normalised name, keeping the first display form.
pub fn dedupe_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for n in names {
        let display = n.trim().trim_matches(',').trim().to_string();
        if display.is_empty() {
            continue;
        }
        if seen.insert(normalize_name(&display)) {
            out.push(display);
        }
    }
    out
}

fn merge_names(into: &mut Vec<String>, extra: Vec<String>) {
    *into = dedupe_names(into.iter().cloned().chain(extra));
    into.truncate(200);
}

// ---------------------------------------------------------------------------
// Pure key parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCase {
    pub canonical_key: String,
    pub court_code: String,
    pub bench_code: Option<String>,
    pub case_type: Option<String>,
    pub case_number: Option<String>,
    pub case_year: Option<i64>,
    pub cnr: Option<String>,
    pub title: Option<String>,
    pub petitioners: Vec<String>,
    pub respondents: Vec<String>,
    pub order_date: Option<String>,
    pub aliases: BTreeMap<String, String>,
    pub header_extracted: bool,
}

fn slug(s: &str) -> String {
    s.to_uppercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// A CNR anywhere in the key: 16 chars, 4 letters + 12 digits, as a
/// whole alphanumeric token (HC keys are CNR-based).
fn find_cnr(key: &str) -> Option<String> {
    for tok in key.split(|c: char| !c.is_ascii_alphanumeric()) {
        let t = tok.to_uppercase();
        if t.len() == 16
            && t[..4].chars().all(|c| c.is_ascii_alphabetic())
            && t[4..].chars().all(|c| c.is_ascii_digit())
        {
            return Some(t);
        }
    }
    None
}

/// "CP-123-2024" / "ITA_456_2023" / "SLP(C)-78-2022" / "Diary-9-2024"
/// -> (type, number, year). Year may come from the path segment.
fn parse_case_no(raw: &str, path_year: Option<i64>) -> Option<(String, String, Option<i64>)> {
    let toks: Vec<String> = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_uppercase())
        .collect();
    let num_at = toks.iter().position(|t| t.chars().all(|c| c.is_ascii_digit()))?;
    if num_at == 0 {
        return None; // no type letters before the number
    }
    let case_type = normalize_case_type(&toks[..num_at].iter()
        .filter(|t| !matches!(t.as_str(), "NO" | "NUMBER" | "OF"))
        .cloned().collect::<Vec<_>>().join(""));
    let number = toks[num_at].trim_start_matches('0');
    let number = if number.is_empty() { "0" } else { number }.to_string();
    // Last year-shaped token wins; a duplicated number segment
    // ("001926-001926-2010") is not the year.
    let year = toks[num_at + 1..]
        .iter()
        .rev()
        .find_map(|t| t.parse::<i64>().ok()
            .filter(|y| (1900..=2100).contains(y) && t.trim_start_matches('0') != number))
        .or(path_year);
    Some((case_type, number, year))
}

fn parties_from(text: &str) -> Option<(Vec<String>, Vec<String>)> {
    let clean = text.replace('_', " ");
    let lower = clean.to_lowercase();
    for sep in [" vs. ", " vs ", " v. ", " versus "] {
        if let Some(at) = lower.find(sep) {
            let (a, b) = (&clean[..at], &clean[at + sep.len()..]);
            let split = |s: &str| {
                dedupe_names(
                    s.split(|c| c == '&' || c == ';')
                        .map(|p| p.trim().to_string())
                        .collect::<Vec<_>>(),
                )
            };
            let (p, r) = (split(a), split(b));
            if !p.is_empty() && !r.is_empty() {
                return Some((p, r));
            }
        }
    }
    None
}

fn bench_code_for(court: &str, bench_segment: &str) -> String {
    // Registry bench codes win when the segment matches a bench
    // code suffix or name; otherwise keep a stable slug so the
    // canonical key is still deterministic.
    let want = slug(bench_segment);
    if want.is_empty() {
        return "-".to_string();
    }
    if let Some(benches) = crate::court_registry::registry().benches(court) {
        for b in benches {
            // Exact match only: a substring match silently files
            // "Delhi" under the first Delhi-ish bench (DRT has 3).
            if slug(&b.code) == want
                || b.code.rsplit(':').next().is_some_and(|s| slug(s) == want)
                || slug(&b.name) == want
            {
                return b.code.clone();
            }
        }
    }
    want
}


#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeaderCitation {
    pub case_type: Option<String>,
    pub number: Option<String>,
    pub year: Option<i64>,
    pub cnr: Option<String>,
    pub diary: Option<String>,
    pub insc: Option<String>,
}

/// Extract case identity from first chunk/page header text:
/// "Civil Appeal No. 1926 of 2010", "C.A. No.-001926-001926 -
/// 2010", diary, CNR, "2010 INSC 123". First 4000 chars only —
/// citations later in the body are other cases. A range
/// (1926-1927) yields the first number (lead case).
pub fn extract_header_citation(text: &str) -> Option<HeaderCitation> {
    let head: String = text.chars().take(4000).collect();
    let upper = head.to_uppercase();
    let mut out = HeaderCitation { cnr: find_cnr(&head), ..Default::default() };
    // INSC: YEAR INSC NUM
    let toks: Vec<String> = upper.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty()).map(str::to_string).collect();
    for w in toks.windows(3) {
        if w[1] == "INSC" {
            if let (Ok(y), true) = (w[0].parse::<i64>(), w[2].chars().all(|c| c.is_ascii_digit())) {
                if (1900..=2100).contains(&y) {
                    out.insc = Some(format!("{y} INSC {}", w[2].trim_start_matches('0')));
                }
            }
        }
    }
    // Diary No. 991 of 2009
    if let Some(at) = upper.find("DIARY") {
        let win = &head[at..(at + 40).min(head.len())];
        let nums: Vec<String> = win.split(|c: char| !c.is_ascii_digit())
            .filter(|t| !t.is_empty()).map(str::to_string).collect();
        if nums.len() >= 2 {
            if let Ok(y) = nums[1].parse::<i64>() {
                if nums[1].len() == 4 && (1900..=2100).contains(&y) {
                    out.diary = Some(format!("{}/{y}", nums[0].trim_start_matches('0')));
                }
            }
        }
    }
    // Known type phrases, longest first.
    const TYPES: &[(&str, &str)] = &[
        ("SPECIAL LEAVE PETITION (CIVIL)", "SLPC"), ("SPECIAL LEAVE PETITION (CRIMINAL)", "SLPCRL"),
        ("WRIT PETITION (CIVIL)", "WPC"), ("WRIT PETITION (CRIMINAL)", "WPCRL"),
        ("CIVIL APPEAL", "CA"), ("CRIMINAL APPEAL", "CRLA"),
        ("TRANSFER PETITION (CIVIL)", "TPC"), ("TRANSFER PETITION (CRIMINAL)", "TPCRL"),
        ("REVIEW PETITION", "RP"), ("CURATIVE PETITION", "CURP"),
        ("CONTEMPT PETITION", "CONTP"), ("ARBITRATION PETITION", "ARB"),
        ("WRIT PETITION", "WP"), ("CIVIL SUIT", "CS"), ("FIRST APPEAL", "FA"),
        ("SECOND APPEAL", "SA"), ("SLP(C)", "SLPC"), ("SLP (C)", "SLPC"),
        ("W.P.(C)", "WPC"), ("W.P. (C)", "WPC"), ("C.A.", "CA"), ("CRL.A.", "CRLA"),
        ("SLP", "SLP"), ("CA", "CA"), ("WP", "WP"),
    ];
    for (phrase, code) in TYPES {
        if out.number.is_some() { break; }
        for (at, _) in upper.match_indices(phrase) {
            if out.number.is_some() { break; }
            if phrase.len() <= 3 {
                let before_ok = at == 0 || !upper.as_bytes()[at - 1].is_ascii_alphanumeric();
                let after = upper.as_bytes().get(at + phrase.len());
                if !before_ok || after.is_some_and(|c| c.is_ascii_alphanumeric()) { continue; }
            }
            let mut tail = &head[at + phrase.len()..(at + phrase.len() + 48).min(head.len())];
            // Cut at first year-shaped number: diary/other
            // citations after it must not pollute this one.
            // Year is the 4-digit token after of/-// following
            // the case number (1926 itself is year-shaped).
            let up = tail.to_uppercase();
            for pat in [" OF ", "/", " - "] {
                let found = up.match_indices(pat)
                    .find(|(at, _)| up[..*at].chars().last().is_some_and(|c| c.is_ascii_digit()))
                    .map(|(at, _)| at);
                if let Some(at) = found {
                    let y = &tail[at + pat.len()..];
                    if y.len() >= 4 && y[..4].chars().all(|c| c.is_ascii_digit()) {
                        tail = &tail[..at + pat.len() + 4];
                        break;
                    }
                }
            }
            // Range lead number: cut second number of 1926-1927.
            let cleaned = tail.to_uppercase().replace("NOS.", "NO.").replace("NOS", "NO");
            if let Some((_, num, year)) = parse_case_number_input(&format!("{code} {cleaned}")) {
                if year.is_some() {
                    out.case_type = Some(code.to_string());
                    out.number = Some(num);
                    out.year = year;
                    break;
                }
            }
            // Range refused by parser: take first num + year manually.
            let nums: Vec<String> = cleaned.split(|c: char| !c.is_ascii_digit())
                .filter(|t| !t.is_empty()).map(str::to_string).collect();
            if nums.len() >= 2 {
                if let Ok(y) = nums[nums.len() - 1].parse::<i64>() {
                    if (1900..=2100).contains(&y) {
                        out.case_type = Some(code.to_string());
                        out.number = Some(nums[0].trim_start_matches('0').to_string());
                        out.year = Some(y);
                        break;
                    }
                }
            }
        }
    }
    (out.number.is_some() || out.cnr.is_some() || out.insc.is_some() || out.diary.is_some())
        .then_some(out)
}

/// Parse one corpus document's S3 key (+ title fallback) into its
/// case identity. None = not a recognisable case document (skipped
/// by the backfill, counted, never guessed).
pub fn parse_document(doc: &DocInput) -> Option<ParsedCase> {
    let key = doc
        .source_uri
        .strip_prefix("s3://")
        .map(|rest| rest.split_once('/').map(|(_, k)| k).unwrap_or(rest))
        .unwrap_or(&doc.source_uri);
    let segments: Vec<&str> = key.split('/').filter(|s| !s.is_empty()).collect();
    let file = *segments.last()?;
    let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
    let path_year = segments.iter().find_map(|s| {
        s.parse::<i64>().ok().filter(|y| (1900..=2100).contains(y))
    });

    // Filename parts (tribunal naming): CaseNo__App_vs_Resp__Date__id
    let parts: Vec<&str> = stem.split("__").collect();
    let real_date = |p: &str| {
        chrono::NaiveDate::parse_from_str(p, "%Y-%m-%d")
            .ok()
            .map(|d| d.format("%Y-%m-%d").to_string())
    };
    let order_date = parts
        .iter()
        .find_map(|p| real_date(p.trim()))
        // SC party-named keys: "2010-05-01_ALPHA_v_BETA_2010_INSC_123"
        .or_else(|| stem.get(..10).and_then(real_date))
        .or_else(|| doc.decided_on.as_deref().and_then(real_date));
    let parties = parts
        .iter()
        .find_map(|p| parties_from(p))
        .or_else(|| parties_from(&doc.title));
    let (petitioners, respondents) = parties.clone().unwrap_or_default();
    let title = parties.map(|(p, r)| format!("{} vs {}", p.join(" & "), r.join(" & ")));
    let header = doc.header_text.as_deref().and_then(extract_header_citation);
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    if let Some(h) = &header {
        if let Some(d) = &h.diary { aliases.insert("diary_number".into(), d.clone()); }
        if let Some(i) = &h.insc { aliases.insert("insc".into(), i.clone()); }
    }
    // INSC in key is authoritative alias (header INSC may cite another case).
    {
        let toks: Vec<String> = stem.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty()).map(|t| t.to_uppercase()).collect();
        if let Some(at) = toks.iter().position(|t| t == "INSC") {
            if let (Some(y), Some(n)) = (toks.get(at.wrapping_sub(1)), toks.get(at + 1)) {
                if y.parse::<i64>().is_ok_and(|y| (1900..=2100).contains(&y)) {
                    aliases.insert("insc".into(), format!("{y} INSC {}", n.trim_start_matches('0')));
                }
            }
        }
    }
    let header_extracted = header.as_ref().is_some_and(|h| h.number.is_some() || h.cnr.is_some());

    // CNR keys (High Courts): canonical key is the CNR itself.
    if let Some(cnr) = find_cnr(key).or_else(|| header.as_ref().and_then(|h| h.cnr.clone())) {
        let detect = crate::court_registry::registry().detect_cnr(&cnr);
        let case_number = cnr[6..12].trim_start_matches('0').to_string();
        return Some(ParsedCase {
            canonical_key: cnr.clone(),
            court_code: detect
                .as_ref()
                .map(|d| d.court.clone())
                .unwrap_or_else(|| "HC".to_string()),
            bench_code: detect.and_then(|d| d.bench),
            case_type: None,
            case_number: Some(if case_number.is_empty() { "0".into() } else { case_number }),
            case_year: cnr[12..16].parse().ok(),
            cnr: Some(cnr),
            title,
            petitioners,
            respondents,
            order_date,
            aliases,
            header_extracted,
        });
    }

    if segments.len() < 2 {
        return None;
    }
    let court_raw = slug(segments[0]);
    let court_code = match court_raw.as_str() {
        "SC" | "SUPREME-COURT" | "SUPREMECOURT" | "SUPREME-COURT-OF-INDIA" => "SC".to_string(),
        other => other.to_string(),
    };
    if segments.len() < 3 && court_code != "SC" {
        return None;
    }
    // <Tribunal>/<Bench>/<Year>/<file> — bench segment present when
    // the second segment is not the year.
    let bench_segment = if segments.len() > 2 && segments[1].parse::<i64>().is_err() {
        Some(segments[1])
    } else {
        None
    };
    // Filename first; SC party-named files carry the citation in
    // the title ("Civil Appeal No. 1926 of 2010 — A vs B").
    let parsed_no = header.as_ref().and_then(|h| match (&h.case_type, &h.number) {
        (Some(t), Some(n)) => Some((t.clone(), n.clone(), h.year.or(path_year))),
        _ => None,
    }).or_else(|| parse_case_no(parts[0], path_year)).or_else(|| {
        (court_code == "SC").then(|| {
            // Citation window only — party names after it must
            // not pollute the case type.
            let upper = doc.title.to_uppercase();
            let at = ["CIVIL APPEAL", "CRIMINAL APPEAL", "C.A.", "SLP"]
                .iter().filter_map(|w| upper.find(w)).min()?;
            let tail = &doc.title[at..];
            // Cut at the end of the first year-shaped number.
            let mut end = tail.len().min(48);
            let bytes = tail.as_bytes();
            for i in 0..bytes.len().saturating_sub(3) {
                if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit())
                    && tail[i..i + 4].parse::<i64>().is_ok_and(|y| (1900..=2100).contains(&y)) {
                    end = i + 4;
                    break;
                }
            }
            let window = &tail[..end];
            let (ty, num, year) = parse_case_number_input(window)?;
            Some((normalize_case_type(&ty?), num, year.or(path_year)))
        }).flatten()
    }).or_else(|| {
        // SC bucket majority form: party-named key, INSC neutral
        // citation, no case number anywhere in key/title. Group
        // under INSC identity so the judgment is searchable at
        // all; CA/SLP number needs header-text extraction.
        if court_code != "SC" { return None; }
        let toks: Vec<String> = stem.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty()).map(|t| t.to_uppercase()).collect();
        let at = toks.iter().position(|t| t == "INSC")?;
        let num = toks.get(at + 1)?.trim_start_matches('0');
        if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) { return None; }
        let year = toks.get(at.wrapping_sub(1))
            .and_then(|t| t.parse::<i64>().ok())
            .filter(|y| (1900..=2100).contains(y)).or(path_year);
        Some(("INSC".to_string(), num.to_string(), year))
    });
    let (case_type, case_number, case_year) = parsed_no?;
    // SC has one bench (SC:PB, the lookup default): grouped key
    // must equal lookup key, never SC:-:...
    let bench_code = if court_code == "SC" {
        Some("SC:PB".to_string())
    } else {
        bench_segment.map(|b| bench_code_for(&court_code, b))
    };
    let canonical_key = format!(
        "{}:{}:{}:{}:{}",
        court_code,
        bench_code.as_deref().unwrap_or("-"),
        case_type,
        case_number,
        case_year.map(|y| y.to_string()).unwrap_or_else(|| "-".into())
    );
    Some(ParsedCase {
        canonical_key,
        court_code,
        bench_code,
        case_type: Some(case_type),
        case_number: Some(case_number),
        case_year,
        cnr: None,
        title,
        petitioners,
        respondents,
        order_date,
        aliases,
        header_extracted,
    })
}

// ---------------------------------------------------------------------------
// Grouping backfill + store
// ---------------------------------------------------------------------------

/// One sync snapshot (migration-011 court_case_snapshots shape).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CaseSnapshot {
    pub id: String,
    pub case_key: String,
    pub source: String,
    pub payload: serde_json::Value,
    pub fetched_at: String,
}

/// One detected change (court_change_events shape). `field` is
/// status | next_date | new_order | disposal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChangeEvent {
    pub id: String,
    pub case_key: String,
    pub field: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub source: String,
    pub detected_at: String,
}

/// Corpus-ingest queue record for a fetched/linked public order
/// PDF: source_uri + meta only; bytes are fetched by the ingest
/// pipeline, never staged here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IngestQueueEntry {
    pub id: String,
    pub case_key: String,
    pub source_uri: String,
    pub content_hash: String,
    pub order_date: Option<String>,
    pub meta: serde_json::Value,
    pub queued_at: String,
    #[serde(default = "queued_status")]
    pub status: String,
}

fn queued_status() -> String {
    "queued".to_string()
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct MergeReport {
    pub events: Vec<ChangeEvent>,
    pub new_orders: usize,
    pub new_hearings: usize,
    pub ingest_queued: usize,
    /// Non-final orders kept private, NOT queued for corpus ingest.
    pub corpus_skipped: usize,
}

/// Canonical key for a lookup: CNR itself, else
/// COURT:BENCH:TYPE:NUMBER:YEAR (bench `-` when unknown), matching
/// the Phase B grouping keys.
pub fn canonical_key(
    court: &str,
    bench: Option<&str>,
    case_type: Option<&str>,
    number: Option<&str>,
    year: Option<i64>,
    cnr: Option<&str>,
) -> String {
    if let Some(cnr) = cnr.map(|c| c.trim().to_uppercase()).filter(|c| !c.is_empty()) {
        return cnr;
    }
    let ty: String = case_type
        .unwrap_or("-")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_uppercase();
    let parsed_num = number.and_then(|n| parse_case_number_input(n).map(|(_, v, _)| v));
    let num_owned;
    let num = match &parsed_num {
        Some(v) => v.as_str(),
        None => {
            num_owned = number.unwrap_or("-").trim().trim_start_matches('0').to_string();
            &num_owned
        }
    };
    format!(
        "{}:{}:{}:{}:{}",
        court.trim().to_uppercase(),
        bench.filter(|b| !b.trim().is_empty()).unwrap_or("-"),
        if ty.is_empty() { "-".to_string() } else { ty },
        if num.is_empty() { "0" } else { num },
        year.map(|y| y.to_string()).unwrap_or_else(|| "-".into())
    )
}

/// Hearing proposal from a synced next-date change (Phase D),
/// following the order-proposal pattern: writes nothing to the
/// matter until a human confirms; discard writes nothing at all.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HearingProposalRecord {
    pub id: String,
    pub matter_id: String,
    pub space_id: Option<String>,
    pub case_key: String,
    /// YYYY-MM-DD proposed next hearing date.
    pub proposed_date: String,
    pub source: String,
    /// pending | confirmed | discarded
    pub status: String,
    pub hearing_id: Option<String>,
    pub created_at: String,
}

/// Keep only the newest `cap` entries for `case_key` (vec is in
/// append/chronological order).
fn prune_per_case<T>(items: &mut Vec<T>, case_key: &str, key_of: impl Fn(&T) -> &str) {
    const CAP: usize = 100;
    let total = items.iter().filter(|x| key_of(x) == case_key).count();
    if total <= CAP {
        return;
    }
    let mut drop = total - CAP;
    items.retain(|x| {
        if key_of(x) == case_key && drop > 0 {
            drop -= 1;
            false
        } else {
            true
        }
    });
}

#[derive(Default, Serialize, Deserialize)]
struct CourtCaseData {
    cases: BTreeMap<String, CourtCase>,
    #[serde(default)]
    links: Vec<CaseLink>,
    #[serde(default)]
    snapshots: Vec<CaseSnapshot>,
    #[serde(default)]
    change_events: Vec<ChangeEvent>,
    #[serde(default)]
    ingest_queue: Vec<IngestQueueEntry>,
    #[serde(default)]
    proposals: Vec<HearingProposalRecord>,
}

pub struct CourtCaseStore {
    data: RwLock<CourtCaseData>,
    path: PathBuf,
    /// Grouping watermark: corpus doc count at last grouping.
    /// Regroup only when it changes (a lookup shell existing must
    /// not block grouping, and an unchanged corpus must not
    /// re-clone/re-group on every read).
    grouped_count: Mutex<Option<usize>>,
    /// Single-flight grouping.
    grouping_lock: Mutex<()>,
}

impl CourtCaseStore {
    pub fn new() -> Self {
        Self {
            data: RwLock::new(CourtCaseData::default()),
            path: PathBuf::new(),
            grouped_count: Mutex::new(None),
            grouping_lock: Mutex::new(()),
        }
    }

    pub fn load(path: PathBuf) -> Self {
        let data: CourtCaseData = crate::json_store::load(&path);
        Self {
            data: RwLock::new(data),
            path,
            grouped_count: Mutex::new(None),
            grouping_lock: Mutex::new(()),
        }
    }

    /// Re-read the JSON file (standby promotion reload, C1) and
    /// reset the grouping watermark so the promoted writer
    /// regroups against the current corpus.
    pub fn reload(&self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        *self.data.write().unwrap() = crate::json_store::load(&self.path);
        *self.grouped_count.lock().unwrap() = None;
    }

    fn save(&self, data: &CourtCaseData) {
        if !self.path.as_os_str().is_empty() {
            crate::json_store::save(&self.path, data, false);
        }
    }

    /// Group only when the corpus doc count changed since the
    /// last grouping. `load_docs` runs at most once per change,
    /// single-flight. Returns true when grouping ran.
    pub fn group_if_changed(
        &self,
        corpus_count: usize,
        load_docs: impl FnOnce() -> Vec<DocInput>,
    ) -> bool {
        let _guard = self.grouping_lock.lock().unwrap();
        if *self.grouped_count.lock().unwrap() == Some(corpus_count) {
            return false;
        }
        let docs = load_docs();
        self.group_documents(&docs);
        *self.grouped_count.lock().unwrap() = Some(corpus_count);
        true
    }

    pub fn is_empty(&self) -> bool {
        self.data.read().unwrap().cases.is_empty()
    }

    /// Idempotent grouping: merge parsed documents into cases.
    /// Re-running over the same documents changes nothing
    /// (new_cases/new_documents = 0, totals identical).
    pub fn group_documents(&self, docs: &[DocInput]) -> GroupingCounts {
        let mut counts = GroupingCounts { documents_seen: docs.len(), ..Default::default() };
        let mut dirty = false;
        let mut data = self.data.write().unwrap();
        for doc in docs {
            if !doc.source_uri.starts_with("s3://") {
                counts.documents_skipped += 1; // user upload, never corpus case
                continue;
            }
            if doc.header_text.is_some() { counts.header_scanned += 1; }
            let Some(p) = parse_document(doc) else {
                counts.documents_skipped += 1;
                if doc.header_text.is_none() { counts.header_candidates += 1; }
                continue;
            };
            counts.documents_parsed += 1;
            if p.header_extracted { counts.header_extracted += 1; }
            if p.case_type.as_deref() == Some("INSC") && doc.header_text.is_none() {
                counts.header_candidates += 1;
            }
            // INSC shell from earlier grouping merges into the
            // case-number case once header extraction identifies it.
            if let Some(insc) = p.aliases.get("insc") {
                let parts: Vec<&str> = insc.split_whitespace().collect();
                if parts.len() == 3 && p.case_type.as_deref() != Some("INSC") {
                    let shell_key = format!("SC:SC:PB:INSC:{}:{}", parts[2], parts[0]);
                    if shell_key != p.canonical_key {
                        if let Some(shell) = data.cases.remove(&shell_key) {
                            counts.insc_aliased += 1;
                            dirty = true;
                            for link in data.links.iter_mut() {
                                if link.case_key == shell_key {
                                    link.case_key = p.canonical_key.clone();
                                }
                            }
                            let entry = data.cases.entry(p.canonical_key.clone())
                                .or_insert_with(|| CourtCase {
                                    canonical_key: p.canonical_key.clone(),
                                    court_code: p.court_code.clone(),
                                    bench_code: p.bench_code.clone(),
                                    case_type: p.case_type.clone(),
                                    case_number: p.case_number.clone(),
                                    case_year: p.case_year,
                                    title: shell.title.clone(),
                                    source: "corpus".to_string(),
                                    provenance: serde_json::json!({"grouped_from": "corpus_documents"}),
                                    ..Default::default()
                                });
                            for d in shell.documents {
                                if !entry.documents.iter().any(|x| x.content_hash == d.content_hash) {
                                    entry.documents.push(d);
                                }
                            }
                            merge_names(&mut entry.petitioners, shell.petitioners);
                            merge_names(&mut entry.respondents, shell.respondents);
                        }
                    }
                }
            }
            let entry = data.cases.entry(p.canonical_key.clone()).or_insert_with(|| {
                counts.new_cases += 1;
                CourtCase {
                    canonical_key: p.canonical_key.clone(),
                    court_code: p.court_code.clone(),
                    bench_code: p.bench_code.clone(),
                    case_type: p.case_type.clone(),
                    case_number: p.case_number.clone(),
                    case_year: p.case_year,
                    cnr: p.cnr.clone(),
                    title: p.title.clone(),
                    source: "corpus".to_string(),
                    provenance: serde_json::json!({"grouped_from": "corpus_documents"}),
                    ..Default::default()
                }
            });
            for (k, v) in &p.aliases {
                if entry.aliases.get(k) != Some(v) {
                    entry.aliases.insert(k.clone(), v.clone());
                    dirty = true;
                }
            }
            if entry.title.is_none() && p.title.is_some() {
                entry.title = p.title.clone();
                dirty = true;
            }
            let (np, nr) = (entry.petitioners.len(), entry.respondents.len());
            merge_names(&mut entry.petitioners, p.petitioners);
            merge_names(&mut entry.respondents, p.respondents);
            dirty |= entry.petitioners.len() != np || entry.respondents.len() != nr;
            if let Some(d) = &p.order_date {
                if entry.last_order_date.as_deref().is_none_or(|cur| d.as_str() > cur) {
                    entry.last_order_date = Some(d.clone());
                    dirty = true;
                }
            }
            let case_doc = CaseDocument {
                doc_id: Some(doc.id.clone()),
                source_uri: doc.source_uri.clone(),
                order_date: p.order_date.clone(),
                content_hash: doc.id.clone(),
                title: Some(doc.title.clone()),
                order_type: Some(classify_order_type(
                    None, Some(&doc.title), &doc.source_uri).to_string()),
            };
            if !entry.documents.iter().any(|d| {
                d.order_date == case_doc.order_date && d.content_hash == case_doc.content_hash
            }) {
                entry.documents.push(case_doc);
                entry.facets_checked = false; // new order title may classify
                counts.new_documents += 1;
                dirty = true;
            }
        }
        for case in data.cases.values_mut() {
            case.documents.sort_by(|a, b| {
                a.order_date.cmp(&b.order_date).then(a.source_uri.cmp(&b.source_uri))
            });
            case.hearings.sort_by(|a, b| a.hearing_date.cmp(&b.hearing_date));
        }
        counts.cases = data.cases.len();
        for case in data.cases.values() {
            *counts.cases_by_court.entry(case.court_code.clone()).or_default() += 1;
        }
        counts.case_documents = data.cases.values().map(|c| c.documents.len()).sum();
        if dirty || counts.new_cases > 0 {
            self.save(&data);
        }
        counts
    }

    /// Dry-run: group into a throwaway store, report counts, mutate
    /// nothing. This is the operator's pre-flight for the backfill.
    pub fn dry_run(docs: &[DocInput]) -> GroupingCounts {
        CourtCaseStore::new().group_documents(docs)
    }

    /// Merge one verified final order found by chunk-content
    /// citation search (judgment chunked under a wrong filename
    /// or with no documents row, so filename grouping and the
    /// header scan never saw it). Caller verified the header
    /// citation equals this case's canonical identity and the
    /// order is final; this only records it, labelled
    /// chunk-content provenance. Idempotent by doc_id.
    /// Returns true when the case now carries the document.
    pub fn merge_chunk_content(
        &self,
        case_key: &str,
        doc_id: &str,
        title: Option<String>,
        source_uri: String,
        order_date: Option<String>,
        insc: Option<String>,
    ) -> bool {
        let mut data = self.data.write().unwrap();
        let Some(case) = data.cases.get_mut(case_key) else {
            return false;
        };
        let mut dirty = false;
        if !case.documents.iter().any(|d| d.content_hash == doc_id) {
            case.documents.push(CaseDocument {
                doc_id: Some(doc_id.to_string()),
                source_uri,
                order_date: order_date.clone(),
                content_hash: doc_id.to_string(),
                title,
                order_type: Some("final".to_string()),
            });
            case.facets_checked = false;
            dirty = true;
        }
        if let Some(d) = &order_date {
            if case.last_order_date.as_deref().is_none_or(|cur| d.as_str() > cur) {
                case.last_order_date = Some(d.clone());
                dirty = true;
            }
        }
        if let Some(insc) = insc {
            if case.aliases.get("insc") != Some(&insc) {
                case.aliases.insert("insc".to_string(), insc);
                dirty = true;
            }
        }
        if !case.provenance.is_object() {
            case.provenance = serde_json::json!({});
        }
        if case.provenance["grouped_from"] != "chunk-content" {
            case.provenance["grouped_from"] = serde_json::json!("chunk-content");
            case.provenance["chunk_content_doc_id"] = serde_json::json!(doc_id);
            dirty = true;
        }
        if case.source == "user-lookup" {
            case.source = "chunk-content".to_string();
            dirty = true;
        }
        if dirty {
            self.save(&data);
        }
        true
    }

    pub fn search(&self, q: &SearchQuery) -> Vec<CourtCase> {
        self.search_page(q, &|_| None).hits.into_iter().map(|h| h.case).collect()
    }

    /// Research search (G3): exact identifier hits first, then
    /// newest order; facet counts per dimension over the set
    /// filtered by every OTHER dimension. `family_of` maps a
    /// court code to its registry family (court type) — the store
    /// itself stays registry-free. Filter/sort/count on
    /// references; clone only the page returned.
    pub fn search_page(
        &self,
        q: &SearchQuery,
        family_of: &dyn Fn(&str) -> Option<String>,
    ) -> SearchPage {
        let data = self.data.read().unwrap();
        let all: Vec<&CourtCase> = data.cases.values().collect();
        let mut hits: Vec<(&CourtCase, &'static str, bool)> = all
            .iter()
            .filter(|c| matches_query(c, q, None))
            .filter_map(|c| match_reason(c, q).map(|(r, exact)| (*c, r, exact)))
            .collect();
        let latest_final = |c: &CourtCase| c.documents.iter()
            .filter(|d| is_final_order(d)).filter_map(|d| d.order_date.clone()).max();
        hits.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then(latest_final(b.0).cmp(&latest_final(a.0)))
                .then(a.0.canonical_key.cmp(&b.0.canonical_key))
        });
        let total = hits.len();
        hits.truncate(q.limit.clamp(1, 200));
        let facets = FACET_DIMS
            .iter()
            .map(|dim| {
                let mut counts: BTreeMap<String, usize> = BTreeMap::new();
                for c in all.iter().filter(|c| {
                    matches_query(c, q, Some(dim)) && match_reason(c, q).is_some()
                }) {
                    for v in facet_values(c, dim, family_of) {
                        *counts.entry(v).or_default() += 1;
                    }
                }
                let mut list: Vec<FacetCount> = counts
                    .into_iter()
                    .map(|(value, count)| FacetCount { label: value.clone(), value, count })
                    .collect();
                list.sort_by(|a, b| b.count.cmp(&a.count).then(a.value.cmp(&b.value)));
                list.truncate(100);
                (dim.to_string(), list)
            })
            .collect();
        SearchPage {
            hits: hits
                .into_iter()
                .map(|(c, r, exact)| SearchHit {
                    case: c.clone(),
                    match_reason: r.to_string(),
                    exact,
                })
                .collect(),
            total,
            facets,
        }
    }

    pub fn all_cases(&self) -> Vec<CourtCase> {
        self.data.read().unwrap().cases.values().cloned().collect()
    }

    pub fn get(&self, canonical_key: &str) -> Option<CourtCase> {
        self.data.read().unwrap().cases.get(canonical_key).cloned()
    }

    pub fn links_for(&self, case_key: &str) -> Vec<CaseLink> {
        self.data
            .read()
            .unwrap()
            .links
            .iter()
            .filter(|l| l.case_key == case_key)
            .cloned()
            .collect()
    }

    pub fn all_links(&self) -> Vec<CaseLink> {
        self.data.read().unwrap().links.clone()
    }

    pub fn links_for_matter(&self, matter_id: &str) -> Vec<CaseLink> {
        self.data
            .read()
            .unwrap()
            .links
            .iter()
            .filter(|l| l.matter_id == matter_id)
            .cloned()
            .collect()
    }

    /// Link a case to a matter (idempotent). Permission is the
    /// route's job (Space editor/owner, no admin bypass).
    pub fn link(&self, link: CaseLink) -> CaseLink {
        let mut data = self.data.write().unwrap();
        if let Some(existing) = data
            .links
            .iter()
            .find(|l| l.matter_id == link.matter_id && l.case_key == link.case_key)
        {
            return existing.clone();
        }
        data.links.push(link.clone());
        self.save(&data);
        link
    }

    pub fn unlink(&self, matter_id: &str, case_key: &str) -> bool {
        let mut data = self.data.write().unwrap();
        let before = data.links.len();
        data.links
            .retain(|l| !(l.matter_id == matter_id && l.case_key == case_key));
        let removed = data.links.len() != before;
        if removed {
            self.save(&data);
        }
        removed
    }

    /// Lookup shell: create the case row on a DB miss (provenance
    /// user-lookup) or return the existing row untouched.
    pub fn upsert_shell(&self, shell: CourtCase) -> (CourtCase, bool) {
        let mut data = self.data.write().unwrap();
        if let Some(existing) = data.cases.get(&shell.canonical_key) {
            return (existing.clone(), false);
        }
        // CNR shell may already exist under a grouping key (or the
        // reverse): match on CNR before creating a duplicate.
        if let Some(cnr) = &shell.cnr {
            if let Some(existing) = data
                .cases
                .values()
                .find(|c| c.cnr.as_deref().is_some_and(|v| v.eq_ignore_ascii_case(cnr)))
            {
                return (existing.clone(), false);
            }
        }
        data.cases.insert(shell.canonical_key.clone(), shell.clone());
        self.save(&data);
        (shell, true)
    }

    pub fn change_events(&self, case_key: Option<&str>) -> Vec<ChangeEvent> {
        let mut out: Vec<ChangeEvent> = self
            .data
            .read()
            .unwrap()
            .change_events
            .iter()
            .filter(|e| case_key.is_none_or(|k| e.case_key == k))
            .cloned()
            .collect();
        out.sort_by(|a, b| b.detected_at.cmp(&a.detected_at));
        out
    }

    pub fn snapshots(&self, case_key: &str) -> Vec<CaseSnapshot> {
        self.data
            .read()
            .unwrap()
            .snapshots
            .iter()
            .filter(|s| s.case_key == case_key)
            .cloned()
            .collect()
    }

    pub fn ingest_queue(&self) -> Vec<IngestQueueEntry> {
        self.data.read().unwrap().ingest_queue.clone()
    }

    /// Merge one delta into a case, no duplicates: orders unique
    /// (order_date, content_hash), hearings unique (business,
    /// hearing, purpose), parties/judges deduped by normalised
    /// name. Status/next come from the delta (newest source);
    /// next falls back to the latest future hearing in the delta.
    /// Every sync writes a snapshot; diffs write change_events.
    /// Public order PDFs (http source_uri) get an ingest-queue
    /// record, once per (source_uri, hash).
    pub fn apply_delta(
        &self,
        case_key: &str,
        delta: &crate::court_sync::CaseDelta,
        fetched_at: &str,
        today: &str,
    ) -> Option<MergeReport> {
        let mut data = self.data.write().unwrap();
        let mut report = MergeReport::default();
        let mut events: Vec<ChangeEvent> = Vec::new();
        let mut queue: Vec<IngestQueueEntry> = Vec::new();
        let mut new_next: Option<String> = None;
        {
            let case = data.cases.get_mut(case_key)?;
            let mut event = |field: &str, old: Option<String>, new: Option<String>| {
                events.push(ChangeEvent {
                    id: legal_rag_common::new_id(),
                    case_key: case_key.to_string(),
                    field: field.to_string(),
                    old_value: old,
                    new_value: new,
                    source: delta.source.clone(),
                    detected_at: fetched_at.to_string(),
                });
            };
            if let Some(status) = delta.status.as_ref().map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                if case.status.as_deref() != Some(status.as_str()) {
                    let was_disposed = crate::court_sync::is_disposed(case.status.as_deref());
                    event("status", case.status.clone(), Some(status.clone()));
                    if !was_disposed && crate::court_sync::is_disposed(Some(&status)) {
                        event("disposal", None, Some(status.clone()));
                        if case.disposal_nature.is_none() {
                            case.disposal_nature = Some(status.clone());
                        }
                    }
                    case.status = Some(status);
                }
            }
            let next = delta.next_hearing_date.clone().or_else(|| {
                delta
                    .hearings
                    .iter()
                    .filter_map(|h| h.hearing_date.clone())
                    .filter(|d| d.as_str() >= today)
                    .min()
            });
            if let Some(next) = next {
                if case.next_hearing_date.as_deref() != Some(next.as_str()) {
                    event("next_date", case.next_hearing_date.clone(), Some(next.clone()));
                    new_next = Some(next.clone());
                    case.next_hearing_date = Some(next);
                }
            }
            for h in &delta.hearings {
                let purpose_key = h.purpose.as_deref().unwrap_or("").trim().to_lowercase();
                let dup = case.hearings.iter().any(|e| {
                    e.business_date == h.business_date
                        && e.hearing_date == h.hearing_date
                        && e.purpose.as_deref().unwrap_or("").trim().to_lowercase() == purpose_key
                });
                if !dup {
                    case.hearings.push(h.clone());
                    report.new_hearings += 1;
                }
                if let Some(j) = &h.judge {
                    merge_names(&mut case.judges, vec![j.clone()]);
                }
            }
            case.hearings.sort_by(|a, b| a.hearing_date.cmp(&b.hearing_date));
            for o in &delta.orders {
                let dup = case
                    .documents
                    .iter()
                    .any(|e| e.order_date == o.order_date && e.content_hash == o.content_hash);
                if dup {
                    // Re-import may classify a stored unknown order
                    // as final (or interim): upgrade the record.
                    if let Some(e) = case.documents.iter_mut().find(|e| {
                        e.order_date == o.order_date && e.content_hash == o.content_hash
                    }) {
                        e.order_type = Some(order_type_of(o).to_string());
                    }
                }
                if !dup {
                    let mut doc = o.clone();
                    doc.order_type = Some(order_type_of(o).to_string());
                    case.documents.push(doc);
                    case.facets_checked = false;
                    report.new_orders += 1;
                    event(
                        "new_order",
                        None,
                        Some(o.order_date.clone().unwrap_or_else(|| o.source_uri.clone())),
                    );
                    if let Some(d) = &o.order_date {
                        if case.last_order_date.as_deref().is_none_or(|cur| d.as_str() > cur) {
                            case.last_order_date = Some(d.clone());
                        }
                    }
                }
                if o.source_uri.starts_with("http") && !is_final_order(o) {
                    // JISHAN rule: interim/daily/unknown never
                    // enter the corpus pipeline; the order stays
                    // on the private case record above.
                    report.corpus_skipped += 1;
                } else if o.source_uri.starts_with("http") {
                    queue.push(IngestQueueEntry {
                        id: legal_rag_common::new_id(),
                        case_key: case_key.to_string(),
                        source_uri: o.source_uri.clone(),
                        content_hash: o.content_hash.clone(),
                        order_date: o.order_date.clone(),
                        meta: serde_json::json!({
                            "source": delta.source, "title": o.title,
                            "order_type": order_type_of(o),
                        }),
                        queued_at: fetched_at.to_string(),
                        status: "queued".to_string(),
                    });
                }
            }
            case.documents.sort_by(|a, b| {
                a.order_date.cmp(&b.order_date).then(a.source_uri.cmp(&b.source_uri))
            });
            merge_names(&mut case.petitioners, delta.petitioners.clone());
            merge_names(&mut case.respondents, delta.respondents.clone());
            merge_names(&mut case.judges, delta.judges.clone());
            if case.title.is_none()
                && !case.petitioners.is_empty()
                && !case.respondents.is_empty()
            {
                case.title = Some(format!(
                    "{} vs {}",
                    case.petitioners.join(" & "),
                    case.respondents.join(" & ")
                ));
            }
            case.last_synced_at = Some(fetched_at.to_string());
            case.source = delta.source.clone();
            let mut provenance = serde_json::json!({
                "last_source": delta.source,
                "source_url": delta.source_url,
                "fetched_at": fetched_at,
            });
            if let Some(actor) = &delta.actor {
                provenance["imported_by"] = serde_json::json!(actor);
            } else if let Some(prev) = case.provenance.get("imported_by").cloned() {
                provenance["imported_by"] = prev;
            }
            if let Some(prev) = case.provenance.get("created_by").cloned() {
                provenance["created_by"] = prev;
            }
            // CC-BY attribution survives later deltas (cause list,
            // sync, manual import) — it is a licence obligation.
            if let Some(prev) = case.provenance.get("open_data").cloned() {
                provenance["open_data"] = prev;
            }
            case.provenance = provenance;
        }
        for entry in queue {
            if !data.ingest_queue.iter().any(|e| {
                e.source_uri == entry.source_uri && e.content_hash == entry.content_hash
            }) {
                data.ingest_queue.push(entry);
                report.ingest_queued += 1;
            }
        }
        data.snapshots.push(CaseSnapshot {
            id: legal_rag_common::new_id(),
            case_key: case_key.to_string(),
            source: delta.source.clone(),
            payload: serde_json::to_value(delta).unwrap_or_default(),
            fetched_at: fetched_at.to_string(),
        });
        report.events = events.clone();
        data.change_events.extend(events);
        // Cap per case: snapshots/events are a diff substrate, not
        // an unbounded log (keep the newest 100 of each per case).
        prune_per_case(&mut data.snapshots, case_key, |x| &x.case_key);
        prune_per_case(&mut data.change_events, case_key, |x| &x.case_key);
        // Phase D: a next-date change proposes a hearing on every
        // linked matter (pending only; confirm creates, discard
        // writes nothing). Deduped per matter+date while pending.
        if let Some(date) = new_next {
            let links: Vec<CaseLink> = data
                .links
                .iter()
                .filter(|l| l.case_key == case_key)
                .cloned()
                .collect();
            for link in links {
                let dup = data.proposals.iter().any(|p| {
                    p.matter_id == link.matter_id
                        && p.case_key == case_key
                        && p.proposed_date == date
                        && p.status == "pending"
                });
                if !dup {
                    data.proposals.push(HearingProposalRecord {
                        id: legal_rag_common::new_id(),
                        matter_id: link.matter_id,
                        space_id: link.space_id,
                        case_key: case_key.to_string(),
                        proposed_date: date.clone(),
                        source: delta.source.clone(),
                        status: "pending".to_string(),
                        hearing_id: None,
                        created_at: fetched_at.to_string(),
                    });
                }
            }
        }
        self.save(&data);
        Some(report)
    }

    /// Add a pending hearing proposal (G4 add-to-workspace),
    /// deduped per matter+case+date while pending. Returns true
    /// when a new proposal was written. Never creates a hearing.
    pub fn add_proposal(&self, proposal: HearingProposalRecord) -> bool {
        let mut data = self.data.write().unwrap();
        let dup = data.proposals.iter().any(|p| {
            p.matter_id == proposal.matter_id
                && p.case_key == proposal.case_key
                && p.proposed_date == proposal.proposed_date
                && p.status == "pending"
        });
        if dup {
            return false;
        }
        data.proposals.push(proposal);
        self.save(&data);
        true
    }

    /// G4b near-matches: other cases sharing a party/advocate name
    /// token with `case` (fuzzy suggestion only — never merged).
    /// Same-court first, then most shared tokens. Clones capped.
    pub fn near_matches(&self, case: &CourtCase, limit: usize) -> Vec<CourtCase> {
        fn tokens(names: &[String]) -> std::collections::HashSet<String> {
            names
                .iter()
                .flat_map(|n| {
                    n.to_lowercase()
                        .split(|c: char| !c.is_alphanumeric())
                        .filter(|t| t.len() > 2)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .collect()
        }
        let mine = tokens(
            &case
                .petitioners
                .iter()
                .chain(&case.respondents)
                .chain(&case.advocates)
                .cloned()
                .collect::<Vec<_>>(),
        );
        if mine.is_empty() {
            return Vec::new();
        }
        let data = self.data.read().unwrap();
        let mut scored: Vec<(bool, usize, &CourtCase)> = data
            .cases
            .values()
            .filter(|c| c.canonical_key != case.canonical_key)
            .filter_map(|c| {
                let theirs = tokens(
                    &c.petitioners
                        .iter()
                        .chain(&c.respondents)
                        .chain(&c.advocates)
                        .cloned()
                        .collect::<Vec<_>>(),
                );
                let shared = mine.intersection(&theirs).count();
                (shared > 0).then_some((c.court_code == case.court_code, shared, c))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then(b.2.last_order_date.cmp(&a.2.last_order_date))
        });
        scored.truncate(limit);
        scored.into_iter().map(|(_, _, c)| c.clone()).collect()
    }

    pub fn proposals_for_case(&self, case_key: &str) -> Vec<HearingProposalRecord> {
        self.data
            .read()
            .unwrap()
            .proposals
            .iter()
            .filter(|p| p.case_key == case_key)
            .cloned()
            .collect()
    }

    pub fn proposal(&self, id: &str) -> Option<HearingProposalRecord> {
        self.data.read().unwrap().proposals.iter().find(|p| p.id == id).cloned()
    }

    /// Mark a pending proposal confirmed/discarded. Returns the
    /// updated record; None when missing or already decided.
    pub fn decide_proposal(
        &self,
        id: &str,
        status: &str,
        hearing_id: Option<String>,
    ) -> Option<HearingProposalRecord> {
        let mut data = self.data.write().unwrap();
        let p = data.proposals.iter_mut().find(|p| p.id == id && p.status == "pending")?;
        p.status = status.to_string();
        p.hearing_id = hearing_id;
        let out = p.clone();
        self.save(&data);
        Some(out)
    }

    /// Reopen a claimed proposal whose hearing creation failed
    /// (claim-first confirm rollback): confirmed + no hearing
    /// yet -> pending again.
    pub fn reopen_proposal(&self, id: &str) -> bool {
        let mut data = self.data.write().unwrap();
        let Some(p) = data
            .proposals
            .iter_mut()
            .find(|p| p.id == id && p.status == "confirmed" && p.hearing_id.is_none())
        else {
            return false;
        };
        p.status = "pending".to_string();
        self.save(&data);
        true
    }

    /// Attach the created hearing to a claimed proposal.
    pub fn set_proposal_hearing(&self, id: &str, hearing_id: &str) {
        let mut data = self.data.write().unwrap();
        if let Some(p) = data.proposals.iter_mut().find(|p| p.id == id) {
            p.hearing_id = Some(hearing_id.to_string());
            self.save(&data);
        }
    }

    /// Cache a generated summary/headnote on the case (Phase E).
    #[allow(clippy::too_many_arguments)]
    pub fn set_summary(
        &self,
        case_key: &str,
        summary: String,
        headnote: Option<String>,
        key_facts: Vec<String>,
        hash: String,
        model: Option<String>,
        method: &str,
        citations: Vec<SummaryCitation>,
        generated_at: &str,
    ) -> Option<CourtCase> {
        let mut data = self.data.write().unwrap();
        let case = data.cases.get_mut(case_key)?;
        // Never overwrite an LLM summary with the extractive
        // fallback (e.g. provider down on a forced regen).
        if method == "extractive" && case.summary_method.as_deref() == Some("llm") {
            return Some(case.clone());
        }
        case.summary = Some(summary);
        case.summary_generated_at = Some(generated_at.to_string());
        case.headnote = headnote;
        case.headnote_generated_at = Some(generated_at.to_string());
        case.key_facts = key_facts;
        case.summary_hash = Some(hash);
        case.summary_model = model;
        case.summary_method = Some(method.to_string());
        case.summary_citations = citations;
        let out = case.clone();
        self.save(&data);
        Some(out)
    }

    /// Cache a whole-case analysis (G5). Extractive never
    /// overwrites an LLM analysis, same rule as set_summary.
    pub fn set_analysis(
        &self,
        case_key: &str,
        analysis: WholeCaseAnalysis,
    ) -> Option<CourtCase> {
        let mut data = self.data.write().unwrap();
        let case = data.cases.get_mut(case_key)?;
        if analysis.method == "extractive"
            && case.analysis.as_ref().is_some_and(|a| a.method == "llm")
        {
            return Some(case.clone());
        }
        case.analysis = Some(analysis);
        let out = case.clone();
        self.save(&data);
        Some(out)
    }

    /// Store inferred facets (G5): a richer (order-text)
    /// classification replaces a title-only one only when its
    /// confidence is at least as high; missing stays missing.
    pub fn set_facets(
        &self,
        case_key: &str,
        practice_area: Option<InferredFacet>,
        precedent_value: Option<InferredFacet>,
    ) -> Option<CourtCase> {
        let mut data = self.data.write().unwrap();
        let case = data.cases.get_mut(case_key)?;
        let better = |old: &Option<InferredFacet>, new: &Option<InferredFacet>| {
            new.as_ref().is_some_and(|n| {
                old.as_ref().is_none_or(|o| n.confidence >= o.confidence)
            })
        };
        if better(&case.practice_area, &practice_area) {
            case.practice_area = practice_area;
        }
        if better(&case.precedent_value, &precedent_value) {
            case.precedent_value = precedent_value;
        }
        case.facets_checked = true;
        let out = case.clone();
        self.save(&data);
        Some(out)
    }

    /// Classify every unchecked case from title + order titles
    /// (no order text — that richer pass runs at summary/analysis
    /// generation). Returns how many cases were checked; saves
    /// once when anything changed.
    pub fn ensure_facets(&self) -> usize {
        // Fast path: read lock only when everything is checked
        // (this runs on every search/detail/coverage request).
        if self.data.read().unwrap().cases.values().all(|c| c.facets_checked) {
            return 0;
        }
        let mut data = self.data.write().unwrap();
        let mut checked = 0;
        for case in data.cases.values_mut() {
            if case.facets_checked {
                continue;
            }
            let (area, precedent) =
                crate::court_summary::classify_case_facets(case, &[]);
            if case.practice_area.is_none() {
                case.practice_area = area;
            }
            if case.precedent_value.is_none() {
                case.precedent_value = precedent;
            }
            case.facets_checked = true;
            checked += 1;
        }
        if checked > 0 {
            self.save(&data);
        }
        checked
    }

    /// (practice_area present anywhere, precedent present
    /// anywhere) — the search route names a facet unavailable
    /// only when no case carries it.
    pub fn facet_availability(&self) -> (bool, bool) {
        let data = self.data.read().unwrap();
        (
            data.cases.values().any(|c| c.practice_area.is_some()),
            data.cases.values().any(|c| c.precedent_value.is_some()),
        )
    }

    /// G5 coverage over our records only (see Coverage notes).
    /// `family_of`/`stale_of` keep registry + sync rules outside
    /// the store, like search_page.
    pub fn coverage(
        &self,
        family_of: &dyn Fn(&str) -> Option<String>,
        stale_of: &dyn Fn(&CourtCase) -> bool,
    ) -> Coverage {
        let data = self.data.read().unwrap();
        coverage_of(data.cases.values(), family_of, stale_of)
    }

    /// Merge alias identifiers onto a case (Phase F); empty
    /// values are dropped. A scheme already holding a DIFFERENT
    /// value is never silently overwritten: the existing value
    /// is kept and the scheme is returned as a conflict.
    /// Returns (case, conflicting schemes).
    pub fn set_aliases(
        &self,
        case_key: &str,
        aliases: &BTreeMap<String, String>,
    ) -> Option<(CourtCase, Vec<String>)> {
        let mut data = self.data.write().unwrap();
        let case = data.cases.get_mut(case_key)?;
        let mut conflicts = Vec::new();
        for (scheme, value) in aliases {
            let (scheme, value) = (scheme.trim(), value.trim());
            if scheme.is_empty() || value.is_empty() {
                continue;
            }
            match case.aliases.get(scheme) {
                Some(existing) if normalize_alias(existing) != normalize_alias(value) => {
                    conflicts.push(scheme.to_string());
                }
                Some(_) => {}
                None => {
                    case.aliases.insert(scheme.to_string(), value.to_string());
                }
            }
        }
        let out = case.clone();
        self.save(&data);
        Some((out, conflicts))
    }

    /// Record who last wrote shared facts on an unlinked case
    /// (provenance importer id; alias visibility keys off it).
    pub fn note_actor(&self, case_key: &str, user_id: &str) {
        self.note_provenance(case_key, "imported_by", user_id);
    }

    pub fn note_provenance(&self, case_key: &str, field: &str, user_id: &str) {
        let mut data = self.data.write().unwrap();
        if let Some(case) = data.cases.get_mut(case_key) {
            if !case.provenance.is_object() {
                case.provenance = serde_json::json!({});
            }
            case.provenance[field] = serde_json::json!(user_id);
            self.save(&data);
        }
    }

    /// Record a public-fetch attempt + outcome (needs_manual
    /// backoff in sync_due / lookup).
    pub fn record_attempt(&self, case_key: &str, at: &str, outcome: &str) {
        let mut data = self.data.write().unwrap();
        if let Some(case) = data.cases.get_mut(case_key) {
            case.last_attempt_at = Some(at.to_string());
            case.last_attempt_outcome = Some(outcome.to_string());
            self.save(&data);
        }
    }

    /// Add linked-case relations (appeal_of/ia_of), deduped;
    /// self-relations and unknown relation kinds are dropped by
    /// the route's validation, re-checked here.
    pub fn add_relations(
        &self,
        case_key: &str,
        relations: &[CaseRelation],
    ) -> Option<CourtCase> {
        let mut data = self.data.write().unwrap();
        let case = data.cases.get_mut(case_key)?;
        for rel in relations.iter().take(20) {
            if matches!(rel.relation.as_str(), "appeal_of" | "ia_of")
                && !rel.case_key.trim().is_empty()
                && rel.case_key != case_key
                && !case.relations.contains(rel)
                && case.relations.len() < 20
            {
                case.relations.push(rel.clone());
            }
        }
        let out = case.clone();
        self.save(&data);
        Some(out)
    }

    /// DB-first alias hit for lookup: exact (scheme, value)
    /// match only, non-identifying schemes never resolve, and
    /// an ambiguous value (>1 case) is no hit — never guess.
    pub fn find_by_alias(
        &self,
        court: Option<&str>,
        scheme: &str,
        value: &str,
    ) -> Option<CourtCase> {
        if NON_IDENTIFYING_SCHEMES.contains(&scheme) {
            return None;
        }
        let want = normalize_alias(value);
        if want.is_empty() {
            return None;
        }
        let data = self.data.read().unwrap();
        let mut hits = data
            .cases
            .values()
            .filter(|c| court.is_none_or(|court| c.court_code == court))
            .filter(|c| {
                c.aliases
                    .get(scheme)
                    .is_some_and(|v| normalize_alias(v) == want)
            });
        let first = hits.next()?;
        if hits.next().is_some() {
            return None; // ambiguous
        }
        Some(first.clone())
    }

    /// Cases linked to a matter, cloned only after filtering
    /// (sync candidates).
    pub fn linked_cases(
        &self,
        linked: &std::collections::HashSet<String>,
    ) -> Vec<CourtCase> {
        self.data
            .read()
            .unwrap()
            .cases
            .values()
            .filter(|c| linked.contains(&c.canonical_key))
            .cloned()
            .collect()
    }

    /// G1 open-data merge. Dry-run merges into a clone and
    /// mutates/saves nothing; real run merges + saves once.
    pub fn apply_open_data(
        &self,
        records: &[crate::open_data::OpenDataRecord],
        withheld: &[String],
        dry_run: bool,
        now: &str,
    ) -> crate::open_data::IngestCounts {
        if dry_run {
            let mut cases = self.data.read().unwrap().cases.clone();
            return crate::open_data::merge_into(&mut cases, records, withheld, now);
        }
        let mut data = self.data.write().unwrap();
        let counts = crate::open_data::merge_into(&mut data.cases, records, withheld, now);
        self.save(&data);
        counts
    }

}

/// G5 coverage bucket (one family/court/bench, or the totals
/// row with key "all"). documents = orders with corpus text
/// (doc_id); documents_unavailable = orders without text yet.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CoverageBucket {
    pub key: String,
    /// Registry display name; filled by the route, key if none.
    pub label: String,
    pub cases: usize,
    pub orders: usize,
    pub documents: usize,
    pub documents_unavailable: usize,
    pub summary_available: usize,
    pub analysis_available: usize,
    pub needs_manual: usize,
    pub stale: usize,
    pub not_synced: usize,
    pub practice_area_inferred: usize,
    pub precedent_inferred: usize,
    pub last_synced_at: Option<String>,
    pub latest_order_date: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Coverage {
    pub cases: usize,
    pub orders: usize,
    pub documents: usize,
    pub documents_unavailable: usize,
    pub summary_available: usize,
    pub analysis_available: usize,
    pub needs_manual: usize,
    pub stale: usize,
    pub not_synced: usize,
    pub practice_area_inferred: usize,
    pub precedent_inferred: usize,
    /// Cases whose facts came from each source family (a case
    /// counts once, by its current source tag).
    pub open_data_sourced: usize,
    pub cause_list_sourced: usize,
    pub corpus_sourced: usize,
    pub manual_sourced: usize,
    pub other_sourced: usize,
    pub last_synced_at: Option<String>,
    pub latest_order_date: Option<String>,
    pub by_family: Vec<CoverageBucket>,
    pub by_court: Vec<CoverageBucket>,
    pub by_bench: Vec<CoverageBucket>,
    /// Honest scope labels for the dashboard.
    pub notes: Vec<String>,
}

fn coverage_of<'a>(
    cases: impl Iterator<Item = &'a CourtCase>,
    family_of: &dyn Fn(&str) -> Option<String>,
    stale_of: &dyn Fn(&CourtCase) -> bool,
) -> Coverage {
    fn bump(b: &mut CoverageBucket, c: &CourtCase, stale: bool) {
        b.cases += 1;
        // Global counts: final orders only (interim stays private).
        let finals: Vec<&CaseDocument> =
            c.documents.iter().filter(|d| is_final_order(d)).collect();
        b.orders += finals.len();
        b.documents += finals.iter().filter(|d| d.doc_id.is_some()).count();
        b.documents_unavailable +=
            finals.iter().filter(|d| d.doc_id.is_none()).count();
        b.summary_available += summary_available(c) as usize;
        b.analysis_available += analysis_is_global(c) as usize;
        b.needs_manual +=
            (c.last_attempt_outcome.as_deref() == Some("needs_manual")) as usize;
        b.stale += stale as usize;
        b.not_synced += c.last_synced_at.is_none() as usize;
        b.practice_area_inferred += c.practice_area.is_some() as usize;
        b.precedent_inferred += c.precedent_value.is_some() as usize;
        if c.last_synced_at.as_deref().is_some_and(|t| {
            b.last_synced_at.as_deref().is_none_or(|cur| t > cur)
        }) {
            b.last_synced_at = c.last_synced_at.clone();
        }
        // Latest order date from the case field or its documents,
        // whichever is newer (imported orders may not update it).
        let latest = c.documents.iter()
            .filter(|d| is_final_order(d))
            .filter_map(|d| d.order_date.as_deref())
            .max();
        if latest.is_some_and(|t| {
            b.latest_order_date.as_deref().is_none_or(|cur| t > cur)
        }) {
            b.latest_order_date = latest.map(str::to_string);
        }
    }
    let mut total = CoverageBucket { key: "all".into(), label: "All".into(), ..Default::default() };
    let mut cov = Coverage::default();
    let (mut fam, mut court, mut bench): (
        BTreeMap<String, CoverageBucket>,
        BTreeMap<String, CoverageBucket>,
        BTreeMap<String, CoverageBucket>,
    ) = Default::default();
    for c in cases {
        let stale = stale_of(c);
        bump(&mut total, c, stale);
        // Source: current tag, else last merged source.
        let last = c.provenance.get("last_source").and_then(|v| v.as_str());
        let src = if c.source == "corpus" { last.unwrap_or(&c.source) } else { &c.source };
        if src.starts_with("aws-open-data") {
            cov.open_data_sourced += 1;
        } else if src.starts_with("cause-list") {
            cov.cause_list_sourced += 1;
        } else if src == "corpus" {
            cov.corpus_sourced += 1;
        } else if src == "official-manual" {
            cov.manual_sourced += 1;
        } else {
            cov.other_sourced += 1;
        }
        let bucket = |map: &mut BTreeMap<String, CoverageBucket>, key: String| {
            let b = map.entry(key.clone()).or_insert_with(|| CoverageBucket {
                label: key.clone(), key, ..Default::default()
            });
            bump(b, c, stale);
        };
        bucket(&mut fam, family_of(&c.court_code).unwrap_or_else(|| "unknown".into()));
        bucket(&mut court, c.court_code.clone());
        bucket(&mut bench, c.bench_code.clone().unwrap_or_else(|| "unknown".into()));
    }
    let sorted = |map: BTreeMap<String, CoverageBucket>| {
        let mut v: Vec<_> = map.into_values().collect();
        v.sort_by(|a, b| b.cases.cmp(&a.cases).then(a.key.cmp(&b.key)));
        v
    };
    cov.cases = total.cases;
    cov.orders = total.orders;
    cov.documents = total.documents;
    cov.documents_unavailable = total.documents_unavailable;
    cov.summary_available = total.summary_available;
    cov.analysis_available = total.analysis_available;
    cov.needs_manual = total.needs_manual;
    cov.stale = total.stale;
    cov.not_synced = total.not_synced;
    cov.practice_area_inferred = total.practice_area_inferred;
    cov.precedent_inferred = total.precedent_inferred;
    cov.last_synced_at = total.last_synced_at;
    cov.latest_order_date = total.latest_order_date;
    cov.by_family = sorted(fam);
    cov.by_court = sorted(court);
    cov.by_bench = sorted(bench);
    cov.notes = vec![
        "Counts cover cases in our records only — not every case filed in these courts.".into(),
        "Documents = orders with text in our corpus; orders without text are counted unavailable.".into(),
        "Order counts cover final orders/judgments only; interim orders stay private to the workspace that added the case.".into(),
        "Practice area and precedent value are inferred from titles/order text, with confidence — not official classifications.".into(),
        "Needs manual = the official portal could not be read automatically (e.g. captcha); stale = not synced within the sync cadence.".into(),
    ];
    cov
}

#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub court: Option<String>,
    /// Court-type (registry family) resolved by the caller to its
    /// court codes; None = all courts.
    pub courts: Option<Vec<String>>,
    pub bench: Option<String>,
    pub case_type: Option<String>,
    pub number: Option<String>,
    pub year: Option<i64>,
    pub cnr: Option<String>,
    /// Diary / filing number (filing_number field or diary alias).
    pub diary: Option<String>,
    /// Alias identifier value (any scheme), normalised match.
    pub alias: Option<String>,
    pub status: Option<String>,
    pub judge: Option<String>,
    pub advocate: Option<String>,
    /// pdf | doc | docx | other | none (file type of its orders).
    pub document_type: Option<String>,
    pub summary_available: Option<bool>,
    /// G5 inferred facet values (exact, e.g. "tax" / "high").
    pub practice_area: Option<String>,
    pub precedent: Option<String>,
    pub q: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FacetCount {
    pub value: String,
    pub label: String,
    pub count: usize,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub case: CourtCase,
    /// exact_cnr | exact_diary | exact_case_number | exact_alias |
    /// title | party | judge | advocate | identifier_text | filter
    pub match_reason: String,
    pub exact: bool,
}

#[derive(Debug, Clone)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    pub total: usize,
    pub facets: BTreeMap<String, Vec<FacetCount>>,
}

/// Facet dimensions with real data behind them. Practice area /
/// precedent are G5 inferred facets (stored with confidence +
/// provenance); the route names one unavailable only when no
/// case carries it yet.
pub const FACET_DIMS: [&str; 12] = [
    "court_type", "court", "bench", "case_type", "status", "year",
    "judge", "advocate", "document_type", "summary_available",
    "practice_area", "precedent",
];

/// File type of one order document, from its source extension.
pub fn document_type_of(source_uri: &str) -> &'static str {
    let ext = source_uri
        .rsplit(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "pdf" => "pdf",
        "doc" => "doc",
        "docx" => "docx",
        _ => "other",
    }
}

fn case_document_types(c: &CourtCase) -> Vec<&'static str> {
    let finals: Vec<&CaseDocument> =
        c.documents.iter().filter(|d| is_final_order(d)).collect();
    if finals.is_empty() {
        return vec!["none"];
    }
    let mut v: Vec<&'static str> =
        finals.iter().map(|d| document_type_of(&d.source_uri)).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn summary_available(c: &CourtCase) -> bool {
    (c.summary.is_some() || c.headnote.is_some()) && summary_is_global(c)
}

fn facet_values(
    c: &CourtCase,
    dim: &str,
    family_of: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    match dim {
        "court_type" => family_of(&c.court_code).into_iter().collect(),
        "court" => vec![c.court_code.clone()],
        "bench" => c.bench_code.iter().cloned().collect(),
        "case_type" => c.case_type.iter().cloned().collect(),
        "status" => c.status.iter().cloned().collect(),
        "year" => c.case_year.map(|y| y.to_string()).into_iter().collect(),
        "judge" => dedupe_names(c.judges.iter().cloned()),
        "advocate" => dedupe_names(c.advocates.iter().cloned()),
        "document_type" => case_document_types(c).into_iter().map(str::to_string).collect(),
        "summary_available" => {
            vec![if summary_available(c) { "available" } else { "unavailable" }.to_string()]
        }
        // Inferred facets may derive from interim titles: global
        // facets only for cases with a final order on record.
        "practice_area" if has_final_order(c) =>
            c.practice_area.iter().map(|f| f.value.clone()).collect(),
        "precedent" if has_final_order(c) =>
            c.precedent_value.iter().map(|f| f.value.clone()).collect(),
        _ => vec![],
    }
}

/// Diary/filing values on a case, normalised for matching.
fn diary_values(c: &CourtCase) -> Vec<String> {
    let mut v: Vec<String> = c.filing_number.iter().map(|f| normalize_alias(f)).collect();
    for (scheme, value) in &c.aliases {
        if matches!(scheme.as_str(), "diary_number" | "diary" | "filing_number") {
            v.push(normalize_alias(value));
        }
    }
    v.retain(|x| !x.is_empty());
    v
}

/// "Diary No. 991/2024" / "991/2024" -> normalised diary value.
fn normalize_diary(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let stripped = ["diary", "filing"]
        .iter()
        .find_map(|w| lower.strip_prefix(w))
        .map(|rest| rest.trim_start_matches(|ch: char| !ch.is_ascii_alphanumeric()))
        .map(|rest| match rest.strip_prefix("no") {
            Some(tail) if tail.starts_with(|ch: char| !ch.is_ascii_alphanumeric()) => tail,
            _ => rest,
        })
        .unwrap_or(raw);
    normalize_alias(stripped)
}

fn number_eq(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches('0') == b.trim().trim_start_matches('0')
        && !a.trim().trim_start_matches('0').is_empty()
}

/// Case-number input normalisation, mirrored client-side
/// (courtPrefill::parseCaseNumberInput): trim, collapse
/// whitespace, spaces around - / . ignored, "No." dropped,
/// leading zeros stripped, an identical duplicated number
/// segment collapsed. "C.A. No.-001926-001926 - 2010",
/// "CA 1926/2010" and "C.A. No. 1926 of 2010" all parse to
/// (Some("CA"), "1926", Some(2010)) — SC Civil Appeal
/// 1926/2010. A differing range (1926-1927/2010) is not one
/// case: None. Diary/CNR are NOT derived from an appeal
/// number (CNR needs the diary number) — never fabricated.
pub fn parse_case_number_input(
    raw: &str,
) -> Option<(Option<String>, String, Option<i64>)> {
    let upper = raw.to_uppercase();
    let mut tokens: Vec<String> = Vec::new();
    for tok in upper.split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| !t.is_empty()) {
        // "CA1926" -> CA + 1926; "1926A" stays one number token.
        match tok.find(|c: char| c.is_ascii_digit()) {
            Some(i) if i > 0 => {
                tokens.push(tok[..i].to_string());
                tokens.push(tok[i..].to_string());
            }
            _ => tokens.push(tok.to_string()),
        }
    }
    tokens.retain(|t| !matches!(t.as_str(), "NO" | "NUMBER" | "OF"));
    let mut nums: Vec<String> = tokens.iter()
        .filter(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .cloned().collect();
    let case_type: String = tokens.iter()
        .filter(|t| t.chars().next().is_some_and(|c| c.is_ascii_alphabetic()))
        .cloned().collect();
    let mut year = None;
    if nums.len() > 1 {
        if let Ok(y) = nums[nums.len() - 1].parse::<i64>() {
            if nums[nums.len() - 1].len() == 4 && (1900..=2100).contains(&y) {
                year = Some(y);
                nums.pop();
            }
        }
    }
    let mut norm: Vec<String> = Vec::new();
    for n in &nums {
        let v = n.trim_start_matches('0');
        let v = if v.is_empty() { "0" } else { v }.to_string();
        if !norm.contains(&v) {
            norm.push(v);
        }
    }
    if norm.len() != 1 {
        return None;
    }
    Some((
        (!case_type.is_empty()).then_some(case_type),
        norm.pop().unwrap(),
        year,
    ))
}

/// Parse "CP 123/2024" / "C.A. No.-001926-001926 - 2010" out
/// of free text (year required for an exact search match).
fn parse_case_number_query(q: &str) -> Option<(Option<String>, String, i64)> {
    let (case_type, number, year) = parse_case_number_input(q)?;
    Some((case_type, number, year?))
}

fn is_cnr_query(q: &str) -> Option<String> {
    let v: String = q.chars().filter(|ch| ch.is_ascii_alphanumeric()).collect::<String>()
        .to_uppercase();
    (v.len() == 16
        && v[..4].chars().all(|ch| ch.is_ascii_alphabetic())
        && v[4..].chars().all(|ch| ch.is_ascii_digit()))
    .then_some(v)
}

/// Why a case matches the free-text/identifier part, exact
/// identifiers first. None = no match. Explicit identifier
/// params (cnr/diary/alias/number) are exact by construction —
/// they already filtered in matches_query.
fn match_reason(c: &CourtCase, q: &SearchQuery) -> Option<(&'static str, bool)> {
    if q.cnr.is_some() {
        return Some(("exact_cnr", true));
    }
    if q.diary.is_some() {
        return Some(("exact_diary", true));
    }
    if q.alias.is_some() {
        return Some(("exact_alias", true));
    }
    if q.number.is_some() {
        return Some(("exact_case_number", true));
    }
    let Some(raw) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(("filter", false));
    };
    if let Some(cnr) = is_cnr_query(raw) {
        if c.cnr.as_deref().is_some_and(|v| v.eq_ignore_ascii_case(&cnr)) {
            return Some(("exact_cnr", true));
        }
    }
    let diary = normalize_diary(raw);
    if raw.to_lowercase().starts_with("diary") || raw.to_lowercase().starts_with("filing") {
        if diary_values(c).contains(&diary) {
            return Some(("exact_diary", true));
        }
    }
    if let Some((case_type, number, year)) = parse_case_number_query(raw) {
        let type_ok = case_type.as_deref().is_none_or(|t| {
            c.case_type.as_deref().is_some_and(|ct| normalize_case_type(ct) == t)
        });
        if type_ok
            && c.case_year == Some(year)
            && c.case_number.as_deref().is_some_and(|n| number_eq(n, &number))
        {
            return Some(("exact_case_number", true));
        }
        // A bare number/year is also a diary number in SC/HC use.
        if diary_values(c).contains(&normalize_alias(raw)) {
            return Some(("exact_diary", true));
        }
    }
    let alias = normalize_alias(raw);
    if alias.len() >= 4 && c.aliases.values().any(|a| normalize_alias(a) == alias) {
        return Some(("exact_alias", true));
    }
    let needle = raw.to_lowercase();
    let contains = |s: &str| s.to_lowercase().contains(&needle);
    if c.title.as_deref().is_some_and(contains) {
        return Some(("title", false));
    }
    if c.petitioners.iter().chain(&c.respondents).any(|p| contains(p)) {
        return Some(("party", false));
    }
    if c.judges.iter().any(|p| contains(p)) {
        return Some(("judge", false));
    }
    if c.advocates.iter().any(|p| contains(p)) {
        return Some(("advocate", false));
    }
    if contains(&c.canonical_key)
        || c.cnr.as_deref().is_some_and(contains)
        || c.case_number.as_deref().is_some_and(|n| n == raw)
    {
        return Some(("identifier_text", false));
    }
    None
}

/// Structured filters; `except` skips one facet dimension (its
/// counts are computed over the rest). Free text is match_reason.
pub fn court_alias_eq(stored: &str, want: &str) -> bool {
    let norm = |v: &str| v.trim().to_uppercase().replace(['_', ' '], "-");
    let (a, b) = (norm(stored), norm(want));
    a == b
        || a.strip_prefix("HC-") == Some(b.as_str())
        || b.strip_prefix("HC-") == Some(a.as_str())
        || (a == "SC" && matches!(b.as_str(), "SUPREME-COURT" | "SUPREMECOURT" | "SCI"))
        || (b == "SC" && matches!(a.as_str(), "SUPREME-COURT" | "SUPREMECOURT" | "SCI"))
}

fn matches_query(c: &CourtCase, q: &SearchQuery, except: Option<&str>) -> bool {
    let on = |dim: &str| except != Some(dim);
    // CNR is authoritative: a mismatched court/bench filter
    // must never hide the case the CNR identifies.
    let cnr_given = q.cnr.as_deref().is_some_and(|v| !v.trim().is_empty());
    if !cnr_given && on("court")
        && q.court.as_deref().is_some_and(|v| !court_alias_eq(&c.court_code, v))
    {
        return false;
    }
    if !cnr_given && on("court_type")
        && q.courts.as_ref().is_some_and(|v| !v.iter().any(|x| court_alias_eq(&c.court_code, x)))
    {
        return false;
    }
    if !cnr_given && on("bench")
        && q.bench.as_deref().is_some_and(|v| c.bench_code.as_deref() != Some(v))
    {
        return false;
    }
    if on("case_type")
        && q.case_type.as_deref().is_some_and(|v| {
            !c.case_type
                .as_deref()
                .is_some_and(|t| normalize_case_type(t) == normalize_case_type(v))
        })
    {
        return false;
    }
    if let Some(v) = q.number.as_deref() {
        // Messy citation in number field parses to type/number/year.
        let parsed = parse_case_number_input(v);
        let want_num = parsed.as_ref().map(|(_, n, _)| n.as_str()).unwrap_or(v);
        if !c.case_number.as_deref().is_some_and(|n| number_eq(n, want_num)) {
            return false;
        }
        if q.case_type.is_none() {
            if let Some((Some(t), _, _)) = &parsed {
                if !c.case_type.as_deref()
                    .is_some_and(|ct| normalize_case_type(ct) == *t)
                {
                    return false;
                }
            }
        }
        if q.year.is_none() {
            if let Some((_, _, Some(y))) = &parsed {
                if c.case_year != Some(*y) {
                    return false;
                }
            }
        }
    }
    if on("year") && q.year.is_some_and(|y| c.case_year != Some(y)) {
        return false;
    }
    if q.cnr.as_deref().is_some_and(|v| {
        !c.cnr.as_deref().is_some_and(|cnr| cnr.eq_ignore_ascii_case(&v.chars().filter(|ch| !ch.is_whitespace() && *ch != '-').collect::<String>()))
    }) {
        return false;
    }
    if q.diary.as_deref().is_some_and(|v| !diary_values(c).contains(&normalize_diary(v))) {
        return false;
    }
    if q.alias.as_deref().is_some_and(|v| {
        let want = normalize_alias(v);
        want.is_empty() || !c.aliases.values().any(|a| normalize_alias(a) == want)
    }) {
        return false;
    }
    if on("status")
        && q.status.as_deref().is_some_and(|v| {
            !c.status.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(v.trim()))
        })
    {
        return false;
    }
    let name_hit = |names: &[String], v: &str| {
        let want = normalize_name(v);
        !want.is_empty() && names.iter().any(|n| normalize_name(n).contains(&want))
    };
    if on("judge") && q.judge.as_deref().is_some_and(|v| !name_hit(&c.judges, v)) {
        return false;
    }
    if on("advocate") && q.advocate.as_deref().is_some_and(|v| !name_hit(&c.advocates, v)) {
        return false;
    }
    if on("document_type")
        && q.document_type.as_deref().is_some_and(|v| {
            !case_document_types(c).iter().any(|t| *t == v.trim().to_lowercase())
        })
    {
        return false;
    }
    if on("summary_available")
        && q.summary_available.is_some_and(|v| summary_available(c) != v)
    {
        return false;
    }
    if on("practice_area")
        && q.practice_area.as_deref().is_some_and(|v| {
            !c.practice_area.as_ref().is_some_and(|f| f.value.eq_ignore_ascii_case(v.trim()))
        })
    {
        return false;
    }
    if on("precedent")
        && q.precedent.as_deref().is_some_and(|v| {
            !c.precedent_value.as_ref().is_some_and(|f| f.value.eq_ignore_ascii_case(v.trim()))
        })
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(id: &str, uri: &str, title: &str) -> DocInput {
        DocInput { id: id.into(), title: title.into(), source_uri: uri.into(), decided_on: None, header_text: None }
    }

    #[test]
    fn parse_tribunal_hc_cnr_sc() {
        let p = parse_document(&doc(
            "d1",
            "s3://bucket/NCLT/Delhi/2024/CP-123-2024__ABC_Pvt_Ltd_vs_XYZ_Limited__2024-05-01__a1b2.pdf",
            "ignored",
        ))
        .unwrap();
        assert_eq!(p.court_code, "NCLT");
        assert_eq!(p.case_type.as_deref(), Some("CP"));
        assert_eq!(p.case_number.as_deref(), Some("123"));
        assert_eq!(p.case_year, Some(2024));
        assert_eq!(p.order_date.as_deref(), Some("2024-05-01"));
        assert_eq!(p.petitioners, vec!["ABC Pvt Ltd"]);
        assert!(p.canonical_key.starts_with("NCLT:"));
        assert!(p.canonical_key.ends_with(":CP:123:2024"));

        let p = parse_document(&doc(
            "d2",
            "s3://bucket/HC-DELHI/DLHC010012342027.pdf",
            "Ram Kumar vs State of Delhi",
        ))
        .unwrap();
        assert_eq!(p.canonical_key, "DLHC010012342027");
        assert_eq!(p.court_code, "HC-DELHI");
        assert_eq!(p.case_number.as_deref(), Some("1234"));
        assert_eq!(p.case_year, Some(2027));
        assert_eq!(p.petitioners, vec!["Ram Kumar"]);

        let p = parse_document(&doc(
            "d3",
            "s3://bucket/SC/2023/SLP(C)-78-2023__A_vs_B__2023-01-15__zz.pdf",
            "",
        ))
        .unwrap();
        assert_eq!(p.court_code, "SC");
        assert_eq!(p.case_type.as_deref(), Some("SLPC"));
        assert_eq!(p.canonical_key, "SC:SC:PB:SLPC:78:2023");

        let p = parse_document(&doc("d4", "s3://bucket/SC/2024/Diary-991-2024.pdf", "")).unwrap();
        assert_eq!(p.case_type.as_deref(), Some("DIARY"));

        // Unparseable: no guess.
        assert!(parse_document(&doc("d5", "s3://bucket/misc/readme.pdf", "x")).is_none());
        assert!(parse_document(&doc("d6", "s3://bucket/NCLT/Delhi/2024/notes.pdf", "")).is_none());
    }

    /// Phase F: canonical keys verified per P1 tribunal + P2/P3
    /// samples — grouping key == lookup key (bench in key, type
    /// slug identical both ways).
    #[test]
    fn tribunal_canonical_keys_p1_p2_p3() {
        // (s3 key, court, bench segment for lookup, type, number, year)
        let cases = [
            // P1
            ("s3://b/NCLT/New Delhi Bench/2024/CP-123-2024__A_vs_B__2024-05-01__x.pdf",
             "NCLT", "NCLT:NEW-DELHI-BENCH", "CP", "123", 2024),
            ("s3://b/NCLAT/Chennai/2024/Company Appeal (AT)-45-2024__A_vs_B__2024-05-01__x.pdf",
             "NCLAT", "NCLAT:CHENNAI", "Company Appeal (AT)", "45", 2024),
            ("s3://b/ITAT/Delhi/2023/ITA-456-2023__A_vs_B__2023-05-01__x.pdf",
             "ITAT", "ITAT:DELHI", "ITA", "456", 2023),
            ("s3://b/GSTAT/Delhi Bench/2026/Appeal-7-2026__A_vs_B__2026-05-01__x.pdf",
             "GSTAT", "GSTAT:DELHI", "Appeal", "7", 2026),
            // P2 samples
            ("s3://b/CESTAT/Ahmedabad/2022/Excise Appeal-99-2022__A_vs_B__2022-05-01__x.pdf",
             "CESTAT", "CESTAT:AHMEDABAD", "Excise Appeal", "99", 2022),
            ("s3://b/DRT/Delhi/2024/OA-321-2024__Bank_vs_B__2024-05-01__x.pdf",
             // "Delhi" is ambiguous (DRT Delhi I/II/III): exact-only
             // bench matching keeps the slug, never guesses DELHI-1.
             "DRT", "DELHI", "OA", "321", 2024),
            ("s3://b/CAT/Ahmedabad/2024/OA-55-2024__A_vs_Union__2024-05-01__x.pdf",
             "CAT", "CAT:AHMEDABAD", "OA", "55", 2024),
            ("s3://b/NCDRC/New Delhi/2024/CC-10-2024__A_vs_B__2024-05-01__x.pdf",
             "NCDRC", "NCDRC:NEW-DELHI", "CC", "10", 2024),
            // P3 samples
            ("s3://b/SAT/Mumbai/2024/Appeal-3-2024__A_vs_SEBI__2024-05-01__x.pdf",
             "SAT", "SAT:MUMBAI", "Appeal", "3", 2024),
            ("s3://b/APTEL/New Delhi/2024/DFR Appeal-8-2024__A_vs_B__2024-05-01__x.pdf",
             "APTEL", "APTEL:NEW-DELHI", "DFR Appeal", "8", 2024),
            ("s3://b/TDSAT/New Delhi/2024/Petition-2-2024__A_vs_B__2024-05-01__x.pdf",
             "TDSAT", "TDSAT:NEW-DELHI", "Petition", "2", 2024),
            ("s3://b/AFT/Chandigarh/2024/OA-77-2024__A_vs_Union__2024-05-01__x.pdf",
             "AFT", "AFT:CHANDIGARH", "OA", "77", 2024),
        ];
        for (uri, court, bench, ty, number, year) in cases {
            let p = parse_document(&doc("d", uri, "")).unwrap_or_else(|| panic!("parse {uri}"));
            assert_eq!(p.court_code, court, "{uri}");
            assert_eq!(p.bench_code.as_deref(), Some(bench), "{uri}");
            assert_eq!(p.case_number.as_deref(), Some(number), "{uri}");
            assert_eq!(p.case_year, Some(year), "{uri}");
            // Lookup builds the identical key from dropdown values.
            assert_eq!(
                p.canonical_key,
                canonical_key(court, Some(bench), Some(ty), Some(number), Some(year), None),
                "{uri}"
            );
        }
        // Bench-in-key: same OA number, different AFT benches differ.
        let a = parse_document(&doc("d", "s3://b/AFT/Chandigarh/2024/OA-77-2024__A_vs_B__2024-05-01__x.pdf", "")).unwrap();
        let b = parse_document(&doc("d", "s3://b/AFT/Chennai/2024/OA-77-2024__A_vs_B__2024-05-01__x.pdf", "")).unwrap();
        assert_ne!(a.canonical_key, b.canonical_key);
    }

    #[test]
    fn aliases_and_relations() {
        let store = CourtCaseStore::new();
        let key = "ITAT:ITAT:DELHI:ITA:456:2023";
        store.upsert_shell(CourtCase {
            canonical_key: key.into(), court_code: "ITAT".into(), ..Default::default()
        });
        let mut aliases = BTreeMap::new();
        aliases.insert("ack_number".to_string(), "1234-5678".to_string());
        aliases.insert("assessment_year".to_string(), "2023-24".to_string());
        aliases.insert("empty".to_string(), "  ".to_string());
        let (case, conflicts) = store.set_aliases(key, &aliases).unwrap();
        assert_eq!(case.aliases.len(), 2, "empty alias dropped");
        assert!(conflicts.is_empty());
        // No silent overwrite of a different value.
        let mut clash = BTreeMap::new();
        clash.insert("ack_number".to_string(), "9999-0000".to_string());
        let (case, conflicts) = store.set_aliases(key, &clash).unwrap();
        assert_eq!(conflicts, ["ack_number"]);
        assert_eq!(case.aliases["ack_number"], "1234-5678", "existing kept");
        // Exact (scheme, value) match, court-scoped; wrong scheme
        // and non-identifying schemes never resolve a lookup.
        assert_eq!(
            store.find_by_alias(Some("ITAT"), "ack_number", "12345678").unwrap().canonical_key,
            key
        );
        assert!(store.find_by_alias(Some("NCLT"), "ack_number", "12345678").is_none());
        assert!(store.find_by_alias(Some("ITAT"), "filing_number", "12345678").is_none());
        assert!(store.find_by_alias(Some("ITAT"), "assessment_year", "202324").is_none());
        // Ambiguous alias value (>1 case) is no hit.
        store.upsert_shell(CourtCase {
            canonical_key: "ITAT:ITAT:MUMBAI:ITA:1:2023".into(),
            court_code: "ITAT".into(),
            aliases: BTreeMap::from([("ack_number".into(), "12345678".into())]),
            ..Default::default()
        });
        assert!(store.find_by_alias(Some("ITAT"), "ack_number", "12345678").is_none());
        let hits = store.search(&SearchQuery {
            alias: Some("202324".into()), limit: 10, ..Default::default()
        });
        assert_eq!(hits.len(), 1);
        // Relations deduped; self/unknown dropped.
        let rel = CaseRelation { relation: "appeal_of".into(), case_key: "HC-DELHI:X".into() };
        store.add_relations(key, &[rel.clone(), rel.clone(),
            CaseRelation { relation: "appeal_of".into(), case_key: key.into() },
            CaseRelation { relation: "cousin_of".into(), case_key: "Y".into() }]);
        assert_eq!(store.get(key).unwrap().relations, vec![rel]);
    }

    #[test]
    fn name_dedupe_collapses_variants() {
        assert_eq!(
            dedupe_names([
                "M/s. ABC Pvt. Ltd.".to_string(),
                "ABC PRIVATE LIMITED".to_string(),
                "abc pvt ltd".to_string(),
                "Shri Ram Kumar".to_string(),
                "RAM  KUMAR".to_string(),
            ]),
            vec!["M/s. ABC Pvt. Ltd.", "Shri Ram Kumar"]
        );
    }

    #[test]
    fn grouping_idempotent_and_searchable() {
        let docs = vec![
            doc("d1", "s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_Pvt_Ltd_vs_XYZ_Ltd__2024-05-01__a.pdf", "order 1"),
            doc("d2", "s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_PRIVATE_LIMITED_vs_XYZ_LIMITED__2024-06-01__b.pdf", "order 2"),
            doc("d3", "s3://b/HC-DELHI/DLHC010012342027.pdf", "Ram vs State"),
            doc("d4", "upload.pdf", "user upload, not corpus"),
            doc("d5", "s3://b/misc/readme.pdf", "junk"),
        ];
        let store = CourtCaseStore::new();
        let first = store.group_documents(&docs);
        assert_eq!(
            (first.documents_seen, first.documents_parsed, first.documents_skipped),
            (5, 3, 2)
        );
        assert_eq!((first.cases, first.case_documents, first.new_cases, first.new_documents), (2, 3, 2, 3));
        let second = store.group_documents(&docs);
        assert_eq!((second.cases, second.case_documents), (first.cases, first.case_documents));
        assert_eq!((second.new_cases, second.new_documents), (0, 0));
        assert_eq!(CourtCaseStore::dry_run(&docs).cases, 2);

        let hits = store.search(&SearchQuery {
            court: Some("NCLT".into()),
            case_type: Some("cp".into()),
            number: Some("0123".into()),
            year: Some(2024),
            limit: 50,
            ..Default::default()
        });
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].documents.len(), 2);
        assert_eq!(hits[0].petitioners.len(), 1, "party variants deduped");
        assert_eq!(hits[0].last_order_date.as_deref(), Some("2024-06-01"));
        // Orders sorted by date.
        assert_eq!(hits[0].documents[0].order_date.as_deref(), Some("2024-05-01"));

        let by_cnr = store.search(&SearchQuery {
            cnr: Some("dlhc010012342027".into()),
            limit: 50,
            ..Default::default()
        });
        assert_eq!(by_cnr.len(), 1);
        assert!(store.get("DLHC010012342027").is_some());
        assert!(store.get("NOPE").is_none());
    }

    #[test]
    fn merge_dedupe_and_diff_events() {
        use crate::court_sync::CaseDelta;
        let store = CourtCaseStore::new();
        let key = canonical_key("NCLT", Some("NCLT:DELHI"), Some("CP"), Some("0123"), Some(2024), None);
        assert_eq!(key, "NCLT:NCLT:DELHI:CP:123:2024");
        assert_eq!(canonical_key("HC-DELHI", None, None, None, None, Some("dlhc010012342027")), "DLHC010012342027");
        let (shell, created) = store.upsert_shell(CourtCase {
            canonical_key: key.clone(),
            court_code: "NCLT".into(),
            source: "user-lookup".into(),
            ..Default::default()
        });
        assert!(created);
        let (_, created) = store.upsert_shell(shell);
        assert!(!created, "shell upsert idempotent");

        let delta = CaseDelta {
            source: "official-manual".into(),
            source_url: Some("https://nclt.gov.in/case".into()),
            status: Some("Pending".into()),
            next_hearing_date: Some("2027-02-15".into()),
            hearings: vec![CaseHearing {
                business_date: Some("2027-01-10".into()),
                hearing_date: Some("2027-02-15".into()),
                purpose: Some("Arguments".into()),
                judge: Some("Justice A".into()),
                cause_list_type: None,
            }],
            orders: vec![CaseDocument {
                doc_id: None,
                source_uri: "https://nclt.gov.in/orders/1.pdf".into(),
                order_date: Some("2027-01-10".into()),
                content_hash: "hash1".into(),
                title: Some("Final order".into()), order_type: None,
            }],
            petitioners: vec!["M/s. ABC Pvt. Ltd.".into()],
            respondents: vec!["XYZ Ltd".into()],
            judges: vec!["justice a".into()],
            actor: None,
        };
        let r = store.apply_delta(&key, &delta, "2027-01-11T10:00:00Z", "2027-01-11").unwrap();
        assert_eq!((r.new_orders, r.new_hearings, r.ingest_queued), (1, 1, 1));
        let fields: Vec<&str> = r.events.iter().map(|e| e.field.as_str()).collect();
        assert_eq!(fields, ["status", "next_date", "new_order"]);
        // Same delta again: no dups, no events, snapshot still written.
        let r = store.apply_delta(&key, &delta, "2027-01-12T10:00:00Z", "2027-01-12").unwrap();
        assert_eq!((r.new_orders, r.new_hearings, r.ingest_queued, r.events.len()), (0, 0, 0, 0));
        let case = store.get(&key).unwrap();
        assert_eq!(case.documents.len(), 1);
        assert_eq!(case.hearings.len(), 1);
        assert_eq!(case.judges.len(), 1, "judge variants deduped");
        assert_eq!(case.last_order_date.as_deref(), Some("2027-01-10"));
        assert_eq!(store.snapshots(&key).len(), 2);
        assert_eq!(store.ingest_queue().len(), 1);
        // Disposal transition fires disposal + status events.
        let mut d2 = delta.clone();
        d2.status = Some("Disposed".into());
        d2.next_hearing_date = None;
        d2.hearings.clear();
        d2.orders.clear();
        let r = store.apply_delta(&key, &d2, "2027-03-01T10:00:00Z", "2027-03-01").unwrap();
        let fields: Vec<&str> = r.events.iter().map(|e| e.field.as_str()).collect();
        assert_eq!(fields, ["status", "disposal"]);
        assert_eq!(store.change_events(Some(&key)).len(), 5);
        assert!(store.apply_delta("NOPE", &d2, "2027-03-01T10:00:00Z", "2027-03-01").is_none());
    }
    #[test]
    fn bench_exact_empty_slug_and_real_order_date() {
        // Substring bench segment must not file under a Delhi bench.
        let p = parse_document(&doc(
            "d", "s3://b/NCLT/Del/2024/CP-1-2024__A_vs_B__2024-05-01__x.pdf", "",
        )).unwrap();
        assert_eq!(p.bench_code.as_deref(), Some("DEL"));
        // Empty slug segment: deterministic "-", never "" in key.
        let p = parse_document(&doc(
            "d", "s3://b/NCLT/---/2024/CP-1-2024__A_vs_B__2024-05-01__x.pdf", "",
        )).unwrap();
        assert_eq!(p.bench_code.as_deref(), Some("-"));
        // Impossible order date is dropped, not stored.
        let p = parse_document(&doc(
            "d", "s3://b/NCLT/Delhi/2024/CP-1-2024__A_vs_B__2024-13-45__x.pdf", "",
        )).unwrap();
        assert_eq!(p.order_date, None);
        let mut d = doc("d", "s3://b/NCLT/Delhi/2024/CP-1-2024__A_vs_B__2024-02-30__x.pdf", "");
        d.decided_on = Some("2024-03-01".into());
        assert_eq!(parse_document(&d).unwrap().order_date.as_deref(), Some("2024-03-01"));
    }

    #[test]
    fn grouping_watermark_shell_does_not_block() {
        let store = CourtCaseStore::new();
        // A lookup shell exists before any grouping.
        store.upsert_shell(CourtCase {
            canonical_key: "GSTAT:GSTAT:DELHI:APPEAL:7:2026".into(),
            court_code: "GSTAT".into(),
            ..Default::default()
        });
        let docs = vec![doc(
            "d1", "s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_vs_XYZ__2024-05-01__a.pdf", "o",
        )];
        let loads = std::cell::Cell::new(0);
        assert!(store.group_if_changed(1, || { loads.set(loads.get() + 1); docs.clone() }));
        assert_eq!(store.search(&SearchQuery { court: Some("NCLT".into()), limit: 10, ..Default::default() }).len(), 1,
            "shell did not block grouping");
        // Same count: no reload, no regroup.
        assert!(!store.group_if_changed(1, || { loads.set(loads.get() + 1); docs.clone() }));
        assert_eq!(loads.get(), 1);
        // Count changed: regroups.
        assert!(store.group_if_changed(2, || { loads.set(loads.get() + 1); docs.clone() }));
        assert_eq!(loads.get(), 2);
    }

    #[test]
    fn reload_picks_up_writer_and_resets_watermark() {
        let dir = std::env::temp_dir().join(format!("court-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("court_cases.json");
        let _ = std::fs::remove_file(&path);
        let standby = CourtCaseStore::load(path.clone());
        assert!(standby.is_empty());
        let writer = CourtCaseStore::load(path.clone());
        writer.upsert_shell(CourtCase {
            canonical_key: "K1".into(), court_code: "NCLT".into(), ..Default::default()
        });
        assert!(standby.get("K1").is_none(), "stale until reload");
        standby.reload();
        assert!(standby.get("K1").is_some(), "promotion reload sees writer case");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_hash_covers_all_summarised_orders_and_llm_not_overwritten() {
        let mk = |hash: &str, date: &str| CaseDocument {
            doc_id: Some(hash.into()), source_uri: "s3://b/x".into(),
            order_date: Some(date.into()), content_hash: hash.into(), title: None,
            order_type: Some("final".into()),
        };
        let mut case = CourtCase {
            canonical_key: "K".into(), court_code: "NCLT".into(),
            documents: vec![mk("h1", "2024-01-01"), mk("h2", "2024-02-01"),
                            mk("h3", "2024-03-01"), mk("h4", "2024-04-01")],
            ..Default::default()
        };
        let base = summary_orders_hash(&case).unwrap();
        case.documents[0].content_hash = "changed-oldest".into(); // 4th newest: not summarised
        assert_eq!(summary_orders_hash(&case).unwrap(), base);
        case.documents[1].content_hash = "changed-summarised".into();
        assert_ne!(summary_orders_hash(&case).unwrap(), base,
            "any summarised order changing changes the hash");

        let store = CourtCaseStore::new();
        store.upsert_shell(case);
        store.set_summary("K", "llm text".into(), None, vec![], "hash".into(),
            Some("m".into()), "llm", vec![], "2027-01-01T00:00:00Z");
        let kept = store.set_summary("K", "extractive".into(), None, vec![], "hash".into(),
            None, "extractive", vec![], "2027-01-02T00:00:00Z").unwrap();
        assert_eq!(kept.summary.as_deref(), Some("llm text"));
        assert_eq!(kept.summary_method.as_deref(), Some("llm"));
    }

    #[test]
    fn snapshots_events_pruned_to_100_per_case() {
        use crate::court_sync::CaseDelta;
        let store = CourtCaseStore::new();
        store.upsert_shell(CourtCase {
            canonical_key: "K".into(), court_code: "NCLT".into(), ..Default::default()
        });
        for i in 0..105 {
            let delta = CaseDelta {
                source: "official-manual".into(),
                status: Some(format!("Pending {i}")),
                ..Default::default()
            };
            store.apply_delta("K", &delta, "2027-01-01T00:00:00Z", "2027-01-01");
        }
        assert_eq!(store.snapshots("K").len(), 100);
        assert_eq!(store.change_events(Some("K")).len(), 100);
    }

    #[test]
    fn next_hearing_is_earliest_future() {
        use crate::court_sync::CaseDelta;
        let store = CourtCaseStore::new();
        store.upsert_shell(CourtCase {
            canonical_key: "K".into(), court_code: "NCLT".into(), ..Default::default()
        });
        let hearing = |d: &str| CaseHearing {
            business_date: None, hearing_date: Some(d.into()),
            purpose: None, judge: None, cause_list_type: None,
        };
        let delta = CaseDelta {
            source: "official-manual".into(),
            hearings: vec![hearing("2027-06-01"), hearing("2026-01-01"), hearing("2027-03-01")],
            ..Default::default()
        };
        store.apply_delta("K", &delta, "2027-01-01T00:00:00Z", "2027-01-01");
        assert_eq!(store.get("K").unwrap().next_hearing_date.as_deref(), Some("2027-03-01"));
    }

    #[test]
    fn parse_case_number_input_user_formats() {
        for raw in [
            "C.A. No.-001926-001926 - 2010",
            "  C.A.   No. - 001926 - 001926  -  2010 ",
            "CA 1926/2010", "C.A. No. 1926 of 2010",
            "CA No.1926/2010", "ca-1926 - 2010",
        ] {
            assert_eq!(
                parse_case_number_input(raw),
                Some((Some("CA".into()), "1926".into(), Some(2010))),
                "{raw}"
            );
        }
        assert_eq!(parse_case_number_input("123/2024"),
            Some((None, "123".into(), Some(2024))));
        assert_eq!(parse_case_number_input("123"),
            Some((None, "123".into(), None)));
        // Differing range is not one case number.
        assert_eq!(parse_case_number_input("CA 1926-1927/2010"), None);
        assert_eq!(canonical_key("SC", Some("SC:PB"), Some("C.A."), Some("001926-001926"),
            Some(2010), None), "SC:SC:PB:CA:1926:2010");
    }

    #[test]
    fn sc_grouping_key_variants_match_lookup() {
        for uri in [
            "s3://b/SC/2010/CA-1926-2010__A_vs_B__2010-05-01__x.pdf",
            "s3://b/Supreme Court/2010/Civil Appeal No. 1926 of 2010__A_vs_B__2010-05-01__x.pdf",
            "s3://b/SupremeCourt/Principal Bench/2010/C.A.-No.-001926-001926-2010__A_vs_B__2010-05-01__x.pdf",
            "s3://b/SC/PB/2010/Civil-Appeal-1926-2010__A_vs_B__2010-05-01__x.pdf",
        ] {
            let p = parse_document(&doc("d", uri, "")).unwrap_or_else(|| panic!("parse {uri}"));
            assert_eq!(p.canonical_key, "SC:SC:PB:CA:1926:2010", "{uri}");
            assert_eq!(p.case_type.as_deref(), Some("CA"), "{uri}");
        }
        // Party-named SC file, citation in title only.
        let p = parse_document(&doc("d",
            "s3://b/SC/2010/A_vs_B__2010-05-01__x.pdf",
            "Civil Appeal No. 1926 of 2010 — A vs B")).unwrap();
        assert_eq!(p.canonical_key, "SC:SC:PB:CA:1926:2010");
        // Real SC bucket key: party-named, date prefix, INSC
        // neutral citation, NO case number in key or title.
        let p = parse_document(&doc("d",
            "s3://supreme-court-order-lex/SC/2010/2010-05-01_ALPHA_v_BETA_2010_INSC_123.pdf",
            "Alpha v Beta")).unwrap_or_else(|| panic!("party-named INSC key must group"));
        assert_eq!(p.canonical_key, "SC:SC:PB:INSC:123:2010");
        assert_eq!(p.order_date.as_deref(), Some("2010-05-01"));
        assert_eq!(classify_order_type(None, Some("Alpha v Beta"),
            "s3://supreme-court-order-lex/SC/2010/2010-05-01_ALPHA_v_BETA_2010_INSC_123.pdf"),
            "final", "INSC neutral citation is a final judgment");
        // Dry-run counts SC grouped cases separately.
        let docs = vec![
            doc("d1", "s3://b/SC/2010/CA-1926-2010__A_vs_B__2010-05-01__x.pdf", ""),
            doc("d2", "s3://b/NCLT/Delhi/2024/CP-123-2024__A_vs_B__2024-05-01__y.pdf", ""),
        ];
        let counts = CourtCaseStore::dry_run(&docs);
        assert_eq!(counts.cases_by_court.get("SC"), Some(&1));
        assert_eq!(counts.cases_by_court.get("NCLT"), Some(&1));
    }

    #[test]
    fn header_citation_extraction_aliases_insc_to_case_number() {
        let mut d = doc("d", "s3://supreme-court-order-lex/SC/2010/2010-05-01_ALPHA_v_BETA_2010_INSC_123.pdf", "Alpha v Beta");
        d.header_text = Some("IN THE SUPREME COURT OF INDIA\nCIVIL APPELLATE JURISDICTION\nCivil Appeal No. 1926 of 2010\n(arising out of Diary No. 991 of 2009)\nAlpha v Beta\n2024 INSC 123".into());
        let p = parse_document(&d).unwrap();
        assert_eq!(p.canonical_key, "SC:SC:PB:CA:1926:2010");
        assert_eq!(p.aliases.get("insc").map(String::as_str), Some("2010 INSC 123"));
        assert_eq!(p.aliases.get("diary_number").map(String::as_str), Some("991/2009"));
        assert!(p.header_extracted);
        // Variants + HC CNR in header.
        for h in ["C.A. No.-001926-001926 - 2010", "CA 1926/2010", "Civil Appeal Nos. 1926-1927 of 2010"] {
            let c = extract_header_citation(h).unwrap();
            assert_eq!((c.case_type.as_deref(), c.number.as_deref(), c.year), (Some("CA"), Some("1926"), Some(2010)), "{h}");
        }
        let c = extract_header_citation("W.P.(C) No. 1234 of 2024 CNR: DLHC010012342024").unwrap();
        assert_eq!(c.cnr.as_deref(), Some("DLHC010012342024"));
        // INSC-only case merged away when header arrives; interim stays non-final.
        let store = CourtCaseStore::new();
        let plain = doc("d", "s3://supreme-court-order-lex/SC/2010/2010-05-01_ALPHA_v_BETA_2010_INSC_123.pdf", "Alpha v Beta");
        store.group_documents(&[plain]);
        assert!(store.get("SC:SC:PB:INSC:123:2010").is_some());
        let counts = store.group_documents(&[d]);
        assert_eq!(counts.header_extracted, 1);
        assert_eq!(counts.insc_aliased, 1);
        assert!(store.get("SC:SC:PB:INSC:123:2010").is_none(), "INSC shell merged");
        let case = store.get("SC:SC:PB:CA:1926:2010").unwrap();
        assert_eq!(case.documents.len(), 1);
        assert!(has_final_order(&case));
        assert!(store.find_by_alias(Some("SC"), "insc", "2010 INSC 123").is_some());
        // Dry-run counts.
        let dry = CourtCaseStore::dry_run(&[doc("x", "s3://b/SC/2010/2010-05-01_A_v_B_2010_INSC_9.pdf", "A v B")]);
        assert_eq!(dry.header_candidates, 1);
    }

    #[test]
    fn search_page_exact_first_facets_and_filters() {
        let store = CourtCaseStore::new();
        let doc = |uri: &str, date: &str| CaseDocument {
            doc_id: Some("d".into()), source_uri: uri.into(),
            order_date: Some(date.into()), content_hash: uri.into(), title: Some("Final order".into()), order_type: None,
        };
        store.upsert_shell(CourtCase {
            canonical_key: "NCLT:NCLT:DELHI:CP:123:2024".into(), court_code: "NCLT".into(),
            bench_code: Some("NCLT:DELHI".into()), case_type: Some("CP".into()),
            case_number: Some("123".into()), case_year: Some(2024),
            title: Some("Alpha vs Beta DLHC010012342027".into()),
            status: Some("Pending".into()), judges: vec!["Justice Rao".into()],
            advocates: vec!["Meera Shah".into()], summary: Some("s".into()),
            summary_citations: vec![SummaryCitation { doc_id: Some("d".into()), chunk_ids: vec![], order_date: Some("2024-06-01".into()), title: Some("Final order".into()) }],
            filing_number: Some("991/2024".into()),
            registration_date: Some("2024-02-01".into()),
            last_order_date: Some("2024-06-01".into()),
            documents: vec![doc("s3://b/a.pdf", "2024-06-01")],
            ..Default::default()
        });
        store.upsert_shell(CourtCase {
            canonical_key: "DLHC010012342027".into(), court_code: "HC-DELHI".into(),
            cnr: Some("DLHC010012342027".into()),
            title: Some("CP 123/2024 mentioned in Gamma vs Delta".into()),
            status: Some("Disposed".into()), judges: vec!["Justice Rao".into()],
            last_order_date: Some("2025-01-01".into()),
            documents: vec![doc("s3://b/b.docx", "2025-01-01")],
            ..Default::default()
        });
        store.upsert_shell(CourtCase {
            canonical_key: "NCLT:NCLT:MUMBAI:CP:124:2024".into(), court_code: "NCLT".into(),
            bench_code: Some("NCLT:MUMBAI".into()), case_type: Some("CP".into()),
            case_number: Some("124".into()), case_year: Some(2024),
            title: Some("Alpha vs Epsilon".into()), status: Some("Pending".into()),
            last_order_date: Some("2024-07-01".into()),
            documents: vec![doc("s3://b/c.pdf", "2024-07-01")],
            ..Default::default()
        });
        let family = |c: &str| match c {
            "NCLT" => Some("tribunal".to_string()),
            "HC-DELHI" => Some("high_court".to_string()),
            _ => None,
        };
        // Exact case number beats a newer text match.
        let page = store.search_page(&SearchQuery {
            q: Some("CP 123/2024".into()), limit: 50, ..Default::default()
        }, &family);
        assert_eq!(page.total, 2);
        assert_eq!(page.hits[0].case.court_code, "NCLT");
        assert!(page.hits[0].exact);
        assert_eq!(page.hits[0].match_reason, "exact_case_number");
        assert!(!page.hits[1].exact);
        // Exact CNR beats a title mention; diary resolves filing no.
        let page = store.search_page(&SearchQuery {
            q: Some("dlhc010012342027".into()), limit: 50, ..Default::default()
        }, &family);
        assert_eq!(page.hits[0].match_reason, "exact_cnr");
        let page = store.search_page(&SearchQuery {
            diary: Some("Diary 991/2024".into()), limit: 50, ..Default::default()
        }, &family);
        assert_eq!(page.total, 1);
        assert_eq!(page.hits[0].match_reason, "exact_diary");
        // Facet counts ignore their own dimension, respect others.
        let page = store.search_page(&SearchQuery {
            court: Some("NCLT".into()), limit: 50, ..Default::default()
        }, &family);
        let count = |dim: &str, v: &str| page.facets[dim].iter()
            .find(|f| f.value == v).map(|f| f.count);
        assert_eq!(count("court", "NCLT"), Some(2));
        assert_eq!(count("court", "HC-DELHI"), Some(1));
        assert_eq!(count("court_type", "tribunal"), Some(2));
        assert_eq!(count("status", "Pending"), Some(2));
        assert_eq!(count("status", "Disposed"), None);
        assert_eq!(count("document_type", "pdf"), Some(2));
        assert_eq!(count("summary_available", "available"), Some(1));
        assert_eq!(count("judge", "Justice Rao"), Some(1));
        // Combined facet filters.
        let page = store.search_page(&SearchQuery {
            judge: Some("rao".into()), summary_available: Some(true),
            document_type: Some("pdf".into()), status: Some("pending".into()),
            limit: 50, ..Default::default()
        }, &family);
        assert_eq!(page.total, 1);
        assert_eq!(page.hits[0].case.case_number.as_deref(), Some("123"));
        // Court-type resolved to a court set by the caller.
        let page = store.search_page(&SearchQuery {
            courts: Some(vec!["HC-DELHI".into()]), limit: 50, ..Default::default()
        }, &family);
        assert_eq!(page.total, 1);
    }

    #[test]
    fn g5_facets_search_coverage_and_analysis_cache() {
        let store = CourtCaseStore::new();
        let doc = |id: Option<&str>, date: &str, title: &str| CaseDocument {
            doc_id: id.map(str::to_string),
            source_uri: format!("s3://b/{title}.pdf"),
            order_date: Some(date.into()),
            content_hash: id.unwrap_or(title).into(),
            title: Some(title.into()), order_type: Some("final".into()),
        };
        store.upsert_shell(CourtCase {
            canonical_key: "ITAT:1".into(), court_code: "ITAT".into(),
            bench_code: Some("ITAT:DELHI".into()),
            title: Some("Alpha vs Commissioner of Income Tax".into()),
            status: Some("Disposed".into()), summary: Some("s".into()),
            summary_citations: vec![SummaryCitation { doc_id: Some("d1".into()), chunk_ids: vec![], order_date: Some("2024-05-01".into()), title: Some("Income-tax appeal".into()) }],
            source: "aws-open-data-dattam-labs".into(),
            last_synced_at: Some("2027-01-01T00:00:00Z".into()),
            last_order_date: Some("2024-05-01".into()),
            documents: vec![doc(Some("d1"), "2024-05-01", "Income-tax appeal")],
            ..Default::default()
        });
        store.upsert_shell(CourtCase {
            canonical_key: "NCLT:2".into(), court_code: "NCLT".into(),
            bench_code: Some("NCLT:DELHI".into()),
            title: Some("Beta insolvency resolution plan".into()),
            status: Some("Pending".into()),
            source: "cause-list:nclt".into(),
            last_attempt_outcome: Some("needs_manual".into()),
            last_order_date: Some("2024-06-01".into()),
            documents: vec![
                doc(Some("d2"), "2024-06-01", "CIRP order"),
                doc(None, "2024-07-01", "Imported order no text"),
            ],
            ..Default::default()
        });
        // Stored on the case, once; second pass is a no-op.
        assert_eq!(store.ensure_facets(), 2);
        assert_eq!(store.ensure_facets(), 0);
        let itat = store.get("ITAT:1").unwrap();
        assert_eq!(itat.practice_area.as_ref().unwrap().value, "tax");
        assert!(itat.practice_area.as_ref().unwrap().provenance.contains("inferred"));
        assert_eq!(store.facet_availability(), (true, true));

        let family = |_: &str| Some("tribunal".to_string());
        let page = store.search_page(&SearchQuery {
            practice_area: Some("tax".into()), limit: 50, ..Default::default()
        }, &family);
        assert_eq!(page.total, 1);
        assert_eq!(page.hits[0].case.canonical_key, "ITAT:1");
        let count = |dim: &str, v: &str| page.facets[dim].iter()
            .find(|f| f.value == v).map(|f| f.count);
        assert_eq!(count("practice_area", "tax"), Some(1));
        assert!(page.facets.contains_key("precedent"));

        // Coverage: honest totals + buckets, stale via predicate.
        let cov = store.coverage(&family, &|c| c.last_synced_at.is_none());
        assert_eq!(cov.cases, 2);
        assert_eq!(cov.orders, 3);
        assert_eq!(cov.documents, 2, "documents = with corpus text (doc_id)");
        assert_eq!(cov.documents_unavailable, 1);
        assert_eq!(cov.summary_available, 1);
        assert_eq!(cov.needs_manual, 1);
        assert_eq!(cov.stale, 1);
        assert_eq!(cov.open_data_sourced, 1);
        assert_eq!(cov.cause_list_sourced, 1);
        assert_eq!(cov.latest_order_date.as_deref(), Some("2024-07-01"));
        assert_eq!(cov.by_family[0].key, "tribunal");
        assert_eq!(cov.by_family[0].cases, 2);
        assert!(cov.by_court.iter().any(|b| b.key == "ITAT" && b.orders == 1));
        assert!(cov.by_bench.iter().any(|b| b.key == "NCLT:DELHI" && b.needs_manual == 1));
        assert!(cov.notes.iter().any(|n| n.contains("our records only")), "{:?}", cov.notes);

        // Analysis cache key = latest-order hash + order count:
        // adding an order changes it even if latest text is same.
        let mut case = store.get("NCLT:2").unwrap();
        let key1 = analysis_cache_key(&case);
        assert!(key1.contains(":2:"), "{key1}");
        case.documents.push(doc(None, "2024-08-01", "Newer imported"));
        let key2 = analysis_cache_key(&case);
        assert!(key2.contains(":3:") && key2 != key1, "{key2}");
        // Status/next-date change alone also invalidates (the
        // analysis has status + next-steps sections).
        case.status = Some("Disposed".into());
        assert_ne!(analysis_cache_key(&case), key2);

        // Extractive analysis never overwrites an LLM one.
        let mk = |method: &str| WholeCaseAnalysis {
            procedural_history: method.into(), issues: vec![], arguments: vec![],
            orders: vec![], status: "Pending".into(), next_steps: vec![],
            citations: vec![], documents_included: vec![],
            documents_unavailable: vec![], generated_at: None, model: None,
            method: method.into(), hash: key1.clone(), order_count: 2,
            incremental: false, new_orders: 0,
        };
        store.set_analysis("NCLT:2", mk("llm"));
        let kept = store.set_analysis("NCLT:2", mk("extractive")).unwrap();
        assert_eq!(kept.analysis.unwrap().method, "llm");
    }

    #[test]
    fn apply_delta_preserves_open_data_attribution() {
        let store = CourtCaseStore::new();
        store.upsert_shell(CourtCase {
            canonical_key: "K".into(), court_code: "HC-DELHI".into(),
            provenance: serde_json::json!({"open_data": {
                "source": "aws-open-data-dattam-labs",
                "attribution": "Dattam Labs CC-BY-4.0", "license": "CC-BY-4.0"}}),
            ..Default::default()
        });
        let delta = crate::court_sync::CaseDelta {
            source: "cause-list:hc-delhi".into(),
            next_hearing_date: Some("2027-02-01".into()),
            ..Default::default()
        };
        store.apply_delta("K", &delta, "2027-01-01T00:00:00Z", "2027-01-01");
        let case = store.get("K").unwrap();
        assert_eq!(case.provenance["open_data"]["license"], "CC-BY-4.0",
            "cause-list delta must not wipe CC-BY attribution: {}", case.provenance);
        assert_eq!(case.provenance["last_source"], "cause-list:hc-delhi");
    }

    #[test]
    fn interim_orders_fail_closed_for_corpus_and_summary() {
        // Classifier: explicit wins; text signals; missing = unknown.
        assert_eq!(classify_order_type(Some("final"), Some("Interim order"), "x.pdf"), "final");
        assert_eq!(classify_order_type(None, Some("Final order"), "x.pdf"), "final");
        assert_eq!(classify_order_type(None, Some("Judgment"), "x.pdf"), "final");
        assert_eq!(classify_order_type(None, Some("Disposed"), "x.pdf"), "final");
        assert_eq!(classify_order_type(None, Some("Interim order"), "x.pdf"), "interim");
        assert_eq!(classify_order_type(None, Some("Daily order"), "x.pdf"), "daily");
        assert_eq!(classify_order_type(None, Some("Procedural order"), "x.pdf"), "daily");
        assert_eq!(classify_order_type(None, Some("Order"), "x.pdf"), "unknown");
        assert_eq!(classify_order_type(Some("bogus"), None, "x.pdf"), "unknown");

        // Ingest gate: only final enqueues corpus ingest; interim/
        // unknown retained on the case record with provenance.
        let store = CourtCaseStore::new();
        store.upsert_shell(CourtCase {
            canonical_key: "K1".into(), court_code: "NCLT".into(),
            source: "user-lookup".into(), ..Default::default()
        });
        let mk = |hash: &str, title: &str, ty: Option<&str>| CaseDocument {
            doc_id: Some(hash.into()),
            source_uri: format!("https://nclt.gov.in/{hash}.pdf"),
            order_date: Some("2027-01-10".into()),
            content_hash: hash.into(), title: Some(title.into()),
            order_type: ty.map(str::to_string),
        };
        let delta = crate::court_sync::CaseDelta {
            source: "official-manual".into(),
            orders: vec![
                mk("f1", "Final order", None),
                mk("i1", "Interim order", None),
                mk("u1", "Order", None),
            ],
            actor: Some("user-1".into()),
            ..Default::default()
        };
        let r = store.apply_delta("K1", &delta, "2027-01-11T00:00:00Z", "2027-01-11").unwrap();
        assert_eq!((r.new_orders, r.ingest_queued, r.corpus_skipped), (3, 1, 2));
        assert_eq!(store.ingest_queue().len(), 1);
        assert_eq!(store.ingest_queue()[0].content_hash, "f1");
        let case = store.get("K1").unwrap();
        assert_eq!(case.documents.len(), 3, "interim/unknown retained, not deleted");
        assert_eq!(case.provenance["imported_by"], "user-1");
        // Global summary/analysis read final only; private reads all.
        let global: Vec<&str> = summary_orders(&case).iter().map(|d| d.content_hash.as_str()).collect();
        assert_eq!(global, ["f1"]);
        assert_eq!(summary_orders_for(&case, true).len(), 3);
        assert_eq!(analysis_orders(&case).len(), 1);
        assert!(has_final_order(&case));
        assert_eq!(order_type_of(&case.documents[1]), "interim");
    }
}
