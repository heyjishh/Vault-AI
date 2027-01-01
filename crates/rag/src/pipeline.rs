//! `RagAnything` — the document pipeline, mirroring `raganything.RAGAnything`.
//!
//! `process_document_complete` follows RAG-Anything's staged workflow:
//! 1. parse → typed content blocks (text / image / table / equation)
//! 2. separate text from multimodal content (with page provenance)
//! 3. insert text: chunk → embed → vector upsert → LLM graph extraction
//! 4. modal processors describe each multimodal block (with extracted
//!    context) and index the descriptions as entities + chunks
//! 5. document status tracking (pending → processing → ready / failed)

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use legal_rag_common::Result;
use legal_rag_ingest::Chunker;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::config::RagAnythingConfig;
use crate::content::separate_content;
use crate::context::ContextExtractor;
use crate::embeddings::Embeddings;
use crate::graph::{extract_graph_elements, Entity, GraphStore, Relation};
use crate::llm::LlmClient;
use crate::parser::get_parser;
use crate::processors::{
    EquationModalProcessor, GenericModalProcessor, ImageModalProcessor, ModalProcessor,
    TableModalProcessor,
};
use crate::vector_store::{ChunkRecord, VectorStore};

/// One chunk of a document extracted without indexing (confidential vault).
#[derive(Debug, Clone)]
pub struct ExtractedChunk {
    pub text: String,
    pub vector: Vec<f32>,
}

/// Processing state of one document, like LightRAG's `DocStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocStatus {
    Pending,
    Processing,
    Ready,
    Failed,
}

/// Status record kept per document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocStatusRecord {
    pub doc_id: String,
    pub file_name: String,
    pub status: DocStatus,
    pub error: Option<String>,
    pub chunks: usize,
    pub modal_items: usize,
    pub updated_at: DateTime<Utc>,
}

/// Legal-validity metadata for a document: where it applies and when it
/// is in force. All fields optional — an unset field means "unknown",
/// and unknown never excludes a document from retrieval (only explicit
/// metadata filters). Dates are ISO `YYYY-MM-DD` strings, compared
/// lexicographically. `effective_to` is the first day the document is
/// NO longer in force.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DocMeta {
    /// Jurisdiction code, e.g. "IN", "IN-DL", "US-CA".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jurisdiction: Option<String>,
    /// First day in force (inclusive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_from: Option<String>,
    /// First day no longer in force (exclusive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_to: Option<String>,
    /// What replaced this document (title / citation note), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// Deciding forum, as a variant name ("HighCourt", "Aar", …) —
    /// ingest inference from title + judgment header, or an explicit
    /// upload override. Empty for legacy documents (title inference at
    /// Ask time is the fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forum: Option<String>,
    /// State code (two letters, e.g. "MH") for state forums.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Decision date, YYYY-MM-DD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_on: Option<String>,
    /// For AAR / AAAR rulings: the applicant the ruling binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applicant: Option<String>,
    /// Phase C provenance: the off-box shard that prepared this
    /// document (chunking / embedding / extraction ran there; the
    /// server only applied the result). `None` for pilot-ingested
    /// documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingest_shard: Option<String>,
    /// Phase C provenance: the extraction model that produced this
    /// document's entities/relations and augmentation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction_model: Option<String>,
    /// Phase C provenance: the extraction/augmentation prompt
    /// version the shard ran, so a later prompt change can find the
    /// documents prepared under an older prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_version: Option<String>,
    /// Chunk-first apply marker (chunk/embed-first mode): chunks +
    /// embeddings are stored and retrievable, but LLM extraction
    /// (entities/relations/#kw augmentation) has not run yet. A
    /// later full apply of the same doc_id enriches the document
    /// and clears this flag. `false` for pilot-ingested and fully
    /// extracted documents.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub llm_pending: bool,
}

impl DocMeta {
    /// Is this document eligible under an as-of date and/or jurisdiction
    /// filter? A document is excluded only when its own metadata
    /// contradicts the filter: not yet in force, no longer in force, or
    /// a different (explicit) jurisdiction.
    pub fn eligible(&self, as_of: Option<&str>, jurisdiction: Option<&str>) -> bool {
        if let Some(day) = as_of {
            if let Some(from) = &self.effective_from {
                if day < from.as_str() {
                    return false;
                }
            }
            if let Some(to) = &self.effective_to {
                if day >= to.as_str() {
                    return false;
                }
            }
        }
        if let Some(want) = jurisdiction {
            if let Some(have) = &self.jurisdiction {
                if !have.eq_ignore_ascii_case(want) {
                    return false;
                }
            }
        }
        true
    }

    /// Human-readable staleness note for citations, when the document is
    /// known to have been replaced.
    pub fn stale_note(&self) -> Option<String> {
        self.superseded_by
            .as_ref()
            .map(|s| format!("Superseded by {s}"))
    }
}

/// Stored metadata for an indexed document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentInfo {
    pub id: String,
    pub title: String,
    pub source_uri: String,
    pub chars: usize,
    pub chunks: usize,
    pub chunk_ids: Vec<String>,
    pub ingested_at: DateTime<Utc>,
    /// Jurisdiction / in-force metadata (empty for legacy documents).
    #[serde(default)]
    pub meta: DocMeta,
    /// The user who uploaded this document, stamped by the upload
    /// route after ingest (the pipeline itself is user-agnostic).
    /// `None` for legacy/system documents — the admin user-data purge
    /// (Piece 6) only ever removes documents with a recorded owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_by: Option<String>,
}

impl DocumentInfo {
    /// Corpus documents (S3 batch ingest) power retrieval and
    /// citations but are not user Vault documents: they must never
    /// appear in Vault listings, searches, or management views.
    /// Provenance marker: their `source_uri` is the full
    /// `s3://bucket/key` of the source object, while user uploads
    /// carry the file name (see the construction site).
    pub fn is_corpus(&self) -> bool {
        self.source_uri.starts_with("s3://")
    }
}

/// Prepare PDF bytes for the pipeline: a password-protected PDF is
/// decrypted in memory (see `legal_rag_ingest::pdf_password`); anything
/// else passes through untouched. Non-PDF inputs ignore the password.
/// An encrypted PDF without a password fails here, before extraction.
fn prepared_pdf_bytes(
    file_name: &str,
    bytes: &[u8],
    file_password: Option<&str>,
) -> Result<Vec<u8>> {
    if !file_name.to_lowercase().ends_with(".pdf") {
        return Ok(bytes.to_vec());
    }
    if legal_rag_ingest::pdf_password::is_encrypted_pdf(bytes) {
        let pw = file_password.ok_or_else(|| {
            legal_rag_common::Error::BadRequest(
                legal_rag_ingest::pdf_password::PROTECTED_NO_PASSWORD_MSG.to_string(),
            )
        })?;
        legal_rag_ingest::pdf_password::decrypt_pdf(bytes, pw)
    } else {
        Ok(bytes.to_vec())
    }
}

/// Report for one `process_document_complete` run.
#[derive(Debug, Clone)]
pub struct ProcessReport {
    pub doc_id: String,
    pub chunks: usize,
    pub modal_processed: usize,
    pub entities: usize,
    pub relations: usize,
    /// Citator treatment edges detected in this document's text.
    pub treatments: usize,
    /// Citator V2 edges detected in this document's full text.
    pub v2_treatments: usize,
}

/// One chunk of a Phase C prepared document: text + embedding were
/// computed off-box (Spot shard); the server stores them verbatim.
/// `pc` is `"parent"` | `"child"` | `"aug"`, mirroring the pilot
/// ingest metadata conventions: a parent that has children becomes
/// a context-only unit (`pc=parent`), an unsplit parent stays
/// searchable (no `pc` key), children carry `parent_id`, and aux
/// units carry `aug_kind` + `source_id`.
#[derive(Debug, Clone)]
pub struct PreparedChunk {
    pub chunk_id: String,
    pub ordinal: usize,
    pub text: String,
    pub embedding: Vec<f32>,
    pub pc: String,
    /// Child chunks only: the parent chunk id.
    pub parent_id: Option<String>,
    /// Aux units only: `"question"` | `"keywords"`.
    pub aug_kind: Option<String>,
    /// Aux units only: the parent chunk id this unit maps back to.
    pub source_id: Option<String>,
    /// Parents only: the augmentation keyword stamp
    /// (`aug_keywords` metadata), when the shard produced one.
    pub aug_keywords: Option<String>,
}

/// One extracted entity of a Phase C prepared document. The merged
/// off-box extraction carries no descriptions (the graph merge
/// keeps the longer description, so pilot-ingested descriptions
/// survive).
#[derive(Debug, Clone)]
pub struct PreparedEntity {
    pub name: String,
    /// Empty becomes `"unknown"`, like the live extraction mapping.
    pub kind: String,
    /// Parent chunk ids this entity was extracted from.
    pub chunk_ids: Vec<String>,
}

/// One extracted relation of a Phase C prepared document. The
/// predicate is stored as the relation description (lossless: the
/// live path's descriptions are free-text predicates of the same
/// shape).
#[derive(Debug, Clone)]
pub struct PreparedRelation {
    pub from: String,
    pub to: String,
    pub predicate: String,
    /// Parent chunk ids this relation was extracted from.
    pub chunk_ids: Vec<String>,
}

/// A fully-prepared corpus document for
/// [`RagAnything::apply_prepared_document`]: chunking, embeddings
/// and LLM extraction already happened off-box; applying stores it
/// exactly as the pilot ingest path would, minus LLM calls.
#[derive(Debug, Clone)]
pub struct PreparedDocument {
    /// Content-derived id: `"doc-"` + 12 hex chars, like
    /// `content_doc_id`.
    pub doc_id: String,
    /// Corpus provenance: the `s3://bucket/key` source object.
    pub source_uri: String,
    pub title: String,
    /// The shard that prepared the document (stored as
    /// `DocMeta::ingest_shard`).
    pub shard_id: String,
    /// The extraction route the shard ran (recorded in logs; the
    /// registry keeps shard/model/prompt-version provenance).
    pub route: String,
    /// The extraction model (stored as
    /// `DocMeta::extraction_model`).
    pub model: String,
    /// The prompt version (stored as `DocMeta::prompt_version`).
    pub prompt_version: String,
    /// Chunk-first apply (chunk/embed-first mode, JISHAN
    /// 2026-12-03): chunks + embeddings only, LLM extraction still
    /// pending. A pending document is stored Ready (retrievable
    /// immediately) with `DocMeta::llm_pending` set; a later
    /// non-pending apply of the same doc_id enriches it (chunks
    /// replaced idempotently, graph merged) instead of skipping.
    /// Pending payloads must carry no graph and no aug chunks —
    /// those arrive with the LLM stage.
    pub llm_pending: bool,
    pub chunks: Vec<PreparedChunk>,
    pub entities: Vec<PreparedEntity>,
    pub relations: Vec<PreparedRelation>,
}

/// Report for one [`RagAnything::apply_prepared_document`] call.
#[derive(Debug, Clone)]
pub struct PreparedApplyReport {
    pub doc_id: String,
    /// True when the document was already Ready and nothing was
    /// stored (idempotent re-apply).
    pub skipped: bool,
    /// True when this apply enriched a chunk-first (llm_pending)
    /// document: chunks replaced, graph merged, pending cleared.
    pub enriched: bool,
    /// Vector records stored (parents + children + aux + hyperedge
    /// units); 0 when skipped.
    pub chunks_stored: usize,
    /// Entities upserted; 0 when skipped.
    pub entities: usize,
    /// Relations upserted; 0 when skipped.
    pub relations: usize,
}

/// A validated prepared document, ready to store. Built by
/// `plan_prepared` without touching any store.
struct PreparedPlan {
    parent_records: Vec<ChunkRecord>,
    child_records: Vec<ChunkRecord>,
    aux_records: Vec<ChunkRecord>,
    entities: Vec<Entity>,
    relations: Vec<Relation>,
    parent_ordinals: Vec<usize>,
    parent_ids: Vec<String>,
    chars: usize,
    inferred_meta: crate::citator_v2::InferredMeta,
    doc_meta: DocMeta,
}

/// RAII release of a Phase C in-flight marker.
struct PhasecInflightGuard<'a> {
    rag: &'a RagAnything,
    doc_id: String,
}

impl Drop for PhasecInflightGuard<'_> {
    fn drop(&mut self) {
        self.rag
            .phasec_inflight
            .write()
            .expect("lock poisoned")
            .remove(&self.doc_id);
    }
}

/// The status record's file reference for a corpus document: the
/// source object's file name (the pilot batch path records the S3
/// key the same way).
fn phasec_file_ref(source_uri: &str) -> String {
    source_uri.rsplit('/').next().unwrap_or(source_uri).to_string()
}

/// The RAG-Anything pipeline orchestrator.
pub struct RagAnything {
    config: RagAnythingConfig,
    embeddings: Arc<dyn Embeddings>,
    store: Arc<dyn VectorStore>,
    graph: Arc<dyn GraphStore>,
    llm: Arc<dyn LlmClient>,
    processors: HashMap<String, Arc<dyn ModalProcessor>>,
    chunker: Chunker,
    doc_status: RwLock<HashMap<String, DocStatusRecord>>,
    documents: RwLock<HashMap<String, DocumentInfo>>,
    /// Citator treatment edges (shared with the query service).
    treatments: Arc<crate::citator::TreatmentStore>,
    /// Citator V2 edges from full-text ingest detection (shared with
    /// the query service). Separate from V1's store by design.
    v2_treatments: Arc<crate::citator_v2::V2EdgeStore>,
    /// Optional chunk-manifest hook (installed by the server when a
    /// system DB is configured). Best-effort only: a missing hook
    /// means nothing happens, and a failing hook can never fail a
    /// chunk — see [`Self::emit_manifest`].
    manifest_hook: RwLock<Option<crate::manifest::ManifestHook>>,
    /// Bedrock Batch driver for ingest augment+graph (gpt-oss is
    /// batch-only; the live LLM stays the query-time provider).
    /// Installed by the server when a batch role + S3 are
    /// configured; `None` keeps the live LLM ingest path. A failed
    /// batch run falls back to the live path per document.
    batch: RwLock<Option<Arc<crate::bedrock_batch::BatchClient>>>,
    /// Phase C applies currently in flight, by doc id. Two applies
    /// of the same document must never interleave (the second would
    /// observe the first's partial state); a concurrent duplicate
    /// is refused with Conflict and the caller retries into the
    /// Ready-skip path. Applies of different documents run freely.
    phasec_inflight: RwLock<std::collections::HashSet<String>>,
}

impl RagAnything {
    pub fn new(
        config: RagAnythingConfig,
        embeddings: Arc<dyn Embeddings>,
        store: Arc<dyn VectorStore>,
        graph: Arc<dyn GraphStore>,
        llm: Arc<dyn LlmClient>,
        chunk_size: usize,
        chunk_overlap: usize,
    ) -> Self {
        let context_extractor = ContextExtractor::new(&config);
        let mut processors: HashMap<String, Arc<dyn ModalProcessor>> = HashMap::new();
        if config.enable_image_processing {
            processors.insert(
                "image".into(),
                Arc::new(ImageModalProcessor::new(
                    llm.clone(),
                    ContextExtractor::new(&config),
                )),
            );
        }
        if config.enable_table_processing {
            processors.insert(
                "table".into(),
                Arc::new(TableModalProcessor::new(
                    llm.clone(),
                    ContextExtractor::new(&config),
                )),
            );
        }
        if config.enable_equation_processing {
            processors.insert(
                "equation".into(),
                Arc::new(EquationModalProcessor::new(
                    llm.clone(),
                    ContextExtractor::new(&config),
                )),
            );
        }
        // Generic fallback is always registered, like RAG-Anything.
        processors.insert(
            "generic".into(),
            Arc::new(GenericModalProcessor::new(llm.clone(), context_extractor)),
        );
        Self {
            config,
            embeddings,
            store,
            graph,
            llm,
            processors,
            chunker: Chunker::new(chunk_size, chunk_overlap),
            doc_status: RwLock::new(HashMap::new()),
            documents: RwLock::new(HashMap::new()),
            treatments: Arc::new(crate::citator::TreatmentStore::new()),
            v2_treatments: Arc::new(crate::citator_v2::V2EdgeStore::new()),
            manifest_hook: RwLock::new(None),
            batch: RwLock::new(None),
            phasec_inflight: RwLock::new(std::collections::HashSet::new()),
        }
    }

    /// Install the chunk-manifest hook. The hook is called once per
    /// text chunk as it moves pending -> processing -> done/failed.
    /// It must be infallible and non-blocking (enqueue only); the
    /// pipeline also guards the call so a panicking hook is logged
    /// and swallowed, never propagated into chunking.
    pub fn set_manifest_hook(&self, hook: crate::manifest::ManifestHook) {
        *self.manifest_hook.write().expect("lock poisoned") = Some(hook);
    }

    /// Install the Bedrock Batch ingest driver. With it set (and
    /// LEGAL_RAG_BATCH_INGEST not "0"), document ingest sends its
    /// augment + graph-extraction calls as one batch job instead of
    /// live LLM calls.
    pub fn set_batch_client(&self, client: crate::bedrock_batch::BatchClient) {
        *self.batch.write().expect("lock poisoned") = Some(Arc::new(client));
    }

    fn batch_client(&self) -> Option<Arc<crate::bedrock_batch::BatchClient>> {
        if std::env::var("LEGAL_RAG_BATCH_INGEST").map(|v| v == "0").unwrap_or(false) {
            return None;
        }
        self.batch.read().expect("lock poisoned").clone()
    }

    /// Batch-mode augment + graph for one document: submit the
    /// augment and per-chunk graph jobs as one Bedrock Batch job,
    /// apply the outputs (graph upsert + metadata stamping), and
    /// embed the auxiliary units exactly as the live path does.
    /// Returns (aux_records, entities, relations).
    async fn run_batch_augment_graph(
        &self,
        client: &crate::bedrock_batch::BatchClient,
        doc_id: &str,
        title: Option<&str>,
        records: &mut [ChunkRecord],
        augment_enabled: bool,
    ) -> Result<(Vec<ChunkRecord>, usize, usize)> {
        let mut jobs = crate::bedrock_batch::build_batch_jobs(doc_id, title, records);
        if !augment_enabled {
            jobs.retain(|j| j.kind == crate::bedrock_batch::BatchJobKind::Graph);
        }
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let suffix: String = format!("{doc_id}-{secs}")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let run = client.run_batch(&jobs, &suffix).await?;
        info!(
            doc_id = %doc_id,
            job_arn = %run.job_arn,
            submitted = run.submitted,
            succeeded = run.succeeded,
            failed = run.failed,
            "bedrock batch augment/graph job completed"
        );
        let apply = crate::bedrock_batch::apply_batch_results(
            self.graph.as_ref(),
            records,
            &jobs,
            &run.outputs,
        )
        .await?;
        // Embed the auxiliary units with the live path's ids and
        // metadata (pc=aug, source_id back to the parent chunk).
        let mut aux_records: Vec<ChunkRecord> = Vec::new();
        if !apply.aux_texts.is_empty() {
            let texts: Vec<String> = apply.aux_texts.iter().map(|a| a.text.clone()).collect();
            match self.embeddings.embed(&texts).await {
                Ok(vecs) if vecs.len() == texts.len() => {
                    let mut q_counters: HashMap<String, usize> = HashMap::new();
                    for (aux, embedding) in apply.aux_texts.iter().zip(vecs) {
                        let id = if aux.kind == "question" {
                            let n = q_counters.entry(aux.source_id.clone()).or_insert(0);
                            let id = format!("{}#q{n}", aux.source_id);
                            *n += 1;
                            id
                        } else {
                            format!("{}#kw", aux.source_id)
                        };
                        let src = records.iter().find(|r| r.id == aux.source_id);
                        let mut metadata = HashMap::new();
                        metadata.insert("pc".to_string(), "aug".to_string());
                        metadata.insert("aug_kind".to_string(), aux.kind.clone());
                        metadata.insert("source_id".to_string(), aux.source_id.clone());
                        aux_records.push(ChunkRecord {
                            id,
                            doc_id: src.map(|r| r.doc_id.clone()).unwrap_or_default(),
                            ordinal: src.map(|r| r.ordinal).unwrap_or(0),
                            text: aux.text.clone(),
                            embedding,
                            metadata,
                        });
                    }
                    info!(doc_id = %doc_id, aux = aux_records.len(), "batch augmentation indexed");
                }
                _ => warn!(doc_id = %doc_id, "batch augmentation embedding failed; skipping aux units"),
            }
        }
        Ok((aux_records, apply.entities, apply.relations))
    }

    /// Emit one manifest event to the installed hook, if any. Never
    /// fails, never blocks, never panics.
    fn emit_manifest(&self, event: crate::manifest::ManifestEvent) {
        let hook = match self.manifest_hook.read().expect("lock poisoned").clone() {
            Some(h) => h,
            None => return,
        };
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(event))).is_err() {
            warn!("chunk-manifest hook panicked; event dropped (chunking unaffected)");
        }
    }

    /// Emit the same event for every chunk ordinal in `ordinals`.
    fn emit_manifest_all(
        &self,
        doc_id: &str,
        ordinals: &[usize],
        mk: impl Fn(String, i32) -> crate::manifest::ManifestEvent,
    ) {
        for &ordinal in ordinals {
            self.emit_manifest(mk(doc_id.to_string(), ordinal as i32));
        }
    }

    pub fn config(&self) -> &RagAnythingConfig {
        &self.config
    }

    pub fn is_indexed(&self, doc_id: &str) -> bool {
        matches!(
            self.doc_status.read().expect("lock poisoned").get(doc_id),
            Some(r) if r.status == DocStatus::Ready
        )
    }

    pub fn is_document_fully_processed(&self, doc_id: &str) -> bool {
        self.is_indexed(doc_id)
    }

    pub fn get_document_processing_status(&self, doc_id: &str) -> Option<DocStatusRecord> {
        self.doc_status.read().expect("lock poisoned").get(doc_id).cloned()
    }

    pub fn doc_info(&self, doc_id: &str) -> Option<DocumentInfo> {
        self.documents.read().expect("lock poisoned").get(doc_id).cloned()
    }

    pub fn doc_title(&self, doc_id: &str) -> Option<String> {
        self.doc_info(doc_id).map(|d| d.title)
    }

    /// The shared citator treatment store (query service reads it;
    /// ingest and backfill write it; snapshots persist it).
    pub fn treatments(&self) -> Arc<crate::citator::TreatmentStore> {
        self.treatments.clone()
    }

    pub fn treatment_count(&self) -> usize {
        self.treatments.count()
    }

    /// The shared citator V2 edge store (query service reads it;
    /// ingest and backfill write it; snapshots persist it).
    pub fn v2_treatments(&self) -> Arc<crate::citator_v2::V2EdgeStore> {
        self.v2_treatments.clone()
    }

    pub fn v2_treatment_count(&self) -> usize {
        self.v2_treatments.count()
    }

    /// Backfill treatment edges for the existing corpus WITHOUT
    /// re-embedding anything: detection is a pure text scan over the
    /// stored parent chunks (children / aux / hyper units excluded —
    /// they duplicate parent text). Idempotent: re-running adds
    /// nothing already present. Also prunes self-edges (e.g. edges
    /// backfilled before the self-edge guard). Returns new edges added.
    /// Stream parent chunks page by page (keyset on chunk_id),
    /// dropping each page after use. Whole-corpus backfills must
    /// never hold every chunk text at once: at 10.4M chunks the
    /// full Vec pushed server anon-rss to 6.0GB and the kernel
    /// OOM-killed prod next to SereneDB (2026-12-09).
    async fn for_each_parent_chunk<F: FnMut(&ChunkRecord)>(
        &self,
        mut f: F,
    ) -> Result<()> {
        const PAGE: usize = 5000;
        let mut after: Option<String> = None;
        loop {
            let page = self
                .store
                .chunks_text_page(after.as_deref(), PAGE)
                .await?;
            let n = page.len();
            for chunk in &page {
                if matches!(
                    chunk.metadata.get("pc").map(|s| s.as_str()),
                    None | Some("parent")
                ) {
                    f(chunk);
                }
            }
            match page.last() {
                Some(last) => after = Some(last.id.clone()),
                None => break,
            }
            if n < PAGE {
                break;
            }
        }
        Ok(())
    }

    pub async fn backfill_treatments(&self) -> Result<usize> {
        let mut added = 0usize;
        self.for_each_parent_chunk(|chunk| {
            let edges = crate::citator::detect_treatments(
                &chunk.text,
                &chunk.doc_id,
                &chunk.id,
                self.doc_title(&chunk.doc_id).as_deref(),
            );
            added += self.treatments.add(edges);
        })
        .await?;
        let titles: std::collections::HashMap<String, String> = self
            .list_documents()
            .into_iter()
            .map(|d| (d.id, d.title))
            .collect();
        self.treatments.prune_self_edges(&titles);
        Ok(added)
    }

    /// Backfill forum/state/date metadata for the existing corpus
    /// WITHOUT re-embedding anything: deterministic inference from each
    /// document's title + first parent chunk's head (the judgment
    /// header). Only fills fields that are still empty — explicit
    /// overrides are never overwritten — so re-running is a no-op.
    /// Returns documents changed.
    pub async fn backfill_doc_meta(&self) -> Result<usize> {
        // First parent chunk per document (lowest ordinal) = header source.
        let mut first_parent: std::collections::HashMap<String, (usize, String)> =
            std::collections::HashMap::new();
        self.for_each_parent_chunk(|chunk| {
            let entry = first_parent
                .entry(chunk.doc_id.clone())
                .or_insert((chunk.ordinal, chunk.text.clone()));
            if chunk.ordinal < entry.0 {
                *entry = (chunk.ordinal, chunk.text.clone());
            }
        })
        .await?;
        let mut changed = 0usize;
        let mut docs = self.documents.write().expect("lock poisoned");
        for (doc_id, info) in docs.iter_mut() {
            if info.meta.forum.is_some()
                && info.meta.state.is_some()
                && info.meta.decided_on.is_some()
            {
                continue;
            }
            let header = first_parent
                .get(doc_id)
                .map(|(_, text)| text.as_str())
                .unwrap_or("");
            let inferred = crate::citator_v2::infer_doc_meta(&info.title, header);
            let mut touched = false;
            if info.meta.forum.is_none()
                && inferred.forum != citator_v2::Forum::Unknown
            {
                info.meta.forum = Some(
                    crate::citator_v2::forum_to_stored(inferred.forum).to_string(),
                );
                touched = true;
            }
            if info.meta.state.is_none() && inferred.state.is_some() {
                info.meta.state = inferred.state;
                touched = true;
            }
            if info.meta.decided_on.is_none() && inferred.date.is_some() {
                info.meta.decided_on = inferred.date.map(crate::citator_v2::format_decided_on);
                touched = true;
            }
            if touched {
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Backfill V2 edges for the existing corpus WITHOUT re-embedding
    /// anything: full-text V2 detection over stored parent chunks.
    /// Idempotent via store dedup (re-running adds nothing). Returns
    /// new edges added. Same kill switch as ingest detection.
    pub async fn backfill_v2_edges(&self) -> Result<usize> {
        if !crate::citator::citator_enabled() {
            return Ok(0);
        }
        let docs = self.list_documents();
        let registry_meta: std::collections::HashMap<String, DocMeta> = docs
            .iter()
            .map(|d| (d.id.clone(), d.meta.clone()))
            .collect();
        let judgments: Vec<citator_v2::Judgment> = docs
            .iter()
            .map(|d| crate::citator_v2::judgment_from_meta(&d.id, &d.title, &registry_meta))
            .collect();
        let by_id: std::collections::HashMap<&str, &citator_v2::Judgment> =
            judgments.iter().map(|j| (j.id.as_str(), j)).collect();
        // Candidates = the full judgments slice: detect_reversals
        // and resolve_below both exclude the source by id, so no
        // per-chunk filtered clone (the old code cloned ~36k
        // judgments for every one of 10.4M chunks).
        let mut added = 0usize;
        self.for_each_parent_chunk(|chunk| {
            let Some(source) = by_id.get(chunk.doc_id.as_str()) else {
                return;
            };
            let title = self.doc_title(&chunk.doc_id);
            let edges = crate::citator_v2::detect_v2_edges_for_chunk(
                &chunk.text,
                source,
                &judgments,
                &chunk.id,
                title.as_deref(),
            );
            added += self.v2_treatments.add(edges);
        })
        .await?;
        Ok(added)
    }

    /// Snapshot the document registry (documents + statuses) for disk persistence.
    pub fn snapshot_documents(
        &self,
    ) -> (
        std::collections::HashMap<String, DocumentInfo>,
        std::collections::HashMap<String, DocStatusRecord>,
    ) {
        (
            self.documents.read().expect("lock poisoned").clone(),
            self.doc_status.read().expect("lock poisoned").clone(),
        )
    }

    /// Restore the document registry from a disk snapshot.
    pub fn restore_documents(
        &self,
        documents: std::collections::HashMap<String, DocumentInfo>,
        status: std::collections::HashMap<String, DocStatusRecord>,
    ) {
        *self.documents.write().expect("lock poisoned") = documents;
        *self.doc_status.write().expect("lock poisoned") = status;
    }

    /// Piece 75: flip uploads orphaned mid-ingest to Failed.
    /// Ingest runs inside this process, so at boot — before any new
    /// upload starts — a record still marked Processing (or Pending)
    /// can only belong to a previous process that died during that
    /// upload (VM replacement / OOM kill). Without this sweep the
    /// record sits at "processing" forever (the stalled GST Council
    /// PDF, 2026-11-01) and the user waits on an upload that will
    /// never finish. The document itself is untouched: only the
    /// status record changes, and its error tells the user to
    /// re-upload. Returns how many records were swept. Boot-only:
    /// calling this while an ingest is live would mislabel it.
    pub fn sweep_interrupted_uploads(&self) -> usize {
        let now = Utc::now();
        let mut map = self.doc_status.write().expect("lock poisoned");
        let mut swept = 0;
        for rec in map.values_mut() {
            if matches!(rec.status, DocStatus::Processing | DocStatus::Pending) {
                rec.status = DocStatus::Failed;
                rec.error = Some(
                    "interrupted — the server restarted during this upload; please re-upload the file"
                        .to_string(),
                );
                rec.updated_at = now;
                swept += 1;
            }
        }
        swept
    }

    /// Ids of documents matching `keep`, without cloning every
    /// DocumentInfo (chunk_ids included) — the per-request
    /// visibility-scope builder runs this over the whole corpus.
    pub fn document_ids_matching(&self, keep: impl Fn(&DocumentInfo) -> bool) -> Vec<String> {
        self.documents
            .read()
            .expect("lock poisoned")
            .values()
            .filter(|d| keep(d))
            .map(|d| d.id.clone())
            .collect()
    }

    /// Registered document count, O(1) — no registry clone.
    pub fn document_count(&self) -> usize {
        self.documents.read().expect("lock poisoned").len()
    }

    /// Borrow one registry entry without cloning it (chunk_ids
    /// included — a corpus document's clone is megabytes).
    pub fn with_document<T>(&self, doc_id: &str, f: impl FnOnce(&DocumentInfo) -> T) -> Option<T> {
        self.documents.read().expect("lock poisoned").get(doc_id).map(f)
    }

    /// Documents matching `keep`, cloning ONLY matches (newest
    /// first, like list_documents). Corpus-scale callers filtering
    /// to a user's own documents must use this, not list_documents.
    pub fn documents_where(&self, keep: impl Fn(&DocumentInfo) -> bool) -> Vec<DocumentInfo> {
        let mut docs: Vec<DocumentInfo> = self
            .documents
            .read()
            .expect("lock poisoned")
            .values()
            .filter(|d| keep(d))
            .cloned()
            .collect();
        docs.sort_by(|a, b| b.ingested_at.cmp(&a.ingested_at));
        docs
    }

    /// (id, title) of documents matching `keep` — no chunk_ids clone.
    pub fn doc_summaries_where(
        &self,
        keep: impl Fn(&DocumentInfo) -> bool,
    ) -> Vec<(String, String)> {
        self.documents
            .read()
            .expect("lock poisoned")
            .values()
            .filter(|d| keep(d))
            .map(|d| (d.id.clone(), d.title.clone()))
            .collect()
    }

    /// Chunk-id set of documents matching `keep`, built from
    /// registry refs in one pass (no intermediate registry clone).
    pub fn chunk_id_set_where(
        &self,
        keep: impl Fn(&DocumentInfo) -> bool,
    ) -> std::collections::HashSet<String> {
        self.documents
            .read()
            .expect("lock poisoned")
            .values()
            .filter(|d| keep(d))
            .flat_map(|d| d.chunk_ids.iter().cloned())
            .collect()
    }

    /// (doc_id, registered chunk count) for every document — the
    /// hollow check's input without cloning chunk_ids.
    pub fn doc_chunk_counts(&self) -> Vec<(String, usize)> {
        self.documents
            .read()
            .expect("lock poisoned")
            .values()
            .map(|d| (d.id.clone(), d.chunk_ids.len()))
            .collect()
    }

    /// Corpus doc count without cloning any DocumentInfo
    /// (court-case grouping watermark check on every read).
    pub fn corpus_document_count(&self) -> usize {
        self.documents
            .read()
            .expect("lock poisoned")
            .values()
            .filter(|d| d.is_corpus())
            .count()
    }

    /// Lean corpus rows for court-case grouping: only the fields
    /// grouping needs, no chunk_ids clone per document.
    pub fn corpus_documents_lean(
        &self,
    ) -> Vec<(String, String, String, Option<String>)> {
        self.documents
            .read()
            .expect("lock poisoned")
            .values()
            .filter(|d| d.is_corpus())
            .map(|d| {
                (
                    d.id.clone(),
                    d.title.clone(),
                    d.source_uri.clone(),
                    d.meta.decided_on.clone(),
                )
            })
            .collect()
    }

    pub fn list_documents(&self) -> Vec<DocumentInfo> {
        let mut docs: Vec<DocumentInfo> =
            self.documents.read().expect("lock poisoned").values().cloned().collect();
        docs.sort_by(|a, b| b.ingested_at.cmp(&a.ingested_at));
        docs
    }

    /// Stamp the uploading user onto a document. First uploader wins:
    /// document ids are content-derived and ingest dedupes identical
    /// content, so a later identical upload by someone else must not
    /// steal the attribution (the admin purge relies on it).
    pub fn set_document_owner(&self, doc_id: &str, user_id: &str) -> bool {
        let mut docs = self.documents.write().expect("lock poisoned");
        match docs.get_mut(doc_id) {
            Some(doc) if doc.uploaded_by.is_none() => {
                doc.uploaded_by = Some(user_id.to_string());
                true
            }
            _ => false,
        }
    }

    /// Clear a document's owner stamp (back to system/corpus
    /// ownership). Used by the corpus backfill: S3-ingested corpus
    /// documents stamped with an ingest account before the corpus
    /// split must not read as that account's user data (the admin
    /// purge keys off `uploaded_by`). Returns true when a stamp
    /// was actually cleared.
    pub fn clear_document_owner(&self, doc_id: &str) -> bool {
        let mut docs = self.documents.write().expect("lock poisoned");
        match docs.get_mut(doc_id) {
            Some(doc) if doc.uploaded_by.is_some() => {
                doc.uploaded_by = None;
                true
            }
            _ => false,
        }
    }

    /// Rename a document (Piece 90): change only its display title
    /// in the registry. Content, chunks, and citations are
    /// untouched (citation titles resolve live through
    /// [`Self::doc_title`]), and the registry snapshot persists the
    /// new title the same way it persists an owner stamp. Returns
    /// false when the document does not exist.
    pub fn rename_document(&self, doc_id: &str, new_title: &str) -> bool {
        let mut docs = self.documents.write().expect("lock poisoned");
        match docs.get_mut(doc_id) {
            Some(doc) => {
                doc.title = new_title.to_string();
                true
            }
            None => false,
        }
    }

    /// Every document recorded as uploaded by this user (the admin
    /// user-data purge's deletion set).
    pub fn documents_of_user(&self, user_id: &str) -> Vec<DocumentInfo> {
        self.list_documents()
            .into_iter()
            .filter(|d| d.uploaded_by.as_deref() == Some(user_id))
            .collect()
    }

    fn set_status(
        &self,
        doc_id: &str,
        file_name: &str,
        status: DocStatus,
        error: Option<String>,
        chunks: usize,
        modal_items: usize,
    ) {
        self.doc_status.write().expect("lock poisoned").insert(
            doc_id.to_string(),
            DocStatusRecord {
                doc_id: doc_id.to_string(),
                file_name: file_name.to_string(),
                status,
                error,
                chunks,
                modal_items,
                updated_at: Utc::now(),
            },
        );
    }

    fn file_reference(&self, file_name: &str) -> String {
        if self.config.use_full_path {
            file_name.to_string()
        } else {
            file_name.rsplit(['/', '\\']).next().unwrap_or(file_name).to_string()
        }
    }

    /// Content-based doc id, like `_generate_content_based_doc_id`.
    fn content_doc_id(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("doc-{:x}", hasher.finalize())[..16].to_string()
    }

    /// Complete document workflow: parse → text insert → multimodal processing.
    ///
    /// `title` overrides the display title (defaults to the file name).
    pub async fn process_document_complete(
        &self,
        file_name: &str,
        bytes: &[u8],
        title: Option<String>,
        doc_id: Option<String>,
    ) -> Result<ProcessReport> {
        self.process_document_complete_with_password(file_name, bytes, title, doc_id, None, None)
            .await
    }

    /// Like [`Self::process_document_complete`], but a password-protected
    /// PDF is decrypted in memory first (see `legal_rag_ingest::
    /// pdf_password`). The content-based doc id is computed from the
    /// *decrypted* bytes, so re-uploading the same encrypted file
    /// deduplicates; it does NOT match the plain form's id, because the
    /// decrypt-and-resave round-trip rewrites the file bytes. The caller
    /// zeroizes `file_password` after this returns;
    /// it is never stored or logged. An encrypted PDF without a password
    /// fails here with the protected-file error, before any extraction.
    pub async fn process_document_complete_with_password(
        &self,
        file_name: &str,
        bytes: &[u8],
        title: Option<String>,
        doc_id: Option<String>,
        file_password: Option<&str>,
        source_uri: Option<String>,
    ) -> Result<ProcessReport> {
        let bytes = prepared_pdf_bytes(file_name, bytes, file_password)?;
        let bytes = bytes.as_slice();
        let doc_id = doc_id.unwrap_or_else(|| Self::content_doc_id(bytes));
        let file_ref = self.file_reference(file_name);

        if self.is_indexed(&doc_id) {
            info!(doc_id = %doc_id, "document already processed, skipping");
            return Ok(ProcessReport {
                doc_id,
                chunks: 0,
                modal_processed: 0,
                entities: 0,
                relations: 0,
                treatments: 0,
                v2_treatments: 0,
            });
        }
        self.set_status(&doc_id, &file_ref, DocStatus::Processing, None, 0, 0);

        let result = self
            .process_inner(&doc_id, &file_ref, title, file_name, bytes, source_uri)
            .await;
        match result {
            Ok(report) => {
                self.set_status(
                    &doc_id,
                    &file_ref,
                    DocStatus::Ready,
                    None,
                    report.chunks,
                    report.modal_processed,
                );
                info!(doc_id = %doc_id, chunks = report.chunks, modal = report.modal_processed,
                      entities = report.entities, relations = report.relations,
                      "document processing complete");
                Ok(report)
            }
            Err(e) => {
                self.set_status(
                    &doc_id,
                    &file_ref,
                    DocStatus::Failed,
                    Some(e.to_string()),
                    0,
                    0,
                );
                Err(e)
            }
        }
    }

    /// Parse + chunk + embed WITHOUT indexing anything: no vector upsert, no
    /// graph extraction, no document-registry entry. The confidential vault
    /// uses this and stores the results encrypted under the owner's key —
    /// private content never touches the shared corpus.
    pub async fn extract_chunks(
        &self,
        file_name: &str,
        bytes: &[u8],
    ) -> Result<Vec<ExtractedChunk>> {
        self.extract_chunks_with(file_name, bytes, self.embeddings.clone()).await
    }

    /// `extract_chunks` with a caller-chosen embeddings provider — the
    /// confidential vault passes its dedicated (local) provider here so
    /// private text is never embedded by the main/cloud provider.
    pub async fn extract_chunks_with(
        &self,
        file_name: &str,
        bytes: &[u8],
        embeddings: Arc<dyn Embeddings>,
    ) -> Result<Vec<ExtractedChunk>> {
        self.extract_chunks_with_password(file_name, bytes, embeddings, None)
            .await
    }

    /// Like [`Self::extract_chunks_with`], but a password-protected PDF is
    /// decrypted in memory first, so the parser (and its render → Surya
    /// OCR path for scanned pages) always sees plain PDF bytes. The caller
    /// zeroizes `file_password` after this returns.
    pub async fn extract_chunks_with_password(
        &self,
        file_name: &str,
        bytes: &[u8],
        embeddings: Arc<dyn Embeddings>,
        file_password: Option<&str>,
    ) -> Result<Vec<ExtractedChunk>> {
        let bytes = prepared_pdf_bytes(file_name, bytes, file_password)?;
        let parser = get_parser(&self.config.parser, file_name, &self.config)?;
        let file_name_owned = file_name.to_string();
        let bytes_owned = bytes;
        let blocks = tokio::task::spawn_blocking(move || parser.parse(&file_name_owned, &bytes_owned))
            .await
            .map_err(|e| {
                legal_rag_common::Error::BadRequest(format!("parser task failed: {e}"))
            })??;
        let (text_content, _modal, _intervals) = separate_content(&blocks);
        if text_content.trim().is_empty() {
            return Err(legal_rag_common::Error::BadRequest(
                "no extractable text in this document".to_string(),
            ));
        }
        let chunks = self.chunker.chunk("private-doc", &text_content);
        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        let vectors = embeddings.embed(&texts).await?;
        if vectors.len() != texts.len() {
            return Err(legal_rag_common::Error::Upstream(
                "embedding count mismatch for private document".to_string(),
            ));
        }
        Ok(texts
            .into_iter()
            .zip(vectors)
            .map(|(text, vector)| ExtractedChunk { text, vector })
            .collect())
    }

    async fn process_inner(
        &self,
        doc_id: &str,
        file_ref: &str,
        title: Option<String>,
        file_name: &str,
        bytes: &[u8],
        source_uri: Option<String>,
    ) -> Result<ProcessReport> {
        // Step 1: parse → content blocks (blocking: subprocess OCR; run off the async executor).
        let parser = get_parser(&self.config.parser, file_name, &self.config)?;
        let file_name_owned = file_name.to_string();
        let bytes_owned = bytes.to_vec();
        let blocks = tokio::task::spawn_blocking(move || parser.parse(&file_name_owned, &bytes_owned))
            .await
            .map_err(|e| {
                legal_rag_common::Error::BadRequest(format!("parser task failed: {e}"))
            })??;
        if self.config.display_content_stats {
            info!(doc_id = %doc_id, stats = %crate::content::content_stats(&blocks), "parsed document");
        }

        // Step 2: separate text and multimodal content.
        let (text_content, modal_items, _page_intervals) = separate_content(&blocks);

        // FIX 1: deterministic forum/state/date inference from the
        // display title + judgment header. Explicit upload overrides
        // merge on top later (upload handler) and win; the registry
        // insert below stores the inferred values.
        let display_title_early = title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(file_ref);
        let inferred_meta =
            crate::citator_v2::infer_doc_meta(display_title_early, &text_content);

        let mut entities_total = 0usize;
        let mut relations_total = 0usize;
        let mut treatments_total = 0usize;
        let mut v2_total = 0usize;
        let mut chunk_ids: Vec<String> = Vec::new();

        // Step 3: insert pure text (chunk → embed → graph).
        let mut chunk_count = 0usize;
        if !text_content.trim().is_empty() {
            let chunks = self.chunker.chunk(doc_id, &text_content);
            let ordinals: Vec<usize> = chunks.iter().map(|c| c.ordinal).collect();
            // Manifest (best-effort): the chunk set is now known.
            self.emit_manifest_all(doc_id, &ordinals, |d, i| {
                crate::manifest::ManifestEvent::Pending { doc_id: d, chunk_index: i }
            });
            let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
            let vectors = match self.embeddings.embed(&texts).await {
                Ok(v) => v,
                Err(e) => {
                    // Manifest: every chunk failed to embed.
                    let msg = e.to_string();
                    self.emit_manifest_all(doc_id, &ordinals, |d, i| {
                        crate::manifest::ManifestEvent::Failed {
                            doc_id: d,
                            chunk_index: i,
                            error: msg.clone(),
                        }
                    });
                    return Err(e.into());
                }
            };
            if vectors.len() != chunks.len() {
                warn!(doc_id = %doc_id, "embedding count mismatch, skipping text insert");
                // Manifest: nothing was indexed for these chunks.
                self.emit_manifest_all(doc_id, &ordinals, |d, i| {
                    crate::manifest::ManifestEvent::Failed {
                        doc_id: d,
                        chunk_index: i,
                        error: "embedding count mismatch".to_string(),
                    }
                });
            } else {
                // Manifest: embeddings are in; indexing is underway.
                self.emit_manifest_all(doc_id, &ordinals, |d, i| {
                    crate::manifest::ManifestEvent::Processing { doc_id: d, chunk_index: i }
                });
                let mut records: Vec<ChunkRecord> = chunks
                    .iter()
                    .zip(vectors)
                    .map(|(c, embedding)| ChunkRecord {
                        id: c.id.clone(),
                        doc_id: c.doc_id.clone(),
                        ordinal: c.ordinal,
                        text: c.text.clone(),
                        embedding,
                        metadata: HashMap::new(),
                    })
                    .collect();
                // Parent-child chunking: split each parent into small
                // child chunks — the precise match units retrieval
                // searches — while the parent stays the context unit.
                // Small parents stay searchable as-is. Disable with
                // LEGAL_RAG_PARENT_CHILD=0.
                let mut child_records: Vec<ChunkRecord> = Vec::new();
                if std::env::var("LEGAL_RAG_PARENT_CHILD").map(|v| v != "0").unwrap_or(true) {
                    let target = std::env::var("LEGAL_RAG_CHILD_CHARS")
                        .ok()
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(220)
                        .clamp(80, 800);
                    let mut splits: Vec<(usize, Vec<String>)> = Vec::new();
                    let mut child_texts: Vec<String> = Vec::new();
                    for (i, parent) in records.iter().enumerate() {
                        let pieces = split_children(&parent.text, target);
                        if pieces.len() >= 2 {
                            child_texts.extend(pieces.iter().cloned());
                            splits.push((i, pieces));
                        }
                    }
                    if !child_texts.is_empty() {
                        match self.embeddings.embed(&child_texts).await {
                            Ok(child_vecs) if child_vecs.len() == child_texts.len() => {
                                let mut vec_iter = child_vecs.into_iter();
                                let mut children: Vec<ChunkRecord> = Vec::new();
                                for (pi, pieces) in splits {
                                    let (pid, ordinal, did) = {
                                        let p = &records[pi];
                                        (p.id.clone(), p.ordinal, p.doc_id.clone())
                                    };
                                    records[pi]
                                        .metadata
                                        .insert("pc".to_string(), "parent".to_string());
                                    for (n, piece) in pieces.into_iter().enumerate() {
                                        let mut metadata = HashMap::new();
                                        metadata.insert("pc".to_string(), "child".to_string());
                                        metadata.insert("parent_id".to_string(), pid.clone());
                                        children.push(ChunkRecord {
                                            id: format!("{pid}#c{n}"),
                                            doc_id: did.clone(),
                                            ordinal,
                                            text: piece,
                                            embedding: vec_iter.next().expect("child vector"),
                                            metadata,
                                        });
                                    }
                                }
                                info!(doc_id = %doc_id, children = children.len(), "parent-child chunks indexed");
                                child_records = children;
                            }
                            _ => warn!(doc_id = %doc_id, "child embedding failed; parents stay searchable"),
                        }
                    }
                }
                // Index-time augmentation (RAGFlow pattern, Tier-2):
                // one batched LLM call per document generates keywords
                // + questions per parent chunk; they are embedded as
                // auxiliary match units (pc=aug) that retrieval maps
                // back to the source chunk — attacking vocabulary
                // mismatch (incl. Hindi phrasing of English text) at
                // zero query-time cost. Kill switch LEGAL_RAG_AUGMENT=0.
                let mut aux_records: Vec<ChunkRecord> = Vec::new();
                // Batch-mode augment+graph (Bedrock Batch driver):
                // one batch job per document replaces the live
                // augment call and the per-chunk graph calls below.
                // Any batch failure falls back to the live path.
                let mut batch_graph_done = false;
                let mut batch_entities = 0usize;
                let mut batch_relations = 0usize;
                let augment_enabled =
                    std::env::var("LEGAL_RAG_AUGMENT").map(|v| v != "0").unwrap_or(true);
                if let Some(client) = self.batch_client() {
                    match self
                        .run_batch_augment_graph(
                            &client,
                            doc_id,
                            title.as_deref(),
                            &mut records,
                            augment_enabled,
                        )
                        .await
                    {
                        Ok((aux, ents, rels)) => {
                            aux_records = aux;
                            batch_graph_done = true;
                            batch_entities = ents;
                            batch_relations = rels;
                        }
                        Err(e) => warn!(
                            doc_id = %doc_id,
                            error = %e,
                            "bedrock batch augment/graph failed; falling back to live LLM path"
                        ),
                    }
                }
                if !batch_graph_done && augment_enabled {
                    match augment_chunks(self.llm.as_ref(), title.as_deref(), &records).await {
                        Some(items) => {
                            let mut aux_texts: Vec<String> = Vec::new();
                            let mut aux_meta: Vec<(String, String, String)> = Vec::new();
                            for (i, parent) in records.iter_mut().enumerate() {
                                let Some(item) = items.get(i) else { continue };
                                if !item.keywords.is_empty() {
                                    parent.metadata.insert(
                                        "aug_keywords".to_string(),
                                        item.keywords.join(", "),
                                    );
                                }
                                if !item.questions.is_empty() {
                                    let joined = item.questions.join(" ;; ");
                                    parent.metadata.insert(
                                        "aug_questions".to_string(),
                                        joined.chars().take(1000).collect(),
                                    );
                                }
                                for (n, q) in item.questions.iter().enumerate() {
                                    aux_texts.push(q.clone());
                                    aux_meta.push((
                                        format!("{}#q{n}", parent.id),
                                        "question".to_string(),
                                        parent.id.clone(),
                                    ));
                                }
                                if !item.keywords.is_empty() {
                                    aux_texts.push(item.keywords.join(" "));
                                    aux_meta.push((
                                        format!("{}#kw", parent.id),
                                        "keywords".to_string(),
                                        parent.id.clone(),
                                    ));
                                }
                            }
                            if !aux_texts.is_empty() {
                                match self.embeddings.embed(&aux_texts).await {
                                    Ok(vecs) if vecs.len() == aux_texts.len() => {
                                        for ((id, kind, source), (text, embedding)) in
                                            aux_meta.into_iter().zip(aux_texts.into_iter().zip(vecs))
                                        {
                                            let src = records.iter().find(|r| r.id == source);
                                            let mut metadata = HashMap::new();
                                            metadata.insert("pc".to_string(), "aug".to_string());
                                            metadata.insert("aug_kind".to_string(), kind);
                                            metadata.insert("source_id".to_string(), source);
                                            aux_records.push(ChunkRecord {
                                                id,
                                                doc_id: src.map(|r| r.doc_id.clone()).unwrap_or_default(),
                                                ordinal: src.map(|r| r.ordinal).unwrap_or(0),
                                                text,
                                                embedding,
                                                metadata,
                                            });
                                        }
                                        info!(doc_id = %doc_id, aux = aux_records.len(), "index-time augmentation indexed");
                                    }
                                    _ => warn!(doc_id = %doc_id, "augmentation embedding failed; skipping aux units"),
                                }
                            }
                        }
                        None => warn!(doc_id = %doc_id, "augmentation LLM call failed; indexing without aux units"),
                    }
                }
                // Hyperedges (Hyper-RAG pattern, Tier-2): one retrievable
                // unit per (Act, section) in the document, binding the
                // member chunks — a query naming the Act + section hits
                // the unit, which expands to its members. Kill switch
                // LEGAL_RAG_HYPEREDGES=0.
                if std::env::var("LEGAL_RAG_HYPEREDGES").map(|v| v != "0").unwrap_or(true) {
                    let hyper = build_hyperedges(doc_id, title.as_deref(), &mut records);
                    for (hid, text, members, act, section) in hyper {
                        match self.embeddings.embed(&[text.clone()]).await {
                            Ok(mut v) if v.len() == 1 => {
                                let mut metadata = HashMap::new();
                                metadata.insert("pc".to_string(), "hyper".to_string());
                                metadata.insert("hyper_act".to_string(), act);
                                metadata.insert("hyper_section".to_string(), section);
                                metadata.insert("members".to_string(), members.join(","));
                                aux_records.push(ChunkRecord {
                                    id: hid,
                                    doc_id: doc_id.to_string(),
                                    ordinal: 0,
                                    text,
                                    embedding: v.remove(0),
                                    metadata,
                                });
                            }
                            _ => warn!(doc_id = %doc_id, "hyperedge embedding failed; skipping one unit"),
                        }
                    }
                }
                // Upsert parents + children + aux/hyper units together;
                // graph extraction and the document registry below stay
                // on parents only.
                let mut all_records = records.clone();
                all_records.extend(child_records);
                all_records.extend(aux_records);
                match self.store.upsert(all_records).await {
                    Ok(()) => {
                        // Manifest: the chunks are indexed.
                        self.emit_manifest_all(doc_id, &ordinals, |d, i| {
                            crate::manifest::ManifestEvent::Done { doc_id: d, chunk_index: i }
                        });
                    }
                    Err(e) => {
                        // Manifest: the upsert failed; nothing indexed.
                        let msg = e.to_string();
                        self.emit_manifest_all(doc_id, &ordinals, |d, i| {
                            crate::manifest::ManifestEvent::Failed {
                                doc_id: d,
                                chunk_index: i,
                                error: msg.clone(),
                            }
                        });
                        return Err(e.into());
                    }
                }
                // Display title for the citator self-edge guard (same
                // fallback the registry insert below uses).
                let ingest_source_title =
                    title.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or(file_ref);
                // Citator V2: source judgment (metadata preferred) and
                // reversal candidates (every other registry document),
                // built once per document, not per chunk.
                let registry_meta: std::collections::HashMap<String, DocMeta> = self
                    .documents
                    .read()
                    .expect("lock poisoned")
                    .iter()
                    .map(|(id, info)| (id.clone(), info.meta.clone()))
                    .collect();
                let candidates: Vec<citator_v2::Judgment> = self
                    .documents
                    .read()
                    .expect("lock poisoned")
                    .iter()
                    .map(|(id, info)| {
                        crate::citator_v2::judgment_from_meta(id, &info.title, &registry_meta)
                    })
                    .collect();
                let mut source_meta_map: std::collections::HashMap<String, DocMeta> =
                    std::collections::HashMap::new();
                // Same construction the registry insert below uses;
                // cloned fields so that insert still sees them.
                let mut source_doc_meta = DocMeta::default();
                if inferred_meta.forum != citator_v2::Forum::Unknown {
                    source_doc_meta.forum = Some(
                        crate::citator_v2::forum_to_stored(inferred_meta.forum).to_string(),
                    );
                }
                source_doc_meta.state = inferred_meta.state.clone();
                source_doc_meta.decided_on = inferred_meta
                    .date
                    .clone()
                    .map(crate::citator_v2::format_decided_on);
                source_meta_map.insert(doc_id.to_string(), source_doc_meta);
                let source_judgment = crate::citator_v2::judgment_from_meta(
                    doc_id,
                    ingest_source_title,
                    &source_meta_map,
                );
                entities_total += batch_entities;
                relations_total += batch_relations;
                for record in &records {
                    let (entities, relations) = if batch_graph_done {
                        (Vec::new(), Vec::new())
                    } else {
                        extract_graph_elements(self.llm.as_ref(), record).await
                    };
                    entities_total += entities.len();
                    relations_total += relations.len();
                    if !entities.is_empty() {
                        self.graph.upsert_entities(entities).await?;
                    }
                    if !relations.is_empty() {
                        self.graph.upsert_relations(relations).await?;
                    }
                    // Citator: deterministic treatment detection over
                    // the parent text — no LLM call, no embedding, so
                    // it rides the existing chunk pipeline for free.
                    // Kill switch LEGAL_RAG_CITATOR=0.
                    if crate::citator::citator_enabled() {
                        let edges = crate::citator::detect_treatments(
                            &record.text,
                            doc_id,
                            &record.id,
                            Some(ingest_source_title),
                        );
                        treatments_total += self.treatments.add(edges);
                    }
                    // Citator V2: full-text treatment + reversal
                    // detection over the parent text (not snippets).
                    // Same kill switch as V1 ingest detection; the
                    // store is separate, so V1 never sees V2 edges.
                    if crate::citator::citator_enabled() {
                        let v2_edges = crate::citator_v2::detect_v2_edges_for_chunk(
                            &record.text,
                            &source_judgment,
                            &candidates,
                            &record.id,
                            Some(ingest_source_title),
                        );
                        v2_total += self.v2_treatments.add(v2_edges);
                    }
                }
                chunk_count = records.len();
                chunk_ids.extend(records.iter().map(|r| r.id.clone()));
            }
        }

        // Step 4: multimodal content via specialized processors.
        let mut modal_processed = 0usize;
        for item in &modal_items {
            let kind = item.block.kind();
            let processor = self
                .processors
                .get(kind)
                .or_else(|| self.processors.get("generic"));
            let Some(processor) = processor else { continue };
            match processor.process(&item.block, item.index, &blocks, doc_id).await {
                Ok(processed) => {
                    // Index the description as its own chunk + graph entity.
                    let chunk_id = format!("{doc_id}#modal-{}", item.index);
                    let text =
                        format!("[{}] {}\n\n{}", processed.kind, processed.entity_name, processed.description);
                    let embedding = self.embeddings.embed(&[text.clone()]).await?
                        .into_iter().next().unwrap_or_default();
                    self.store
                        .upsert(vec![ChunkRecord {
                            id: chunk_id.clone(),
                            doc_id: doc_id.to_string(),
                            ordinal: 10_000 + item.index,
                            text,
                            embedding,
                            metadata: HashMap::from([
                                ("modal_kind".to_string(), processed.kind.to_string()),
                                ("entity".to_string(), processed.entity_name.clone()),
                            ]),
                        }])
                        .await?;
                    self.graph
                        .upsert_entities(vec![Entity {
                            name: processed.entity_name.clone(),
                            kind: processed.kind.to_string(),
                            description: processed.description.clone(),
                            chunk_ids: vec![chunk_id.clone()],
                        }])
                        .await?;
                    entities_total += 1;
                    chunk_count += 1;
                    chunk_ids.push(chunk_id);
                    modal_processed += 1;
                }
                Err(e) => {
                    warn!(doc_id = %doc_id, kind = kind, error = %e, "modal processor failed, continuing");
                }
            }
        }

        let chars = text_content.len();
        let display_title = title.filter(|t| !t.trim().is_empty()).unwrap_or_else(|| file_ref.to_string());
        let mut doc_meta = DocMeta::default();
        if inferred_meta.forum != citator_v2::Forum::Unknown {
            doc_meta.forum = Some(
                crate::citator_v2::forum_to_stored(inferred_meta.forum).to_string(),
            );
        }
        doc_meta.state = inferred_meta.state.clone();
        doc_meta.decided_on = inferred_meta
            .date
            .map(crate::citator_v2::format_decided_on);
        self.documents.write().expect("lock poisoned").insert(
            doc_id.to_string(),
            DocumentInfo {
                id: doc_id.to_string(),
                title: display_title,
                // Provenance: S3-ingested documents carry their full
                // s3://bucket/key URI so every derived record traces
                // back to its source object; uploads fall back to the
                // file name (identity = doc id + uploaded_by).
                source_uri: source_uri.unwrap_or_else(|| file_name.to_string()),
                chars,
                chunks: chunk_count,
                chunk_ids: chunk_ids.clone(),
                ingested_at: Utc::now(),
                meta: doc_meta,
                uploaded_by: None,
            },
        );

        Ok(ProcessReport {
            doc_id: doc_id.to_string(),
            chunks: chunk_count,
            modal_processed,
            entities: entities_total,
            relations: relations_total,
            treatments: treatments_total,
            v2_treatments: v2_total,
        })
    }

    /// Replace a document's legal-validity metadata. Returns false when
    /// the document is unknown. The registry snapshot persists it.
    pub fn set_document_meta(&self, doc_id: &str, meta: DocMeta) -> bool {
        let mut docs = self.documents.write().expect("lock poisoned");
        match docs.get_mut(doc_id) {
            Some(info) => {
                info.meta = meta;
                true
            }
            None => false,
        }
    }

    /// Merge metadata into a document's record: only `Some` fields
    /// overwrite. Upload overrides use this so an explicit forum (say)
    /// does not wipe ingest-inferred state/date the upload did not
    /// mention. Returns false when the document is unknown.
    pub fn merge_document_meta(&self, doc_id: &str, meta: DocMeta) -> bool {
        let mut docs = self.documents.write().expect("lock poisoned");
        match docs.get_mut(doc_id) {
            Some(info) => {
                let m = &mut info.meta;
                if meta.jurisdiction.is_some() {
                    m.jurisdiction = meta.jurisdiction;
                }
                if meta.effective_from.is_some() {
                    m.effective_from = meta.effective_from;
                }
                if meta.effective_to.is_some() {
                    m.effective_to = meta.effective_to;
                }
                if meta.superseded_by.is_some() {
                    m.superseded_by = meta.superseded_by;
                }
                if meta.forum.is_some() {
                    m.forum = meta.forum;
                }
                if meta.state.is_some() {
                    m.state = meta.state;
                }
                if meta.decided_on.is_some() {
                    m.decided_on = meta.decided_on;
                }
                if meta.applicant.is_some() {
                    m.applicant = meta.applicant;
                }
                if meta.ingest_shard.is_some() {
                    m.ingest_shard = meta.ingest_shard;
                }
                if meta.extraction_model.is_some() {
                    m.extraction_model = meta.extraction_model;
                }
                if meta.prompt_version.is_some() {
                    m.prompt_version = meta.prompt_version;
                }
                true
            }
            None => false,
        }
    }

    /// One document's metadata, when the document exists.
    pub fn document_meta(&self, doc_id: &str) -> Option<DocMeta> {
        self.documents
            .read()
            .expect("lock poisoned")
            .get(doc_id)
            .map(|d| d.meta.clone())
    }

    pub async fn remove_document(&self, doc_id: &str) -> Result<usize> {
        let chunk_ids = self
            .documents
            .read()
            .expect("lock poisoned")
            .get(doc_id)
            .map(|d| d.chunk_ids.clone())
            .unwrap_or_default();
        let removed = self.store.remove_doc(doc_id).await?;
        if !chunk_ids.is_empty() {
            self.graph.remove_chunks(&chunk_ids).await?;
            // Treatment evidence dies with its source document: a
            // deleted treating judgment must stop flagging citations.
            self.treatments.remove_chunks(&chunk_ids);
            self.v2_treatments.remove_chunks(&chunk_ids);
        }
        // The manifest is the done-docs resume record: deleting the
        // document must delete its rows too, or a later resume would
        // treat orphaned chunks as already ingested.
        self.emit_manifest(crate::manifest::ManifestEvent::Deleted {
            doc_id: doc_id.to_string(),
        });
        self.doc_status.write().expect("lock poisoned").remove(doc_id);
        self.documents.write().expect("lock poisoned").remove(doc_id);
        Ok(removed)
    }

    /// Phase C: store one fully-prepared corpus document (chunked,
    /// embedded and extracted off-box) exactly as the pilot ingest
    /// path would, minus LLM calls. The server stays the single
    /// writer: vectors, graph, citator edges, manifest events and
    /// the registry entry all land through the same stores
    /// `process_inner` writes, so the next snapshot includes the
    /// document like any pilot-ingested one.
    ///
    /// Semantics:
    /// - Validation failures are `BadRequest` and store nothing.
    /// - A document already Ready is skipped (idempotent re-apply),
    ///   with one exception: a Ready document still marked
    ///   `llm_pending` (chunk-first apply) is *enriched* by a
    ///   non-pending apply — the stored chunks are replaced
    ///   idempotently (frozen chunker: same chunk ids) and the
    ///   graph merges in, clearing the pending flag. A pending
    ///   re-apply over a pending or enriched document skips, so a
    ///   chunk-first replay can never downgrade an enriched doc.
    /// - A partial document (registered/stored but not Ready) is
    ///   removed through the full cascade first, then applied.
    /// - A failure mid-apply removes every trace of the document
    ///   (vectors, graph provenance, citator edges, registry) and
    ///   leaves a Failed status record; the error is `Storage`.
    ///   For a failed enrich this also removes the previously
    ///   stored chunk-first state — the document is Failed and
    ///   retryable (re-apply either form), never half-enriched.
    pub async fn apply_prepared_document(
        &self,
        doc: PreparedDocument,
    ) -> Result<PreparedApplyReport> {
        let plan = self.plan_prepared(&doc)?;
        // Refuse a concurrent apply of the same document: it would
        // observe this apply's partial state. The caller retries
        // and lands on the Ready-skip below.
        {
            let mut inflight = self.phasec_inflight.write().expect("lock poisoned");
            if !inflight.insert(doc.doc_id.clone()) {
                return Err(legal_rag_common::Error::Conflict(format!(
                    "phasec apply already in flight for {}",
                    doc.doc_id
                )));
            }
        }
        let _guard = PhasecInflightGuard {
            rag: self,
            doc_id: doc.doc_id.clone(),
        };
        let mut enriched = false;
        if self.is_indexed(&doc.doc_id) {
            let existing_pending = self
                .doc_info(&doc.doc_id)
                .map(|info| info.meta.llm_pending)
                .unwrap_or(false);
            if !(existing_pending && !doc.llm_pending) {
                info!(doc_id = %doc.doc_id, shard = %doc.shard_id, "phasec document already ready, skipping");
                return Ok(PreparedApplyReport {
                    doc_id: doc.doc_id.clone(),
                    skipped: true,
                    enriched: false,
                    chunks_stored: 0,
                    entities: 0,
                    relations: 0,
                });
            }
            // Chunk-first document meeting its LLM extraction:
            // fall through to the cascade-replace below. The
            // frozen chunker guarantees the incoming chunk ids are
            // the stored ones, so replacement is idempotent and
            // the graph provenance joins by chunk id.
            enriched = true;
            info!(doc_id = %doc.doc_id, shard = %doc.shard_id, "phasec enriching llm_pending document");
        }
        // Partial state from an earlier interrupted apply/ingest:
        // remove it through the cascade before applying, so no
        // stale chunks or graph provenance survive the replace.
        self.cleanup_existing_document(&doc.doc_id).await?;
        let parent_ordinals = plan.parent_ordinals.clone();
        match self.apply_prepared_inner(&doc, plan).await {
            Ok(mut report) => {
                report.enriched = enriched;
                Ok(report)
            }
            Err(e) => {
                // No partial state may remain: remove vectors,
                // graph provenance, citator edges and the registry
                // entry, then record the failure like the pilot
                // path does. Cleanup is best-effort — the original
                // error is what the caller ledgers.
                self.cleanup_prepared_failure(&doc).await;
                let msg = e.to_string();
                self.emit_manifest_all(&doc.doc_id, &parent_ordinals, |d, i| {
                    crate::manifest::ManifestEvent::Failed {
                        doc_id: d,
                        chunk_index: i,
                        error: msg.clone(),
                    }
                });
                self.set_status(
                    &doc.doc_id,
                    &phasec_file_ref(&doc.source_uri),
                    DocStatus::Failed,
                    Some(msg),
                    0,
                    0,
                );
                Err(e)
            }
        }
    }

    /// Validate a prepared document and build its store records.
    /// Pure: no store is touched, so a rejection stores nothing.
    fn plan_prepared(&self, doc: &PreparedDocument) -> Result<PreparedPlan> {
        let bad = |msg: String| legal_rag_common::Error::BadRequest(msg);
        // Corpus only: this path never creates vault/user documents.
        if !doc.source_uri.starts_with("s3://") || doc.source_uri.len() <= "s3://".len() {
            return Err(bad(format!(
                "source_uri must be an s3:// corpus URI, got '{}'",
                doc.source_uri
            )));
        }
        let hex = doc.doc_id.strip_prefix("doc-").unwrap_or_default();
        if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(bad(format!(
                "doc_id must be 'doc-' + 12 hex chars, got '{}'",
                doc.doc_id
            )));
        }
        for (field, value) in [
            ("title", &doc.title),
            ("shard_id", &doc.shard_id),
            ("route", &doc.route),
            ("model", &doc.model),
            ("prompt_version", &doc.prompt_version),
        ] {
            if value.trim().is_empty() {
                return Err(bad(format!("{field} must not be empty")));
            }
        }
        if doc.chunks.is_empty() {
            return Err(bad("chunks must not be empty".to_string()));
        }
        // Chunk-first contract: a pending payload is chunks +
        // embeddings only. Graph, aug chunks and keyword stamps
        // are LLM-stage products; accepting them here would store
        // extraction output under a pending flag that a later
        // enrich would silently replace.
        if doc.llm_pending {
            if !doc.entities.is_empty() || !doc.relations.is_empty() {
                return Err(bad(
                    "llm_pending payload must carry no entities/relations".to_string(),
                ));
            }
            if doc.chunks.iter().any(|c| c.pc == "aug") {
                return Err(bad(
                    "llm_pending payload must carry no aug chunks".to_string(),
                ));
            }
            if doc
                .chunks
                .iter()
                .any(|c| c.aug_keywords.as_deref().map(|k| !k.trim().is_empty()).unwrap_or(false))
            {
                return Err(bad(
                    "llm_pending payload must carry no aug_keywords".to_string(),
                ));
            }
        }
        // Embeddings must fit the configured store dimension (the
        // same dims the pilot embedder produces). A dims of 0 means
        // the provider does not declare one; then every embedding
        // must at least share one non-zero length.
        let dims = self.embeddings.dims();
        let expected_dims = if dims > 0 {
            dims
        } else {
            doc.chunks[0].embedding.len()
        };
        if expected_dims == 0 {
            return Err(bad("embeddings must not be empty".to_string()));
        }
        let mut seen_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for chunk in &doc.chunks {
            if chunk.chunk_id.trim().is_empty() {
                return Err(bad("chunk_id must not be empty".to_string()));
            }
            if !seen_ids.insert(chunk.chunk_id.as_str()) {
                return Err(bad(format!("duplicate chunk_id '{}'", chunk.chunk_id)));
            }
            if chunk.text.trim().is_empty() {
                return Err(bad(format!("chunk '{}' has empty text", chunk.chunk_id)));
            }
            if chunk.embedding.len() != expected_dims {
                return Err(bad(format!(
                    "chunk '{}' embedding has {} dimensions; expected {}",
                    chunk.chunk_id,
                    chunk.embedding.len(),
                    expected_dims
                )));
            }
            if chunk.embedding.iter().any(|v| !v.is_finite()) {
                return Err(bad(format!(
                    "chunk '{}' embedding contains a non-finite value",
                    chunk.chunk_id
                )));
            }
            if !matches!(chunk.pc.as_str(), "parent" | "child" | "aug") {
                return Err(bad(format!(
                    "chunk '{}' pc must be parent|child|aug, got '{}'",
                    chunk.chunk_id, chunk.pc
                )));
            }
        }
        let parents: Vec<&PreparedChunk> =
            doc.chunks.iter().filter(|c| c.pc == "parent").collect();
        if parents.is_empty() {
            return Err(bad("document has no parent chunks".to_string()));
        }
        let parent_ids: std::collections::HashSet<&str> =
            parents.iter().map(|c| c.chunk_id.as_str()).collect();
        let mut parent_ordinals: Vec<usize> = Vec::with_capacity(parents.len());
        for parent in &parents {
            if parent.parent_id.is_some()
                || parent.aug_kind.is_some()
                || parent.source_id.is_some()
            {
                return Err(bad(format!(
                    "parent chunk '{}' must not carry parent_id/aug_kind/source_id",
                    parent.chunk_id
                )));
            }
            if parent_ordinals.contains(&parent.ordinal) {
                return Err(bad(format!(
                    "duplicate parent ordinal {}",
                    parent.ordinal
                )));
            }
            parent_ordinals.push(parent.ordinal);
        }
        // Children and aux units must attach to a parent in this
        // payload — the same provenance the pilot path builds.
        let mut split_parents: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut questions_by_parent: HashMap<String, Vec<String>> = HashMap::new();
        for chunk in &doc.chunks {
            match chunk.pc.as_str() {
                "child" => {
                    let Some(parent_id) = chunk.parent_id.as_deref() else {
                        return Err(bad(format!(
                            "child chunk '{}' is missing parent_id",
                            chunk.chunk_id
                        )));
                    };
                    if !parent_ids.contains(parent_id) {
                        return Err(bad(format!(
                            "child chunk '{}' references unknown parent '{parent_id}'",
                            chunk.chunk_id
                        )));
                    }
                    if chunk.aug_kind.is_some()
                        || chunk.source_id.is_some()
                        || chunk.aug_keywords.is_some()
                    {
                        return Err(bad(format!(
                            "child chunk '{}' must not carry aug fields",
                            chunk.chunk_id
                        )));
                    }
                    split_parents.insert(parent_id);
                }
                "aug" => {
                    let Some(source_id) = chunk.source_id.as_deref() else {
                        return Err(bad(format!(
                            "aug chunk '{}' is missing source_id",
                            chunk.chunk_id
                        )));
                    };
                    if !parent_ids.contains(source_id) {
                        return Err(bad(format!(
                            "aug chunk '{}' references unknown source '{source_id}'",
                            chunk.chunk_id
                        )));
                    }
                    match chunk.aug_kind.as_deref() {
                        Some("question") => {
                            questions_by_parent
                                .entry(source_id.to_string())
                                .or_default()
                                .push(chunk.text.clone());
                        }
                        Some("keywords") => {}
                        other => {
                            return Err(bad(format!(
                                "aug chunk '{}' aug_kind must be question|keywords, got {:?}",
                                chunk.chunk_id, other
                            )));
                        }
                    }
                    if chunk.parent_id.is_some() || chunk.aug_keywords.is_some() {
                        return Err(bad(format!(
                            "aug chunk '{}' must not carry parent_id/aug_keywords",
                            chunk.chunk_id
                        )));
                    }
                }
                _ => {}
            }
        }
        // Graph provenance attaches to parents only — the pilot
        // path extracts per parent chunk, and retrieval expands
        // graph hits through parent ids.
        let check_provenance = |owner: &str, ids: &[String]| -> Result<Vec<String>> {
            if ids.is_empty() {
                return Err(bad(format!("{owner} has no chunk_ids")));
            }
            let mut out: Vec<String> = Vec::with_capacity(ids.len());
            for id in ids {
                if !parent_ids.contains(id.as_str()) {
                    let kind = doc
                        .chunks
                        .iter()
                        .find(|c| &c.chunk_id == id)
                        .map(|c| c.pc.as_str())
                        .unwrap_or("unknown");
                    return Err(bad(format!(
                        "{owner} references chunk '{id}' ({kind}); graph provenance must reference parent chunks"
                    )));
                }
                if !out.contains(id) {
                    out.push(id.clone());
                }
            }
            Ok(out)
        };
        let mut entities: Vec<Entity> = Vec::with_capacity(doc.entities.len());
        for e in &doc.entities {
            if e.name.trim().is_empty() {
                return Err(bad("entity name must not be empty".to_string()));
            }
            entities.push(Entity {
                name: e.name.clone(),
                kind: if e.kind.trim().is_empty() {
                    "unknown".to_string()
                } else {
                    e.kind.clone()
                },
                description: String::new(),
                chunk_ids: check_provenance(&format!("entity '{}'", e.name), &e.chunk_ids)?,
            });
        }
        let mut relations: Vec<Relation> = Vec::with_capacity(doc.relations.len());
        for r in &doc.relations {
            if r.from.trim().is_empty() || r.to.trim().is_empty() {
                return Err(bad("relation from/to must not be empty".to_string()));
            }
            relations.push(Relation {
                from: r.from.clone(),
                to: r.to.clone(),
                description: r.predicate.clone(),
                chunk_ids: check_provenance(
                    &format!("relation '{}' -> '{}'", r.from, r.to),
                    &r.chunk_ids,
                )?,
            });
        }
        // Records, with pilot metadata conventions: split parents
        // are context-only (pc=parent), unsplit parents stay
        // searchable (no pc key), children/aux carry their
        // provenance keys, and parents keep the augmentation
        // stamps the Vault Indexing view reads.
        let ordinal_of: HashMap<&str, usize> =
            parents.iter().map(|c| (c.chunk_id.as_str(), c.ordinal)).collect();
        let mut sorted_parents: Vec<&PreparedChunk> = parents.clone();
        sorted_parents.sort_by_key(|c| c.ordinal);
        let mut parent_records: Vec<ChunkRecord> = Vec::with_capacity(parents.len());
        for parent in &sorted_parents {
            let mut metadata = HashMap::new();
            if split_parents.contains(parent.chunk_id.as_str()) {
                metadata.insert("pc".to_string(), "parent".to_string());
            }
            if let Some(keywords) = parent
                .aug_keywords
                .as_ref()
                .filter(|k| !k.trim().is_empty())
            {
                metadata.insert("aug_keywords".to_string(), keywords.clone());
            }
            if let Some(questions) = questions_by_parent.get(&parent.chunk_id) {
                if !questions.is_empty() {
                    let joined = questions.join(" ;; ");
                    metadata.insert(
                        "aug_questions".to_string(),
                        joined.chars().take(1000).collect(),
                    );
                }
            }
            parent_records.push(ChunkRecord {
                id: parent.chunk_id.clone(),
                doc_id: doc.doc_id.clone(),
                ordinal: parent.ordinal,
                text: parent.text.clone(),
                embedding: parent.embedding.clone(),
                metadata,
            });
        }
        let mut child_records: Vec<ChunkRecord> = Vec::new();
        let mut aux_records: Vec<ChunkRecord> = Vec::new();
        for chunk in &doc.chunks {
            match chunk.pc.as_str() {
                "child" => {
                    let parent_id = chunk.parent_id.clone().expect("validated");
                    let mut metadata = HashMap::new();
                    metadata.insert("pc".to_string(), "child".to_string());
                    metadata.insert("parent_id".to_string(), parent_id.clone());
                    child_records.push(ChunkRecord {
                        id: chunk.chunk_id.clone(),
                        doc_id: doc.doc_id.clone(),
                        // Pilot children share their parent's ordinal.
                        ordinal: ordinal_of[parent_id.as_str()],
                        text: chunk.text.clone(),
                        embedding: chunk.embedding.clone(),
                        metadata,
                    });
                }
                "aug" => {
                    let source_id = chunk.source_id.clone().expect("validated");
                    let mut metadata = HashMap::new();
                    metadata.insert("pc".to_string(), "aug".to_string());
                    metadata.insert(
                        "aug_kind".to_string(),
                        chunk.aug_kind.clone().expect("validated"),
                    );
                    metadata.insert("source_id".to_string(), source_id.clone());
                    aux_records.push(ChunkRecord {
                        id: chunk.chunk_id.clone(),
                        doc_id: doc.doc_id.clone(),
                        ordinal: ordinal_of[source_id.as_str()],
                        text: chunk.text.clone(),
                        embedding: chunk.embedding.clone(),
                        metadata,
                    });
                }
                _ => {}
            }
        }
        // Citator V2 inference reads the title + judgment header
        // (first 4000 chars); feed it the parents' head in reading
        // order, as the pilot path feeds the document text.
        let mut header = String::new();
        for parent in &sorted_parents {
            if header.chars().count() >= 4000 {
                break;
            }
            if !header.is_empty() {
                header.push_str("\n\n");
            }
            header.push_str(&parent.text);
        }
        let inferred_meta = crate::citator_v2::infer_doc_meta(&doc.title, &header);
        let mut doc_meta = DocMeta {
            ingest_shard: Some(doc.shard_id.clone()),
            extraction_model: Some(doc.model.clone()),
            prompt_version: Some(doc.prompt_version.clone()),
            llm_pending: doc.llm_pending,
            ..Default::default()
        };
        if inferred_meta.forum != citator_v2::Forum::Unknown {
            doc_meta.forum = Some(
                crate::citator_v2::forum_to_stored(inferred_meta.forum).to_string(),
            );
        }
        doc_meta.state = inferred_meta.state.clone();
        doc_meta.decided_on = inferred_meta
            .date
            .clone()
            .map(crate::citator_v2::format_decided_on);
        Ok(PreparedPlan {
            parent_records,
            child_records,
            aux_records,
            entities,
            relations,
            parent_ordinals,
            parent_ids: sorted_parents.iter().map(|c| c.chunk_id.clone()).collect(),
            chars: sorted_parents.iter().map(|c| c.text.chars().count()).sum(),
            inferred_meta,
            doc_meta,
        })
    }

    /// The store sequence of a prepared apply, mirroring
    /// `process_inner`: hyperedges → one vector upsert → graph →
    /// citator (V1 + V2 per parent) → registry → Ready.
    async fn apply_prepared_inner(
        &self,
        doc: &PreparedDocument,
        mut plan: PreparedPlan,
    ) -> Result<PreparedApplyReport> {
        let file_ref = phasec_file_ref(&doc.source_uri);
        self.set_status(&doc.doc_id, &file_ref, DocStatus::Processing, None, 0, 0);
        self.emit_manifest_all(&doc.doc_id, &plan.parent_ordinals, |d, i| {
            crate::manifest::ManifestEvent::Pending { doc_id: d, chunk_index: i }
        });
        // Hyperedges (same builder + kill switch as the pilot
        // path): one retrievable unit per (Act, section), embedded
        // with the live embedder. A failed hyperedge embedding
        // skips that unit, never the document.
        let mut hyper_records: Vec<ChunkRecord> = Vec::new();
        if std::env::var("LEGAL_RAG_HYPEREDGES").map(|v| v != "0").unwrap_or(true) {
            let hyper = build_hyperedges(&doc.doc_id, Some(&doc.title), &mut plan.parent_records);
            for (hid, text, members, act, section) in hyper {
                match self.embeddings.embed(&[text.clone()]).await {
                    Ok(mut v) if v.len() == 1 => {
                        let mut metadata = HashMap::new();
                        metadata.insert("pc".to_string(), "hyper".to_string());
                        metadata.insert("hyper_act".to_string(), act);
                        metadata.insert("hyper_section".to_string(), section);
                        metadata.insert("members".to_string(), members.join(","));
                        hyper_records.push(ChunkRecord {
                            id: hid,
                            doc_id: doc.doc_id.clone(),
                            ordinal: 0,
                            text,
                            embedding: v.remove(0),
                            metadata,
                        });
                    }
                    _ => warn!(doc_id = %doc.doc_id, "phasec hyperedge embedding failed; skipping one unit"),
                }
            }
        }
        self.emit_manifest_all(&doc.doc_id, &plan.parent_ordinals, |d, i| {
            crate::manifest::ManifestEvent::Processing { doc_id: d, chunk_index: i }
        });
        let mut all_records = plan.parent_records.clone();
        all_records.extend(plan.child_records.iter().cloned());
        all_records.extend(plan.aux_records.iter().cloned());
        all_records.extend(hyper_records);
        let chunks_stored = all_records.len();
        self.store.upsert(all_records).await.map_err(|e| {
            legal_rag_common::Error::Storage(format!("phasec vector upsert failed: {e}"))
        })?;
        self.emit_manifest_all(&doc.doc_id, &plan.parent_ordinals, |d, i| {
            crate::manifest::ManifestEvent::Done { doc_id: d, chunk_index: i }
        });
        let entities = plan.entities.len();
        let relations = plan.relations.len();
        if !plan.entities.is_empty() {
            self.graph.upsert_entities(plan.entities.clone()).await.map_err(|e| {
                legal_rag_common::Error::Storage(format!("phasec graph entity upsert failed: {e}"))
            })?;
        }
        if !plan.relations.is_empty() {
            self.graph.upsert_relations(plan.relations.clone()).await.map_err(|e| {
                legal_rag_common::Error::Storage(format!("phasec graph relation upsert failed: {e}"))
            })?;
        }
        // Citator V1 + V2 per parent, exactly as process_inner:
        // candidates are the registry as it stands before this
        // document registers; the source judgment carries the
        // inferred forum/state/date.
        if crate::citator::citator_enabled() {
            let registry_meta: HashMap<String, DocMeta> = self
                .documents
                .read()
                .expect("lock poisoned")
                .iter()
                .map(|(id, info)| (id.clone(), info.meta.clone()))
                .collect();
            let candidates: Vec<citator_v2::Judgment> = self
                .documents
                .read()
                .expect("lock poisoned")
                .iter()
                .map(|(id, info)| {
                    crate::citator_v2::judgment_from_meta(id, &info.title, &registry_meta)
                })
                .collect();
            let mut source_meta_map: HashMap<String, DocMeta> = HashMap::new();
            let mut source_doc_meta = DocMeta::default();
            if plan.inferred_meta.forum != citator_v2::Forum::Unknown {
                source_doc_meta.forum = Some(
                    crate::citator_v2::forum_to_stored(plan.inferred_meta.forum).to_string(),
                );
            }
            source_doc_meta.state = plan.inferred_meta.state.clone();
            source_doc_meta.decided_on = plan
                .inferred_meta
                .date
                .clone()
                .map(crate::citator_v2::format_decided_on);
            source_meta_map.insert(doc.doc_id.clone(), source_doc_meta);
            let source_judgment = crate::citator_v2::judgment_from_meta(
                &doc.doc_id,
                &doc.title,
                &source_meta_map,
            );
            for record in &plan.parent_records {
                let edges = crate::citator::detect_treatments(
                    &record.text,
                    &doc.doc_id,
                    &record.id,
                    Some(&doc.title),
                );
                self.treatments.add(edges);
                let v2_edges = crate::citator_v2::detect_v2_edges_for_chunk(
                    &record.text,
                    &source_judgment,
                    &candidates,
                    &record.id,
                    Some(&doc.title),
                );
                self.v2_treatments.add(v2_edges);
            }
        }
        let parent_count = plan.parent_records.len();
        self.documents.write().expect("lock poisoned").insert(
            doc.doc_id.clone(),
            DocumentInfo {
                id: doc.doc_id.clone(),
                title: doc.title.clone(),
                source_uri: doc.source_uri.clone(),
                chars: plan.chars,
                chunks: parent_count,
                chunk_ids: plan.parent_ids.clone(),
                ingested_at: Utc::now(),
                meta: plan.doc_meta.clone(),
                uploaded_by: None,
            },
        );
        self.set_status(
            &doc.doc_id,
            &file_ref,
            DocStatus::Ready,
            None,
            parent_count,
            0,
        );
        info!(
            doc_id = %doc.doc_id,
            shard = %doc.shard_id,
            route = %doc.route,
            model = %doc.model,
            prompt_version = %doc.prompt_version,
            chunks_stored,
            entities,
            relations,
            "phasec document applied"
        );
        Ok(PreparedApplyReport {
            doc_id: doc.doc_id.clone(),
            skipped: false,
            enriched: false,
            chunks_stored,
            entities,
            relations,
        })
    }

    /// Remove any pre-existing state for `doc_id` (registry,
    /// status, vectors, graph/citator provenance) when it is not a
    /// clean Ready document. Store chunk ids are collected first
    /// so graph provenance is cleaned even when the registry never
    /// learned the ids (an interrupted apply's orphan vectors).
    async fn cleanup_existing_document(&self, doc_id: &str) -> Result<()> {
        let storage = |e: legal_rag_common::Error| {
            legal_rag_common::Error::Storage(format!("phasec partial cleanup failed: {e}"))
        };
        let existing_ids: Vec<String> = self
            .store
            .chunks_of_doc(doc_id)
            .await
            .map_err(storage)?
            .into_iter()
            .map(|c| c.id)
            .collect();
        let registered = self.doc_info(doc_id).is_some()
            || self.get_document_processing_status(doc_id).is_some();
        if !registered && existing_ids.is_empty() {
            return Ok(());
        }
        self.remove_document(doc_id).await.map_err(storage)?;
        if !existing_ids.is_empty() {
            self.graph.remove_chunks(&existing_ids).await.map_err(storage)?;
            self.treatments.remove_chunks(&existing_ids);
            self.v2_treatments.remove_chunks(&existing_ids);
        }
        Ok(())
    }

    /// Best-effort removal of everything a failed prepared apply
    /// may have stored. Graph/citator provenance is keyed by the
    /// payload's parent ids (the registry entry may not exist yet,
    /// so `remove_document` alone would miss it).
    async fn cleanup_prepared_failure(&self, doc: &PreparedDocument) {
        let parent_ids: Vec<String> = doc
            .chunks
            .iter()
            .filter(|c| c.pc == "parent")
            .map(|c| c.chunk_id.clone())
            .collect();
        if let Err(e) = self.remove_document(&doc.doc_id).await {
            warn!(doc_id = %doc.doc_id, error = %e, "phasec failure cleanup: remove_document failed");
        }
        if !parent_ids.is_empty() {
            if let Err(e) = self.graph.remove_chunks(&parent_ids).await {
                warn!(doc_id = %doc.doc_id, error = %e, "phasec failure cleanup: graph removal failed");
            }
            self.treatments.remove_chunks(&parent_ids);
            self.v2_treatments.remove_chunks(&parent_ids);
        }
    }

    pub async fn corpus_size(&self) -> usize {
        self.store.len().await
    }

    /// The document's full text (chunks joined in reading order), capped at
    /// `max_chars`. Powers the Interact surface (summary/chronology/chat).
    pub async fn document_text(&self, doc_id: &str, max_chars: usize) -> Result<String> {
        let chunks = self.store.chunks_of_doc(doc_id).await?;
        let mut out = String::new();
        for chunk in chunks {
            // Child chunks duplicate their parent's text — reading order
            // is the parents (plus un-split legacy chunks) only.
            if crate::vector_store::parent_id(&chunk).is_some() {
                continue;
            }
            if out.len() >= max_chars {
                break;
            }
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&chunk.text);
        }
        if out.chars().count() > max_chars {
            out = out.chars().take(max_chars).collect();
        }
        Ok(out)
    }

    /// Bounded exact-text search over header chunks (see
    /// `VectorStore::search_text_contains`): citation variants
    /// in, candidate chunks out. Callers verify identity from
    /// `document_text` before trusting a hit.
    pub async fn search_chunks_text(
        &self,
        needles: &[String],
        limit: usize,
    ) -> Result<Vec<crate::vector_store::ChunkRecord>> {
        self.store.search_text_contains(needles, limit).await
    }

    /// Resolve a chunk id to its owning document: (document id, full
    /// text). Citations carry chunk ids (record UUIDs), while the
    /// source viewer and Interact need the document behind the chunk.
    pub async fn document_text_of_chunk(
        &self,
        chunk_id: &str,
        max_chars: usize,
    ) -> Result<(String, String)> {
        let record = self
            .store
            .get_by_ids(&[chunk_id.to_string()])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| {
                legal_rag_common::Error::NotFound(format!("chunk {chunk_id}"))
            })?;
        let text = self.document_text(&record.doc_id, max_chars).await?;
        Ok((record.doc_id, text))
    }

    pub fn indexed_doc_ids(&self) -> Vec<String> {
        self.doc_status
            .read()
            .expect("lock poisoned")
            .iter()
            .filter(|(_, r)| r.status == DocStatus::Ready)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Expose internals for the query service and batch runner.
    pub fn backends(
        &self,
    ) -> (
        Arc<dyn Embeddings>,
        Arc<dyn VectorStore>,
        Arc<dyn GraphStore>,
        Arc<dyn LlmClient>,
    ) {
        (
            self.embeddings.clone(),
            self.store.clone(),
            self.graph.clone(),
            self.llm.clone(),
        )
    }
}

/// Segment text into sentences, keeping the terminator with its sentence.
/// Boundaries: `.`, `!`, `?`, and the Devanagari danda `।` (each only when
/// followed by a space or end-of-text — a '.' between digits like "3.5"
/// still closes a usable piece, matching the splitter's historic
/// behaviour), plus newlines. Shared by child-splitting at ingest and by
/// pinpoint (sentence-level) citation extraction at query time.
pub(crate) fn split_sentences(text: &str) -> Vec<String> {
    let mut sentences: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        cur.push(c);
        if matches!(c, '.' | '!' | '?' | '।') {
            if chars.peek() == Some(&' ') || chars.peek().is_none() {
                sentences.push(std::mem::take(&mut cur));
            }
        } else if c == '\n' {
            sentences.push(std::mem::take(&mut cur));
        }
    }
    if !cur.trim().is_empty() {
        sentences.push(cur);
    }
    sentences
}

/// Sentence segmentation for pinpoint extraction: collapse line breaks
/// (extracted statute text is hard-wrapped mid-sentence) into spaces
/// first, then split on terminal punctuation only — so a "sentence" is
/// a complete sentence, never a wrapped line fragment.
pub(crate) fn split_sentences_flowing(text: &str) -> Vec<String> {
    let mut flowing = String::with_capacity(text.len());
    let mut last_space = true; // also trims the head
    for c in text.chars() {
        if c.is_whitespace() {
            if !last_space {
                flowing.push(' ');
                last_space = true;
            }
        } else {
            flowing.push(c);
            last_space = false;
        }
    }
    split_sentences(flowing.trim())
}

/// Split a parent chunk into child match-units of roughly `target` chars,
/// cutting at sentence boundaries (`.`, `!`, `?`, and the Devanagari
/// danda `।`). A single sentence longer than 2× target is hard-split at
/// char boundaries. Returns fewer than 2 pieces when the text is already
/// child-sized — callers then leave the parent searchable as-is.
/// One chunk's index-time augmentation (RAGFlow pattern).
#[derive(Debug, serde::Deserialize)]
pub struct AugmentItem {
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
}

/// The augmentation system prompt: keywords + questions per chunk.
const AUGMENT_SYSTEM: &str = "You generate search augmentation for a legal document index. \
For EACH numbered chunk return keywords (5-8 exact legal terms, section numbers, \
synonyms, and Hindi equivalents of the 2-3 most important terms) and questions \
(2-3 natural questions the chunk answers, phrased the way a lawyer or litigant \
would ask, at least one in Hinglish/Hindi if the chunk is Indian law). \
Reply with ONLY a JSON array, one object per chunk in order: \
[{\"keywords\": [\"...\"], \"questions\": [\"...\"]}]";

/// The augmentation prompt for a document's chunks, factored out of
/// [`augment_chunks`] so the Bedrock batch driver can submit the exact
/// same prompt without calling the LLM. Returns (system, user).
pub(crate) fn build_augment_prompt(
    title: Option<&str>,
    records: &[ChunkRecord],
) -> (&'static str, String) {
    let mut user = format!(
        "Document: {}\n\nChunks:\n",
        title.unwrap_or("(untitled)")
    );
    for (i, r) in records.iter().enumerate() {
        let excerpt: String = r.text.chars().take(600).collect();
        user.push_str(&format!("[{i}] {excerpt}\n\n"));
    }
    (AUGMENT_SYSTEM, user)
}

/// Generate keywords + questions for every chunk in ONE batched LLM
/// call (per document). Returns None on any failure — augmentation is
/// an enhancement, never a reason to fail an ingest.
pub async fn augment_chunks(
    llm: &dyn LlmClient,
    title: Option<&str>,
    records: &[ChunkRecord],
) -> Option<Vec<AugmentItem>> {
    if records.is_empty() {
        return Some(Vec::new());
    }
    let (system, user) = build_augment_prompt(title, records);
    let raw = llm.complete(system, &user).await.ok()?;
    crate::graph::parse_llm_json::<Vec<AugmentItem>>(&raw)
}

/// Section/article references in lowercased text, normalized as
/// "section 86" / "article 21".
pub fn find_section_refs(text_lower: &str) -> Vec<String> {
    find_section_refs_pos(text_lower)
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

/// Section/article references WITH their byte positions — hyperedge
/// construction pairs each reference with its nearest Act mention,
/// so multi-statute chunks don't cross-pair every Act with every
/// section.
pub fn find_section_refs_pos(text_lower: &str) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    for kind in ["section", "article"] {
        let mut offset = 0usize;
        let mut rest = text_lower;
        while let Some(pos) = rest.find(kind) {
            let after = &rest[pos + kind.len()..];
            let trimmed = after.trim_start();
            if trimmed.len() != after.len() || after.starts_with(|c: char| c.is_whitespace()) {
                let num: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !num.is_empty() {
                    let key = format!("{kind} {num}");
                    if !out.iter().any(|(k, _)| *k == key) {
                        out.push((key, offset + pos));
                    }
                }
            }
            offset += pos + kind.len();
            rest = &rest[pos + kind.len()..];
        }
    }
    out
}

/// Byte positions of every mention (canonical name or alias) of each
/// statute in the table, in lowercased text. Matching is by token
/// sequence (the same semantics as `statute_mentions`), so short
/// aliases like "ipc" never match inside other words.
pub fn statute_mention_positions(text_lower: &str) -> Vec<(&'static str, usize)> {
    // Tokenize with byte offsets.
    let mut tokens: Vec<(&str, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in text_lower.char_indices() {
        if c.is_alphanumeric() {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            tokens.push((&text_lower[s..i], s));
        }
    }
    if let Some(s) = start {
        tokens.push((&text_lower[s..], s));
    }
    let toks: Vec<&str> = tokens.iter().map(|(t, _)| *t).collect();
    let mut out = Vec::new();
    for (canonical, aliases) in crate::query::STATUTES {
        let mut forms: Vec<Vec<&str>> = vec![canonical.split_whitespace().collect()];
        for a in aliases.iter() {
            forms.push(a.split_whitespace().collect());
        }
        for form in forms {
            if form.is_empty() || form.len() > toks.len() {
                continue;
            }
            for w in 0..=(toks.len() - form.len()) {
                if toks[w..w + form.len()] == form[..] {
                    out.push((*canonical, tokens[w].1));
                }
            }
        }
    }
    out
}

/// Short slug for a hyperedge id: the Act's distinguishing word
/// ("indian penal code" → "penal", "income-tax act" → "income-tax").
fn act_slug(act: &str) -> String {
    const STOP: &[&str] = &["indian", "act", "of", "the", "code"];
    act.split_whitespace()
        .find(|w| !STOP.contains(w))
        .unwrap_or("act")
        .to_string()
}

/// Build hyperedge units for a document: group parent chunks by the
/// (Act, section) they belong to. Stamps `hyper_id` on member parents.
/// Returns (unit_text, member_ids, act, section) tuples to embed.
/// The Act comes from a statute mentioned in the chunk itself, or the
/// document title as a fallback (a doc titled "Section 86 IT Act"
/// scopes all its sections to that Act).
pub fn build_hyperedges(
    doc_id: &str,
    title: Option<&str>,
    records: &mut [ChunkRecord],
) -> Vec<(String, String, Vec<String>, String, String)> {
    let title_lower = title.unwrap_or_default().to_lowercase();
    let title_acts = crate::query::statute_mentions(&title_lower);
    let mut groups: Vec<(String, String, Vec<usize>)> = Vec::new();
    for (i, rec) in records.iter().enumerate() {
        let lower = rec.text.to_lowercase();
        // Pair each section reference with its NEAREST Act mention in
        // the chunk (by byte distance, preceding mentions preferred on
        // ties) — never the cross product, which would manufacture
        // wrong (Act, section) pairs in multi-statute chunks. The
        // title's Acts are the fallback only when the chunk names none.
        let act_positions = statute_mention_positions(&lower);
        for (section, sec_pos) in find_section_refs_pos(&lower) {
            let act: Option<String> = if act_positions.is_empty() {
                title_acts.first().map(|a| a.to_string())
            } else {
                act_positions
                    .iter()
                    .min_by_key(|(_, apos)| {
                        let d = (*apos as i64 - sec_pos as i64).abs();
                        // Prefer a mention at or before the section.
                        (d, if *apos <= sec_pos { 0 } else { 1 })
                    })
                    .map(|(a, _)| a.to_string())
            };
            let Some(act) = act else { continue };
            match groups
                .iter_mut()
                .find(|(a, s, _)| a == &act && s == &section)
            {
                Some((_, _, members)) => {
                    if !members.contains(&i) {
                        members.push(i);
                    }
                }
                None => groups.push((act, section, vec![i])),
            }
        }
    }
    let mut out = Vec::new();
    for (act, section, members) in groups {
        let member_ids: Vec<String> =
            members.iter().map(|&i| records[i].id.clone()).collect();
        let hid = format!(
            "{doc_id}#he-{}-{}",
            act_slug(&act),
            section.replace(' ', "")
        );
        let mut text = format!("{} — {}: ", title_case_act(&act), title_case_word(&section));
        for &i in members.iter().take(3) {
            let lead: String = records[i].text.chars().take(380).collect();
            text.push_str(&lead);
            text.push_str(" … ");
        }
        for &i in &members {
            // First edge wins the display stamp: a chunk spanning two
            // statutes belongs to several edges, but the chip shows
            // its primary one.
            records[i]
                .metadata
                .entry("hyper_id".to_string())
                .or_insert_with(|| hid.clone());
        }
        out.push((hid, text, member_ids, act, section));
    }
    out
}

fn title_case_act(act: &str) -> String {
    act.split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn title_case_word(s: &str) -> String {
    let mut parts = s.splitn(2, ' ');
    let kind = parts.next().unwrap_or_default();
    let num = parts.next().unwrap_or_default();
    format!("{} {}", title_case_act(kind), num)
}

pub(crate) fn split_children(text: &str, target: usize) -> Vec<String> {
    let text = text.trim();
    if text.chars().count() <= target {
        return vec![text.to_string()];
    }
    let sentences = split_sentences(text);
    let mut pieces: Vec<String> = Vec::new();
    let mut buf = String::new();
    for s in sentences {
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        if s.chars().count() > target * 2 {
            if !buf.is_empty() {
                pieces.push(std::mem::take(&mut buf));
            }
            let sc: Vec<char> = s.chars().collect();
            for w in sc.chunks(target) {
                pieces.push(w.iter().collect::<String>().trim().to_string());
            }
            continue;
        }
        if !buf.is_empty() && buf.chars().count() + s.chars().count() > target {
            pieces.push(std::mem::take(&mut buf));
        }
        if !buf.is_empty() {
            buf.push(' ');
        }
        buf.push_str(s);
        if buf.chars().count() >= target {
            pieces.push(std::mem::take(&mut buf));
        }
    }
    if !buf.trim().is_empty() {
        pieces.push(buf.trim().to_string());
    }
    pieces.into_iter().filter(|p| !p.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embeddings::MockEmbeddings;
    use crate::graph::InMemoryGraphStore;
    use crate::llm::MockLlm;
    use crate::vector_store::InMemoryVectorStore;

    #[test]
    fn section_refs_found_and_normalized() {
        let refs = find_section_refs("under section 86 of the act, and article 21 read with section 86");
        assert_eq!(refs, vec!["section 86".to_string(), "article 21".to_string()]);
        assert!(find_section_refs("sectional title only").is_empty());
    }

    #[test]
    fn hyperedges_group_by_act_and_section() {
        let mk = |id: &str, text: &str| ChunkRecord {
            id: id.to_string(),
            doc_id: "d1".to_string(),
            ordinal: 0,
            text: text.to_string(),
            embedding: vec![0.0; 4],
            metadata: HashMap::new(),
        };
        let mut records = vec![
            mk("d1#0", "Section 86 of the Information Technology Act provides a savings clause for other laws."),
            mk("d1#1", "Section 378 of the Indian Penal Code defines theft as dishonestly moving property."),
            mk("d1#2", "Nothing in section 86 shall affect any other law for the time being in force."),
        ];
        let edges = build_hyperedges("d1", Some("IT Act notes"), &mut records);
        // Chunk 0 names the IT Act itself; chunk 2 mentions only
        // "section 86" but inherits the Act from the document title
        // ("IT Act" matches the alias table) — so both group together.
        let it86 = edges.iter().find(|(_, _, _, a, s)| a == "information technology act" && s == "section 86");
        assert!(it86.is_some(), "edges: {edges:?}");
        let (_, _, members, _, _) = it86.unwrap();
        assert_eq!(members, &vec!["d1#0".to_string(), "d1#2".to_string()]);
        let ipc = edges.iter().find(|(_, _, _, a, _)| a == "indian penal code");
        assert!(ipc.is_some());
        assert!(records[0].metadata.contains_key("hyper_id"));
    }

    #[test]
    fn hyperedges_never_cross_pair_acts_and_sections() {
        // Regression (found live 2026-10-24): a chunk citing two
        // statutes must pair each section with its NEAREST Act —
        // (Contract Act, s.378) style phantom edges are exactly the
        // collisions hyperedges exist to prevent.
        let mut records = vec![ChunkRecord {
            id: "d9#0".to_string(),
            doc_id: "d9".to_string(),
            ordinal: 0,
            text: "Section 10 of the Indian Contract Act, 1872 provides that agreements made by free consent are contracts. Section 378 of the Indian Penal Code defines theft as dishonestly moving movable property. The punishment is in Section 379 of the Indian Penal Code.".to_string(),
            embedding: vec![0.0; 4],
            metadata: HashMap::new(),
        }];
        let edges = build_hyperedges("d9", None, &mut records);
        let pairs: Vec<(&str, &str)> = edges
            .iter()
            .map(|(_, _, _, a, s)| (a.as_str(), s.as_str()))
            .collect();
        assert!(pairs.contains(&("indian contract act", "section 10")), "{pairs:?}");
        assert!(pairs.contains(&("indian penal code", "section 378")), "{pairs:?}");
        assert!(pairs.contains(&("indian penal code", "section 379")), "{pairs:?}");
        assert!(!pairs.contains(&("indian contract act", "section 378")), "{pairs:?}");
        assert!(!pairs.contains(&("indian penal code", "section 10")), "{pairs:?}");
        assert_eq!(edges.len(), 3);
    }

    fn rag() -> RagAnything {
        RagAnything::new(
            RagAnythingConfig::default(),
            Arc::new(MockEmbeddings::new(16)),
            Arc::new(InMemoryVectorStore::new()),
            Arc::new(InMemoryGraphStore::new()),
            Arc::new(MockLlm::new(
                r#"{"entities":[{"name":"Acme","kind":"party","description":"buyer"}],"relations":[]}"#,
            )),
            500,
            50,
        )
    }

    #[test]
    fn sweep_interrupted_uploads_flips_only_stale_states() {
        // Piece 75: records a dead process left at Processing/Pending
        // become Failed with a re-upload explanation; Ready and
        // already-Failed records are untouched.
        let r = rag();
        let rec = |id: &str, status: DocStatus| DocStatusRecord {
            doc_id: id.to_string(),
            file_name: format!("{id}.pdf"),
            status,
            error: None,
            chunks: 0,
            modal_items: 0,
            updated_at: Utc::now(),
        };
        let mut status = HashMap::new();
        status.insert("doc-proc".to_string(), rec("doc-proc", DocStatus::Processing));
        status.insert("doc-pend".to_string(), rec("doc-pend", DocStatus::Pending));
        status.insert("doc-ready".to_string(), rec("doc-ready", DocStatus::Ready));
        let mut failed = rec("doc-failed", DocStatus::Failed);
        failed.error = Some("bad request: unsupported file type".to_string());
        status.insert("doc-failed".to_string(), failed);
        r.restore_documents(HashMap::new(), status);

        assert_eq!(r.sweep_interrupted_uploads(), 2);
        let proc = r.get_document_processing_status("doc-proc").unwrap();
        assert_eq!(proc.status, DocStatus::Failed);
        assert!(proc.error.unwrap().contains("interrupted"));
        let pend = r.get_document_processing_status("doc-pend").unwrap();
        assert_eq!(pend.status, DocStatus::Failed);
        let ready = r.get_document_processing_status("doc-ready").unwrap();
        assert_eq!(ready.status, DocStatus::Ready);
        assert!(ready.error.is_none());
        let failed = r.get_document_processing_status("doc-failed").unwrap();
        assert_eq!(failed.error.as_deref(), Some("bad request: unsupported file type"));
        // A second sweep is a no-op.
        assert_eq!(r.sweep_interrupted_uploads(), 0);
    }

    #[test]
    fn doc_meta_eligibility_rules() {
        let mut m = DocMeta::default();
        // No metadata: never excluded.
        assert!(m.eligible(Some("2015-01-01"), Some("IN")));
        m.effective_from = Some("1961-04-01".to_string());
        m.effective_to = Some("2023-04-01".to_string());
        m.jurisdiction = Some("IN".to_string());
        assert!(m.eligible(Some("2000-06-01"), None), "in force mid-range");
        assert!(!m.eligible(Some("1950-01-01"), None), "before effective_from");
        assert!(!m.eligible(Some("2023-04-01"), None), "effective_to is exclusive");
        assert!(m.eligible(Some("2023-03-31"), None), "last day in force");
        assert!(m.eligible(None, Some("in")), "jurisdiction is case-insensitive");
        assert!(!m.eligible(None, Some("US")), "wrong jurisdiction excluded");
        assert!(m.eligible(None, None), "no filters, no exclusion");
        m.superseded_by = Some("the 2023 Amendment Act".to_string());
        assert_eq!(m.stale_note().as_deref(), Some("Superseded by the 2023 Amendment Act"));
    }

    #[test]
    fn doc_meta_serde_backward_compat() {
        // Old snapshots without the FIX 1 fields must load as None.
        let old = r#"{"jurisdiction":"IN","effective_from":"1961-04-01"}"#;
        let m: DocMeta = serde_json::from_str(old).unwrap();
        assert_eq!(m.jurisdiction.as_deref(), Some("IN"));
        assert_eq!(m.forum, None);
        assert_eq!(m.state, None);
        assert_eq!(m.decided_on, None);
        assert_eq!(m.applicant, None);
        let round: DocMeta = serde_json::from_value(serde_json::to_value(&m).unwrap()).unwrap();
        assert_eq!(round.forum, None);
    }

    #[tokio::test]
    async fn ingest_v2_edges_from_appellate_language() {
        // Appellate-reversal language is invisible to V1's verb forms
        // (no "appeal allowed / impugned judgment set aside" pattern)
        // but V2's full-text ingest detection must catch it.
        let rag = rag();
        let text = "IN THE HIGH COURT OF JUDICATURE AT BOMBAY\nCivil Appeal No. 7 of 2023\n\
            Decided on 10 April 2024.\nIn Mehta v. Desai, the appeal is allowed and the impugned judgment is set aside.";
        let report = rag
            .process_document_complete("hc.md", text.as_bytes(), Some("Mehta v. Desai".into()), None)
            .await
            .unwrap();
        assert_eq!(report.treatments, 0, "V1 must not claim appellate language");
        assert_eq!(report.v2_treatments, 1, "V2 must catch the reversal");
        let edges = rag.v2_treatments().all();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].kind, crate::citator_v2::StoredV2Kind::Reversed);
        assert!(edges[0].target_name.contains("Mehta"));
        // Re-running the ingest path's detection over the same text
        // adds nothing (store dedup).
        assert_eq!(rag.v2_treatments().add(edges), 0);
    }

    #[tokio::test]
    async fn ingest_infers_forum_state_date() {
        let rag = rag();
        let text = "IN THE HIGH COURT OF JUDICATURE AT BOMBAY\nWrit Petition No. 5 of 2022\n\
            Decided on 15 March 2023.\nThe petition challenges the assessment order. The court held that \
            the assessment was valid and dismissed the petition with costs.";
        let report = rag
            .process_document_complete("mehta.md", text.as_bytes(), Some("Mehta v. Desai".into()), None)
            .await
            .unwrap();
        let meta = rag.document_meta(&report.doc_id).expect("meta present");
        assert_eq!(meta.forum.as_deref(), Some("HighCourt"));
        assert_eq!(meta.state.as_deref(), Some("MH"));
        assert_eq!(meta.decided_on.as_deref(), Some("2023-03-15"));
    }

    #[tokio::test]
    async fn merge_document_meta_overwrites_only_some_fields() {
        let rag = rag();
        let report = rag
            .process_document_complete("mehta.md", b"IN THE HIGH COURT OF JUDICATURE AT BOMBAY\nDecided on 15 March 2023.\nText.", Some("Mehta v. Desai".into()), None)
            .await
            .unwrap();
        // Override only the forum: inferred state/date must survive.
        let mut partial = DocMeta::default();
        partial.forum = Some("SupremeCourt".to_string());
        assert!(rag.merge_document_meta(&report.doc_id, partial));
        let meta = rag.document_meta(&report.doc_id).unwrap();
        assert_eq!(meta.forum.as_deref(), Some("SupremeCourt"));
        assert_eq!(meta.state.as_deref(), Some("MH"));
        assert_eq!(meta.decided_on.as_deref(), Some("2023-03-15"));
        assert!(!rag.merge_document_meta("no-such-doc", DocMeta::default()));
    }

    #[tokio::test]
    async fn backfill_doc_meta_fills_only_empty_and_idempotent() {
        let rag = rag();
        let text = "IN THE HIGH COURT OF JUDICATURE AT BOMBAY\nDecided on 15 March 2023.\n\
            The petition challenges the assessment order. The court held that \
            the assessment was valid and dismissed the petition with costs.";
        let report = rag
            .process_document_complete("mehta.md", text.as_bytes(), Some("Mehta v. Desai".into()), None)
            .await
            .unwrap();
        // Wipe the inferred metadata, then backfill must restore it
        // from title + first parent chunk — and a second run changes 0.
        assert!(rag.set_document_meta(&report.doc_id, DocMeta::default()));
        assert_eq!(rag.backfill_doc_meta().await.unwrap(), 1);
        let meta = rag.document_meta(&report.doc_id).unwrap();
        assert_eq!(meta.forum.as_deref(), Some("HighCourt"));
        assert_eq!(meta.state.as_deref(), Some("MH"));
        assert_eq!(meta.decided_on.as_deref(), Some("2023-03-15"));
        assert_eq!(rag.backfill_doc_meta().await.unwrap(), 0);
    }

    #[test]
    fn split_children_respects_sentences_and_size() {
        let text = "Section 86 deals with the share of a member of an association of persons. \
                    Where tax has already been charged on the association, the member's share shall not be taxed again. \
                    This provision applies notwithstanding anything contained in any other provision of this Act.";
        let pieces = split_children(text, 100);
        assert!(pieces.len() >= 2, "long parent must split: {pieces:?}");
        assert!(pieces.iter().all(|p| p.chars().count() <= 320), "pieces stay near target: {pieces:?}");
        // Every sentence survives intact somewhere in the pieces.
        let joined = pieces.join(" ");
        assert!(joined.contains("shall not be taxed again"));
        // Child-sized text is returned whole (caller keeps it searchable).
        assert_eq!(split_children("Short text.", 220).len(), 1);
        // Hindi danda boundaries work too.
        let hindi = "धारा 86 आयकर अधिनियम से संबंधित है। यह सदस्य के हिस्से पर कर का प्रावधान करती है। इसका उद्देश्य दोहरे कराधान को रोकना है।";
        assert!(split_children(hindi, 60).len() >= 2);
    }

    #[tokio::test]
    async fn ingest_creates_child_chunks_for_long_parents() {
        let rag = rag();
        let para = "The Commissioner shall, before making any assessment under this section, \
                    give the assessee a reasonable opportunity of being heard in the matter. \
                    Any order passed without such opportunity shall be void and of no effect in law. \
                    The assessee may prefer an appeal against the order within thirty days of its communication.";
        let text = format!("# Assessment\n\n{}", para.repeat(3));
        rag.process_document_complete("assessment.md", text.as_bytes(), None, None).await.unwrap();
        let (_e, store, _g, _l) = rag.backends();
        let all = store.all_chunks().await.unwrap();
        let children: Vec<_> = all.iter().filter(|c| crate::vector_store::parent_id(c).is_some()).collect();
        let parents: Vec<_> = all.iter().filter(|c| c.metadata.get("pc").map(|v| v == "parent").unwrap_or(false)).collect();
        assert!(!parents.is_empty(), "long parents must be tagged as context-only");
        assert!(children.len() >= 2, "children must be indexed, got {}", children.len());
        assert!(children.iter().all(|c| parents.iter().any(|p| Some(p.id.as_str()) == crate::vector_store::parent_id(c))));
        // Reading text (Interact) shows parents only — no duplicated spans.
        let doc_id = parents[0].doc_id.clone();
        let full = rag.document_text(&doc_id, 100_000).await.unwrap();
        assert_eq!(full.matches("reasonable opportunity").count(), 3, "each repetition appears once");
    }

    #[tokio::test]
    async fn ingest_detects_treatment_edges_and_backfill_is_idempotent() {
        let rag = rag();
        let report = rag
            .process_document_complete(
                "later.txt",
                b"We overrule Smith v. Jones. The holding in Smith v. Jones is no longer good law.",
                None,
                None,
            )
            .await
            .unwrap();
        assert!(report.treatments >= 1, "treatments: {}", report.treatments);
        assert_eq!(rag.treatment_count(), report.treatments);
        // Backfill re-scans the same parents: nothing new (dedupe).
        assert_eq!(rag.backfill_treatments().await.unwrap(), 0);
        assert_eq!(rag.treatment_count(), report.treatments);
        // Removing the document removes its treatment evidence too.
        let doc_id = rag.list_documents()[0].id.clone();
        rag.remove_document(&doc_id).await.unwrap();
        assert_eq!(rag.treatment_count(), 0);
    }

    #[tokio::test]
    async fn rename_document_changes_only_the_title() {
        let rag = rag();
        let report = rag
            .process_document_complete("note.txt", b"The notice period is two months.", Some("Old title".into()), None)
            .await
            .unwrap();
        assert_eq!(rag.doc_title(&report.doc_id).as_deref(), Some("Old title"));
        assert!(rag.rename_document(&report.doc_id, "New title"));
        assert_eq!(rag.doc_title(&report.doc_id).as_deref(), Some("New title"));
        assert_eq!(rag.list_documents()[0].title, "New title");
        // Content is untouched by a rename.
        let text = rag.document_text(&report.doc_id, 1_000).await.unwrap();
        assert!(text.contains("two months"), "{text}");
        assert!(!rag.rename_document("doc-missing", "Nope"));
    }

    #[tokio::test]
    async fn process_complete_indexes_text_and_table() {
        let rag = rag();
        let bytes = b"# Services Agreement\n\nAcme Corp hires Beta LLC.\n\n| item | price |\n|---|---|\n| work | 100 |\n";
        let report = rag.process_document_complete("agreement.md", bytes, None, None).await.unwrap();
        assert!(report.chunks >= 2); // text chunk + table modal chunk
        assert_eq!(report.modal_processed, 1);
        assert!(rag.is_document_fully_processed(&report.doc_id));
        let status = rag.get_document_processing_status(&report.doc_id).unwrap();
        assert_eq!(status.status, DocStatus::Ready);
    }

    /// Admin user-data purge foundation: ownership attribution
    /// (first uploader wins), per-user listing, and removal that
    /// takes the document out of every retrieval layer.
    #[tokio::test]
    async fn document_ownership_and_purge_removal() {
        let rag = rag();
        let mine = rag
            .process_document_complete(
                "mine.txt",
                b"Zqxwkj unique holding about river water sharing between riparian states.",
                None,
                None,
            )
            .await
            .unwrap();
        let other = rag
            .process_document_complete(
                "other.txt",
                b"Another document about municipal taxation and octroi duties.",
                None,
                None,
            )
            .await
            .unwrap();
        // Fresh documents are unowned until the upload route stamps.
        assert!(rag.documents_of_user("user-b").is_empty());
        assert!(rag.set_document_owner(&mine.doc_id, "user-b"));
        assert!(rag.set_document_owner(&other.doc_id, "user-a"));
        // First uploader wins: a re-stamp by someone else is refused.
        assert!(!rag.set_document_owner(&mine.doc_id, "user-a"));
        assert_eq!(rag.documents_of_user("user-b").len(), 1);
        assert_eq!(rag.documents_of_user("user-b")[0].id, mine.doc_id);

        // Removal: record, chunks and text all gone; the other
        // user's document is untouched.
        let removed = rag.remove_document(&mine.doc_id).await.unwrap();
        assert!(removed > 0);
        assert!(rag.documents_of_user("user-b").is_empty());
        assert!(rag.doc_title(&mine.doc_id).is_none());
        let (_e, store, _g, _l) = rag.backends();
        assert!(store.chunks_of_doc(&mine.doc_id).await.unwrap().is_empty());
        assert!(!store.chunks_of_doc(&other.doc_id).await.unwrap().is_empty());
        assert_eq!(rag.list_documents().len(), 1);
    }

    /// Corpus/Vault split: S3-ingested documents are corpus (never
    /// Vault documents); user uploads are not. The corpus backfill
    /// clears ingest-account owner stamps so corpus never reads as
    /// user data.
    #[tokio::test]
    async fn corpus_classification_and_owner_clear() {
        let info = |source_uri: &str| DocumentInfo {
            id: "doc-x".to_string(),
            title: "t".to_string(),
            source_uri: source_uri.to_string(),
            chars: 1,
            chunks: 1,
            chunk_ids: Vec::new(),
            ingested_at: chrono::Utc::now(),
            meta: DocMeta::default(),
            uploaded_by: None,
        };
        assert!(info("s3://indian-tribunal-judgments-lex-149/CESTAT/x.pdf").is_corpus());
        assert!(!info("my-brief.pdf").is_corpus());

        let rag = rag();
        let doc = rag
            .process_document_complete(
                "stamped.txt",
                b"Corpus backfill owner-clear test document about river disputes.",
                None,
                None,
            )
            .await
            .unwrap();
        assert!(rag.set_document_owner(&doc.doc_id, "ingest-account"));
        assert_eq!(rag.documents_of_user("ingest-account").len(), 1);
        assert!(rag.clear_document_owner(&doc.doc_id));
        assert!(rag.documents_of_user("ingest-account").is_empty());
        // Clearing again is a no-op.
        assert!(!rag.clear_document_owner(&doc.doc_id));
    }

    #[tokio::test]
    async fn process_is_idempotent() {
        let rag = rag();
        let bytes = b"Hello world, this is a test document.";
        let r1 = rag.process_document_complete("a.txt", bytes, None, None).await.unwrap();
        let r2 = rag.process_document_complete("a.txt", bytes, None, None).await.unwrap();
        assert!(r1.chunks > 0);
        assert_eq!(r2.chunks, 0);
    }

    #[tokio::test]
    async fn unsupported_type_fails_with_status() {
        let rag = rag();
        let err = rag.process_document_complete("a.xyz", b"data", None, None).await.unwrap_err();
        assert!(err.to_string().contains("unsupported file type"));
    }

    fn fixture(name: &str) -> Vec<u8> {
        // Shared with the ingest crate's test data (same workspace).
        let path = format!(
            "{}/../ingest/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&path).unwrap_or_else(|e| panic!("missing fixture {path}: {e}"))
    }

    #[tokio::test]
    async fn encrypted_pdf_round_trips_through_pipeline() {
        // The private-vault path (extract_chunks_with_password) and the
        // corpus path share prepared_pdf_bytes; exercise both here.
        let rag = rag();
        let enc = fixture("enc-aes256.pdf");
        let chunks = rag
            .extract_chunks_with_password(
                "enc-aes256.pdf",
                &enc,
                rag.embeddings.clone(),
                Some("test-fixture-pw"),
            )
            .await
            .unwrap();
        let joined = chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains("Section 86 of the Information Technology Act"),
            "decrypted chunks must carry the fixture text, got: {joined}"
        );
        let plain = fixture("plain.pdf");
        let plain_chunks = rag
            .extract_chunks("plain.pdf", &plain)
            .await
            .unwrap();
        let plain_joined = plain_chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, plain_joined, "encrypted and plain must chunk identically");
    }

    #[tokio::test]
    async fn encrypted_pdf_errors_are_distinct_in_pipeline() {
        let rag = rag();
        let enc = fixture("enc-rc4.pdf");
        let err = rag
            .process_document_complete_with_password("enc-rc4.pdf", &enc, None, None, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("password-protected"),
            "no-password case must name protection, got {err}"
        );
        let err = rag
            .process_document_complete_with_password(
                "enc-rc4.pdf",
                &enc,
                None,
                None,
                Some("wrong-password"),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("wrong file password"),
            "wrong-password case must be distinct, got {err}"
        );
        // Unprotected + password: ignored, normal path.
        let plain = fixture("plain.pdf");
        let report = rag
            .process_document_complete_with_password(
                "plain.pdf",
                &plain,
                None,
                None,
                Some("test-fixture-pw"),
                None,
            )
            .await
            .unwrap();
        assert!(report.chunks > 0);
    }

    #[test]
    fn augment_prompt_builder_matches_the_live_call() {
        // The batch driver must submit the exact prompt the live path
        // sends: same system text, same per-chunk excerpts (600 chars),
        // same numbering.
        let records = vec![
            ChunkRecord {
                id: "c0".into(),
                doc_id: "d1".into(),
                ordinal: 0,
                text: "Section 86 saves other laws.".into(),
                embedding: vec![],
                metadata: HashMap::new(),
            },
            ChunkRecord {
                id: "c1".into(),
                doc_id: "d1".into(),
                ordinal: 1,
                text: "The royalty is Rs 310 per tonne.".into(),
                embedding: vec![],
                metadata: HashMap::new(),
            },
        ];
        let (system, user) = build_augment_prompt(Some("IT Act notes"), &records);
        assert!(system.contains("JSON array"));
        assert!(user.contains("Document: IT Act notes"));
        assert!(user.contains("[0] Section 86 saves other laws."));
        assert!(user.contains("[1] The royalty is Rs 310 per tonne."));
        // Untitled documents keep the placeholder.
        let (_, untitled) = build_augment_prompt(None, &records);
        assert!(untitled.contains("Document: (untitled)"));
    }

    #[test]
    fn doc_meta_phasec_fields_serde() {
        // Old snapshots without the Phase C fields load as None,
        // and None fields stay out of the serialized form (the PG
        // JSONB column and JSON snapshots see no shape change).
        let old = r#"{"jurisdiction":"IN"}"#;
        let m: DocMeta = serde_json::from_str(old).unwrap();
        assert_eq!(m.ingest_shard, None);
        assert_eq!(m.extraction_model, None);
        assert_eq!(m.prompt_version, None);
        let serialized = serde_json::to_string(&m).unwrap();
        assert!(!serialized.contains("ingest_shard"), "{serialized}");
        // New fields round-trip.
        let full = DocMeta {
            ingest_shard: Some("shard-001".to_string()),
            extraction_model: Some("gpt-oss-120b".to_string()),
            prompt_version: Some("v3".to_string()),
            ..Default::default()
        };
        let round: DocMeta =
            serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
        assert_eq!(round, full);
    }

    fn phasec_chunk(
        id: &str,
        ordinal: usize,
        text: &str,
        pc: &str,
    ) -> PreparedChunk {
        PreparedChunk {
            chunk_id: id.to_string(),
            ordinal,
            text: text.to_string(),
            embedding: vec![0.1; 16],
            pc: pc.to_string(),
            parent_id: None,
            aug_kind: None,
            source_id: None,
            aug_keywords: None,
        }
    }

    fn phasec_doc() -> PreparedDocument {
        let mut p0 = phasec_chunk(
            "p0",
            0,
            "Acme Corp pays Beta LLC under the services agreement. The royalty is Rs 310 per tonne.",
            "parent",
        );
        p0.aug_keywords = Some("acme, royalty".to_string());
        let mut c0 = phasec_chunk("p0#c0", 0, "Acme Corp pays Beta LLC under the services agreement.", "child");
        c0.parent_id = Some("p0".to_string());
        let mut c1 = phasec_chunk("p0#c1", 0, "The royalty is Rs 310 per tonne.", "child");
        c1.parent_id = Some("p0".to_string());
        let mut q0 = phasec_chunk("p0#q0", 0, "Who pays whom under the agreement?", "aug");
        q0.aug_kind = Some("question".to_string());
        q0.source_id = Some("p0".to_string());
        let mut kw = phasec_chunk("p0#kw", 0, "acme royalty", "aug");
        kw.aug_kind = Some("keywords".to_string());
        kw.source_id = Some("p0".to_string());
        let p1 = phasec_chunk(
            "p1",
            1,
            "The notice period is two months from the date of communication.",
            "parent",
        );
        PreparedDocument {
            doc_id: "doc-0123456789ab".to_string(),
            source_uri: "s3://corpus-bucket/CESTAT/2026/case.pdf".to_string(),
            title: "Acme v. Beta".to_string(),
            shard_id: "shard-001".to_string(),
            route: "spot-vllm".to_string(),
            model: "gpt-oss-120b".to_string(),
            prompt_version: "v3".to_string(),
            llm_pending: false,
            chunks: vec![p0, c0, c1, q0, kw, p1],
            entities: vec![
                PreparedEntity {
                    name: "Acme Corp".to_string(),
                    kind: "party".to_string(),
                    chunk_ids: vec!["p0".to_string()],
                },
                PreparedEntity {
                    name: "Beta LLC".to_string(),
                    kind: String::new(),
                    chunk_ids: vec!["p0".to_string(), "p1".to_string()],
                },
            ],
            relations: vec![PreparedRelation {
                from: "Acme Corp".to_string(),
                to: "Beta LLC".to_string(),
                predicate: "pays".to_string(),
                chunk_ids: vec!["p0".to_string()],
            }],
        }
    }

    #[tokio::test]
    async fn phasec_fresh_apply_stores_vectors_graph_registry() {
        let rag = rag();
        let events: Arc<std::sync::Mutex<Vec<crate::manifest::ManifestEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        rag.set_manifest_hook(Arc::new(move |e| sink.lock().unwrap().push(e)));
        let report = rag.apply_prepared_document(phasec_doc()).await.unwrap();
        assert!(!report.skipped);
        assert_eq!(report.chunks_stored, 6, "2 parents + 2 children + 2 aux, no hyperedges in this text");
        assert_eq!(report.entities, 2);
        assert_eq!(report.relations, 1);
        assert!(rag.is_indexed("doc-0123456789ab"));
        let status = rag.get_document_processing_status("doc-0123456789ab").unwrap();
        assert_eq!(status.status, DocStatus::Ready);
        assert_eq!(status.chunks, 2);

        let info = rag.doc_info("doc-0123456789ab").unwrap();
        assert!(info.is_corpus());
        assert_eq!(info.chunks, 2);
        assert_eq!(info.chunk_ids, vec!["p0".to_string(), "p1".to_string()]);
        assert_eq!(info.meta.ingest_shard.as_deref(), Some("shard-001"));
        assert_eq!(info.meta.extraction_model.as_deref(), Some("gpt-oss-120b"));
        assert_eq!(info.meta.prompt_version.as_deref(), Some("v3"));
        assert!(info.uploaded_by.is_none());

        let (_e, store, graph, _l) = rag.backends();
        let all = store.all_chunks().await.unwrap();
        assert_eq!(all.len(), 6);
        let by_id = |id: &str| all.iter().find(|c| c.id == id).unwrap();
        // Split parent is context-only; unsplit parent stays searchable.
        assert_eq!(by_id("p0").metadata.get("pc").map(String::as_str), Some("parent"));
        assert!(!by_id("p1").metadata.contains_key("pc"));
        assert!(crate::vector_store::is_searchable(by_id("p1")));
        assert!(!crate::vector_store::is_searchable(by_id("p0")));
        assert_eq!(by_id("p0#c0").metadata.get("parent_id").map(String::as_str), Some("p0"));
        assert_eq!(by_id("p0#q0").metadata.get("pc").map(String::as_str), Some("aug"));
        assert_eq!(by_id("p0#q0").metadata.get("aug_kind").map(String::as_str), Some("question"));
        assert_eq!(by_id("p0#q0").metadata.get("source_id").map(String::as_str), Some("p0"));
        assert_eq!(by_id("p0").metadata.get("aug_keywords").map(String::as_str), Some("acme, royalty"));
        assert_eq!(
            by_id("p0").metadata.get("aug_questions").map(String::as_str),
            Some("Who pays whom under the agreement?")
        );
        assert_eq!(graph.entity_count().await, 2);
        assert_eq!(graph.relation_count().await, 1);
        let entities = graph.all_entities().await.unwrap();
        let beta = entities.iter().find(|e| e.name == "Beta LLC").unwrap();
        assert_eq!(beta.kind, "unknown", "empty kind maps like the live path");
        assert_eq!(beta.chunk_ids.len(), 2);
        let relations = graph.all_relations().await.unwrap();
        assert_eq!(relations[0].description, "pays", "predicate stored as description");

        // Manifest: Done per parent ordinal.
        let done: Vec<i32> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.status() == "done")
            .map(|e| e.chunk_index())
            .collect();
        assert_eq!(done, vec![0, 1]);
    }

    #[tokio::test]
    async fn phasec_reapply_skips_ready_document() {
        let rag = rag();
        rag.apply_prepared_document(phasec_doc()).await.unwrap();
        let (_e, store, _g, _l) = rag.backends();
        let before = store.len().await;
        let report = rag.apply_prepared_document(phasec_doc()).await.unwrap();
        assert!(report.skipped);
        assert_eq!(report.chunks_stored, 0);
        assert_eq!(report.entities, 0);
        assert_eq!(report.relations, 0);
        assert_eq!(store.len().await, before);
    }

    #[tokio::test]
    async fn phasec_partial_then_apply_replaces_without_duplicates() {
        let rag = rag();
        rag.apply_prepared_document(phasec_doc()).await.unwrap();
        // Simulate an interrupted state: status no longer Ready,
        // plus an orphan chunk + graph provenance the registry
        // never learned about.
        let (docs, mut status) = rag.snapshot_documents();
        status.get_mut("doc-0123456789ab").unwrap().status = DocStatus::Failed;
        rag.restore_documents(docs, status);
        let (_e, store, graph, _l) = rag.backends();
        store
            .upsert(vec![ChunkRecord {
                id: "orphan-1".to_string(),
                doc_id: "doc-0123456789ab".to_string(),
                ordinal: 9,
                text: "orphaned partial chunk".to_string(),
                embedding: vec![0.2; 16],
                metadata: HashMap::new(),
            }])
            .await
            .unwrap();
        graph
            .upsert_entities(vec![Entity {
                name: "Orphan Entity".to_string(),
                kind: "party".to_string(),
                description: String::new(),
                chunk_ids: vec!["orphan-1".to_string()],
            }])
            .await
            .unwrap();

        // Re-apply with fresh chunk ids.
        let mut v2 = phasec_doc();
        for chunk in &mut v2.chunks {
            chunk.chunk_id = format!("v2-{}", chunk.chunk_id);
            if let Some(p) = &mut chunk.parent_id {
                *p = format!("v2-{p}");
            }
            if let Some(s) = &mut chunk.source_id {
                *s = format!("v2-{s}");
            }
        }
        for e in &mut v2.entities {
            e.chunk_ids = e.chunk_ids.iter().map(|id| format!("v2-{id}")).collect();
        }
        for r in &mut v2.relations {
            r.chunk_ids = r.chunk_ids.iter().map(|id| format!("v2-{id}")).collect();
        }
        let report = rag.apply_prepared_document(v2).await.unwrap();
        assert!(!report.skipped);
        let stored = store.chunks_of_doc("doc-0123456789ab").await.unwrap();
        let mut ids: Vec<&str> = stored.iter().map(|c| c.id.as_str()).collect();
        ids.sort();
        assert_eq!(
            ids,
            vec!["v2-p0", "v2-p0#c0", "v2-p0#c1", "v2-p0#kw", "v2-p0#q0", "v2-p1"],
            "v1 chunks and the orphan must be gone, no duplicates"
        );
        let names: Vec<String> = graph
            .all_entities()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(!names.contains(&"Orphan Entity".to_string()), "{names:?}");
        assert_eq!(graph.entity_count().await, 2);
        let info = rag.doc_info("doc-0123456789ab").unwrap();
        assert_eq!(info.chunk_ids, vec!["v2-p0".to_string(), "v2-p1".to_string()]);
        assert!(rag.is_indexed("doc-0123456789ab"));
    }

    /// Chunk-first form of phasec_doc(): same parents/children,
    /// no aug chunks, no graph, llm_pending set.
    fn phasec_doc_chunk_first() -> PreparedDocument {
        let mut doc = phasec_doc();
        doc.route = "chunk-first".to_string();
        doc.model = "BAAI/bge-m3".to_string();
        doc.prompt_version = "chunker-v1-1200x200".to_string();
        doc.llm_pending = true;
        doc.chunks.retain(|c| c.pc != "aug");
        for chunk in &mut doc.chunks {
            chunk.aug_keywords = None;
        }
        doc.entities.clear();
        doc.relations.clear();
        doc
    }

    #[tokio::test]
    async fn phasec_chunk_first_then_enrich() {
        let rag = rag();
        // Chunk-first apply: chunks stored, no graph, pending set.
        let report = rag
            .apply_prepared_document(phasec_doc_chunk_first())
            .await
            .unwrap();
        assert!(!report.skipped && !report.enriched);
        assert_eq!(report.chunks_stored, 4, "2 parents + 2 children");
        assert_eq!(report.entities, 0);
        assert!(rag.is_indexed("doc-0123456789ab"));
        let info = rag.doc_info("doc-0123456789ab").unwrap();
        assert!(info.meta.llm_pending);
        assert_eq!(info.meta.extraction_model.as_deref(), Some("BAAI/bge-m3"));
        let (_e, store, graph, _l) = rag.backends();
        assert_eq!(store.len().await, 4);
        assert_eq!(graph.entity_count().await, 0);

        // Pending re-apply skips.
        let report = rag
            .apply_prepared_document(phasec_doc_chunk_first())
            .await
            .unwrap();
        assert!(report.skipped && !report.enriched);

        // Full apply enriches: aug chunks + graph land, pending clears.
        let report = rag.apply_prepared_document(phasec_doc()).await.unwrap();
        assert!(!report.skipped && report.enriched);
        assert_eq!(report.chunks_stored, 6);
        assert_eq!(report.entities, 2);
        assert_eq!(report.relations, 1);
        assert_eq!(store.len().await, 6, "replaced, not duplicated");
        assert_eq!(graph.entity_count().await, 2);
        let info = rag.doc_info("doc-0123456789ab").unwrap();
        assert!(!info.meta.llm_pending);
        assert_eq!(info.meta.extraction_model.as_deref(), Some("gpt-oss-120b"));

        // Either form re-applied now skips (no downgrade path).
        let report = rag.apply_prepared_document(phasec_doc()).await.unwrap();
        assert!(report.skipped && !report.enriched);
        let report = rag
            .apply_prepared_document(phasec_doc_chunk_first())
            .await
            .unwrap();
        assert!(report.skipped && !report.enriched);
        assert_eq!(graph.entity_count().await, 2, "graph survives replay");
    }

    #[tokio::test]
    async fn phasec_pending_payload_with_graph_is_rejected() {
        let rag = rag();
        let mut doc = phasec_doc_chunk_first();
        doc.entities = phasec_doc().entities;
        let err = rag.apply_prepared_document(doc).await.unwrap_err();
        assert!(err.to_string().contains("llm_pending"), "{err}");
        let mut doc = phasec_doc_chunk_first();
        doc.chunks = phasec_doc().chunks; // carries aug chunks + keywords
        let err = rag.apply_prepared_document(doc).await.unwrap_err();
        assert!(err.to_string().contains("llm_pending"), "{err}");
        let (_e, store, _g, _l) = rag.backends();
        assert_eq!(store.len().await, 0);
    }

    #[tokio::test]
    async fn phasec_wrong_dim_embedding_stores_nothing() {
        let rag = rag();
        let mut doc = phasec_doc();
        doc.chunks[0].embedding = vec![0.1; 8];
        let err = rag.apply_prepared_document(doc).await.unwrap_err();
        assert!(err.to_string().contains("expected 16"), "{err}");
        let (_e, store, graph, _l) = rag.backends();
        assert_eq!(store.len().await, 0);
        assert_eq!(graph.entity_count().await, 0);
        assert!(rag.doc_info("doc-0123456789ab").is_none());
        assert!(!rag.is_indexed("doc-0123456789ab"));
    }

    #[tokio::test]
    async fn phasec_entity_referencing_child_is_rejected() {
        let rag = rag();
        let mut doc = phasec_doc();
        doc.entities[0].chunk_ids = vec!["p0#c0".to_string()];
        let err = rag.apply_prepared_document(doc).await.unwrap_err();
        assert!(err.to_string().contains("parent chunks"), "{err}");
        let (_e, store, _g, _l) = rag.backends();
        assert_eq!(store.len().await, 0);
        assert!(rag.doc_info("doc-0123456789ab").is_none());
    }

    #[tokio::test]
    async fn phasec_validation_rejects_non_corpus_and_bad_ids() {
        let rag = rag();
        let mut doc = phasec_doc();
        doc.source_uri = "my-upload.pdf".to_string();
        assert!(rag.apply_prepared_document(doc).await.is_err());
        let mut doc = phasec_doc();
        doc.doc_id = "doc-xyz".to_string();
        assert!(rag.apply_prepared_document(doc).await.is_err());
        let mut doc = phasec_doc();
        doc.chunks.push(doc.chunks[0].clone());
        let err = rag.apply_prepared_document(doc).await.unwrap_err();
        assert!(err.to_string().contains("duplicate chunk_id"), "{err}");
        let mut doc = phasec_doc();
        doc.chunks[1].parent_id = Some("nope".to_string());
        assert!(rag.apply_prepared_document(doc).await.is_err());
        let (_e, store, _g, _l) = rag.backends();
        assert_eq!(store.len().await, 0);
    }

    #[tokio::test]
    async fn phasec_hyperedges_and_citator_run() {
        let rag = rag();
        let mut doc = phasec_doc();
        doc.title = "IT Act notes".to_string();
        doc.chunks.retain(|c| c.pc == "parent");
        doc.chunks[0].text =
            "Section 86 of the Information Technology Act provides a savings clause. We overrule Smith v. Jones."
                .to_string();
        doc.chunks[0].aug_keywords = None;
        doc.entities.clear();
        doc.relations.clear();
        let report = rag.apply_prepared_document(doc).await.unwrap();
        assert!(report.chunks_stored > 2, "hyperedge unit stored: {}", report.chunks_stored);
        let (_e, store, _g, _l) = rag.backends();
        let all = store.all_chunks().await.unwrap();
        let hyper: Vec<_> = all
            .iter()
            .filter(|c| c.metadata.get("pc").map(|v| v == "hyper").unwrap_or(false))
            .collect();
        assert_eq!(hyper.len(), 1);
        assert_eq!(hyper[0].metadata.get("hyper_section").map(String::as_str), Some("section 86"));
        let p0 = all.iter().find(|c| c.id == "p0").unwrap();
        assert!(p0.metadata.contains_key("hyper_id"));
        assert!(rag.treatment_count() >= 1, "citator V1 ran over the parent text");
    }

    #[tokio::test]
    async fn phasec_mid_apply_failure_cleans_up() {
        use async_trait::async_trait;
        struct FailingGraphStore {
            inner: InMemoryGraphStore,
        }
        #[async_trait]
        impl crate::graph::GraphStore for FailingGraphStore {
            async fn upsert_entities(&self, _entities: Vec<Entity>) -> Result<()> {
                Err(legal_rag_common::Error::Storage("graph boom".to_string()))
            }
            async fn upsert_relations(&self, relations: Vec<Relation>) -> Result<()> {
                self.inner.upsert_relations(relations).await
            }
            async fn neighbors(&self, name: &str) -> Result<Vec<(Entity, Relation)>> {
                self.inner.neighbors(name).await
            }
            async fn entities_in_chunks(&self, ids: &[String]) -> Result<Vec<Entity>> {
                self.inner.entities_in_chunks(ids).await
            }
            async fn entity_count(&self) -> usize {
                self.inner.entity_count().await
            }
            async fn relation_count(&self) -> usize {
                self.inner.relation_count().await
            }
            async fn all_entities(&self) -> Result<Vec<Entity>> {
                self.inner.all_entities().await
            }
            async fn all_relations(&self) -> Result<Vec<Relation>> {
                self.inner.all_relations().await
            }
            async fn remove_chunks(&self, ids: &[String]) -> Result<()> {
                self.inner.remove_chunks(ids).await
            }
        }
        let store = Arc::new(InMemoryVectorStore::new());
        let failing_rag = RagAnything::new(
            RagAnythingConfig::default(),
            Arc::new(MockEmbeddings::new(16)),
            store.clone(),
            Arc::new(FailingGraphStore { inner: InMemoryGraphStore::new() }),
            Arc::new(MockLlm::new("{}")),
            500,
            50,
        );
        let err = failing_rag.apply_prepared_document(phasec_doc()).await.unwrap_err();
        assert!(err.to_string().contains("graph boom"), "{err}");
        // Vectors were upserted before the graph step; cleanup
        // must have removed them, and no registry entry remains.
        assert_eq!(store.len().await, 0);
        assert!(failing_rag.doc_info("doc-0123456789ab").is_none());
        assert!(!failing_rag.is_indexed("doc-0123456789ab"));
        let status = failing_rag.get_document_processing_status("doc-0123456789ab").unwrap();
        assert_eq!(status.status, DocStatus::Failed);
        // A retry against a healthy graph applies cleanly (the
        // Failed record takes the partial-replace path).
        let rag2 = rag();
        assert!(rag2.apply_prepared_document(phasec_doc()).await.is_ok());
    }

    #[tokio::test]
    async fn augment_chunks_still_works_after_the_prompt_refactor() {
        let llm = MockLlm::new(
            r#"[{"keywords":["section 86"],"questions":["What does section 86 save?"]},{"keywords":["royalty"],"questions":["What is the royalty?"]}]"#,
        );
        let records = vec![ChunkRecord {
            id: "c0".into(),
            doc_id: "d1".into(),
            ordinal: 0,
            text: "Section 86 saves other laws.".into(),
            embedding: vec![],
            metadata: HashMap::new(),
        }];
        let items = augment_chunks(&llm, Some("t"), &records).await.unwrap();
        // The mock returns two items; the function returns the parsed
        // array as-is (the live path indexes it by chunk position).
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].keywords, vec!["section 86"]);
    }
}
