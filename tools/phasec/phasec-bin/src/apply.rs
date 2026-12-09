//! Apply driver: extraction outputs + embeddings -> per-document
//! apply payloads -> server (POST /api/v1/admin/phasec/apply-doc)
//! or file mode (payloads.jsonl).
//!
//! Payload JSON shape (shared with the server piece by shape only;
//! schema at tools/phasec/payload.schema.json):
//! {
//!   "doc_id": str, "source_uri": str, "title": str,
//!   "shard_id": str, "route": "spot-vllm", "model": str,
//!   "prompt_version": str,
//!   "chunks": [{ "chunk_id": str, "ordinal": int, "text": str,
//!     "embedding": [f32], "pc": "parent"|"child"|"aug"|null,
//!     "parent_id": str|null, "aug_kind": str|null,
//!     "source_id": str|null, "aug_keywords": str|null }],
//!   "entities": [{ "name": str, "kind": str, "chunk_ids": [str] }],
//!   "relations": [{ "from": str, "to": str, "predicate": str,
//!     "chunk_ids": [str] }]
//! }
//! Chunk fields mirror the server apply contract exactly; the
//! server derives pipeline ChunkRecord.metadata from them
//! (pc / parent_id / aug_kind / source_id / aug_keywords stamp), so
//! the server can build ChunkRecords without re-deriving anything.
//! Relations carry the extracted predicate; the server maps it to
//! graph::Relation (whose description field takes the predicate).
//!
//! Fallback loop: chunks whose extraction is unknown after the main
//! pass (parse::ChunkDisposition::NeedsFallback) are written as
//! single-chunk fallback records; the executor runs them; apply is
//! called again and resolves from fallback outputs. Rounds are
//! bounded by max_fallback_rounds; records still unresolved after
//! the last round fail their document into the failed ledger. A doc
//! is never partially stored: missing embeddings or failed records
//! fail the whole doc.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::contracts::{
    shard_key, AppliedRow, ChunkSet, DedupeRow, EmbeddingRow, ExtractOutput, FailedRow, Record,
    ShardManifest, TextRow,
};
use crate::manifest::save_manifest;
use crate::parse::{dispositions, parse_merged_output, ChunkDisposition, ParsedItem};
use crate::records::load_records;
use crate::store::{read_jsonl, write_jsonl, PhasecStore};

#[derive(Debug, Clone)]
pub struct ApplyConfig {
    /// None = file mode (payloads.jsonl via store).
    pub server_url: Option<String>,
    pub admin_token: Option<String>,
    pub max_fallback_rounds: usize,
    pub model: String,
    pub prompt_version: String,
    /// Chunk-first apply (chunk/embed-first mode): apply
    /// chunk_sets + embeddings directly with empty graph and
    /// llm_pending=true, skipping extraction resolution entirely.
    /// The later full apply enriches these docs server-side.
    pub chunk_first: bool,
}

impl Default for ApplyConfig {
    fn default() -> Self {
        Self {
            server_url: None,
            admin_token: None,
            max_fallback_rounds: 2,
            model: "gpt-oss-120b".to_string(),
            prompt_version: "appendix-a-v1".to_string(),
            chunk_first: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ApplyCounts {
    pub records_executed: u64,
    pub records_stored: u64,
    pub records_fallback_resolved: u64,
    pub records_failed: u64,
    pub records_pending_fallback: u64,
    pub outputs_duplicates: u64,
    pub fallback_records_written: u64,
    pub docs_stored: u64,
    pub docs_skipped: u64,
    /// Full-apply docs the server enriched (chunk-first docs whose
    /// graph landed on this apply).
    #[serde(default)]
    pub docs_enriched: u64,
    pub docs_failed: u64,
    pub docs_ocr_pending: u64,
    pub aux_pending: u64,
    /// Chunk-first apply: parent+child chunks carried by stored
    /// payloads (the store-reconciliation numerator).
    #[serde(default)]
    pub chunks_applied: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ApplyOutcome {
    /// Every doc is terminal (stored / skipped / failed / OCR-queued).
    Applied(ApplyCounts),
    /// Fallback records are written and await the executor.
    NeedsFallback { records: usize, counts: ApplyCounts },
    /// #kw aux texts are written and await the embed stage's second
    /// pass (aux_embeddings.jsonl), then apply must be re-run.
    NeedsAuxEmbed { aux_texts: usize, counts: ApplyCounts },
}

impl ApplyOutcome {
    pub fn counts(&self) -> &ApplyCounts {
        match self {
            ApplyOutcome::Applied(c)
            | ApplyOutcome::NeedsFallback { counts: c, .. }
            | ApplyOutcome::NeedsAuxEmbed { counts: c, .. } => c,
        }
    }
}

// ---------------------------------------------------------------------------
// Payload types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PayloadChunk {
    pub chunk_id: String,
    pub ordinal: usize,
    pub text: String,
    pub embedding: Vec<f32>,
    /// "parent" | "child" | "aug" (server contract; the server
    /// applies the context-only pc=parent storage marker only when
    /// the payload carries children for that parent).
    pub pc: String,
    pub parent_id: Option<String>,
    pub aug_kind: Option<String>,
    pub source_id: Option<String>,
    /// Parents only: augmentation keyword stamp (kw joined ", ").
    pub aug_keywords: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PayloadEntity {
    pub name: String,
    pub kind: String,
    pub chunk_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PayloadRelation {
    pub from: String,
    pub to: String,
    pub predicate: String,
    pub chunk_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApplyPayload {
    pub doc_id: String,
    pub source_uri: String,
    pub title: String,
    pub shard_id: String,
    pub route: String,
    pub model: String,
    pub prompt_version: String,
    /// Chunk-first apply marker (server contract; absent in
    /// pre-chunk-first payloads = full apply).
    #[serde(default)]
    pub llm_pending: bool,
    pub chunks: Vec<PayloadChunk>,
    pub entities: Vec<PayloadEntity>,
    pub relations: Vec<PayloadRelation>,
}

// ---------------------------------------------------------------------------
// Extraction resolution (shared with reconcile.rs recomputation)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChunkExtraction {
    pub e: Vec<(String, String)>,
    pub r: Vec<(String, String, String)>,
    pub kw: Vec<String>,
}

impl From<&ParsedItem> for ChunkExtraction {
    fn from(item: &ParsedItem) -> Self {
        Self { e: item.e.clone(), r: item.r.clone(), kw: item.kw.clone() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordStatus {
    /// Resolved in the main pass (no fallback needed).
    Stored,
    /// Needed fallback; every chunk resolved via fallback outputs.
    FallbackResolved,
    /// Unresolved after the final fallback round.
    Failed,
    /// Fallback in flight (awaiting executor outputs or next round).
    PendingFallback,
}

#[derive(Debug, Clone)]
pub struct RecordResolution {
    pub rid: String,
    pub doc_id: String,
    pub status: RecordStatus,
    /// Resolved extraction per chunk id (complete unless Failed /
    /// PendingFallback).
    pub extractions: HashMap<String, ChunkExtraction>,
    /// Chunk indexes (into record.chunk_ids) that needed fallback.
    pub fallback_chunks: Vec<usize>,
    pub failure_reasons: Vec<String>,
    /// True when apply should write the next fallback attempt for
    /// this record's unresolved chunks.
    pub write_next_attempt: bool,
}

/// Merge extract outputs from outputs.jsonl + outputs/part-*.jsonl
/// (or the fallback equivalents). First occurrence of a record_id
/// wins; later duplicates are counted.
pub async fn load_outputs(
    store: &dyn PhasecStore,
    shard_id: &str,
    base: &str,
) -> Result<(HashMap<String, ExtractOutput>, u64)> {
    let mut rows: Vec<ExtractOutput> =
        read_jsonl(store, &shard_key(shard_id, &format!("{base}.jsonl"))).await?;
    let part_prefix = shard_key(shard_id, &format!("{base}/"));
    let mut parts: Vec<String> = store
        .list(&part_prefix)
        .await?
        .into_iter()
        .filter(|k| k.ends_with(".jsonl"))
        .collect();
    parts.sort();
    for part in parts {
        rows.extend(read_jsonl::<ExtractOutput>(store, &part).await?);
    }
    let mut map: HashMap<String, ExtractOutput> = HashMap::new();
    let mut duplicates = 0u64;
    for row in rows {
        if map.contains_key(&row.record_id) {
            duplicates += 1;
        } else {
            map.insert(row.record_id.clone(), row);
        }
    }
    Ok((map, duplicates))
}

/// Fallback record id for chunk index `i` of `rid` at `attempt`.
/// Must match records::fallback_records.
pub fn fallback_rid(rid: &str, attempt: usize, i: usize) -> String {
    format!("{rid}-fb{attempt}-{i}")
}

/// Resolve one fallback chunk from its fallback outputs across
/// attempts. Returns Some(extraction) when any attempt produced a
/// usable single-chunk result (Ok, or Salvaged carrying c1).
fn resolve_fallback_chunk(
    rid: &str,
    chunk_index: usize,
    latest_attempt: usize,
    fallback_outputs: &HashMap<String, ExtractOutput>,
) -> Option<ChunkExtraction> {
    for attempt in 1..=latest_attempt {
        let Some(out) = fallback_outputs.get(&fallback_rid(rid, attempt, chunk_index)) else {
            continue;
        };
        if out.error.as_deref().map(|e| !e.is_empty()).unwrap_or(false) {
            continue;
        }
        let outcome = parse_merged_output(&out.text, 1);
        let d = dispositions(&outcome, 1);
        match &d[0].1 {
            ChunkDisposition::Extracted(item) => return Some(ChunkExtraction::from(item)),
            ChunkDisposition::Empty => return Some(ChunkExtraction::default()),
            ChunkDisposition::NeedsFallback(_) => continue,
        }
    }
    None
}

/// Compute every canonical record's resolution from stage files.
/// `fallback_round` is the number of fallback attempts written so
/// far (manifest count); `max_rounds` bounds them.
pub fn compute_record_resolutions(
    records: &[Record],
    outputs: &HashMap<String, ExtractOutput>,
    fallback_outputs: &HashMap<String, ExtractOutput>,
    fallback_round: usize,
    max_rounds: usize,
) -> Vec<RecordResolution> {
    records
        .iter()
        .map(|record| {
            let mut extractions: HashMap<String, ChunkExtraction> = HashMap::new();
            let mut fallback_chunks: Vec<usize> = Vec::new();
            let mut failure_reasons: Vec<String> = Vec::new();

            let main_dispositions = match outputs.get(&record.rid) {
                Some(out) if out.error.as_deref().map(|e| !e.is_empty()).unwrap_or(false) => {
                    failure_reasons.push(format!(
                        "extract error: {}",
                        out.error.clone().unwrap_or_default()
                    ));
                    dispositions(
                        &crate::parse::ParseOutcome::Failed("extract error".into()),
                        record.chunk_ids.len(),
                    )
                }
                Some(out) => {
                    let outcome = parse_merged_output(&out.text, record.chunk_ids.len());
                    if let crate::parse::ParseOutcome::Failed(reason) = &outcome {
                        failure_reasons.push(format!("parse failed: {reason}"));
                    }
                    dispositions(&outcome, record.chunk_ids.len())
                }
                None => {
                    failure_reasons.push("no extract output".to_string());
                    dispositions(
                        &crate::parse::ParseOutcome::Failed("no output".into()),
                        record.chunk_ids.len(),
                    )
                }
            };

            let mut unresolved: Vec<usize> = Vec::new();
            for (i, (_cid, disp)) in main_dispositions.iter().enumerate() {
                match disp {
                    ChunkDisposition::Extracted(item) => {
                        extractions
                            .insert(record.chunk_ids[i].clone(), ChunkExtraction::from(item));
                    }
                    ChunkDisposition::Empty => {
                        extractions
                            .insert(record.chunk_ids[i].clone(), ChunkExtraction::default());
                    }
                    ChunkDisposition::NeedsFallback(reason) => {
                        fallback_chunks.push(i);
                        failure_reasons.push(format!("chunk {}: {reason}", record.chunk_ids[i]));
                        match resolve_fallback_chunk(
                            &record.rid,
                            i,
                            fallback_round,
                            fallback_outputs,
                        ) {
                            Some(extraction) => {
                                extractions.insert(record.chunk_ids[i].clone(), extraction);
                            }
                            None => unresolved.push(i),
                        }
                    }
                }
            }

            let (status, write_next_attempt) = if unresolved.is_empty() {
                if fallback_chunks.is_empty() {
                    (RecordStatus::Stored, false)
                } else {
                    (RecordStatus::FallbackResolved, false)
                }
            } else if fallback_round >= max_rounds {
                (RecordStatus::Failed, false)
            } else {
                // Pending. Write the next attempt only when the
                // latest written attempt has actually been executed
                // (its outputs exist but were unusable) — otherwise
                // we are still awaiting the executor.
                let latest_executed = fallback_round == 0
                    || unresolved.iter().any(|&i| {
                        fallback_outputs
                            .contains_key(&fallback_rid(&record.rid, fallback_round, i))
                    });
                (RecordStatus::PendingFallback, latest_executed)
            };

            RecordResolution {
                rid: record.rid.clone(),
                doc_id: record.doc_id.clone(),
                status,
                extractions,
                fallback_chunks,
                failure_reasons,
                write_next_attempt,
            }
        })
        .collect()
}

/// The fallback records to write for the next attempt: one per
/// unresolved chunk of every record flagged write_next_attempt,
/// plus the still-awaited records of the current attempt (so the
/// executor's work file is always the complete pending set).
pub fn pending_fallback_records(
    records: &[Record],
    resolutions: &[RecordResolution],
    fallback_round: usize,
    fallback_outputs: &HashMap<String, ExtractOutput>,
) -> Vec<Record> {
    let mut out = Vec::new();
    for (record, res) in records.iter().zip(resolutions.iter()) {
        if res.status != RecordStatus::PendingFallback {
            continue;
        }
        let attempt = if res.write_next_attempt { fallback_round + 1 } else { fallback_round };
        if attempt == 0 {
            continue;
        }
        for &i in &res.fallback_chunks {
            if res.extractions.contains_key(&record.chunk_ids[i]) {
                continue;
            }
            // Awaited records whose output already arrived unusable
            // are superseded by the next attempt; records still
            // awaiting output stay in the file.
            let _ = fallback_outputs;
            out.push(Record {
                rid: fallback_rid(&record.rid, attempt, i),
                family: record.family,
                shard_id: record.shard_id.clone(),
                doc_id: record.doc_id.clone(),
                source_uri: record.source_uri.clone(),
                title: record.title.clone(),
                chunk_ids: vec![record.chunk_ids[i].clone()],
                texts: vec![record.texts[i].clone()],
                ordinals: vec![record.ordinals.get(i).copied().unwrap_or(i)],
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Payload construction
// ---------------------------------------------------------------------------

/// Build one doc's apply payload. Returns Err(reason) when the doc
/// cannot be stored whole (missing embedding). Aux (#kw) chunks are
/// included only when their embeddings exist; missing aux embeddings
/// are reported via the returned aux_missing list instead of
/// failing the doc.
pub fn build_doc_payload(
    chunk_set: &ChunkSet,
    extractions: &HashMap<String, ChunkExtraction>,
    embeddings: &HashMap<String, Vec<f32>>,
    shard_id: &str,
    cfg: &ApplyConfig,
) -> std::result::Result<(ApplyPayload, Vec<TextRow>), String> {
    let mut chunks: Vec<PayloadChunk> = Vec::new();
    let mut aux_missing: Vec<TextRow> = Vec::new();

    for parent in &chunk_set.chunks {
        let embedding = embeddings
            .get(&parent.chunk_id)
            .cloned()
            .ok_or_else(|| format!("missing_embedding:{}", parent.chunk_id))?;
        let extraction = extractions.get(&parent.chunk_id);
        let aug_keywords = extraction
            .filter(|ext| !ext.kw.is_empty())
            .map(|ext| ext.kw.join(", "));
        chunks.push(PayloadChunk {
            chunk_id: parent.chunk_id.clone(),
            ordinal: parent.ordinal,
            text: parent.text.clone(),
            embedding,
            pc: "parent".to_string(),
            parent_id: None,
            aug_kind: None,
            source_id: None,
            aug_keywords,
        });
        // #kw aux chunk (pipeline: id "{parent}#kw", text kw.join(" "),
        // metadata pc=aug / aug_kind=keywords / source_id=parent).
        if let Some(ext) = extraction {
            if !ext.kw.is_empty() {
                let aux_id = format!("{}#kw", parent.chunk_id);
                let aux_text = ext.kw.join(" ");
                match embeddings.get(&aux_id) {
                    Some(emb) => {
                        chunks.push(PayloadChunk {
                            chunk_id: aux_id,
                            ordinal: parent.ordinal,
                            text: aux_text,
                            embedding: emb.clone(),
                            pc: "aug".to_string(),
                            parent_id: None,
                            aug_kind: Some("keywords".to_string()),
                            source_id: Some(parent.chunk_id.clone()),
                            aug_keywords: None,
                        });
                    }
                    None => aux_missing.push(TextRow { id: aux_id, text: aux_text }),
                }
            }
        }
    }
    for child in &chunk_set.children {
        let embedding = embeddings
            .get(&child.chunk_id)
            .cloned()
            .ok_or_else(|| format!("missing_embedding:{}", child.chunk_id))?;
        let ordinal = chunk_set
            .chunks
            .iter()
            .find(|c| c.chunk_id == child.parent_id)
            .map(|c| c.ordinal)
            .unwrap_or(0);
        chunks.push(PayloadChunk {
            chunk_id: child.chunk_id.clone(),
            ordinal,
            text: child.text.clone(),
            embedding,
            pc: "child".to_string(),
            parent_id: Some(child.parent_id.clone()),
            aug_kind: None,
            source_id: None,
            aug_keywords: None,
        });
    }

    // Aggregate entities/relations per doc with chunk provenance.
    let mut entities: Vec<PayloadEntity> = Vec::new();
    let mut ent_index: HashMap<String, usize> = HashMap::new();
    let mut relations: Vec<PayloadRelation> = Vec::new();
    let mut rel_index: HashMap<(String, String, String), usize> = HashMap::new();
    for parent in &chunk_set.chunks {
        let Some(ext) = extractions.get(&parent.chunk_id) else { continue };
        for (name, kind) in &ext.e {
            let key = name.to_lowercase();
            match ent_index.get(&key) {
                Some(&i) => {
                    if entities[i].kind == "unknown" && !kind.is_empty() {
                        entities[i].kind = kind.clone();
                    }
                    if !entities[i].chunk_ids.contains(&parent.chunk_id) {
                        entities[i].chunk_ids.push(parent.chunk_id.clone());
                    }
                }
                None => {
                    ent_index.insert(key, entities.len());
                    entities.push(PayloadEntity {
                        name: name.clone(),
                        kind: if kind.is_empty() { "unknown".into() } else { kind.clone() },
                        chunk_ids: vec![parent.chunk_id.clone()],
                    });
                }
            }
        }
        for (from, predicate, to) in &ext.r {
            let key = (from.to_lowercase(), predicate.to_lowercase(), to.to_lowercase());
            match rel_index.get(&key) {
                Some(&i) => {
                    if !relations[i].chunk_ids.contains(&parent.chunk_id) {
                        relations[i].chunk_ids.push(parent.chunk_id.clone());
                    }
                }
                None => {
                    rel_index.insert(key, relations.len());
                    relations.push(PayloadRelation {
                        from: from.clone(),
                        to: to.clone(),
                        predicate: predicate.clone(),
                        chunk_ids: vec![parent.chunk_id.clone()],
                    });
                }
            }
        }
    }

    Ok((
        ApplyPayload {
            doc_id: chunk_set.doc_id.clone(),
            source_uri: chunk_set.source_uri.clone(),
            title: chunk_set.title.clone(),
            shard_id: shard_id.to_string(),
            route: "spot-vllm".to_string(),
            model: cfg.model.clone(),
            prompt_version: cfg.prompt_version.clone(),
            llm_pending: false,
            chunks,
            entities,
            relations,
        },
        aux_missing,
    ))
}

/// Chunk-first payload: the same chunk construction with an empty
/// extraction map (parents + children, no #kw aux, no graph),
/// stamped as a pending apply. Provenance fields carry the freeze
/// pins instead of extraction identity: model = the pinned embed
/// model, prompt_version = the chunker version that produced the
/// chunks — the server stores both in DocMeta, and the enrich
/// apply later overwrites them with the extraction identity.
pub fn build_chunk_first_payload(
    chunk_set: &ChunkSet,
    embeddings: &HashMap<String, Vec<f32>>,
    shard_id: &str,
    embed_model: &str,
    chunker_version: &str,
) -> std::result::Result<ApplyPayload, String> {
    let cfg = ApplyConfig::default();
    let (mut payload, aux_missing) =
        build_doc_payload(chunk_set, &HashMap::new(), embeddings, shard_id, &cfg)?;
    debug_assert!(aux_missing.is_empty(), "no extraction -> no aux");
    payload.route = "chunk-first".to_string();
    payload.model = embed_model.to_string();
    payload.prompt_version = chunker_version.to_string();
    payload.llm_pending = true;
    Ok(payload)
}

// ---------------------------------------------------------------------------
// Apply driver
// ---------------------------------------------------------------------------

/// Streaming embedding access: an id -> part index plus a small
/// part cache, instead of the whole shard's vectors in one map
/// (SC-00006: 1.77M children x 1024 dims ~= 7.3GB — OOM-killed
/// apply on the backend, 2026-12-05). Precedence matches the old
/// merge: flat files first (they win), then parts in sorted
/// order, first occurrence of an id wins.
struct EmbeddingIndex {
    parts: Vec<String>,
    index: HashMap<String, u32>,
    first_dim: Option<usize>,
    cache: Vec<(u32, HashMap<String, Vec<f32>>)>,
}

impl EmbeddingIndex {
    async fn build(store: &dyn PhasecStore, shard_id: &str) -> Result<Self> {
        let mut parts: Vec<String> = Vec::new();
        for file in ["embeddings.jsonl", "aux_embeddings.jsonl"] {
            let key = shard_key(shard_id, file);
            if store.exists(&key).await? {
                parts.push(key);
            }
        }
        for base in ["embeddings", "aux_embeddings"] {
            let part_prefix = shard_key(shard_id, &format!("{base}/"));
            let mut ps: Vec<String> = store
                .list(&part_prefix)
                .await?
                .into_iter()
                .filter(|k| k.ends_with(".jsonl"))
                .collect();
            ps.sort();
            parts.extend(ps);
        }
        let mut index: HashMap<String, u32> = HashMap::new();
        let mut first_dim: Option<usize> = None;
        for (pi, part) in parts.iter().enumerate() {
            let rows: Vec<EmbeddingRow> = read_jsonl(store, part).await?;
            for row in rows {
                if first_dim.is_none() {
                    first_dim = Some(row.embedding.len());
                }
                index.entry(row.id).or_insert(pi as u32);
            }
        }
        Ok(Self { parts, index, first_dim, cache: Vec::new() })
    }

    async fn part(
        &mut self,
        store: &dyn PhasecStore,
        pi: u32,
    ) -> Result<&HashMap<String, Vec<f32>>> {
        if let Some(pos) = self.cache.iter().position(|(p, _)| *p == pi) {
            let entry = self.cache.remove(pos);
            self.cache.push(entry);
            return Ok(&self.cache.last().unwrap().1);
        }
        let rows: Vec<EmbeddingRow> =
            read_jsonl(store, &self.parts[pi as usize]).await?;
        let map: HashMap<String, Vec<f32>> =
            rows.into_iter().map(|r| (r.id, r.embedding)).collect();
        self.cache.push((pi, map));
        if self.cache.len() > 4 {
            self.cache.remove(0);
        }
        Ok(&self.cache.last().unwrap().1)
    }

    /// Fetch exactly the requested ids (missing ids stay absent,
    /// so payload builders fail the doc as before).
    async fn fetch(
        &mut self,
        store: &dyn PhasecStore,
        ids: &[String],
    ) -> Result<HashMap<String, Vec<f32>>> {
        let mut by_part: HashMap<u32, Vec<String>> = HashMap::new();
        for id in ids {
            if let Some(&pi) = self.index.get(id) {
                by_part.entry(pi).or_default().push(id.clone());
            }
        }
        let mut out: HashMap<String, Vec<f32>> = HashMap::new();
        for (pi, want) in by_part {
            let part_map = self.part(store, pi).await?.clone();
            for id in want {
                if let Some(v) = part_map.get(&id) {
                    out.insert(id, v.clone());
                }
            }
        }
        Ok(out)
    }
}

/// Every embedding id a doc's payload may look up: parents,
/// children, and each parent's #kw aux id.
fn doc_embedding_ids(chunk_set: &ChunkSet) -> Vec<String> {
    let mut ids = Vec::with_capacity(
        chunk_set.chunks.len() * 2 + chunk_set.children.len());
    for parent in &chunk_set.chunks {
        ids.push(parent.chunk_id.clone());
        ids.push(format!("{}#kw", parent.chunk_id));
    }
    for child in &chunk_set.children {
        ids.push(child.chunk_id.clone());
    }
    ids
}

/// Stream chunk sets from chunks.jsonl directly off the store:
/// the whole-shard Vec<ChunkSet> (all chunk texts) is the other
/// half of apply's memory peak, and materializing the object
/// in /tmp leaked staging on killed applies (19G by
/// 2026-12-09, root disk full). Lines are consumed from the
/// S3 body stream; nothing touches local disk.
pub(crate) struct ChunkSetStream {
    lines: tokio::io::Lines<
        tokio::io::BufReader<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>,
    >,
}

impl ChunkSetStream {
    pub(crate) async fn open(store: &dyn PhasecStore, shard_id: &str) -> Result<Self> {
        use tokio::io::AsyncBufReadExt;
        let reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>> =
            match store.get_stream(&shard_key(shard_id, "chunks.jsonl")).await? {
                Some(r) => r,
                None => Box::pin(std::io::Cursor::new(Vec::new())),
            };
        Ok(Self {
            lines: tokio::io::BufReader::new(reader).lines(),
        })
    }

    pub(crate) async fn next(&mut self) -> Option<Result<ChunkSet>> {
        loop {
            match self.lines.next_line().await {
                Ok(Some(l)) if l.trim().is_empty() => continue,
                Ok(Some(l)) => {
                    return Some(
                        serde_json::from_str::<ChunkSet>(&l)
                            .map_err(anyhow::Error::from));
                }
                Ok(None) => return None,
                Err(e) => return Some(Err(e.into())),
            }
        }
    }
}

async fn post_payload(
    client: &reqwest::Client,
    server_url: &str,
    admin_token: Option<&str>,
    payload: &ApplyPayload,
) -> std::result::Result<String, String> {
    let url = format!("{}/api/v1/admin/phasec/apply-doc", server_url.trim_end_matches('/'));
    // Apply is idempotent by doc_id (Ready docs skip), so a
    // transient failure retries safely: prod restarts mid-apply
    // ledgered 216 http_502 rows on SC-00007 (2026-12-05) that a
    // backoff retry would have absorbed. The failure reason
    // carries the server's error message — a bare http_400 hid
    // which validation rejected those docs.
    let mut last_reason = String::new();
    let mut resp = None;
    for attempt in 0..4u32 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(
                [5, 15, 45][(attempt - 1) as usize],
            ))
            .await;
        }
        let mut req = client.post(&url).json(payload);
        if let Some(token) = admin_token {
            req = req.bearer_auth(token);
        }
        match req.send().await {
            Ok(r) => {
                let status = r.status();
                if status.is_success() {
                    resp = Some(r);
                    break;
                }
                let body = r.text().await.unwrap_or_default();
                let msg = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| {
                        v.get("error")
                            .and_then(|e| e.as_str())
                            .map(|s| s.to_string())
                    })
                    .unwrap_or_else(|| body.chars().take(220).collect());
                last_reason = format!("http_{}: {}", status.as_u16(), msg.trim());
                if !matches!(status.as_u16(), 409 | 429 | 502 | 503 | 504) {
                    break;
                }
            }
            Err(e) => {
                last_reason = format!("http_transport:{e}");
            }
        }
    }
    let resp = match resp {
        Some(r) => r,
        None => return Err(last_reason),
    };
    let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    // Server contract: {doc_id, skipped: bool, enriched: bool,
    // chunks_stored, ...}. Enriched = a chunk-first doc whose
    // graph landed on this apply (stored, not skipped).
    let skipped = body.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false);
    let enriched = body.get("enriched").and_then(|v| v.as_bool()).unwrap_or(false);
    Ok(if skipped {
        "skipped".into()
    } else if enriched {
        "enriched".into()
    } else {
        "stored".into()
    })
}

pub async fn apply_shard(
    store: &dyn PhasecStore,
    manifest: &mut ShardManifest,
    cfg: &ApplyConfig,
) -> Result<ApplyOutcome> {
    let shard_id = manifest.shard_id.clone();
    let records = load_records(store, &shard_id).await?;
    let dedupe: Vec<DedupeRow> = read_jsonl(store, &shard_key(&shard_id, "dedupe.jsonl")).await?;
    let (outputs, out_dups) = load_outputs(store, &shard_id, "outputs").await?;
    let (fallback_outputs, fb_dups) = load_outputs(store, &shard_id, "fallback_outputs").await?;
    let mut embeddings = EmbeddingIndex::build(store, &shard_id).await?;
    let mut applied: Vec<AppliedRow> =
        read_jsonl(store, &shard_key(&shard_id, "applied_docs.jsonl")).await?;
    let applied_docs: HashSet<String> = applied.iter().map(|r| r.doc_id.clone()).collect();
    let mut failed: Vec<FailedRow> =
        read_jsonl(store, &shard_key(&shard_id, "failed.jsonl")).await?;

    let fallback_round = manifest.count("fallback_round") as usize;
    let resolutions = compute_record_resolutions(
        &records,
        &outputs,
        &fallback_outputs,
        fallback_round,
        cfg.max_fallback_rounds,
    );
    let res_by_rid: HashMap<&str, &RecordResolution> =
        resolutions.iter().map(|r| (r.rid.as_str(), r)).collect();

    let mut counts = ApplyCounts {
        records_executed: records.len() as u64,
        outputs_duplicates: out_dups + fb_dups,
        ..Default::default()
    };
    for res in &resolutions {
        match res.status {
            RecordStatus::Stored => counts.records_stored += 1,
            RecordStatus::FallbackResolved => counts.records_fallback_resolved += 1,
            RecordStatus::Failed => counts.records_failed += 1,
            RecordStatus::PendingFallback => counts.records_pending_fallback += 1,
        }
    }

    // Write the pending fallback work file; advance the round when
    // a new attempt was written.
    let pending_fb = pending_fallback_records(&records, &resolutions, fallback_round, &fallback_outputs);
    let wrote_new_attempt = resolutions.iter().any(|r| r.write_next_attempt);
    if !pending_fb.is_empty() {
        write_jsonl(store, &shard_key(&shard_id, "fallback_records.jsonl"), &pending_fb).await?;
        counts.fallback_records_written = pending_fb.len() as u64;
        if wrote_new_attempt {
            manifest.set_count("fallback_round", (fallback_round + 1) as u64);
        }
        manifest.set_stage("fallback", "running");
    } else if counts.records_pending_fallback == 0 {
        manifest.set_stage("fallback", "done");
    }

    // Per-doc extraction assembly: canonical records of the doc plus
    // dup copies inheriting their canonical's extraction positionally.
    let mut doc_extractions: HashMap<String, HashMap<String, ChunkExtraction>> = HashMap::new();
    let mut doc_blockers: HashMap<String, String> = HashMap::new(); // doc -> reason (failed/pending)
    for (record, res) in records.iter().zip(resolutions.iter()) {
        match res.status {
            RecordStatus::Stored | RecordStatus::FallbackResolved => {
                let entry = doc_extractions.entry(record.doc_id.clone()).or_default();
                for (cid, ext) in &res.extractions {
                    entry.insert(cid.clone(), ext.clone());
                }
            }
            RecordStatus::Failed => {
                doc_blockers.insert(
                    record.doc_id.clone(),
                    format!("record_failed:{}:{}", record.rid, res.failure_reasons.join("; ")),
                );
            }
            RecordStatus::PendingFallback => {
                doc_blockers
                    .entry(record.doc_id.clone())
                    .or_insert_with(|| format!("fallback_pending:{}", record.rid));
            }
        }
    }
    let record_by_rid: HashMap<&str, &Record> =
        records.iter().map(|r| (r.rid.as_str(), r)).collect();
    for dup in &dedupe {
        let Some(canonical) = record_by_rid.get(dup.canonical_rid.as_str()) else { continue };
        let Some(res) = res_by_rid.get(dup.canonical_rid.as_str()) else { continue };
        match res.status {
            RecordStatus::Stored | RecordStatus::FallbackResolved => {
                let entry = doc_extractions.entry(dup.doc_id.clone()).or_default();
                for (pos, dup_cid) in dup.chunk_ids.iter().enumerate() {
                    if let Some(canon_cid) = canonical.chunk_ids.get(pos) {
                        if let Some(ext) = res.extractions.get(canon_cid) {
                            entry.insert(dup_cid.clone(), ext.clone());
                        }
                    }
                }
            }
            RecordStatus::Failed => {
                doc_blockers.insert(
                    dup.doc_id.clone(),
                    format!("record_failed:{} (dup of {})", dup.dup_rid, dup.canonical_rid),
                );
            }
            RecordStatus::PendingFallback => {
                doc_blockers
                    .entry(dup.doc_id.clone())
                    .or_insert_with(|| format!("fallback_pending:{}", dup.canonical_rid));
            }
        }
    }

    // Build and apply payloads for unblocked, unapplied docs.
    let client = reqwest::Client::new();
    let mut new_payloads: Vec<ApplyPayload> = Vec::new();
    let mut aux_needed: Vec<TextRow> = Vec::new();
    let mut newly_failed_docs: HashSet<String> = HashSet::new();
    let mut chunk_stream = ChunkSetStream::open(store, &shard_id).await?;
    while let Some(chunk_set) = chunk_stream.next().await {
        let chunk_set = chunk_set?;
        let chunk_set = &chunk_set;
        if chunk_set.ocr_needed || chunk_set.chunks.is_empty() {
            // Zero-parent chunk sets are OCR-pending by
            // substance even when a pre-fix pass left
            // ocr_needed unset; posting one 400s.
            counts.docs_ocr_pending += 1;
            continue;
        }
        if applied_docs.contains(&chunk_set.doc_id) {
            continue;
        }
        if let Some(reason) = doc_blockers.get(&chunk_set.doc_id) {
            if reason.starts_with("record_failed:") {
                newly_failed_docs.insert(chunk_set.doc_id.clone());
                failed.push(FailedRow {
                    doc_id: Some(chunk_set.doc_id.clone()),
                    record_id: None,
                    stage: "apply".into(),
                    reason: reason.clone(),
                });
            }
            continue; // fallback_pending docs wait for the next round
        }
        let extractions = doc_extractions.get(&chunk_set.doc_id).cloned().unwrap_or_default();
        let doc_embeddings = embeddings
            .fetch(store, &doc_embedding_ids(chunk_set))
            .await?;
        match build_doc_payload(chunk_set, &extractions, &doc_embeddings, &shard_id, cfg) {
            Err(reason) => {
                newly_failed_docs.insert(chunk_set.doc_id.clone());
                failed.push(FailedRow {
                    doc_id: Some(chunk_set.doc_id.clone()),
                    record_id: None,
                    stage: "apply".into(),
                    reason,
                });
            }
            Ok((payload, aux_missing)) => {
                if !aux_missing.is_empty() {
                    aux_needed.extend(aux_missing);
                    continue; // waits for the aux embed pass
                }
                match &cfg.server_url {
                    None => {
                        new_payloads.push(payload);
                        applied.push(AppliedRow {
                            doc_id: chunk_set.doc_id.clone(),
                            status: "stored".into(),
                        });
                    }
                    Some(url) => {
                        match post_payload(&client, url, cfg.admin_token.as_deref(), &payload)
                            .await
                        {
                            Ok(status) => {
                                applied.push(AppliedRow {
                                    doc_id: chunk_set.doc_id.clone(),
                                    status,
                                });
                            }
                            Err(reason) => {
                                newly_failed_docs.insert(chunk_set.doc_id.clone());
                                failed.push(FailedRow {
                                    doc_id: Some(chunk_set.doc_id.clone()),
                                    record_id: None,
                                    stage: "apply".into(),
                                    reason,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    if !aux_needed.is_empty() {
        write_jsonl(store, &shard_key(&shard_id, "aux_texts.jsonl"), &aux_needed).await?;
        counts.aux_pending = aux_needed.len() as u64;
    }

    // Persist ledgers. Failed rows for docs that are now applied
    // (e.g. an HTTP retry that succeeded) are dropped; duplicate
    // failure rows are deduped.
    let applied_now: HashSet<String> = applied.iter().map(|r| r.doc_id.clone()).collect();
    let mut seen_failures: HashSet<(Option<String>, Option<String>, String)> = HashSet::new();
    failed.retain(|row| {
        if let Some(doc_id) = &row.doc_id {
            if applied_now.contains(doc_id) {
                return false;
            }
        }
        seen_failures.insert((row.doc_id.clone(), row.record_id.clone(), row.reason.clone()))
    });
    write_jsonl(store, &shard_key(&shard_id, "failed.jsonl"), &failed).await?;
    write_jsonl(store, &shard_key(&shard_id, "applied_docs.jsonl"), &applied).await?;
    if cfg.server_url.is_none() && !new_payloads.is_empty() {
        let mut payloads: Vec<ApplyPayload> =
            read_jsonl(store, &shard_key(&shard_id, "payloads.jsonl")).await?;
        payloads.extend(new_payloads);
        write_jsonl(store, &shard_key(&shard_id, "payloads.jsonl"), &payloads).await?;
    }

    counts.docs_stored = applied.iter().filter(|r| r.status == "stored").count() as u64;
    counts.docs_skipped = applied.iter().filter(|r| r.status == "skipped").count() as u64;
    counts.docs_enriched = applied.iter().filter(|r| r.status == "enriched").count() as u64;
    counts.docs_failed = failed
        .iter()
        .filter_map(|r| r.doc_id.clone())
        .collect::<HashSet<_>>()
        .len() as u64;
    let _ = newly_failed_docs;

    let report = serde_json::to_vec_pretty(&counts)?;
    store.put(&shard_key(&shard_id, "apply_report.json"), report).await?;

    manifest.set_count("records_executed", counts.records_executed);
    manifest.set_count("records_stored", counts.records_stored);
    manifest.set_count("records_fallback_resolved", counts.records_fallback_resolved);
    manifest.set_count("records_failed", counts.records_failed);
    manifest.set_count("records_pending_fallback", counts.records_pending_fallback);
    manifest.set_count("docs_stored", counts.docs_stored);
    manifest.set_count("docs_skipped", counts.docs_skipped);
    manifest.set_count("docs_enriched", counts.docs_enriched);
    manifest.set_count("docs_failed", counts.docs_failed);
    manifest.set_count("aux_pending", counts.aux_pending);

    let outcome = if counts.records_pending_fallback > 0 {
        manifest.set_stage("apply", "running");
        ApplyOutcome::NeedsFallback { records: pending_fb.len(), counts }
    } else if counts.aux_pending > 0 {
        manifest.set_stage("apply", "running");
        ApplyOutcome::NeedsAuxEmbed { aux_texts: aux_needed.len(), counts }
    } else {
        manifest.set_stage("apply", "done");
        ApplyOutcome::Applied(counts)
    };
    save_manifest(store, manifest).await?;
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Chunk-first apply driver (chunk/embed-first mode)
// ---------------------------------------------------------------------------

/// Chunk-first apply: chunk_sets + embeddings -> pending payloads
/// -> server (or payloads_chunk_first.jsonl in file mode). No
/// extraction resolution: records/outputs/fallback are never read.
///
/// Ledgers are chunk-first-specific (`applied_chunk_first.jsonl`,
/// `failed_chunk_first.jsonl`) so the later full apply still sees
/// every doc as unapplied and enriches it server-side. A doc is
/// terminal for chunk-first when stored or server-skipped (already
/// Ready); missing embeddings fail the doc into the chunk-first
/// failed ledger and a re-run after the embed stage completes
/// retries it (stale failure rows for now-applied docs drop out).
pub async fn apply_shard_chunk_first(
    store: &dyn PhasecStore,
    manifest: &mut ShardManifest,
    cfg: &ApplyConfig,
) -> Result<ApplyOutcome> {
    let shard_id = manifest.shard_id.clone();
    let mut embeddings = EmbeddingIndex::build(store, &shard_id).await?;
    let mut applied: Vec<AppliedRow> =
        read_jsonl(store, &shard_key(&shard_id, "applied_chunk_first.jsonl")).await?;
    let applied_docs: HashSet<String> = applied.iter().map(|r| r.doc_id.clone()).collect();
    let mut failed: Vec<FailedRow> =
        read_jsonl(store, &shard_key(&shard_id, "failed_chunk_first.jsonl")).await?;

    // Freeze pins: the payload provenance must name the exact
    // embed model + chunker that produced these artifacts.
    let embed_model = if manifest.embed_model.is_empty() {
        crate::contracts::EMBED_MODEL.to_string()
    } else {
        manifest.embed_model.clone()
    };
    let expected_dim = if manifest.embed_dim == 0 {
        crate::contracts::EMBED_DIM
    } else {
        manifest.embed_dim
    };
    // Wrong-model vectors must never reach the store: the first
    // embedding seen pins the shard's dimension.
    if let Some(dim) = embeddings.first_dim {
        if dim != expected_dim {
            anyhow::bail!(
                "embeddings have {dim} dims, expected {expected_dim} \
                 (manifest embed pin {embed_model}) — refusing chunk-first apply"
            );
        }
    }

    let client = reqwest::Client::new();
    let mut counts = ApplyCounts::default();
    let mut new_payloads: Vec<ApplyPayload> = Vec::new();
    let mut chunk_stream = ChunkSetStream::open(store, &shard_id).await?;
    while let Some(chunk_set) = chunk_stream.next().await {
        let chunk_set = chunk_set?;
        let chunk_set = &chunk_set;
        if chunk_set.ocr_needed {
            counts.docs_ocr_pending += 1;
            continue;
        }
        if chunk_set.chunks.is_empty() {
            // Zero-parent chunk set with ocr_needed unset (a
            // pre-fix second pass stamped some): posting it
            // would 400 "chunks must not be empty" and ledger
            // the doc failed. It is OCR-pending by substance.
            counts.docs_ocr_pending += 1;
            continue;
        }
        if applied_docs.contains(&chunk_set.doc_id) {
            continue;
        }
        let chunker_version = if !chunk_set.chunker_version.is_empty() {
            chunk_set.chunker_version.clone()
        } else if !manifest.chunker_version.is_empty() {
            manifest.chunker_version.clone()
        } else {
            crate::contracts::CHUNKER_VERSION.to_string()
        };
        let doc_embeddings = embeddings
            .fetch(store, &doc_embedding_ids(chunk_set))
            .await?;
        match build_chunk_first_payload(
            chunk_set,
            &doc_embeddings,
            &shard_id,
            &embed_model,
            &chunker_version,
        ) {
            Err(reason) => {
                failed.push(FailedRow {
                    doc_id: Some(chunk_set.doc_id.clone()),
                    record_id: None,
                    stage: "apply_chunk_first".into(),
                    reason,
                });
            }
            Ok(payload) => {
                let n_chunks = payload.chunks.len() as u64;
                match &cfg.server_url {
                    None => {
                        new_payloads.push(payload);
                        applied.push(AppliedRow {
                            doc_id: chunk_set.doc_id.clone(),
                            status: "stored".into(),
                        });
                        counts.chunks_applied += n_chunks;
                    }
                    Some(url) => {
                        match post_payload(&client, url, cfg.admin_token.as_deref(), &payload)
                            .await
                        {
                            Ok(status) => {
                                if status != "skipped" {
                                    counts.chunks_applied += n_chunks;
                                }
                                applied.push(AppliedRow {
                                    doc_id: chunk_set.doc_id.clone(),
                                    status,
                                });
                            }
                            Err(reason) => {
                                failed.push(FailedRow {
                                    doc_id: Some(chunk_set.doc_id.clone()),
                                    record_id: None,
                                    stage: "apply_chunk_first".into(),
                                    reason,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // Persist ledgers; failure rows for docs now applied drop out,
    // duplicates dedupe (same discipline as the full apply).
    let applied_now: HashSet<String> = applied.iter().map(|r| r.doc_id.clone()).collect();
    let mut seen_failures: HashSet<(Option<String>, Option<String>, String)> = HashSet::new();
    failed.retain(|row| {
        if let Some(doc_id) = &row.doc_id {
            if applied_now.contains(doc_id) {
                return false;
            }
        }
        seen_failures.insert((row.doc_id.clone(), row.record_id.clone(), row.reason.clone()))
    });
    write_jsonl(store, &shard_key(&shard_id, "failed_chunk_first.jsonl"), &failed).await?;
    write_jsonl(store, &shard_key(&shard_id, "applied_chunk_first.jsonl"), &applied).await?;
    if cfg.server_url.is_none() && !new_payloads.is_empty() {
        let mut payloads: Vec<ApplyPayload> =
            read_jsonl(store, &shard_key(&shard_id, "payloads_chunk_first.jsonl")).await?;
        payloads.extend(new_payloads);
        write_jsonl(store, &shard_key(&shard_id, "payloads_chunk_first.jsonl"), &payloads).await?;
    }

    counts.docs_stored = applied.iter().filter(|r| r.status == "stored").count() as u64;
    counts.docs_skipped = applied.iter().filter(|r| r.status == "skipped").count() as u64;
    counts.docs_enriched = applied.iter().filter(|r| r.status == "enriched").count() as u64;
    counts.docs_failed = failed
        .iter()
        .filter_map(|r| r.doc_id.clone())
        .collect::<HashSet<_>>()
        .len() as u64;

    let report = serde_json::json!({
        "shard_id": shard_id,
        "mode": "chunk_first",
        "embed_model": embed_model,
        "embed_dim": expected_dim,
        "counts": counts,
    });
    store
        .put(
            &shard_key(&shard_id, "chunk_first_report.json"),
            serde_json::to_vec_pretty(&report)?,
        )
        .await?;

    manifest.set_count("cf_docs_stored", counts.docs_stored);
    manifest.set_count("cf_docs_skipped", counts.docs_skipped);
    manifest.set_count("cf_docs_failed", counts.docs_failed);
    manifest.set_count("cf_docs_ocr_pending", counts.docs_ocr_pending);
    manifest.set_count("cf_chunks_applied", counts.chunks_applied);
    // The chunk-first stage is done when every non-OCR doc is
    // terminal (stored/skipped/failed); OCR-pending docs re-enter
    // through the OCR second pass + a chunk-first re-run.
    manifest.set_stage("apply_chunk_first", "done");
    save_manifest(store, manifest).await?;
    Ok(ApplyOutcome::Applied(counts))
}
