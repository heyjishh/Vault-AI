//! Record builder: shard scope -> documents -> chunks -> merged
//! extraction records.
//!
//! Ported / replicated from production code (cited at each site):
//! - MERGED_SYSTEM / merged_system_group8 / record_user / StripRules:
//!   tools/batch_gates/gates-bin/src/main.rs.
//! - content_doc_id: crates/rag/src/pipeline.rs:768 (private;
//!   replicated exactly — "doc-" + first 12 hex of sha256 via the
//!   [..16] slice on format!("doc-{:x}")).
//! - split_children / split_sentences: crates/rag/src/pipeline.rs
//!   :1873 / :1589 (pub(crate); replicated until integration makes
//!   them pub).
//! - Parser call: get_parser("auto", ..) + separate_content, the
//!   same entry process_inner uses (pipeline.rs:933), except OCR is
//!   disabled in the parser config: Phase C runs OCR as its own
//!   stage, so a no-text PDF must surface here as ocr_needed rather
//!   than OCRing inline inside the records stage.
//! - Chunker: crates/ingest/src/chunk.rs (1200/200 defaults). Chunk
//!   ids are made deterministic ("{doc_id}#{ordinal}") instead of
//!   the chunker's random UUIDs: Phase C re-runs and resume must
//!   reproduce identical ids for embeddings/outputs to join up.
//!   Children keep the pipeline id scheme ("{parent}#c{n}").

use std::collections::HashMap;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use async_trait::async_trait;
use legal_rag_ingest::chunk::Chunker;
use legal_rag_ingest::s3::S3Source;
use legal_rag_rag::config::RagAnythingConfig;
use legal_rag_rag::content::separate_content;
use legal_rag_rag::parser::get_parser;
use sha2::{Digest, Sha256};

use crate::contracts::{
    chunk_content_hash, chunker_version_for, now_rfc3339, parse_key_metadata, shard_key,
    ChildLite, ChunkLite, ChunkSet, DedupeRow, DocumentRow, Family, OcrQueueRow, Record, Scope,
    ShardManifest, TextRow, EMBED_DIM, EMBED_MAX_LENGTH, EMBED_MODEL, EMBED_MODEL_REVISION,
    EMBED_POOLING, FROZEN_CHUNK_OVERLAP, FROZEN_CHUNK_SIZE, RECORDS_SCHEMA_VERSION,
};
use crate::manifest::save_manifest;
use crate::store::{read_jsonl, write_jsonl, PhasecStore};

/// Appendix A production prompt, verbatim (batch-inference-10k-plan.md;
/// copied from gates MERGED_SYSTEM, gates-bin/src/main.rs:53).
/// Single source of truth: contracts::MERGED_SYSTEM.
pub const MERGED_SYSTEM: &str = crate::contracts::MERGED_SYSTEM;

/// The system prompt for a record of `group` chunks. Group 5 is
/// Appendix A verbatim; other groups widen mechanically exactly as
/// gates merged_system_group8 does (only the chunk-count references
/// change).
pub fn merged_system(group: usize) -> String {
    if group == 5 {
        return MERGED_SYSTEM.to_string();
    }
    MERGED_SYSTEM
        .replace(
            "up to 5 sequential chunks (`c1` to `c5`)",
            &format!("up to {group} sequential chunks (`c1` to `c{group}`)"),
        )
        .replace(
            "surrounding chunks (`c1`–`c5`)",
            &format!("surrounding chunks (`c1`–`c{group}`)"),
        )
}

/// Record user prompt, gates format (record_user, gates-bin:318):
/// "Document: {title}\n\nc1:\n{text}\n\nc2:\n...".
pub fn record_user(title: &str, texts: &[String]) -> String {
    let mut u = format!("Document: {title}\n\n");
    for (i, t) in texts.iter().enumerate() {
        u.push_str(&format!("c{}:\n{t}\n\n", i + 1));
    }
    u
}

// ---------------------------------------------------------------------------
// Strip classifier (ported from gates StripRules, gates-bin:548-601)
// ---------------------------------------------------------------------------

struct StripRules {
    appearance: regex::Regex,
    counsel_line: regex::Regex,
    cause_list: regex::Regex,
    roster: regex::Regex,
    adjourn: regex::Regex,
    case_no: regex::Regex,
    substantive: regex::Regex,
}

impl StripRules {
    fn new() -> Self {
        let re = |p: &str| regex::Regex::new(p).expect("strip regex compiles");
        Self {
            appearance: re(r"(?i)\b(for the (appellant|respondent|petitioner|applicant|plaintiff|defendant|accused|state|union)|appearing for|appearances?\s*:|counsel for|advocate for)\b"),
            counsel_line: re(r"(?i)\b(sr\.?\s*adv\.?|adv\.|aor|senior advocate|advocate-on-record)\b"),
            cause_list: re(r"(?i)\bcause list\b"),
            roster: re(r"(?i)\b(coram|before\s*:|hon'?ble\s+(mr\.?|mrs\.?|ms\.?|dr\.?)?\s*justice)\b"),
            adjourn: re(r"(?i)\b(list on|listed on|post on|posted on|adjourned to|stand over|next date|put up on|re-?notify|mention on|heard in part)\b"),
            case_no: re(r"(?i)\b(w\.?p\.?|crl\.?|civil|criminal|s\.?l\.?p\.?|appeal|petition|application|case|no\.)\s*(no\.?)?\s*\d{1,6}\s*(/|of)\s*(19|20)\d{2}\b"),
            substantive: re(r"(?i)\b(held|holds|section|article|appeal (is )?(allowed|dismissed)|petition (is )?(allowed|dismissed)|penalty|compensation|directed|direction|liable|liability|convict|acquit|sentence|injunction|stay (is )?(granted|vacated)|prima facie|ratio|precedent|overrul|distinguish|follow(ed|s)?|in view of|we are of the opinion|consequently|therefore|order(ed)? that|shall pay|shall deposit|dismissed as|allowed in part)\b"),
        }
    }

    fn classify(&self, text: &str) -> Option<&'static str> {
        let t = text.trim();
        let chars = t.chars().count();
        let substantive_hits = self.substantive.find_iter(t).count();
        if self.cause_list.is_match(t) && self.case_no.find_iter(t).count() >= 3 {
            return Some("cause_list");
        }
        if substantive_hits >= 2 {
            return None;
        }
        if self.appearance.is_match(t)
            && self.counsel_line.find_iter(t).count() >= 2
            && substantive_hits == 0
        {
            return Some("appearance_block");
        }
        if self.roster.is_match(t) && chars < 600 && substantive_hits == 0 {
            return Some("bench_roster");
        }
        if self.adjourn.is_match(t) && chars < 800 && substantive_hits <= 1 {
            return Some("adjournment");
        }
        None
    }
}

/// Some(reason) = strip this chunk from LLM extraction (the chunk
/// itself remains retrievable; strip skips extraction only).
pub fn classify_strip(text: &str) -> Option<&'static str> {
    static RULES: OnceLock<StripRules> = OnceLock::new();
    RULES.get_or_init(StripRules::new).classify(text)
}

/// Exact-duplicate key for a record's texts: sha256 hex of the
/// whitespace-collapsed lowercase joined texts. Stronger than the
/// gates' FNV sampling hash; semantics stay lossless-exact (only
/// whitespace/case variants of identical text collide).
pub fn record_dedupe_key(texts: &[String]) -> String {
    let joined = texts
        .iter()
        .map(|t| t.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    let mut hasher = Sha256::new();
    hasher.update(joined.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Content doc id, replicated from pipeline.rs:768:
/// format!("doc-{:x}", sha256(bytes))[..16] — "doc-" + 12 hex chars.
pub fn content_doc_id(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("doc-{:x}", hasher.finalize())[..16].to_string()
}

/// Full sha256 hex of the file bytes (documents.jsonl identity;
/// doc_id is its 12-hex prefix form).
pub fn full_content_hash(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// PDF page count via lopdf (same reader parser.rs uses for its
/// page-count fallback). None for non-PDF bytes or any parse
/// failure/panic — page count is metadata, never a build blocker.
pub fn pdf_page_count(bytes: &[u8]) -> Option<u64> {
    if !bytes.starts_with(b"%PDF") {
        return None;
    }
    let owned = bytes.to_vec();
    let result = std::panic::catch_unwind(move || {
        lopdf::Document::load_mem(&owned).ok().map(|doc| doc.get_pages().len() as u64)
    });
    match result {
        Ok(Some(n)) if n > 0 => Some(n),
        _ => None,
    }
}

/// Assemble one documents.jsonl row. Key metadata is parsed from
/// the S3 key (nulls where unparseable); statuses reflect the
/// records-stage outcome for this doc.
#[allow(clippy::too_many_arguments)]
fn make_document_row(
    manifest: &ShardManifest,
    bucket: &str,
    key: &str,
    doc_id: &str,
    bytes: &[u8],
    chunker_version: &str,
    chunk_count: u64,
    children_count: u64,
    text_source: &str,
    ocr_status: &str,
    parse_error: Option<String>,
    ingested_at: &str,
) -> DocumentRow {
    let meta = parse_key_metadata(manifest.family, key);
    DocumentRow {
        doc_id: doc_id.to_string(),
        bucket: bucket.to_string(),
        s3_key: key.to_string(),
        file_size_bytes: bytes.len() as u64,
        content_hash: full_content_hash(bytes),
        family: manifest.family,
        tribunal: meta.tribunal,
        bench: meta.bench,
        case_no: meta.case_no,
        appellant: meta.appellant,
        respondent: meta.respondent,
        order_date: meta.order_date,
        page_count: pdf_page_count(bytes),
        chunk_count,
        children_count,
        chunker_version: chunker_version.to_string(),
        text_source: text_source.to_string(),
        parse_error,
        ocr_status: ocr_status.to_string(),
        embed_status: "pending".to_string(),
        llm_status: "pending".to_string(),
        embed_model: EMBED_MODEL.to_string(),
        embed_model_revision: EMBED_MODEL_REVISION.to_string(),
        embed_pooling: EMBED_POOLING.to_string(),
        embed_max_length: EMBED_MAX_LENGTH,
        embed_dim: EMBED_DIM,
        ingested_at: ingested_at.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Child splitting (replicated from pipeline.rs split_children:1873
// and split_sentences:1589 — pub(crate) there; replace with the
// originals if integration makes them pub)
// ---------------------------------------------------------------------------

fn split_sentences(text: &str) -> Vec<String> {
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

pub fn split_children(text: &str, target: usize) -> Vec<String> {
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

/// Child target chars, matching the pipeline default
/// (LEGAL_RAG_CHILD_CHARS default 220, clamped 80..=800). Frozen:
/// see contracts::FROZEN_CHILD_TARGET_CHARS.
pub const CHILD_TARGET_CHARS: usize = crate::contracts::FROZEN_CHILD_TARGET_CHARS;

/// Build a freeze-tagged parent chunk (content_hash + char_count
/// computed from the text, never trusted from the caller).
fn make_chunk_lite(
    chunk_id: String,
    ordinal: usize,
    text: String,
    char_start: usize,
    char_end: usize,
    stripped_reason: Option<String>,
) -> ChunkLite {
    let content_hash = chunk_content_hash(&text);
    let char_count = text.chars().count();
    ChunkLite {
        chunk_id,
        ordinal,
        text,
        char_start,
        char_end,
        content_hash,
        char_count,
        stripped_reason,
    }
}

/// Build a freeze-tagged child match-unit.
fn make_child_lite(chunk_id: String, parent_id: String, text: String) -> ChildLite {
    let content_hash = chunk_content_hash(&text);
    let char_count = text.chars().count();
    ChildLite { chunk_id, parent_id, text, content_hash, char_count }
}

// ---------------------------------------------------------------------------
// Document source
// ---------------------------------------------------------------------------

/// Source of corpus documents for a shard scope.
#[async_trait]
pub trait DocSource: Send + Sync {
    /// All keys under the scope (pagination handled inside the impl).
    async fn list_keys(&self, scope: &Scope) -> Result<Vec<String>>;
    async fn fetch(&self, bucket: &str, key: &str) -> Result<Vec<u8>>;
}

/// Production source over S3Source. Note: S3Source::list_keys
/// materializes every key under the prefix in memory (paginated
/// internally); the recursive scope splitting below bounds the
/// working set per sub-scope but a pathological flat prefix still
/// materializes once at the top level — acceptable for v1, noted
/// for the executor piece to revisit if a family scope explodes.
pub struct S3DocSource {
    source: S3Source,
}

impl S3DocSource {
    pub fn new(source: S3Source) -> Self {
        Self { source }
    }
}

#[async_trait]
impl DocSource for S3DocSource {
    async fn list_keys(&self, scope: &Scope) -> Result<Vec<String>> {
        let src = self.source.with_bucket(&scope.bucket);
        Ok(src.list_keys(&scope.prefix).await?)
    }

    async fn fetch(&self, bucket: &str, key: &str) -> Result<Vec<u8>> {
        let src = self.source.with_bucket(bucket);
        Ok(src.download(key).await?)
    }
}

/// In-memory source for tests: bucket -> key -> bytes.
#[derive(Debug, Default)]
pub struct InMemoryDocSource {
    pub docs: HashMap<(String, String), Vec<u8>>,
}

impl InMemoryDocSource {
    pub fn add(&mut self, bucket: &str, key: &str, bytes: Vec<u8>) {
        self.docs.insert((bucket.to_string(), key.to_string()), bytes);
    }
}

#[async_trait]
impl DocSource for InMemoryDocSource {
    async fn list_keys(&self, scope: &Scope) -> Result<Vec<String>> {
        let mut keys: Vec<String> = self
            .docs
            .keys()
            .filter(|(b, k)| b == &scope.bucket && k.starts_with(&scope.prefix))
            .map(|(_, k)| k.clone())
            .collect();
        keys.sort();
        Ok(keys)
    }

    async fn fetch(&self, bucket: &str, key: &str) -> Result<Vec<u8>> {
        self.docs
            .get(&(bucket.to_string(), key.to_string()))
            .cloned()
            .with_context(|| format!("no such doc {bucket}/{key}"))
    }
}

/// Filesystem source for local runs: {root}/{bucket}/{key}.
#[derive(Debug, Clone)]
pub struct LocalDocSource {
    pub root: std::path::PathBuf,
}

#[async_trait]
impl DocSource for LocalDocSource {
    async fn list_keys(&self, scope: &Scope) -> Result<Vec<String>> {
        let base = self.root.join(&scope.bucket).join(&scope.prefix);
        // Exact-key scope: the prefix is a file, not a directory.
        if base.is_file() {
            return Ok(vec![scope.prefix.clone()]);
        }
        let mut out = Vec::new();
        collect_doc_keys(&base, &self.root.join(&scope.bucket), &mut out).await?;
        out.sort();
        Ok(out)
    }

    async fn fetch(&self, bucket: &str, key: &str) -> Result<Vec<u8>> {
        let path = self.root.join(bucket).join(key);
        tokio::fs::read(&path)
            .await
            .with_context(|| format!("read {}", path.display()))
    }
}

async fn collect_doc_keys(
    dir: &std::path::Path,
    bucket_root: &std::path::Path,
    out: &mut Vec<String>,
) -> Result<()> {
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = rd.next_entry().await? {
        let path = entry.path();
        if path.is_dir() {
            Box::pin(collect_doc_keys(&path, bucket_root, out)).await?;
        } else if let Ok(rel) = path.strip_prefix(bucket_root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// Enumerate a scope's keys with recursive splitting: when a scope
/// lists more than `bound` keys, split by the next character after
/// the prefix and recurse per sub-scope. The result is the full
/// sorted key list either way; splitting bounds the per-listing
/// working set on the source side.
pub async fn expand_scope_keys(
    source: &dyn DocSource,
    scope: &Scope,
    bound: usize,
) -> Result<Vec<String>> {
    let keys = source.list_keys(scope).await?;
    // Exact-key scope: prefix listing also matches sibling keys
    // ("x.pdf" matches "x.pdf.bak"); keep only the exact object.
    if scope.exact_key {
        let mut keys: Vec<String> =
            keys.into_iter().filter(|k| k == &scope.prefix).collect();
        keys.sort();
        keys.dedup();
        return Ok(keys);
    }
    if keys.len() <= bound.max(1) {
        let mut keys = keys;
        keys.sort();
        return Ok(keys);
    }
    // Group by the next char after the prefix; keys equal to the
    // prefix itself (or shorter) stay in this level's result.
    let mut next_chars: Vec<char> = Vec::new();
    let mut direct: Vec<String> = Vec::new();
    for key in &keys {
        match key[scope.prefix.len()..].chars().next() {
            Some(c) => {
                if !next_chars.contains(&c) {
                    next_chars.push(c);
                }
            }
            None => direct.push(key.clone()),
        }
    }
    if next_chars.is_empty() {
        let mut keys = keys;
        keys.sort();
        return Ok(keys);
    }
    let mut out = direct;
    for c in next_chars {
        let sub = Scope {
            bucket: scope.bucket.clone(),
            prefix: format!("{}{c}", scope.prefix),
            exact_key: false,
            est_docs: 0,
            est_bytes: 0,
            needs_split: false,
        };
        let sub_keys = Box::pin(expand_scope_keys(source, &sub, bound)).await?;
        out.extend(sub_keys);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

// ---------------------------------------------------------------------------
// Build
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BuildConfig {
    pub group: usize,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
    /// Scope-listing bound that triggers recursive splitting.
    pub max_docs_per_scope_list: usize,
    /// Docs fetched+parsed concurrently per window. Output order
    /// is always key order (results are collected in order), so
    /// concurrency never changes artifact bytes — it only hides
    /// S3 latency and saturates parser CPU.
    pub fetch_concurrency: usize,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            group: crate::contracts::GROUP_DEFAULT,
            chunk_size: FROZEN_CHUNK_SIZE,
            chunk_overlap: FROZEN_CHUNK_OVERLAP,
            max_docs_per_scope_list: 10_000,
            fetch_concurrency: 8,
        }
    }
}

impl BuildConfig {
    /// The chunker version tag this config's output carries
    /// (frozen identity iff the parameters match the freeze).
    pub fn chunker_version(&self) -> String {
        chunker_version_for(self.chunk_size, self.chunk_overlap, CHILD_TARGET_CHARS)
    }

    pub fn is_frozen(&self) -> bool {
        self.chunker_version() == crate::contracts::CHUNKER_VERSION
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BuildOutcome {
    pub docs_in: u64,
    pub docs_ocr: u64,
    /// Docs degraded to the OCR queue by a caught parser/chunker
    /// panic (subset of docs_ocr; the fleet-health signal).
    pub docs_parser_panic: u64,
    pub chunks_total: u64,
    pub chunks_stripped: u64,
    pub records_built: u64,
    pub dup_copies: u64,
    pub children_total: u64,
    /// documents.jsonl rows written (= docs_in; one per doc).
    pub documents: u64,
    /// True when a completed records stage was found and reused.
    pub resumed: bool,
}

/// Parse the numeric shard sequence out of a shard id (last digit
/// run wins); falls back to a stable hash so rids stay unique.
pub fn shard_seq(shard_id: &str) -> u64 {
    let mut last_run: Option<u64> = None;
    let mut cur = String::new();
    for c in shard_id.chars() {
        if c.is_ascii_digit() {
            cur.push(c);
        } else if !cur.is_empty() {
            last_run = cur.parse().ok().or(last_run);
            cur.clear();
        }
    }
    if !cur.is_empty() {
        last_run = cur.parse().ok().or(last_run);
    }
    last_run.unwrap_or_else(|| {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in shard_id.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h % 100_000
    })
}

fn sanitize_rid(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect()
}

/// Group one doc's non-stripped chunks into records. Stripped chunks
/// are excluded from grouping (they get no extraction) but remain in
/// the ChunkSet as retrievable chunks.
pub fn group_doc_records(
    family: &str,
    shard_id: &str,
    doc_id: &str,
    source_uri: &str,
    title: &str,
    chunks: &[ChunkLite],
    group: usize,
    doc_seq: usize,
) -> Vec<Record> {
    let seq = shard_seq(shard_id);
    let family_enum =
        Family::from_name(family).expect("group_doc_records family must be a Family name");
    let live: Vec<&ChunkLite> = chunks.iter().filter(|c| c.stripped_reason.is_none()).collect();
    live.chunks(group.max(1))
        .enumerate()
        .map(|(gi, grp)| Record {
            rid: sanitize_rid(&format!("p-{family}-{seq:05}-{doc_seq:06}-{gi}")),
            family: family_enum,
            shard_id: shard_id.to_string(),
            doc_id: doc_id.to_string(),
            source_uri: source_uri.to_string(),
            title: title.to_string(),
            chunk_ids: grp.iter().map(|c| c.chunk_id.clone()).collect(),
            texts: grp.iter().map(|c| c.text.clone()).collect(),
            ordinals: grp.iter().map(|c| c.ordinal).collect(),
        })
        .collect()
}

/// Single-chunk fallback records for a record whose chunks need
/// re-extraction: one record per chunk, rid "{rid}-fb{attempt}-{i}"
/// (the -fb{attempt} suffix plus the chunk index for uniqueness).
pub fn fallback_records(record: &Record, attempt: usize) -> Vec<Record> {
    record
        .chunk_ids
        .iter()
        .zip(record.texts.iter())
        .enumerate()
        .map(|(i, (chunk_id, text))| Record {
            rid: format!("{}-fb{}-{}", record.rid, attempt, i),
            family: record.family,
            shard_id: record.shard_id.clone(),
            doc_id: record.doc_id.clone(),
            source_uri: record.source_uri.clone(),
            title: record.title.clone(),
            chunk_ids: vec![chunk_id.clone()],
            texts: vec![text.clone()],
            ordinals: vec![record.ordinals.get(i).copied().unwrap_or(i)],
        })
        .collect()
}

/// Outcome of parsing one document: extracted text, or the OCR
/// queue reason when there is none. Every per-doc failure mode
/// (encrypted, parser panic, parse error, no text) is an OCR
/// candidate with a recorded reason — never a shard failure.
#[derive(Debug, Clone, PartialEq)]
pub struct DocParseOutcome {
    pub text: Option<String>,
    /// OCR queue reason when `text` is None.
    pub ocr_reason: Option<String>,
}

impl DocParseOutcome {
    fn ocr(reason: String) -> Self {
        Self { text: None, ocr_reason: Some(reason) }
    }

    /// True when this doc was degraded by a caught panic.
    pub fn is_panic(&self) -> bool {
        self.ocr_reason
            .as_deref()
            .map(|r| r.contains("panic"))
            .unwrap_or(false)
    }

    /// The parse_error recorded on documents.jsonl: the reason
    /// for panic/parse-error degradations, None for plain
    /// no-text scans and encrypted docs (those are not parse
    /// failures, they are routing outcomes).
    pub fn parse_error(&self) -> Option<String> {
        match &self.ocr_reason {
            Some(r) if r.starts_with("parser_panic") || r.starts_with("parse_error") => {
                Some(r.clone())
            }
            _ => None,
        }
    }
}

/// Single-line, length-bounded rendering of a panic payload for
/// ocr_queue/documents reasons (payloads can carry arbitrary
/// text from the failing parser).
pub fn panic_payload_string(payload: &(dyn std::any::Any + Send)) -> String {
    let raw = if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    };
    let one_line: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let trimmed = one_line.trim();
    if trimmed.chars().count() > 200 {
        format!("{}…", trimmed.chars().take(200).collect::<String>())
    } else {
        trimmed.to_string()
    }
}

/// Run a synchronous parse closure under catch_unwind, mapping
/// every outcome to a [`DocParseOutcome`]. Factored out so the
/// panic path is unit-testable without a malformed corpus PDF.
pub fn guarded_parse<F>(f: F) -> DocParseOutcome
where
    F: FnOnce() -> std::result::Result<Option<String>, String>,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(Some(text))) if !text.trim().is_empty() => {
            DocParseOutcome { text: Some(text), ocr_reason: None }
        }
        Ok(Ok(_)) => DocParseOutcome::ocr("no_extractable_text".to_string()),
        Ok(Err(e)) => DocParseOutcome::ocr(format!(
            "parse_error: {}",
            panic_payload_string(&e as &(dyn std::any::Any + Send))
        )),
        Err(payload) => {
            DocParseOutcome::ocr(format!("parser_panic: {}", panic_payload_string(&*payload)))
        }
    }
}

/// Parse one document's bytes to text via the production parser
/// entry (get_parser + separate_content, as process_inner does),
/// with the encrypted-PDF check inside the same guarded blocking
/// task. The encrypted check calls lopdf, which panics on some
/// malformed PDFs — running it unguarded on an async worker
/// thread killed whole chunk-fleet shards (exit 101) even though
/// parser.parse itself was already guarded. Everything per-doc
/// and CPU-bound now runs inside one catch_unwind.
async fn parse_doc_outcome(file_name: &str, bytes: &[u8]) -> DocParseOutcome {
    let file_name_owned = file_name.to_string();
    let bytes_owned = bytes.to_vec();
    let joined = tokio::task::spawn_blocking(move || {
        guarded_parse(|| {
            // Encrypted PDFs: the corpus carries no passwords,
            // so these cannot be decrypted here (the pipeline
            // decrypts only with a caller-supplied password).
            if file_name_owned.to_lowercase().ends_with(".pdf")
                && legal_rag_ingest::pdf_password::is_encrypted_pdf(&bytes_owned)
            {
                return Err("encrypted_pdf_no_password".to_string());
            }
            let mut config = RagAnythingConfig::default();
            // Phase C OCR is its own stage; never OCR inline here.
            config.ocr_enabled = false;
            config.display_content_stats = false;
            let parser = get_parser(&config.parser, &file_name_owned, &config)
                .map_err(|e| format!("{e}"))?;
            let blocks = parser
                .parse(&file_name_owned, &bytes_owned)
                .map_err(|e| format!("{e}"))?;
            let (text, _modal, _intervals) = separate_content(&blocks);
            if text.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(text))
            }
        })
    })
    .await;
    match joined {
        Ok(outcome) => {
            // The encrypted sentinel rides the Err channel of
            // guarded_parse; normalize it back to its own reason
            // (not a parse_error).
            if outcome.ocr_reason.as_deref() == Some("parse_error: encrypted_pdf_no_password") {
                return DocParseOutcome::ocr("encrypted_pdf_no_password".to_string());
            }
            outcome
        }
        // A panic outside the inner catch (task teardown etc.)
        // is still just this doc's OCR routing.
        Err(e) => DocParseOutcome::ocr(format!("parser_panic: blocking task failed: {e}")),
    }
}

/// Derive one doc's parent chunks, child match-units, and
/// stripped ids from its extracted text (deterministic chunk
/// ids; children only when the parent splits, matching
/// process_inner). Pure CPU over parser output — callers guard
/// it with catch_unwind at corpus scale.
pub fn derive_doc_chunks(
    chunker: &Chunker,
    doc_id: &str,
    text: &str,
) -> (Vec<ChunkLite>, Vec<ChildLite>, Vec<String>) {
    let raw_chunks = chunker.chunk(doc_id, text);
    let mut chunks: Vec<ChunkLite> = Vec::new();
    let mut children: Vec<ChildLite> = Vec::new();
    let mut stripped_ids: Vec<String> = Vec::new();
    for raw in &raw_chunks {
        // Deterministic chunk id (see module docs).
        let chunk_id = format!("{doc_id}#{}", raw.ordinal);
        let stripped_reason = classify_strip(&raw.text).map(|r| r.to_string());
        if stripped_reason.is_some() {
            stripped_ids.push(chunk_id.clone());
        }
        // Children only when the parent actually splits (>= 2
        // pieces), matching process_inner.
        let pieces = split_children(&raw.text, CHILD_TARGET_CHARS);
        if pieces.len() >= 2 {
            for (n, piece) in pieces.into_iter().enumerate() {
                let child_id = format!("{chunk_id}#c{n}");
                children.push(make_child_lite(child_id, chunk_id.clone(), piece));
            }
        }
        chunks.push(make_chunk_lite(
            chunk_id,
            raw.ordinal,
            raw.text.clone(),
            raw.char_start,
            raw.char_end,
            stripped_reason,
        ));
    }
    (chunks, children, stripped_ids)
}

/// Artifacts derived purely from stored chunk sets: canonical
/// records, dedupe rows, embed texts, and their counts. This is
/// the single derivation used by the initial build, the OCR
/// second pass, and rebuild-records — so records.jsonl /
/// dedupe.jsonl / texts.jsonl are a deterministic function of
/// chunks.jsonl + group (the identity proof and the LLM-stage
/// contract: extraction inputs regenerate byte-identically from
/// stored chunks with no source fetch).
#[derive(Debug, Clone, Default)]
pub struct DerivedArtifacts {
    pub records: Vec<Record>,
    pub dedupe: Vec<DedupeRow>,
    pub texts: Vec<TextRow>,
    pub chunks_total: u64,
    pub chunks_stripped: u64,
    pub children_total: u64,
    pub dup_copies: u64,
}

pub fn derive_artifacts(chunk_sets: &[ChunkSet], shard_id: &str, group: usize) -> DerivedArtifacts {
    let mut out = DerivedArtifacts::default();
    let mut all_records: Vec<Record> = Vec::new();
    for (doc_seq, cs) in chunk_sets.iter().enumerate() {
        out.chunks_total += cs.chunks.len() as u64;
        out.chunks_stripped += cs.stripped_ids.len() as u64;
        out.children_total += cs.children.len() as u64;
        // Texts: parent chunk, then its children (stored order),
        // per chunk in ordinal order — the build's original order.
        for chunk in &cs.chunks {
            out.texts.push(TextRow { id: chunk.chunk_id.clone(), text: chunk.text.clone() });
            for child in cs.children.iter().filter(|c| c.parent_id == chunk.chunk_id) {
                out.texts.push(TextRow { id: child.chunk_id.clone(), text: child.text.clone() });
            }
        }
        let records = group_doc_records(
            cs.family.name(),
            shard_id,
            &cs.doc_id,
            &cs.source_uri,
            &cs.title,
            &cs.chunks,
            group,
            doc_seq,
        );
        all_records.extend(records);
    }
    // Dedupe across the shard: first record with a given text
    // hash is canonical; later copies are recorded, not executed.
    // Iteration is record order; the HashMap is lookup-only, so
    // output order never depends on hash iteration.
    let mut canonical_by_key: HashMap<String, String> = HashMap::new();
    for record in all_records {
        let key = record_dedupe_key(&record.texts);
        match canonical_by_key.get(&key) {
            Some(canonical_rid) => {
                out.dup_copies += 1;
                out.dedupe.push(DedupeRow {
                    dup_rid: record.rid.clone(),
                    canonical_rid: canonical_rid.clone(),
                    doc_id: record.doc_id.clone(),
                    chunk_ids: record.chunk_ids.clone(),
                });
            }
            None => {
                canonical_by_key.insert(key, record.rid.clone());
                out.records.push(record);
            }
        }
    }
    out
}

/// Counts from a streaming derivation (rows are written to
/// files, not held in memory).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DerivedCounts {
    pub records: u64,
    pub dedupe: u64,
    pub texts: u64,
    pub chunks_total: u64,
    pub chunks_stripped: u64,
    pub children_total: u64,
    pub dup_copies: u64,
}

/// Temp working dir for one shard build/rebuild (S3 remains
/// the source of truth).
pub fn shard_temp_dir(shard_id: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("phasec-{shard_id}-{}", std::process::id()))
}

/// RAII cleanup for a shard temp dir: removes it on drop, so
/// failed/panicking builds cannot leak multi-GB temp files.
/// (Chunk-fleet postmortem: failed builds left their temp dirs
/// behind, filled the workers' 8GB root volumes, and every
/// subsequent shard on the box failed — a disk-full cascade
/// that masqueraded as parser failures.)
pub struct TempDirGuard {
    path: std::path::PathBuf,
}

impl TempDirGuard {
    pub fn create(shard_id: &str) -> Result<Self> {
        let path = shard_temp_dir(shard_id);
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Synchronous JSONL file writer (local temp files; row bytes
/// identical to store::jsonl_bytes output).
pub struct JsonlFileWriter {
    writer: std::io::BufWriter<std::fs::File>,
    pub rows: u64,
}

impl JsonlFileWriter {
    pub fn create(path: &std::path::Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(Self {
            writer: std::io::BufWriter::new(std::fs::File::create(path)?),
            rows: 0,
        })
    }

    pub fn write_row<T: serde::Serialize>(&mut self, row: &T) -> Result<()> {
        use std::io::Write;
        self.writer.write_all(serde_json::to_string(row)?.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.rows += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<u64> {
        use std::io::Write;
        self.writer.flush()?;
        Ok(self.rows)
    }
}

/// Streaming twin of [`derive_artifacts`]: reads chunk sets from
/// a JSONL file one doc at a time and writes records/dedupe/
/// texts files, holding only the dedupe hash map in memory.
/// Output bytes are identical to the in-memory derivation
/// (same order, same serialization) — giant shards (450k docs)
/// build in bounded RAM.
pub fn derive_streaming(
    chunks_path: &std::path::Path,
    shard_id: &str,
    group: usize,
    records_path: &std::path::Path,
    dedupe_path: &std::path::Path,
    texts_path: &std::path::Path,
) -> Result<DerivedCounts> {
    use std::io::BufRead;
    let file = std::fs::File::open(chunks_path)
        .with_context(|| format!("open {}", chunks_path.display()))?;
    let reader = std::io::BufReader::new(file);
    let mut records_w = JsonlFileWriter::create(records_path)?;
    let mut dedupe_w = JsonlFileWriter::create(dedupe_path)?;
    let mut texts_w = JsonlFileWriter::create(texts_path)?;
    let mut counts = DerivedCounts::default();
    let mut canonical_by_key: HashMap<String, String> = HashMap::new();
    let mut doc_seq = 0usize;
    for line in reader.lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let cs: ChunkSet = serde_json::from_str(line).context("parse chunk set row")?;
        counts.chunks_total += cs.chunks.len() as u64;
        counts.chunks_stripped += cs.stripped_ids.len() as u64;
        counts.children_total += cs.children.len() as u64;
        for chunk in &cs.chunks {
            texts_w.write_row(&TextRow { id: chunk.chunk_id.clone(), text: chunk.text.clone() })?;
            for child in cs.children.iter().filter(|c| c.parent_id == chunk.chunk_id) {
                texts_w.write_row(&TextRow {
                    id: child.chunk_id.clone(),
                    text: child.text.clone(),
                })?;
            }
        }
        let records = group_doc_records(
            cs.family.name(),
            shard_id,
            &cs.doc_id,
            &cs.source_uri,
            &cs.title,
            &cs.chunks,
            group,
            doc_seq,
        );
        doc_seq += 1;
        for record in records {
            let key = record_dedupe_key(&record.texts);
            match canonical_by_key.get(&key) {
                Some(canonical_rid) => {
                    counts.dup_copies += 1;
                    dedupe_w.write_row(&DedupeRow {
                        dup_rid: record.rid.clone(),
                        canonical_rid: canonical_rid.clone(),
                        doc_id: record.doc_id.clone(),
                        chunk_ids: record.chunk_ids.clone(),
                    })?;
                }
                None => {
                    canonical_by_key.insert(key, record.rid.clone());
                    records_w.write_row(&record)?;
                }
            }
        }
    }
    counts.records = records_w.finish()?;
    counts.dedupe = dedupe_w.finish()?;
    counts.texts = texts_w.finish()?;
    Ok(counts)
}

/// sha256 hex of a local file, streamed in bounded memory.
pub fn file_sha256(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Build records/chunks/texts for one shard. Resume: a completed
/// records stage with its files present is reused as-is.
pub async fn build_shard_records(
    store: &dyn PhasecStore,
    manifest: &mut ShardManifest,
    cfg: &BuildConfig,
    source: &dyn DocSource,
) -> Result<BuildOutcome> {
    let shard_id = manifest.shard_id.clone();
    let chunks_key = shard_key(&shard_id, "chunks.jsonl");
    // Resume only a current-schema records stage: a pre-freeze
    // manifest (records_schema_version < RECORDS_SCHEMA_VERSION)
    // rebuilds so its artifacts gain freeze tagging + documents.
    if manifest.stage_done("records")
        && manifest.records_schema_version >= RECORDS_SCHEMA_VERSION
        && store.exists(&chunks_key).await?
    {
        return Ok(BuildOutcome {
            docs_in: manifest.count("docs_in"),
            docs_ocr: manifest.count("docs_ocr"),
            docs_parser_panic: manifest.count("docs_parser_panic"),
            chunks_total: manifest.count("chunks_total"),
            chunks_stripped: manifest.count("chunks_stripped"),
            records_built: manifest.count("records_built"),
            dup_copies: manifest.count("dup_copies"),
            children_total: manifest.count("children_total"),
            documents: manifest.count("documents"),
            resumed: true,
        });
    }
    manifest.set_stage("records", "running");
    manifest.apply_freeze_pins();
    manifest.record_group = cfg.group;
    save_manifest(store, manifest).await?;

    // Expand every planned scope (planner shards carry many
    // scopes; single-scope manifests fall back to `scope`).
    let effective_scopes: Vec<Scope> = if manifest.scopes.is_empty() {
        vec![manifest.scope.clone()]
    } else {
        manifest.scopes.clone()
    };
    let mut keys: Vec<(String, String)> = Vec::new();
    for scope in &effective_scopes {
        let bucket = if scope.bucket.is_empty() {
            manifest.bucket.clone()
        } else {
            scope.bucket.clone()
        };
        let mut scope_with_bucket = scope.clone();
        scope_with_bucket.bucket = bucket.clone();
        for key in
            expand_scope_keys(source, &scope_with_bucket, cfg.max_docs_per_scope_list).await?
        {
            keys.push((bucket.clone(), key));
        }
    }
    keys.sort();
    keys.dedup();
    let chunker = Chunker::new(cfg.chunk_size, cfg.chunk_overlap);

    // Streaming build: rows land in temp files as docs are
    // processed (bounded RAM for giant shards); derivation and
    // upload stream from those files. The guard removes the
    // temp dir on every exit path (success, error, panic).
    let tmp_guard = TempDirGuard::create(&shard_id)?;
    let tmp = tmp_guard.path().to_path_buf();
    let chunks_path = tmp.join("chunks.jsonl");
    let documents_path = tmp.join("documents.jsonl");
    let ocr_queue_path = tmp.join("ocr_queue.jsonl");
    let mut chunks_w = JsonlFileWriter::create(&chunks_path)?;
    let mut documents_w = JsonlFileWriter::create(&documents_path)?;
    let mut ocr_queue_w = JsonlFileWriter::create(&ocr_queue_path)?;
    let mut outcome = BuildOutcome::default();
    // One build timestamp for every documents row (the only
    // timestamp in records-stage output; identity compares
    // exclude documents.jsonl).
    let ingested_at = now_rfc3339();
    let chunker_version = cfg.chunker_version();

    // Windowed fetch+parse: keys are processed in sorted order;
    // each window fetches and parses concurrently but results are
    // collected in key order, so artifact bytes are identical to
    // a sequential build (determinism is structural, not timed).
    let window = cfg.fetch_concurrency.max(1);
    for key_window in keys.chunks(window) {
        // Fetch with retry rounds: the egress proxy intermittently
        // refuses connections under load; a transient refusal
        // must never kill a shard build. Failed fetches retry
        // (only the failures) with growing sleeps; a fetch that
        // still fails after all rounds is a genuine error.
        let mut slots: Vec<Option<Vec<u8>>> = vec![None; key_window.len()];
        let mut pending: Vec<usize> = (0..key_window.len()).collect();
        let mut last_err: Option<anyhow::Error> = None;
        for round in 0..12 {
            if pending.is_empty() {
                break;
            }
            if round > 0 {
                let sleep_s = (5 * round as u64).min(60);
                tokio::time::sleep(std::time::Duration::from_secs(sleep_s)).await;
            }
            let fetched: Vec<Result<Vec<u8>>> = futures::future::join_all(
                pending.iter().map(|&i| {
                    let (bucket, key) = &key_window[i];
                    source.fetch(bucket, key)
                }),
            )
            .await;
            let mut still: Vec<usize> = Vec::new();
            for (&i, result) in pending.iter().zip(fetched) {
                match result {
                    Ok(bytes) => slots[i] = Some(bytes),
                    Err(e) => {
                        last_err = Some(e);
                        still.push(i);
                    }
                }
            }
            pending = still;
        }
        if !pending.is_empty() {
            let (bucket, key) = &key_window[pending[0]];
            return Err(last_err
                .unwrap_or_else(|| anyhow::anyhow!("fetch failed"))
                .context(format!(
                    "fetch s3://{bucket}/{key} after 12 retry rounds ({} docs pending)",
                    pending.len()
                )));
        }
        let window_bytes: Vec<Vec<u8>> =
            slots.into_iter().map(|s| s.expect("all fetched")).collect();
        let parsed: Vec<DocParseOutcome> = futures::future::join_all(
            key_window.iter().zip(window_bytes.iter()).map(|((_, key), bytes)| {
                let file_name = key.rsplit('/').next().unwrap_or(key);
                parse_doc_outcome(file_name, bytes)
            }),
        )
        .await;
        for (((bucket, key), bytes), parsed_outcome) in
            key_window.iter().zip(window_bytes.iter()).zip(parsed)
        {
            outcome.docs_in += 1;
            let source_uri = format!("s3://{bucket}/{key}");
            let file_name = key.rsplit('/').next().unwrap_or(key);
            let title = file_name
                .rsplit_once('.')
                .map(|(stem, _)| stem)
                .unwrap_or(file_name)
                .to_string();

            let doc_id = content_doc_id(bytes);
            // Chunk derivation is per-doc CPU work over parser
            // output; guard it the same way so a chunker/strip
            // panic degrades this doc to the OCR queue instead
            // of killing the shard.
            let derived = parsed_outcome.text.as_ref().map(|text| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    derive_doc_chunks(&chunker, &doc_id, text)
                }))
            });
            let (chunks, children, stripped_ids, ocr_reason, parse_error) = match derived {
                Some(Ok((chunks, children, stripped_ids))) => {
                    (chunks, children, stripped_ids, None, None)
                }
                Some(Err(payload)) => (
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Some(format!("chunker_panic: {}", panic_payload_string(&*payload))),
                    Some(format!("chunker_panic: {}", panic_payload_string(&*payload))),
                ),
                None => {
                    let reason = parsed_outcome
                        .ocr_reason
                        .clone()
                        .unwrap_or_else(|| "no_extractable_text".to_string());
                    let parse_error = parsed_outcome.parse_error();
                    (Vec::new(), Vec::new(), Vec::new(), Some(reason), parse_error)
                }
            };
            if let Some(reason) = ocr_reason {
                outcome.docs_ocr += 1;
                if reason.contains("panic") {
                    outcome.docs_parser_panic += 1;
                }
                ocr_queue_w.write_row(&OcrQueueRow {
                    doc_id: doc_id.clone(),
                    source_uri: source_uri.clone(),
                    reason,
                })?;
                documents_w.write_row(&make_document_row(
                    manifest,
                    bucket,
                    key,
                    &doc_id,
                    bytes,
                    &chunker_version,
                    0,
                    0,
                    "none",
                    "queued",
                    parse_error,
                    &ingested_at,
                ))?;
                chunks_w.write_row(&ChunkSet {
                    doc_id,
                    source_uri,
                    title,
                    family: manifest.family.clone(),
                    ocr_needed: true,
                    chunks: Vec::new(),
                    children: Vec::new(),
                    stripped_ids: Vec::new(),
                    chunker_version: chunker_version.clone(),
                })?;
                continue;
            }

        documents_w.write_row(&make_document_row(
            manifest,
            bucket,
            key,
            &doc_id,
            bytes,
            &chunker_version,
            chunks.len() as u64,
            children.len() as u64,
            "native",
            "not_needed",
            None,
            &ingested_at,
        ))?;
        chunks_w.write_row(&ChunkSet {
            doc_id,
            source_uri,
            title,
            family: manifest.family.clone(),
            ocr_needed: false,
            chunks,
            children,
            stripped_ids,
            chunker_version: chunker_version.clone(),
        })?;
        }
    }
    outcome.documents = documents_w.finish()?;
    chunks_w.finish()?;
    ocr_queue_w.finish()?;

    // Records/dedupe/texts derive purely from the chunk sets —
    // the same derivation rebuild-records replays (identity proof
    // holds by construction, and is still verified by hash).
    let records_path = tmp.join("records.jsonl");
    let dedupe_path = tmp.join("dedupe.jsonl");
    let texts_path = tmp.join("texts.jsonl");
    let derived = derive_streaming(
        &chunks_path,
        &shard_id,
        cfg.group,
        &records_path,
        &dedupe_path,
        &texts_path,
    )?;
    outcome.chunks_total = derived.chunks_total;
    outcome.chunks_stripped = derived.chunks_stripped;
    outcome.children_total = derived.children_total;
    outcome.dup_copies = derived.dup_copies;
    outcome.records_built = derived.records;

    store.put_file(&chunks_key, &chunks_path).await?;
    store.put_file(&shard_key(&shard_id, "records.jsonl"), &records_path).await?;
    store.put_file(&shard_key(&shard_id, "dedupe.jsonl"), &dedupe_path).await?;
    store.put_file(&shard_key(&shard_id, "ocr_queue.jsonl"), &ocr_queue_path).await?;
    store.put_file(&shard_key(&shard_id, "texts.jsonl"), &texts_path).await?;
    store.put_file(&shard_key(&shard_id, "documents.jsonl"), &documents_path).await?;
    // tmp_guard drops here at scope end, removing the temp dir.

    manifest.set_count("documents", outcome.documents);
    manifest.set_count("docs_in", outcome.docs_in);
    manifest.set_count("docs_ocr", outcome.docs_ocr);
    manifest.set_count("docs_parser_panic", outcome.docs_parser_panic);
    manifest.set_count("chunks_total", outcome.chunks_total);
    manifest.set_count("chunks_stripped", outcome.chunks_stripped);
    manifest.set_count("records_built", outcome.records_built);
    manifest.set_count("dup_copies", outcome.dup_copies);
    manifest.set_count("children_total", outcome.children_total);
    manifest.set_stage("records", "done");
    save_manifest(store, manifest).await?;
    Ok(outcome)
}

/// Load the shard's canonical records (helper for apply/reconcile).
pub async fn load_records(store: &dyn PhasecStore, shard_id: &str) -> Result<Vec<Record>> {
    read_jsonl(store, &shard_key(shard_id, "records.jsonl")).await
}

pub async fn load_chunk_sets(store: &dyn PhasecStore, shard_id: &str) -> Result<Vec<ChunkSet>> {
    read_jsonl(store, &shard_key(shard_id, "chunks.jsonl")).await
}

pub async fn load_documents(store: &dyn PhasecStore, shard_id: &str) -> Result<Vec<DocumentRow>> {
    read_jsonl(store, &shard_key(shard_id, "documents.jsonl")).await
}

/// Outcome of an OCR second pass over a shard.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OcrPassOutcome {
    pub docs_resolved: u64,
    pub docs_still_queued: u64,
    /// Queued docs whose OCR row carried no usable text (empty
    /// text, or text deriving zero chunks). They stay queued:
    /// stamping them done at chunk_count=0 strands them —
    /// apply rejects zero-chunk docs and nothing re-queues
    /// them (SC-00007's 216 docs, 2026-12-05).
    pub docs_skipped_empty: u64,
    pub records_added: u64,
    pub dup_copies_added: u64,
    pub chunks_added: u64,
}

/// OCR second pass: consume ocr_texts.jsonl rows for docs queued in
/// ocr_queue.jsonl, chunk their OCR text exactly like the first pass
/// (same chunker/strip/children/grouping/dedupe), and merge the new
/// chunks/records/texts into the shard artifacts. Resolved docs
/// leave the OCR queue; manifest counts are recomputed from the
/// merged files so reconciliation identities keep holding
/// (docs_ocr_pending shrinks, docs_in unchanged).
///
/// Idempotent: rows for docs no longer queued are skipped. The
/// extract/embed stages must run again for the added records/texts
/// (their part-file resume makes that cheap); apply then picks the
/// docs up as ordinary stored docs.
///
/// A queued doc resolves only with usable text: an empty OCR
/// row, or text deriving zero chunks, leaves the doc queued
/// (counted in docs_skipped_empty) so OCR can run again —
/// resolving it would stamp ocr_status=done at chunk_count=0,
/// which apply rejects and no stage re-queues.
pub async fn build_ocr_second_pass(
    store: &dyn PhasecStore,
    manifest: &mut ShardManifest,
    cfg: &BuildConfig,
    ocr_texts: &[crate::contracts::OcrTextRow],
) -> Result<OcrPassOutcome> {
    use std::io::BufRead;
    let shard_id = manifest.shard_id.clone();
    // Baselines from manifest counts (artifacts re-derive from
    // the merged chunk sets below, keeping rebuild identity).
    let records_before = manifest.count("records_built");
    let dedupe_before = manifest.count("dup_copies");

    let ocr_queue: Vec<OcrQueueRow> =
        read_jsonl(store, &shard_key(&shard_id, "ocr_queue.jsonl")).await?;
    // The queued set is queue-file rows UNION documents still
    // stamped ocr_status=queued: a queue file drained or lost
    // by an earlier pass must not make queued docs invisible
    // to this pass (SC-00007: second pass recomputed docs_ocr
    // to 0 while 216 docs sat queued with zero chunks).
    let documents_before = load_documents(store, &shard_id).await?;
    let mut queued: std::collections::HashSet<&str> =
        ocr_queue.iter().map(|r| r.doc_id.as_str()).collect();
    for doc in &documents_before {
        if doc.ocr_status == "queued" {
            queued.insert(doc.doc_id.as_str());
        }
    }
    let wanted: std::collections::HashSet<&str> = ocr_texts
        .iter()
        .map(|r| r.doc_id.as_str())
        .filter(|id| queued.contains(id))
        .collect();

    // Streaming merge: download chunks, collect queued-doc meta
    // (pass 1), build replacement chunk sets for resolved docs,
    // rewrite the chunks file with substitutions (pass 2), then
    // re-derive. Bounded RAM at any shard size (replacements
    // hold only the OCR docs' chunks).
    let tmp_guard = TempDirGuard::create(&shard_id)?;
    let tmp = tmp_guard.path().to_path_buf();
    let chunks_in = tmp.join("chunks-in.jsonl");
    let chunks_out = tmp.join("chunks.jsonl");
    if !store
        .get_to_file(&shard_key(&shard_id, "chunks.jsonl"), &chunks_in)
        .await?
    {
        anyhow::bail!("no chunks.jsonl for shard {shard_id}");
    }

    let mut meta_by_doc: HashMap<String, (String, String)> = HashMap::new();
    {
        let reader = std::io::BufReader::new(std::fs::File::open(&chunks_in)?);
        for line in reader.lines() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let cs: ChunkSet = serde_json::from_str(line).context("parse chunk set row")?;
            if wanted.contains(cs.doc_id.as_str()) {
                meta_by_doc.insert(cs.doc_id.clone(), (cs.source_uri.clone(), cs.title.clone()));
            }
        }
    }

    let chunker = Chunker::new(cfg.chunk_size, cfg.chunk_overlap);
    let mut outcome = OcrPassOutcome::default();
    let mut replacements: HashMap<String, ChunkSet> = HashMap::new();
    for row in ocr_texts {
        if !wanted.contains(row.doc_id.as_str()) || replacements.contains_key(&row.doc_id) {
            continue;
        }
        // An empty OCR row is a failed OCR, not a resolution:
        // resolving it stamps the doc done at chunk_count=0,
        // apply rejects it, and the doc leaves the queue so
        // nothing ever OCRs it again. Leave it queued.
        if row.text.trim().is_empty() {
            outcome.docs_skipped_empty += 1;
            continue;
        }
        let Some((source_uri, title)) = meta_by_doc.get(&row.doc_id).cloned() else {
            continue;
        };
        let doc_id = row.doc_id.clone();
        // Guarded like the first pass: a chunker panic on OCR
        // text leaves the doc queued instead of killing the
        // pass.
        let derived = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            derive_doc_chunks(&chunker, &doc_id, &row.text)
        }));
        let Ok((chunks, children, stripped_ids)) = derived else {
            continue;
        };
        // Same invariant from the other side: text that
        // derives zero chunks (all boilerplate, stripped to
        // nothing) must not resolve the doc either.
        if chunks.is_empty() {
            outcome.docs_skipped_empty += 1;
            continue;
        }
        outcome.chunks_added += chunks.len() as u64;
        replacements.insert(
            doc_id.clone(),
            ChunkSet {
                doc_id,
                source_uri,
                title,
                family: manifest.family.clone(),
                ocr_needed: false,
                chunks,
                children,
                stripped_ids,
                chunker_version: cfg.chunker_version(),
            },
        );
    }
    outcome.docs_resolved = replacements.len() as u64;

    // Provenance: a doc resolved by HTML text extraction (engine
    // "html_text" — queued .html/.htm docs the OCR stage cannot
    // read) must not be stamped as OCR text. Every other engine
    // is a real OCR engine and stamps "ocr" as before.
    let text_source_by_doc: std::collections::HashMap<String, String> = ocr_texts
        .iter()
        .filter(|r| replacements.contains_key(&r.doc_id))
        .map(|r| {
            let source = if r.engine == "html_text" { "html_text" } else { "ocr" };
            (r.doc_id.clone(), source.to_string())
        })
        .collect();

    // Pass 2: rewrite chunks with substitutions. A still-queued
    // doc whose chunk set carries zero chunks gets ocr_needed
    // forced back on: a pre-fix pass stamped some of these
    // ocr_needed=false, and apply then posted an empty payload
    // (http_400) instead of counting the doc OCR-pending.
    {
        let reader = std::io::BufReader::new(std::fs::File::open(&chunks_in)?);
        let mut w = JsonlFileWriter::create(&chunks_out)?;
        for line in reader.lines() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let mut cs: ChunkSet = serde_json::from_str(line).context("parse chunk set row")?;
            match replacements.get(&cs.doc_id) {
                Some(repl) => w.write_row(repl)?,
                None => {
                    if cs.chunks.is_empty() && queued.contains(cs.doc_id.as_str()) {
                        cs.ocr_needed = true;
                    }
                    w.write_row(&cs)?;
                }
            }
        }
        w.finish()?;
    }

    // Remaining queue: unresolved queue rows plus any
    // documents-queued doc the queue file lost (rebuilt from
    // its documents row so OCR can claim it again).
    let mut remaining_queue: Vec<OcrQueueRow> = ocr_queue
        .into_iter()
        .filter(|r| !replacements.contains_key(&r.doc_id))
        .collect();
    {
        let in_queue: std::collections::HashSet<String> =
            remaining_queue.iter().map(|r| r.doc_id.clone()).collect();
        let additions: Vec<OcrQueueRow> = documents_before
            .iter()
            .filter(|doc| {
                doc.ocr_status == "queued"
                    && !replacements.contains_key(&doc.doc_id)
                    && !in_queue.contains(&doc.doc_id)
            })
            .map(|doc| OcrQueueRow {
                doc_id: doc.doc_id.clone(),
                source_uri: format!("s3://{}/{}", doc.bucket, doc.s3_key),
                reason: "second_pass_requeue".to_string(),
            })
            .collect();
        remaining_queue.extend(additions);
    }
    outcome.docs_still_queued = remaining_queue.len() as u64;

    // Advance documents.jsonl rows for resolved docs (streaming
    // rewrite; counts from the replacement chunk sets).
    let documents_key = shard_key(&shard_id, "documents.jsonl");
    let documents_in = tmp.join("documents-in.jsonl");
    if store.get_to_file(&documents_key, &documents_in).await? {
        let documents_out = tmp.join("documents.jsonl");
        let reader = std::io::BufReader::new(std::fs::File::open(&documents_in)?);
        let mut w = JsonlFileWriter::create(&documents_out)?;
        for line in reader.lines() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let mut row: DocumentRow = serde_json::from_str(line).context("parse document row")?;
            if let Some(cs) = replacements.get(&row.doc_id) {
                row.chunk_count = cs.chunks.len() as u64;
                row.children_count = cs.children.len() as u64;
                row.text_source = text_source_by_doc
                    .get(&row.doc_id)
                    .cloned()
                    .unwrap_or_else(|| "ocr".to_string());
                row.ocr_status = "done".to_string();
                row.chunker_version = cfg.chunker_version();
            }
            w.write_row(&row)?;
        }
        let documents = w.finish()?;
        store.put_file(&documents_key, &documents_out).await?;
        manifest.set_count("documents", documents);
    }

    // Re-derive records/dedupe/texts from the merged chunk sets
    // (doc-order texts; rebuild identity preserved). Rids are
    // stable (doc_seq = chunk_sets index), so extract outputs
    // already produced still join; a canonical flip is possible
    // only when an OCR doc's record duplicates a later doc's —
    // the OCR pass runs before extract in pipeline order.
    let records_path = tmp.join("records.jsonl");
    let dedupe_path = tmp.join("dedupe.jsonl");
    let texts_path = tmp.join("texts.jsonl");
    let derived = derive_streaming(
        &chunks_out,
        &shard_id,
        cfg.group,
        &records_path,
        &dedupe_path,
        &texts_path,
    )?;
    outcome.records_added = derived.records.saturating_sub(records_before);
    outcome.dup_copies_added = derived.dedupe.saturating_sub(dedupe_before);

    store.put_file(&shard_key(&shard_id, "chunks.jsonl"), &chunks_out).await?;
    store.put_file(&shard_key(&shard_id, "records.jsonl"), &records_path).await?;
    store.put_file(&shard_key(&shard_id, "dedupe.jsonl"), &dedupe_path).await?;
    store.put_file(&shard_key(&shard_id, "texts.jsonl"), &texts_path).await?;
    write_jsonl(store, &shard_key(&shard_id, "ocr_queue.jsonl"), &remaining_queue).await?;
    // tmp_guard drops at scope end.

    // Recompute manifest counts from merged artifacts.
    manifest.set_count("docs_ocr", outcome.docs_still_queued);
    manifest.set_count("chunks_total", derived.chunks_total);
    manifest.set_count("chunks_stripped", derived.chunks_stripped);
    manifest.set_count("children_total", derived.children_total);
    manifest.set_count("records_built", derived.records);
    manifest.set_count("dup_copies", derived.dedupe);
    let ocr_resolved_total = manifest.count("ocr_resolved") + outcome.docs_resolved;
    manifest.set_count("ocr_resolved", ocr_resolved_total);
    save_manifest(store, manifest).await?;
    Ok(outcome)
}

/// Outcome of a rebuild-records run: regenerated artifact counts
/// and sha256 of each regenerated file's bytes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RebuildOutcome {
    pub records: u64,
    pub dedupe: u64,
    pub texts: u64,
    pub chunks_total: u64,
    pub records_sha256: String,
    pub dedupe_sha256: String,
    pub texts_sha256: String,
}

/// Regenerate records.jsonl + dedupe.jsonl + texts.jsonl FROM the
/// shard's stored chunk sets (no source fetch). This is both the
/// identity-proof tool (rebuilt bytes must hash-match the stored
/// artifacts) and the LLM-stage contract (extraction inputs are
/// a pure function of stored chunks + group).
///
/// `out_prefix`: write under this store prefix instead of the
/// shard's own (identity proofs compare without touching the
/// live artifacts). None = in-place rebuild.
pub async fn rebuild_records(
    store: &dyn PhasecStore,
    shard_id: &str,
    group: usize,
    out_prefix: Option<&str>,
) -> Result<RebuildOutcome> {
    // Streaming: chunks download to a temp file, derivation
    // streams, outputs upload via multipart — bounded RAM at
    // any shard size.
    let tmp_guard = TempDirGuard::create(shard_id)?;
    let tmp = tmp_guard.path().to_path_buf();
    let chunks_path = tmp.join("chunks.jsonl");
    let found = store.get_to_file(&shard_key(shard_id, "chunks.jsonl"), &chunks_path).await?;
    if !found {
        anyhow::bail!("no chunks.jsonl for shard {shard_id} (records stage not built)");
    }
    let records_path = tmp.join("records.jsonl");
    let dedupe_path = tmp.join("dedupe.jsonl");
    let texts_path = tmp.join("texts.jsonl");
    let derived = derive_streaming(
        &chunks_path,
        shard_id,
        group,
        &records_path,
        &dedupe_path,
        &texts_path,
    )?;
    let outcome = RebuildOutcome {
        records: derived.records,
        dedupe: derived.dedupe,
        texts: derived.texts,
        chunks_total: derived.chunks_total,
        records_sha256: file_sha256(&records_path)?,
        dedupe_sha256: file_sha256(&dedupe_path)?,
        texts_sha256: file_sha256(&texts_path)?,
    };
    let key_for = |file: &str| -> String {
        match out_prefix {
            Some(prefix) => {
                let prefix = if prefix.ends_with('/') {
                    prefix.to_string()
                } else {
                    format!("{prefix}/")
                };
                format!("{prefix}{file}")
            }
            None => shard_key(shard_id, file),
        }
    };
    store.put_file(&key_for("records.jsonl"), &records_path).await?;
    store.put_file(&key_for("dedupe.jsonl"), &dedupe_path).await?;
    store.put_file(&key_for("texts.jsonl"), &texts_path).await?;
    // tmp_guard drops at scope end.
    Ok(outcome)
}

/// sha256 hex of a stored artifact's bytes (None when absent),
/// streamed via a temp file so giant artifacts hash in bounded
/// memory.
pub async fn stored_file_sha256(store: &dyn PhasecStore, key: &str) -> Result<Option<String>> {
    let tmp = std::env::temp_dir().join(format!(
        "phasec-hash-{}-{}",
        std::process::id(),
        key.replace('/', "_")
    ));
    let found = store.get_to_file(key, &tmp).await?;
    if !found {
        return Ok(None);
    }
    let hash = file_sha256(&tmp)?;
    let _ = std::fs::remove_file(&tmp);
    Ok(Some(hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_system_group5_is_verbatim() {
        assert_eq!(merged_system(5), MERGED_SYSTEM);
        assert!(MERGED_SYSTEM.contains("up to 5 sequential chunks (`c1` to `c5`)"));
        assert!(MERGED_SYSTEM.contains("c1`–`c5"));
    }

    #[test]
    fn merged_system_group8_widens_like_gates() {
        let g8 = merged_system(8);
        assert!(g8.contains("up to 8 sequential chunks (`c1` to `c8`)"));
        assert!(g8.contains("surrounding chunks (`c1`–`c8`)"));
        assert!(!g8.contains("c1` to `c5`"));
        // Only the count references change: narrowing them back
        // reproduces Appendix A verbatim.
        let narrowed = g8
            .replace("up to 8 sequential chunks (`c1` to `c8`)", "up to 5 sequential chunks (`c1` to `c5`)")
            .replace("surrounding chunks (`c1`–`c8`)", "surrounding chunks (`c1`–`c5`)");
        assert_eq!(narrowed, MERGED_SYSTEM);
    }

    #[test]
    fn record_user_format_matches_gates() {
        let texts = vec!["alpha".to_string(), "beta".to_string()];
        assert_eq!(record_user("T", &texts), "Document: T\n\nc1:\nalpha\n\nc2:\nbeta\n\n");
    }

    #[test]
    fn strip_adjournment_sample_strips() {
        let text = "List on 14.03.2026. Adjourned to next date. Put up on the next date of hearing.";
        assert_eq!(classify_strip(text), Some("adjournment"));
    }

    #[test]
    fn strip_substantive_judgment_chunk_does_not_strip() {
        let text = "We are of the opinion that Section 86 of the Act applies. The appeal is allowed in part; the respondent shall pay compensation as directed. Consequently the penalty is set aside, the ratio in the precedent being followed.";
        assert_eq!(classify_strip(text), None);
    }

    #[test]
    fn strip_appearance_block() {
        let text = "Appearances: For the appellant, Sr. Adv. A. Counsel; for the respondent, Adv. B., Advocate-on-Record. Counsel for the State present.";
        assert_eq!(classify_strip(text), Some("appearance_block"));
    }

    #[test]
    fn dedupe_key_whitespace_and_case_variants_equal() {
        let a = vec!["The  Court\nHeld   Section 86".to_string()];
        let b = vec!["the court held section 86".to_string()];
        assert_eq!(record_dedupe_key(&a), record_dedupe_key(&b));
        let c = vec!["the court held section 87".to_string()];
        assert_ne!(record_dedupe_key(&a), record_dedupe_key(&c));
    }

    #[test]
    fn guarded_parse_panic_degrades_to_ocr() {
        // The adobe-cmap-parser failure mode: a parser panic must
        // become this doc's OCR routing, never a shard failure.
        let out = guarded_parse(|| panic!("bad length of hexstring"));
        assert_eq!(out.text, None);
        assert_eq!(out.ocr_reason.as_deref(), Some("parser_panic: bad length of hexstring"));
        assert!(out.is_panic());
        assert_eq!(out.parse_error().as_deref(), Some("parser_panic: bad length of hexstring"));
    }

    #[test]
    fn guarded_parse_error_empty_and_text() {
        let err = guarded_parse(|| Err("pdf extraction failed: boom".to_string()));
        assert_eq!(err.ocr_reason.as_deref(), Some("parse_error: pdf extraction failed: boom"));
        assert!(!err.is_panic());
        assert!(err.parse_error().is_some());
        let empty = guarded_parse(|| Ok(None));
        assert_eq!(empty.ocr_reason.as_deref(), Some("no_extractable_text"));
        assert_eq!(empty.parse_error(), None);
        let ok = guarded_parse(|| Ok(Some("held".to_string())));
        assert_eq!(ok.text.as_deref(), Some("held"));
        assert_eq!(ok.ocr_reason, None);
    }

    #[test]
    fn panic_payload_string_is_one_line_and_bounded() {
        let payload = "line one\nline two\twith\ttabs".to_string();
        assert_eq!(panic_payload_string(&payload), "line one line two with tabs");
        let long = "x".repeat(500);
        let rendered = panic_payload_string(&long);
        assert_eq!(rendered.chars().count(), 201); // 200 + ellipsis
        assert!(rendered.ends_with('…'));
    }

    #[tokio::test]
    async fn malformed_pdf_degrades_to_ocr_queue_not_shard_failure() {
        use crate::store::LocalStore;
        let dir = std::env::temp_dir().join(format!(
            "phasec-badpdf-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let store = LocalStore::new(&dir);
        let mut manifest = ShardManifest::new(
            "Trib-00042",
            "Trib",
            Scope { bucket: "b".into(), prefix: "fam/".into(), ..Default::default() },
        );
        crate::manifest::save_manifest(&store, &manifest).await.unwrap();
        let mut src = InMemoryDocSource::default();
        src.add("b", "fam/bad.pdf", b"%PDF-1.4 garbage that is not a real pdf at all".to_vec());
        src.add(
            "b",
            "fam/good.txt",
            "The Court held that Section 86 applies. In view of the precedent the appeal is allowed in part and the respondent shall pay compensation as directed consequently. ".repeat(8).into_bytes(),
        );
        let cfg = BuildConfig { group: 5, chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        let outcome = build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
        assert_eq!(outcome.docs_in, 2);
        assert_eq!(outcome.docs_ocr, 1);
        let docs = load_documents(&store, "Trib-00042").await.unwrap();
        let bad = docs.iter().find(|d| d.s3_key.ends_with("bad.pdf")).unwrap();
        assert_eq!(bad.ocr_status, "queued");
        assert_eq!(bad.text_source, "none");
        assert!(bad.parse_error.is_some(), "parse_error recorded: {bad:?}");
        let queue: Vec<OcrQueueRow> =
            read_jsonl(&store, &shard_key("Trib-00042", "ocr_queue.jsonl")).await.unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].doc_id, bad.doc_id);
        assert!(
            queue[0].reason.starts_with("parse_error") || queue[0].reason.starts_with("parser_panic"),
            "{}",
            queue[0].reason
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_doc_id_shape() {
        // Mirror of pipeline.rs:768: "doc-" + 12 hex chars.
        let id = content_doc_id(b"hello");
        assert_eq!(id.len(), 16);
        assert!(id.starts_with("doc-"));
        // sha256("hello") starts 2cf24dba5fb0...
        assert_eq!(id, "doc-2cf24dba5fb0");
    }

    fn chunk(i: usize, stripped: bool) -> ChunkLite {
        let text = format!("text {i}");
        make_chunk_lite(
            format!("doc-x#{i}"),
            i,
            text.clone(),
            i * 100,
            i * 100 + text.chars().count(),
            if stripped { Some("adjournment".into()) } else { None },
        )
    }

    #[test]
    fn grouping_12_chunks_5_5_2() {
        let chunks: Vec<ChunkLite> = (0..12).map(|i| chunk(i, false)).collect();
        let records =
            group_doc_records("HC", "hc-shard-00007", "doc-x", "s3://b/doc-x", "T", &chunks, 5, 3);
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].chunk_ids.len(), 5);
        assert_eq!(records[1].chunk_ids.len(), 5);
        assert_eq!(records[2].chunk_ids.len(), 2);
        assert_eq!(records[0].rid, "p-HC-00007-000003-0");
        assert_eq!(records[2].rid, "p-HC-00007-000003-2");
    }

    #[test]
    fn grouping_excludes_stripped_but_chunkset_keeps_them() {
        let mut chunks: Vec<ChunkLite> = (0..6).map(|i| chunk(i, false)).collect();
        chunks[2].stripped_reason = Some("adjournment".into());
        let records = group_doc_records("SC", "sc-1", "doc-x", "s3://b/doc-x", "T", &chunks, 5, 0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].chunk_ids.len(), 5);
        assert!(!records[0].chunk_ids.contains(&"doc-x#2".to_string()));
        // The stripped chunk is still in the chunk list (retrievable).
        assert_eq!(chunks.len(), 6);
    }

    #[test]
    fn fallback_builder_one_record_per_chunk() {
        let record = Record {
            rid: "p-HC-00001-000000-0".into(),
            family: Family::HC,
            shard_id: "hc-1".into(),
            doc_id: "doc-x".into(),
            source_uri: "s3://b/doc-x".into(),
            title: "T".into(),
            chunk_ids: vec!["doc-x#0".into(), "doc-x#1".into()],
            texts: vec!["a".into(), "b".into()],
            ordinals: vec![0, 1],
        };
        let fb = fallback_records(&record, 1);
        assert_eq!(fb.len(), 2);
        assert_eq!(fb[0].rid, "p-HC-00001-000000-0-fb1-0");
        assert_eq!(fb[1].chunk_ids, vec!["doc-x#1".to_string()]);
        assert_eq!(fb[1].texts, vec!["b".to_string()]);
    }

    #[test]
    fn split_children_replication() {
        assert_eq!(split_children("Short text.", 220).len(), 1);
        let text = "First sentence here. Second sentence follows with more words to fill. Third sentence adds even more content to the piece. Fourth sentence keeps going with additional legal reasoning and analysis.";
        let pieces = split_children(text, 60);
        assert!(pieces.len() >= 2, "{pieces:?}");
    }

    #[test]
    fn freeze_tagging_hashes_and_counts() {
        let c = make_chunk_lite("doc-x#0".into(), 0, "hello".into(), 0, 5, None);
        assert_eq!(
            c.content_hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(c.char_count, 5);
        // Char count is characters, not bytes.
        let uni = make_child_lite("doc-x#0#c0".into(), "doc-x#0".into(), "धारा 86".into());
        assert_eq!(uni.char_count, 7);
        assert_eq!(uni.content_hash, chunk_content_hash("धारा 86"));
        let frozen = BuildConfig::default();
        assert!(frozen.is_frozen());
        assert_eq!(frozen.chunker_version(), crate::contracts::CHUNKER_VERSION);
        let small = BuildConfig { chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        assert!(!small.is_frozen());
        assert_eq!(small.chunker_version(), "unfrozen-300x50-child220");
    }

    #[tokio::test]
    async fn build_writes_documents_rows() {
        use crate::store::LocalStore;
        let dir = std::env::temp_dir().join(format!(
            "phasec-docs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let store = LocalStore::new(&dir);
        let mut manifest = ShardManifest::new(
            "Trib-00001",
            "Trib",
            Scope { bucket: "b".into(), prefix: "CESTAT/".into(), ..Default::default() },
        );
        crate::manifest::save_manifest(&store, &manifest).await.unwrap();
        let mut src = InMemoryDocSource::default();
        let body = "The Court held that Section 86 applies. In view of the precedent the appeal is allowed in part and the respondent shall pay compensation as directed consequently. ".repeat(10);
        src.add(
            "b",
            "CESTAT/Delhi/2024/ST_1_2024__Acme_vs_Commissioner__2024-03-14__ab12.txt",
            body.clone().into_bytes(),
        );
        src.add("b", "CESTAT/Delhi/2024/scan.txt", b"  \n ".to_vec());
        let cfg = BuildConfig { group: 5, chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        let outcome = build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
        assert_eq!(outcome.documents, 2);
        assert_eq!(manifest.count("documents"), 2);
        let docs = load_documents(&store, "Trib-00001").await.unwrap();
        assert_eq!(docs.len(), 2);
        let native = docs.iter().find(|d| d.text_source == "native").unwrap();
        assert_eq!(native.file_size_bytes, body.len() as u64);
        assert_eq!(native.content_hash, full_content_hash(body.as_bytes()));
        assert_eq!(native.doc_id, content_doc_id(body.as_bytes()));
        assert_eq!(native.case_no.as_deref(), Some("ST 1 2024"));
        assert_eq!(native.appellant.as_deref(), Some("Acme"));
        assert_eq!(native.order_date.as_deref(), Some("2024-03-14"));
        assert_eq!(native.tribunal.as_deref(), Some("CESTAT"));
        assert_eq!(native.bench.as_deref(), Some("Delhi"));
        assert_eq!(native.ocr_status, "not_needed");
        assert_eq!(native.embed_status, "pending");
        assert_eq!(native.llm_status, "pending");
        assert_eq!(native.embed_model, EMBED_MODEL);
        assert_eq!(native.embed_dim, 1024);
        assert_eq!(native.page_count, None); // .txt, not PDF
        assert!(native.chunk_count >= 1);
        let queued = docs.iter().find(|d| d.ocr_status == "queued").unwrap();
        assert_eq!(queued.text_source, "none");
        assert_eq!(queued.chunk_count, 0);
        assert_eq!(queued.file_size_bytes, 4);
        // Chunk counts agree with the stored chunk sets.
        let sets = load_chunk_sets(&store, "Trib-00001").await.unwrap();
        for d in &docs {
            let cs = sets.iter().find(|cs| cs.doc_id == d.doc_id).unwrap();
            assert_eq!(d.chunk_count, cs.chunks.len() as u64);
            assert_eq!(d.children_count, cs.children.len() as u64);
            assert_eq!(d.chunker_version, cs.chunker_version);
            for c in &cs.chunks {
                assert_eq!(c.content_hash, chunk_content_hash(&c.text));
                assert_eq!(c.char_count, c.text.chars().count());
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn html_docs_chunk_natively_and_html_text_stamps_provenance() {
        use crate::store::LocalStore;
        let dir = std::env::temp_dir().join(format!(
            "phasec-html-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let store = LocalStore::new(&dir);
        let mut manifest = ShardManifest::new(
            "Acts-00099",
            "Acts",
            Scope { bucket: "b".into(), prefix: "MEA/".into(), ..Default::default() },
        );
        crate::manifest::save_manifest(&store, &manifest).await.unwrap();
        let mut src = InMemoryDocSource::default();
        let html = format!(
            "<html><head><title>Answer</title><script>ignore()</script></head><body><p>{}</p></body></html>",
            "The Ministry stated that the agreement applies. ".repeat(20)
        );
        src.add("b", "MEA/ExternalAffairs/RajyaSabha/answer.html", html.into_bytes());
        src.add("b", "MEA/ExternalAffairs/RajyaSabha/scan.txt", b"  \n ".to_vec());
        let cfg = BuildConfig { group: 5, chunk_size: 300, chunk_overlap: 50, ..Default::default() };
        let outcome = build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
        assert_eq!(outcome.documents, 2);
        // The .html doc chunks in the first pass (native), it is
        // NOT routed to the OCR queue.
        assert_eq!(outcome.docs_ocr, 1, "only the blank scan queues: {outcome:?}");
        let docs = load_documents(&store, "Acts-00099").await.unwrap();
        let html_doc = docs.iter().find(|d| d.s3_key.ends_with(".html")).unwrap();
        assert_eq!(html_doc.text_source, "native");
        assert_eq!(html_doc.ocr_status, "not_needed");
        assert!(html_doc.chunk_count >= 1);
        let queue: Vec<OcrQueueRow> =
            read_jsonl(&store, &shard_key("Acts-00099", "ocr_queue.jsonl")).await.unwrap();
        assert_eq!(queue.len(), 1);
        assert!(queue[0].source_uri.ends_with("scan.txt"));
        // A queued doc resolved by HTML text extraction stamps
        // html_text provenance, never ocr.
        let rows = vec![crate::contracts::OcrTextRow {
            doc_id: queue[0].doc_id.clone(),
            text: "Extracted answer text with enough content to chunk. ".repeat(10),
            pages: 0,
            engine: "html_text".into(),
        }];
        let pass = build_ocr_second_pass(&store, &mut manifest, &cfg, &rows).await.unwrap();
        assert_eq!(pass.docs_resolved, 1);
        let docs = load_documents(&store, "Acts-00099").await.unwrap();
        let resolved = docs.iter().find(|d| d.doc_id == queue[0].doc_id).unwrap();
        assert_eq!(resolved.text_source, "html_text");
        assert_eq!(resolved.ocr_status, "done");
        assert!(resolved.chunk_count >= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rebuild_identity_and_concurrency_determinism() {
        use crate::store::LocalStore;
        let mk_store = |tag: &str| {
            let dir = std::env::temp_dir().join(format!(
                "phasec-rebuild-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            (LocalStore::new(&dir), dir)
        };
        let body = |seed: &str| {
            format!("The Court held that Section 86 of the {seed} Act applies. In view of the precedent the appeal is allowed in part and the respondent shall pay compensation as directed consequently. ").repeat(8)
        };
        let mut src = InMemoryDocSource::default();
        src.add("b", "fam/a.txt", body("Alpha").into_bytes());
        src.add("b", "fam/b.txt", body("Beta").into_bytes());
        src.add("b", "fam/c.txt", body("Alpha").into_bytes()); // dup of a
        src.add("b", "fam/scan.txt", b" \n".to_vec());

        // Build twice: sequential vs concurrent fetch windows.
        let mut hashes = Vec::new();
        for (tag, conc) in [("seq", 1usize), ("par", 8usize)] {
            let (store, dir) = mk_store(tag);
            let mut manifest = ShardManifest::new(
                "Trib-00007",
                "Trib",
                Scope { bucket: "b".into(), prefix: "fam/".into(), ..Default::default() },
            );
            crate::manifest::save_manifest(&store, &manifest).await.unwrap();
            let cfg = BuildConfig {
                group: 2,
                chunk_size: 300,
                chunk_overlap: 50,
                fetch_concurrency: conc,
                ..Default::default()
            };
            let outcome = build_shard_records(&store, &mut manifest, &cfg, &src).await.unwrap();
            assert!(outcome.dup_copies >= 1, "dup doc c must dedupe: {outcome:?}");
            let mut file_hashes = Vec::new();
            for file in ["chunks.jsonl", "records.jsonl", "dedupe.jsonl", "texts.jsonl", "ocr_queue.jsonl"] {
                file_hashes.push(
                    stored_file_sha256(&store, &shard_key("Trib-00007", file)).await.unwrap(),
                );
            }
            hashes.push(file_hashes);

            // Identity: rebuild from stored chunks to a temp
            // prefix must reproduce byte-identical artifacts.
            let rebuilt = rebuild_records(&store, "Trib-00007", 2, Some("identity-check/"))
                .await
                .unwrap();
            for (file, rebuilt_hash) in [
                ("records.jsonl", &rebuilt.records_sha256),
                ("dedupe.jsonl", &rebuilt.dedupe_sha256),
                ("texts.jsonl", &rebuilt.texts_sha256),
            ] {
                let stored_hash =
                    stored_file_sha256(&store, &shard_key("Trib-00007", file)).await.unwrap();
                assert_eq!(stored_hash.as_deref(), Some(rebuilt_hash.as_str()), "{file} identity");
                let tmp_hash =
                    stored_file_sha256(&store, &format!("identity-check/{file}")).await.unwrap();
                assert_eq!(tmp_hash.as_deref(), Some(rebuilt_hash.as_str()), "{file} temp copy");
            }
            // OCR second pass keeps identity too.
            let ocr_rows = vec![crate::contracts::OcrTextRow {
                doc_id: content_doc_id(b" \n"),
                text: body("Scanned"),
                pages: 3,
                engine: "test".into(),
            }];
            let ocr_outcome =
                build_ocr_second_pass(&store, &mut manifest, &cfg, &ocr_rows).await.unwrap();
            assert_eq!(ocr_outcome.docs_resolved, 1);
            let rebuilt2 = rebuild_records(&store, "Trib-00007", 2, Some("identity-check2/"))
                .await
                .unwrap();
            let stored_hash =
                stored_file_sha256(&store, &shard_key("Trib-00007", "records.jsonl"))
                    .await
                    .unwrap();
            assert_eq!(stored_hash.as_deref(), Some(rebuilt2.records_sha256.as_str()));
            let docs = load_documents(&store, "Trib-00007").await.unwrap();
            let scanned = docs.iter().find(|d| d.doc_id == content_doc_id(b" \n")).unwrap();
            assert_eq!(scanned.text_source, "ocr");
            assert_eq!(scanned.ocr_status, "done");
            assert!(scanned.chunk_count >= 1);
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert_eq!(hashes[0], hashes[1], "fetch concurrency must not change artifact bytes");
    }

    #[test]
    fn streaming_derive_matches_inmemory_bytes() {
        // derive_streaming must produce byte-identical files to
        // derive_artifacts (the streaming build path depends on it).
        let dir = std::env::temp_dir().join(format!(
            "phasec-stream-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mk_cs = |doc: &str, texts: &[&str]| -> ChunkSet {
            let chunks: Vec<ChunkLite> = texts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    make_chunk_lite(format!("{doc}#{i}"), i, t.to_string(), 0, t.len(), None)
                })
                .collect();
            let children = vec![make_child_lite(
                format!("{doc}#0#c0"),
                format!("{doc}#0"),
                "child piece".into(),
            )];
            ChunkSet {
                doc_id: doc.into(),
                source_uri: format!("s3://b/{doc}"),
                title: "T".into(),
                family: Family::SC,
                chunks,
                ocr_needed: false,
                children,
                stripped_ids: Vec::new(),
                chunker_version: crate::contracts::CHUNKER_VERSION.into(),
            }
        };
        let sets = vec![
            mk_cs("doc-a", &["alpha one", "alpha two", "alpha three"]),
            mk_cs("doc-b", &["alpha one", "alpha two"]), // dup record of a's first group
            mk_cs("doc-c", &["gamma"]),
        ];
        let derived = derive_artifacts(&sets, "SC-00001", 2);
        let chunks_path = dir.join("chunks.jsonl");
        {
            let mut w = JsonlFileWriter::create(&chunks_path).unwrap();
            for cs in &sets {
                w.write_row(cs).unwrap();
            }
            w.finish().unwrap();
        }
        let counts = derive_streaming(
            &chunks_path,
            "SC-00001",
            2,
            &dir.join("records.jsonl"),
            &dir.join("dedupe.jsonl"),
            &dir.join("texts.jsonl"),
        )
        .unwrap();
        assert_eq!(counts.records, derived.records.len() as u64);
        assert_eq!(counts.dup_copies, derived.dup_copies);
        assert_eq!(counts.texts, derived.texts.len() as u64);
        for (file, rows_bytes) in [
            ("records.jsonl", crate::store::jsonl_bytes(&derived.records).unwrap()),
            ("dedupe.jsonl", crate::store::jsonl_bytes(&derived.dedupe).unwrap()),
            ("texts.jsonl", crate::store::jsonl_bytes(&derived.texts).unwrap()),
        ] {
            let streamed = std::fs::read(dir.join(file)).unwrap();
            assert_eq!(streamed, rows_bytes, "{file} bytes differ");
            assert_eq!(file_sha256(&dir.join(file)).unwrap(), full_content_hash(&rows_bytes));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn expand_scope_splits_recursively() {
        let mut src = InMemoryDocSource::default();
        for i in 0..30 {
            src.add("b", &format!("fam/doc-{i:02}.txt"), b"x".to_vec());
        }
        let scope = Scope { bucket: "b".into(), prefix: "fam/".into(), ..Default::default() };
        let keys = expand_scope_keys(&src, &scope, 5).await.unwrap();
        assert_eq!(keys.len(), 30);
        assert_eq!(keys[0], "fam/doc-00.txt");
    }

    #[tokio::test]
    async fn ocr_second_pass_never_resolves_empty_text() {
        // Regression (SC-00007, 2026-12-05): an empty OCR row
        // resolved its doc at chunk_count=0 with
        // ocr_status=done; apply rejected it and the doc had
        // left the queue, stranding it permanently.
        let dir = std::env::temp_dir().join(format!(
            "phasec-ocr-empty-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = crate::store::LocalStore::new(&dir);
        let plan = crate::contracts::ShardPlan {
            shard_id: "SC-00007".to_string(),
            family: Family::SC,
            bucket: "b".to_string(),
            scopes: vec![],
            est_docs: 2,
            est_chunks: 0.0,
            est_records: 0.0,
            projected_cost_usd: 0.0,
        };
        let mut manifest = crate::manifest::new_manifest(&plan);
        let queued_set = |doc_id: &str| ChunkSet {
            doc_id: doc_id.to_string(),
            source_uri: format!("s3://b/{doc_id}.pdf"),
            title: doc_id.to_string(),
            family: Family::SC,
            chunks: vec![],
            ocr_needed: true,
            children: vec![],
            stripped_ids: vec![],
            chunker_version: String::new(),
        };
        let doc_row = |doc_id: &str| -> DocumentRow {
            serde_json::from_value(serde_json::json!({
                "doc_id": doc_id,
                "bucket": "b",
                "s3_key": format!("{doc_id}.pdf"),
                "file_size_bytes": 10,
                "content_hash": "0".repeat(64),
                "family": "SC",
                "chunk_count": 0,
                "children_count": 0,
                "chunker_version": "",
                "text_source": "none",
                "ocr_status": "queued",
                "embed_status": "pending",
                "llm_status": "pending",
                "embed_model": "",
                "embed_model_revision": "",
                "embed_pooling": "",
                "embed_max_length": 0,
                "embed_dim": 0,
                "ingested_at": "2026-12-05T00:00:00Z",
            }))
            .unwrap()
        };
        let shard_id = "SC-00007";
        write_jsonl(
            &store,
            &shard_key(shard_id, "chunks.jsonl"),
            &[queued_set("doc-real"), queued_set("doc-empty")],
        )
        .await
        .unwrap();
        write_jsonl(
            &store,
            &shard_key(shard_id, "ocr_queue.jsonl"),
            &[
                OcrQueueRow {
                    doc_id: "doc-real".to_string(),
                    source_uri: "s3://b/doc-real.pdf".to_string(),
                    reason: "no_text".to_string(),
                },
                OcrQueueRow {
                    doc_id: "doc-empty".to_string(),
                    source_uri: "s3://b/doc-empty.pdf".to_string(),
                    reason: "no_text".to_string(),
                },
            ],
        )
        .await
        .unwrap();
        write_jsonl(
            &store,
            &shard_key(shard_id, "documents.jsonl"),
            &[doc_row("doc-real"), doc_row("doc-empty")],
        )
        .await
        .unwrap();
        let cfg = BuildConfig::default();
        let rows = vec![
            crate::contracts::OcrTextRow {
                doc_id: "doc-real".to_string(),
                text: "The appeal is allowed. The respondent shall pay \
                       compensation as directed by the tribunal below."
                    .to_string(),
                pages: 1,
                engine: "surya".to_string(),
            },
            crate::contracts::OcrTextRow {
                doc_id: "doc-empty".to_string(),
                text: String::new(),
                pages: 3,
                engine: "surya".to_string(),
            },
        ];
        let outcome = build_ocr_second_pass(&store, &mut manifest, &cfg, &rows)
            .await
            .unwrap();
        assert_eq!(outcome.docs_resolved, 1);
        assert_eq!(outcome.docs_skipped_empty, 1);
        assert_eq!(outcome.docs_still_queued, 1);
        assert_eq!(manifest.count("docs_ocr"), 1);
        let queue: Vec<OcrQueueRow> =
            read_jsonl(&store, &shard_key(shard_id, "ocr_queue.jsonl")).await.unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].doc_id, "doc-empty");
        let docs: Vec<DocumentRow> =
            read_jsonl(&store, &shard_key(shard_id, "documents.jsonl")).await.unwrap();
        let empty = docs.iter().find(|d| d.doc_id == "doc-empty").unwrap();
        assert_eq!(empty.ocr_status, "queued");
        assert_eq!(empty.chunk_count, 0);
        let real = docs.iter().find(|d| d.doc_id == "doc-real").unwrap();
        assert_eq!(real.ocr_status, "done");
        assert!(real.chunk_count > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
