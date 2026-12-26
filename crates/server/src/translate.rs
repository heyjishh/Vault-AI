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
//! + Google Translate text mode + shaped rebuild.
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
    pub chunks_total: u64,
    pub chunks_done: u64,
    pub current_chunk: String,
    pub error: Option<String>,
    pub created_at: String,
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
    if !mock {
        if !node { missing.push("node".into()); }
        if !chrome { missing.push("Google Chrome/Chromium (or CHROME_PATH)".into()); }
        if !playwright { missing.push("playwright-core (npm install in tools/translate)".into()); }
    }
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

pub async fn process_job(store: Arc<TranslateStore>, id: String) {
    let job_dir = store.job_dir(&id);
    if let Err(e) = process_inner(&store, &id, &job_dir).await {
        store.update(&id, |j| {
            j.status = "failed".into();
            j.error = Some(e.clone());
            j.message = e;
        });
    }
}

async fn process_inner(
    store: &TranslateStore,
    id: &str,
    job_dir: &PathBuf,
) -> Result<(), String> {
    let (source, target) = {
        let map = store.jobs.lock().unwrap();
        let j = map.get(id).ok_or("job vanished")?;
        (j.source.clone(), j.target.clone())
    };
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
                } else {
                    run_cmd("node", &[
                        root.join("browser/translate-text.mjs").to_string_lossy().to_string(),
                        blocks.to_string_lossy().to_string(),
                        translated.to_string_lossy().to_string(),
                        source.clone(), target.clone(),
                    ], root).await?;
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
                j.message = format!("Done {label} (OCR), cleaned, re-initiating for next pages");
            });
            continue;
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
        let _ = fs::remove_file(&chunk_path).await;
        let _ = fs::remove_file(&google_out).await;
        part_paths.push(part_out.to_string_lossy().to_string());
        store.update(id, |j| {
            j.chunks_done = idx;
            j.message = format!("Done {label}, cleaned, re-initiating for next pages");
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
        j.message = format!("Done. {total_pages} pages translated, exact format preserved.");
    });
    Ok(())
}
