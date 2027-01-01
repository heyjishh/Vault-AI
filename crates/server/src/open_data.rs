//! G1: AWS Open Data HC+SC judgments index (CC-BY-4.0, Dattam
//! Labs) merged into court_cases by CNR. Operator-run only.
//!
//! Parquet reality: no parquet/arrow dep exists in this workspace
//! and none is added for an index conversion. The operator
//! converts a parquet shard to JSONL once (e.g. DuckDB:
//! `COPY (SELECT * FROM 'shard.parquet') TO 'shard.jsonl'`, or
//! pyarrow) and either posts it to the ingest endpoint or hosts
//! the JSONL/JSON at LEGAL_RAG_OPEN_DATA_INDEX_URL for the
//! rate-limited fetch path. A raw parquet URL is rejected with
//! that instruction, never silently mis-parsed.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::court_cases::{
    canonical_key, classify_order_type, dedupe_names, CaseDocument, CourtCase,
};

pub const SOURCE: &str = "aws-open-data-dattam-labs";
pub const LICENSE: &str = "CC-BY-4.0";
pub const ATTRIBUTION: &str =
    "Indian High Court / Supreme Court judgments index by Dattam Labs (AWS Open Data), licensed CC-BY-4.0";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct OpenDataRecord {
    #[serde(default)]
    pub cnr: Option<String>,
    #[serde(default, alias = "court")]
    pub court_code: Option<String>,
    #[serde(default, alias = "bench")]
    pub bench_code: Option<String>,
    #[serde(default)]
    pub case_type: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub case_number: Option<String>,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub case_year: Option<i64>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub petitioners: Vec<String>,
    #[serde(default)]
    pub petitioner: Option<String>,
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub respondents: Vec<String>,
    #[serde(default)]
    pub respondent: Option<String>,
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub judges: Vec<String>,
    #[serde(default)]
    pub judge: Option<String>,
    #[serde(default, alias = "disposal_date", alias = "order_date", alias = "judgment_date")]
    pub decision_date: Option<String>,
    #[serde(default)]
    pub registration_date: Option<String>,
    #[serde(default)]
    pub filing_date: Option<String>,
    #[serde(default, alias = "disposal")]
    pub disposal_nature: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, alias = "url")]
    pub pdf_url: Option<String>,
    #[serde(default, alias = "s3_key", alias = "key")]
    pub pdf_key: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// final | interim | daily; absent = classify from
    /// disposal/status/title, fail-closed unknown.
    #[serde(default)]
    pub order_type: Option<String>,
    /// Neutral citation alias (SC INSC), searchable, never key.
    #[serde(default)]
    pub insc: Option<String>,
}

fn de_opt_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s),
        v => Some(v.to_string()),
    })
}
fn de_opt_i64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })
}
fn de_string_or_vec<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => vec![s],
        serde_json::Value::Array(a) => a
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    })
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct IngestCounts {
    pub seen: usize,
    pub new_cases: usize,
    pub merged_cases: usize,
    pub new_orders: usize,
    pub duplicate_orders: usize,
    pub withheld: usize,
    pub withheld_removed: usize,
    pub skipped: usize,
    /// Non-final orders retained private, kept out of corpus/global.
    pub corpus_skipped_orders: usize,
}

/// Parse a JSON array, `{"records": [...]}`, or JSONL index.
/// Raw parquet (PAR1 magic) is rejected with the conversion step.
pub fn parse_records(text: &str) -> Result<Vec<OpenDataRecord>, String> {
    let t = text.trim();
    if t.starts_with("PAR1") || t.ends_with("PAR1") {
        return Err("parquet index: convert to JSONL first (DuckDB COPY ... TO 'shard.jsonl' or pyarrow), then post/host the JSONL".into());
    }
    if t.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(v) = serde_json::from_str::<Vec<OpenDataRecord>>(t) {
        return Ok(v);
    }
    #[derive(Deserialize)]
    struct Wrap {
        records: Vec<OpenDataRecord>,
    }
    if let Ok(w) = serde_json::from_str::<Wrap>(t) {
        return Ok(w.records);
    }
    let mut out = Vec::new();
    for (i, line) in t.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        out.push(
            serde_json::from_str(line)
                .map_err(|e| format!("JSONL line {}: {e}", i + 1))?,
        );
    }
    Ok(out)
}

pub fn configured_index_url() -> Option<String> {
    std::env::var("LEGAL_RAG_OPEN_DATA_INDEX_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Rate-limited (one fetch / 5s process-wide), HTTPS-only,
/// size-capped fetch of a JSON/JSONL index. Operator-run; never
/// called by tests or on a schedule.
pub async fn fetch_index(url: &str) -> Result<Vec<OpenDataRecord>, String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    const MAX_BYTES: usize = 64 * 1024 * 1024;
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    if !crate::court_sync::public_https_url(url) {
        return Err("index url must be a public https URL (no userinfo, port 443, no private/loopback host)".into());
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("bad index url: {e}"))?;
    {
        let mut last = LAST.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return Err("open-data fetch rate-limited: one fetch per 5s".into());
        }
        *last = Some(Instant::now());
    }
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        // Never chase a redirect off the validated URL (SSRF).
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?
        .get(parsed)
        .send()
        .await
        .map_err(|e| format!("index fetch: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("index fetch: HTTP {}", resp.status()));
    }
    if resp.content_length().is_some_and(|n| n as usize > MAX_BYTES) {
        return Err("index too large (>64MB): split the shard".into());
    }
    let bytes = resp.bytes().await.map_err(|e| format!("index fetch: {e}"))?;
    if bytes.len() > MAX_BYTES {
        return Err("index too large (>64MB): split the shard".into());
    }
    // shortcut: whole-shard in memory, capped at 64MB; stream when shards outgrow it.
    parse_records(&String::from_utf8_lossy(&bytes))
}

fn norm_id(s: &str) -> String {
    s.trim().to_uppercase()
}
fn basename(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}
fn valid_cnr(cnr: &str) -> bool {
    cnr.len() == 16
        && cnr[..4].chars().all(|c| c.is_ascii_alphabetic())
        && cnr[4..].chars().all(|c| c.is_ascii_digit())
}
fn norm_date(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    let head = s.get(..10).unwrap_or(s);
    for fmt in ["%Y-%m-%d", "%d-%m-%Y", "%d/%m/%Y"] {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(head, fmt) {
            return Some(d.format("%Y-%m-%d").to_string());
        }
    }
    None
}
fn clean(v: &Option<String>) -> Option<String> {
    v.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Pure merge into the case map. Withheld identifiers (CNR, pdf
/// url/key, or basename) block incoming records AND remove
/// matching existing cases/documents. Orders dedupe by
/// source_uri or (order_date, hash-of-uri). Dry-run = caller
/// passes a clone; this function always mutates its map.
pub fn merge_into(
    cases: &mut BTreeMap<String, CourtCase>,
    records: &[OpenDataRecord],
    withheld: &[String],
    now: &str,
) -> IngestCounts {
    use sha2::{Digest, Sha256};
    let mut counts = IngestCounts { seen: records.len(), ..Default::default() };
    let blocked: HashSet<String> = withheld
        .iter()
        .flat_map(|w| [norm_id(w), norm_id(basename(w.trim()))])
        .filter(|w| !w.is_empty())
        .collect();
    let is_blocked = |ids: &[Option<String>]| {
        ids.iter().flatten().any(|id| {
            blocked.contains(&norm_id(id)) || blocked.contains(&norm_id(basename(id)))
        })
    };
    // Withheld honoured against what is already stored.
    let remove_keys: Vec<String> = cases
        .iter()
        .filter(|(k, c)| is_blocked(&[Some((*k).clone()), c.cnr.clone()]))
        .map(|(k, _)| k.clone())
        .collect();
    for k in remove_keys {
        cases.remove(&k);
        counts.withheld_removed += 1;
    }
    for case in cases.values_mut() {
        let before = case.documents.len();
        case.documents.retain(|d| {
            !is_blocked(&[Some(d.source_uri.clone()), Some(d.content_hash.clone())])
        });
        counts.withheld_removed += before - case.documents.len();
    }

    let mut merged_keys: HashSet<String> = HashSet::new();
    // CNR -> key index once (a per-record scan is O(records x cases)).
    let mut by_cnr: std::collections::HashMap<String, String> = cases
        .values()
        .filter_map(|c| c.cnr.as_ref().map(|cnr| (cnr.to_uppercase(), c.canonical_key.clone())))
        .collect();
    for r in records {
        let cnr = clean(&r.cnr).map(|c| c.to_uppercase()).filter(|c| valid_cnr(c));
        // A URL-shaped pdf that is not public https (userinfo
        // trick, private host, http) is never stored as a
        // link-out; a plain pdf_key (S3 key) still counts.
        let pdf_url = clean(&r.pdf_url)
            .filter(|u| !u.contains("://") || crate::court_sync::public_https_url(u));
        let pdf = pdf_url.or_else(|| clean(&r.pdf_key));
        let court = clean(&r.court_code).map(|c| c.to_uppercase());
        let key = match (&cnr, &court, clean(&r.case_number)) {
            (Some(cnr), _, _) => cnr.clone(),
            (None, Some(court), Some(num)) => canonical_key(
                court,
                clean(&r.bench_code).as_deref(),
                clean(&r.case_type).as_deref(),
                Some(&num),
                r.case_year,
                None,
            ),
            _ => {
                counts.skipped += 1;
                continue;
            }
        };
        // Withheld by CNR, canonical key, or either pdf identifier.
        if is_blocked(&[cnr.clone(), Some(key.clone()),
                        clean(&r.pdf_url), clean(&r.pdf_key)]) {
            counts.withheld += 1;
            continue;
        }
        // Existing case may sit under a grouping key with this CNR.
        let existing_key = if cases.contains_key(&key) {
            Some(key.clone())
        } else {
            cnr.as_ref().and_then(|cnr| by_cnr.get(cnr).cloned())
        };
        let is_new = existing_key.is_none();
        let case_key = existing_key.unwrap_or_else(|| key.clone());
        let case = cases.entry(case_key.clone()).or_insert_with(|| CourtCase {
            canonical_key: case_key.clone(),
            court_code: court.clone().unwrap_or_else(|| "HC".into()),
            bench_code: clean(&r.bench_code),
            case_type: clean(&r.case_type),
            case_number: clean(&r.case_number)
                .or_else(|| cnr.as_ref().map(|c| c[6..12].trim_start_matches('0').to_string())),
            case_year: r.case_year.or_else(|| cnr.as_ref().and_then(|c| c[12..16].parse().ok())),
            cnr: cnr.clone(),
            source: SOURCE.into(),
            ..Default::default()
        });
        if is_new {
            counts.new_cases += 1;
        } else if merged_keys.insert(case_key.clone()) {
            counts.merged_cases += 1;
        }
        if case.cnr.is_none() {
            case.cnr = cnr.clone();
        }
        if let Some(insc) = clean(&r.insc) {
            case.aliases.entry("insc".into()).or_insert(insc);
        }
        if let Some(cnr) = &cnr {
            by_cnr.entry(cnr.clone()).or_insert_with(|| case_key.clone());
        }
        if case.title.is_none() {
            case.title = clean(&r.title);
        }
        let mut pet = r.petitioners.clone();
        pet.extend(clean(&r.petitioner));
        let mut res = r.respondents.clone();
        res.extend(clean(&r.respondent));
        let mut judges = r.judges.clone();
        judges.extend(clean(&r.judge));
        case.petitioners = dedupe_names(case.petitioners.iter().cloned().chain(pet));
        case.respondents = dedupe_names(case.respondents.iter().cloned().chain(res));
        case.judges = dedupe_names(case.judges.iter().cloned().chain(judges));
        if case.title.is_none() && !case.petitioners.is_empty() && !case.respondents.is_empty() {
            case.title = Some(format!(
                "{} vs {}",
                case.petitioners.join(" & "),
                case.respondents.join(" & ")
            ));
        }
        case.registration_date = case.registration_date.take().or_else(|| norm_date(r.registration_date.as_deref()));
        case.filing_date = case.filing_date.take().or_else(|| norm_date(r.filing_date.as_deref()));
        if let Some(d) = clean(&r.disposal_nature) {
            case.disposal_nature = Some(d);
        }
        if let Some(s) = clean(&r.status) {
            case.status = Some(s);
        }
        case.last_synced_at = Some(now.to_string());
        if !case.provenance.is_object() {
            case.provenance = serde_json::json!({});
        }
        case.provenance["open_data"] = serde_json::json!({
            "source": SOURCE, "attribution": ATTRIBUTION, "license": LICENSE,
            "record_source": clean(&r.source),
        });
        if let Some(pdf) = pdf {
            let order_date = norm_date(r.decision_date.as_deref());
            let hash = format!("{:x}", Sha256::digest(pdf.as_bytes()));
            // JISHAN rule: only final orders are corpus/global.
            // A disposed open-data judgment record is final;
            // anything unclassified stays private (fail-closed).
            let mut order_type = classify_order_type(
                clean(&r.order_type).as_deref(), clean(&r.title).as_deref(), &pdf);
            if order_type == "unknown"
                && (clean(&r.disposal_nature).is_some()
                    || clean(&r.status).is_some_and(|v| {
                        v.to_lowercase().contains("dispos")
                    }))
            {
                order_type = "final";
            }
            let dup = case.documents.iter().any(|d| {
                d.source_uri == pdf || (d.order_date == order_date && d.content_hash == hash)
            });
            if dup {
                counts.duplicate_orders += 1;
                if let Some(d) = case.documents.iter_mut().find(|d| {
                    d.source_uri == pdf
                        || (d.order_date == order_date && d.content_hash == hash)
                }) {
                    d.order_type = Some(order_type.to_string());
                }
            } else {
                if let Some(d) = &order_date {
                    if case.last_order_date.as_deref().is_none_or(|cur| d.as_str() > cur) {
                        case.last_order_date = Some(d.clone());
                    }
                }
                case.documents.push(CaseDocument {
                    doc_id: None,
                    source_uri: pdf,
                    order_date,
                    content_hash: hash,
                    title: clean(&r.title),
                    order_type: Some(order_type.to_string()),
                });
                if order_type != "final" {
                    counts.corpus_skipped_orders += 1;
                }
                case.documents.sort_by(|a, b| {
                    a.order_date.cmp(&b.order_date).then(a.source_uri.cmp(&b.source_uri))
                });
                counts.new_orders += 1;
            }
        }
    }
    counts
}

// ---- SC on-demand fill (lookup/search miss) ----
// The operator ingest above only runs when someone posts an
// index; a stub case therefore stayed at 0 orders forever.
// On an SC miss we scan the public CC-BY metadata.tar per
// decision year (newest first, cached in-process) for a record
// whose own text carries this case citation, then merge it as
// a final judgment. No CAPTCHA portal is touched; e-SCR/SCI
// search is CAPTCHA-gated, this dataset is the public route.
pub const SC_BUCKET: &str = "https://indian-supreme-court-judgments.s3.amazonaws.com";

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ScMetadata {
    #[serde(default)] pub title: Option<String>,
    #[serde(default)] pub petitioner: Option<String>,
    #[serde(default)] pub respondent: Option<String>,
    #[serde(default)] pub description: Option<String>,
    #[serde(default)] pub judge: Option<String>,
    #[serde(default)] pub citation: Option<String>,
    #[serde(default)] pub case_id: Option<String>,
    #[serde(default)] pub cnr: Option<String>,
    #[serde(default)] pub decision_date: Option<String>,
    #[serde(default)] pub disposal_nature: Option<String>,
    #[serde(default)] pub path: Option<String>,
    #[serde(default)] pub nc_display: Option<String>,
    /// Any other string fields the dataset carries (case_no etc.)
    /// are searched for the citation too — field names drift.
    #[serde(flatten)] pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Minimal ustar reader: JSON entries only, no tar dep.
pub fn parse_metadata_tar(bytes: &[u8]) -> Vec<ScMetadata> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 512 <= bytes.len() {
        let hdr = &bytes[off..off + 512];
        if hdr.iter().all(|b| *b == 0) { break; }
        // Tar size field is octal ASCII.
        let size = usize::from_str_radix(
            std::str::from_utf8(&hdr[124..136]).unwrap_or("")
                .trim_matches(|c| c == '\0' || c == ' '), 8)
            .unwrap_or(0);
        let name = String::from_utf8_lossy(&hdr[..100]);
        let start = off + 512;
        let end = (start + size).min(bytes.len());
        if name.trim_matches('\0').ends_with(".json") {
            if let Ok(m) = serde_json::from_slice::<ScMetadata>(&bytes[start..end]) {
                out.push(m);
            }
        }
        off = start + size.div_ceil(512) * 512;
    }
    out
}

fn norm_cite(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase()
}

/// Match by the record's own citation text (description/title/
/// citation fields) or a known INSC alias. Identity fields on
/// the returned record come from the lookup, verified by match.
pub fn match_sc_metadata(
    metas: &[ScMetadata], case_type: &str, number: &str, year: i64,
    insc_alias: Option<&str>,
) -> Option<OpenDataRecord> {
    let want_ty = crate::court_cases::normalize_case_type(case_type);
    metas.iter().find_map(|m| {
        let mut parts: Vec<&str> = [m.description.as_deref(), m.title.as_deref(),
                    m.citation.as_deref(), m.case_id.as_deref()]
            .into_iter().flatten().collect();
        parts.extend(m.extra.values().filter_map(|v| v.as_str()));
        let text = parts.join(" ");
        let by_citation = crate::court_cases::extract_header_citation(&text)
            .is_some_and(|h| h.case_type.as_deref() == Some(want_ty.as_str())
                && h.number.as_deref() == Some(number.trim_start_matches('0'))
                && h.year == Some(year));
        let insc = clean(&m.case_id).filter(|v| v.to_uppercase().contains("INSC"))
            .or_else(|| clean(&m.nc_display));
        let by_insc = insc_alias.is_some_and(|a| insc.as_deref()
            .is_some_and(|i| norm_cite(i) == norm_cite(a)));
        if !by_citation && !by_insc { return None; }
        let decision_year = norm_date(m.decision_date.as_deref())
            .and_then(|d| d[..4].parse::<i64>().ok()).unwrap_or(year);
        let pdf_url = clean(&m.path).map(|path| {
            let stem = basename(path.trim_end_matches(".pdf"));
            format!("{SC_BUCKET}/data/pdf/year={decision_year}/english/{stem}_EN.pdf")
        });
        Some(OpenDataRecord {
            cnr: clean(&m.cnr).filter(|c| valid_cnr(&c.to_uppercase())),
            court_code: Some("SC".into()),
            bench_code: Some("SC:PB".into()),
            case_type: Some(want_ty.clone()),
            case_number: Some(number.to_string()),
            case_year: Some(year),
            title: clean(&m.title),
            petitioner: clean(&m.petitioner),
            respondent: clean(&m.respondent),
            judge: clean(&m.judge),
            decision_date: clean(&m.decision_date),
            disposal_nature: clean(&m.disposal_nature),
            pdf_url,
            // Dataset = judgments; final only (interim gate).
            order_type: Some("final".into()),
            insc,
            source: Some(SOURCE.into()),
            ..Default::default()
        })
    })
}

/// Fetch+scan decision years newest-first (filing year floor,
/// 25-year cap), caching each year's metadata in-process.
/// Fail-soft: any fetch error just yields no fill.
pub async fn fetch_sc_fill(
    case_type: &str, number: &str, year: i64, insc_alias: Option<&str>,
) -> Option<OpenDataRecord> {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<std::collections::HashMap<i64, Vec<ScMetadata>>>> =
        Mutex::new(None);
    if std::env::var("LEGAL_RAG_SC_OPEN_DATA_FILL").is_ok_and(|v| v == "0") {
        return None;
    }
    let base = std::env::var("LEGAL_RAG_SC_OPEN_DATA_BASE")
        .ok().map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| crate::court_sync::public_https_url(s))
        .unwrap_or_else(|| SC_BUCKET.into());
    let current = chrono::Utc::now().format("%Y").to_string().parse::<i64>().unwrap_or(year);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build().ok()?;
    for decision_year in (year.max(current - 25)..=current).rev() {
        let cached = CACHE.lock().unwrap().as_ref()
            .and_then(|c| c.get(&decision_year).cloned());
        let metas = match cached {
            Some(m) => m,
            None => {
                let url = format!("{base}/metadata/tar/year={decision_year}/metadata.tar");
                let Ok(resp) = client.get(&url).send().await else { continue };
                if !resp.status().is_success()
                    || resp.content_length().is_some_and(|n| n > 128 * 1024 * 1024) {
                    continue;
                }
                let Ok(bytes) = resp.bytes().await else { continue };
                if bytes.len() > 128 * 1024 * 1024 { continue; }
                let metas = parse_metadata_tar(&bytes);
                CACHE.lock().unwrap().get_or_insert_with(Default::default)
                    .insert(decision_year, metas.clone());
                metas
            }
        };
        if let Some(rec) = match_sc_metadata(&metas, case_type, number, year, insc_alias) {
            return Some(rec);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(json: serde_json::Value) -> OpenDataRecord {
        serde_json::from_value(json).unwrap()
    }
    fn fixture() -> Vec<OpenDataRecord> {
        parse_records(
            r#"{"cnr":"DLHC010012342024","court":"DLHC","bench":"Delhi","title":"A vs B","petitioner":"A","respondent":"B","judge":"J. Rao","decision_date":"2024-05-01","registration_date":"01/02/2024","disposal_nature":"Disposed","pdf_url":"https://example.test/a.pdf"}
{"cnr":"DLHC010012342024","court":"DLHC","decision_date":"2024-05-01","pdf_url":"https://example.test/a.pdf"}
{"cnr":"MHHC020056782023","court":"MHHC","decision_date":"2023-03-02","pdf_key":"orders/secret.pdf"}
{"title":"no identity"}"#,
        )
        .unwrap()
    }

    #[test]
    fn withheld_dedupe_and_counts() {
        let mut cases = BTreeMap::new();
        // Pre-existing withheld case + doc must be removed.
        cases.insert(
            "MHHC020056782023".into(),
            CourtCase {
                canonical_key: "MHHC020056782023".into(),
                court_code: "MHHC".into(),
                cnr: Some("MHHC020056782023".into()),
                documents: vec![CaseDocument {
                    doc_id: None,
                    source_uri: "orders/secret.pdf".into(),
                    order_date: None,
                    content_hash: "h".into(),
                    title: None, order_type: None,
                }],
                ..Default::default()
            },
        );
        let counts = merge_into(&mut cases, &fixture(), &["secret.pdf".into()], "2027-01-01T00:00:00Z");
        assert_eq!(counts, IngestCounts {
            seen: 4, new_cases: 1, merged_cases: 1, new_orders: 1,
            duplicate_orders: 1, withheld: 1, withheld_removed: 1, skipped: 1, corpus_skipped_orders: 0,
        });
        assert!(cases["MHHC020056782023"].documents.is_empty(), "withheld order removed, case kept");
        let case = &cases["DLHC010012342024"];
        assert_eq!(case.documents.len(), 1, "no duplicate order");
        assert_eq!(case.judges, ["J. Rao"]);
        assert_eq!(case.registration_date.as_deref(), Some("2024-02-01"));
        assert_eq!(case.disposal_nature.as_deref(), Some("Disposed"));
        assert_eq!(case.provenance["open_data"]["attribution"], ATTRIBUTION);
        assert_eq!(case.provenance["open_data"]["license"], "CC-BY-4.0");
        // Idempotent re-merge: nothing new.
        let again = merge_into(&mut cases, &fixture(), &["secret.pdf".into()], "2027-01-02T00:00:00Z");
        assert_eq!((again.new_cases, again.new_orders), (0, 0));
        assert_eq!(again.duplicate_orders, 2);
        // Withheld by CNR removes the whole stored case.
        let removed = merge_into(&mut cases, &[], &["MHHC020056782023".into()], "t");
        assert_eq!(removed.withheld_removed, 1);
        assert!(!cases.contains_key("MHHC020056782023"));
    }

    #[test]
    fn withheld_by_key_and_pdf_key_and_bad_pdf_url_dropped() {
        let mut cases = BTreeMap::new();
        // Withheld by canonical key (no CNR) blocks the record.
        let c = merge_into(&mut cases, &[rec(serde_json::json!(
            {"court":"SC","case_type":"SLP(C)","case_number":"78","case_year":2022,
             "pdf_url":"https://x.test/s.pdf"}))],
            &["SC:-:SLPC:78:2022".into()], "t");
        assert_eq!((c.withheld, c.new_cases), (1, 0), "{c:?}");
        // Withheld pdf_key blocks even when a pdf_url is present.
        let c = merge_into(&mut cases, &[rec(serde_json::json!(
            {"cnr":"DLHC010012342024","pdf_url":"https://x.test/a.pdf",
             "pdf_key":"orders/secret.pdf"}))], &["secret.pdf".into()], "t");
        assert_eq!((c.withheld, c.new_cases), (1, 0), "{c:?}");
        // Userinfo-trick pdf_url is never stored as a link-out.
        let c = merge_into(&mut cases, &[rec(serde_json::json!(
            {"cnr":"DLHC010012342024","court":"DLHC",
             "pdf_url":"https://delhihighcourt.nic.in@evil.example.com/a.pdf"}))],
            &[], "t");
        assert_eq!((c.new_cases, c.new_orders), (1, 0), "{c:?}");
        assert!(cases["DLHC010012342024"].documents.is_empty());
    }

    #[test]
    fn parse_forms_and_parquet_rejected() {
        assert_eq!(parse_records(r#"[{"cnr":"DLHC010012342024"}]"#).unwrap().len(), 1);
        assert_eq!(parse_records(r#"{"records":[{"court":"SC","case_number":12,"case_year":"2024"}]}"#).unwrap()[0].case_number.as_deref(), Some("12"));
        assert!(parse_records("PAR1....PAR1").unwrap_err().contains("JSONL"));
        // SC record without CNR keys by court:type:number:year.
        let mut cases = BTreeMap::new();
        let c = merge_into(&mut cases, &[rec(serde_json::json!({"court":"SC","case_type":"SLP(C)","case_number":"0078","case_year":2022,"pdf_url":"https://x.test/s.pdf"}))], &[], "t");
        assert_eq!(c.new_cases, 1);
        assert!(cases.contains_key("SC:-:SLPC:78:2022"));
    }

    #[test]
    fn interim_open_data_order_retained_private_not_corpus() {
        let mut cases = BTreeMap::new();
        let counts = merge_into(&mut cases, &[rec(serde_json::json!({
            "cnr": "DLHC010012342024", "court": "DLHC",
            "title": "Interim order", "order_type": "interim",
            "pdf_url": "https://example.test/interim.pdf"}))], &[], "t");
        assert_eq!((counts.new_orders, counts.corpus_skipped_orders), (1, 1));
        let doc = &cases["DLHC010012342024"].documents[0];
        assert_eq!(doc.order_type.as_deref(), Some("interim"));
    }
    #[test]
    fn sc_metadata_tar_match_fills_final_order() {
        // Fixture shaped like vanga SC metadata JSON in metadata.tar.
        let meta = r#"{"title":"SIVANMALAI SUBRAMANIASWAMY DEVASTHANAM versus S. MUTHUSAMY GOUNDER","petitioner":"SIVANMALAI SUBRAMANIASWAMY DEVASTHANAM","respondent":"S. MUTHUSAMY GOUNDER","description":"Civil Appeal No. 1926/2010","judge":"B.V. NAGARATHNA, R. MAHADEVAN","citation":"","case_id":"2025 INSC 1407","cnr":"","decision_date":"26-11-2025","disposal_nature":"Appeal(s) allowed","path":"2025_1407","nc_display":"2025INSC1407"}"#;
        let mut tar = Vec::new();
        let mut hdr = [0u8; 512];
        hdr[..14].copy_from_slice(b"2025_1407.json");
        hdr[124..135].copy_from_slice(format!("{:011o}", meta.len()).as_bytes());
        hdr[156] = b'0';
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(meta.as_bytes());
        tar.resize(tar.len() + (512 - meta.len() % 512) % 512, 0);
        tar.resize(tar.len() + 1024, 0);
        let metas = parse_metadata_tar(&tar);
        assert_eq!(metas.len(), 1);
        let rec = match_sc_metadata(&metas, "CA", "1926", 2010, None).expect("match");
        assert_eq!(rec.order_type.as_deref(), Some("final"));
        assert_eq!(rec.decision_date.as_deref(), Some("26-11-2025"));
        assert!(rec.pdf_url.as_deref().unwrap().ends_with("year=2025/english/2025_1407_EN.pdf"), "{:?}", rec.pdf_url);
        let mut cases = BTreeMap::new();
        cases.insert("SC:SC:PB:CA:1926:2010".into(), CourtCase {
            canonical_key: "SC:SC:PB:CA:1926:2010".into(), court_code: "SC".into(),
            bench_code: Some("SC:PB".into()), case_type: Some("CA".into()),
            case_number: Some("1926".into()), case_year: Some(2010),
            source: "user-lookup".into(), ..Default::default() });
        let counts = merge_into(&mut cases, &[rec], &[], "t");
        assert_eq!(counts.new_orders, 1);
        let case = &cases["SC:SC:PB:CA:1926:2010"];
        assert_eq!(case.documents[0].order_type.as_deref(), Some("final"));
        assert_eq!(case.aliases.get("insc").map(String::as_str), Some("2025 INSC 1407"));
        assert_eq!(case.provenance["open_data"]["license"], "CC-BY-4.0");
        // Wrong number never matches.
        assert!(match_sc_metadata(&metas, "CA", "1927", 2010, None).is_none());
    }
}
