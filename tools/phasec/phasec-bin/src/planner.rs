//! Shard planner: ingest-queue entries -> sized shards.
//!
//! Input is a queue JSON of the shape produced by the corpus
//! enumerators: `{"bucket": ..., "queue": [{"prefix", "docs",
//! "bytes"}, ...]}`. Entries are either listing prefixes
//! (including oversized initial-split entries like
//! `CESTAT/Mumbai/2024/A`) or per-file entries ending in
//! `"<ext>/"` (e.g. `ATFP/2014/x.pdf/`).
//!
//! Scopes are sorted by prefix and accumulated into shards until
//! the shard's estimated records reach the target. A scope whose
//! own estimated records exceed the target (`needs_split`) goes
//! alone into its own shard; the records stage splits it by
//! listing (records::expand_scope_keys). Shard ids are
//! `"{family}-{seq:05}"` in execution sequence order.

use anyhow::{Context, Result};

use crate::contracts::{
    est_records, est_records_group, Family, GateMeasurements, Route, Scope, ShardPlan,
};

/// File extensions treated as per-file (exact-key) queue entries.
const SUPPORTED_EXTS: [&str; 8] = ["pdf", "txt", "md", "doc", "docx", "png", "jpg", "jpeg"];

#[derive(Debug, serde::Deserialize)]
struct QueueFile {
    bucket: String,
    queue: Vec<QueueEntry>,
}

#[derive(Debug, serde::Deserialize)]
struct QueueEntry {
    prefix: String,
    docs: u64,
    bytes: u64,
}

/// Normalize one queue entry into a Scope, or None to drop it.
///
/// Drops `_bootstrap/` entries (Phase C / fetcher state, never
/// corpus) and empty prefixes. A prefix ending in a supported
/// extension (queue per-file entries carry a trailing slash,
/// e.g. `x.pdf/`) becomes an exact-key scope with the slash
/// stripped. `needs_split` is set when the scope's estimated
/// records exceed `target_records` (exact keys never split: a
/// single object cannot be split by listing). The scope bucket
/// defaults to the family bucket; plan_family overwrites it with
/// the queue's bucket.
pub fn normalize_entry(
    family: Family,
    prefix: &str,
    docs: u64,
    bytes: u64,
    target_records: f64,
) -> Option<Scope> {
    normalize_entry_group(
        family,
        prefix,
        docs,
        bytes,
        target_records,
        crate::contracts::GROUP_DEFAULT,
    )
}

pub fn normalize_entry_group(
    family: Family,
    prefix: &str,
    docs: u64,
    bytes: u64,
    target_records: f64,
    group: usize,
) -> Option<Scope> {
    if prefix.trim().is_empty() || prefix.starts_with("_bootstrap/") {
        return None;
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    let lower = trimmed.to_ascii_lowercase();
    let exact_key = SUPPORTED_EXTS.iter().any(|ext| lower.ends_with(&format!(".{ext}")));
    let scope_prefix = if exact_key { trimmed.to_string() } else { prefix.to_string() };
    let needs_split = !exact_key
        && est_records_group(family, docs as f64, group) > target_records;
    Some(Scope {
        bucket: family.bucket().to_string(),
        prefix: scope_prefix,
        exact_key,
        est_docs: docs,
        est_bytes: bytes,
        needs_split,
    })
}

fn build_shard(
    family: Family,
    bucket: &str,
    seq: usize,
    scopes: Vec<Scope>,
    gm: &GateMeasurements,
    route: Route,
    price: f64,
) -> ShardPlan {
    let est_docs: u64 = scopes.iter().map(|s| s.est_docs).sum();
    let est_recs: f64 = scopes
        .iter()
        .map(|s| est_records_group(family, s.est_docs as f64, gm.group))
        .sum();
    ShardPlan {
        shard_id: format!("{}-{:05}", family.name(), seq),
        family,
        bucket: bucket.to_string(),
        scopes,
        est_docs,
        est_chunks: est_docs as f64 * family.chunks_per_doc(),
        est_records: est_recs,
        projected_cost_usd: est_recs * gm.usd_per_record_route(route, price),
    }
}

/// Plan one family's shards from its queue JSON. Fallible core
/// of [`plan_family`].
pub fn plan_family_checked(
    family: Family,
    queue_json: &str,
    gm: &GateMeasurements,
    price: f64,
    target_records: f64,
) -> Result<Vec<ShardPlan>> {
    plan_family_route(family, queue_json, gm, Route::Spot, price, target_records)
}

pub fn plan_family_route(
    family: Family,
    queue_json: &str,
    gm: &GateMeasurements,
    route: Route,
    price: f64,
    target_records: f64,
) -> Result<Vec<ShardPlan>> {
    if target_records <= 0.0 {
        anyhow::bail!("target_records must be > 0, got {target_records}");
    }
    let queue: QueueFile =
        serde_json::from_str(queue_json).context("queue JSON does not parse")?;
    let mut scopes: Vec<Scope> = queue
        .queue
        .iter()
        .filter_map(|e| {
            normalize_entry_group(family, &e.prefix, e.docs, e.bytes, target_records, gm.group)
        })
        .map(|mut s| {
            s.bucket = queue.bucket.clone();
            s
        })
        .collect();
    scopes.sort_by(|a, b| a.prefix.cmp(&b.prefix));

    let mut shards: Vec<ShardPlan> = Vec::new();
    let mut current: Vec<Scope> = Vec::new();
    let mut current_records = 0.0f64;
    for scope in scopes {
        if scope.needs_split {
            if !current.is_empty() {
                let seq = shards.len() + 1;
                shards.push(build_shard(family, &queue.bucket, seq, std::mem::take(&mut current), gm, route, price));
                current_records = 0.0;
            }
            let seq = shards.len() + 1;
            shards.push(build_shard(family, &queue.bucket, seq, vec![scope], gm, route, price));
            continue;
        }
        current_records += est_records_group(family, scope.est_docs as f64, gm.group);
        current.push(scope);
        if current_records >= target_records {
            let seq = shards.len() + 1;
            shards.push(build_shard(family, &queue.bucket, seq, std::mem::take(&mut current), gm, route, price));
            current_records = 0.0;
        }
    }
    if !current.is_empty() {
        let seq = shards.len() + 1;
        shards.push(build_shard(family, &queue.bucket, seq, current, gm, route, price));
    }
    Ok(shards)
}

/// Plan one family's shards. Panics on malformed queue JSON or a
/// non-positive target — queue files are machine-generated, and
/// a silent empty plan would look like success. Callers that
/// need graceful errors use [`plan_family_checked`].
pub fn plan_family(
    family: Family,
    queue_json: &str,
    gm: &GateMeasurements,
    price: f64,
    target_records: f64,
) -> Vec<ShardPlan> {
    plan_family_checked(family, queue_json, gm, price, target_records)
        .expect("queue JSON must parse and target_records must be > 0")
}

/// Plan all provided families in execution sequence order
/// (SC -> Acts -> Trib -> HC), regardless of input order. The
/// first queue per family wins.
pub fn plan_all_checked(
    queues: &[(Family, String)],
    gm: &GateMeasurements,
    price: f64,
    target_records: f64,
) -> Result<Vec<ShardPlan>> {
    plan_all_route(queues, gm, Route::Spot, price, target_records)
}

pub fn plan_all_route(
    queues: &[(Family, String)],
    gm: &GateMeasurements,
    route: Route,
    price: f64,
    target_records: f64,
) -> Result<Vec<ShardPlan>> {
    let mut out = Vec::new();
    for family in Family::all() {
        if let Some((_, json)) = queues.iter().find(|(f, _)| *f == family) {
            out.extend(plan_family_route(family, json, gm, route, price, target_records)?);
        }
    }
    Ok(out)
}

/// Plan all provided families in sequence order. See
/// [`plan_family`] for the panic contract.
pub fn plan_all(
    queues: &[(Family, String)],
    gm: &GateMeasurements,
    price: f64,
    target_records: f64,
) -> Vec<ShardPlan> {
    plan_all_checked(queues, gm, price, target_records)
        .expect("queue JSON must parse and target_records must be > 0")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue_json(bucket: &str, entries: &[(&str, u64, u64)]) -> String {
        let items: Vec<String> = entries
            .iter()
            .map(|(p, d, b)| format!(r#"{{"prefix":"{p}","docs":{d},"bytes":{b}}}"#))
            .collect();
        format!(r#"{{"bucket":"{bucket}","queue":[{}]}}"#, items.join(","))
    }

    #[test]
    fn per_file_normalization() {
        let s = normalize_entry(Family::Trib, "ATFP/2014/x.pdf/", 1, 100, 50_000.0).unwrap();
        assert!(s.exact_key);
        assert_eq!(s.prefix, "ATFP/2014/x.pdf");
        assert!(!s.needs_split);
        // Case-insensitive extension.
        let s = normalize_entry(Family::HC, "HC/2020/Order.PDF/", 1, 100, 50_000.0).unwrap();
        assert!(s.exact_key);
        assert_eq!(s.prefix, "HC/2020/Order.PDF");
        // Initial-split prefix entry stays a listing prefix.
        let s = normalize_entry(Family::Trib, "CESTAT/Mumbai/2024/A", 10, 100, 50_000.0).unwrap();
        assert!(!s.exact_key);
        assert_eq!(s.prefix, "CESTAT/Mumbai/2024/A");
        // Directory prefix keeps its trailing slash.
        let s = normalize_entry(Family::Trib, "AAR/Maharashtra/2020/", 59, 100, 50_000.0).unwrap();
        assert!(!s.exact_key);
        assert_eq!(s.prefix, "AAR/Maharashtra/2020/");
    }

    #[test]
    fn bootstrap_and_empty_entries_dropped() {
        assert!(normalize_entry(Family::Trib, "_bootstrap/jv-phasec/Trib/Trib-00001/", 5, 1, 50_000.0).is_none());
        assert!(normalize_entry(Family::Trib, "_bootstrap/other", 5, 1, 50_000.0).is_none());
        assert!(normalize_entry(Family::Trib, "", 5, 1, 50_000.0).is_none());
    }

    #[test]
    fn needs_split_threshold() {
        // Trib records/doc ~2.386: 30,000 docs ~71.6k records > 50k.
        let s = normalize_entry(Family::Trib, "CESTAT/Delhi/2024/", 30_000, 1, 50_000.0).unwrap();
        assert!(s.needs_split);
        let s = normalize_entry(Family::Trib, "CESTAT/Delhi/2024/", 100, 1, 50_000.0).unwrap();
        assert!(!s.needs_split);
        // Exact keys never split, however large the doc estimate.
        let s = normalize_entry(Family::Trib, "CESTAT/Delhi/2024/big.pdf/", 30_000, 1, 50_000.0).unwrap();
        assert!(s.exact_key);
        assert!(!s.needs_split);
    }

    #[test]
    fn shard_accumulation_arithmetic() {
        // SC records/doc = 44 * 0.98607 / 5 ~= 8.677. Three scopes
        // of 100 docs (~868 records each), target 1000: shard 1
        // takes scopes 1+2 (1735 >= 1000), shard 2 takes scope 3.
        let json = queue_json(
            "supreme-court-order-lex",
            &[("SC/2022/", 100, 10), ("SC/2020/", 100, 10), ("SC/2021/", 100, 10)],
        );
        let gm = GateMeasurements::placeholder();
        let shards = plan_family(Family::SC, &json, &gm, 2.03, 1000.0);
        assert_eq!(shards.len(), 2);
        assert_eq!(shards[0].shard_id, "SC-00001");
        assert_eq!(shards[1].shard_id, "SC-00002");
        // Scopes sorted by prefix within the shard.
        let prefixes: Vec<&str> = shards[0].scopes.iter().map(|s| s.prefix.as_str()).collect();
        assert_eq!(prefixes, ["SC/2020/", "SC/2021/"]);
        assert_eq!(shards[0].est_docs, 200);
        assert_eq!(shards[1].est_docs, 100);
        let expect0 = est_records(Family::SC, 200.0);
        assert!((shards[0].est_records - expect0).abs() < 1e-9);
        assert!((shards[0].est_chunks - 200.0 * 44.0).abs() < 1e-9);
        let expect_cost = expect0 * gm.usd_per_record(2.03);
        assert!((shards[0].projected_cost_usd - expect_cost).abs() < 1e-9);
        assert_eq!(shards[0].bucket, "supreme-court-order-lex");
        assert_eq!(shards[0].scopes[0].bucket, "supreme-court-order-lex");
    }

    #[test]
    fn needs_split_scope_isolated() {
        // Trib: A small, B oversized (30k docs), C small. B goes
        // alone; A is flushed before it despite being under target.
        let json = queue_json(
            "indian-tribunal-judgments-lex-149",
            &[("C/1/", 10, 1), ("A/1/", 10, 1), ("B/1/", 30_000, 1)],
        );
        let gm = GateMeasurements::placeholder();
        let shards = plan_family(Family::Trib, &json, &gm, 2.03, 50_000.0);
        assert_eq!(shards.len(), 3);
        assert_eq!(shards[0].scopes.len(), 1);
        assert_eq!(shards[0].scopes[0].prefix, "A/1/");
        assert_eq!(shards[1].scopes.len(), 1);
        assert_eq!(shards[1].scopes[0].prefix, "B/1/");
        assert!(shards[1].scopes[0].needs_split);
        assert_eq!(shards[2].scopes[0].prefix, "C/1/");
        assert_eq!(shards[1].shard_id, "Trib-00002");
    }

    #[test]
    fn plan_all_uses_sequence_order() {
        let sc = queue_json("supreme-court-order-lex", &[("SC/2020/", 10, 1)]);
        let hc = queue_json("indian-high-court-judgments-lex-149", &[("HC/2020/", 10, 1)]);
        let gm = GateMeasurements::placeholder();
        let shards = plan_all(
            &[(Family::HC, hc), (Family::SC, sc)],
            &gm,
            2.03,
            50_000.0,
        );
        assert_eq!(shards.len(), 2);
        assert_eq!(shards[0].family, Family::SC);
        assert_eq!(shards[1].family, Family::HC);
    }

    #[test]
    fn checked_variant_rejects_bad_input() {
        let gm = GateMeasurements::placeholder();
        assert!(plan_family_checked(Family::SC, "not json", &gm, 2.03, 1000.0).is_err());
        assert!(plan_family_checked(Family::SC, &queue_json("b", &[]), &gm, 2.03, 0.0).is_err());
        // Empty queue plans to zero shards (valid, not an error).
        assert_eq!(plan_family(Family::SC, &queue_json("b", &[]), &gm, 2.03, 1000.0).len(), 0);
    }
}
