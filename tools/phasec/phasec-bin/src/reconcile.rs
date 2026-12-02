//! Reconciliation: recompute a shard's accounting from its stage
//! files and assert the identities. Manifest counts are treated as
//! claims to verify, never as truth — a mismatch is an Err with the
//! diff, never a silent pass.
//!
//! Identities (plan §9: records in = records out + fallbacks):
//! - records_executed == records_stored + records_fallback_resolved
//!   + records_failed, where records_executed is the canonical
//!   record count and every record lands in exactly one bucket
//!   (a record still pending fallback breaks the identity and is
//!   reported as shard-incomplete).
//! - docs_in == docs_stored + docs_failed + docs_ocr_pending
//!   (docs_stored counts applied rows with status stored or
//!   skipped — both mean the doc is in the index).
//! - every executed record_id is accounted exactly once: outputs
//!   reference only known records (canonical or fallback), and the
//!   resolution buckets partition the canonical set.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::apply::{
    compute_record_resolutions, fallback_rid, load_outputs, RecordStatus,
};
use crate::contracts::{shard_key, AppliedRow, ExtractOutput, FailedRow, Family, ShardManifest};
use crate::records::{load_chunk_sets, load_records};
use crate::store::{read_jsonl, write_jsonl, PhasecStore};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Reconciliation {
    pub shard_id: String,
    pub family: String,
    pub records_executed: u64,
    pub records_stored: u64,
    pub records_fallback_resolved: u64,
    pub records_failed: u64,
    pub records_pending_fallback: u64,
    pub dedupe_copies: u64,
    pub outputs_total: u64,
    pub outputs_duplicates: u64,
    pub docs_in: u64,
    pub docs_stored: u64,
    pub docs_failed: u64,
    pub docs_ocr_pending: u64,
    pub cost_usd: f64,
    /// fallback_resolved / records_executed.
    pub fallback_rate: f64,
}

impl Reconciliation {
    pub fn records_identity_holds(&self) -> bool {
        self.records_executed
            == self.records_stored + self.records_fallback_resolved + self.records_failed
    }

    pub fn docs_identity_holds(&self) -> bool {
        self.docs_in == self.docs_stored + self.docs_failed + self.docs_ocr_pending
    }
}

/// Recompute the shard's accounting from stage files (no manifest
/// counts trusted). `max_fallback_rounds` must match the apply
/// config the shard ran with.
pub async fn recompute_shard(
    store: &dyn PhasecStore,
    manifest: &ShardManifest,
    max_fallback_rounds: usize,
) -> Result<Reconciliation> {
    let shard_id = &manifest.shard_id;
    let records = load_records(store, shard_id).await?;
    let chunk_sets = load_chunk_sets(store, shard_id).await?;
    let dedupe: Vec<crate::contracts::DedupeRow> =
        read_jsonl(store, &shard_key(shard_id, "dedupe.jsonl")).await?;
    let (outputs, out_dups) = load_outputs(store, shard_id, "outputs").await?;
    let (fallback_outputs, fb_dups) = load_outputs(store, shard_id, "fallback_outputs").await?;
    let applied: Vec<AppliedRow> =
        read_jsonl(store, &shard_key(shard_id, "applied_docs.jsonl")).await?;
    let failed: Vec<FailedRow> = read_jsonl(store, &shard_key(shard_id, "failed.jsonl")).await?;

    let fallback_round = manifest.count("fallback_round") as usize;
    let resolutions = compute_record_resolutions(
        &records,
        &outputs,
        &fallback_outputs,
        fallback_round,
        max_fallback_rounds,
    );

    let mut recon = Reconciliation {
        shard_id: shard_id.clone(),
        family: manifest.family.name().to_string(),
        records_executed: records.len() as u64,
        dedupe_copies: dedupe.len() as u64,
        outputs_total: (outputs.len() + fallback_outputs.len()) as u64,
        outputs_duplicates: out_dups + fb_dups,
        docs_in: chunk_sets.len() as u64,
        docs_ocr_pending: chunk_sets.iter().filter(|c| c.ocr_needed).count() as u64,
        cost_usd: manifest.cost_usd,
        ..Default::default()
    };
    for res in &resolutions {
        match res.status {
            RecordStatus::Stored => recon.records_stored += 1,
            RecordStatus::FallbackResolved => recon.records_fallback_resolved += 1,
            RecordStatus::Failed => recon.records_failed += 1,
            RecordStatus::PendingFallback => recon.records_pending_fallback += 1,
        }
    }
    recon.docs_stored = applied.len() as u64;
    recon.docs_failed = failed
        .iter()
        .filter_map(|r| r.doc_id.clone())
        .collect::<HashSet<_>>()
        .len() as u64;
    recon.fallback_rate = if recon.records_executed > 0 {
        recon.records_fallback_resolved as f64 / recon.records_executed as f64
    } else {
        0.0
    };

    // Every executed record_id accounted exactly once: outputs must
    // reference known canonical or fallback record ids only.
    let known: HashSet<String> = {
        let mut s: HashSet<String> = records.iter().map(|r| r.rid.clone()).collect();
        for record in &records {
            for attempt in 1..=max_fallback_rounds.max(fallback_round) {
                for i in 0..record.chunk_ids.len() {
                    s.insert(fallback_rid(&record.rid, attempt, i));
                }
            }
        }
        s
    };
    let unknown_outputs: Vec<&String> = outputs
        .keys()
        .chain(fallback_outputs.keys())
        .filter(|rid| !known.contains(*rid))
        .collect();
    if !unknown_outputs.is_empty() {
        bail!(
            "shard {shard_id}: {} output(s) reference unknown record ids: {:?}",
            unknown_outputs.len(),
            unknown_outputs.iter().take(5).collect::<Vec<_>>()
        );
    }
    // A doc cannot be both applied and failed.
    let applied_docs: HashSet<&str> = applied.iter().map(|r| r.doc_id.as_str()).collect();
    let both: Vec<&str> = failed
        .iter()
        .filter_map(|r| r.doc_id.as_deref())
        .filter(|d| applied_docs.contains(d))
        .collect();
    if !both.is_empty() {
        bail!("shard {shard_id}: doc(s) both applied and failed: {both:?}");
    }
    Ok(recon)
}

/// Reconcile a shard: recompute from files, assert both identities,
/// and cross-check the manifest's claimed counts. Err carries the
/// full diff.
pub async fn reconcile_shard(
    store: &dyn PhasecStore,
    manifest: &ShardManifest,
    max_fallback_rounds: usize,
) -> Result<Reconciliation> {
    let recon = recompute_shard(store, manifest, max_fallback_rounds).await?;
    let mut problems: Vec<String> = Vec::new();

    if recon.records_pending_fallback > 0 {
        problems.push(format!(
            "{} record(s) still pending fallback (shard incomplete)",
            recon.records_pending_fallback
        ));
    }
    if !recon.records_identity_holds() {
        problems.push(format!(
            "records identity broken: executed {} != stored {} + fallback_resolved {} + failed {}",
            recon.records_executed,
            recon.records_stored,
            recon.records_fallback_resolved,
            recon.records_failed
        ));
    }
    if !recon.docs_identity_holds() {
        problems.push(format!(
            "docs identity broken: docs_in {} != stored {} + failed {} + ocr_pending {}",
            recon.docs_in, recon.docs_stored, recon.docs_failed, recon.docs_ocr_pending
        ));
    }
    // Manifest claims vs recomputed truth.
    let claims: [(&str, u64); 8] = [
        ("records_executed", recon.records_executed),
        ("records_stored", recon.records_stored),
        ("records_fallback_resolved", recon.records_fallback_resolved),
        ("records_failed", recon.records_failed),
        ("docs_in", recon.docs_in),
        ("docs_failed", recon.docs_failed),
        ("docs_ocr", recon.docs_ocr_pending),
        ("dup_copies", recon.dedupe_copies),
    ];
    for (key, truth) in claims {
        if let Some(&claimed) = manifest.counts.get(key) {
            if claimed != truth {
                problems.push(format!(
                    "manifest count {key}={claimed} but stage files recompute to {truth}"
                ));
            }
        }
    }
    // docs_stored claim spans stored+skipped rows.
    let claimed_stored = manifest.count("docs_stored") + manifest.count("docs_skipped");
    if manifest.counts.contains_key("docs_stored") && claimed_stored != recon.docs_stored {
        problems.push(format!(
            "manifest docs_stored+docs_skipped={claimed_stored} but applied_docs has {} rows",
            recon.docs_stored
        ));
    }

    if problems.is_empty() {
        Ok(recon)
    } else {
        bail!(
            "shard {} reconciliation failed:\n- {}",
            recon.shard_id,
            problems.join("\n- ")
        )
    }
}

/// Per-family inference envelopes (USD), plan §3. Delegates to
/// contracts::Family::envelope_usd (single source of truth).
pub fn family_envelope_usd(family: &str) -> Option<f64> {
    Family::from_name(family).map(|f| f.envelope_usd())
}

/// Markdown family report over every shard manifest in the store.
pub async fn family_report(
    store: &dyn PhasecStore,
    family: &str,
    max_fallback_rounds: usize,
) -> Result<String> {
    // Manifest discovery via manifest::list_manifests (Phase C
    // root layout + legacy fallback), filtered to this family.
    let fam = Family::from_name(family);
    let manifests = crate::manifest::list_manifests(store, fam).await?;

    let mut rows: Vec<(ShardManifest, Result<Reconciliation, String>)> = Vec::new();
    for manifest in manifests {
        if Some(manifest.family) != fam {
            continue;
        }
        let recon = reconcile_shard(store, &manifest, max_fallback_rounds)
            .await
            .map_err(|e| e.to_string());
        rows.push((manifest, recon));
    }

    let total = rows.len();
    let done = rows.iter().filter(|(_, r)| r.is_ok()).count();
    let mut tot = Reconciliation::default();
    for (_, recon) in &rows {
        if let Ok(r) = recon {
            tot.records_executed += r.records_executed;
            tot.records_stored += r.records_stored;
            tot.records_fallback_resolved += r.records_fallback_resolved;
            tot.records_failed += r.records_failed;
            tot.docs_in += r.docs_in;
            tot.docs_stored += r.docs_stored;
            tot.docs_failed += r.docs_failed;
            tot.docs_ocr_pending += r.docs_ocr_pending;
            tot.cost_usd += r.cost_usd;
        }
    }
    let fallback_rate = if tot.records_executed > 0 {
        tot.records_fallback_resolved as f64 / tot.records_executed as f64
    } else {
        0.0
    };
    let envelope = family_envelope_usd(family);

    let mut md = String::new();
    md.push_str(&format!("# Phase C family report: {family}\n\n"));
    md.push_str(&format!("- Shards reconciled: {done}/{total}\n"));
    md.push_str(&format!(
        "- Records: executed {} = stored {} + fallback_resolved {} + failed {}\n",
        tot.records_executed, tot.records_stored, tot.records_fallback_resolved, tot.records_failed
    ));
    md.push_str(&format!(
        "- Docs: in {} = stored {} + failed {} + ocr_pending {}\n",
        tot.docs_in, tot.docs_stored, tot.docs_failed, tot.docs_ocr_pending
    ));
    md.push_str(&format!(
        "- Fallback rate: {:.2}% (bar: <= 3%) {}\n",
        fallback_rate * 100.0,
        if fallback_rate <= 0.03 { "PASS" } else { "FAIL" }
    ));
    match envelope {
        Some(env) => md.push_str(&format!(
            "- Cost: ${:.2} of ${:.0} envelope ({:.1}%) {}\n",
            tot.cost_usd,
            env,
            tot.cost_usd / env * 100.0,
            if tot.cost_usd <= env { "within" } else { "OVER ENVELOPE" }
        )),
        None => md.push_str(&format!("- Cost: ${:.2} (no envelope for family {family})\n", tot.cost_usd)),
    }
    md.push_str("\n| shard | status | records | fallback % | docs stored/failed/ocr | cost |\n");
    md.push_str("|---|---|---|---|---|---|\n");
    for (manifest, recon) in &rows {
        match recon {
            Ok(r) => md.push_str(&format!(
                "| {} | reconciled | {} | {:.2}% | {}/{}/{} | ${:.2} |\n",
                manifest.shard_id,
                r.records_executed,
                r.fallback_rate * 100.0,
                r.docs_stored,
                r.docs_failed,
                r.docs_ocr_pending,
                r.cost_usd
            )),
            Err(e) => md.push_str(&format!(
                "| {} | FAILED: {} | - | - | - | ${:.2} |\n",
                manifest.shard_id,
                e.lines().next().unwrap_or(""),
                manifest.cost_usd
            )),
        }
    }
    Ok(md)
}

/// Deterministic FNV-1a (gates fnv, gates-bin:241) for sampling.
fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Emit a scorer-format sample: `n` records picked deterministically
/// (fnv order), their golden-shape records file and their outputs
/// file, ready for tools/batch_gates/score_outputs.py. When the
/// PHASEC_BASELINE_OUTPUTS env var points at a baseline file, the
/// scorer is run and its JSON report captured to scorer_report.json;
/// otherwise this is a hook only and the note file says so. Returns
/// the sample outputs path.
pub async fn emit_scorer_sample(
    store: &dyn PhasecStore,
    manifest: &ShardManifest,
    n: usize,
) -> Result<String> {
    let shard_id = &manifest.shard_id;
    let mut records = load_records(store, shard_id).await?;
    records.sort_by_key(|r| fnv(&r.rid));
    records.truncate(n);
    let (outputs, _) = load_outputs(store, shard_id, "outputs").await?;

    #[derive(Serialize)]
    struct GoldenRow<'a> {
        rid: &'a str,
        family: &'a str,
        doc_id: &'a str,
        title: &'a str,
        chunk_ids: &'a [String],
        texts: &'a [String],
    }
    let golden: Vec<GoldenRow> = records
        .iter()
        .map(|r| GoldenRow {
            rid: &r.rid,
            family: r.family.name(),
            doc_id: &r.doc_id,
            title: &r.title,
            chunk_ids: &r.chunk_ids,
            texts: &r.texts,
        })
        .collect();
    let sample_outputs: Vec<ExtractOutput> = records
        .iter()
        .filter_map(|r| outputs.get(&r.rid).cloned())
        .collect();

    let golden_key = shard_key(shard_id, "scorer_sample_records.jsonl");
    let outputs_key = shard_key(shard_id, "scorer_sample_outputs.jsonl");
    write_jsonl(store, &golden_key, &golden).await?;
    write_jsonl(store, &outputs_key, &sample_outputs).await?;

    match std::env::var("PHASEC_BASELINE_OUTPUTS") {
        Ok(baseline) if !baseline.is_empty() => {
            let scorer = std::env::var("PHASEC_SCORER_PY")
                .unwrap_or_else(|_| "tools/batch_gates/score_outputs.py".to_string());
            // The scorer reads files; stage the sample in a temp dir.
            let dir = std::env::temp_dir().join(format!("phasec-scorer-{shard_id}"));
            tokio::fs::create_dir_all(&dir).await?;
            let golden_path = dir.join("golden.jsonl");
            let outputs_path = dir.join("outputs.jsonl");
            tokio::fs::write(
                &golden_path,
                golden
                    .iter()
                    .map(|g| serde_json::to_string(g).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .await?;
            tokio::fs::write(
                &outputs_path,
                sample_outputs
                    .iter()
                    .map(|o| serde_json::to_string(o).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .await?;
            let out = tokio::process::Command::new("python3")
                .arg(&scorer)
                .arg("--golden")
                .arg(&golden_path)
                .arg("--baseline")
                .arg(&baseline)
                .arg("--outputs")
                .arg(&outputs_path)
                .output()
                .await?;
            let report = if out.status.success() {
                String::from_utf8_lossy(&out.stdout).to_string()
            } else {
                format!(
                    "{{\"error\": \"scorer exited {}\", \"stderr\": {:?}}}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).to_string()
                )
            };
            store
                .put(&shard_key(shard_id, "scorer_report.json"), report.into_bytes())
                .await?;
        }
        _ => {
            store
                .put(
                    &shard_key(shard_id, "scorer_report.json"),
                    b"{\"note\": \"no baseline configured (PHASEC_BASELINE_OUTPUTS unset) - hook only\"}"
                        .to_vec(),
                )
                .await?;
        }
    }
    Ok(outputs_key)
}

/// Reconciliation counts keyed for manifest cross-checks in tests.
pub fn manifest_claims(manifest: &ShardManifest) -> HashMap<String, u64> {
    manifest.counts.iter().map(|(k, v)| (k.clone(), *v)).collect()
}
