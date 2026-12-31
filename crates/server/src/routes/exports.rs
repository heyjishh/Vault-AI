//! Agent document exports — the download half of Piece 94.
//!
//! The chat's `export_document` tool records a hand-over in the
//! export store (see [`crate::exports`]); these endpoints serve
//! it. Nothing is rendered at export time: a click re-renders the
//! file from the document's CURRENT text through the Piece 85
//! converters (pdf / docx / rtf), or serves the retained original
//! byte-for-byte — so an export never serves a stale copy.
//! Owner-scoped throughout, and Confidential Vault documents are
//! never served here (the seam refuses them at creation; the
//! download re-checks visibility like every document surface).

use axum::extract::{Path, State};
use axum::Json;
use legal_rag_auth::AuthUser;

use crate::error::ApiError;
use crate::state::AppState;

/// Rendered-format text cap (chars) — the export store's own
/// cap, generous for real documents.
const EXPORT_TEXT_CAP: usize = 1_000_000;

fn bad_request(msg: String) -> ApiError {
    legal_rag_common::Error::BadRequest(msg).into()
}

fn not_found(msg: &str) -> ApiError {
    legal_rag_common::Error::NotFound(msg.to_string()).into()
}

/// The download's file name for one export: the original's own
/// name for an original export, otherwise the document title
/// slugged the way Piece 93's proposal downloads slug it, plus
/// the format as the extension.
pub(crate) fn export_filename(doc_title: &str, format: &str, original_name: Option<&str>) -> String {
    if format == "original" {
        if let Some(name) = original_name {
            if !name.trim().is_empty() {
                return name.to_string();
            }
        }
    }
    let slug: String = doc_title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() { "document".to_string() } else { slug };
    format!("{slug}.{format}")
}

/// GET /api/v1/agent/exports — the caller's export records,
/// newest first. The chat resolves a message's export ids
/// against this list to render its download buttons, exactly
/// like edit ids resolve against the edit list.
pub async fn list_exports(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> Result<Json<Vec<crate::exports::ExportRecord>>, ApiError> {
    Ok(Json(state.exports.list_for(&user.email)))
}

/// GET /api/v1/agent/exports/{id}/download — serve one export's
/// file (attachment). The format was fixed when the export was
/// created: `original` serves the retained uploaded file (404
/// with the established not-retained message when the document
/// predates retention); pdf / docx / rtf render the document's
/// current full text with the Piece 85 converters.
pub async fn download_export(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let rec = state
        .exports
        .get(&user.email, &id)
        .ok_or_else(|| not_found("export not found"))?;
    // The document must still exist and still be visible to this
    // user — the same gate as the vault's original download. A
    // Confidential Vault document can never be behind an export
    // record (the seam refuses them); if one somehow were, it
    // would fail doc_info / visibility here like any stranger's
    // document.
    if state.rag.doc_info(&rec.doc_id).is_none()
        || !crate::routes::matters::doc_visible(&state, &user, &rec.doc_id)
    {
        return Err(not_found("document not found"));
    }
    let (bytes, content_type): (Vec<u8>, &str) = match rec.format.as_str() {
        "original" => {
            let Some((path, _, stored_type)) = crate::originals::resolve_original(&rec.doc_id)
            else {
                return Err(not_found("original file not retained for this document"));
            };
            let bytes = tokio::fs::read(&path).await.map_err(|_| {
                ApiError(legal_rag_common::Error::NotFound(
                    "original file not retained for this document".to_string(),
                ))
            })?;
            (bytes, stored_type)
        }
        "pdf" | "docx" | "rtf" => {
            // Degraded store (B2-4): the render reads chunk text
            // from the store; serving it now would hand back a
            // blank document as success. `original` above serves
            // retained bytes and stays ungated.
            crate::routes::knowledge::ensure_vector_store(&state)?;
            let text = state.rag.document_text(&rec.doc_id, EXPORT_TEXT_CAP).await?;
            match rec.format.as_str() {
                "docx" => (
                    legal_rag_rag::text_to_docx(&text),
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                ),
                "rtf" => (legal_rag_rag::text_to_rtf(&text).into_bytes(), "application/rtf"),
                _ => (legal_rag_rag::text_to_pdf(&text), "application/pdf"),
            }
        }
        other => {
            return Err(bad_request(format!(
                "unknown export format “{other}” (exports are pdf, docx, rtf or original)"
            )))
        }
    };
    let disposition = format!(
        "attachment; filename=\"{}\"",
        rec.filename.replace(['"', '\\', '\n', '\r'], "")
    );
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, content_type.to_string()),
            (axum::http::header::CONTENT_DISPOSITION, disposition),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_filenames_slug_like_the_proposal_downloads() {
        assert_eq!(
            export_filename("Tenancy note (revised) — v2", "pdf", None),
            "Tenancy-note-revised-v2.pdf"
        );
        assert_eq!(export_filename("Hello", "docx", None), "Hello.docx");
        assert_eq!(export_filename("  ", "rtf", None), "document.rtf");
        // An original export keeps the file's own name…
        assert_eq!(
            export_filename("Tenancy note", "original", Some("scan 01.PDF")),
            "scan 01.PDF"
        );
        // …and falls back to the slug when no name is known.
        assert_eq!(export_filename("Tenancy note", "original", None), "Tenancy-note.original");
    }
}
