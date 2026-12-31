//! Translate API — auth-gated PDF translation jobs.
//!
//! - `GET  /api/v1/translate/status`           runtime readiness
//! - `POST /api/v1/translate/jobs`             multipart: file, source, target
//! - `GET  /api/v1/translate/jobs`             caller's jobs
//! - `GET  /api/v1/translate/jobs/{id}`        job progress
//! - `GET  /api/v1/translate/jobs/{id}/download`  final.pdf (attachment)
//! - `GET  /api/v1/translate/jobs/{id}/view`      final.pdf (inline/print)

use axum::extract::{Multipart, Path, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::Json;
use legal_rag_auth::AuthUser;
use tokio::io::AsyncWriteExt;

use crate::error::ApiError;
use crate::state::AppState;
use crate::translate::{
    detect_format, output_format_for, process_job, runtime_status, TranslateJob,
};

const MAX_UPLOAD_BYTES: u64 = 500 * 1024 * 1024;

/// Retained jobs per user (each can hold a 500 MB source plus
/// outputs): bounds aggregate translate disk per user.
/// `LEGAL_RAG_TRANSLATE_MAX_JOBS_PER_USER`, default 20.
fn max_jobs_per_user() -> usize {
    std::env::var("LEGAL_RAG_TRANSLATE_MAX_JOBS_PER_USER")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(20)
}

/// A staging slot held against the per-user cap from before any
/// bytes are staged until the job is inserted; dropping it
/// unconverted (any staging failure) releases the slot.
struct JobReservation<'a> {
    store: &'a crate::translate::TranslateStore,
    owner: String,
    armed: bool,
}

impl Drop for JobReservation<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.store.release_reservation(&self.owner);
        }
    }
}

fn reserve_job<'a>(state: &'a AppState, email: &str) -> Result<JobReservation<'a>, ApiError> {
    if state.translate.try_reserve(email, max_jobs_per_user()) {
        Ok(JobReservation {
            store: &state.translate,
            owner: email.to_string(),
            armed: true,
        })
    } else {
        Err(legal_rag_common::Error::TooManyRequests(format!(
            "too many translation jobs — delete an old job first (limit {})",
            max_jobs_per_user()
        ))
        .into())
    }
}

/// Convert the held reservation into the retained job.
fn insert_reserved(state: &AppState, job: TranslateJob, reservation: &mut JobReservation) {
    state.translate.insert_reserved(job);
    reservation.armed = false;
}

/// Read a small text field with a hard cap (never buffer a whole
/// multipart field of attacker-chosen size).
async fn read_text_capped(field: &mut axum::extract::multipart::Field<'_>) -> String {
    let mut out: Vec<u8> = Vec::new();
    while let Ok(Some(chunk)) = field.chunk().await {
        if out.len() < 1024 {
            out.extend_from_slice(&chunk[..chunk.len().min(1024 - out.len())]);
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn bad(msg: &str) -> ApiError {
    legal_rag_common::Error::BadRequest(msg.to_string()).into()
}

fn not_found() -> ApiError {
    legal_rag_common::Error::NotFound("translate job not found".into()).into()
}

fn clean_lang(s: &str, default: &str) -> String {
    let v: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if v.is_empty() { default.to_string() } else { v }
}

pub async fn status(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> Json<crate::translate::RuntimeStatus> {
    Json(runtime_status(&state.translate).await)
}

pub async fn create_job(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    multipart: Multipart,
) -> Result<Json<serde_json::Value>, ApiError> {
    let rt = runtime_status(&state.translate).await;
    if !rt.ready {
        return Err(legal_rag_common::Error::Upstream(format!(
            "translation runtime not ready on this server; missing: {}",
            rt.missing.join(", ")
        ))
        .into());
    }
    let mut reservation = reserve_job(&state, &user.email)?;
    let id = uuid::Uuid::new_v4().to_string();
    let job_dir = state.translate.job_dir(&id);
    // Any failure after the dir exists removes the partial job
    // and (via the reservation's Drop) releases the cap slot.
    match create_job_inner(&state, &user, multipart, &id, &job_dir, &mut reservation).await {
        Ok(v) => Ok(v),
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&job_dir).await;
            Err(e)
        }
    }
}

async fn create_job_inner(
    state: &AppState,
    user: &legal_rag_auth::User,
    mut multipart: Multipart,
    id: &str,
    job_dir: &std::path::Path,
    reservation: &mut JobReservation<'_>,
) -> Result<Json<serde_json::Value>, ApiError> {
    tokio::fs::create_dir_all(job_dir)
        .await
        .map_err(|e| bad(&e.to_string()))?;
    let mut source = "auto".to_string();
    let mut target = "hi".to_string();
    let mut output_choice = "exact".to_string();
    let mut filename = "document.pdf".to_string();
    let mut saved = false;
    let mut input_format = "pdf".to_string();
    // Cumulative across fields: a repeated file field must not
    // reset the size accounting (and is refused outright).
    let mut total: u64 = 0;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| bad(&e.to_string()))?
    {
        match field.name().unwrap_or_default() {
            "source" => source = clean_lang(&read_text_capped(&mut field).await, "auto"),
            "target" => target = clean_lang(&read_text_capped(&mut field).await, "hi"),
            "format" => {
                let v = read_text_capped(&mut field).await;
                output_choice = if v.trim().eq_ignore_ascii_case("txt") { "txt".into() } else { "exact".into() };
            }
            "file" => {
                if saved {
                    return Err(bad("one file per translation job"));
                }
                if let Some(name) = field.file_name() {
                    if !name.trim().is_empty() {
                        filename = name.to_string();
                    }
                }
                let path = job_dir.join("original.bin");
                let mut file = tokio::fs::File::create(&path)
                    .await
                    .map_err(|e| bad(&e.to_string()))?;
                let mut head: Vec<u8> = Vec::new();
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|e| bad(&e.to_string()))?
                {
                    total += chunk.len() as u64;
                    if total > MAX_UPLOAD_BYTES {
                        return Err(bad("file over 500 MB"));
                    }
                    if head.len() < 65536 {
                        head.extend_from_slice(&chunk[..chunk.len().min(65536 - head.len())]);
                    }
                    file.write_all(&chunk)
                        .await
                        .map_err(|e| bad(&e.to_string()))?;
                }
                drop(file);
                let (fmt, ext) = detect_format(&head, &filename).map_err(|e| bad(&e))?;
                input_format = fmt.to_string();
                let dest = job_dir.join(format!("original.{ext}"));
                if dest != path {
                    tokio::fs::rename(&path, &dest)
                        .await
                        .map_err(|e| bad(&e.to_string()))?;
                }
                saved = total > 0;
            }
            _ => {
                // Drain unknown fields chunked, capped: never stage
                // or buffer them.
                let mut drained: u64 = 0;
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|e| bad(&e.to_string()))?
                {
                    drained += chunk.len() as u64;
                    if drained > 1024 * 1024 {
                        return Err(bad("unexpected multipart field too large"));
                    }
                }
            }
        }
    }
    if !saved {
        return Err(bad("no file uploaded (PDF, image, .docx or .txt)"));
    }
    let job = TranslateJob {
        id: id.to_string(),
        owner: user.email.clone(),
        filename,
        status: "queued".into(),
        message: "Queued".into(),
        source,
        target,
        total_pages: 0,
        pages_done: 0,
        progress_pct: 0,
        progress_unit: "pages".into(),
        chunks_total: 0,
        chunks_done: 0,
        current_chunk: String::new(),
        error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        updated_at: chrono::Utc::now().to_rfc3339(),
        output_format: if output_choice == "txt" { "txt".into() } else { output_format_for(&input_format).to_string() },
        input_format,
        source_kind: "upload".into(),
        output_choice: output_choice.clone(),
        pages_state: Vec::new(), workers: 0, queue_position: 0, pages_per_min: 0.0,
    };
    insert_reserved(state, job, reservation);
    let store = state.translate.clone();
    let llm = state.llm_uncached.clone();
    let job_id = id.to_string();
    tokio::spawn(async move { process_job(store, llm, job_id).await });
    Ok(Json(serde_json::json!({ "id": id })))
}

pub async fn list_jobs(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> Json<Vec<TranslateJob>> {
    Json(state.translate.list_for(&user.email))
}

pub async fn get_job(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<TranslateJob>, ApiError> {
    state
        .translate
        .get(&user.email, &id)
        .map(Json)
        .ok_or_else(not_found)
}

async fn serve_final(
    state: AppState,
    email: String,
    id: String,
    disposition: &str,
) -> Result<axum::response::Response, ApiError> {
    let job = state.translate.get(&email, &id).ok_or_else(not_found)?;
    if job.status != "done" {
        return Err(bad("translation is not finished yet"));
    }
    let ext = job.output_format.clone();
    let path = state.translate.job_dir(&id).join(format!("final.{ext}"));
    let bytes = tokio::fs::read(&path).await.map_err(|_| not_found())?;
    let stem = job
        .filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&job.filename)
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect::<String>();
    let stem = if stem.is_empty() { "document".to_string() } else { stem };
    Ok((
        [
            (
                header::CONTENT_TYPE,
                match ext.as_str() {
                    "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                    "txt" => "text/plain; charset=utf-8",
                    _ => "application/pdf",
                }
                .to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("{disposition}; filename=\"{stem}-{}-{}.{ext}\"", job.source, job.target),
            ),
        ],
        bytes,
    )
        .into_response())
}

pub async fn download(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    serve_final(state, user.email, id, "attachment").await
}

pub async fn view(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    serve_final(state, user.email, id, "inline").await
}

/// GET /api/v1/translate/sources — caller's own Vault documents
/// (non-corpus, owner-stamped; admin sees own + visible) and Private
/// Vault documents (only while unlocked). Corpus never listed.
pub async fn sources(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> Json<serde_json::Value> {
    let vault: Vec<serde_json::Value> = state
        .rag
        .list_documents()
        .into_iter()
        .filter(|d| !d.is_corpus())
        .filter(|d| {
            d.uploaded_by.as_deref() == Some(user.id.as_str())
                || (user.role == "admin"
                    && crate::routes::matters::doc_visible(&state, &user, &d.id))
        })
        .map(|d| {
            let orig = crate::originals::resolve_original(&d.id);
            let (filename, format) = match &orig {
                Some((_, name, _)) => {
                    let fmt = detect_format(&[], name)
                        .map(|(f, _)| f)
                        .unwrap_or("unsupported");
                    // Extension-only guess is wrong for txt-vs-binary;
                    // refine by extension directly.
                    let ext = name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
                    let fmt = match ext.as_str() {
                        "pdf" => "pdf",
                        "docx" => "docx",
                        "txt" | "text" => "txt",
                        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "tiff" | "gif" => "image",
                        _ => fmt,
                    };
                    (name.clone(), fmt)
                }
                None => (d.title.clone(), "unsupported"),
            };
            serde_json::json!({
                "id": d.id, "title": d.title, "filename": filename,
                "format": format, "has_original": orig.is_some(),
                "chars": d.chars,
            })
        })
        .collect();
    let private_locked = !state.private_vault.is_unlocked(&user.id);
    let private: Vec<serde_json::Value> = if private_locked {
        Vec::new()
    } else {
        state
            .private_vault
            .list_docs(&user.id)
            .unwrap_or_default()
            .into_iter()
            .map(|d| serde_json::json!({
                "id": d.id, "title": d.title, "filename": format!("{}.txt", d.title),
                "format": "txt", "has_original": true, "chars": 0,
            }))
            .collect()
    };
    Json(serde_json::json!({
        "vault": vault, "private": private, "private_locked": private_locked,
    }))
}

#[derive(serde::Deserialize)]
pub struct FromVault {
    /// "vault" | "private"
    pub vault: String,
    pub doc_id: String,
    pub source: Option<String>,
    pub target: Option<String>,
    pub format: Option<String>,
}

/// POST /api/v1/translate/jobs/from-vault — pull caller's own Vault
/// original (or decrypted Private Vault text while unlocked) as the
/// job source. Owner-scoped; contents never logged.
pub async fn create_job_from_vault(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<FromVault>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let rt = runtime_status(&state.translate).await;
    if !rt.ready {
        return Err(legal_rag_common::Error::Upstream(format!(
            "translation runtime not ready on this server; missing: {}",
            rt.missing.join(", ")
        ))
        .into());
    }
    let mut reservation = reserve_job(&state, &user.email)?;
    let source = clean_lang(body.source.as_deref().unwrap_or("auto"), "auto");
    let target = clean_lang(body.target.as_deref().unwrap_or("hi"), "hi");
    let output_choice = if body.format.as_deref().unwrap_or("exact").eq_ignore_ascii_case("txt") {
        "txt".to_string()
    } else { "exact".to_string() };
    // Exactly one of `bytes` (private-vault text, already in
    // RAM decrypted) / `file` (vault original, copied from disk)
    // is set. The original's size is checked from metadata and
    // only its head is read for format detection — the whole
    // file never enters RAM.
    let (bytes, file, filename, source_kind) = if body.vault == "private" {
        if !state.private_vault.is_unlocked(&user.id) {
            return Err(bad("your confidential vault is locked — unlock it first"));
        }
        let (title, text) = state
            .private_vault
            .doc_text(&user.id, &body.doc_id)
            .map_err(|_| not_found())?;
        if text.is_empty() {
            return Err(bad("document is empty"));
        }
        if text.len() as u64 > MAX_UPLOAD_BYTES {
            return Err(bad("file over 500 MB"));
        }
        (Some(text.into_bytes()), None, format!("{title}.txt"), "private_vault")
    } else if body.vault == "vault" {
        let doc = state.rag.doc_info(&body.doc_id).ok_or_else(not_found)?;
        let own = doc.uploaded_by.as_deref() == Some(user.id.as_str());
        if doc.is_corpus()
            || !(own
                || (user.role == "admin"
                    && crate::routes::matters::doc_visible(&state, &user, &doc.id)))
        {
            return Err(not_found());
        }
        let (path, name, _) = crate::originals::resolve_original(&doc.id).ok_or_else(|| {
            bad("original file not retained for this document — re-upload it to translate")
        })?;
        let len = tokio::fs::metadata(&path)
            .await
            .map_err(|_| not_found())?
            .len();
        if len == 0 {
            return Err(bad("document is empty"));
        }
        if len > MAX_UPLOAD_BYTES {
            return Err(bad("file over 500 MB"));
        }
        (None, Some(path), name, "vault")
    } else {
        return Err(bad("vault must be 'vault' or 'private'"));
    };
    let head: Vec<u8> = match (&bytes, &file) {
        (Some(bytes), _) => bytes[..bytes.len().min(65536)].to_vec(),
        (None, Some(path)) => {
            use tokio::io::AsyncReadExt;
            let mut head = Vec::new();
            tokio::fs::File::open(path)
                .await
                .map_err(|_| not_found())?
                .take(65536)
                .read_to_end(&mut head)
                .await
                .map_err(|_| not_found())?;
            head
        }
        (None, None) => unreachable!(),
    };
    let (fmt, ext) = detect_format(&head, &filename).map_err(|e| bad(&e))?;
    let id = uuid::Uuid::new_v4().to_string();
    let job_dir = state.translate.job_dir(&id);
    let staged = async {
        tokio::fs::create_dir_all(&job_dir)
            .await
            .map_err(|e| bad(&e.to_string()))?;
        let dest = job_dir.join(format!("original.{ext}"));
        match (&bytes, &file) {
            (Some(bytes), _) => tokio::fs::write(&dest, bytes)
                .await
                .map_err(|e| bad(&e.to_string())),
            (None, Some(path)) => tokio::fs::copy(path, &dest)
                .await
                .map(|_| ())
                .map_err(|e| bad(&e.to_string())),
            (None, None) => unreachable!(),
        }
    }
    .await;
    if let Err(e) = staged {
        let _ = tokio::fs::remove_dir_all(&job_dir).await;
        return Err(e);
    }
    let job = TranslateJob {
        id: id.clone(),
        owner: user.email.clone(),
        filename,
        status: "queued".into(),
        message: "Queued".into(),
        source,
        target,
        total_pages: 0,
        pages_done: 0,
        progress_pct: 0,
        progress_unit: "pages".into(),
        chunks_total: 0,
        chunks_done: 0,
        current_chunk: String::new(),
        error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        updated_at: chrono::Utc::now().to_rfc3339(),
        input_format: fmt.to_string(),
        output_format: if output_choice == "txt" { "txt".into() } else { output_format_for(fmt).to_string() },
        source_kind: source_kind.into(),
        output_choice: output_choice.clone(),
        pages_state: Vec::new(), workers: 0, queue_position: 0, pages_per_min: 0.0,
    };
    insert_reserved(&state, job, &mut reservation);
    let store = state.translate.clone();
    let llm = state.llm_uncached.clone();
    let job_id = id.clone();
    tokio::spawn(async move { process_job(store, llm, job_id).await });
    Ok(Json(serde_json::json!({ "id": id })))
}

/// DELETE /api/v1/translate/jobs/{id} — owner-scoped; removes the
/// job, its retained source and all outputs. Running workers stop
/// at their next checkpoint (cancelled set).
pub async fn delete_job(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.translate.remove(&user.email, &id) {
        return Err(not_found());
    }
    let _ = tokio::fs::remove_dir_all(state.translate.job_dir(&id)).await;
    Ok(Json(serde_json::json!({ "deleted": id })))
}

#[derive(serde::Deserialize)]
pub struct Rerun {
    pub target: Option<String>,
    pub source: Option<String>,
    pub format: Option<String>,
}

/// POST /api/v1/translate/jobs/{id}/rerun — change language and/or
/// output format without re-upload: clones the retained source into
/// a fresh queued job (owner-scoped).
pub async fn rerun_job(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<Rerun>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let mut reservation = reserve_job(&state, &user.email)?;
    let old = state.translate.get(&user.email, &id).ok_or_else(not_found)?;
    let old_dir = state.translate.job_dir(&id);
    let mut retained: Option<(std::path::PathBuf, String)> = None;
    let mut rd = tokio::fs::read_dir(&old_dir).await.map_err(|_| not_found())?;
    while let Ok(Some(e)) = rd.next_entry().await {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(ext) = name.strip_prefix("retained.") {
            retained = Some((e.path(), ext.to_string()));
        }
    }
    let (src_path, ext) = retained.ok_or_else(|| {
        bad("source file was not retained for this job — please re-upload to change language")
    })?;
    let target = clean_lang(body.target.as_deref().unwrap_or(&old.target), &old.target);
    let source = clean_lang(body.source.as_deref().unwrap_or("auto"), "auto");
    let output_choice = match body.format.as_deref() {
        Some(f) if f.eq_ignore_ascii_case("txt") => "txt".to_string(),
        Some(_) => "exact".to_string(),
        None => old.output_choice.clone(),
    };
    // Size-check the retained source before staging the copy.
    let retained_len = tokio::fs::metadata(&src_path)
        .await
        .map_err(|_| not_found())?
        .len();
    if retained_len == 0 {
        return Err(bad("document is empty"));
    }
    if retained_len > MAX_UPLOAD_BYTES {
        return Err(bad("file over 500 MB"));
    }
    let new_id = uuid::Uuid::new_v4().to_string();
    let job_dir = state.translate.job_dir(&new_id);
    let staged = async {
        tokio::fs::create_dir_all(&job_dir)
            .await
            .map_err(|e| bad(&e.to_string()))?;
        let copied = tokio::fs::copy(&src_path, job_dir.join(format!("original.{ext}")))
            .await
            .map_err(|e| bad(&e.to_string()))?;
        if copied > MAX_UPLOAD_BYTES {
            return Err(bad("file over 500 MB"));
        }
        Ok::<(), ApiError>(())
    }
    .await;
    if let Err(e) = staged {
        let _ = tokio::fs::remove_dir_all(&job_dir).await;
        return Err(e);
    }
    let job = TranslateJob {
        id: new_id.clone(),
        owner: user.email.clone(),
        filename: old.filename.clone(),
        status: "queued".into(),
        message: "Queued".into(),
        source,
        target,
        total_pages: 0, pages_done: 0, progress_pct: 0,
        progress_unit: "pages".into(),
        chunks_total: 0, chunks_done: 0,
        current_chunk: String::new(), error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        updated_at: chrono::Utc::now().to_rfc3339(),
        input_format: old.input_format.clone(),
        output_format: if output_choice == "txt" { "txt".into() } else { output_format_for(&old.input_format).to_string() },
        source_kind: old.source_kind.clone(),
        output_choice,
        pages_state: Vec::new(), workers: 0, queue_position: 0, pages_per_min: 0.0,
    };
    insert_reserved(&state, job, &mut reservation);
    let store = state.translate.clone();
    let llm = state.llm_uncached.clone();
    let job_id = new_id.clone();
    tokio::spawn(async move { process_job(store, llm, job_id).await });
    Ok(Json(serde_json::json!({ "id": new_id })))
}
