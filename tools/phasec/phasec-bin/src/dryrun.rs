//! Golden-set dry run: end-to-end Phase C rehearsal with a stub
//! backend. No AWS, no server, no spend.
//!
//! Builds one mini-shard per family from the Phase B golden set
//! (500 records / 1,997 chunks), generates deterministic stub
//! extraction outputs from the pilot baseline (with seeded fault
//! injection: truncation, garbage, dropped items), stub embeddings,
//! then drives the REAL apply/reconcile code through fallback rounds
//! and the aux-embed second pass. Proves:
//!
//! - checkpoint/resume: apply interrupted at 40% of docs resumes to
//!   the identical final state with no duplicate payloads;
//! - budget-guard halt: synthetic ledger crossing 90% of cap flips
//!   may_launch_shard to Halt; projection Refuse/Allow/Pause paths;
//! - reconciliation arithmetic: records and docs identities hold
//!   per shard after fallback + OCR second pass;
//! - F1 spot-check hook: score_outputs.py over clean stub outputs
//!   reproduces baseline F1 ≈ 1.0;
//! - cost rehearsal: stub token means → projection vs caps.
//!
//! The stub extraction is baseline-derived, so F1 ≈ 1.0 validates
//! plumbing, not model quality. Real quality numbers come from the
//! Phase B arms.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::apply::{apply_shard, ApplyConfig, ApplyOutcome};
use crate::contracts::{
    fnv, shard_key, ChildLite, ChunkLite, ChunkSet, DedupeRow, EmbeddingRow, ExtractOutput,
    Family, GateMeasurements, LedgerRow, OcrQueueRow, OcrTextRow, Record, Scope, ShardManifest,
    ShardPlan, TextRow,
};
use crate::guard::{check_family_launch, may_launch_shard, LaunchDecision};
use crate::manifest::{new_manifest, save_manifest};
use crate::reconcile::reconcile_shard;
use crate::records::{
    build_ocr_second_pass, classify_strip, group_doc_records, record_dedupe_key, split_children,
    BuildConfig, CHILD_TARGET_CHARS,
};
use crate::store::{read_jsonl, write_jsonl, PhasecStore};

#[derive(Debug, Clone)]
pub struct DryRunConfig {
    pub golden_path: PathBuf,
    pub baseline_path: PathBuf,
    pub score_script: Option<PathBuf>,
    pub price: f64,
    pub seed: u64,
}

impl Default for DryRunConfig {
    fn default() -> Self {
        Self {
            golden_path: PathBuf::from("tools/batch_gates/golden_records.jsonl"),
            baseline_path: PathBuf::from("tools/batch_gates/baseline_outputs.jsonl"),
            score_script: Some(PathBuf::from("tools/batch_gates/score_outputs.py")),
            price: 2.03,
            seed: 42,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoldenRecord {
    chunk_ids: Vec<String>,
    doc_id: String,
    family: String,
    rid: String,
    texts: Vec<String>,
    title: String,
}

#[derive(Debug, Deserialize)]
struct BaselineRow {
    chunk_id: String,
    #[allow(dead_code)]
    doc_id: String,
    entities: Vec<BaselineEntity>,
    kw: Vec<String>,
    relations: Vec<(String, String)>,
}

#[derive(Debug, Deserialize)]
struct BaselineEntity {
    kind: String,
    name: String,
}

/// Deterministic pseudo-embedding (1024-dim, L2-normalized) from an
/// id hash. Plumbing only — carries no semantics.
fn stub_embedding(id: &str) -> Vec<f32> {
    let mut state = fnv(id) ^ 0x9e3779b97f4a7c15;
    let mut out = Vec::with_capacity(1024);
    for _ in 0..1024 {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let v = state.wrapping_mul(0x2545F4914F6CDD1D);
        out.push(((v >> 40) as f32) / (1u32 << 24) as f32 - 0.5);
    }
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    out.iter().map(|x| x / norm).collect()
}

/// Merged-output JSON for one record from baseline rows (pilot chunk
/// order = record chunk order). Empty chunks omit their item, per
/// the Appendix A omit-empty rule.
fn stub_output_text(record: &Record, baseline: &HashMap<String, BaselineRow>, pilot_ids: &[String]) -> String {
    let mut items = Vec::new();
    for (i, pilot_id) in pilot_ids.iter().enumerate() {
        let Some(row) = baseline.get(pilot_id) else { continue };
        if row.entities.is_empty() && row.relations.is_empty() && row.kw.is_empty() {
            continue;
        }
        let mut item = serde_json::Map::new();
        item.insert("id".into(), serde_json::json!(format!("c{}", i + 1)));
        if !row.entities.is_empty() {
            item.insert(
                "e".into(),
                serde_json::json!(row.entities.iter().map(|e| vec![e.name.clone(), e.kind.clone()]).collect::<Vec<_>>()),
            );
        }
        if !row.relations.is_empty() {
            item.insert(
                "r".into(),
                serde_json::json!(row.relations.iter().map(|(s, o)| vec![s.clone(), "RELATES".to_string(), o.clone()]).collect::<Vec<_>>()),
            );
        }
        if !row.kw.is_empty() {
            item.insert("kw".into(), serde_json::json!(row.kw));
        }
        items.push(serde_json::Value::Object(item));
    }
    let _ = record;
    serde_json::json!({ "items": items }).to_string()
}

/// Apply seeded faults: 5% truncate, 2% garbage, 3% drop last item.
fn inject_fault(rid: &str, seed: u64, text: String) -> (String, Option<String>) {
    let bucket = fnv(&format!("{rid}:{seed}")) % 100;
    if bucket < 5 {
        let cut = (text.len() as f64 * 0.55) as usize;
        let mut cut = cut.min(text.len());
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        (text[..cut].to_string(), Some("length".to_string()))
    } else if bucket < 7 {
        ("I cannot extract structured data from this text.".to_string(), Some("stop".to_string()))
    } else if bucket < 10 {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(items) = v.get_mut("items").and_then(|i| i.as_array_mut()) {
                items.pop();
            }
            (v.to_string(), Some("stop".to_string()))
        } else {
            (text, Some("stop".to_string()))
        }
    } else {
        (text, Some("stop".to_string()))
    }
}

fn stub_output_row(record: &Record, text: String, finish: Option<String>) -> ExtractOutput {
    let out_tokens = if finish.as_deref() == Some("length") {
        4096
    } else {
        120 + (text.len() / 4) as u64
    };
    ExtractOutput {
        record_id: record.rid.clone(),
        text,
        error: None,
        input_tokens: 1950,
        output_tokens: out_tokens,
        finish_reason: finish,
    }
}

async fn write_stub_embeddings(
    store: &dyn PhasecStore,
    shard_id: &str,
    texts: &[TextRow],
    part: usize,
) -> Result<()> {
    let rows: Vec<EmbeddingRow> = texts
        .iter()
        .map(|t| EmbeddingRow { id: t.id.clone(), embedding: stub_embedding(&t.id) })
        .collect();
    write_jsonl(store, &shard_key(shard_id, &format!("embeddings/part-{part:05}.jsonl")), &rows).await
}

/// Drive apply through fallback + aux-embed rounds until Applied.
/// `pilot_by_phasec_chunk` maps phasec chunk id → pilot chunk id for
/// baseline-derived fallback outputs.
async fn drive_apply(
    store: &dyn PhasecStore,
    manifest: &mut ShardManifest,
    baseline: &HashMap<String, BaselineRow>,
    pilot_by_phasec_chunk: &HashMap<String, String>,
) -> Result<crate::apply::ApplyCounts> {
    let cfg = ApplyConfig::default();
    for round in 0..8 {
        match apply_shard(store, manifest, &cfg).await? {
            ApplyOutcome::Applied(counts) => return Ok(counts),
            ApplyOutcome::NeedsFallback { .. } => {
                let fb_records: Vec<Record> =
                    read_jsonl(store, &shard_key(&manifest.shard_id, "fallback_records.jsonl")).await?;
                let mut rows = Vec::new();
                for rec in &fb_records {
                    let pilot_ids: Vec<String> = rec
                        .chunk_ids
                        .iter()
                        .map(|cid| pilot_by_phasec_chunk.get(cid).cloned().unwrap_or_default())
                        .collect();
                    let text = stub_output_text(rec, baseline, &pilot_ids);
                    rows.push(stub_output_row(rec, text, Some("stop".to_string())));
                }
                write_jsonl(
                    store,
                    &shard_key(&manifest.shard_id, &format!("fallback_outputs/part-{round:05}.jsonl")),
                    &rows,
                )
                .await?;
            }
            ApplyOutcome::NeedsAuxEmbed { .. } => {
                let aux: Vec<TextRow> =
                    read_jsonl(store, &shard_key(&manifest.shard_id, "aux_texts.jsonl")).await?;
                let rows: Vec<EmbeddingRow> = aux
                    .iter()
                    .map(|t| EmbeddingRow { id: t.id.clone(), embedding: stub_embedding(&t.id) })
                    .collect();
                write_jsonl(store, &shard_key(&manifest.shard_id, "aux_embeddings.jsonl"), &rows).await?;
            }
        }
    }
    bail!("apply did not converge for shard {}", manifest.shard_id)
}

pub struct DryRunReport {
    pub markdown: String,
    pub failures: Vec<String>,
}

pub async fn run_dry_run(store: &dyn PhasecStore, cfg: &DryRunConfig) -> Result<DryRunReport> {
    let mut failures: Vec<String> = Vec::new();
    let mut md = String::from("# Phase C golden-set dry run\n\n");
    macro_rules! check {
        ($ok:expr, $label:expr) => {{
            let ok: bool = $ok;
            let label: String = $label.to_string();
            if !ok {
                failures.push(label.clone());
            }
            md.push_str(&format!("- [{}] {}\n", if ok { "x" } else { " " }, label));
        }};
    }

    let golden_text = std::fs::read_to_string(&cfg.golden_path)
        .with_context(|| format!("read golden {}", cfg.golden_path.display()))?;
    let golden: Vec<GoldenRecord> = golden_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).context("parse golden record"))
        .collect::<Result<_>>()?;
    let baseline_text = std::fs::read_to_string(&cfg.baseline_path)
        .with_context(|| format!("read baseline {}", cfg.baseline_path.display()))?;
    let baseline: HashMap<String, BaselineRow> = baseline_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let row: BaselineRow = serde_json::from_str(l).context("parse baseline row")?;
            Ok((row.chunk_id.clone(), row))
        })
        .collect::<Result<_>>()?;

    let mut total_out_tokens: u64 = 0;
    let mut total_records: u64 = 0;
    let mut scorer_outputs: Vec<ExtractOutput> = Vec::new();

    for family in Family::all() {
        let shard_id = format!("{}-00001", family.name());
        md.push_str(&format!("\n## {family:?} shard {shard_id}\n\n"));
        let fam_records: Vec<&GoldenRecord> =
            golden.iter().filter(|g| g.family == family.name()).collect();

        // Docs in first-appearance order; chunk ordinals sequential.
        let mut doc_order: Vec<String> = Vec::new();
        let mut doc_chunks: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new(); // doc -> [(pilot_id, text)]
        let mut doc_title: HashMap<String, String> = HashMap::new();
        for g in &fam_records {
            if !doc_chunks.contains_key(&g.doc_id) {
                doc_order.push(g.doc_id.clone());
                doc_title.insert(g.doc_id.clone(), g.title.clone());
            }
            let entry = doc_chunks.entry(g.doc_id.clone()).or_default();
            for (cid, text) in g.chunk_ids.iter().zip(g.texts.iter()) {
                entry.push((cid.clone(), text.clone()));
            }
        }

        let mut chunk_sets: Vec<ChunkSet> = Vec::new();
        let mut all_records: Vec<Record> = Vec::new();
        let mut texts: Vec<TextRow> = Vec::new();
        let mut pilot_by_phasec_chunk: HashMap<String, String> = HashMap::new();
        let mut pilot_ids_by_rid: HashMap<String, Vec<String>> = HashMap::new();

        for (doc_seq, doc_id) in doc_order.iter().enumerate() {
            let source_uri = format!("s3://{}/golden/{doc_id}.pdf", family.bucket());
            let title = doc_title.get(doc_id).cloned().unwrap_or_default();
            let mut chunks: Vec<ChunkLite> = Vec::new();
            let mut children: Vec<ChildLite> = Vec::new();
            let mut stripped_ids: Vec<String> = Vec::new();
            let mut char_pos = 0usize;
            for (ordinal, (pilot_id, text)) in doc_chunks[doc_id].iter().enumerate() {
                let chunk_id = format!("{doc_id}#{ordinal}");
                pilot_by_phasec_chunk.insert(chunk_id.clone(), pilot_id.clone());
                let stripped_reason = classify_strip(text).map(|r| r.to_string());
                if stripped_reason.is_some() {
                    stripped_ids.push(chunk_id.clone());
                }
                texts.push(TextRow { id: chunk_id.clone(), text: text.clone() });
                let pieces = split_children(text, CHILD_TARGET_CHARS);
                if pieces.len() >= 2 {
                    for (n, piece) in pieces.into_iter().enumerate() {
                        let child_id = format!("{chunk_id}#c{n}");
                        texts.push(TextRow { id: child_id.clone(), text: piece.clone() });
                        children.push(ChildLite {
                            chunk_id: child_id,
                            parent_id: chunk_id.clone(),
                            content_hash: crate::contracts::chunk_content_hash(&piece),
                            char_count: piece.chars().count(),
                            text: piece,
                        });
                    }
                }
                chunks.push(ChunkLite {
                    chunk_id,
                    ordinal,
                    content_hash: crate::contracts::chunk_content_hash(text),
                    char_count: text.chars().count(),
                    text: text.clone(),
                    char_start: char_pos,
                    char_end: char_pos + text.len(),
                    stripped_reason,
                });
                char_pos += text.len() + 2;
            }
            let records = group_doc_records(
                family.name(), &shard_id, doc_id, &source_uri, &title, &chunks, 5, doc_seq,
            );
            for rec in &records {
                let pilot_ids: Vec<String> = rec
                    .chunk_ids
                    .iter()
                    .map(|cid| pilot_by_phasec_chunk.get(cid).cloned().unwrap_or_default())
                    .collect();
                pilot_ids_by_rid.insert(rec.rid.clone(), pilot_ids);
            }
            all_records.extend(records);
            chunk_sets.push(ChunkSet {
                doc_id: doc_id.clone(),
                source_uri,
                title,
                family,
                ocr_needed: false,
                chunks,
                children,
                stripped_ids,
                // Pilot texts replayed, not frozen-chunker output.
                chunker_version: "dry-run-pilot".to_string(),
            });
        }

        // Synthetic OCR docs on the Trib shard.
        let mut ocr_queue: Vec<OcrQueueRow> = Vec::new();
        if family == Family::Trib {
            for n in 1..=2 {
                let doc_id = format!("doc-0000000000a{n}");
                let source_uri = format!("s3://{}/golden/{doc_id}.pdf", family.bucket());
                ocr_queue.push(OcrQueueRow {
                    doc_id: doc_id.clone(),
                    source_uri: source_uri.clone(),
                    reason: "no_extractable_text".to_string(),
                });
                chunk_sets.push(ChunkSet {
                    doc_id,
                    source_uri,
                    title: format!("dry-run-ocr-{n}"),
                    family,
                    ocr_needed: true,
                    chunks: Vec::new(),
                    children: Vec::new(),
                    stripped_ids: Vec::new(),
                    chunker_version: "dry-run-pilot".to_string(),
                });
            }
        }

        // Dedupe (same algorithm as build_shard_records).
        let mut canonical_by_key: HashMap<String, String> = HashMap::new();
        let mut records: Vec<Record> = Vec::new();
        let mut dedupe_rows: Vec<DedupeRow> = Vec::new();
        for record in all_records {
            let key = record_dedupe_key(&record.texts);
            match canonical_by_key.get(&key) {
                Some(canonical) => dedupe_rows.push(DedupeRow {
                    dup_rid: record.rid.clone(),
                    canonical_rid: canonical.clone(),
                    doc_id: record.doc_id.clone(),
                    chunk_ids: record.chunk_ids.clone(),
                }),
                None => {
                    canonical_by_key.insert(key, record.rid.clone());
                    records.push(record);
                }
            }
        }

        let plan = ShardPlan {
            shard_id: shard_id.clone(),
            family,
            bucket: family.bucket().to_string(),
            scopes: vec![Scope {
                prefix: "golden/".to_string(),
                exact_key: false,
                est_docs: chunk_sets.len() as u64,
                est_bytes: 0,
                needs_split: false,
                bucket: family.bucket().to_string(),
            }],
            est_docs: chunk_sets.len() as u64,
            est_chunks: chunk_sets.iter().map(|cs| cs.chunks.len()).sum::<usize>() as f64,
            est_records: records.len() as f64,
            projected_cost_usd: 0.0,
        };
        let mut manifest = new_manifest(&plan);
        manifest.set_count("docs_in", chunk_sets.len() as u64);
        manifest.set_count("docs_ocr", ocr_queue.len() as u64);
        manifest.set_count("chunks_total", chunk_sets.iter().map(|cs| cs.chunks.len() as u64).sum());
        manifest.set_count("chunks_stripped", chunk_sets.iter().map(|cs| cs.stripped_ids.len() as u64).sum());
        manifest.set_count("children_total", chunk_sets.iter().map(|cs| cs.children.len() as u64).sum());
        manifest.set_count("records_built", records.len() as u64);
        manifest.set_count("dup_copies", dedupe_rows.len() as u64);
        manifest.set_stage("records", "done");
        save_manifest(store, &manifest).await?;

        write_jsonl(store, &shard_key(&shard_id, "chunks.jsonl"), &chunk_sets).await?;
        write_jsonl(store, &shard_key(&shard_id, "records.jsonl"), &records).await?;
        write_jsonl(store, &shard_key(&shard_id, "dedupe.jsonl"), &dedupe_rows).await?;
        write_jsonl(store, &shard_key(&shard_id, "texts.jsonl"), &texts).await?;
        write_jsonl(store, &shard_key(&shard_id, "ocr_queue.jsonl"), &ocr_queue).await?;

        // Stub extract + embed.
        let mut out_rows: Vec<ExtractOutput> = Vec::new();
        for rec in &records {
            let pilot_ids = pilot_ids_by_rid.get(&rec.rid).cloned().unwrap_or_default();
            let clean = stub_output_text(rec, &baseline, &pilot_ids);
            scorer_outputs.push(stub_output_row(rec, clean.clone(), Some("stop".to_string())));
            let (faulted, finish) = inject_fault(&rec.rid, cfg.seed, clean);
            let row = stub_output_row(rec, faulted, finish);
            total_out_tokens += row.output_tokens;
            total_records += 1;
            out_rows.push(row);
        }
        write_jsonl(store, &shard_key(&shard_id, "outputs/part-00000.jsonl"), &out_rows).await?;
        write_stub_embeddings(store, &shard_id, &texts, 0).await?;

        let counts = drive_apply(store, &mut manifest, &baseline, &pilot_by_phasec_chunk).await?;
        md.push_str(&format!(
            "- apply: stored {} records, fallback-resolved {}, failed {}, docs stored {}, ocr pending {}\n",
            counts.records_stored, counts.records_fallback_resolved, counts.records_failed,
            counts.docs_stored, counts.docs_ocr_pending
        ));

        if family == Family::Trib {
            // OCR second pass: stub OCR text = real golden Trib text.
            let ocr_text_source = fam_records
                .iter()
                .flat_map(|g| g.texts.iter())
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n");
            let ocr_rows: Vec<OcrTextRow> = (1..=2)
                .map(|n| OcrTextRow {
                    doc_id: format!("doc-0000000000a{n}"),
                    text: ocr_text_source.clone(),
                    pages: 3,
                    engine: "stub".to_string(),
                })
                .collect();
            let build_cfg = BuildConfig::default();
            let outcome = build_ocr_second_pass(store, &mut manifest, &build_cfg, &ocr_rows).await?;
            check!(outcome.docs_resolved == 2 && outcome.docs_still_queued == 0,
                "OCR second pass resolves both queued docs");
            // Extract + embed the new records/texts, then apply again.
            let all_recs = crate::records::load_records(store, &shard_id).await?;
            let new_recs: Vec<&Record> = all_recs.iter().filter(|r| r.doc_id.starts_with("doc-0000000000a")).collect();
            let new_rows: Vec<ExtractOutput> = new_recs
                .iter()
                .map(|rec| {
                    let items: Vec<serde_json::Value> = rec
                        .chunk_ids
                        .iter()
                        .enumerate()
                        .map(|(i, _)| serde_json::json!({"id": format!("c{}", i + 1), "e": [["Dry Run Party", "PARTY"]], "kw": ["dry run ocr"]}))
                        .collect();
                    stub_output_row(rec, serde_json::json!({ "items": items }).to_string(), Some("stop".to_string()))
                })
                .collect();
            write_jsonl(store, &shard_key(&shard_id, "outputs/part-00001.jsonl"), &new_rows).await?;
            let all_texts: Vec<TextRow> = read_jsonl(store, &shard_key(&shard_id, "texts.jsonl")).await?;
            let new_texts: Vec<TextRow> = all_texts
                .into_iter()
                .filter(|t| t.id.starts_with("doc-0000000000a"))
                .collect();
            write_stub_embeddings(store, &shard_id, &new_texts, 1).await?;
            let counts2 = drive_apply(store, &mut manifest, &baseline, &pilot_by_phasec_chunk).await?;
            check!(counts2.docs_ocr_pending == 0, "OCR docs stored after second pass (ocr_pending = 0)");
        }

        let recon = reconcile_shard(store, &manifest, 2).await;
        match &recon {
            Ok(r) => {
                md.push_str(&format!(
                    "- reconcile: executed {} = stored {} + fallback {} + failed {}; docs {} = stored {} + failed {} + ocr {}\n",
                    r.records_executed, r.records_stored, r.records_fallback_resolved, r.records_failed,
                    r.docs_in, r.docs_stored, r.docs_failed, r.docs_ocr_pending
                ));
                check!(r.records_identity_holds() && r.docs_identity_holds(),
                    &format!("{shard_id} reconciliation identities hold"));
                let fb_rate = if r.records_executed > 0 {
                    r.records_fallback_resolved as f64 / r.records_executed as f64
                } else { 0.0 };
                md.push_str(&format!("- fallback-resolved rate: {:.1}% (bar ≤3% at launch; dry-run injects ~7% faults)\n", fb_rate * 100.0));
            }
            Err(e) => check!(false, &format!("{shard_id} reconcile: {e}")),
        }

        // Resume proof on the SC shard.
        if family == Family::SC {
            let payloads: Vec<serde_json::Value> =
                read_jsonl(store, &shard_key(&shard_id, "payloads.jsonl")).await?;
            let applied: Vec<crate::contracts::AppliedRow> =
                read_jsonl(store, &shard_key(&shard_id, "applied_docs.jsonl")).await?;
            let full_docs: HashSet<String> = applied.iter().map(|r| r.doc_id.clone()).collect();
            let keep = (applied.len() as f64 * 0.4).ceil() as usize;
            let kept_applied: Vec<_> = applied.iter().take(keep).cloned().collect();
            let kept_ids: HashSet<String> = kept_applied.iter().map(|r| r.doc_id.clone()).collect();
            let kept_payloads: Vec<_> = payloads
                .iter()
                .filter(|p| p.get("doc_id").and_then(|d| d.as_str()).map(|d| kept_ids.contains(d)).unwrap_or(false))
                .cloned()
                .collect();
            write_jsonl(store, &shard_key(&shard_id, "applied_docs.jsonl"), &kept_applied).await?;
            write_jsonl(store, &shard_key(&shard_id, "payloads.jsonl"), &kept_payloads).await?;
            let counts3 = drive_apply(store, &mut manifest, &baseline, &pilot_by_phasec_chunk).await?;
            let payloads2: Vec<serde_json::Value> =
                read_jsonl(store, &shard_key(&shard_id, "payloads.jsonl")).await?;
            let mut seen: HashSet<String> = HashSet::new();
            let mut dup = false;
            for p in &payloads2 {
                if let Some(d) = p.get("doc_id").and_then(|d| d.as_str()) {
                    if !seen.insert(d.to_string()) {
                        dup = true;
                    }
                }
            }
            check!(!dup && seen == full_docs && counts3.docs_failed == 0,
                "resume after 40% interruption reproduces identical doc set, no duplicate payloads");
            let recon2 = reconcile_shard(store, &manifest, 2).await;
            check!(recon2.is_ok(), "reconcile still holds after resume");
        }
    }

    // ---- Guard proofs ----
    md.push_str("\n## Budget guard proofs\n\n");
    let gm700 = GateMeasurements { input_tokens_mean: 1950.0, output_tokens_mean: 700.0, output_tokens_p95: 1400.0, source: "dry-run".into(), measured_at: "dry-run".into(), group: 5, trimmed: false };
    let gm2000 = GateMeasurements { output_tokens_mean: 2000.0, ..gm700.clone() };
    let d_allow = check_family_launch(Family::HC, &gm700, cfg.price, &[], 0.0);
    check!(d_allow.is_allow(), &format!("HC launch Allow at 700 out-tokens/${:.2} ({})", cfg.price, d_allow.describe()));
    let d_refuse = check_family_launch(Family::HC, &gm2000, 2.50, &[], 0.0);
    check!(matches!(d_refuse, LaunchDecision::Refuse(_)), &format!("HC launch Refuse at 2000 out-tokens ($2.50) ({})", d_refuse.describe()));
    let d_pause = may_launch_shard("g5.12xlarge", 3.00, Family::HC, 0, &[]);
    check!(matches!(d_pause, LaunchDecision::Pause(_)), "shard launch Pause above $2.50 ceiling");
    let ledger89 = vec![LedgerRow {
        ts: "dry-run".into(), family: "HC".into(), shard_id: "HC-00001".into(),
        event: "shard_complete".into(), mode: "extract".into(), instance_id: None, itype: None, az: None,
        hours: 0.0, price: 0.0, cost_usd: 0.895 * 9000.0, records_done: 0,
    }];
    let d89 = may_launch_shard("g5.12xlarge", cfg.price, Family::SC, 0, &ledger89);
    check!(d89.is_allow(), "shard launch Allow at 89.5% of cap");
    let mut ledger90 = ledger89.clone();
    ledger90.push(LedgerRow { cost_usd: 0.02 * 9000.0, ..ledger89[0].clone() });
    let d90 = may_launch_shard("g5.12xlarge", cfg.price, Family::SC, 0, &ledger90);
    check!(matches!(d90, LaunchDecision::Halt(_)), "shard launch Halt at ≥90% of cap");

    // ---- Cost rehearsal ----
    let mean_out = if total_records > 0 { total_out_tokens as f64 / total_records as f64 } else { 0.0 };
    let gm_stub = GateMeasurements { input_tokens_mean: 1950.0, output_tokens_mean: mean_out, output_tokens_p95: mean_out * 1.6, source: "dry-run-stub".into(), measured_at: "dry-run".into(), group: 5, trimmed: false };
    let projection = crate::guard::total_projection(&gm_stub, cfg.price);
    md.push_str(&format!(
        "\n## Cost rehearsal (stub tokens)\n\n- stub mean output tokens/record: {:.0}\n- corpus projection at ${:.2}/h: ${:.0} vs inference cap $6,700\n",
        mean_out, cfg.price, projection
    ));

    // ---- F1 spot-check hook ----
    md.push_str("\n## F1 spot-check (score_outputs.py)\n\n");
    if let Some(script) = &cfg.score_script {
        // Scorer matches outputs to golden rids; re-key stub outputs
        // by golden rid via (doc, group) correspondence.
        let mut by_doc_group: HashMap<(String, usize), &ExtractOutput> = HashMap::new();
        for out in &scorer_outputs {
            // phasec rid: p-{fam}-{seq}-{doc_seq}-{gi}; recover doc via records is
            // overkill — scorer sample uses golden records directly below.
            let _ = out;
        }
        let _ = &mut by_doc_group;
        let mut golden_outputs: Vec<ExtractOutput> = Vec::new();
        for g in &golden {
            let rec = Record {
                rid: g.rid.clone(),
                family: Family::from_name(&g.family).unwrap_or(Family::SC),
                shard_id: String::new(),
                doc_id: g.doc_id.clone(),
                source_uri: String::new(),
                title: g.title.clone(),
                chunk_ids: g.chunk_ids.clone(),
                texts: g.texts.clone(),
                ordinals: (0..g.chunk_ids.len()).collect(),
            };
            let text = stub_output_text(&rec, &baseline, &g.chunk_ids);
            golden_outputs.push(stub_output_row(&rec, text, Some("stop".to_string())));
        }
        let tmp = std::env::temp_dir().join("phasec-dryrun-scorer-outputs.jsonl");
        let mut buf = String::new();
        for row in &golden_outputs {
            buf.push_str(&serde_json::to_string(row)?);
            buf.push('\n');
        }
        std::fs::write(&tmp, buf)?;
        let output = std::process::Command::new("python3")
            .arg(script)
            .arg("--golden").arg(&cfg.golden_path)
            .arg("--baseline").arg(&cfg.baseline_path)
            .arg("--outputs").arg(&tmp)
            .output();
        match output {
            Ok(o) if o.status.success() => {
                let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
                let q = &v["quality_overall"];
                let ef1 = q["entities"]["f1_fuzzy"].as_f64().unwrap_or(-1.0);
                let rf1 = q["relations_pairs"]["f1"].as_f64().unwrap_or(-1.0);
                md.push_str(&format!("- entity F1 {ef1:.4}, relation F1 {rf1:.4} (baseline-derived stub; plumbing check)\n"));
                check!(ef1 >= 0.99 && rf1 >= 0.99, "scorer hook reproduces baseline F1 ≥ 0.99 on clean stub outputs");
            }
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                check!(false, &format!("score_outputs.py failed: {}", &err[..err.len().min(300)]));
            }
            Err(e) => check!(false, &format!("score_outputs.py spawn failed: {e}")),
        }
    } else {
        md.push_str("- skipped (no --score-script)\n");
    }

    md.push_str(&format!("\n## Verdict\n\n{}\n", if failures.is_empty() {
        "ALL DRY-RUN CHECKS PASSED".to_string()
    } else {
        format!("{} CHECK(S) FAILED:\n{}", failures.len(), failures.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n"))
    }));
    store.put("dry_run_report.md", md.clone().into_bytes()).await?;
    Ok(DryRunReport { markdown: md, failures })
}
