//! PDF translation jobs (Translate feature).
//!
//! Engine: the vendored pdf-translate-engine under `tools/translate/`
//! (Python/PyMuPDF worker + Playwright Google Translate automation).
//! Hard rules carried over from the engine:
//!   1. Chunk rule: max 250 pages AND 9 MB per Google round.
//!   2. Exact-format rule: the original PDF is the template; only
//!      text changes (page size/count, tables, images untouched).
//!   3. Clean and re-initiate: each chunk's source/Google files and
//!      browser context are deleted/closed before the next chunk.
//! Scanned/handwritten chunks route through local OCR (RapidOCR)
//! + backend-LLM block translation + shaped rebuild. Typed chunks
//! extract text blocks per page, translate via the same LLM, and
//! shaped-rebuild on the original template. Google Translate web
//! automation is only a fallback: Google serves sorry/captcha walls
//! to datacenter IPs, so it cannot be the primary path on prod.
//!
//! Jobs are in-memory (owner-scoped by email) with files under
//! `LEGAL_RAG_TRANSLATE_DIR` (default `<data-dir>/translate-jobs`
//! when set, else `data/translate-jobs` relative to cwd). Only
//! `final.pdf`, `manifest.json` and per-chunk reports survive a
//! finished job; the original upload is deleted at the end.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::{fs, process::Command};

const MAX_PAGES_DEFAULT: u64 = 250;
const MAX_MB_DEFAULT: u64 = 9;

#[derive(Clone, Serialize)]
pub struct TranslateJob {
    pub id: String,
    #[serde(skip_serializing)]
    pub owner: String,
    pub filename: String,
    /// queued | splitting | translating | rebuilding | merging | done | failed
    pub status: String,
    pub message: String,
    pub source: String,
    pub target: String,
    pub total_pages: u64,
    /// Pages (PDF/image) or paragraphs (docx/txt) finished so far.
    #[serde(default)]
    pub pages_done: u64,
    /// 0-100, from pages_done/total_pages (chunks as fallback).
    #[serde(default)]
    pub progress_pct: u64,
    /// "pages" | "paragraphs"
    #[serde(default = "default_unit")]
    pub progress_unit: String,
    pub chunks_total: u64,
    pub chunks_done: u64,
    pub current_chunk: String,
    pub error: Option<String>,
    pub created_at: String,
    /// Heartbeat: refreshed on every progress update.
    #[serde(default)]
    pub updated_at: String,
    /// pdf | image | docx | txt
    #[serde(default = "default_format")]
    pub input_format: String,
    /// pdf | docx | txt (image/pdf -> pdf, docx -> docx, txt -> txt)
    #[serde(default = "default_format")]
    pub output_format: String,
    /// upload | vault | private_vault
    #[serde(default = "default_source_kind")]
    pub source_kind: String,
}

fn default_format() -> String { "pdf".into() }
fn default_source_kind() -> String { "upload".into() }
fn default_unit() -> String { "pages".into() }

impl TranslateJob {
    pub fn recompute_progress(&mut self) {
        self.progress_pct = if self.status == "done" {
            100
        } else if self.total_pages > 0 {
            (self.pages_done.min(self.total_pages) * 100 / self.total_pages).min(99)
        } else if self.chunks_total > 0 {
            (self.chunks_done.min(self.chunks_total) * 100 / self.chunks_total).min(99)
        } else { 0 };
    }
}

/// Detect input format by magic bytes first, extension second.
/// Returns (input_format, stored extension). Clear error otherwise.
pub fn detect_format(bytes: &[u8], filename: &str) -> Result<(&'static str, &'static str), String> {
    let ext = filename.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
    if bytes.starts_with(b"%PDF-") { return Ok(("pdf", "pdf")); }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) { return Ok(("image", "png")); }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) { return Ok(("image", "jpg")); }
    if bytes.starts_with(b"GIF8") { return Ok(("image", "gif")); }
    if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok(("image", "webp"));
    }
    if bytes.starts_with(b"BM") { return Ok(("image", "bmp")); }
    if bytes.starts_with(&[0x49, 0x49, 0x2A, 0x00]) || bytes.starts_with(&[0x4D, 0x4D, 0x00, 0x2A]) {
        return Ok(("image", "tiff"));
    }
    if bytes.starts_with(b"PK\x03\x04") {
        // DOCX is a zip containing word/document.xml; scan local headers.
        if bytes.windows(17).any(|w| w == b"word/document.xml") {
            return Ok(("docx", "docx"));
        }
        return Err("zip file is not a Word .docx document".into());
    }
    if ext == "txt" || ext == "text" || std::str::from_utf8(bytes).is_ok() && !bytes.contains(&0) {
        if std::str::from_utf8(bytes).is_ok() { return Ok(("txt", "txt")); }
    }
    Err(format!(
        "unsupported file type '{ext}': translate accepts PDF, images (png/jpg/webp/bmp/tiff/gif), Word .docx and .txt"
    ))
}

pub fn output_format_for(input: &str) -> &'static str {
    match input { "docx" => "docx", "txt" => "txt", _ => "pdf" }
}

pub struct TranslateStore {
    jobs: Mutex<HashMap<String, TranslateJob>>,
    pub work_root: PathBuf,
    pub tools_root: PathBuf,
}

impl TranslateStore {
    pub fn new() -> Arc<Self> {
        let work_root = std::env::var("LEGAL_RAG_TRANSLATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                std::env::var("LEGAL_RAG_DATA_DIR")
                    .map(|d| PathBuf::from(d).join("translate-jobs"))
                    .unwrap_or_else(|_| PathBuf::from("data/translate-jobs"))
            });
        let tools_root = std::env::var("LEGAL_RAG_TRANSLATE_TOOLS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("tools/translate"));
        Arc::new(Self {
            jobs: Mutex::new(HashMap::new()),
            work_root,
            tools_root,
        })
    }

    pub fn insert(&self, job: TranslateJob) {
        self.jobs.lock().unwrap().insert(job.id.clone(), job);
    }

    pub fn get(&self, owner: &str, id: &str) -> Option<TranslateJob> {
        self.jobs
            .lock()
            .unwrap()
            .get(id)
            .filter(|j| j.owner == owner)
            .cloned()
    }

    pub fn list_for(&self, owner: &str) -> Vec<TranslateJob> {
        let mut out: Vec<TranslateJob> = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|j| j.owner == owner)
            .cloned()
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub fn job_dir(&self, id: &str) -> PathBuf {
        self.work_root.join(id)
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut TranslateJob)) {
        if let Ok(mut map) = self.jobs.lock() {
            if let Some(job) = map.get_mut(id) {
                f(job);
                job.updated_at = chrono::Utc::now().to_rfc3339();
                job.recompute_progress();
            }
        }
    }
}

/// What the host can actually run right now. Checked without
/// launching anything heavy: binaries on PATH / known locations,
/// worker script present, python imports for the typed route.
#[derive(Serialize)]
pub struct RuntimeStatus {
    pub ready: bool,
    pub python: bool,
    pub pymupdf: bool,
    pub node: bool,
    pub chrome: bool,
    pub playwright: bool,
    pub worker: bool,
    pub missing: Vec<String>,
}

fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|p| p.join(bin).is_file())
        })
        .unwrap_or(false)
}

pub fn python_bin(tools_root: &PathBuf) -> String {
    if let Ok(p) = std::env::var("LEGAL_RAG_TRANSLATE_PYTHON") {
        if !p.is_empty() {
            return p;
        }
    }
    let venv = tools_root.join(".venv/bin/python");
    if venv.exists() {
        venv.to_string_lossy().to_string()
    } else {
        "python3".to_string()
    }
}

pub async fn runtime_status(store: &TranslateStore) -> RuntimeStatus {
    let py = python_bin(&store.tools_root);
    let python = which(&py) || PathBuf::from(&py).is_file();
    let pymupdf = if python {
        Command::new(&py)
            .args(["-c", "import pymupdf"])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    } else {
        false
    };
    let node = which("node");
    let chrome = std::env::var("CHROME_PATH")
        .map(|p| PathBuf::from(p).is_file())
        .unwrap_or(false)
        || ["/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser"]
            .iter()
            .any(|p| PathBuf::from(p).is_file());
    let playwright = store
        .tools_root
        .join("node_modules/playwright-core/package.json")
        .is_file();
    let worker = store.tools_root.join("worker/pdf_worker.py").is_file()
        && store.tools_root.join("browser/translate.mjs").is_file();
    let mock = std::env::var("TRANSLATE_MODE").unwrap_or_default() == "mock_test";
    let mut missing = Vec::new();
    if !python { missing.push("python3".into()); }
    if !pymupdf { missing.push("PyMuPDF (pip install PyMuPDF)".into()); }
    if !worker { missing.push("tools/translate worker scripts".into()); }
    // node/chrome/playwright only serve the Google fallback route;
    // the primary LLM route needs python + PyMuPDF + worker only.
    let _ = mock;
    RuntimeStatus {
        ready: missing.is_empty(),
        python,
        pymupdf,
        node,
        chrome,
        playwright,
        worker,
        missing,
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

async fn run_cmd(program: &str, args: &[String], cwd: &PathBuf) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .await
        .map_err(|e| format!("failed to run {program}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        Err(format!("{program} failed: {} {}", stdout.trim(), stderr.trim()))
    }
}

fn last_json(stdout: &str) -> Result<serde_json::Value, String> {
    for line in stdout.lines().rev() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
            return Ok(v);
        }
    }
    Err(format!("no JSON in worker output: {stdout}"))
}


/// Display name for a language code, for the LLM prompt.
fn lang_name(code: &str) -> String {
    match code.to_ascii_lowercase().as_str() {
        "auto" => "the source language (auto-detect)".into(),
        "en" => "English".into(),
        "hi" => "Hindi".into(),
        "bn" => "Bengali".into(),
        "mr" => "Marathi".into(),
        "te" => "Telugu".into(),
        "ta" => "Tamil".into(),
        "kn" => "Kannada".into(),
        "ml" => "Malayalam".into(),
        "gu" => "Gujarati".into(),
        "pa" => "Punjabi".into(),
        "ur" => "Urdu".into(),
        "or" | "od" => "Odia".into(),
        "as" => "Assamese".into(),
        "sa" => "Sanskrit".into(),
        other => other.to_string(),
    }
}

/// Detect source language from script (Unicode block majority).
/// Devanagari defaults Hindi (Marathi/Sanskrit share the script; the
/// LLM prompt names Hindi and manual override remains available).
/// Returns None when no alphabetic signal (numbers/symbols only).
pub fn detect_source_lang(texts: &[String]) -> Option<&'static str> {
    let mut counts: std::collections::HashMap<&'static str, usize> = Default::default();
    for t in texts {
        for c in t.chars() {
            let code = match c {
                '\u{0900}'..='\u{097F}' => "hi",
                '\u{0980}'..='\u{09FF}' => "bn",
                '\u{0A00}'..='\u{0A7F}' => "pa",
                '\u{0A80}'..='\u{0AFF}' => "gu",
                '\u{0B00}'..='\u{0B7F}' => "or",
                '\u{0B80}'..='\u{0BFF}' => "ta",
                '\u{0C00}'..='\u{0C7F}' => "te",
                '\u{0C80}'..='\u{0CFF}' => "kn",
                '\u{0D00}'..='\u{0D7F}' => "ml",
                '\u{0600}'..='\u{06FF}' => "ur",
                'a'..='z' | 'A'..='Z' => "en",
                _ => continue,
            };
            *counts.entry(code).or_default() += 1;
        }
    }
    // Non-Latin script wins over Latin boilerplate/citations unless
    // Latin dominates overwhelmingly (>4x): Hindi docs carry English
    // headers, case numbers and Latin proper names.
    let latin = counts.get("en").copied().unwrap_or(0);
    let best_non_latin = counts.iter().filter(|(k, _)| **k != "en")
        .max_by_key(|(_, v)| *v).map(|(k, v)| (*k, *v));
    match best_non_latin {
        Some((code, n)) if n * 4 >= latin => Some(code),
        _ if latin > 0 => Some("en"),
        Some((code, _)) => Some(code),
        None => None,
    }
}

/// Resolve effective source: manual override respected; "auto" is
/// detected from the actual text, never assumed English.
pub fn resolve_source(texts: &[String], source: &str) -> String {
    if !source.eq_ignore_ascii_case("auto") {
        return source.to_string();
    }
    detect_source_lang(texts).unwrap_or("en").to_string()
}


fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.trim().to_string()
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Translate one batch of plain texts via the backend LLM.
/// Returns exactly `texts.len()` translations, order preserved.
async fn llm_translate_batch(
    llm: &dyn legal_rag_rag::LlmClient,
    texts: &[String],
    source: &str,
    target: &str,
) -> Result<Vec<String>, String> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let effective = resolve_source(texts, source);
    let source = effective.as_str();
    let system = format!(
        "You are a professional legal-document translator. Translate each          string in the JSON array from {} to {}. Rules: return ONLY a JSON          array of strings, same length and order as the input; no commentary,          no markdown fences. Preserve numbers, dates, section/case citations,          proper names and formatting markers exactly. Translate faithfully and          completely; never summarize, never drop a string. If a string is          only numbers/symbols, return it unchanged. The input is in {};          every output string MUST be in {}, never copy the input language.",
        lang_name(source),
        lang_name(target),
        lang_name(source),
        lang_name(target),
    );
    let user = serde_json::to_string(texts).map_err(|e| e.to_string())?;
    let raw = llm
        .complete_json(&system, &user)
        .await
        .map_err(|e| format!("LLM translation failed: {e}"))?;
    // Tolerant parse: first '[' .. last ']'.
    let start = raw.find('[').ok_or("LLM translation: no JSON array in reply")?;
    let end = raw.rfind(']').ok_or("LLM translation: unterminated JSON array")?;
    let parsed: Vec<String> = serde_json::from_str(&raw[start..=end])
        .map_err(|e| format!("LLM translation: bad JSON array: {e}"))?;
    if parsed.len() != texts.len() {
        // Split and retry halves so one bad batch cannot sink the job.
        if texts.len() == 1 {
            return Err(format!(
                "LLM translation: expected 1 string, got {}",
                parsed.len()
            ));
        }
        let mid = texts.len() / 2;
        let mut out = Box::pin(llm_translate_batch(llm, &texts[..mid], source, target)).await?;
        out.extend(Box::pin(llm_translate_batch(llm, &texts[mid..], source, target)).await?);
        return Ok(out);
    }
    Ok(parsed)
}

/// Translate shaped blocks ([{x,y,w,size,html,...}]) in place via the
/// backend LLM, batched by character budget. Block order, geometry and
/// ids are untouched; only `html` changes (tags stripped before, plain
/// translated text escaped after — same contract as translate-text.mjs).
async fn llm_translate_blocks(
    llm: &dyn legal_rag_rag::LlmClient,
    blocks: &mut [serde_json::Value],
    source: &str,
    target: &str,
    progress: Option<(&TranslateStore, &str)>,
) -> Result<(), String> {
    let all_texts: Vec<String> = blocks.iter()
        .map(|b| strip_tags(b["html"].as_str().unwrap_or_default())).collect();
    let effective = resolve_source(&all_texts, source);
    if source.eq_ignore_ascii_case("auto") {
        if let Some((store, id)) = progress {
            let detected = effective.clone();
            store.update(id, |j| {
                if j.source.eq_ignore_ascii_case("auto") {
                    j.source = detected.clone();
                    j.message = format!("Detected source language: {}", lang_name(&detected));
                }
            });
        }
    }
    let source = effective.as_str();
    const CHAR_BUDGET: usize = 6000;
    let mut batch: Vec<usize> = Vec::new();
    let mut batch_chars = 0usize;
    let mut batches: Vec<Vec<usize>> = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        let text = strip_tags(b["html"].as_str().unwrap_or_default());
        if text.is_empty() {
            continue;
        }
        if !batch.is_empty() && batch_chars + text.len() > CHAR_BUDGET {
            batches.push(std::mem::take(&mut batch));
            batch_chars = 0;
        }
        batch_chars += text.len();
        batch.push(i);
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    let mut checked = 0usize;
    let mut unchanged = 0usize;
    for batch in batches {
        let texts: Vec<String> = batch
            .iter()
            .map(|&i| strip_tags(blocks[i]["html"].as_str().unwrap_or_default()))
            .collect();
        let translated = llm_translate_batch(llm, &texts, source, target).await?;
        for ((&i, t), orig) in batch.iter().zip(translated).zip(texts.iter()) {
            // Only judge strings with letters; numbers/citations may
            // legitimately pass through unchanged.
            if orig.chars().any(|c| c.is_alphabetic()) {
                checked += 1;
                if t.trim() == orig.trim() {
                    unchanged += 1;
                }
            }
            blocks[i]["html"] = serde_json::Value::String(html_escape(t.trim()));
        }
    }
    // Never silently return the original as a successful translation
    // (observed: 1-page typed job "done" with untranslated output via
    // the Google quality-gate passthrough). If every letter-bearing
    // block came back identical and source != target, fail loudly so
    // the fallback / job error surfaces instead.
    if checked > 0
        && unchanged == checked
        && !source.eq_ignore_ascii_case(target)
    {
        return Err(format!(
            "translation verification failed: all {checked} text blocks returned unchanged (original would pass through)"
        ));
    }
    Ok(())
}

/// Read blocks JSON, LLM-translate, write translated blocks JSON.
async fn llm_translate_blocks_file(
    llm: &dyn legal_rag_rag::LlmClient,
    input: &PathBuf,
    output: &PathBuf,
    source: &str,
    target: &str,
    progress: Option<(&TranslateStore, &str)>,
) -> Result<(), String> {
    let raw = fs::read_to_string(input).await.map_err(|e| e.to_string())?;
    let mut blocks: Vec<serde_json::Value> =
        serde_json::from_str(&raw).map_err(|e| format!("blocks JSON: {e}"))?;
    llm_translate_blocks(llm, &mut blocks, source, target, progress).await?;
    fs::write(output, serde_json::to_string(&blocks).map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())
}


/// Typed-PDF route without Google: split chunk to pages, extract text
/// blocks with exact geometry (worker extract-map), LLM-translate the
/// blocks, shaped-rebuild each page on its original template (page
/// size/count, tables, images untouched; only text changes), merge.
#[allow(clippy::too_many_arguments)]
async fn llm_typed_chunk(
    progress: Option<(&TranslateStore, &str, u64, u64)>, // store, id, page offset, total
    llm: &dyn legal_rag_rag::LlmClient,
    py: &str,
    worker: &str,
    root: &PathBuf,
    job_dir: &PathBuf,
    chunk_path: &str,
    part_out: &PathBuf,
    idx: u64,
    source: &str,
    target: &str,
) -> Result<(), String> {
    let pages_dir = job_dir.join(format!("typed-pages-{idx:03}"));
    let plan_out = run_cmd(
        py,
        &[
            worker.to_string(), "plan".into(), chunk_path.to_string(),
            "--out-dir".into(), pages_dir.to_string_lossy().to_string(),
            "--max-pages".into(), "1".into(),
            "--max-bytes".into(), "9437184".into(),
        ],
        root,
    )
    .await?;
    let page_chunks = last_json(&plan_out)?["chunks"].as_array().cloned().unwrap_or_default();
    let mut page_parts: Vec<String> = Vec::new();
    for pc in &page_chunks {
        let pidx = pc["index"].as_u64().unwrap_or(0);
        let page_path = pc["path"].as_str().unwrap_or_default().to_string();
        let map_path = job_dir.join(format!("typed-map-{idx:03}-{pidx:03}.json"));
        let blocks_path = job_dir.join(format!("typed-blocks-{idx:03}-{pidx:03}.json"));
        let page_part = job_dir.join(format!("typed-part-{idx:03}-{pidx:03}.pdf"));
        run_cmd(py, &[worker.to_string(), "extract-map".into(), page_path.clone(),
                      map_path.to_string_lossy().to_string()], root).await?;
        let raw = fs::read_to_string(&map_path).await.map_err(|e| e.to_string())?;
        let map: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        // Convert extract units -> shaped blocks {x,y,w,size,html,bold?}.
        let mut blocks: Vec<serde_json::Value> = Vec::new();
        if let Some(pages) = map["pages"].as_array() {
            for page in pages {
                if let Some(units) = page.as_array() {
                    for u in units {
                        let bbox = u["bbox"].as_array().cloned().unwrap_or_default();
                        let get = |i: usize| bbox.get(i).and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let flags = u["flags"].as_i64().unwrap_or(0);
                        let mut b = serde_json::json!({
                            "x": get(0), "y": get(1),
                            "w": (get(2) - get(0)).max(40.0),
                            "size": u["size"].as_f64().unwrap_or(11.0),
                            "html": u["text"].as_str().unwrap_or_default(),
                        });
                        // PyMuPDF span flags bit 4 (16) = bold.
                        if flags & 16 != 0 { b["bold"] = serde_json::json!(true); }
                        blocks.push(b);
                    }
                }
            }
        }
        if blocks.is_empty() {
            return Err("typed LLM route: no text blocks extracted from page".into());
        }
        llm_translate_blocks(llm, &mut blocks, source, target, progress.map(|(st, i, _, _)| (st, i))).await?;
        fs::write(&blocks_path, serde_json::to_string(&blocks).map_err(|e| e.to_string())?)
            .await.map_err(|e| e.to_string())?;
        let out = run_cmd(py, &[
            worker.to_string(), "rebuild-shaped".into(), page_path.clone(),
            blocks_path.to_string_lossy().to_string(),
            page_part.to_string_lossy().to_string(),
            "--target".into(), target.to_string(),
        ], root).await?;
        if last_json(&out)?["ok"].as_bool() != Some(true) {
            return Err("typed LLM rebuild verification failed".into());
        }
        page_parts.push(page_part.to_string_lossy().to_string());
        if let Some((store, id, offset, total)) = progress {
            let done_pages = offset + pidx - 1;
            store.update(id, |j| {
                j.pages_done = done_pages;
                j.message = format!("Translating: {done_pages}/{total} pages done");
            });
        }
        let _ = fs::remove_file(&map_path).await;
        let _ = fs::remove_file(&blocks_path).await;
    }
    let mut margs = vec![worker.to_string(), "merge".into(),
                         part_out.to_string_lossy().to_string()];
    margs.extend(page_parts.iter().cloned());
    run_cmd(py, &margs, root).await?;
    for pp in &page_parts { let _ = fs::remove_file(pp).await; }
    let _ = fs::remove_dir_all(&pages_dir).await;
    Ok(())
}

/// Shared unchanged-guard for plain-text routes: never return the
/// original as a successful translation (PR #8 guard, extended).
fn verify_translated(orig: &[String], out: &[String], source: &str, target: &str) -> Result<(), String> {
    let mut checked = 0usize;
    let mut unchanged = 0usize;
    for (o, t) in orig.iter().zip(out) {
        if o.chars().any(|c| c.is_alphabetic()) {
            checked += 1;
            if t.trim() == o.trim() { unchanged += 1; }
        }
    }
    let effective = resolve_source(orig, source);
    if checked > 0 && unchanged == checked
        && !effective.eq_ignore_ascii_case(target)
    {
        return Err(format!(
            "translation verification failed: all {checked} text blocks returned unchanged (original would pass through)"
        ));
    }
    // Target-script check: hi->en output must be Latin/English, not
    // still Devanagari (and vice versa for Indic targets).
    if let Some(out_lang) = detect_source_lang(out) {
        let tgt = target.to_ascii_lowercase();
        if (tgt == "en" && out_lang != "en")
            || (tgt != "en" && out_lang == "en" && !effective.eq_ignore_ascii_case(target))
        {
            return Err(format!(
                "translation verification failed: output script looks like {} but target is {}",
                lang_name(out_lang), lang_name(target)
            ));
        }
    }
    Ok(())
}

async fn translate_texts_batched(
    llm: &dyn legal_rag_rag::LlmClient,
    texts: &[String], source: &str, target: &str,
    progress: Option<(&TranslateStore, &str)>,
) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(texts.len());
    let mut batch: Vec<String> = Vec::new();
    let mut chars = 0usize;
    for t in texts {
        if !batch.is_empty() && chars + t.len() > 6000 {
            out.extend(llm_translate_batch(llm, &batch, source, target).await?);
            batch.clear(); chars = 0;
            if let Some((store, id)) = progress {
                let done = out.len() as u64;
                store.update(id, |j| {
                    j.pages_done = done;
                    j.message = format!("Translating: {done}/{} paragraphs done", j.total_pages);
                });
            }
        }
        chars += t.len();
        batch.push(t.clone());
    }
    if !batch.is_empty() {
        out.extend(llm_translate_batch(llm, &batch, source, target).await?);
    }
    Ok(out)
}

async fn process_txt(
    store: &TranslateStore, llm: &dyn legal_rag_rag::LlmClient,
    id: &str, job_dir: &PathBuf, source: &str, target: &str,
) -> Result<(), String> {
    store.update(id, |j| { j.status = "translating".into(); j.message = "Translating text".into(); });
    let raw = fs::read_to_string(job_dir.join("original.txt")).await
        .map_err(|e| format!("read txt: {e}"))?;
    if raw.trim().is_empty() { return Err("text file is empty".into()); }
    let paras: Vec<String> = raw.split("\n\n").map(|s| s.to_string()).collect();
    let nonempty: Vec<String> = paras.iter().filter(|p| !p.trim().is_empty()).cloned().collect();
    let total = nonempty.len() as u64;
    store.update(id, |j| {
        j.total_pages = total; j.pages_done = 0;
        j.progress_unit = "paragraphs".into();
        j.chunks_total = 1;
        j.message = format!("Translating text: 0/{total} paragraphs done");
    });
    if source.eq_ignore_ascii_case("auto") {
        let detected = resolve_source(&nonempty, source);
        store.update(id, |j| { j.source = detected.clone(); });
    }
    let translated = translate_texts_batched(llm, &nonempty, source, target, Some((store, id))).await?;
    verify_translated(&nonempty, &translated, source, target)?;
    let mut it = translated.into_iter();
    let out: Vec<String> = paras.iter()
        .map(|p| if p.trim().is_empty() { String::new() } else { it.next().unwrap_or_default() })
        .collect();
    fs::write(job_dir.join("final.txt"), out.join("\n\n")).await.map_err(|e| e.to_string())?;
    let _ = fs::remove_file(job_dir.join("original.txt")).await;
    store.update(id, |j| {
        j.status = "done".into(); j.current_chunk = String::new();
        j.pages_done = j.total_pages; j.chunks_done = 1;
        j.message = format!("Done. {}/{} paragraphs translated (.txt).", j.pages_done, j.total_pages);
    });
    Ok(())
}

async fn process_docx(
    store: &TranslateStore, llm: &dyn legal_rag_rag::LlmClient,
    id: &str, job_dir: &PathBuf, source: &str, target: &str,
) -> Result<(), String> {
    let root = &store.tools_root;
    let py = python_bin(root);
    let worker = root.join("worker/pdf_worker.py").to_string_lossy().to_string();
    store.update(id, |j| { j.status = "translating".into(); j.message = "Translating Word document".into(); });
    let texts_path = job_dir.join("docx-texts.json");
    run_cmd(&py, &[worker.clone(), "docx-extract".into(),
                   job_dir.join("original.docx").to_string_lossy().to_string(),
                   texts_path.to_string_lossy().to_string()], root).await?;
    let raw = fs::read_to_string(&texts_path).await.map_err(|e| e.to_string())?;
    let texts: Vec<String> = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let nonempty: Vec<String> = texts.iter().filter(|t| !t.trim().is_empty()).cloned().collect();
    if nonempty.is_empty() { return Err("Word document has no text to translate".into()); }
    let total = nonempty.len() as u64;
    store.update(id, |j| {
        j.total_pages = total; j.pages_done = 0;
        j.progress_unit = "paragraphs".into();
        j.chunks_total = 1;
        j.message = format!("Translating Word document: 0/{total} paragraphs done");
    });
    if source.eq_ignore_ascii_case("auto") {
        let detected = resolve_source(&nonempty, source);
        store.update(id, |j| { j.source = detected.clone(); });
    }
    let translated = translate_texts_batched(llm, &nonempty, source, target, Some((store, id))).await?;
    verify_translated(&nonempty, &translated, source, target)?;
    let mut it = translated.into_iter();
    let out: Vec<String> = texts.iter()
        .map(|t| if t.trim().is_empty() { t.clone() } else { it.next().unwrap_or_default() })
        .collect();
    let out_path = job_dir.join("docx-translated.json");
    fs::write(&out_path, serde_json::to_string(&out).map_err(|e| e.to_string())?)
        .await.map_err(|e| e.to_string())?;
    run_cmd(&py, &[worker, "docx-rebuild".into(),
                   job_dir.join("original.docx").to_string_lossy().to_string(),
                   out_path.to_string_lossy().to_string(),
                   job_dir.join("final.docx").to_string_lossy().to_string()], root).await?;
    let _ = fs::remove_file(job_dir.join("original.docx")).await;
    let _ = fs::remove_file(&texts_path).await;
    let _ = fs::remove_file(&out_path).await;
    store.update(id, |j| {
        j.status = "done".into(); j.current_chunk = String::new();
        j.pages_done = j.total_pages; j.chunks_done = 1;
        j.message = format!("Done. {}/{} paragraphs translated (.docx, formatting preserved).", j.pages_done, j.total_pages);
    });
    Ok(())
}


pub async fn process_job(
    store: Arc<TranslateStore>,
    llm: Arc<dyn legal_rag_rag::LlmClient>,
    id: String,
) {
    let job_dir = store.job_dir(&id);
    if let Err(e) = process_inner(&store, &*llm, &id, &job_dir).await {
        store.update(&id, |j| {
            j.status = "failed".into();
            j.error = Some(e.clone());
            j.message = e;
        });
    }
}

async fn process_inner(
    store: &TranslateStore,
    llm: &dyn legal_rag_rag::LlmClient,
    id: &str,
    job_dir: &PathBuf,
) -> Result<(), String> {
    let (source, target, input_format) = {
        let map = store.jobs.lock().unwrap();
        let j = map.get(id).ok_or("job vanished")?;
        (j.source.clone(), j.target.clone(), j.input_format.clone())
    };
    match input_format.as_str() {
        "txt" => return process_txt(store, llm, id, job_dir, &source, &target).await,
        "docx" => return process_docx(store, llm, id, job_dir, &source, &target).await,
        "image" => {
            // Wrap image as 1-page PDF; scanned/OCR pipeline does the rest.
            let root = &store.tools_root;
            let py = python_bin(root);
            let worker = root.join("worker/pdf_worker.py").to_string_lossy().to_string();
            let mut img = None;
            let mut rd = fs::read_dir(job_dir).await.map_err(|e| e.to_string())?;
            while let Some(e) = rd.next_entry().await.map_err(|e| e.to_string())? {
                if e.file_name().to_string_lossy().starts_with("original.") {
                    img = Some(e.path());
                }
            }
            let img = img.ok_or("image file missing")?;
            store.update(id, |j| {
                j.status = "translating".into();
                j.message = "Image received, OCR + translate".into();
            });
            run_cmd(&py, &[worker, "image-to-pdf".into(),
                           img.to_string_lossy().to_string(),
                           job_dir.join("original.pdf").to_string_lossy().to_string()],
                    root).await?;
            let _ = fs::remove_file(&img).await;
        }
        _ => {}
    }
    let root = &store.tools_root;
    let py = python_bin(root);
    let worker = root.join("worker/pdf_worker.py").to_string_lossy().to_string();
    let original = job_dir.join("original.pdf");
    let chunks_dir = job_dir.join("chunks");
    let parts_dir = job_dir.join("parts");
    fs::create_dir_all(&chunks_dir).await.map_err(|e| e.to_string())?;
    fs::create_dir_all(&parts_dir).await.map_err(|e| e.to_string())?;

    store.update(id, |j| {
        j.status = "splitting".into();
        j.message = "Splitting PDF into chunks (max 250 pages / 9 MB each)".into();
    });
    let max_pages = env_u64("TRANSLATE_MAX_PAGES", MAX_PAGES_DEFAULT);
    let max_bytes = env_u64("TRANSLATE_MAX_MB", MAX_MB_DEFAULT) * 1024 * 1024;
    let stdout = run_cmd(
        &py,
        &[
            worker.clone(),
            "plan".into(),
            original.to_string_lossy().to_string(),
            "--max-pages".into(),
            max_pages.to_string(),
            "--max-bytes".into(),
            max_bytes.to_string(),
            "--out-dir".into(),
            chunks_dir.to_string_lossy().to_string(),
        ],
        root,
    )
    .await?;
    let plan = last_json(&stdout)?;
    let total_pages = plan["total_pages"].as_u64().unwrap_or(0);
    let chunks = plan["chunks"].as_array().cloned().unwrap_or_default();
    store.update(id, |j| {
        j.total_pages = total_pages;
        j.pages_done = 0;
        j.progress_unit = "pages".into();
        j.chunks_total = chunks.len() as u64;
        j.message = format!("{total_pages} pages, {} chunk(s) to translate", chunks.len());
    });
    let manifest = serde_json::json!({
        "job": id, "source": source, "target": target,
        "total_pages": total_pages, "plan": plan, "done_chunks": []
    });
    fs::write(job_dir.join("manifest.json"), manifest.to_string())
        .await
        .map_err(|e| e.to_string())?;

    let mock = std::env::var("TRANSLATE_MODE").unwrap_or_default() == "mock_test";
    let mut part_paths: Vec<String> = Vec::new();

    for chunk in &chunks {
        let idx = chunk["index"].as_u64().unwrap_or(0);
        let start = chunk["start_page"].as_u64().unwrap_or(0);
        let end = chunk["end_page"].as_u64().unwrap_or(0);
        let chunk_path = chunk["path"].as_str().unwrap_or_default().to_string();
        let label = format!("chunk {idx} of {}, pages {start}-{end}", chunks.len());
        let google_out = job_dir.join(format!("google-{idx:03}.pdf"));
        let part_out = parts_dir.join(format!("part-{idx:03}.pdf"));
        let report = job_dir.join(format!("report-{idx:03}.json"));

        // Scanned/handwritten route: no text layer -> OCR blocks,
        // translate text, shaped rebuild on the original page.
        let detect_out = run_cmd(&py, &[worker.clone(), "detect".into(), chunk_path.clone()], root).await?;
        let needs_ocr = last_json(&detect_out)?["needs_ocr"].as_bool() == Some(true);
        if needs_ocr {
            store.update(id, |j| {
                j.status = "translating".into();
                j.current_chunk = label.clone();
                j.message = format!("Handwritten/scanned page detected, OCR: {label}");
            });
            let pages_dir = job_dir.join(format!("ocr-pages-{idx:03}"));
            let plan_out = run_cmd(
                &py,
                &[
                    worker.clone(), "plan".into(), chunk_path.clone(),
                    "--out-dir".into(), pages_dir.to_string_lossy().to_string(),
                    "--max-pages".into(), "1".into(),
                    "--max-bytes".into(), "9437184".into(),
                ],
                root,
            )
            .await?;
            let page_chunks = last_json(&plan_out)?["chunks"].as_array().cloned().unwrap_or_default();
            let mut page_parts: Vec<String> = Vec::new();
            for pc in &page_chunks {
                let pidx = pc["index"].as_u64().unwrap_or(0);
                let page_path = pc["path"].as_str().unwrap_or_default().to_string();
                let blocks = job_dir.join(format!("ocr-blocks-{idx:03}-{pidx:03}.json"));
                let translated = job_dir.join(format!("ocr-translated-{idx:03}-{pidx:03}.json"));
                let page_part = parts_dir.join(format!("part-{idx:03}-{pidx:03}.pdf"));
                run_cmd(&py, &[worker.clone(), "ocr".into(), page_path.clone(),
                               blocks.to_string_lossy().to_string()], root).await?;
                if mock {
                    run_cmd(&py, &[worker.clone(), "mock-blocks".into(),
                                   blocks.to_string_lossy().to_string(),
                                   translated.to_string_lossy().to_string()], root).await?;
                } else if let Err(llm_err) = llm_translate_blocks_file(
                    llm, &blocks, &translated, &source, &target, Some((store, id)),
                ).await {
                    // Fallback only: Google Translate text UI (blocked
                    // from datacenter IPs, works from residential).
                    run_cmd("node", &[
                        root.join("browser/translate-text.mjs").to_string_lossy().to_string(),
                        blocks.to_string_lossy().to_string(),
                        translated.to_string_lossy().to_string(),
                        source.clone(), target.clone(),
                    ], root).await.map_err(|e| format!("{llm_err}; Google fallback also failed: {e}"))?;
                }
                let out = run_cmd(&py, &[
                    worker.clone(), "rebuild-shaped".into(), page_path.clone(),
                    translated.to_string_lossy().to_string(),
                    page_part.to_string_lossy().to_string(),
                    "--target".into(), target.clone(),
                    "--whiteout-blocks".into(),
                ], root).await?;
                if last_json(&out)?["ok"].as_bool() != Some(true) {
                    return Err(format!("{label}: OCR rebuild verification failed"));
                }
                page_parts.push(page_part.to_string_lossy().to_string());
                {
                    let done_pages = start + pidx - 1;
                    store.update(id, |j| {
                        j.pages_done = done_pages;
                        j.message = format!("OCR {label}: {done_pages}/{total_pages} pages done");
                    });
                }
                let _ = fs::remove_file(&blocks).await;
                let _ = fs::remove_file(&translated).await;
            }
            let mut margs = vec![worker.clone(), "merge".into(),
                                 part_out.to_string_lossy().to_string()];
            margs.extend(page_parts.iter().cloned());
            run_cmd(&py, &margs, root).await?;
            for pp in &page_parts { let _ = fs::remove_file(pp).await; }
            let _ = fs::remove_dir_all(&pages_dir).await;
            fs::write(&report, "{\"mode\":\"ocr_shaped_rebuild\",\"ok\":true}")
                .await.map_err(|e| e.to_string())?;
            let _ = fs::remove_file(&chunk_path).await;
            part_paths.push(part_out.to_string_lossy().to_string());
            store.update(id, |j| {
                j.chunks_done = idx;
                j.pages_done = end;
                j.message = format!("Done {label} (OCR): {end}/{total_pages} pages done, cleaned, re-initiating");
            });
            continue;
        }

        if !mock {
            store.update(id, |j| {
                j.status = "translating".into();
                j.current_chunk = label.clone();
                j.message = format!("Translating (LLM): {label}");
            });
            match llm_typed_chunk(
                Some((store, id, start, total_pages)),
                llm, &py, &worker, root, job_dir, &chunk_path, &part_out, idx,
                &source, &target,
            ).await {
                Ok(()) => {
                    fs::write(&report, "{\"mode\":\"llm_shaped_rebuild\",\"ok\":true}")
                        .await.map_err(|e| e.to_string())?;
                    let _ = fs::remove_file(&chunk_path).await;
                    part_paths.push(part_out.to_string_lossy().to_string());
                    store.update(id, |j| {
                        j.chunks_done = idx;
                        j.pages_done = end;
                        j.message = format!("Done {label}: {end}/{total_pages} pages done, cleaned, re-initiating");
                    });
                    continue;
                }
                Err(e) => {
                    store.update(id, |j| {
                        j.message = format!("LLM route failed ({e}); trying Google fallback: {label}");
                    });
                }
            }
        }
        store.update(id, |j| {
            j.status = "translating".into();
            j.current_chunk = label.clone();
            j.message = format!("Google Translate: {label}");
        });
        if mock {
            run_cmd(&py, &[worker.clone(), "mock-translate".into(),
                           chunk_path.clone(),
                           google_out.to_string_lossy().to_string()], root).await?;
        } else {
            run_cmd("node", &[
                root.join("browser/translate.mjs").to_string_lossy().to_string(),
                chunk_path.clone(),
                google_out.to_string_lossy().to_string(),
                source.clone(), target.clone(),
            ], root)
            .await
            .map_err(|e| format!("{label}: {e} (screenshot saved next to google output if available)"))?;
        }

        store.update(id, |j| {
            j.status = "rebuilding".into();
            j.message = format!("Rebuilding exact format: {label}");
        });
        let stdout = run_cmd(&py, &[
            worker.clone(), "rebuild".into(),
            chunk_path.clone(),
            google_out.to_string_lossy().to_string(),
            part_out.to_string_lossy().to_string(),
            "--report".into(), report.to_string_lossy().to_string(),
            "--target".into(), target.clone(),
        ], root).await?;
        let rep = last_json(&stdout)?;
        if rep["ok"].as_bool() != Some(true) {
            return Err(format!("{label}: exact-format verification failed: {rep}"));
        }
        // Zero mapped blocks with no quality-gate reason means the
        // original text passed through untranslated — never "done".
        if rep["blocks_mapped"].as_u64() == Some(0) && rep.get("reason").is_none() {
            return Err(format!(
                "{label}: translation verification failed: 0 blocks mapped, original would pass through: {rep}"
            ));
        }
        let _ = fs::remove_file(&chunk_path).await;
        let _ = fs::remove_file(&google_out).await;
        part_paths.push(part_out.to_string_lossy().to_string());
        store.update(id, |j| {
            j.chunks_done = idx;
            j.pages_done = end;
            j.message = format!("Done {label}: {end}/{total_pages} pages done, cleaned, re-initiating");
        });
    }

    store.update(id, |j| {
        j.status = "merging".into();
        j.message = "Merging translated parts".into();
    });
    let final_pdf = job_dir.join("final.pdf");
    let mut args = vec![worker.clone(), "merge".into(),
                        final_pdf.to_string_lossy().to_string()];
    args.extend(part_paths.iter().cloned());
    run_cmd(&py, &args, root).await?;
    for p in &part_paths {
        let _ = fs::remove_file(p).await;
    }
    let _ = fs::remove_dir_all(&chunks_dir).await;
    let _ = fs::remove_dir_all(&parts_dir).await;
    let _ = fs::remove_file(&original).await;

    store.update(id, |j| {
        j.status = "done".into();
        j.current_chunk = String::new();
        j.pages_done = total_pages;
        j.chunks_done = j.chunks_total;
        j.message = format!("Done. {total_pages}/{total_pages} pages translated, exact format preserved.");
    });
    Ok(())
}

#[cfg(test)]
mod detect_tests {
    use super::*;
    #[test]
    fn hindi_detected_not_english() {
        let t = vec!["न्यायालय ने अपील खारिज कर दी।".to_string(),
                     "धारा 86 के तहत आवेदन। Case No. 123".to_string()];
        assert_eq!(detect_source_lang(&t), Some("hi"));
        assert_eq!(resolve_source(&t, "auto"), "hi");
        assert_eq!(resolve_source(&t, "mr"), "mr"); // manual override
    }
    #[test]
    fn bengali_and_english() {
        assert_eq!(detect_source_lang(&["আদালত আপিল খারিজ করেছে।".into()]), Some("bn"));
        assert_eq!(detect_source_lang(&["The court dismissed the appeal.".into()]), Some("en"));
        assert_eq!(detect_source_lang(&["12345".into()]), None);
    }
    #[test]
    fn guard_hi_to_en_unchanged_fails() {
        let orig = vec!["न्यायालय ने अपील खारिज कर दी।".to_string()];
        assert!(verify_translated(&orig, &orig, "auto", "en").is_err());
        let out = vec!["The court dismissed the appeal.".to_string()];
        assert!(verify_translated(&orig, &out, "auto", "en").is_ok());
    }
}
