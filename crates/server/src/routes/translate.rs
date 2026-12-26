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
use crate::translate::{process_job, runtime_status, TranslateJob};

const MAX_UPLOAD_BYTES: u64 = 500 * 1024 * 1024;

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
    mut multipart: Multipart,
) -> Result<Json<serde_json::Value>, ApiError> {
    let rt = runtime_status(&state.translate).await;
    if !rt.ready {
        return Err(legal_rag_common::Error::Upstream(format!(
            "translation runtime not ready on this server; missing: {}",
            rt.missing.join(", ")
        ))
        .into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    let job_dir = state.translate.job_dir(&id);
    tokio::fs::create_dir_all(&job_dir)
        .await
        .map_err(|e| bad(&e.to_string()))?;
    let mut source = "auto".to_string();
    let mut target = "hi".to_string();
    let mut filename = "document.pdf".to_string();
    let mut saved = false;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| bad(&e.to_string()))?
    {
        match field.name().unwrap_or_default() {
            "source" => source = clean_lang(&field.text().await.unwrap_or_default(), "auto"),
            "target" => target = clean_lang(&field.text().await.unwrap_or_default(), "hi"),
            "file" => {
                if let Some(name) = field.file_name() {
                    if !name.trim().is_empty() {
                        filename = name.to_string();
                    }
                }
                let path = job_dir.join("original.pdf");
                let mut file = tokio::fs::File::create(&path)
                    .await
                    .map_err(|e| bad(&e.to_string()))?;
                let mut total: u64 = 0;
                let mut head: Vec<u8> = Vec::new();
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|e| bad(&e.to_string()))?
                {
                    total += chunk.len() as u64;
                    if total > MAX_UPLOAD_BYTES {
                        let _ = tokio::fs::remove_dir_all(&job_dir).await;
                        return Err(bad("PDF over 500 MB"));
                    }
                    if head.len() < 5 {
                        head.extend_from_slice(&chunk[..chunk.len().min(5 - head.len())]);
                    }
                    file.write_all(&chunk)
                        .await
                        .map_err(|e| bad(&e.to_string()))?;
                }
                if head != b"%PDF-" {
                    let _ = tokio::fs::remove_dir_all(&job_dir).await;
                    return Err(bad("uploaded file is not a PDF"));
                }
                saved = total > 0;
            }
            _ => {}
        }
    }
    if !saved {
        let _ = tokio::fs::remove_dir_all(&job_dir).await;
        return Err(bad("no PDF file uploaded"));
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
        chunks_total: 0,
        chunks_done: 0,
        current_chunk: String::new(),
        error: None,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    state.translate.insert(job);
    let store = state.translate.clone();
    let llm = state.llm_uncached.clone();
    let job_id = id.clone();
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
    let path = state.translate.job_dir(&id).join("final.pdf");
    let bytes = tokio::fs::read(&path).await.map_err(|_| not_found())?;
    let stem = job
        .filename
        .trim_end_matches(".pdf")
        .trim_end_matches(".PDF")
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect::<String>();
    let stem = if stem.is_empty() { "document".to_string() } else { stem };
    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("{disposition}; filename=\"{stem}-{}-{}.pdf\"", job.source, job.target),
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
