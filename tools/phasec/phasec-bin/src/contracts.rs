//! Shared Phase C contracts: the on-store JSON/JSONL shapes every
//! stage agrees on, plus the measured corpus/cost constants from
//! the approved plan (`~/workspace/your_files/batch-inference-10k-plan.md`
//! §3 measured numbers, §8 caps, Appendix A prompt).
//!
//! Piece A owns this file. Piece B's additive row types
//! (`ChildLite`, `DedupeRow`, `OcrQueueRow`, `FailedRow`,
//! `AppliedRow`, `ExtractOutput`) and a few additive fields on the
//! shared structs (`Record::shard_id`, `ChunkLite::stripped_reason`,
//! `ChunkSet::family/children/stripped_ids`, `Scope::bucket`,
//! `ShardManifest::scope/counts/cost_usd/model/prompt_version`)
//! are retained with serde defaults so both pieces compile against
//! one contract; integration may prune them once the pipeline is
//! unified.
//!
//! Store layout (keys relative to the PhasecStore root):
//!   _bootstrap/jv-phasec/ledger.jsonl            LedgerRow (JSONL)
//!   _bootstrap/jv-phasec/{family}/plan.json      Vec<ShardPlan>
//!   _bootstrap/jv-phasec/{family}/{shard_id}/manifest.json
//!   _bootstrap/jv-phasec/{family}/{shard_id}/chunks.jsonl        ChunkSet per doc
//!   _bootstrap/jv-phasec/{family}/{shard_id}/records.jsonl       canonical Records only
//!   _bootstrap/jv-phasec/{family}/{shard_id}/dedupe.jsonl        DedupeRow (dup -> canonical)
//!   _bootstrap/jv-phasec/{family}/{shard_id}/ocr_queue.jsonl     OcrQueueRow
//!   _bootstrap/jv-phasec/{family}/{shard_id}/texts.jsonl         TextRow (parent + child)
//!   _bootstrap/jv-phasec/{family}/{shard_id}/documents.jsonl     DocumentRow (one per doc)
//!   _bootstrap/jv-phasec/{family}/{shard_id}/outputs.jsonl       ExtractOutput (extract stage)
//!   _bootstrap/jv-phasec/{family}/{shard_id}/outputs/part-*.jsonl
//!   _bootstrap/jv-phasec/{family}/{shard_id}/fallback_records.jsonl
//!   _bootstrap/jv-phasec/{family}/{shard_id}/fallback_outputs.jsonl (+ part files)
//!   _bootstrap/jv-phasec/{family}/{shard_id}/embeddings.jsonl    EmbeddingRow
//!   _bootstrap/jv-phasec/{family}/{shard_id}/aux_texts.jsonl     TextRow (#kw, apply stage)
//!   _bootstrap/jv-phasec/{family}/{shard_id}/aux_embeddings.jsonl
//!   _bootstrap/jv-phasec/{family}/{shard_id}/payloads.jsonl      file-mode apply output
//!   _bootstrap/jv-phasec/{family}/{shard_id}/applied_docs.jsonl  AppliedRow
//!   _bootstrap/jv-phasec/{family}/{shard_id}/failed.jsonl        FailedRow
//!   _bootstrap/jv-phasec/{family}/{shard_id}/apply_report.json
//!
//! Shard ids minted by the planner are `"{family}-{seq:05}"`
//! (e.g. `SC-00001`), so [`shard_key`] can derive the family
//! segment from the id. Ids that do not parse as a family fall
//! back to the legacy `shards/{shard_id}/` prefix (piece-B test
//! shards); production ids always parse.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Families + measured corpus shape (plan §1/§3)
// ---------------------------------------------------------------------------

/// Corpus family. Sequence order for Phase C execution is
/// SC -> Acts -> Trib -> HC (plan §9); [`Family::all`] returns
/// that order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Family {
    SC,
    Acts,
    Trib,
    HC,
}

impl Family {
    pub fn name(&self) -> &'static str {
        match self {
            Family::SC => "SC",
            Family::Acts => "Acts",
            Family::Trib => "Trib",
            Family::HC => "HC",
        }
    }

    /// Source bucket holding the family's corpus objects.
    pub fn bucket(&self) -> &'static str {
        match self {
            Family::SC => "supreme-court-order-lex",
            Family::Acts => "lexagent-acts",
            Family::Trib => "indian-tribunal-judgments-lex-149",
            Family::HC => "indian-high-court-judgments-lex-149",
        }
    }

    /// Per-family share of the $9,000 inference cap (plan §3).
    /// A family breaching its envelope pauses the programme.
    pub fn envelope_usd(&self) -> f64 {
        self.envelope_for(Route::Spot)
    }

    /// Per-family envelope for an execution route (Bedrock shares
    /// are the same record shares of its $12,600 cap).
    pub fn envelope_for(&self, route: Route) -> f64 {
        match (route, self) {
            (Route::Spot, Family::SC) => 99.0,
            (Route::Spot, Family::Acts) => 405.0,
            (Route::Spot, Family::Trib) => 1989.0,
            (Route::Spot, Family::HC) => 6507.0,
            (Route::Bedrock, Family::SC) => 139.0,
            (Route::Bedrock, Family::Acts) => 567.0,
            (Route::Bedrock, Family::Trib) => 2785.0,
            (Route::Bedrock, Family::HC) => 9110.0,
        }
    }

    /// Measured corpus chunks (pilot chunks/doc x corpus docs).
    pub fn corpus_chunks(&self) -> f64 {
        match self {
            Family::SC => 1_921_832.0,
            Family::Acts => 7_750_751.0,
            Family::Trib => 38_693_279.0,
            Family::HC => 124_117_990.0,
        }
    }

    /// Measured chunks per document (pilot, 2026-12-02).
    pub fn chunks_per_doc(&self) -> f64 {
        match self {
            Family::SC => 44.0,
            Family::Acts => 26.9,
            Family::Trib => 12.3,
            Family::HC => 6.4,
        }
    }

    /// Measured corpus documents (corpus_chunks / chunks_per_doc).
    pub fn corpus_docs(&self) -> f64 {
        self.corpus_chunks() / self.chunks_per_doc()
    }

    /// Share of chunk groups routed away from the LLM by the regex
    /// pre-filter (pure boilerplate/structural groups), measured
    /// per family in Phase B.
    pub fn routing_rate(&self) -> f64 {
        match self {
            Family::Trib => 0.0163,
            Family::HC => 0.00132,
            Family::SC | Family::Acts => 0.0,
        }
    }

    /// Execution sequence: SC -> Acts -> Trib -> HC.
    pub fn all() -> [Family; 4] {
        [Family::SC, Family::Acts, Family::Trib, Family::HC]
    }

    /// Parse a family name ("SC" | "Acts" | "Trib" | "HC";
    /// "Tribunals" accepted as an alias, case-insensitive).
    pub fn from_name(s: &str) -> Option<Family> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sc" => Some(Family::SC),
            "acts" => Some(Family::Acts),
            "trib" | "tribunals" => Some(Family::Trib),
            "hc" => Some(Family::HC),
            _ => None,
        }
    }
}

impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ---------------------------------------------------------------------------
// Caps + measured cost-model constants (plan §3/§8)
// ---------------------------------------------------------------------------

/// Hard inference-compute cap (plan §8).
pub const INFERENCE_CAP_USD: f64 = 9000.0;
/// Hard all-in programme cap: inference + OCR + embed + buffer.
pub const ALL_IN_CAP_USD: f64 = 10800.0;

/// Execution route. Spot = vLLM shards priced $/instance-hour;
/// Bedrock = Batch Inference priced per token (JISHAN GO BEDROCK
/// 2026-12-02: inference cap $12,600, all-in $14,400).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Spot,
    Bedrock,
}

impl Route {
    pub fn from_name(s: &str) -> Option<Route> {
        match s.trim().to_ascii_lowercase().as_str() {
            "spot" => Some(Route::Spot),
            "bedrock" => Some(Route::Bedrock),
            _ => None,
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Route::Spot => "spot",
            Route::Bedrock => "bedrock",
        }
    }
    pub fn inference_cap_usd(&self) -> f64 {
        match self {
            Route::Spot => INFERENCE_CAP_USD,
            Route::Bedrock => BEDROCK_INFERENCE_CAP_USD,
        }
    }
    pub fn all_in_cap_usd(&self) -> f64 {
        match self {
            Route::Spot => ALL_IN_CAP_USD,
            Route::Bedrock => BEDROCK_ALL_IN_CAP_USD,
        }
    }
}

pub const BEDROCK_INFERENCE_CAP_USD: f64 = 12600.0;
pub const BEDROCK_ALL_IN_CAP_USD: f64 = 14400.0;
/// Bedrock Batch token rates (50% of on-demand $0.15/$0.60).
pub const BEDROCK_INPUT_USD_PER_MTOK: f64 = 0.075;
pub const BEDROCK_OUTPUT_USD_PER_MTOK: f64 = 0.30;
/// Runner stops launching new shards at this fraction of the
/// inference cap (plan §8: 90%).
pub const HALT_FRACTION: f64 = 0.90;
/// Fixed max concurrent Spot instances (plan §8).
pub const MAX_CONCURRENCY: usize = 8;
/// Measured boilerplate-strip rate (Phase B: ~0.15% pooled).
pub const STRIP_RATE: f64 = 0.001519;
/// Measured exact-duplicate rate (Phase B: ~1.24%).
pub const DEDUPE_RATE: f64 = 0.012424;
/// Chunks per merged record (Appendix A design).
pub const GROUP_DEFAULT: usize = 5;

// ---------------------------------------------------------------------------
// Chunker freeze (chunk/embed-first mode, JISHAN 2026-12-03)
// ---------------------------------------------------------------------------

/// Frozen chunker identity. Every chunk produced under the frozen
/// parameters carries this version; the LLM stage later extracts
/// over exactly these chunks, so the parameters below must never
/// change under this version string — a parameter change mints a
/// new CHUNKER_VERSION and re-chunks.
pub const CHUNKER_VERSION: &str = "chunker-v1-1200x200";
/// Git short hash of the commit the freeze was cut from (the
/// freeze commit's parent), recorded in every manifest so the
/// exact chunker/strip code is recoverable.
pub const CHUNKER_FREEZE_GIT: &str = "d43e8b7";
/// Frozen recursive-char chunker parameters (production defaults,
/// crates/common env defaults LEGAL_RAG_CHUNK_SIZE/OVERLAP).
pub const FROZEN_CHUNK_SIZE: usize = 1200;
pub const FROZEN_CHUNK_OVERLAP: usize = 200;
/// Frozen child match-unit target (pipeline LEGAL_RAG_CHILD_CHARS
/// default). The strip classifier rules are frozen as the code at
/// CHUNKER_FREEZE_GIT (records::StripRules).
pub const FROZEN_CHILD_TARGET_CHARS: usize = 220;
/// Records-stage schema version. v2 = freeze tagging (chunk
/// content_hash/char_count, ChunkSet chunker_version) + per-shard
/// documents.jsonl. A manifest below this version rebuilds its
/// records stage instead of resuming stale-format artifacts.
pub const RECORDS_SCHEMA_VERSION: u32 = 2;

/// Pinned embedding configuration (chunk/embed-first mode: these
/// embeddings are computed once and must join the later LLM stage
/// unchanged, so model + revision + pooling are part of the
/// contract, recorded in every manifest and documents row).
pub const EMBED_MODEL: &str = "BAAI/bge-m3";
pub const EMBED_MODEL_REVISION: &str = "5617a9f61b028005a4858fdac845db406aefb181";
pub const EMBED_POOLING: &str = "cls";
pub const EMBED_MAX_LENGTH: usize = 1024;
pub const EMBED_DIM: usize = 1024;

/// Chunker version tag for a parameter set: the frozen identity
/// when the parameters match the freeze exactly, an explicit
/// "unfrozen-…" tag otherwise (test builds at other sizes must
/// never masquerade as frozen output).
pub fn chunker_version_for(chunk_size: usize, chunk_overlap: usize, child_target: usize) -> String {
    if chunk_size == FROZEN_CHUNK_SIZE
        && chunk_overlap == FROZEN_CHUNK_OVERLAP
        && child_target == FROZEN_CHILD_TARGET_CHARS
    {
        CHUNKER_VERSION.to_string()
    } else {
        format!("unfrozen-{chunk_size}x{chunk_overlap}-child{child_target}")
    }
}

/// sha256 hex of a chunk's text — the stable per-chunk content
/// identity the LLM stage joins on (chunk ids are positional;
/// this hash survives any re-derivation check).
pub fn chunk_content_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}
/// Extraction max_tokens (zero truncation required at this cap).
pub const MAX_TOKENS: u32 = 4096;
/// Production prompt identifier (Appendix A, verbatim).
pub const PROMPT_VERSION: &str = "appendix-a-v1";
/// Token-model throughput for cost projection (Spot vLLM planning
/// rates; G8 measures realized tok/s).
pub const PREFILL_TOK_S: f64 = 35000.0;
pub const DECODE_TOK_S: f64 = 7000.0;
/// Non-inference all-in lines (plan §3 measured): OCR $915,
/// Spot embed $116, buffer $786.
pub const OCR_USD: f64 = 915.0;
pub const EMBED_USD: f64 = 116.0;
pub const BUFFER_USD: f64 = 786.0;
/// Default Spot instance type for launch checks (CLI default price
/// $2.03/h is this type's planning price).
pub const DEFAULT_ITYPE: &str = "g5.12xlarge";

/// Spot price ceiling ($/h) per instance type: shards launch only
/// at or below the ceiling; above it the fleet pauses (plan §8).
pub fn price_ceiling(itype: &str) -> Option<f64> {
    match itype {
        "g5.12xlarge" => Some(2.50),
        "g6e.12xlarge" => Some(5.00),
        "g6e.24xlarge" => Some(7.00),
        "g5.24xlarge" => Some(4.00),
        "p5.48xlarge" => Some(22.00),
        _ => None,
    }
}

/// Production system prompt — Appendix A, verbatim (JISHAN's
/// design; identical to gates-bin MERGED_SYSTEM).
pub const MERGED_SYSTEM: &str = r#"You are an expert Indian legal knowledge-graph and search-augmentation extractor.
You will receive up to 5 sequential chunks (`c1` to `c5`) from a single legal document.

TASK:
For EACH chunk independently, extract:
1. `e`: Legal entities (Parties, Judges, Courts, Statutes, Sections, Articles, Precedents, Legal Doctrines).
2. `r`: Directed legal relationships `[subject, predicate, object]` grounded strictly in that chunk (e.g., `CITES`, `OVERRULES`, `INTERPRETS`, `APPLIES_SECTION`, `HELD_AGAINST`, `AMENDS`).
3. `kw`: 5–8 high-signal search keywords/phrases (`#kw`) capturing legal issues, statutory provisions, and ratio decidendi for hybrid retrieval.

STRICT RULES:
- Use surrounding chunks (`c1`–`c5`) ONLY to resolve pronouns/abbreviations (e.g., "the Appellant", "the said Act"), but attribute every entity, relation, and `#kw` strictly to the `id` where it appears.
- Return ONLY valid JSON matching the exact schema below. No markdown, no explanations.
- Omit empty arrays (`e`, `r`, `kw`) if a chunk has no substantive legal content.
- Keep reasoning brief and direct; do not restate chunk text in reasoning.

OUTPUT JSON SCHEMA:
{"items":[{"id":"c1","e":[["Name","TYPE"]],"r":[["Subj","PRED","Obj"]],"kw":["term1","term2"]}]}"#;

/// FNV-1a 64-bit hash (same constants as gates-bin `fnv`); used
/// for deterministic ordering/sampling, never for identity.
pub fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Current UTC time as RFC 3339 (seconds precision, `Z` suffix).
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

// ---------------------------------------------------------------------------
// Cost model
// ---------------------------------------------------------------------------

/// Gate-measured token anatomy per merged record. The Phase B
/// gate measurement replaces the placeholder before any corpus
/// spend (plan §5 gate 3 / §8 launch gate).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GateMeasurements {
    pub input_tokens_mean: f64,
    pub output_tokens_mean: f64,
    pub output_tokens_p95: f64,
    pub source: String,
    pub measured_at: String,
    /// Chunks per record the token means were measured at
    /// (ladder arms regroup; record counts scale with it).
    #[serde(default = "default_group")]
    pub group: usize,
    /// Trimmed prompt variant (token-budget rules) measured.
    #[serde(default)]
    pub trimmed: bool,
}

fn default_group() -> usize {
    GROUP_DEFAULT
}

impl GateMeasurements {
    /// Plan placeholder (1950 in / 700 out mean / 1400 p95) used
    /// until the gate arms report. Any projection computed from
    /// this is provisional; the CLI warns loudly when it is used.
    pub fn placeholder() -> Self {
        Self {
            input_tokens_mean: 1950.0,
            output_tokens_mean: 700.0,
            output_tokens_p95: 1400.0,
            source: "plan-placeholder-2026-12-02".to_string(),
            measured_at: "2026-12-02T00:00:00Z".to_string(),
            group: GROUP_DEFAULT,
            trimmed: false,
        }
    }

    pub fn is_placeholder(&self) -> bool {
        self.source.starts_with("plan-placeholder")
    }

    /// Token-model seconds per record: prefill at PREFILL_TOK_S,
    /// decode at DECODE_TOK_S. Mean output drives cost; p95 is a
    /// truncation-risk signal against MAX_TOKENS, not a cost input.
    pub fn sec_per_record(&self) -> f64 {
        self.input_tokens_mean / PREFILL_TOK_S + self.output_tokens_mean / DECODE_TOK_S
    }

    /// Projected USD per record at a Spot price ($/hour).
    pub fn usd_per_record(&self, price_per_hour: f64) -> f64 {
        self.sec_per_record() * price_per_hour / 3600.0
    }

    /// Projected USD per record on Bedrock Batch (per-token).
    pub fn usd_per_record_bedrock(&self) -> f64 {
        (self.input_tokens_mean * BEDROCK_INPUT_USD_PER_MTOK
            + self.output_tokens_mean * BEDROCK_OUTPUT_USD_PER_MTOK)
            / 1_000_000.0
    }

    /// Route-aware USD per record. `price_per_hour` is ignored on
    /// the Bedrock route (token-priced).
    pub fn usd_per_record_route(&self, route: Route, price_per_hour: f64) -> f64 {
        match route {
            Route::Spot => self.usd_per_record(price_per_hour),
            Route::Bedrock => self.usd_per_record_bedrock(),
        }
    }
}

/// Estimated merged records for `docs` documents of a family:
/// chunks/doc x (1 - strip) x (1 - routing) x (1 - dedupe) / group.
pub fn est_records(family: Family, docs: f64) -> f64 {
    est_records_group(family, docs, GROUP_DEFAULT)
}

/// Group-aware estimate: token means in GateMeasurements are
/// per-record AT the measured group, so record counts must use
/// the same group (g3/g2 arms regroup the same chunks).
pub fn est_records_group(family: Family, docs: f64, group: usize) -> f64 {
    docs * family.chunks_per_doc()
        * (1.0 - STRIP_RATE)
        * (1.0 - family.routing_rate())
        * (1.0 - DEDUPE_RATE)
        / group.max(1) as f64
}

/// Estimated merged records for the family's whole corpus.
pub fn corpus_est_records(family: Family) -> f64 {
    est_records(family, family.corpus_docs())
}

pub fn corpus_est_records_group(family: Family, group: usize) -> f64 {
    est_records_group(family, family.corpus_docs(), group)
}

// ---------------------------------------------------------------------------
// Store layout helpers
// ---------------------------------------------------------------------------

/// Root prefix for all Phase C state in the store.
pub fn phasec_root() -> String {
    "_bootstrap/jv-phasec/".to_string()
}

/// Prefix holding one shard's artifacts.
pub fn shard_prefix(family: Family, shard_id: &str) -> String {
    format!("_bootstrap/jv-phasec/{}/{}/", family.name(), shard_id)
}

/// Spend-ledger key (JSONL of LedgerRow).
pub fn ledger_key() -> String {
    "_bootstrap/jv-phasec/ledger.jsonl".to_string()
}

/// Per-family shard-plan key (JSON array of ShardPlan).
pub fn plan_key(family: Family) -> String {
    format!("_bootstrap/jv-phasec/{}/plan.json", family.name())
}

/// Family encoded in a planner shard id ("{family}-{seq:05}").
pub fn family_of_shard_id(shard_id: &str) -> Option<Family> {
    shard_id.split('-').next().and_then(Family::from_name)
}

/// Store key for a shard file. Planner ids resolve under
/// [`shard_prefix`]; ids without a family prefix (piece-B test
/// shards) fall back to `shards/{shard_id}/`.
pub fn shard_key(shard_id: &str, file: &str) -> String {
    match family_of_shard_id(shard_id) {
        Some(family) => format!("{}{}", shard_prefix(family, shard_id), file),
        None => format!("shards/{shard_id}/{file}"),
    }
}

pub fn manifest_key(shard_id: &str) -> String {
    shard_key(shard_id, "manifest.json")
}

// ---------------------------------------------------------------------------
// Records / chunks / stage rows
// ---------------------------------------------------------------------------

/// One merged extraction record: GROUP_DEFAULT sequential chunks
/// of one document (Appendix A; chunk ids c1..cN map positionally
/// to `chunk_ids`/`texts`/`ordinals`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Record {
    pub rid: String,
    pub family: Family,
    /// Owning shard (piece-B additive; empty in legacy rows).
    #[serde(default)]
    pub shard_id: String,
    pub doc_id: String,
    /// Source object URI (`s3://{bucket}/{key}`).
    #[serde(default)]
    pub source_uri: String,
    pub title: String,
    pub chunk_ids: Vec<String>,
    pub texts: Vec<String>,
    /// Parent-chunk ordinals, parallel to `chunk_ids`.
    #[serde(default)]
    pub ordinals: Vec<usize>,
}

/// One parent chunk of a document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChunkLite {
    pub chunk_id: String,
    pub ordinal: usize,
    pub text: String,
    /// Char offsets into the document text (production chunker).
    #[serde(default)]
    pub char_start: usize,
    #[serde(default)]
    pub char_end: usize,
    /// sha256 hex of `text` (freeze v2; empty in pre-freeze rows).
    #[serde(default)]
    pub content_hash: String,
    /// Character count of `text` (freeze v2; 0 in pre-freeze rows).
    #[serde(default)]
    pub char_count: usize,
    /// Some(reason) when the strip classifier excluded this chunk
    /// from LLM extraction. The chunk remains retrievable; strip
    /// only skips extraction (no e/r/kw, no #kw aux). Piece-B
    /// additive field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stripped_reason: Option<String>,
}

/// One child match-unit of a parent chunk (pipeline parent-child
/// chunking: id "{parent}#c{n}"). Piece-B additive type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChildLite {
    pub chunk_id: String,
    pub parent_id: String,
    pub text: String,
    /// sha256 hex of `text` (freeze v2; empty in pre-freeze rows).
    #[serde(default)]
    pub content_hash: String,
    /// Character count of `text` (freeze v2; 0 in pre-freeze rows).
    #[serde(default)]
    pub char_count: usize,
}

/// Everything the records stage knows about one document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChunkSet {
    pub doc_id: String,
    pub source_uri: String,
    pub title: String,
    /// Owning family (piece-B additive; derivable from the shard).
    #[serde(default = "default_family")]
    pub family: Family,
    pub chunks: Vec<ChunkLite>,
    /// True when the doc produced no extractable text (scanned
    /// PDF, parse failure, encrypted PDF): chunks is empty and
    /// the doc is queued for the OCR stage instead of extraction.
    pub ocr_needed: bool,
    /// Child match-units (piece-B additive).
    #[serde(default)]
    pub children: Vec<ChildLite>,
    /// Chunk ids excluded from extraction by the strip classifier
    /// (piece-B additive).
    #[serde(default)]
    pub stripped_ids: Vec<String>,
    /// Chunker identity that produced these chunks (freeze v2;
    /// empty in pre-freeze rows). See [`CHUNKER_VERSION`].
    #[serde(default)]
    pub chunker_version: String,
}

fn default_family() -> Family {
    Family::Trib
}

/// Extract-stage output row (executor -> apply). `text` is the
/// raw model output; parse.rs turns it into per-chunk items.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutputRow {
    pub record_id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// Extract-stage output row as written by the executor today.
/// Shape matches score_outputs.py's outputs.jsonl
/// ({record_id, text, error, input_tokens, output_tokens}) so the
/// gate scorer consumes Phase C outputs unchanged. Retained
/// alongside [`OutputRow`] (which adds `finish_reason`);
/// integration should unify on OutputRow.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExtractOutput {
    pub record_id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// vLLM finish reason ("stop" | "length" | ...). "length" marks
    /// truncation at max_tokens — apply treats it as salvage-only.
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// One OCR result row (ocr_texts.jsonl), produced by the executor's
/// OCR stage for a doc queued in ocr_queue.jsonl.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrTextRow {
    pub doc_id: String,
    pub text: String,
    #[serde(default)]
    pub pages: u64,
    #[serde(default)]
    pub engine: String,
}

impl From<&ExtractOutput> for OutputRow {
    fn from(o: &ExtractOutput) -> Self {
        OutputRow {
            record_id: o.record_id.clone(),
            text: o.text.clone(),
            error: o.error.clone(),
            input_tokens: o.input_tokens,
            output_tokens: o.output_tokens,
            finish_reason: None,
        }
    }
}

impl From<&OutputRow> for ExtractOutput {
    fn from(o: &OutputRow) -> Self {
        ExtractOutput {
            record_id: o.record_id.clone(),
            text: o.text.clone(),
            error: o.error.clone(),
            input_tokens: o.input_tokens,
            output_tokens: o.output_tokens,
            finish_reason: None,
        }
    }
}

/// Embed-stage output row (embeddings.jsonl / aux_embeddings.jsonl).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EmbeddingRow {
    pub id: String,
    pub embedding: Vec<f32>,
}

/// Embed-stage input row (texts.jsonl / aux_texts.jsonl).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TextRow {
    pub id: String,
    pub text: String,
}

/// A duplicate record: its texts hash-identical to the canonical
/// record's, so it is never executed; at apply time it inherits
/// the canonical record's extraction positionally. Piece-B type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DedupeRow {
    pub dup_rid: String,
    pub canonical_rid: String,
    pub doc_id: String,
    pub chunk_ids: Vec<String>,
}

/// A document queued for the OCR stage. Piece-B type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OcrQueueRow {
    pub doc_id: String,
    pub source_uri: String,
    pub reason: String,
}

/// One row of the failed ledger (failed.jsonl). Exactly one of
/// doc_id / record_id is set for record-level failures; doc-level
/// failures set doc_id (and record_id when a record caused them).
/// Piece-B type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FailedRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    pub stage: String,
    pub reason: String,
}

/// One row of documents.jsonl: the per-document metadata ledger
/// the records stage writes for EVERY doc in the shard (including
/// OCR-queued docs). This is the audit surface for chunk/embed-
/// first mode: file identity (size + full sha256), key-parsed case
/// metadata (nulls where the key does not carry it — never
/// invented), chunk counts under the frozen chunker, and the
/// stage statuses the OCR/embed/LLM fleets advance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DocumentRow {
    pub doc_id: String,
    pub bucket: String,
    pub s3_key: String,
    /// Byte length of the fetched object (actual bytes, not a
    /// listing estimate).
    pub file_size_bytes: u64,
    /// Full sha256 hex of the file bytes (doc_id is its 12-hex
    /// prefix form).
    pub content_hash: String,
    pub family: Family,
    pub tribunal: Option<String>,
    pub bench: Option<String>,
    pub case_no: Option<String>,
    pub appellant: Option<String>,
    pub respondent: Option<String>,
    /// ISO yyyy-mm-dd when the key carries a parseable date.
    pub order_date: Option<String>,
    /// PDF page count when parseable; null for non-PDF/unparseable.
    pub page_count: Option<u64>,
    /// Parent chunk count under the frozen chunker (0 for OCR docs
    /// until their OCR second pass lands).
    pub chunk_count: u64,
    pub children_count: u64,
    pub chunker_version: String,
    /// "native" | "ocr" | "none".
    pub text_source: String,
    /// Why native parsing failed for this doc (parser panic /
    /// parse error), when it did; null for native-text docs and
    /// plain no-text scans. Additive field: pre-existing rows
    /// deserialize with None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
    /// "not_needed" | "queued" | "done" | "failed".
    pub ocr_status: String,
    /// "pending" | "done".
    pub embed_status: String,
    /// "pending" | "done".
    pub llm_status: String,
    /// Pinned embedding contract (see EMBED_* consts).
    pub embed_model: String,
    pub embed_model_revision: String,
    pub embed_pooling: String,
    pub embed_max_length: usize,
    pub embed_dim: usize,
    /// RFC 3339 UTC build timestamp. The only timestamp in the
    /// records-stage outputs; excluded from identity compares.
    pub ingested_at: String,
}

/// Case metadata parsed from an S3 key (best-effort; every field
/// is None unless the key actually carries it).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeyMetadata {
    pub tribunal: Option<String>,
    pub bench: Option<String>,
    pub case_no: Option<String>,
    pub appellant: Option<String>,
    pub respondent: Option<String>,
    pub order_date: Option<String>,
}

fn clean_key_part(s: &str) -> Option<String> {
    let cleaned = s.replace('_', " ").split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Validate + normalize an ISO yyyy-mm-dd date at the start of `s`.
fn parse_iso_date(s: &str) -> Option<String> {
    let head: String = s.chars().take(10).collect();
    let b = head.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |a: usize, z: usize| head[a..z].parse::<u32>().ok();
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    if !(1900..=2100).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(head)
}

fn month_number(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "january" | "jan" => Some(1),
        "february" | "feb" => Some(2),
        "march" | "mar" => Some(3),
        "april" | "apr" => Some(4),
        "may" => Some(5),
        "june" | "jun" => Some(6),
        "july" | "jul" => Some(7),
        "august" | "aug" => Some(8),
        "september" | "sep" | "sept" => Some(9),
        "october" | "oct" => Some(10),
        "november" | "nov" => Some(11),
        "december" | "dec" => Some(12),
        _ => None,
    }
}

/// Split "A_vs_B" (case-insensitive `_vs_`) into cleaned parties.
fn split_parties(s: &str) -> (Option<String>, Option<String>) {
    let lower = s.to_ascii_lowercase();
    if let Some(pos) = lower.find("_vs_") {
        (clean_key_part(&s[..pos]), clean_key_part(&s[pos + 4..]))
    } else {
        (None, None)
    }
}

/// Parse case metadata from a corpus S3 key, per family key
/// conventions:
///
/// - Fleet naming rule: `<Tribunal>/<Bench>/<Year>/<CaseNo>__<Appellant>_vs_<Respondent>__<OrderDate>__<shortid>.<ext>`
///   (Tribunals; also renamed SC/HC keys where present).
/// - SC Kanoon name-first: `SC/<year>/<Appellant>_vs_<Respondent>_on_<d>_<Month>_<yyyy>.<ext>`.
/// - HC CNR keys: `<Court>/<year>/<CNR>.<ext>` — the CNR is the
///   case number; parties are not in the key.
/// - Acts keys are title/collection-named: tribunal/bench/case
///   stay null unless a `_vs_` party pair is literally present.
///
/// Anything not literally in the key stays None.
pub fn parse_key_metadata(family: Family, key: &str) -> KeyMetadata {
    let mut meta = KeyMetadata::default();
    let segments: Vec<&str> = key.split('/').filter(|s| !s.is_empty()).collect();
    let file = segments.last().copied().unwrap_or(key);
    let stem = match file.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) => stem,
        _ => file,
    };

    // Tribunal / bench from path segments (Acts: collections, not
    // tribunals — leave null).
    if family != Family::Acts && segments.len() >= 2 {
        meta.tribunal = clean_key_part(segments[0]);
        if family != Family::SC && segments.len() >= 3 {
            let seg1 = segments[1];
            let is_year = seg1.len() == 4 && seg1.chars().all(|c| c.is_ascii_digit());
            if !is_year {
                meta.bench = clean_key_part(seg1);
            }
        }
    }

    // Fleet "__" naming pattern.
    let parts: Vec<&str> = stem.split("__").collect();
    if parts.len() >= 3 {
        // Acts keys reuse the __ shape with a document slug in
        // the case-number slot and a title in the party slot:
        // the slug is not a case number, so leave it null there.
        if family != Family::Acts {
            meta.case_no = clean_key_part(parts[0]);
        }
        let (app, resp) = split_parties(parts[1]);
        meta.appellant = app;
        meta.respondent = resp;
        meta.order_date = parse_iso_date(parts[2]);
        return meta;
    }

    match family {
        Family::SC => {
            // SC key shapes in the bucket:
            //  a) Kanoon: <Appellant>_vs_<Respondent>_on_<d>_<Month>_<yyyy>
            //  b) SCR date-first: <yyyy-mm-dd>_<Appellant>_v_<Respondent>_<yyyy>_INSC_<n>
            //  c) SCR stem: <yyyy>_<vol>_<pages>_<yyyy>_<yyyy-mm-dd>_<yyyy>_INSC_0
            //  d) INSC: <yyyy-mm-dd>_<yyyy>_INSC_<n>__<shortid>
            // SCR-derived dates are year-precision padded to Jan 1
            // (every sampled SCR key carries <year>-01-01): a
            // Jan-1 token matching the key's year segment is a
            // placeholder, not an order date — report null.
            let year_seg = segments.get(1).copied().unwrap_or("");
            let real_date = |tok: &str| -> Option<String> {
                let d = parse_iso_date(tok)?;
                if d == format!("{year_seg}-01-01") {
                    None
                } else {
                    Some(d)
                }
            };
            let lower = stem.to_ascii_lowercase();
            if let Some(pos) = lower.rfind("_on_") {
                // (a) Kanoon.
                let (app, resp) = split_parties(&stem[..pos]);
                meta.appellant = app;
                meta.respondent = resp;
                let toks: Vec<&str> = stem[pos + 4..].split('_').collect();
                if toks.len() >= 3 {
                    if let (Ok(d), Some(m), Ok(y)) = (
                        toks[0].parse::<u32>(),
                        month_number(toks[1]),
                        toks[2].parse::<u32>(),
                    ) {
                        if (1..=31).contains(&d) && (1900..=2100).contains(&y) {
                            meta.order_date = Some(format!("{y:04}-{m:02}-{d:02}"));
                        }
                    }
                }
            } else {
                // (b)/(d): leading ISO date token, then parties.
                let mut rest = stem;
                if stem.len() > 11 && stem.as_bytes().get(10) == Some(&b'_') {
                    if let Some(d) = real_date(&stem[..10]) {
                        meta.order_date = Some(d);
                    }
                    if parse_iso_date(&stem[..10]).is_some() {
                        rest = &stem[11..];
                    }
                }
                // Strip trailing _<yyyy>_INSC_<n> citation.
                if let Some(pos) = rest.to_ascii_lowercase().rfind("_insc_") {
                    let tail = &rest[pos + 6..];
                    if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
                        // Also drop the _<yyyy> before _INSC_.
                        let before = &rest[..pos];
                        rest = match before.rfind('_') {
                            Some(u) if before[u + 1..].len() == 4
                                && before[u + 1..].chars().all(|c| c.is_ascii_digit()) =>
                            {
                                &before[..u]
                            }
                            _ => before,
                        };
                    }
                }
                // Parties split on _vs_ or SC-style _v_.
                let rest_lower = rest.to_ascii_lowercase();
                let split_at = rest_lower
                    .find("_vs_")
                    .map(|p| (p, 4))
                    .or_else(|| rest_lower.find("_v_").map(|p| (p, 3)));
                if let Some((pos, sep_len)) = split_at {
                    meta.appellant = clean_key_part(&rest[..pos]);
                    meta.respondent = clean_key_part(&rest[pos + sep_len..]);
                }
                // (c): embedded ISO token (SCR stem) as last resort.
                if meta.order_date.is_none() {
                    for tok in stem.split('_') {
                        if let Some(d) = real_date(tok) {
                            meta.order_date = Some(d);
                            break;
                        }
                    }
                }
            }
        }
        Family::HC => {
            // eCourts shape: <CNR>_<seq>_<yyyy-mm-dd> (CNR = 16
            // alphanumerics, 4 leading letters), or a bare CNR.
            let cnr_like = |t: &str| {
                t.len() == 16
                    && t.chars().take(4).all(|c| c.is_ascii_alphabetic())
                    && t.chars().all(|c| c.is_ascii_alphanumeric())
                    && t.chars().skip(4).any(|c| c.is_ascii_digit())
            };
            let tokens: Vec<&str> = stem.split('_').collect();
            if let Some(first) = tokens.first() {
                if cnr_like(first) {
                    meta.case_no = Some(first.to_ascii_uppercase());
                }
            }
            for tok in &tokens {
                if let Some(d) = parse_iso_date(tok) {
                    meta.order_date = Some(d);
                    break;
                }
            }
        }
        Family::Acts | Family::Trib => {
            let (app, resp) = split_parties(stem);
            meta.appellant = app;
            meta.respondent = resp;
        }
    }
    meta
}

/// One applied document (applied_docs.jsonl) — the idempotency
/// log. Piece-B type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppliedRow {
    pub doc_id: String,
    /// "stored" | "skipped" (server already had it).
    pub status: String,
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// One unit of shard scope: either a listing prefix or one exact
/// object key, with queue-measured size estimates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Scope {
    /// Source bucket (piece-B additive; planner sets it from the
    /// queue's bucket).
    #[serde(default)]
    pub bucket: String,
    pub prefix: String,
    /// True when `prefix` is one exact object key (per-file queue
    /// entry), not a listing prefix.
    #[serde(default)]
    pub exact_key: bool,
    #[serde(default)]
    pub est_docs: u64,
    #[serde(default)]
    pub est_bytes: u64,
    /// Estimated records exceed the shard target: the scope gets
    /// its own shard and the records stage splits it by listing.
    #[serde(default)]
    pub needs_split: bool,
}

/// One planned shard: a set of scopes sized to the target record
/// count, with projected cost at the planning price.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShardPlan {
    pub shard_id: String,
    pub family: Family,
    pub bucket: String,
    pub scopes: Vec<Scope>,
    pub est_docs: u64,
    /// Pre-filter corpus chunks (est_docs x chunks/doc).
    pub est_chunks: f64,
    /// Post-filter merged records (see [`est_records`]).
    pub est_records: f64,
    pub projected_cost_usd: f64,
}

// ---------------------------------------------------------------------------
// Manifests + reconciliation + ledger
// ---------------------------------------------------------------------------

/// State of one pipeline stage within a shard manifest.
/// `state` is "pending" | "running" | "done" | "failed".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StageState {
    pub state: String,
    #[serde(default)]
    pub counts: serde_json::Value,
    // Fleet workers (Python) may write null here (e.g. claim
    // resets); tolerate null as empty instead of failing the
    // whole manifest parse (SC apply, 2026-12-04).
    #[serde(default, deserialize_with = "null_as_empty_string")]
    pub updated_at: String,
    #[serde(default)]
    pub note: Option<String>,
}

fn null_as_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

impl StageState {
    pub fn pending() -> Self {
        Self {
            state: "pending".to_string(),
            counts: serde_json::json!({}),
            updated_at: now_rfc3339(),
            note: None,
        }
    }
}

/// Per-shard manifest: planned scope, stage states, reconciled
/// counts, projected vs actual cost. Stage order for resume:
/// records -> extract -> embed -> apply -> reconcile
/// (see manifest::STAGES; piece B additionally tracks an
/// auxiliary "fallback" stage inside apply).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ShardManifest {
    pub shard_id: String,
    pub family: Family,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub scopes: Vec<Scope>,
    /// Primary scope (piece-B compat: `scopes[0]` when planned;
    /// the records stage expands every entry of `scopes`, falling
    /// back to this when `scopes` is empty).
    #[serde(default)]
    pub scope: Scope,
    #[serde(default)]
    pub est_docs: u64,
    #[serde(default)]
    pub est_records: f64,
    #[serde(default)]
    pub projected_cost_usd: f64,
    #[serde(default)]
    pub stages: BTreeMap<String, StageState>,
    /// Flat stage counters (piece-B additive; mark_done mirrors
    /// numeric stage counts here for reconciliation cross-checks).
    #[serde(default)]
    pub counts: BTreeMap<String, u64>,
    /// Cumulative ledger cost for this shard (USD), maintained by
    /// the executor/ledger piece; reconciliation reads it.
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub prompt_version: String,
    /// Freeze pins (chunk/embed-first mode): chunker identity +
    /// freeze git hash + pinned embedding configuration. Set by
    /// [`ShardManifest::apply_freeze_pins`]; empty/0 in pre-freeze
    /// manifests, which the records stage treats as stale-format.
    #[serde(default)]
    pub chunker_version: String,
    #[serde(default)]
    pub chunker_git_hash: String,
    #[serde(default)]
    pub records_schema_version: u32,
    /// Chunks per merged record the records stage grouped with
    /// (rebuild-records replays grouping from stored chunks, so
    /// the group must be recoverable from the manifest).
    #[serde(default = "default_group")]
    pub record_group: usize,
    #[serde(default)]
    pub embed_model: String,
    #[serde(default)]
    pub embed_model_revision: String,
    #[serde(default)]
    pub embed_pooling: String,
    #[serde(default)]
    pub embed_max_length: usize,
    #[serde(default)]
    pub embed_dim: usize,
    #[serde(default)]
    pub reconciliation: Option<Reconciliation>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl ShardManifest {
    /// Single-scope constructor (piece-B compat). The planner
    /// path uses manifest::new_manifest(&ShardPlan) instead.
    pub fn new(shard_id: &str, family: &str, scope: Scope) -> Self {
        let now = now_rfc3339();
        Self {
            shard_id: shard_id.to_string(),
            family: Family::from_name(family).unwrap_or(Family::Trib),
            bucket: scope.bucket.clone(),
            scopes: vec![scope.clone()],
            scope,
            est_docs: 0,
            est_records: 0.0,
            projected_cost_usd: 0.0,
            stages: BTreeMap::new(),
            counts: BTreeMap::new(),
            cost_usd: 0.0,
            model: String::new(),
            prompt_version: String::new(),
            chunker_version: String::new(),
            chunker_git_hash: String::new(),
            records_schema_version: 0,
            record_group: GROUP_DEFAULT,
            embed_model: String::new(),
            embed_model_revision: String::new(),
            embed_pooling: String::new(),
            embed_max_length: 0,
            embed_dim: 0,
            reconciliation: None,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    /// Stamp the freeze pins (chunker identity + embed contract)
    /// onto the manifest. Called when a manifest is created and
    /// whenever the records stage (re)builds.
    pub fn apply_freeze_pins(&mut self) {
        self.chunker_version = CHUNKER_VERSION.to_string();
        self.chunker_git_hash = CHUNKER_FREEZE_GIT.to_string();
        self.records_schema_version = RECORDS_SCHEMA_VERSION;
        self.embed_model = EMBED_MODEL.to_string();
        self.embed_model_revision = EMBED_MODEL_REVISION.to_string();
        self.embed_pooling = EMBED_POOLING.to_string();
        self.embed_max_length = EMBED_MAX_LENGTH;
        self.embed_dim = EMBED_DIM;
    }

    pub fn stage_done(&self, stage: &str) -> bool {
        self.stages.get(stage).map(|s| s.state == "done").unwrap_or(false)
    }

    /// Set a stage's state string, preserving any counts/note
    /// already recorded for it.
    pub fn set_stage(&mut self, stage: &str, status: &str) {
        let now = now_rfc3339();
        let entry = self.stages.entry(stage.to_string()).or_insert_with(|| StageState {
            state: status.to_string(),
            counts: serde_json::json!({}),
            updated_at: now.clone(),
            note: None,
        });
        entry.state = status.to_string();
        entry.updated_at = now.clone();
        self.updated_at = now;
    }

    pub fn set_count(&mut self, key: &str, value: u64) {
        self.counts.insert(key.to_string(), value);
    }

    pub fn count(&self, key: &str) -> u64 {
        self.counts.get(key).copied().unwrap_or(0)
    }
}

/// Reconciled per-shard accounting (plan §9: records in =
/// records out + fallbacks; docs in = stored + failed +
/// OCR-pending). Written into the manifest by the reconcile
/// stage; `reconcile::Reconciliation` is the recomputed report
/// shape and converts into this one (manifest::contracts_reconciliation).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Reconciliation {
    pub records_built: u64,
    pub records_executed: u64,
    pub dup_copies: u64,
    pub stored: u64,
    pub fallback_resolved: u64,
    pub failed: u64,
    pub docs_in: u64,
    pub docs_stored: u64,
    pub docs_failed: u64,
    pub docs_ocr_pending: u64,
    pub cost_actual_usd: f64,
}

fn default_ledger_mode() -> String {
    "extract".to_string()
}

/// One spend-ledger row (JSONL at [`ledger_key`]). Spend is
/// instance-hours x realized Spot price per shard event; the
/// guard sums rows with cost_usd > 0 except event "projection".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LedgerRow {
    pub ts: String,
    /// Family name (Family::name()).
    pub family: String,
    pub shard_id: String,
    /// e.g. "shard_complete" | "embed_complete" | "projection".
    pub event: String,
    /// Executor mode that produced the spend: "extract" (inference
    /// cap), "embed" / "ocr" (all-in cap lines only). Missing =
    /// "extract" for rows written before mode tracking.
    #[serde(default = "default_ledger_mode")]
    pub mode: String,
    #[serde(default)]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub itype: Option<String>,
    #[serde(default)]
    pub az: Option<String>,
    #[serde(default)]
    pub hours: f64,
    /// Realized Spot price, USD/hour.
    #[serde(default)]
    pub price: f64,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub records_done: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_facts_match_plan() {
        assert_eq!(Family::all(), [Family::SC, Family::Acts, Family::Trib, Family::HC]);
        assert_eq!(Family::SC.bucket(), "supreme-court-order-lex");
        assert_eq!(Family::Acts.bucket(), "lexagent-acts");
        assert_eq!(Family::Trib.bucket(), "indian-tribunal-judgments-lex-149");
        assert_eq!(Family::HC.bucket(), "indian-high-court-judgments-lex-149");
        assert_eq!(Family::SC.envelope_usd(), 99.0);
        assert_eq!(Family::Acts.envelope_usd(), 405.0);
        assert_eq!(Family::Trib.envelope_usd(), 1989.0);
        assert_eq!(Family::HC.envelope_usd(), 6507.0);
        assert_eq!(Family::HC.corpus_chunks(), 124_117_990.0);
        assert_eq!(Family::from_name("Tribunals"), Some(Family::Trib));
        assert_eq!(Family::from_name("hc"), Some(Family::HC));
        assert_eq!(Family::from_name("nope"), None);
    }

    #[test]
    fn price_ceilings_match_plan() {
        assert_eq!(price_ceiling("g5.12xlarge"), Some(2.50));
        assert_eq!(price_ceiling("g6e.12xlarge"), Some(5.00));
        assert_eq!(price_ceiling("g6e.24xlarge"), Some(7.00));
        assert_eq!(price_ceiling("g5.24xlarge"), Some(4.00));
        assert_eq!(price_ceiling("p5.48xlarge"), Some(22.00));
        assert_eq!(price_ceiling("t3.micro"), None);
    }

    #[test]
    fn bedrock_route_caps_envelopes_and_token_pricing() {
        assert_eq!(Route::Bedrock.inference_cap_usd(), 12600.0);
        assert_eq!(Route::Bedrock.all_in_cap_usd(), 14400.0);
        assert_eq!(Family::SC.envelope_for(Route::Bedrock), 139.0);
        assert_eq!(Family::Acts.envelope_for(Route::Bedrock), 567.0);
        assert_eq!(Family::Trib.envelope_for(Route::Bedrock), 2785.0);
        assert_eq!(Family::HC.envelope_for(Route::Bedrock), 9110.0);
        // G8 means: 1893.7 in / 994.7 out -> $0.0004404/record.
        let gm = GateMeasurements {
            input_tokens_mean: 1893.7,
            output_tokens_mean: 994.7,
            output_tokens_p95: 1637.0,
            source: "g8".into(),
            measured_at: "2026-12-02".into(),
            group: 5,
            trimmed: false,
        };
        let per = gm.usd_per_record_bedrock();
        assert!((per - 0.0004404).abs() < 1e-6, "per {per}");
        // Group scaling: g3 corpus records = g5 records x 5/3.
        let g5 = corpus_est_records_group(Family::HC, 5);
        let g3 = corpus_est_records_group(Family::HC, 3);
        assert!((g3 / g5 - 5.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn est_records_matches_measured_totals() {
        // Plan §3 measured: HC 24.45M / Trib 7.47M / Acts 1.53M /
        // SC 0.38M = 33.83M records.
        let hc = corpus_est_records(Family::HC);
        assert!((hc - 24.45e6).abs() / 24.45e6 < 0.02, "HC {hc}");
        let trib = corpus_est_records(Family::Trib);
        assert!((trib - 7.47e6).abs() / 7.47e6 < 0.02, "Trib {trib}");
        let acts = corpus_est_records(Family::Acts);
        assert!((acts - 1.53e6).abs() / 1.53e6 < 0.02, "Acts {acts}");
        let sc = corpus_est_records(Family::SC);
        assert!((sc - 0.38e6).abs() / 0.38e6 < 0.02, "SC {sc}");
        let total: f64 = Family::all().iter().map(|f| corpus_est_records(*f)).sum();
        assert!((total - 33.83e6).abs() / 33.83e6 < 0.01, "total {total}");
    }

    #[test]
    fn placeholder_cost_model_matches_plan_table() {
        let gm = GateMeasurements::placeholder();
        assert!(gm.is_placeholder());
        assert_eq!(gm.source, "plan-placeholder-2026-12-02");
        // Plan §3: Spot at 700 out-tokens ~ $6,290 (token model at
        // $4.25/h); at 1,250 ~ $9,410.
        let total: f64 = Family::all().iter().map(|f| corpus_est_records(*f)).sum();
        let at700 = total * gm.usd_per_record(4.25);
        assert!((6000.0..6500.0).contains(&at700), "at700 {at700}");
        let mut gm1250 = gm.clone();
        gm1250.output_tokens_mean = 1250.0;
        let at1250 = total * gm1250.usd_per_record(4.25);
        assert!((9000.0..9800.0).contains(&at1250), "at1250 {at1250}");
    }

    #[test]
    fn store_keys_follow_layout() {
        assert_eq!(shard_prefix(Family::SC, "SC-00001"), "_bootstrap/jv-phasec/SC/SC-00001/");
        assert_eq!(ledger_key(), "_bootstrap/jv-phasec/ledger.jsonl");
        assert_eq!(plan_key(Family::HC), "_bootstrap/jv-phasec/HC/plan.json");
        assert_eq!(
            manifest_key("Trib-00042"),
            "_bootstrap/jv-phasec/Trib/Trib-00042/manifest.json"
        );
        assert_eq!(shard_key("hc-shard-00001", "records.jsonl"), "_bootstrap/jv-phasec/HC/hc-shard-00001/records.jsonl");
        // Non-family ids fall back to the legacy prefix.
        assert_eq!(shard_key("test-1", "x.jsonl"), "shards/test-1/x.jsonl");
        assert_eq!(family_of_shard_id("Acts-00123"), Some(Family::Acts));
    }

    #[test]
    fn manifest_serde_round_trip_and_stage_helpers() {
        let mut m = ShardManifest::new(
            "SC-00001",
            "SC",
            Scope { bucket: "b".into(), prefix: "SC/".into(), ..Default::default() },
        );
        m.set_stage("records", "done");
        m.set_count("records_built", 42);
        assert!(m.stage_done("records"));
        assert!(!m.stage_done("extract"));
        assert_eq!(m.count("records_built"), 42);
        let json = serde_json::to_string(&m).unwrap();
        let back: ShardManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(m, back);
        assert_eq!(back.family, Family::SC);
    }

    #[test]
    fn record_serde_round_trip() {
        let r = Record {
            rid: "p-SC-00001-000000-0".into(),
            family: Family::SC,
            shard_id: "SC-00001".into(),
            doc_id: "doc-1".into(),
            source_uri: "s3://supreme-court-order-lex/SC/2024/x.pdf".into(),
            title: "x".into(),
            chunk_ids: vec!["doc-1#0".into()],
            texts: vec!["text".into()],
            ordinals: vec![0],
        };
        let back: Record = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn fnv_is_deterministic() {
        assert_eq!(fnv("phasec"), fnv("phasec"));
        assert_ne!(fnv("phasec"), fnv("phaseb"));
    }

    #[test]
    fn freeze_pins_and_version_tagging() {
        assert_eq!(CHUNKER_VERSION, "chunker-v1-1200x200");
        assert_eq!(FROZEN_CHUNK_SIZE, 1200);
        assert_eq!(FROZEN_CHUNK_OVERLAP, 200);
        assert_eq!(FROZEN_CHILD_TARGET_CHARS, 220);
        assert_eq!(chunker_version_for(1200, 200, 220), CHUNKER_VERSION);
        assert_eq!(chunker_version_for(300, 50, 220), "unfrozen-300x50-child220");
        assert_eq!(chunker_version_for(1200, 200, 100), "unfrozen-1200x200-child100");
        // sha256("hello") full hex.
        assert_eq!(
            chunk_content_hash("hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(EMBED_MODEL, "BAAI/bge-m3");
        assert_eq!(EMBED_MODEL_REVISION, "5617a9f61b028005a4858fdac845db406aefb181");
        assert_eq!(EMBED_POOLING, "cls");
        assert_eq!(EMBED_MAX_LENGTH, 1024);
        assert_eq!(EMBED_DIM, 1024);
    }

    #[test]
    fn manifest_freeze_pins_round_trip_and_old_rows_parse() {
        let mut m = ShardManifest::new(
            "SC-00001",
            "SC",
            Scope { bucket: "b".into(), prefix: "SC/".into(), ..Default::default() },
        );
        m.apply_freeze_pins();
        assert_eq!(m.chunker_version, CHUNKER_VERSION);
        assert_eq!(m.chunker_git_hash, CHUNKER_FREEZE_GIT);
        assert_eq!(m.records_schema_version, RECORDS_SCHEMA_VERSION);
        assert_eq!(m.embed_model, EMBED_MODEL);
        assert_eq!(m.embed_dim, 1024);
        let back: ShardManifest = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(m, back);
        // Pre-freeze manifest JSON (no pin fields) still parses.
        let old = r#"{"shard_id":"SC-00001","family":"SC"}"#;
        let old: ShardManifest = serde_json::from_str(old).unwrap();
        assert_eq!(old.records_schema_version, 0);
        assert_eq!(old.record_group, GROUP_DEFAULT);
        // Pre-freeze chunk rows still parse with empty hash tags.
        let chunk: ChunkLite =
            serde_json::from_str(r#"{"chunk_id":"doc-1#0","ordinal":0,"text":"abc"}"#).unwrap();
        assert_eq!(chunk.content_hash, "");
        assert_eq!(chunk.char_count, 0);
        let cs: ChunkSet = serde_json::from_str(
            r#"{"doc_id":"doc-1","source_uri":"s3://b/k","title":"t","chunks":[],"ocr_needed":false}"#,
        )
        .unwrap();
        assert_eq!(cs.chunker_version, "");
    }

    #[test]
    fn key_metadata_fleet_naming_rule() {
        let m = parse_key_metadata(
            Family::Trib,
            "CESTAT/Delhi/2024/ST_123_2024__Acme_Ltd_vs_Commissioner_of_Customs__2024-03-14__a1b2c3.pdf",
        );
        assert_eq!(m.tribunal.as_deref(), Some("CESTAT"));
        assert_eq!(m.bench.as_deref(), Some("Delhi"));
        assert_eq!(m.case_no.as_deref(), Some("ST 123 2024"));
        assert_eq!(m.appellant.as_deref(), Some("Acme Ltd"));
        assert_eq!(m.respondent.as_deref(), Some("Commissioner of Customs"));
        assert_eq!(m.order_date.as_deref(), Some("2024-03-14"));
        // Year as second segment -> no bench.
        let m2 = parse_key_metadata(
            Family::Trib,
            "ITAT/2023/ITA_9_2023__X_vs_Y__2023-01-02__zz.pdf",
        );
        assert_eq!(m2.tribunal.as_deref(), Some("ITAT"));
        assert_eq!(m2.bench, None);
        // Bad date stays null; parties still parse.
        let m3 = parse_key_metadata(
            Family::Trib,
            "NGT/Pune/2024/OA_1_2024__A_vs_B__2024-13-40__zz.pdf",
        );
        assert_eq!(m3.order_date, None);
        assert_eq!(m3.appellant.as_deref(), Some("A"));
    }

    #[test]
    fn key_metadata_sc_kanoon_and_stem() {
        let m = parse_key_metadata(
            Family::SC,
            "SC/1973/Kesavananda_Bharati_vs_State_Of_Kerala_on_24_April_1973.PDF",
        );
        assert_eq!(m.tribunal.as_deref(), Some("SC"));
        assert_eq!(m.bench, None);
        assert_eq!(m.case_no, None);
        assert_eq!(m.appellant.as_deref(), Some("Kesavananda Bharati"));
        assert_eq!(m.respondent.as_deref(), Some("State Of Kerala"));
        assert_eq!(m.order_date.as_deref(), Some("1973-04-24"));
        // Stem-form key: nothing invented.
        let s = parse_key_metadata(Family::SC, "SC/2024/12345678.pdf");
        assert_eq!(s.appellant, None);
        assert_eq!(s.respondent, None);
        assert_eq!(s.order_date, None);
        assert_eq!(s.case_no, None);
    }

    #[test]
    fn key_metadata_sc_scr_and_insc_shapes() {
        // SCR date-first with _v_ parties; Jan-1 = year-precision
        // placeholder -> order_date null, parties still parse.
        let m = parse_key_metadata(
            Family::SC,
            "SC/1950/1950-01-01_SHETH_MANEKLAL_MANSUKHBHAI_v_MESSRS._HORMUSJI_JAMSHEDJI_GINWALLA_1950_INSC_0.pdf",
        );
        assert_eq!(m.order_date, None);
        assert_eq!(m.appellant.as_deref(), Some("SHETH MANEKLAL MANSUKHBHAI"));
        assert_eq!(
            m.respondent.as_deref(),
            Some("MESSRS. HORMUSJI JAMSHEDJI GINWALLA")
        );
        // SCR stem: no parties, placeholder date -> all null.
        let s = parse_key_metadata(
            Family::SC,
            "SC/2024/2024_10_108_125_2024_2024-01-01_2024_INSC_0.pdf",
        );
        assert_eq!(s.appellant, None);
        assert_eq!(s.order_date, None);
        assert_eq!(s.case_no, None);
        // INSC with a real date.
        let i = parse_key_metadata(Family::SC, "SC/2026/2026-10-07_2026_INSC_1092__a23ec95c.pdf");
        assert_eq!(i.order_date.as_deref(), Some("2026-10-07"));
        assert_eq!(i.appellant, None);
        assert_eq!(i.case_no, None);
        // Fleet __ rename inside SC bucket: real date + parties.
        let f = parse_key_metadata(
            Family::SC,
            "SC/2005/2005_1_1100_1111__GOVINDARAJU_vs_MARIAMMAN__2005-02-04__cd1c4b24.pdf",
        );
        assert_eq!(f.order_date.as_deref(), Some("2005-02-04"));
        assert_eq!(f.appellant.as_deref(), Some("GOVINDARAJU"));
        assert_eq!(f.respondent.as_deref(), Some("MARIAMMAN"));
        assert_eq!(f.case_no.as_deref(), Some("2005 1 1100 1111"));
    }

    #[test]
    fn key_metadata_hc_cnr_and_acts() {
        let m = parse_key_metadata(Family::HC, "Delhi/2024/DLHC010012342024.pdf");
        assert_eq!(m.tribunal.as_deref(), Some("Delhi"));
        assert_eq!(m.bench, None);
        assert_eq!(m.case_no.as_deref(), Some("DLHC010012342024"));
        assert_eq!(m.appellant, None);
        // eCourts shape <CNR>_<seq>_<date> (bucket-real example).
        let e = parse_key_metadata(Family::HC, "Delhi/1960/DLHC010093211996_1_2023-07-04.pdf");
        assert_eq!(e.case_no.as_deref(), Some("DLHC010093211996"));
        assert_eq!(e.order_date.as_deref(), Some("2023-07-04"));
        // Non-CNR HC filename: no case number invented.
        let m2 = parse_key_metadata(Family::HC, "Delhi/2024/order-sheet-7.pdf");
        assert_eq!(m2.case_no, None);
        // Acts: collection segments are not tribunals.
        let a = parse_key_metadata(Family::Acts, "AYUSH/Document/Some_Act_2020.pdf");
        assert_eq!(a.tribunal, None);
        assert_eq!(a.bench, None);
        assert_eq!(a.case_no, None);
        assert_eq!(a.appellant, None);
        // Acts __ shape: slug is not a case number; date parses.
        let a2 = parse_key_metadata(
            Family::Acts,
            "AYUSH/Document/2026/order_dated_04.11.2026__Notification_regarding_appointment_of_Director_NEIAH__2026-11-04__2cbc5fb9.pdf",
        );
        assert_eq!(a2.case_no, None);
        assert_eq!(a2.order_date.as_deref(), Some("2026-11-04"));
        assert_eq!(a2.appellant, None);
    }
}
