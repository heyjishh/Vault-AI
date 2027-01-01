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
}
