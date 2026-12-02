//! Phase B validation gates for the approved Batch plan
//! (~/workspace/your_files/batch-inference-10k-plan.md), revised
//! design (JISHAN, 2026-12-02): 100% gpt-oss-120b, ONE merged
//! record per 5 sequential chunks, per-chunk attribution via an
//! `items` array, #kw preserved, boilerplate strip + regex
//! pre-filter. The system prompt below is used VERBATIM as the
//! production candidate.
//!
//! Subcommands:
//!   probe    — pilot corpus shape (families, row composition).
//!   submit   — build 5-chunk records, submit three Batch jobs
//!              (G1 low 500 records; G6 SC medium 125; G5 q-variant
//!              100), persist state.
//!   collect  — poll; when terminal, download outputs and run all
//!              gate analyses (G1 F1, G2 completeness, G3 tokens +
//!              cost projection, G4 strip precision + boilerplate
//!              share, G5 #q ablation, G6 SC effort, dedupe rate),
//!              writing report.json + samples.json to S3.
//!              Exits 3 while jobs run.
//!
//! All Batch traffic goes through the production driver
//! (legal_rag_rag::bedrock_batch). No on-demand API calls.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use legal_rag_common::{Config, Error, Result};
use legal_rag_ingest::s3::S3Source;
use legal_rag_rag::bedrock::ReasoningEffort;
use legal_rag_rag::bedrock_batch::{
    build_input_jsonl, pad_to_minimum, parse_output_jsonl, BatchClient, BatchJobKind, BatchLlmJob,
    BatchOutput, PAD_RECORD_PREFIX,
};
use legal_rag_rag::embeddings::{Embeddings, OpenAiEmbeddings};
use serde::{Deserialize, Serialize};

const RECORDS_PER_FAMILY: usize = 125; // 500 records / 2,500 chunks
const Q_VARIANT_PER_FAMILY: usize = 25;
const CHUNKS_PER_RECORD: usize = 5;
const MAX_TOKENS: u32 = 4096;
const PRICE_IN: f64 = 0.0773;
const PRICE_OUT: f64 = 0.3090;
const REPORT_BUCKET: &str = "indian-tribunal-judgments-lex-149";
/// Corpus chunks by family (pilot-measured chunks/doc × corpus docs).
const CORPUS_CHUNKS: [(&str, f64); 4] = [
    ("SC", 1_921_832.0),
    ("Acts", 7_750_751.0),
    ("Trib", 38_693_279.0),
    ("HC", 124_117_990.0),
];

/// Production candidate system prompt — VERBATIM per JISHAN's design.
const MERGED_SYSTEM: &str = "You are an expert Indian legal knowledge-graph and search-augmentation extractor.\nYou will receive up to 5 sequential chunks (`c1` to `c5`) from a single legal document.\n\nTASK:\nFor EACH chunk independently, extract:\n1. `e`: Legal entities (Parties, Judges, Courts, Statutes, Sections, Articles, Precedents, Legal Doctrines).\n2. `r`: Directed legal relationships `[subject, predicate, object]` grounded strictly in that chunk (e.g., `CITES`, `OVERRULES`, `INTERPRETS`, `APPLIES_SECTION`, `HELD_AGAINST`, `AMENDS`).\n3. `kw`: 5–8 high-signal search keywords/phrases (`#kw`) capturing legal issues, statutory provisions, and ratio decidendi for hybrid retrieval.\n\nSTRICT RULES:\n- Use surrounding chunks (`c1`–`c5`) ONLY to resolve pronouns/abbreviations (e.g., \"the Appellant\", \"the said Act\"), but attribute every entity, relation, and `#kw` strictly to the `id` where it appears.\n- Return ONLY valid JSON matching the exact schema below. No markdown, no explanations.\n- Omit empty arrays (`e`, `r`, `kw`) if a chunk has no substantive legal content.\n- Keep reasoning brief and direct; do not restate chunk text in reasoning.\n\nOUTPUT JSON SCHEMA:\n{\"items\":[{\"id\":\"c1\",\"e\":[[\"Name\",\"TYPE\"]],\"r\":[[\"Subj\",\"PRED\",\"Obj\"]],\"kw\":[\"term1\",\"term2\"]}]}";

/// G5 follow-up arm: same prompt plus a `q` field (2–3 questions per
/// chunk) to price restoring #q rows. Only the TASK/SCHEMA lines
/// change; everything else is identical.
const MERGED_SYSTEM_Q: &str = "You are an expert Indian legal knowledge-graph and search-augmentation extractor.\nYou will receive up to 5 sequential chunks (`c1` to `c5`) from a single legal document.\n\nTASK:\nFor EACH chunk independently, extract:\n1. `e`: Legal entities (Parties, Judges, Courts, Statutes, Sections, Articles, Precedents, Legal Doctrines).\n2. `r`: Directed legal relationships `[subject, predicate, object]` grounded strictly in that chunk (e.g., `CITES`, `OVERRULES`, `INTERPRETS`, `APPLIES_SECTION`, `HELD_AGAINST`, `AMENDS`).\n3. `kw`: 5–8 high-signal search keywords/phrases (`#kw`) capturing legal issues, statutory provisions, and ratio decidendi for hybrid retrieval.\n4. `q`: 2–3 natural questions the chunk answers, phrased the way a lawyer or litigant would ask.\n\nSTRICT RULES:\n- Use surrounding chunks (`c1`–`c5`) ONLY to resolve pronouns/abbreviations (e.g., \"the Appellant\", \"the said Act\"), but attribute every entity, relation, `#kw`, and `q` strictly to the `id` where it appears.\n- Return ONLY valid JSON matching the exact schema below. No markdown, no explanations.\n- Omit empty arrays (`e`, `r`, `kw`, `q`) if a chunk has no substantive legal content.\n- Keep reasoning brief and direct; do not restate chunk text in reasoning.\n\nOUTPUT JSON SCHEMA:\n{\"items\":[{\"id\":\"c1\",\"e\":[[\"Name\",\"TYPE\"]],\"r\":[[\"Subj\",\"PRED\",\"Obj\"]],\"kw\":[\"term1\",\"term2\"],\"q\":[\"question1\",\"question2\"]}]}";

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Other(anyhow::anyhow!(msg.into())))
}

// ---------------------------------------------------------------------------
// Data model (pilot PG documents + SereneDB rows)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Doc {
    id: String,
    title: String,
    family: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowKind {
    Parent,
    Child,
    Question,
    Keywords,
    Hyper,
    Other,
}

#[derive(Debug, Clone)]
struct Row {
    id: String,
    doc_id: String,
    ordinal: i64,
    text: String,
    parent_id: Option<String>,
    aug_keywords: Option<String>,
    kind: RowKind,
}

impl Row {
    fn canonical(&self) -> String {
        match self.kind {
            RowKind::Child | RowKind::Question | RowKind::Keywords => {
                self.parent_id.clone().unwrap_or_else(|| strip_aux_suffix(&self.id))
            }
            _ => self.id.clone(),
        }
    }
}

fn strip_aux_suffix(id: &str) -> String {
    if let Some(p) = id.strip_suffix("#kw") {
        return p.to_string();
    }
    if let Some(pos) = id.rfind('#') {
        let tail = &id[pos + 1..];
        if (tail.starts_with('c') || tail.starts_with('q'))
            && tail.len() > 1
            && tail[1..].chars().all(|c| c.is_ascii_digit())
        {
            return id[..pos].to_string();
        }
    }
    id.to_string()
}

fn row_kind(id: &str, pc: &str) -> RowKind {
    match pc {
        "child" => RowKind::Child,
        "hyper" => RowKind::Hyper,
        "aug" => {
            if id.ends_with("#kw") {
                RowKind::Keywords
            } else {
                RowKind::Question
            }
        }
        "parent" | "" => RowKind::Parent,
        _ => RowKind::Other,
    }
}

fn family_of(source_uri: &str) -> Option<&'static str> {
    if source_uri.contains("supreme-court-order-lex") {
        Some("SC")
    } else if source_uri.contains("indian-high-court-judgments") {
        Some("HC")
    } else if source_uri.contains("indian-tribunal-judgments") {
        Some("Trib")
    } else if source_uri.contains("lexagent-acts") {
        Some("Acts")
    } else {
        None
    }
}

struct Corpus {
    docs: HashMap<String, Doc>,
    rows: Vec<Row>,
    parents_by_doc: HashMap<String, Vec<usize>>,
}

async fn connect_pg(url: &str) -> Result<tokio_postgres::Client> {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("pg connect: {e}")))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

fn env_req(name: &str) -> Result<String> {
    std::env::var(name)
        .map_err(|_| Error::Other(anyhow::anyhow!("{name} not set (runner sources prod env)")))
}

async fn load_corpus() -> Result<Corpus> {
    let pg = connect_pg(&env_req("DATABASE_URL")?).await?;
    let doc_rows = pg
        .query("SELECT id, title, source_uri FROM documents", &[])
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("documents query: {e}")))?;
    let mut docs: HashMap<String, Doc> = HashMap::new();
    for r in doc_rows {
        let id: String = r.get(0);
        let title: String = r.try_get(1).unwrap_or_default();
        let uri: String = r.try_get(2).unwrap_or_default();
        if let Some(fam) = family_of(&uri) {
            docs.insert(id.clone(), Doc { id, title, family: fam.to_string() });
        }
    }
    let serene = connect_pg(&env_req("SERENEDB_URL")?).await?;
    let srows = serene
        .query("SELECT chunk_id, doc_id, ordinal, text, metadata FROM legal_chunks", &[])
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("serenedb query: {e}")))?;
    let mut rows: Vec<Row> = Vec::with_capacity(srows.len());
    for r in srows {
        let id: String = r.get(0);
        let doc_id: String = r.try_get(1).unwrap_or_default();
        if !docs.contains_key(&doc_id) {
            continue;
        }
        let meta_s: String = r.try_get(4).unwrap_or_default();
        let meta: HashMap<String, String> = serde_json::from_str(&meta_s).unwrap_or_default();
        let pc = meta.get("pc").cloned().unwrap_or_default();
        let kind = row_kind(&id, &pc);
        rows.push(Row {
            parent_id: meta.get("parent_id").cloned(),
            aug_keywords: meta.get("aug_keywords").cloned(),
            id,
            doc_id,
            ordinal: r.try_get(2).unwrap_or(0),
            text: r.try_get(3).unwrap_or_default(),
            kind,
        });
    }
    let mut parents_by_doc: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        if row.kind == RowKind::Parent {
            parents_by_doc.entry(row.doc_id.clone()).or_default().push(i);
        }
    }
    for v in parents_by_doc.values_mut() {
        v.sort_by_key(|&i| rows[i].ordinal);
    }
    Ok(Corpus { docs, rows, parents_by_doc })
}

// ---------------------------------------------------------------------------
// Records: 5 sequential pilot chunks (parent rows) from one doc
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    rid: String,
    family: String,
    doc_id: String,
    title: String,
    chunk_ids: Vec<String>,
    texts: Vec<String>,
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn all_records(corpus: &Corpus) -> Vec<Record> {
    all_records_grouped(corpus, CHUNKS_PER_RECORD)
}

fn all_records_grouped(corpus: &Corpus, group: usize) -> Vec<Record> {
    let mut out = Vec::new();
    let mut doc_ids: Vec<&String> = corpus.docs.keys().collect();
    doc_ids.sort_by_key(|id| fnv(id));
    for (di, doc_id) in doc_ids.into_iter().enumerate() {
        let Some(parents) = corpus.parents_by_doc.get(doc_id) else { continue };
        let doc = &corpus.docs[doc_id];
        for (gi, chunk) in parents.chunks(group).enumerate() {
            out.push(Record {
                // Doc index (not a hash) keeps record ids unique and
                // deterministic within a job — Bedrock requires unique
                // recordIds; fnv%1e6 collided across docs.
                rid: format!("r-{}-{di}-{gi}", doc.family),
                family: doc.family.clone(),
                doc_id: doc_id.clone(),
                title: doc.title.clone(),
                chunk_ids: chunk.iter().map(|&i| corpus.rows[i].id.clone()).collect(),
                texts: chunk.iter().map(|&i| corpus.rows[i].text.clone()).collect(),
            });
        }
    }
    out
}

fn sample_records(corpus: &Corpus, per_family: usize) -> Vec<Record> {
    let all = all_records(corpus);
    let mut out = Vec::new();
    for fam in ["SC", "Acts", "Trib", "HC"] {
        // Round-robin across docs: group records by doc, take one
        // per doc per round so the sample spreads over documents.
        let mut by_doc: Vec<Vec<Record>> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for r in all.iter().filter(|r| r.family == fam) {
            match seen.get(&r.doc_id) {
                Some(&i) => by_doc[i].push(r.clone()),
                None => {
                    seen.insert(r.doc_id.clone(), by_doc.len());
                    by_doc.push(vec![r.clone()]);
                }
            }
        }
        let mut taken = 0;
        let mut round = 0;
        while taken < per_family {
            let mut progressed = false;
            for recs in &by_doc {
                if taken >= per_family {
                    break;
                }
                if let Some(r) = recs.get(round) {
                    out.push(r.clone());
                    taken += 1;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
            round += 1;
        }
    }
    out
}

fn record_user(rec: &Record) -> String {
    let mut u = format!("Document: {}\n\n", rec.title);
    for (i, t) in rec.texts.iter().enumerate() {
        u.push_str(&format!("c{}:\n{}\n\n", i + 1, t));
    }
    u
}

fn record_job(rec: &Record, tag: &str, system: &str) -> BatchLlmJob {
    BatchLlmJob {
        record_id: format!("{tag}-{}", rec.rid),
        kind: BatchJobKind::Graph,
        doc_id: rec.doc_id.clone(),
        chunk_ordinal: None,
        chunk_id: rec.chunk_ids.first().cloned(),
        system: system.to_string(),
        user: record_user(rec),
    }
}

// ---------------------------------------------------------------------------
// Merged output parsing (items array, compact tuples)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct Merged {
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Debug, Deserialize)]
struct Item {
    #[serde(default)]
    id: String,
    #[serde(default)]
    e: Vec<(String, String)>,
    #[serde(default)]
    r: Vec<(String, String, String)>,
    #[serde(default)]
    kw: Vec<String>,
    #[serde(default)]
    q: Vec<String>,
}

fn parse_merged(raw: &str) -> Option<Merged> {
    let t = raw.trim();
    let t = strip_reasoning(t);
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    let t = t.strip_suffix("```").unwrap_or(t).trim();
    let start = t.find('{')?;
    let span = &t[start..];
    for cand in [span.to_string(), json_span(span), repair_escapes(span), repair_escapes(&json_span(span))] {
        if let Ok(v) = serde_json::from_str::<Merged>(&cand) {
            if !v.items.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn strip_reasoning(t: &str) -> &str {
    for (open, close) in [("<reasoning>", "</reasoning>"), ("<think>", "</think>")] {
        if let Some(rest) = t.strip_prefix(open) {
            if let Some(end) = rest.find(close) {
                return rest[end + close.len()..].trim_start();
            }
        }
    }
    t
}

fn json_span(t: &str) -> String {
    match t.rfind('}') {
        Some(end) => t[..=end].to_string(),
        None => t.to_string(),
    }
}

fn repair_escapes(s: &str) -> String {
    const VALID: &str = "\"\\/bfnrtu";
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some(&n) if VALID.contains(n) => {
                    out.push(c);
                    out.push(chars.next().unwrap_or(n));
                }
                _ => out.push_str("\\\\"),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn norm_name(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn token_jaccard(a: &str, b: &str) -> f64 {
    let sa: HashSet<&str> = a.split_whitespace().collect();
    let sb: HashSet<&str> = b.split_whitespace().collect();
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    sa.intersection(&sb).count() as f64 / sa.union(&sb).count() as f64
}

fn match_names(pred: &[String], refr: &[String]) -> (usize, usize) {
    let mut used = vec![false; refr.len()];
    let (mut tp_strict, mut tp_fuzzy) = (0, 0);
    for p in pred {
        let mut hit = None;
        for (i, r) in refr.iter().enumerate() {
            if !used[i] && r == p {
                hit = Some(i);
                break;
            }
        }
        if let Some(i) = hit {
            used[i] = true;
            tp_strict += 1;
            tp_fuzzy += 1;
            continue;
        }
        let mut best: Option<(usize, f64)> = None;
        for (i, r) in refr.iter().enumerate() {
            if used[i] {
                continue;
            }
            let j = token_jaccard(p, r);
            if j >= 0.8 && best.map(|(_, bj)| j > bj).unwrap_or(true) {
                best = Some((i, j));
            }
        }
        if let Some((i, _)) = best {
            used[i] = true;
            tp_fuzzy += 1;
        }
    }
    (tp_strict, tp_fuzzy)
}

fn f1(tp: usize, pred: usize, refr: usize) -> (f64, f64, f64) {
    let p = if pred > 0 { tp as f64 / pred as f64 } else { 0.0 };
    let r = if refr > 0 { tp as f64 / refr as f64 } else { 0.0 };
    let f = if p + r > 0.0 { 2.0 * p * r / (p + r) } else { 0.0 };
    (p, r, f)
}

fn pct(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[(((sorted.len() as f64 - 1.0) * q).round() as usize).min(sorted.len() - 1)]
}

// ---------------------------------------------------------------------------
// Baseline: pilot single-chunk 2-call outputs (PG graph + SereneDB aug)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct ChunkBaseline {
    entities: HashSet<String>,
    entity_kinds: HashMap<String, String>,
    relations: HashSet<(String, String)>,
}

async fn load_baseline() -> Result<HashMap<String, ChunkBaseline>> {
    let pg = connect_pg(&env_req("DATABASE_URL")?).await?;
    let mut by_chunk: HashMap<String, ChunkBaseline> = HashMap::new();
    let erows = pg
        .query("SELECT name, kind, chunk_ids::text FROM graph_entities", &[])
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("graph_entities: {e}")))?;
    for r in erows {
        let name: String = r.get(0);
        let kind: String = r.try_get(1).unwrap_or_default();
        let cids: serde_json::Value = r
            .try_get::<_, String>(2)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(serde_json::Value::Null);
        let norm = norm_name(&name);
        if let Some(arr) = cids.as_array() {
            for c in arr {
                if let Some(cid) = c.as_str() {
                    let e = by_chunk.entry(cid.to_string()).or_default();
                    e.entities.insert(norm.clone());
                    e.entity_kinds.insert(norm.clone(), kind.clone());
                }
            }
        }
    }
    let rrows = pg
        .query("SELECT from_name, to_name, chunk_ids::text FROM graph_relations", &[])
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("graph_relations: {e}")))?;
    for r in rrows {
        let pair = (norm_name(&r.get::<_, String>(0)), norm_name(&r.get::<_, String>(1)));
        let cids: serde_json::Value = r
            .try_get::<_, String>(2)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(serde_json::Value::Null);
        if let Some(arr) = cids.as_array() {
            for c in arr {
                if let Some(cid) = c.as_str() {
                    by_chunk.entry(cid.to_string()).or_default().relations.insert(pair.clone());
                }
            }
        }
    }
    Ok(by_chunk)
}

// ---------------------------------------------------------------------------
// G4a: non-substantive chunk strip classifier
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
        if self.appearance.is_match(t) && self.counsel_line.find_iter(t).count() >= 2 && substantive_hits == 0 {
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

    fn substantive_hits(&self, text: &str) -> usize {
        self.substantive.find_iter(text).count()
    }
}

// ---------------------------------------------------------------------------
// G4b: regex citation extraction
// ---------------------------------------------------------------------------

struct CiteRules {
    section: regex::Regex,
    article: regex::Regex,
    scc: regex::Regex,
    air: regex::Regex,
    online: regex::Regex,
    manu: regex::Regex,
    case_name: regex::Regex,
}

impl CiteRules {
    fn new() -> Self {
        let re = |p: &str| regex::Regex::new(p).expect("cite regex compiles");
        Self {
            section: re(r"(?i)\b(?:section|sec\.|s\.)\s*(\d{1,4}[A-Z]?(?:\s*\(\d+\))?(?:\s*\([a-z]\))?)"),
            article: re(r"(?i)\barticle\s*(\d{1,3}[A-Z]?)"),
            scc: re(r"\(\s*(\d{4})\s*\)\s*(\d{1,2})\s+SCC\s+(\d{1,5})"),
            air: re(r"(?i)\bAIR\s+(\d{4})\s+(SC|Bom|Del|Mad|Cal|All|Kar|Ker|Guj|Raj|Pat|MP|AP|P&H|HP|Ori|Gau|Jhar|Chh|Utt|J&K)\s+(\d{1,5})"),
            online: re(r"(\d{4})\s+SCC\s+OnLine\s+([A-Za-z]+)\s+(\d{1,7})"),
            manu: re(r"(?i)\bMANU/([A-Z]{2,4})/(\d{1,6})/(\d{4})"),
            case_name: re(r"\b([A-Z][A-Za-z.&' ]{2,60}?)\s+v(?:s\.?|\.)\s+([A-Z][A-Za-z.&' ]{2,60})"),
        }
    }

    fn targets(&self, text: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        for c in self.section.captures_iter(text) {
            out.insert(format!("sec:{}", c[1].replace(' ', "").to_lowercase()));
        }
        for c in self.article.captures_iter(text) {
            out.insert(format!("art:{}", c[1].to_lowercase()));
        }
        for c in self.scc.captures_iter(text) {
            out.insert(format!("scc:{}:{}:{}", &c[1], &c[2], &c[3]));
        }
        for c in self.air.captures_iter(text) {
            out.insert(format!("air:{}:{}:{}", &c[1], c[2].to_lowercase(), &c[3]));
        }
        for c in self.online.captures_iter(text) {
            out.insert(format!("online:{}:{}:{}", &c[1], c[2].to_lowercase(), &c[3]));
        }
        for c in self.manu.captures_iter(text) {
            out.insert(format!("manu:{}:{}:{}", c[1].to_lowercase(), &c[2], &c[3]));
        }
        for c in self.case_name.captures_iter(text) {
            let (a, b) = (norm_name(&c[1]), norm_name(&c[2]));
            if a.len() >= 3 && b.len() >= 3 {
                out.insert(format!("case:{a} v {b}"));
            }
        }
        out
    }
}

fn llm_cite_targets(m: &Merged, rules: &CiteRules) -> HashSet<String> {
    let mut blob = String::new();
    for it in &m.items {
        for (n, _) in &it.e {
            blob.push_str(n);
            blob.push('\n');
        }
        for (s, _, o) in &it.r {
            blob.push_str(s);
            blob.push(' ');
            blob.push_str(o);
            blob.push('\n');
        }
    }
    let mut out = rules.targets(&blob);
    for it in &m.items {
        for (n, k) in &it.e {
            let nn = norm_name(n);
            if k.eq_ignore_ascii_case("section") || nn.starts_with("section ") {
                if let Some(num) = nn.split_whitespace().nth(1) {
                    out.insert(format!("sec:{num}"));
                }
            }
            if nn.contains(" v ") {
                out.insert(format!("case:{nn}"));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Submit / collect plumbing
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct GateState {
    run_id: String,
    records: Vec<Record>,
    #[serde(default)]
    g7_records: Vec<Record>,
    jobs: Vec<JobState>,
}

/// G7 prompt: the production prompt mechanically widened to 8 chunks
/// (only the chunk-count references change).
fn merged_system_group8() -> String {
    MERGED_SYSTEM
        .replace("up to 5 sequential chunks (`c1` to `c5`)", "up to 8 sequential chunks (`c1` to `c8`)")
        .replace("surrounding chunks (`c1`–`c5`)", "surrounding chunks (`c1`–`c8`)")
}

/// G7 records: the golden docs' parents regrouped 8-per-record,
/// sampled (doc round-robin, same order as all_records) until
/// golden-chunk coverage reaches the golden set size.
fn g7_records(corpus: &Corpus, golden: &[Record]) -> Vec<Record> {
    let golden_chunks: HashSet<&str> =
        golden.iter().flat_map(|r| r.chunk_ids.iter().map(|c| c.as_str())).collect();
    let golden_docs: HashSet<&str> = golden.iter().map(|r| r.doc_id.as_str()).collect();
    let grouped = all_records_grouped(corpus, 8);
    let mut out: Vec<Record> = Vec::new();
    let mut covered: HashSet<String> = HashSet::new();
    for rec in grouped.into_iter().filter(|r| golden_docs.contains(r.doc_id.as_str())) {
        let new: Vec<&String> = rec
            .chunk_ids
            .iter()
            .filter(|c| golden_chunks.contains(c.as_str()) && !covered.contains(*c))
            .collect();
        if new.is_empty() {
            continue;
        }
        for c in new {
            covered.insert(c.clone());
        }
        out.push(rec);
        if covered.len() >= golden_chunks.len() {
            break;
        }
    }
    out
}

#[derive(Debug, Serialize, Deserialize)]
struct JobState {
    tag: String,
    job_name: String,
    job_arn: String,
}

async fn batch_client(cfg: &Config, effort: &str) -> Result<BatchClient> {
    let s3cfg = cfg.s3.clone().ok_or_else(|| {
        Error::Other(anyhow::anyhow!("S3 not configured (LEGAL_RAG_S3_BUCKET/REGION)"))
    })?;
    let mut bcfg = cfg.batch.clone();
    bcfg.reasoning_effort = effort.to_string();
    bcfg.job_name_prefix = "jv-batch-gates".to_string();
    bcfg.input_prefix = "bedrock-batch/gates/input/".to_string();
    bcfg.output_prefix = "bedrock-batch/gates/output/".to_string();
    let s3 = S3Source::connect(&s3cfg.bucket, &s3cfg.region).await?;
    Ok(BatchClient::new(&bcfg, s3)?.with_max_tokens(MAX_TOKENS))
}

async fn submit_job(
    cfg: &Config,
    effort: ReasoningEffort,
    jobs: &[BatchLlmJob],
    suffix: &str,
) -> Result<(String, String)> {
    let client = batch_client(cfg, effort.as_str()).await?;
    let all = pad_to_minimum(jobs);
    let jsonl = build_input_jsonl(&all, effort, MAX_TOKENS)?;
    let job_name = format!("jv-batch-gates-{suffix}");
    let input_key = format!("bedrock-batch/gates/input/{job_name}.jsonl");
    let s3cfg = cfg.s3.clone().expect("s3 configured");
    let s3 = S3Source::connect(&s3cfg.bucket, &s3cfg.region).await?;
    s3.with_bucket(&cfg.batch.input_bucket)
        .put(&input_key, jsonl.into_bytes())
        .await?;
    let input_uri = format!("s3://{}/{}", cfg.batch.input_bucket, input_key);
    let output_uri = format!(
        "s3://{}/bedrock-batch/gates/output/{}/",
        cfg.batch.output_bucket, job_name
    );
    let arn = client.create_job(&job_name, &input_uri, &output_uri).await?;
    Ok((job_name, arn))
}

async fn download_outputs(cfg: &Config, job_name: &str) -> Result<Vec<BatchOutput>> {
    let s3cfg = cfg.s3.clone().expect("s3 configured");
    let s3 = S3Source::connect(&s3cfg.bucket, &s3cfg.region).await?;
    let out = s3.with_bucket(&cfg.batch.output_bucket);
    let prefix = format!("bedrock-batch/gates/output/{job_name}/");
    let keys = out.list_keys(&prefix).await?;
    let mut outputs = Vec::new();
    for key in keys {
        if key.ends_with(".jsonl") || key.ends_with(".jsonl.out") {
            let bytes = out.download(&key).await?;
            outputs.extend(parse_output_jsonl(&String::from_utf8_lossy(&bytes)));
        }
    }
    outputs.retain(|o| !o.record_id.starts_with(PAD_RECORD_PREFIX));
    Ok(outputs)
}

async fn cmd_submit(out_dir: &Path, run_id: &str) -> Result<()> {
    let cfg = Config::from_env()?;
    let corpus = load_corpus().await?;
    let records = sample_records(&corpus, RECORDS_PER_FAMILY);
    println!("sampled {} records ({} chunks)", records.len(), records.iter().map(|r| r.texts.len()).sum::<usize>());
    for fam in ["SC", "Acts", "Trib", "HC"] {
        println!("  {fam}: {}", records.iter().filter(|r| r.family == fam).count());
    }

    let low_jobs: Vec<BatchLlmJob> = records.iter().map(|r| record_job(r, "g1", MERGED_SYSTEM)).collect();
    let sc_records: Vec<&Record> = records.iter().filter(|r| r.family == "SC").collect();
    let med_jobs: Vec<BatchLlmJob> = sc_records.iter().map(|r| record_job(r, "g6m", MERGED_SYSTEM)).collect();
    let mut q_records: Vec<&Record> = Vec::new();
    for fam in ["SC", "Acts", "Trib", "HC"] {
        q_records.extend(records.iter().filter(|r| r.family == fam).take(Q_VARIANT_PER_FAMILY));
    }
    let q_jobs: Vec<BatchLlmJob> = q_records.iter().map(|r| record_job(r, "g5q", MERGED_SYSTEM_Q)).collect();

    let (n1, a1) = submit_job(&cfg, ReasoningEffort::Low, &low_jobs, &format!("{run_id}-g1low")).await?;
    println!("G1 low job: {n1} {a1} ({} records)", low_jobs.len());
    let (n2, a2) = submit_job(&cfg, ReasoningEffort::Medium, &med_jobs, &format!("{run_id}-g6med")).await?;
    println!("G6 SC medium job: {n2} {a2} ({} records)", med_jobs.len());
    let (n3, a3) = submit_job(&cfg, ReasoningEffort::Low, &q_jobs, &format!("{run_id}-g5q")).await?;
    println!("G5 q-variant job: {n3} {a3} ({} records)", q_jobs.len());

    let g7 = g7_records(&corpus, &records);
    let g7_system = merged_system_group8();
    let g7_jobs: Vec<BatchLlmJob> = g7.iter().map(|r| record_job(r, "g7", &g7_system)).collect();
    let (n4, a4) = submit_job(&cfg, ReasoningEffort::Low, &g7_jobs, &format!("{run_id}-g7g8")).await?;
    println!("G7 group-8 job: {n4} {a4} ({} records)", g7_jobs.len());

    let state = GateState {
        run_id: run_id.to_string(),
        records,
        g7_records: g7,
        jobs: vec![
            JobState { tag: "g1-low".into(), job_name: n1, job_arn: a1 },
            JobState { tag: "g6-sc-medium".into(), job_name: n2, job_arn: a2 },
            JobState { tag: "g5q-variant".into(), job_name: n3, job_arn: a3 },
            JobState { tag: "g7-group8".into(), job_name: n4, job_arn: a4 },
        ],
    };
    std::fs::create_dir_all(out_dir).map_err(|e| Error::Other(anyhow::anyhow!("mkdir: {e}")))?;
    std::fs::write(out_dir.join("state.json"), serde_json::to_string_pretty(&state).unwrap())
        .map_err(|e| Error::Other(anyhow::anyhow!("write state: {e}")))?;
    println!("SUBMITTED run_id={run_id}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Scoring
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FamScore {
    chunks: usize,
    ent_tp_strict: usize,
    ent_tp_fuzzy: usize,
    ent_pred: usize,
    ent_ref: usize,
    rel_tp: usize,
    rel_pred: usize,
    rel_ref: usize,
    kw_jaccard_sum: f64,
    kw_n: usize,
    predicates: HashMap<String, usize>,
}

fn score_record(
    m: &Merged,
    rec: &Record,
    baseline: &HashMap<String, ChunkBaseline>,
    corpus: &Corpus,
    sc: &mut FamScore,
) {
    let row_by_id: HashMap<&str, &Row> = corpus.rows.iter().map(|r| (r.id.as_str(), r)).collect();
    for (ci, chunk_id) in rec.chunk_ids.iter().enumerate() {
        sc.chunks += 1;
        let want_id = format!("c{}", ci + 1);
        let item = m.items.iter().find(|it| it.id == want_id);
        let base = baseline.get(chunk_id);
        let ref_names: Vec<String> = base.map(|b| b.entities.iter().cloned().collect()).unwrap_or_default();
        let ref_rels: HashSet<(String, String)> = base.map(|b| b.relations.clone()).unwrap_or_default();
        let (pred_names, pred_rels): (Vec<String>, HashSet<(String, String)>) = match item {
            Some(it) => {
                for (_, p, _) in &it.r {
                    *sc.predicates.entry(p.to_uppercase()).or_default() += 1;
                }
                (
                    it.e.iter().map(|(n, _)| norm_name(n)).filter(|n| !n.is_empty()).collect(),
                    it.r.iter()
                        .map(|(s, _, o)| (norm_name(s), norm_name(o)))
                        .filter(|(s, o)| !s.is_empty() && !o.is_empty())
                        .collect(),
                )
            }
            None => (Vec::new(), HashSet::new()),
        };
        let (tps, tpf) = match_names(&pred_names, &ref_names);
        sc.ent_tp_strict += tps;
        sc.ent_tp_fuzzy += tpf;
        sc.ent_pred += pred_names.len();
        sc.ent_ref += ref_names.len();
        sc.rel_tp += pred_rels.intersection(&ref_rels).count();
        sc.rel_pred += pred_rels.len();
        sc.rel_ref += ref_rels.len();

        if let Some(it) = item {
            if let Some(row) = row_by_id.get(chunk_id.as_str()) {
                if let Some(pilot_kw) = &row.aug_keywords {
                    let pred: HashSet<String> = it.kw.iter().map(|k| norm_name(k)).collect();
                    let refr: HashSet<String> = pilot_kw
                        .split(',')
                        .map(norm_name)
                        .filter(|k| !k.is_empty())
                        .collect();
                    if !pred.is_empty() && !refr.is_empty() {
                        sc.kw_jaccard_sum +=
                            pred.intersection(&refr).count() as f64 / pred.union(&refr).count() as f64;
                        sc.kw_n += 1;
                    }
                }
            }
        }
    }
}

fn score_json(sc: &FamScore) -> serde_json::Value {
    let (ep, er, ef) = f1(sc.ent_tp_fuzzy, sc.ent_pred, sc.ent_ref);
    let (eps, ers, efs) = f1(sc.ent_tp_strict, sc.ent_pred, sc.ent_ref);
    let (rp, rr, rf) = f1(sc.rel_tp, sc.rel_pred, sc.rel_ref);
    let mut preds: Vec<(String, usize)> = sc.predicates.iter().map(|(k, v)| (k.clone(), *v)).collect();
    preds.sort_by(|a, b| b.1.cmp(&a.1));
    serde_json::json!({
        "chunks": sc.chunks,
        "entities": {"pred": sc.ent_pred, "ref": sc.ent_ref, "tp_strict": sc.ent_tp_strict, "tp_fuzzy": sc.ent_tp_fuzzy,
                      "precision_fuzzy": ep, "recall_fuzzy": er, "f1_fuzzy": ef,
                      "precision_strict": eps, "recall_strict": ers, "f1_strict": efs},
        "relations_pairs": {"pred": sc.rel_pred, "ref": sc.rel_ref, "tp": sc.rel_tp, "precision": rp, "recall": rr, "f1": rf},
        "top_predicates": preds.into_iter().take(12).collect::<Vec<_>>(),
        "kw_jaccard_mean": if sc.kw_n>0 { sc.kw_jaccard_sum / sc.kw_n as f64 } else { 0.0 },
        "kw_n": sc.kw_n,
    })
}

#[derive(Serialize)]
struct TokenStats {
    records: usize,
    errors: usize,
    parse_failures: usize,
    truncation_suspects: usize,
    in_mean: f64,
    in_p95: u64,
    in_p99: u64,
    out_mean: f64,
    out_p50: u64,
    out_p95: u64,
    out_p99: u64,
    out_max: u64,
    cost_usd: f64,
}

fn token_stats(outputs: &[BatchOutput], parsed: &HashMap<String, Option<Merged>>) -> TokenStats {
    // Error records carry 0 tokens; exclude them from the token
    // distribution (they are counted in `errors` instead).
    let mut ins: Vec<u64> = outputs.iter().filter(|o| o.error.is_none()).map(|o| o.input_tokens).collect();
    let mut outs: Vec<u64> = outputs.iter().filter(|o| o.error.is_none()).map(|o| o.output_tokens).collect();
    ins.sort_unstable();
    outs.sort_unstable();
    let errors = outputs.iter().filter(|o| o.error.is_some()).count();
    let (mut parse_failures, mut truncation_suspects) = (0, 0);
    for o in outputs {
        if o.error.is_some() {
            continue;
        }
        let capped = o.output_tokens >= MAX_TOKENS as u64 - 8;
        match parsed.get(&o.record_id) {
            Some(Some(_)) => {
                if capped {
                    truncation_suspects += 1;
                }
            }
            _ => {
                parse_failures += 1;
                if capped {
                    truncation_suspects += 1;
                }
            }
        }
    }
    let in_sum: u64 = ins.iter().sum();
    let out_sum: u64 = outs.iter().sum();
    TokenStats {
        records: outputs.len(),
        errors,
        parse_failures,
        truncation_suspects,
        in_mean: if ins.is_empty() { 0.0 } else { in_sum as f64 / ins.len() as f64 },
        in_p95: pct(&ins, 0.95),
        in_p99: pct(&ins, 0.99),
        out_mean: if outs.is_empty() { 0.0 } else { out_sum as f64 / outs.len() as f64 },
        out_p50: pct(&outs, 0.50),
        out_p95: pct(&outs, 0.95),
        out_p99: pct(&outs, 0.99),
        out_max: outs.last().copied().unwrap_or(0),
        cost_usd: in_sum as f64 * PRICE_IN / 1e6 + out_sum as f64 * PRICE_OUT / 1e6,
    }
}

// ---------------------------------------------------------------------------
// G5: #q ablation
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct AblationVariant {
    name: String,
    recall_at_5: f64,
    mrr: f64,
    hits: usize,
    queries: usize,
}

fn vector_literal(v: &[f32]) -> String {
    let inner: Vec<String> = v.iter().map(|x| format!("{x:?}")).collect();
    format!("[{}]", inner.join(","))
}

async fn run_ablation(cfg: &Config, corpus: &Corpus) -> Result<serde_json::Value> {
    let pg = connect_pg(&env_req("DATABASE_URL")?).await?;
    let grows = pg
        .query("SELECT question, expected_sources::text FROM golden_rules WHERE expected_sources IS NOT NULL", &[])
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("golden_rules: {e}")))?;
    let mut rules: Vec<(String, Vec<String>)> = Vec::new();
    for r in grows {
        let q: String = r.get(0);
        let srcs: serde_json::Value = r
            .try_get::<_, String>(1)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(serde_json::Value::Null);
        let needles: Vec<String> = srcs
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_lowercase())).collect())
            .unwrap_or_default();
        if !needles.is_empty() {
            rules.push((q, needles));
        }
    }
    let mode = if rules.len() >= 8 { "golden_rules" } else { "fallback_augment_questions" };
    let mut fallback: Vec<(String, String, String)> = Vec::new();
    if mode == "fallback_augment_questions" {
        let mut qs: Vec<&Row> = corpus.rows.iter().filter(|r| r.kind == RowKind::Question).collect();
        qs.sort_by_key(|r| fnv(&r.id));
        for r in qs.into_iter().take(240) {
            fallback.push((r.text.clone(), r.canonical(), r.id.clone()));
        }
    }

    let embedder = OpenAiEmbeddings::new(
        &cfg.embedding.url,
        cfg.embedding.api_key.as_deref(),
        &cfg.embedding.model,
        cfg.embedding.dims,
    );
    let serene = connect_pg(&env_req("SERENEDB_URL")?).await?;

    let variants: Vec<(&str, &str)> = vec![
        ("all_chunk_q_kw", ""),
        ("no_q_chunk_kw", "AND chunk_id NOT LIKE '%#q%'"),
        ("chunks_only", "AND chunk_id NOT LIKE '%#q%' AND chunk_id NOT LIKE '%#kw' AND metadata NOT LIKE '%\"pc\":\"hyper\"%' AND metadata NOT LIKE '%\"pc\": \"hyper\"%'"),
        ("parents_only", "AND chunk_id NOT LIKE '%#c%' AND chunk_id NOT LIKE '%#q%' AND chunk_id NOT LIKE '%#kw' AND metadata NOT LIKE '%\"pc\":\"hyper\"%' AND metadata NOT LIKE '%\"pc\": \"hyper\"%'"),
    ];

    let title_of = |doc_id: &str| -> String {
        corpus.docs.get(doc_id).map(|d| d.title.to_lowercase()).unwrap_or_default()
    };
    let row_by_id: HashMap<&str, &Row> = corpus.rows.iter().map(|r| (r.id.as_str(), r)).collect();
    let canonical_of = |chunk_id: &str| -> String {
        row_by_id.get(chunk_id).map(|r| r.canonical()).unwrap_or_else(|| strip_aux_suffix(chunk_id))
    };

    let queries: Vec<String> = if mode == "golden_rules" {
        rules.iter().map(|(q, _)| q.clone()).collect()
    } else {
        fallback.iter().map(|(q, _, _)| q.clone()).collect()
    };
    let mut vecs: Vec<Vec<f32>> = Vec::new();
    for chunk in queries.chunks(32) {
        vecs.extend(embedder.embed(chunk).await?);
    }

    let mut results: Vec<AblationVariant> = Vec::new();
    for (name, filter) in &variants {
        let (mut hits, mut rr_sum) = (0usize, 0.0f64);
        for (qi, qvec) in vecs.iter().enumerate() {
            let sql = format!(
                "SELECT chunk_id, doc_id, (embedding <=> '{}')::float8 AS distance \
                 FROM legal_chunks WHERE 1=1 {} ORDER BY distance ASC LIMIT 60",
                vector_literal(qvec),
                filter
            );
            let rows = serene
                .query(&sql, &[])
                .await
                .map_err(|e| Error::Other(anyhow::anyhow!("ablation search: {e}")))?;
            let exclude_q = if mode == "fallback_augment_questions" {
                Some(fallback[qi].2.as_str())
            } else {
                None
            };
            let mut seen: HashSet<String> = HashSet::new();
            let mut ranked_docs: Vec<String> = Vec::new();
            for r in rows {
                let cid: String = r.get(0);
                if Some(cid.as_str()) == exclude_q {
                    continue;
                }
                if seen.insert(canonical_of(&cid)) {
                    ranked_docs.push(r.try_get(1).unwrap_or_default());
                    if ranked_docs.len() >= 5 {
                        break;
                    }
                }
            }
            let hit_rank: Option<usize> = if mode == "golden_rules" {
                let needles = &rules[qi].1;
                ranked_docs.iter().position(|did| {
                    let t = title_of(did);
                    needles.iter().any(|n| t.contains(n.as_str()))
                })
            } else {
                let want_doc = row_by_id
                    .get(fallback[qi].1.as_str())
                    .map(|r| r.doc_id.clone())
                    .unwrap_or_default();
                ranked_docs.iter().position(|did| *did == want_doc)
            };
            if let Some(pos) = hit_rank {
                hits += 1;
                rr_sum += 1.0 / (pos as f64 + 1.0);
            }
        }
        let n = queries.len();
        results.push(AblationVariant {
            name: name.to_string(),
            recall_at_5: if n > 0 { hits as f64 / n as f64 } else { 0.0 },
            mrr: if n > 0 { rr_sum / n as f64 } else { 0.0 },
            hits,
            queries: n,
        });
    }

    let mut composition: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for row in &corpus.rows {
        let fam = corpus.docs.get(&row.doc_id).map(|d| d.family.clone()).unwrap_or_default();
        let kind = match row.kind {
            RowKind::Parent => "parent",
            RowKind::Child => "child",
            RowKind::Question => "q",
            RowKind::Keywords => "kw",
            RowKind::Hyper => "hyper",
            RowKind::Other => "other",
        };
        *composition.entry(fam).or_default().entry(kind.to_string()).or_default() += 1;
    }

    Ok(serde_json::json!({
        "mode": mode,
        "queries": queries.len(),
        "variants": results,
        "row_composition": composition,
    }))
}

// ---------------------------------------------------------------------------
// Collect
// ---------------------------------------------------------------------------

async fn cmd_collect(out_dir: &Path) -> Result<i32> {
    let cfg = Config::from_env()?;
    let state: GateState = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("state.json"))
            .map_err(|e| Error::Other(anyhow::anyhow!("read state: {e}")))?,
    )
    .map_err(|e| Error::Other(anyhow::anyhow!("parse state: {e}")))?;

    let client = batch_client(&cfg, "low").await?;
    let mut all_terminal = true;
    for job in &state.jobs {
        let (status, details) = client.get_job(&job.job_arn).await?;
        println!("job {} status={:?} {}", job.tag, status, details.clone().unwrap_or_default());
        if !status.is_terminal() {
            all_terminal = false;
        } else if !status.is_success() {
            return err(format!("job {} ended {:?}: {}", job.tag, status, details.unwrap_or_default()));
        }
    }
    if !all_terminal {
        println!("PENDING");
        return Ok(3);
    }

    let corpus = load_corpus().await?;
    let baseline = load_baseline().await?;
    let strip_rules = StripRules::new();
    let rec_by_rid: HashMap<String, &Record> = state
        .records
        .iter()
        .map(|r| (format!("g1-{}", r.rid), r))
        .collect();

    let g1_outputs = download_outputs(&cfg, &state.jobs[0].job_name).await?;
    let g6_outputs = download_outputs(&cfg, &state.jobs[1].job_name).await?;
    let g5q_outputs = download_outputs(&cfg, &state.jobs[2].job_name).await?;
    let g7_outputs = if state.jobs.len() > 3 {
        download_outputs(&cfg, &state.jobs[3].job_name).await?
    } else {
        Vec::new()
    };
    println!("outputs: g1={} g6={} g5q={} g7={}", g1_outputs.len(), g6_outputs.len(), g5q_outputs.len(), g7_outputs.len());

    let parse_all = |outs: &[BatchOutput]| -> HashMap<String, Option<Merged>> {
        outs.iter()
            .map(|o| (o.record_id.clone(), o.text.as_deref().and_then(parse_merged)))
            .collect()
    };
    let g1_parsed = parse_all(&g1_outputs);
    let g6_parsed = parse_all(&g6_outputs);
    let g5q_parsed = parse_all(&g5q_outputs);
    let g7_parsed = parse_all(&g7_outputs);

    // ---- G1: per-chunk F1 vs pilot single-chunk outputs ----
    // G1 proper scores the LOW arm for every family (the gate spec).
    // The production arm (SC medium + others low) is scored separately
    // and drives G2/G4, since that is the configuration that ships.
    let mut fam_scores: HashMap<String, FamScore> = HashMap::new();
    let mut overall = FamScore::default();
    let mut prod_scores: HashMap<String, FamScore> = HashMap::new();
    let mut prod_overall = FamScore::default();
    let mut merged_prod: HashMap<String, &Merged> = HashMap::new(); // rid -> production-arm output
    for rec in &state.records {
        if let Some(Some(m)) = g1_parsed.get(&format!("g1-{}", rec.rid)) {
            let sc = fam_scores.entry(rec.family.clone()).or_default();
            score_record(m, rec, &baseline, &corpus, sc);
            score_record(m, rec, &baseline, &corpus, &mut overall);
        }
        let (tag, parsed) = if rec.family == "SC" {
            ("g6m", &g6_parsed)
        } else {
            ("g1", &g1_parsed)
        };
        let Some(Some(m)) = parsed.get(&format!("{tag}-{}", rec.rid)) else { continue };
        merged_prod.insert(rec.rid.clone(), m);
        let sc = prod_scores.entry(rec.family.clone()).or_default();
        score_record(m, rec, &baseline, &corpus, sc);
        score_record(m, rec, &baseline, &corpus, &mut prod_overall);
    }
    let mut g1_families = serde_json::Map::new();
    for fam in ["SC", "Acts", "Trib", "HC"] {
        if let Some(sc) = fam_scores.get(fam) {
            g1_families.insert(fam.to_string(), score_json(sc));
        }
    }
    let mut prod_families = serde_json::Map::new();
    for fam in ["SC", "Acts", "Trib", "HC"] {
        if let Some(sc) = prod_scores.get(fam) {
            prod_families.insert(fam.to_string(), score_json(sc));
        }
    }

    // ---- G2: chunk-id completeness + fallback rate ----
    let mut g2 = serde_json::Map::new();
    {
        let (mut recs, mut recs_fallback, mut chunks_total, mut chunks_missing, mut chunks_omitted_empty, mut parse_failed_recs) =
            (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
        let mut per_fam: HashMap<String, (usize, usize, usize, usize)> = HashMap::new();
        for rec in &state.records {
            recs += 1;
            let e = per_fam.entry(rec.family.clone()).or_default();
            e.0 += 1;
            let m = merged_prod.get(&rec.rid).copied();
            let mut rec_fallback = false;
            if m.is_none() {
                parse_failed_recs += 1;
                rec_fallback = true;
            }
            for (ci, chunk_id) in rec.chunk_ids.iter().enumerate() {
                chunks_total += 1;
                e.2 += 1;
                let want = format!("c{}", ci + 1);
                let present = m
                    .map(|mm| mm.items.iter().any(|it| it.id == want))
                    .unwrap_or(false);
                if !present {
                    // Legitimately omitted-empty: chunk is strip-classified
                    // non-substantive AND pilot baseline found nothing.
                    let base_empty = baseline
                        .get(chunk_id)
                        .map(|b| b.entities.is_empty() && b.relations.is_empty())
                        .unwrap_or(true);
                    let stripped = strip_rules.classify(&rec.texts[ci]).is_some();
                    if base_empty && stripped {
                        chunks_omitted_empty += 1;
                    } else {
                        chunks_missing += 1;
                        e.3 += 1;
                        rec_fallback = true;
                    }
                }
            }
            if rec_fallback {
                recs_fallback += 1;
                e.1 += 1;
            }
        }
        g2.insert("records".into(), recs.into());
        g2.insert("records_needing_fallback".into(), recs_fallback.into());
        g2.insert("fallback_rate_records".into(), serde_json::json!(recs_fallback as f64 / recs.max(1) as f64));
        g2.insert("parse_failed_records".into(), parse_failed_recs.into());
        g2.insert("chunks_total".into(), chunks_total.into());
        g2.insert("chunks_missing".into(), chunks_missing.into());
        g2.insert("chunks_omitted_empty_legit".into(), chunks_omitted_empty.into());
        g2.insert("missing_rate_chunks".into(), serde_json::json!(chunks_missing as f64 / chunks_total.max(1) as f64));
        let mut pf = serde_json::Map::new();
        for (fam, (r, fb, c, miss)) in per_fam {
            pf.insert(fam, serde_json::json!({"records": r, "fallback_records": fb, "chunks": c, "missing_chunks": miss}));
        }
        g2.insert("per_family".into(), pf.into());
    }

    // ---- G3: token ceiling + cost projection ----
    let g1_tokens = token_stats(&g1_outputs, &g1_parsed);
    let g6_tokens = token_stats(&g6_outputs, &g6_parsed);
    let g5q_tokens = token_stats(&g5q_outputs, &g5q_parsed);
    let sc_low_outputs: Vec<BatchOutput> = g1_outputs
        .iter()
        .filter(|o| rec_by_rid.get(&o.record_id).map(|r| r.family == "SC").unwrap_or(false))
        .cloned()
        .collect();
    let sc_low_tokens = token_stats(&sc_low_outputs, &g1_parsed);
    let non_sc_low_outputs: Vec<BatchOutput> = g1_outputs
        .iter()
        .filter(|o| rec_by_rid.get(&o.record_id).map(|r| r.family != "SC").unwrap_or(false))
        .cloned()
        .collect();
    let nonsc_tokens = token_stats(&non_sc_low_outputs, &g1_parsed);

    // ---- G4: strip precision + boilerplate record share ----
    let mut strip_by_fam: HashMap<String, (usize, usize, HashMap<String, usize>)> = HashMap::new();
    let mut stripped_samples: Vec<serde_json::Value> = Vec::new();
    let mut parents_sorted: Vec<&Row> = corpus.rows.iter().filter(|r| r.kind == RowKind::Parent).collect();
    parents_sorted.sort_by_key(|r| fnv(&r.id));
    for row in &parents_sorted {
        let fam = corpus.docs.get(&row.doc_id).map(|d| d.family.clone()).unwrap_or_default();
        let entry = strip_by_fam.entry(fam.clone()).or_default();
        entry.0 += 1;
        if let Some(reason) = strip_rules.classify(&row.text) {
            entry.1 += 1;
            *entry.2.entry(reason.to_string()).or_default() += 1;
            if stripped_samples.len() < 200 {
                stripped_samples.push(serde_json::json!({
                    "family": fam, "reason": reason, "doc_id": row.doc_id,
                    "chunk_id": row.id, "chars": row.text.chars().count(),
                    "text": row.text.chars().take(900).collect::<String>(),
                }));
            }
        }
    }
    let mut strip_rate_fam: HashMap<String, f64> = HashMap::new();
    let mut g4_strip = serde_json::Map::new();
    for (fam, (total, stripped, reasons)) in &strip_by_fam {
        let rate = if *total > 0 { *stripped as f64 / *total as f64 } else { 0.0 };
        strip_rate_fam.insert(fam.clone(), rate);
        g4_strip.insert(fam.clone(), serde_json::json!({
            "parents": total, "stripped": stripped, "strip_rate": rate, "reasons": reasons,
        }));
    }
    // Boilerplate record share: % of all pilot 5-chunk records where
    // every chunk is strip-classified (regex+metadata sufficient).
    let all_recs = all_records(&corpus);
    let mut boiler: HashMap<String, (usize, usize)> = HashMap::new();
    for rec in &all_recs {
        let e = boiler.entry(rec.family.clone()).or_default();
        e.0 += 1;
        if rec.texts.iter().all(|t| strip_rules.classify(t).is_some()) {
            e.1 += 1;
        }
    }
    let mut boiler_share_fam: HashMap<String, f64> = HashMap::new();
    let mut g4_boiler = serde_json::Map::new();
    for (fam, (total, bp)) in &boiler {
        let share = if *total > 0 { *bp as f64 / *total as f64 } else { 0.0 };
        boiler_share_fam.insert(fam.clone(), share);
        g4_boiler.insert(fam.clone(), serde_json::json!({
            "records": total, "pure_boilerplate": bp, "share": share,
        }));
    }

    // ---- G4b: regex citation precision (Acts + HC) ----
    let cite_rules = CiteRules::new();
    let mut g4_cites = serde_json::Map::new();
    for fam in ["Acts", "HC"] {
        let (mut tp, mut regex_n, mut llm_n) = (0usize, 0usize, 0usize);
        let (mut missed, mut extra) = (Vec::new(), Vec::new());
        for rec in state.records.iter().filter(|r| r.family == fam) {
            let Some(m) = merged_prod.get(&rec.rid) else { continue };
            let regex_t = cite_rules.targets(&rec.texts.join("\n"));
            let llm_t = llm_cite_targets(m, &cite_rules);
            tp += regex_t.intersection(&llm_t).count();
            regex_n += regex_t.len();
            llm_n += llm_t.len();
            for t in llm_t.difference(&regex_t) {
                if missed.len() < 15 { missed.push(t.clone()); }
            }
            for t in regex_t.difference(&llm_t) {
                if extra.len() < 15 { extra.push(t.clone()); }
            }
        }
        let (p, r, f) = f1(tp, regex_n, llm_n);
        g4_cites.insert(fam.to_string(), serde_json::json!({
            "regex_targets": regex_n, "llm_targets": llm_n, "tp": tp,
            "precision_vs_llm": p, "recall_vs_llm": r, "f1": f,
            "llm_only_examples": missed, "regex_only_examples": extra,
        }));
    }

    // Exact-duplicate rate (pilot-wide) — feeds the projection.
    let dedupe_rate = {
        let mut hashes: HashMap<u64, usize> = HashMap::new();
        for rec in &all_recs {
            let norm: String = rec
                .texts
                .join("\n")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            *hashes.entry(fnv(&norm)).or_default() += 1;
        }
        let dup_records: usize = hashes.values().map(|n| n - 1).sum();
        if all_recs.is_empty() { 0.0 } else { dup_records as f64 / all_recs.len() as f64 }
    };

    // ---- G3 projection with measured strip + routing + dedupe + tokens ----
    // records = chunks × (1 − strip) × (1 − routing) × (1 − dedupe) / 5
    let mut projection = serde_json::Map::new();
    let (mut total_records, mut total_cost) = (0.0f64, 0.0f64);
    for (fam, chunks) in CORPUS_CHUNKS {
        let strip = strip_rate_fam.get(fam).copied().unwrap_or(0.0);
        let boiler_share = boiler_share_fam.get(fam).copied().unwrap_or(0.0);
        let records = chunks * (1.0 - strip) / CHUNKS_PER_RECORD as f64 * (1.0 - boiler_share) * (1.0 - dedupe_rate);
        let (in_tok, out_tok) = if fam == "SC" {
            (g6_tokens.in_mean, g6_tokens.out_mean)
        } else {
            (nonsc_tokens.in_mean, nonsc_tokens.out_mean)
        };
        let cost = records * (in_tok * PRICE_IN + out_tok * PRICE_OUT) / 1e6;
        total_records += records;
        total_cost += cost;
        projection.insert(fam.to_string(), serde_json::json!({
            "corpus_chunks": chunks, "strip_rate": strip, "boilerplate_share": boiler_share,
            "llm_records": records, "in_tok_per_record": in_tok, "out_tok_per_record": out_tok,
            "cost_usd": cost,
        }));
    }
    let blended_per_chunk = {
        let per_rec = (nonsc_tokens.in_mean * PRICE_IN + nonsc_tokens.out_mean * PRICE_OUT) / 1e6;
        per_rec / CHUNKS_PER_RECORD as f64
    };
    projection.insert("total_llm_records".into(), serde_json::json!(total_records));
    projection.insert("total_cost_usd".into(), serde_json::json!(total_cost));
    projection.insert("chunks_covered_by_5200_at_measured_rate".into(),
        serde_json::json!(if blended_per_chunk > 0.0 { 5200.0 / blended_per_chunk } else { 0.0 }));
    projection.insert("claim_5200_usd".into(), serde_json::json!(5200.0));

    // ---- G6: SC low vs medium ----
    let mut sc_low_score = FamScore::default();
    let mut sc_med_score = FamScore::default();
    for rec in state.records.iter().filter(|r| r.family == "SC") {
        if let Some(Some(m)) = g1_parsed.get(&format!("g1-{}", rec.rid)) {
            score_record(m, rec, &baseline, &corpus, &mut sc_low_score);
        }
        if let Some(Some(m)) = g6_parsed.get(&format!("g6m-{}", rec.rid)) {
            score_record(m, rec, &baseline, &corpus, &mut sc_med_score);
        }
    }

    // ---- Dedupe summary (rate computed above for the projection) ----
    let dedupe = serde_json::json!({
        "pilot_records": all_recs.len(),
        "duplicate_rate": dedupe_rate,
    });

    // ---- G3b: self-hosted Spot equivalent from measured tokens ----
    // Instance-hour model (g6e.12xlarge, vLLM gpt-oss-120b MXFP4):
    // prefill 35k tok/s, decode 7k tok/s aggregate. Seconds/record
    // from the non-SC low arm (SC medium is <1% of records).
    let spot = {
        let sec_per_rec = nonsc_tokens.in_mean / 35_000.0 + nonsc_tokens.out_mean / 7_000.0;
        let mut rates = serde_json::Map::new();
        for price in [3.5f64, 4.25, 5.0] {
            let per_rec = sec_per_rec / 3600.0 * price;
            rates.insert(
                format!("usd_{price:.2}_per_hour"),
                serde_json::json!({
                    "usd_per_record": per_rec,
                    "corpus_usd": per_rec * total_records,
                }),
            );
        }
        let mut walls = serde_json::Map::new();
        for fleet in [1u64, 4, 8, 16] {
            walls.insert(
                format!("fleet_{fleet}"),
                serde_json::json!(total_records * sec_per_rec / 3600.0 / fleet as f64),
            );
        }
        serde_json::json!({
            "model": "g6e.12xlarge vLLM gpt-oss-120b MXFP4, prefill 35k tok/s, decode 7k tok/s",
            "seconds_per_record": sec_per_rec,
            "rates": rates,
            "wall_hours_by_fleet": walls,
            "bedrock_batch_corpus_usd": total_cost,
        })
    };

    // ---- G7: group-8 F1 vs group-5 on shared golden chunks ----
    let g7_tokens = token_stats(&g7_outputs, &g7_parsed);
    let g7_report = {
        let golden_chunks: HashSet<&str> = state
            .records
            .iter()
            .flat_map(|r| r.chunk_ids.iter().map(|c| c.as_str()))
            .collect();
        // Score group-8 outputs restricted to golden chunks.
        let mut g8_score = FamScore::default();
        let mut covered: HashSet<String> = HashSet::new();
        for rec in &state.g7_records {
            let Some(Some(m)) = g7_parsed.get(&format!("g7-{}", rec.rid)) else { continue };
            let sub = Record {
                rid: rec.rid.clone(),
                family: rec.family.clone(),
                doc_id: rec.doc_id.clone(),
                title: rec.title.clone(),
                chunk_ids: rec
                    .chunk_ids
                    .iter()
                    .filter(|c| golden_chunks.contains(c.as_str()))
                    .cloned()
                    .collect(),
                texts: rec
                    .chunk_ids
                    .iter()
                    .zip(rec.texts.iter())
                    .filter(|(c, _)| golden_chunks.contains(c.as_str()))
                    .map(|(_, t)| t.clone())
                    .collect(),
            };
            // Item ids in the group-8 output index the FULL record;
            // score_record indexes by position in sub.chunk_ids, so
            // remap items to the sub-record positions first.
            let mut remapped = Merged { items: Vec::new() };
            for (pos, cid) in rec.chunk_ids.iter().enumerate() {
                if !golden_chunks.contains(cid.as_str()) {
                    continue;
                }
                covered.insert(cid.clone());
                let sub_pos = sub.chunk_ids.iter().position(|c| c == cid).unwrap_or(0);
                if let Some(it) = m.items.iter().find(|it| it.id == format!("c{}", pos + 1)) {
                    remapped.items.push(Item {
                        id: format!("c{}", sub_pos + 1),
                        e: it.e.clone(),
                        r: it.r.clone(),
                        kw: it.kw.clone(),
                        q: it.q.clone(),
                    });
                }
            }
            if !sub.chunk_ids.is_empty() {
                score_record(&remapped, &sub, &baseline, &corpus, &mut g8_score);
            }
        }
        // Group-5 score on the same covered chunks (from the low arm).
        let mut g5_score = FamScore::default();
        for rec in &state.records {
            let Some(Some(m)) = g1_parsed.get(&format!("g1-{}", rec.rid)) else { continue };
            let keep: Vec<usize> = rec
                .chunk_ids
                .iter()
                .enumerate()
                .filter(|(_, c)| covered.contains(*c))
                .map(|(i, _)| i)
                .collect();
            if keep.is_empty() {
                continue;
            }
            let sub = Record {
                rid: rec.rid.clone(),
                family: rec.family.clone(),
                doc_id: rec.doc_id.clone(),
                title: rec.title.clone(),
                chunk_ids: keep.iter().map(|&i| rec.chunk_ids[i].clone()).collect(),
                texts: keep.iter().map(|&i| rec.texts[i].clone()).collect(),
            };
            let mut remapped = Merged { items: Vec::new() };
            for (sub_pos, &pos) in keep.iter().enumerate() {
                if let Some(it) = m.items.iter().find(|it| it.id == format!("c{}", pos + 1)) {
                    remapped.items.push(Item {
                        id: format!("c{}", sub_pos + 1),
                        e: it.e.clone(),
                        r: it.r.clone(),
                        kw: it.kw.clone(),
                        q: it.q.clone(),
                    });
                }
            }
            score_record(&remapped, &sub, &baseline, &corpus, &mut g5_score);
        }
        let g8_records = total_records * (CHUNKS_PER_RECORD as f64 / 8.0);
        let g8_cost = g8_records * (g7_tokens.in_mean * PRICE_IN + g7_tokens.out_mean * PRICE_OUT) / 1e6;
        serde_json::json!({
            "records_submitted": state.g7_records.len(),
            "golden_chunks_covered": covered.len(),
            "group8_score_shared_chunks": score_json(&g8_score),
            "group5_score_shared_chunks": score_json(&g5_score),
            "tokens": serde_json::to_value(&g7_tokens).unwrap(),
            "projected_records_group8": g8_records,
            "projected_batch_usd_group8": g8_cost,
            "projected_batch_usd_group5": total_cost,
        })
    };

    // ---- G5 ablation ----
    let g5 = run_ablation(&cfg, &corpus).await?;

    // ---- Cost caps (JISHAN 2026-12-02): inference ≤ $6,700, all-in ≤ $8,500 ----
    // OCR line: measured by the OCR bench arm when its report exists
    // in S3; otherwise the $925 planning figure, flagged as such.
    let (ocr_usd, ocr_source) = {
        let s3cfg = cfg.s3.clone().expect("s3 configured");
        let s3 = S3Source::connect(&s3cfg.bucket, &s3cfg.region).await?;
        match s3.with_bucket(REPORT_BUCKET).download("_bootstrap/jv-gates/ocr/report.json").await {
            Ok(bytes) => {
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                (
                    v.get("corpus_ocr_usd_with_triage").and_then(|x| x.as_f64()).unwrap_or(925.0),
                    "measured (OCR bench arm, with Tesseract triage)",
                )
            }
            Err(_) => (925.0, "planning figure (OCR bench arm not yet run)"),
        }
    };
    let caps = {
        let (inf_cap, allin_cap) = (6700.0f64, 8500.0f64);
        let embed_usd = 116.0;
        let buffer_usd = 786.0;
        let spot_mid = spot["rates"]["usd_4.25_per_hour"]["corpus_usd"].as_f64().unwrap_or(0.0);
        let g8_cost = g7_report["projected_batch_usd_group8"].as_f64().unwrap_or(0.0);
        let verdict = |inference: f64| {
            let allin = inference + ocr_usd + embed_usd + buffer_usd;
            serde_json::json!({
                "inference_usd": inference,
                "inference_cap": inf_cap,
                "inference_pass": inference <= inf_cap,
                "inference_overage": (inference - inf_cap).max(0.0),
                "allin_usd": allin,
                "allin_cap": allin_cap,
                "allin_pass": allin <= allin_cap,
                "allin_overage": (allin - allin_cap).max(0.0),
                "pass": inference <= inf_cap && allin <= allin_cap,
            })
        };
        // Output-token ceiling that fits the inference cap at the
        // measured record count + input tokens (Bedrock pricing).
        let out_ceiling = if total_records > 0.0 {
            (inf_cap / total_records * 1e6 - nonsc_tokens.in_mean * PRICE_IN) / PRICE_OUT
        } else {
            0.0
        };
        let mut envelopes = serde_json::Map::new();
        for (fam, _) in CORPUS_CHUNKS {
            let fam_records = projection[fam]["llm_records"].as_f64().unwrap_or(0.0);
            let fam_cost = projection[fam]["cost_usd"].as_f64().unwrap_or(0.0);
            envelopes.insert(fam.to_string(), serde_json::json!({
                "records": fam_records,
                "record_share": if total_records > 0.0 { fam_records / total_records } else { 0.0 },
                "envelope_usd": if total_records > 0.0 { inf_cap * fam_records / total_records } else { 0.0 },
                "projected_bedrock_usd": fam_cost,
            }));
        }
        serde_json::json!({
            "caps": {"inference_usd": inf_cap, "allin_usd": allin_cap},
            "components": {"ocr_usd": ocr_usd, "ocr_source": ocr_source, "embed_spot_usd": embed_usd, "buffer_usd": buffer_usd},
            "bedrock_route": verdict(total_cost),
            "spot_route_mid_4_25": verdict(spot_mid),
            "group8_bedrock_route": verdict(g8_cost),
            "output_token_ceiling_for_cap_bedrock": out_ceiling,
            "measured_out_mean": nonsc_tokens.out_mean,
            "family_envelopes": envelopes,
        })
    };

    let gate_spend = g1_tokens.cost_usd + g6_tokens.cost_usd + g5q_tokens.cost_usd + g7_tokens.cost_usd;
    let report = serde_json::json!({
        "run_id": state.run_id,
        "max_tokens": MAX_TOKENS,
        "gate_spend_usd": gate_spend,
        "g1_quality_overall": score_json(&overall),
        "g1_quality_by_family": g1_families,
        "g1_quality_production_arm": {
            "overall": score_json(&prod_overall),
            "by_family": prod_families,
        },
        "g2_completeness": g2,
        "g3_tokens": {
            "g1_low_all": serde_json::to_value(&g1_tokens).unwrap(),
            "sc_low": serde_json::to_value(&sc_low_tokens).unwrap(),
            "sc_medium": serde_json::to_value(&g6_tokens).unwrap(),
            "nonsc_low": serde_json::to_value(&nonsc_tokens).unwrap(),
            "g5q_variant": serde_json::to_value(&g5q_tokens).unwrap(),
            "target_band_out_per_record": [1100, 1400],
            "projection": projection,
            "spot_equivalent": spot,
        },
        "g4_strip": g4_strip,
        "g4_boilerplate_records": g4_boiler,
        "g4_regex_citations": g4_cites,
        "g5_ablation": g5,
        "g6_sc_effort": {
            "low": score_json(&sc_low_score),
            "medium": score_json(&sc_med_score),
        },
        "g7_group8": g7_report,
        "dedupe": dedupe,
        "cost_caps": caps,
    });

    std::fs::write(out_dir.join("report.json"), serde_json::to_string_pretty(&report).unwrap())
        .map_err(|e| Error::Other(anyhow::anyhow!("write report: {e}")))?;
    std::fs::write(
        out_dir.join("samples.json"),
        serde_json::to_string_pretty(&serde_json::json!({"stripped_samples": stripped_samples})).unwrap(),
    )
    .map_err(|e| Error::Other(anyhow::anyhow!("write samples: {e}")))?;

    // Raw outputs in scorer format (score_outputs.py consumes these;
    // the Spot vLLM arm emits the same shape).
    let write_outputs = |name: &str, outs: &[BatchOutput]| -> Result<()> {
        let mut buf = String::new();
        for o in outs {
            buf.push_str(
                &serde_json::to_string(&serde_json::json!({
                    "record_id": o.record_id,
                    "text": o.text,
                    "error": o.error,
                    "input_tokens": o.input_tokens,
                    "output_tokens": o.output_tokens,
                }))
                .unwrap(),
            );
            buf.push('\n');
        }
        std::fs::write(out_dir.join(name), buf)
            .map_err(|e| Error::Other(anyhow::anyhow!("write {name}: {e}")))
    };
    write_outputs("g1_outputs.jsonl", &g1_outputs)?;
    write_outputs("g6_outputs.jsonl", &g6_outputs)?;
    write_outputs("g5q_outputs.jsonl", &g5q_outputs)?;
    write_outputs("g7_outputs.jsonl", &g7_outputs)?;

    let s3cfg = cfg.s3.clone().expect("s3 configured");
    let s3 = S3Source::connect(&s3cfg.bucket, &s3cfg.region).await?;
    let up = s3.with_bucket(REPORT_BUCKET);
    for name in ["report.json", "samples.json", "g1_outputs.jsonl", "g6_outputs.jsonl", "g5q_outputs.jsonl", "g7_outputs.jsonl"] {
        let bytes = std::fs::read(out_dir.join(name))
            .map_err(|e| Error::Other(anyhow::anyhow!("read {name}: {e}")))?;
        up.put(&format!("_bootstrap/jv-gates/{}/{name}", state.run_id), bytes).await?;
    }
    println!("REPORT_UPLOADED s3://{REPORT_BUCKET}/_bootstrap/jv-gates/{}/", state.run_id);
    println!("gate_spend_usd={gate_spend:.2}");
    Ok(0)
}

/// Early checkpoint: export the golden set (500 five-chunk records +
/// pilot baseline outputs for the same chunks) so any backend arm —
/// Bedrock Batch here, Spot vLLM separately — scores against the
/// identical set via score_outputs.py.
async fn cmd_export(out_dir: &Path) -> Result<()> {
    let cfg = Config::from_env()?;
    let corpus = load_corpus().await?;
    let baseline = load_baseline().await?;
    let records = sample_records(&corpus, RECORDS_PER_FAMILY);
    let row_by_id: HashMap<&str, &Row> = corpus.rows.iter().map(|r| (r.id.as_str(), r)).collect();

    std::fs::create_dir_all(out_dir).map_err(|e| Error::Other(anyhow::anyhow!("mkdir: {e}")))?;
    let mut golden = String::new();
    let mut base = String::new();
    let (mut n_chunks, mut n_with_base) = (0usize, 0usize);
    for rec in &records {
        golden.push_str(
            &serde_json::to_string(&serde_json::json!({
                "rid": rec.rid, "family": rec.family, "doc_id": rec.doc_id,
                "title": rec.title, "chunk_ids": rec.chunk_ids, "texts": rec.texts,
            }))
            .unwrap(),
        );
        golden.push('\n');
        for cid in &rec.chunk_ids {
            n_chunks += 1;
            let b = baseline.get(cid);
            let entities: Vec<serde_json::Value> = b
                .map(|bb| {
                    let mut v: Vec<serde_json::Value> = bb
                        .entities
                        .iter()
                        .map(|n| serde_json::json!({"name": n, "kind": bb.entity_kinds.get(n).cloned().unwrap_or_default()}))
                        .collect();
                    v.sort_by(|a, b2| a["name"].as_str().cmp(&b2["name"].as_str()));
                    v
                })
                .unwrap_or_default();
            let relations: Vec<serde_json::Value> = b
                .map(|bb| {
                    let mut v: Vec<serde_json::Value> =
                        bb.relations.iter().map(|(s, o)| serde_json::json!([s, o])).collect();
                    v.sort_by(|a, b2| a.to_string().cmp(&b2.to_string()));
                    v
                })
                .unwrap_or_default();
            if !entities.is_empty() || !relations.is_empty() {
                n_with_base += 1;
            }
            let kw: Vec<String> = row_by_id
                .get(cid.as_str())
                .and_then(|r| r.aug_keywords.clone())
                .map(|k| k.split(',').map(norm_name).filter(|s| !s.is_empty()).collect())
                .unwrap_or_default();
            base.push_str(
                &serde_json::to_string(&serde_json::json!({
                    "chunk_id": cid, "family": rec.family, "doc_id": rec.doc_id,
                    "entities": entities, "relations": relations, "kw": kw,
                }))
                .unwrap(),
            );
            base.push('\n');
        }
    }
    std::fs::write(out_dir.join("golden_records.jsonl"), &golden)
        .map_err(|e| Error::Other(anyhow::anyhow!("write golden: {e}")))?;
    std::fs::write(out_dir.join("baseline_outputs.jsonl"), &base)
        .map_err(|e| Error::Other(anyhow::anyhow!("write baseline: {e}")))?;

    let s3cfg = cfg.s3.clone().expect("s3 configured");
    let s3 = S3Source::connect(&s3cfg.bucket, &s3cfg.region).await?;
    let up = s3.with_bucket(REPORT_BUCKET);
    up.put("_bootstrap/jv-gates/golden/golden_records.jsonl", golden.into_bytes()).await?;
    up.put("_bootstrap/jv-gates/golden/baseline_outputs.jsonl", base.into_bytes()).await?;
    println!(
        "EXPORTED records={} chunks={} chunks_with_baseline={} -> s3://{REPORT_BUCKET}/_bootstrap/jv-gates/golden/",
        records.len(), n_chunks, n_with_base
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// OCR bench arm: Surya batched throughput + Tesseract triage share
// ---------------------------------------------------------------------------

fn run_cmd(cmd: &str, args: &[&str], envs: &[(String, String)]) -> Result<(bool, String, String)> {
    let mut c = std::process::Command::new(cmd);
    c.args(args);
    for (k, v) in envs {
        c.env(k, v);
    }
    let out = c
        .output()
        .map_err(|e| Error::Other(anyhow::anyhow!("spawn {cmd}: {e}")))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    ))
}

fn unique_dir(base: &Path, tag: &str) -> Result<PathBuf> {
    // Unique temp dir per render (29788b8 behaviour): never reuse a
    // shared path across parallel renders.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = base.join(format!("{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| Error::Other(anyhow::anyhow!("mkdir {dir:?}: {e}")))?;
    Ok(dir)
}

#[derive(Debug, Serialize, Deserialize)]
struct OcrDoc {
    key: String,
    bucket: String,
    family: String,
    pages: usize,
    text_chars: usize,
    page_images: Vec<String>,
}

async fn cmd_ocr_prep(out_dir: &Path) -> Result<()> {
    let cfg = Config::from_env()?;
    let s3cfg = cfg.s3.clone().expect("s3 configured");
    let s3 = S3Source::connect(&s3cfg.bucket, &s3cfg.region).await?;

    // Pilot queue (bounded prefixes) from S3 enum staging:
    // {bucket, queue: [{prefix, docs, bytes}]}. List keys under a
    // deterministic prefix sample to reconstruct pilot keys.
    let enum_s3 = s3.with_bucket(REPORT_BUCKET);
    let enum_keys = enum_s3.list_keys("_bootstrap/jv-enum/").await?;
    let mut queue: Vec<(String, String)> = Vec::new(); // (bucket, key)
    for qkey in enum_keys.iter().filter(|k| k.ends_with(".json")) {
        let Ok(bytes) = enum_s3.download(qkey).await else { continue };
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let bucket = v.get("bucket").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let entries = v
            .get("queue")
            .and_then(|q| q.as_array())
            .cloned()
            .unwrap_or_else(|| v.as_array().cloned().unwrap_or_default());
        if bucket.is_empty() || entries.is_empty() {
            println!("queue {qkey}: unrecognized shape, skipping");
            continue;
        }
        let bucket_s3 = s3.with_bucket(&bucket);
        // Stride across prefixes (the pilot's bounded prefixes were
        // spread over the queue, not the first ones) and take a few
        // keys per prefix for corpus representativeness.
        let pstride = (entries.len() / 120).max(1);
        let mut collected = 0usize;
        for e in entries.iter().step_by(pstride) {
            if collected >= 600 {
                break;
            }
            if let Some(prefix) = e.get("prefix").and_then(|x| x.as_str()) {
                let Ok(keys) = bucket_s3.list_keys(prefix).await else { continue };
                for k in keys.into_iter().take(8) {
                    if k.to_lowercase().ends_with(".pdf") {
                        queue.push((bucket.clone(), k));
                        collected += 1;
                    }
                }
            } else if let Some(key) = e.get("key").and_then(|x| x.as_str()) {
                queue.push((bucket.clone(), key.to_string()));
                collected += 1;
            }
        }
        println!("queue {qkey}: bucket={bucket} collected={collected} cumulative={}", queue.len());
    }
    if queue.is_empty() {
        return err("no pilot queue keys reconstructed from _bootstrap/jv-enum/");
    }

    // Ingested source URIs from PG.
    let pg = connect_pg(&env_req("DATABASE_URL")?).await?;
    let drows = pg
        .query("SELECT source_uri FROM documents WHERE source_uri LIKE 's3://%'", &[])
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("documents source_uri: {e}")))?;
    let mut ingested: HashSet<String> = HashSet::new();
    for r in drows {
        ingested.insert(r.get::<_, String>(0));
    }

    // OCR-share sample: deterministic stride over the queue.
    let ocr_root = out_dir.join("ocr");
    std::fs::create_dir_all(&ocr_root).map_err(|e| Error::Other(anyhow::anyhow!("mkdir ocr: {e}")))?;
    let stride = (queue.len() / 300).max(1);
    let mut sample: Vec<(String, String)> = queue.iter().step_by(stride).take(300).cloned().collect();

    // Tribunal sample: the tribunal queue file never reached S3
    // staging, so derive bounded prefixes from pilot-ingested
    // tribunal URIs and stride-sample keys under them.
    let trib_bucket = "indian-tribunal-judgments-lex-149";
    let mut trib_dirs: Vec<String> = ingested
        .iter()
        .filter_map(|u| u.strip_prefix(&format!("s3://{trib_bucket}/")))
        .filter_map(|k| k.rsplit_once('/').map(|(d, _)| format!("{d}/")))
        .collect();
    trib_dirs.sort();
    trib_dirs.dedup();
    let mut trib_sample: Vec<(String, String)> = Vec::new();
    if !trib_dirs.is_empty() {
        let dstride = (trib_dirs.len() / 12).max(1);
        for dir in trib_dirs.iter().step_by(dstride).take(12) {
            if let Ok(keys) = s3.with_bucket(trib_bucket).list_keys(dir).await {
                let pdfs: Vec<&String> = keys.iter().filter(|k| k.to_lowercase().ends_with(".pdf")).collect();
                let kstride = (pdfs.len() / 8).max(1);
                for k in pdfs.iter().step_by(kstride).take(8) {
                    trib_sample.push((trib_bucket.to_string(), (*k).clone()));
                }
            }
        }
    }
    println!("tribunal sample: {} dirs -> {} keys", trib_dirs.len(), trib_sample.len());
    let share_n = sample.len() + trib_sample.len();
    sample.append(&mut trib_sample);

    // Missing docs appended (pilot failures — the OCR-routed set).
    let mut missing: Vec<(String, String)> = queue
        .iter()
        .filter(|(b, k)| !ingested.contains(&format!("s3://{b}/{k}")))
        .take(240)
        .cloned()
        .collect();
    sample.append(&mut missing);

    let mut docs: Vec<OcrDoc> = Vec::new();
    let (mut sampled, mut sampled_no_text) = (0usize, 0usize);
    let mut fam_sampled: HashMap<String, (usize, usize)> = HashMap::new(); // family -> (sampled, no_text)
    let stride_n = share_n;
    for (si, (bucket, key)) in sample.iter().enumerate() {
        let in_stride_sample = si < stride_n;
        let _is_missing = !ingested.contains(&format!("s3://{bucket}/{key}"));
        let fam = if bucket.contains("supreme-court") {
            "SC"
        } else if bucket.contains("high-court") {
            "HC"
        } else if bucket.contains("lexagent") {
            "Acts"
        } else {
            "Trib"
        }
        .to_string();
        let Ok(pdf) = s3.with_bucket(bucket).download(key).await else { continue };
        if pdf.len() < 5 || &pdf[..4] != b"%PDF" {
            continue;
        }
        let work = unique_dir(&ocr_root, "prep")?;
        let pdf_path = work.join("doc.pdf");
        std::fs::write(&pdf_path, &pdf).map_err(|e| Error::Other(anyhow::anyhow!("write pdf: {e}")))?;
        let (ok, txt, _) = run_cmd("pdftotext", &[pdf_path.to_str().unwrap_or(""), "-"], &[])?;
        let text_chars = if ok { txt.chars().filter(|c| !c.is_whitespace()).count() } else { 0 };
        let (_, info, _) = run_cmd("pdfinfo", &[pdf_path.to_str().unwrap_or("")], &[])?;
        let pages: usize = info
            .lines()
            .find_map(|l| l.strip_prefix("Pages:").and_then(|v| v.trim().parse().ok()))
            .unwrap_or(0);
        // OCR-share: every successfully probed stride-sample doc
        // counts (at corpus scale ~all keys are un-ingested, so
        // ingest state cannot define the sample; text-layer yield
        // is measured directly). The appended missing-set docs only
        // enrich the OCR bench page set.
        if in_stride_sample {
            sampled += 1;
            if text_chars < 100 {
                sampled_no_text += 1;
            }
            let e = fam_sampled.entry(fam.clone()).or_insert((0, 0));
            e.0 += 1;
            if text_chars < 100 {
                e.1 += 1;
            }
        }
        // OCR candidate: ~zero text layer. Render up to 12 pages.
        if text_chars < 100 && pages > 0 && docs.len() < 40 {
            let render_dir = unique_dir(&ocr_root, "render")?;
            let prefix = render_dir.join("p");
            let (rok, _, rerr) = run_cmd(
                "pdftoppm",
                &["-png", "-r", "200", "-l", "12", pdf_path.to_str().unwrap_or(""), prefix.to_str().unwrap_or("")],
                &[],
            )?;
            if !rok {
                println!("render failed for {key}: {}", rerr.chars().take(200).collect::<String>());
                continue;
            }
            let mut imgs: Vec<String> = std::fs::read_dir(&render_dir)
                .map_err(|e| Error::Other(anyhow::anyhow!("readdir render: {e}")))?
                .filter_map(|e| e.ok().map(|e| e.path().to_string_lossy().to_string()))
                .filter(|p| p.ends_with(".png"))
                .collect();
            imgs.sort();
            if !imgs.is_empty() {
                docs.push(OcrDoc {
                    key: key.clone(),
                    bucket: bucket.clone(),
                    family: fam,
                    pages,
                    text_chars,
                    page_images: imgs,
                });
            }
        }
        let _ = std::fs::remove_dir_all(&work);
    }
    let family_shares: serde_json::Map<String, serde_json::Value> = fam_sampled
        .iter()
        .map(|(f, (s, n))| {
            (
                f.clone(),
                serde_json::json!({
                    "sampled": s, "no_text": n,
                    "share": if *s > 0 { *n as f64 / *s as f64 } else { 0.0 },
                }),
            )
        })
        .collect();
    let manifest = serde_json::json!({
        "sampled_docs": sampled,
        "sampled_no_text": sampled_no_text,
        "ocr_share_estimate": if sampled > 0 { sampled_no_text as f64 / sampled as f64 } else { 0.0 },
        "family_shares": family_shares,
        "ocr_docs": docs,
    });
    std::fs::write(ocr_root.join("ocr_manifest.json"), serde_json::to_string_pretty(&manifest).unwrap())
        .map_err(|e| Error::Other(anyhow::anyhow!("write ocr manifest: {e}")))?;
    println!(
        "OCR_PREP sampled={sampled} no_text={sampled_no_text} ocr_docs={} pages_rendered={}",
        docs.len(),
        docs.iter().map(|d| d.page_images.len()).sum::<usize>()
    );
    Ok(())
}

fn surya_env(parallel: usize) -> Vec<(String, String)> {
    // Mirror tools/ocr/surya_sidecar.sh env wiring.
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/hatch".to_string());
    let mut envs: Vec<(String, String)> = vec![
        ("HF_HUB_OFFLINE".into(), "1".into()),
        ("NO_PROXY".into(), "localhost,127.0.0.1".into()),
        ("no_proxy".into(), "localhost,127.0.0.1".into()),
        ("SURYA_INFERENCE_TIMEOUT_SECONDS".into(), "3600".into()),
        ("SURYA_INFERENCE_PARALLEL".into(), parallel.to_string()),
        ("http_proxy".into(), String::new()),
        ("https_proxy".into(), String::new()),
        ("HTTP_PROXY".into(), String::new()),
        ("HTTPS_PROXY".into(), String::new()),
    ];
    let llama = format!("{home}/workspace/tools/llama.cpp/llama-b11751/llama-server");
    let llama_alt = format!("{home}/workspace/tools/llama.cpp/llama-b12903/llama-server");
    for cand in [llama, llama_alt] {
        if Path::new(&cand).exists() {
            envs.push(("LLAMA_CPP_BINARY".into(), cand));
            envs.push(("SURYA_INFERENCE_BACKEND".into(), "llamacpp".into()));
            break;
        }
    }
    let snap_root = format!("{home}/.cache/huggingface/hub/models--datalab-to--surya-ocr-2-gguf/snapshots");
    if let Ok(rd) = std::fs::read_dir(&snap_root) {
        for e in rd.flatten() {
            let gguf = e.path().join("surya-2.gguf");
            let mmproj = e.path().join("surya-2-mmproj.gguf");
            if gguf.exists() {
                envs.push(("SURYA_GGUF_LOCAL_MODEL_PATH".into(), gguf.to_string_lossy().to_string()));
            }
            if mmproj.exists() {
                envs.push(("SURYA_GGUF_LOCAL_MMPROJ_PATH".into(), mmproj.to_string_lossy().to_string()));
            }
        }
    }
    let bench_bin = format!("{home}/workspace/ocr-bench/bench-env/bin");
    if Path::new(&bench_bin).exists() {
        let path = std::env::var("PATH").unwrap_or_default();
        envs.push(("PATH".into(), format!("{bench_bin}:{path}")));
    }
    envs
}

fn vram_used_mib() -> u64 {
    let Ok((ok, out, _)) = run_cmd("nvidia-smi", &["--query-gpu=memory.used", "--format=csv,noheader,nounits"], &[]) else {
        return 0;
    };
    if !ok {
        return 0;
    }
    out.trim().lines().next().and_then(|l| l.trim().parse().ok()).unwrap_or(0)
}

/// Surya 0.22 results.json: {image_name: [{page, blocks:[{html}]}]}
/// (one file per input directory, one entry per image). Returns
/// image_name -> extracted text for entries that produced blocks.
fn surya_texts_by_image(results_json: &Path) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let Ok(bytes) = std::fs::read(results_json) else { return out };
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    if let Some(obj) = v.as_object() {
        for (img, pages) in obj {
            let pages = pages.as_array().cloned().unwrap_or_else(|| vec![pages.clone()]);
            let mut text = String::new();
            for page in pages {
                if let Some(blocks) = page.get("blocks").and_then(|b| b.as_array()) {
                    for b in blocks {
                        let raw = b.get("html").and_then(|h| h.as_str()).unwrap_or("");
                        let mut t = String::new();
                        let mut in_tag = false;
                        for c in raw.chars() {
                            match c {
                                '<' => in_tag = true,
                                '>' => in_tag = false,
                                _ if !in_tag => t.push(c),
                                _ => {}
                            }
                        }
                        text.push_str(t.trim());
                        text.push('\n');
                    }
                } else if let Some(lines) = page.get("text_lines").and_then(|b| b.as_array()) {
                    for l in lines {
                        if let Some(t) = l.get("text").and_then(|x| x.as_str()) {
                            text.push_str(t.trim());
                            text.push('\n');
                        }
                    }
                }
            }
            out.insert(img.clone(), text);
        }
    }
    out
}

async fn cmd_ocr_bench(out_dir: &Path) -> Result<()> {
    let cfg = Config::from_env()?;
    let ocr_root = out_dir.join("ocr");
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(ocr_root.join("ocr_manifest.json"))
            .map_err(|e| Error::Other(anyhow::anyhow!("read ocr manifest (run ocr-prep first): {e}")))?,
    )
    .map_err(|e| Error::Other(anyhow::anyhow!("parse ocr manifest: {e}")))?;
    let docs: Vec<OcrDoc> = serde_json::from_value(manifest["ocr_docs"].clone()).unwrap_or_default();
    let pages: Vec<String> = docs.iter().flat_map(|d| d.page_images.clone()).collect();
    if pages.is_empty() {
        return err("no rendered OCR pages in manifest");
    }
    println!("ocr bench: {} docs, {} pages", docs.len(), pages.len());

    // Tesseract triage pass.
    let tess_available = run_cmd("tesseract", &["--version"], &[]).map(|(ok, _, _)| ok).unwrap_or(false);
    let mut tess: HashMap<String, (f64, usize, String)> = HashMap::new(); // page -> (mean_conf, chars, text)
    if tess_available {
        for p in &pages {
            let (ok, tsv, _) = run_cmd("tesseract", &[p, "stdout", "--psm", "6", "tsv"], &[])?;
            if !ok {
                continue;
            }
            let (mut conf_sum, mut conf_n, mut chars, mut text) = (0.0f64, 0usize, 0usize, String::new());
            for line in tsv.lines().skip(1) {
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() >= 12 {
                    if let Ok(c) = cols[10].parse::<f64>() {
                        if c >= 0.0 {
                            conf_sum += c;
                            conf_n += 1;
                        }
                    }
                    let w = cols[11].trim();
                    if !w.is_empty() {
                        chars += w.chars().count();
                        text.push_str(w);
                        text.push(' ');
                    }
                }
            }
            tess.insert(p.clone(), (if conf_n > 0 { conf_sum / conf_n as f64 } else { 0.0 }, chars, text));
        }
    }
    let triage_pass = |p: &str| -> bool {
        tess.get(p).map(|(conf, chars, _)| *conf >= 85.0 && *chars >= 200).unwrap_or(false)
    };
    let triage_share = if tess_available {
        pages.iter().filter(|p| triage_pass(p)).count() as f64 / pages.len() as f64
    } else {
        0.0
    };

    // Surya batched throughput: batches of 8/16/32 pages at a FIXED
    // 8 llama-server slots (higher slot counts die on the shared T4:
    // KV pressure beside the embed sidecar kills the server mid-run).
    // Fixed slots make the marginal pace between batches meaningful.
    // Each batch retries once if incomplete.
    let mut surya_runs = Vec::new();
    let mut surya_texts: HashMap<String, String> = HashMap::new();
    for batch in [8usize, 16, 32] {
        let take: Vec<&String> = pages.iter().take(batch).collect();
        if take.is_empty() {
            continue;
        }
        let mut attempt = 0usize;
        let (mut ok, mut se, mut secs, mut done_pages, mut vram_before, mut vram_after) =
            (false, String::new(), 0.0f64, 0usize, 0u64, 0u64);
        loop {
            attempt += 1;
            let work = unique_dir(&ocr_root, &format!("surya{batch}"))?;
        let indir = work.join("in");
        std::fs::create_dir_all(&indir).map_err(|e| Error::Other(anyhow::anyhow!("mkdir surya in: {e}")))?;
        for (i, p) in take.iter().enumerate() {
            std::fs::copy(p, indir.join(format!("p{i:03}.png")))
                .map_err(|e| Error::Other(anyhow::anyhow!("copy page: {e}")))?;
        }
        let outdir = work.join("out");
        vram_before = vram_used_mib();
        // A lingering llama-server from the previous batch makes the
        // next surya_ocr fail (port/GPU held). Clear it first.
        let _ = run_cmd("pkill", &["-f", "llama-server"], &[]);
        std::thread::sleep(std::time::Duration::from_secs(5));
        let t0 = std::time::Instant::now();
        let (ok_a, _so, se_a) = run_cmd(
            "surya_ocr",
            &[indir.to_str().unwrap_or(""), "--output_dir", outdir.to_str().unwrap_or("")],
            &surya_env(8),
        )?;
        ok = ok_a;
        se = se_a;
        secs = t0.elapsed().as_secs_f64();
        vram_after = vram_used_mib();
        done_pages = 0;
        if ok {
            // One results.json per input dir; entries keyed by image
            // filename (pNNN.png) — attribute by filename index.
            let mut results: Vec<PathBuf> = Vec::new();
            let mut stack = vec![outdir.clone()];
            while let Some(d) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(&d) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if p.file_name().map(|n| n == "results.json").unwrap_or(false) {
                            results.push(p);
                        }
                    }
                }
            }
            for r in &results {
                for (img, text) in surya_texts_by_image(r) {
                    let stem = img.trim_end_matches(".png");
                    if let Some(idx) = stem.strip_prefix('p').and_then(|s| s.parse::<usize>().ok()) {
                        if let Some(orig) = take.get(idx) {
                            if !text.trim().is_empty() {
                                done_pages += 1;
                            }
                            surya_texts.insert((*orig).clone(), text);
                        }
                    }
                }
            }
        }
            if done_pages >= take.len() || attempt >= 2 {
                break;
            }
            println!("surya batch={batch} attempt={attempt} incomplete ({done_pages}/{}); retrying", take.len());
        }
        surya_runs.push(serde_json::json!({
            "batch": batch,
            "slots": 8,
            "attempts": attempt,
            "pages_attempted": take.len(),
            "pages_done": done_pages,
            "seconds": secs,
            "pages_per_sec": if secs > 0.0 { done_pages as f64 / secs } else { 0.0 },
            "ok": ok,
            "stderr_tail": se.chars().rev().take(300).collect::<String>().chars().rev().collect::<String>(),
            "vram_before_mib": vram_before,
            "vram_after_mib": vram_after,
        }));
        println!("surya batch={batch} done={done_pages}/{} secs={secs:.1}", take.len());
    }

    // Triage quality: on triage-passing pages, does Surya add anything?
    let (mut jac_sum, mut jac_n) = (0.0f64, 0usize);
    for p in &pages {
        if !triage_pass(p) {
            continue;
        }
        if let (Some((_, _, ttext)), Some(stext)) = (tess.get(p), surya_texts.get(p)) {
            let a: HashSet<String> = ttext.split_whitespace().map(norm_name).filter(|s| !s.is_empty()).collect();
            let b: HashSet<String> = stext.split_whitespace().map(norm_name).filter(|s| !s.is_empty()).collect();
            if !a.is_empty() && !b.is_empty() {
                jac_sum += a.intersection(&b).count() as f64 / a.union(&b).count() as f64;
                jac_n += 1;
            }
        }
    }

    // Corpus recompute. Steady-state (marginal) pace between the
    // smallest and largest batch runs excludes llama-server startup,
    // which a long-running fleet amortizes; corpus cost uses it.
    let best_pps = surya_runs
        .iter()
        .filter_map(|r| r["pages_per_sec"].as_f64())
        .fold(0.0f64, f64::max);
    let marginal_pps = {
        // Best pairwise marginal pace across consecutive ok runs
        // (a collapsed run with fewer done pages must not poison it).
        let ok_runs: Vec<&serde_json::Value> = surya_runs
            .iter()
            .filter(|r| r["pages_done"].as_u64().unwrap_or(0) > 0)
            .collect();
        let mut best = 0.0f64;
        for w in ok_runs.windows(2) {
            let dp = w[1]["pages_done"].as_f64().unwrap_or(0.0) - w[0]["pages_done"].as_f64().unwrap_or(0.0);
            let dt = w[1]["seconds"].as_f64().unwrap_or(0.0) - w[0]["seconds"].as_f64().unwrap_or(0.0);
            if dp > 0.0 && dt > 0.0 {
                best = best.max(dp / dt);
            }
        }
        best
    };
    let corpus_pps = if marginal_pps > 0.0 { marginal_pps } else { best_pps };
    let avg_pages: f64 = if docs.is_empty() {
        0.0
    } else {
        docs.iter().map(|d| d.pages as f64).sum::<f64>() / docs.len() as f64
    };
    let ocr_share = manifest["ocr_share_estimate"].as_f64().unwrap_or(0.029);
    let corpus_docs = 22_871_041.0f64;
    // Per-family corpus math: pooled share x pooled avg-pages is
    // meaningless when the OCR docs concentrate in one family
    // (measured: Acts 20.2%, HC/SC 0%). Tribunals share is
    // unmeasured (queue file absent from S3 staging) — carry the
    // pilot-pooled 2.9% as a flagged assumption for Trib only.
    let fam_corpus_docs: [(&str, f64); 4] = [
        ("SC", 43_678.0),
        ("Acts", 288_132.0),
        ("Trib", 3_145_795.0),
        ("HC", 19_393_436.0),
    ];
    let mut fam_breakdown = serde_json::Map::new();
    let (mut ocr_docs, mut corpus_pages) = (0.0f64, 0.0f64);
    for (fam, fdocs) in fam_corpus_docs {
        let share = manifest["family_shares"][fam]["share"].as_f64();
        let (share, basis) = match share {
            Some(s) => (s, "measured"),
            None => (0.029, "assumed_pilot_pooled_unmeasured"),
        };
        let fam_pages: Vec<f64> = docs.iter().filter(|d| d.family == fam).map(|d| d.pages as f64).collect();
        let fam_avg_pages = if fam_pages.is_empty() {
            avg_pages
        } else {
            fam_pages.iter().sum::<f64>() / fam_pages.len() as f64
        };
        let f_ocr_docs = fdocs * share;
        let f_pages = f_ocr_docs * fam_avg_pages;
        ocr_docs += f_ocr_docs;
        corpus_pages += f_pages;
        fam_breakdown.insert(
            fam.to_string(),
            serde_json::json!({
                "corpus_docs": fdocs, "share": share, "share_basis": basis,
                "avg_pages": fam_avg_pages, "ocr_docs": f_ocr_docs, "pages": f_pages,
            }),
        );
    }
    let gpu_hours = |pages_n: f64| if corpus_pps > 0.0 { pages_n / corpus_pps / 3600.0 } else { 0.0 };
    let hours_full = gpu_hours(corpus_pages);
    let hours_triage = gpu_hours(corpus_pages * (1.0 - triage_share));
    let report = serde_json::json!({
        "docs_measured": docs.len(),
        "pages_rendered": pages.len(),
        "avg_pages_per_ocr_doc": avg_pages,
        "ocr_share_estimate": ocr_share,
        "family_shares": manifest["family_shares"],
        "ocr_share_sampled_docs": manifest["sampled_docs"],
        "tesseract_available": tess_available,
        "triage_threshold": {"mean_conf_gte": 85.0, "chars_gte": 200},
        "triage_share": triage_share,
        "triage_vs_surya_token_jaccard_mean": if jac_n > 0 { jac_sum / jac_n as f64 } else { 0.0 },
        "triage_jaccard_n": jac_n,
        "surya_runs": surya_runs,
        "best_pages_per_sec": best_pps,
        "marginal_pages_per_sec": marginal_pps,
        "corpus_pages_per_sec_used": corpus_pps,
        "corpus": {
            "corpus_docs": corpus_docs,
            "ocr_docs": ocr_docs,
            "corpus_pages": corpus_pages,
            "family_breakdown": fam_breakdown,
            "gpu_hours_no_triage": hours_full,
            "gpu_hours_with_triage": hours_triage,
            "usd_g5xlarge_spot_0_69_no_triage": hours_full * 0.69,
            "usd_g5xlarge_spot_0_69_with_triage": hours_triage * 0.69,
            "pace_basis": "T4 llama.cpp GGUF measured on backend box (slow path); A10G factors below are unmeasured scenarios",
            "usd_with_triage_a10g_2x_scenario": hours_triage * 0.69 / 2.0,
            "usd_with_triage_a10g_3x_scenario": hours_triage * 0.69 / 3.0,
            "usd_fleet_shared_marginal_note": "co-scheduled in embed-fleet idle GPU slots: ~$0 marginal GPU cost; wall-clock only",
        },
        "corpus_ocr_usd_with_triage": hours_triage * 0.69,
        "planning_line_usd": 925.0,
    });
    std::fs::write(ocr_root.join("report.json"), serde_json::to_string_pretty(&report).unwrap())
        .map_err(|e| Error::Other(anyhow::anyhow!("write ocr report: {e}")))?;
    let s3cfg = cfg.s3.clone().expect("s3 configured");
    let s3 = S3Source::connect(&s3cfg.bucket, &s3cfg.region).await?;
    s3.with_bucket(REPORT_BUCKET)
        .put("_bootstrap/jv-gates/ocr/report.json", serde_json::to_string_pretty(&report).unwrap().into_bytes())
        .await?;
    println!("OCR_REPORT_UPLOADED best_pps={best_pps:.3} triage_share={triage_share:.3} corpus_usd_with_triage={:.2}", hours_triage * 0.69);
    Ok(())
}

/// Bedrock-independent gates: G4 strip/routing, G4b regex-vs-baseline
/// citation precision, dedupe rate, G5 #q ablation, and the measured
/// record-count projection with token ceilings for the caps. Runs
/// while Bedrock model access is blocked; collect recomputes the
/// same quantities alongside the LLM arms.
async fn cmd_local(out_dir: &Path) -> Result<()> {
    let cfg = Config::from_env()?;
    let corpus = load_corpus().await?;
    let baseline = load_baseline().await?;
    let strip_rules = StripRules::new();

    // G4: strip rates + samples (mirrors collect).
    let mut strip_by_fam: HashMap<String, (usize, usize, HashMap<String, usize>)> = HashMap::new();
    let mut stripped_samples: Vec<serde_json::Value> = Vec::new();
    let mut parents_sorted: Vec<&Row> = corpus.rows.iter().filter(|r| r.kind == RowKind::Parent).collect();
    parents_sorted.sort_by_key(|r| fnv(&r.id));
    for row in &parents_sorted {
        let fam = corpus.docs.get(&row.doc_id).map(|d| d.family.clone()).unwrap_or_default();
        let entry = strip_by_fam.entry(fam.clone()).or_default();
        entry.0 += 1;
        if let Some(reason) = strip_rules.classify(&row.text) {
            entry.1 += 1;
            *entry.2.entry(reason.to_string()).or_default() += 1;
            if stripped_samples.len() < 200 {
                stripped_samples.push(serde_json::json!({
                    "family": fam, "reason": reason, "doc_id": row.doc_id,
                    "chunk_id": row.id, "chars": row.text.chars().count(),
                    "text": row.text.chars().take(900).collect::<String>(),
                }));
            }
        }
    }
    let mut strip_rate_fam: HashMap<String, f64> = HashMap::new();
    let mut g4_strip = serde_json::Map::new();
    for (fam, (total, stripped, reasons)) in &strip_by_fam {
        let rate = if *total > 0 { *stripped as f64 / *total as f64 } else { 0.0 };
        strip_rate_fam.insert(fam.clone(), rate);
        g4_strip.insert(fam.clone(), serde_json::json!({
            "parents": total, "stripped": stripped, "strip_rate": rate, "reasons": reasons,
        }));
    }

    // Routing: pure-boilerplate record share.
    let all_recs = all_records(&corpus);
    let mut boiler: HashMap<String, (usize, usize)> = HashMap::new();
    for rec in &all_recs {
        let e = boiler.entry(rec.family.clone()).or_default();
        e.0 += 1;
        if rec.texts.iter().all(|t| strip_rules.classify(t).is_some()) {
            e.1 += 1;
        }
    }
    let mut boiler_share_fam: HashMap<String, f64> = HashMap::new();
    let mut g4_boiler = serde_json::Map::new();
    for (fam, (total, bp)) in &boiler {
        let share = if *total > 0 { *bp as f64 / *total as f64 } else { 0.0 };
        boiler_share_fam.insert(fam.clone(), share);
        g4_boiler.insert(fam.clone(), serde_json::json!({
            "records": total, "pure_boilerplate": bp, "share": share,
        }));
    }

    // G4b-local: regex citation targets vs pilot-baseline targets.
    let cite_rules = CiteRules::new();
    let baseline_targets = |rec: &Record| -> HashSet<String> {
        let mut blob = String::new();
        let mut out: HashSet<String> = HashSet::new();
        for cid in &rec.chunk_ids {
            if let Some(b) = baseline.get(cid) {
                for n in &b.entities {
                    blob.push_str(n);
                    blob.push('\n');
                    let nn = norm_name(n);
                    let kind = b.entity_kinds.get(n).cloned().unwrap_or_default();
                    if kind.eq_ignore_ascii_case("section") || nn.starts_with("section ") {
                        if let Some(num) = nn.split_whitespace().nth(1) {
                            out.insert(format!("sec:{num}"));
                        }
                    }
                    if nn.contains(" v ") {
                        out.insert(format!("case:{nn}"));
                    }
                }
                for (s, o) in &b.relations {
                    blob.push_str(s);
                    blob.push(' ');
                    blob.push_str(o);
                    blob.push('\n');
                }
            }
        }
        out.extend(cite_rules.targets(&blob));
        out
    };
    let mut g4_cites = serde_json::Map::new();
    for fam in ["Acts", "HC"] {
        let (mut tp, mut regex_n, mut base_n) = (0usize, 0usize, 0usize);
        let (mut missed, mut extra) = (Vec::new(), Vec::new());
        for rec in all_recs.iter().filter(|r| r.family == fam) {
            let regex_t = cite_rules.targets(&rec.texts.join("\n"));
            let base_t = baseline_targets(rec);
            tp += regex_t.intersection(&base_t).count();
            regex_n += regex_t.len();
            base_n += base_t.len();
            for t in base_t.difference(&regex_t) {
                if missed.len() < 15 { missed.push(t.clone()); }
            }
            for t in regex_t.difference(&base_t) {
                if extra.len() < 15 { extra.push(t.clone()); }
            }
        }
        let (p, r, f) = f1(tp, regex_n, base_n);
        g4_cites.insert(fam.to_string(), serde_json::json!({
            "regex_targets": regex_n, "baseline_targets": base_n, "tp": tp,
            "precision_vs_baseline": p, "recall_vs_baseline": r, "f1": f,
            "baseline_only_examples": missed, "regex_only_examples": extra,
            "note": "baseline = pilot single-chunk LLM extractions; collect recomputes vs merged-arm outputs",
        }));
    }

    // Dedupe rate (mirrors collect).
    let dedupe_rate = {
        let mut hashes: HashMap<u64, usize> = HashMap::new();
        for rec in &all_recs {
            let norm: String = rec
                .texts
                .join("\n")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            *hashes.entry(fnv(&norm)).or_default() += 1;
        }
        let dup_records: usize = hashes.values().map(|n| n - 1).sum();
        if all_recs.is_empty() { 0.0 } else { dup_records as f64 / all_recs.len() as f64 }
    };

    // Measured record projection + token ceilings vs caps.
    let fam_chunks = CORPUS_CHUNKS;
    let mut proj = serde_json::Map::new();
    let mut total_records = 0.0f64;
    for (fam, chunks) in fam_chunks {
        let strip = strip_rate_fam.get(fam).copied().unwrap_or(0.0);
        let routing = boiler_share_fam.get(fam).copied().unwrap_or(0.0);
        let records = chunks * (1.0 - strip) * (1.0 - routing) * (1.0 - dedupe_rate) / CHUNKS_PER_RECORD as f64;
        total_records += records;
        proj.insert(fam.to_string(), serde_json::json!({
            "chunks": chunks, "strip_rate": strip, "routing_share": routing,
            "records": records,
        }));
    }
    // Bedrock: cost/record = (in*0.0773 + out*0.3090)/1e6. Input
    // tokens estimated from golden records (prompt + 5 chunks);
    // ceiling = max mean output tokens fitting the $6,700 cap.
    let in_est = 2010.0f64;
    let bedrock_ceiling_out = if total_records > 0.0 {
        (6700.0 / total_records * 1e6 - in_est * 0.0773) / 0.3090
    } else {
        0.0
    };
    let spot_ceiling_per_record = if total_records > 0.0 { 6700.0 / total_records } else { 0.0 };

    // G5 ablation (corpus-only).
    let g5 = run_ablation(&cfg, &corpus).await?;

    let report = serde_json::json!({
        "mode": "local_bedrock_independent",
        "g4_strip": g4_strip,
        "g4_boilerplate_routing": g4_boiler,
        "g4b_regex_citations_vs_baseline": g4_cites,
        "dedupe_rate": dedupe_rate,
        "record_projection": {
            "families": proj,
            "total_records": total_records,
            "formula": "chunks x (1-strip) x (1-routing) x (1-dedupe) / 5",
        },
        "cap_ceilings": {
            "inference_cap_usd": 6700.0,
            "bedrock_max_mean_output_tokens_at_cap": bedrock_ceiling_out,
            "bedrock_input_tokens_assumed": in_est,
            "spot_max_usd_per_record_at_cap": spot_ceiling_per_record,
            "note": "ceilings from measured record count; arms must measure tokens/$per-record against these",
        },
        "g5_ablation": g5,
    });
    std::fs::write(out_dir.join("local_report.json"), serde_json::to_string_pretty(&report).unwrap())
        .map_err(|e| Error::Other(anyhow::anyhow!("write local report: {e}")))?;
    std::fs::write(
        out_dir.join("strip_samples.json"),
        serde_json::to_string_pretty(&serde_json::json!({"stripped_samples": stripped_samples})).unwrap(),
    )
    .map_err(|e| Error::Other(anyhow::anyhow!("write strip samples: {e}")))?;
    println!(
        "LOCAL_DONE total_records={total_records:.0} dedupe={dedupe_rate:.4} bedrock_out_ceiling={bedrock_ceiling_out:.0} spot_ceiling_per_record={spot_ceiling_per_record:.6}"
    );
    Ok(())
}

async fn cmd_probe() -> Result<()> {
    let corpus = load_corpus().await?;
    for fam in ["SC", "Acts", "Trib", "HC"] {
        let d = corpus.docs.values().filter(|x| x.family == fam).count();
        let count = |k: RowKind| {
            corpus
                .rows
                .iter()
                .filter(|r| r.kind == k && corpus.docs.get(&r.doc_id).map(|x| x.family.as_str()) == Some(fam))
                .count()
        };
        println!(
            "{fam}: docs={d} parents={} children={} q={} kw={} hyper={}",
            count(RowKind::Parent),
            count(RowKind::Child),
            count(RowKind::Question),
            count(RowKind::Keywords),
            count(RowKind::Hyper)
        );
    }
    let pg = connect_pg(&env_req("DATABASE_URL")?).await?;
    for (label, sql) in [
        ("golden_rules", "SELECT count(*) FROM golden_rules"),
        ("graph_entities", "SELECT count(*) FROM graph_entities"),
        ("graph_relations", "SELECT count(*) FROM graph_relations"),
    ] {
        let n: i64 = pg.query_one(sql, &[]).await.map(|r| r.get(0)).unwrap_or(-1);
        println!("{label}={n}");
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("");
    let out_dir = PathBuf::from(std::env::var("GATES_OUT").unwrap_or_else(|_| "/tmp/jv-gates".to_string()));
    let run_id = std::env::var("GATES_RUN_ID").unwrap_or_else(|_| {
        format!(
            "{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        )
    });
    let code = match cmd {
        "probe" => cmd_probe().await.map(|_| 0),
        "export" => cmd_export(&out_dir).await.map(|_| 0),
        "submit" => cmd_submit(&out_dir, &run_id).await.map(|_| 0),
        "collect" => cmd_collect(&out_dir).await,
        "local" => cmd_local(&out_dir).await.map(|_| 0),
        "ocr-prep" => cmd_ocr_prep(&out_dir).await.map(|_| 0),
        "ocr-bench" => cmd_ocr_bench(&out_dir).await.map(|_| 0),
        _ => {
            eprintln!("usage: batch-gates probe|export|submit|collect|ocr-prep|ocr-bench");
            Ok(2)
        }
    };
    match code {
        Ok(c) => std::process::exit(c),
        Err(e) => {
            eprintln!("ERROR: {e}");
            std::process::exit(1);
        }
    }
}
