//! `/api/v1/vault/*` — document intake (S3 + direct upload) and management.
//!
//! Intake feeds raw bytes into the RAG-Anything pipeline
//! (`process_document_complete` / `process_documents_batch`).

use axum::extract::{Path, Query, State};
use axum::Json;
use legal_rag_auth::{AdminUser, AuthUser};
use legal_rag_rag::filter_supported_files;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use zeroize::Zeroize;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct UploadRequest {
    pub title: String,
    pub file_name: String,
    /// Pasted text content (for .txt/.md).
    pub text: Option<String>,
    /// Base64-encoded raw file bytes (for PDFs and other binary formats).
    pub content_base64: Option<String>,
    /// File the document under this matter (default matter when omitted).
    pub matter_id: Option<String>,
    /// Password for a password-protected input file (PDFs). The file is
    /// decrypted in memory before extraction; the password is zeroized
    /// once decryption returns, and is never stored or logged. Ignored
    /// for unprotected files; absent for unprotected uploads as before.
    pub file_password: Option<String>,
    /// Legal-validity metadata (jurisdiction / in-force dates / what
    /// superseded this document) — all optional, dates as YYYY-MM-DD.
    pub jurisdiction: Option<String>,
    pub effective_from: Option<String>,
    pub effective_to: Option<String>,
    pub superseded_by: Option<String>,
    /// Citator metadata overrides (FIX 1): deciding forum ("High Court",
    /// "AAR", …), state code or name ("MH", "Maharashtra"), decision
    /// date (YYYY-MM-DD), and — for AAR/AAAR rulings — the applicant.
    /// Overrides win over ingest inference; unknown forum/state values
    /// are rejected (400) rather than silently dropped.
    pub forum: Option<String>,
    pub state: Option<String>,
    pub decided_on: Option<String>,
    pub applicant: Option<String>,
}

/// A `YYYY-MM-DD` date string (shape check only).
fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && s.chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// Build a `DocMeta` from optional request fields, rejecting malformed
/// dates and unknown forum/state values. Returns `Ok(None)` when no
/// field was supplied.
fn meta_from_fields(
    jurisdiction: &Option<String>,
    effective_from: &Option<String>,
    effective_to: &Option<String>,
    superseded_by: &Option<String>,
    forum: &Option<String>,
    state: &Option<String>,
    decided_on: &Option<String>,
    applicant: &Option<String>,
) -> Result<Option<legal_rag_rag::DocMeta>, ApiError> {
    let clean = |o: &Option<String>| o.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let (jurisdiction, effective_from, effective_to, superseded_by) = (
        clean(jurisdiction),
        clean(effective_from),
        clean(effective_to),
        clean(superseded_by),
    );
    let (forum_raw, state_raw, decided_on, applicant) = (
        clean(forum),
        clean(state),
        clean(decided_on),
        clean(applicant),
    );
    if jurisdiction.is_none()
        && effective_from.is_none()
        && effective_to.is_none()
        && superseded_by.is_none()
        && forum_raw.is_none()
        && state_raw.is_none()
        && decided_on.is_none()
        && applicant.is_none()
    {
        return Ok(None);
    }
    for d in [&effective_from, &effective_to, &decided_on].into_iter().flatten() {
        if !valid_date(d) {
            return Err(legal_rag_common::Error::BadRequest(format!(
                "dates must be YYYY-MM-DD, got '{d}'"
            ))
            .into());
        }
    }
    let forum = match forum_raw {
        None => None,
        Some(raw) => match legal_rag_rag::citator_v2::parse_forum(&raw) {
            Some(f) => Some(legal_rag_rag::citator_v2::forum_to_stored(f).to_string()),
            None => {
                return Err(legal_rag_common::Error::BadRequest(format!(
                    "unknown forum '{raw}'"
                ))
                .into())
            }
        },
    };
    let state = match state_raw {
        None => None,
        Some(raw) => match legal_rag_rag::citator_v2::normalize_request_state(&raw) {
            Some(code) => Some(code),
            None => {
                return Err(legal_rag_common::Error::BadRequest(format!(
                    "unknown state '{raw}'"
                ))
                .into())
            }
        },
    };
    Ok(Some(legal_rag_rag::DocMeta {
        jurisdiction,
        effective_from,
        effective_to,
        superseded_by,
        forum,
        state,
        decided_on,
        applicant,
        // Phase C provenance is stamped by the apply endpoint,
        // never by an upload.
        ..Default::default()
    }))
}

#[derive(Serialize)]
pub struct IngestReport {
    pub documents: usize,
    pub chunks: usize,
    pub entities: usize,
    pub relations: usize,
    pub modal_processed: usize,
    /// The indexed document id (single-document uploads).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
    /// The matter the document was filed under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matter_id: Option<String>,
    /// S3 keys skipped because the object is an encrypted PDF (P2: a
    /// per-file password map is a later phase, so encrypted objects are
    /// skipped with a clear per-file record while the batch continues).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_encrypted: Vec<String>,
    /// Per-file failures from the batch (including download failures).
    /// Empty for single-document uploads.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<FailedIngest>,
}

/// One file's batch failure, surfaced instead of swallowed.
#[derive(Serialize)]
pub struct FailedIngest {
    pub file: String,
    pub error: String,
}

/// Split downloaded S3 objects into (ingestible, encrypted-PDF skipped).
/// Only `.pdf` objects are probed; anything else passes through.
pub(crate) fn split_encrypted_s3(
    items: Vec<(String, Vec<u8>)>,
) -> (Vec<(String, Vec<u8>)>, Vec<String>) {
    let mut kept = Vec::new();
    let mut skipped = Vec::new();
    for (key, bytes) in items {
        if key.to_lowercase().ends_with(".pdf")
            && legal_rag_ingest::pdf_password::is_encrypted_pdf(&bytes)
        {
            skipped.push(key);
        } else {
            kept.push((key, bytes));
        }
    }
    (kept, skipped)
}

/// Upload a document directly (pasted text or base64 file bytes).
/// Piece 72: stream an ingest's response — first frame at once,
/// then a whitespace heartbeat every 10s while the ingest runs,
/// then the JSON report (or a `{"error": …}` body the client
/// unwraps). Why: the public tunnel relay answers 504 to any
/// request whose FIRST frame takes over 55s, and a large file's
/// ingest (extraction + chunking + embeddings + augmentation)
/// runs for minutes — a synchronous completion could never
/// answer in time through the public site (JISHAN's
/// income-tax-act-1961-section-2.rtf died exactly this way,
/// 2026-11-01). With frames flowing, the relay's 300s idle
/// window keeps re-arming and the ingest may take as long as it
/// takes. Used by the single-shot upload and both chunked
/// completions (vault + private vault).
pub(crate) fn streaming_ingest_response<F>(fut: F) -> axum::response::Response
where
    F: std::future::Future<Output = Result<serde_json::Value, ApiError>> + Send + 'static,
{
    use axum::body::Body;
    use axum::response::IntoResponse as _;
    let (tx, rx) = tokio::sync::mpsc::channel::<
        Result<axum::body::Bytes, std::convert::Infallible>,
    >(16);
    tokio::spawn(async move {
        // The first frame goes out immediately — that is the one
        // the relay's 55s first-frame deadline is waiting for.
        if tx
            .send(Ok(axum::body::Bytes::from_static(b"\n")))
            .await
            .is_err()
        {
            return;
        }
        tokio::pin!(fut);
        loop {
            tokio::select! {
                done = &mut fut => {
                    let payload = match done {
                        Ok(v) => serde_json::to_vec(&v).unwrap_or_default(),
                        Err(e) => serde_json::to_vec(
                            &serde_json::json!({ "error": e.0.to_string() }),
                        )
                        .unwrap_or_default(),
                    };
                    let _ = tx.send(Ok(axum::body::Bytes::from(payload))).await;
                    break;
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {
                    if tx
                        .send(Ok(axum::body::Bytes::from_static(b"\n")))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        Body::from_stream(stream),
    )
        .into_response()
}

pub async fn upload_document(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(mut body): Json<UploadRequest>,
) -> Result<axum::response::Response, ApiError> {
    use base64::Engine as _;
    crate::routes::billing::ensure_quota(&state, &user.id)?;
    // `pasted` distinguishes typed/pasted text from an uploaded file:
    // both reach the same ingest, but their retained originals differ
    // (Piece 29) — a file keeps its bytes and name, pasted text is
    // stored as a .txt named after its title.
    let (bytes, pasted): (Vec<u8>, bool) = match (body.content_base64.take(), body.text.take()) {
        (Some(b64), _) => (
            base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| {
                    legal_rag_common::Error::BadRequest(format!("invalid base64 content: {e}"))
                })?,
            false,
        ),
        (None, Some(text)) => (text.into_bytes(), true),
        (None, None) => {
            return Err(legal_rag_common::Error::BadRequest(
                "upload needs either text or content_base64".to_string(),
            )
            .into())
        }
    };
    Ok(streaming_ingest_response(async move {
        run_upload(&state, &user, body, bytes, pasted)
            .await
            .map(|r| serde_json::to_value(&r).unwrap_or(serde_json::Value::Null))
    }))
}

/// Shared completion for every vault upload path — the single-shot
/// JSON route above and chunked-upload completion (routes::uploads):
/// size cap, filing, metadata, ingest, billing. Identical behaviour
/// whichever transport carried the bytes.
pub(crate) async fn run_upload(
    state: &AppState,
    user: &legal_rag_auth::User,
    mut body: UploadRequest,
    bytes: Vec<u8>,
    pasted_text: bool,
) -> Result<IngestReport, ApiError> {
    if bytes.is_empty() {
        return Err(legal_rag_common::Error::BadRequest("empty upload".to_string()).into());
    }
    crate::routes::uploads::check_file_size(&body.file_name, bytes.len() as u64)?;
    // Resolve the filing matter up front (unknown id → 404). Filing
    // into a space brief requires an editor+ role there; into a
    // spaceless brief, its creator/admin (default brief excepted) —
    // uploading into someone else's spaceless brief locks them out
    // of rename/delete just like attaching there does.
    let (target_matter, target) = match &body.matter_id {
        Some(mid) if !mid.trim().is_empty() => {
            let matter = state
                .matters
                .get(mid)
                .ok_or_else(|| legal_rag_common::Error::NotFound("workspace not found".to_string()))?;
            crate::routes::matters::require_filing_change(state, user, &matter, None)?;
            (Some(mid.clone()), Some(matter))
        }
        _ => {
            let id = state.matters.default_id();
            let matter = id.as_deref().and_then(|id| state.matters.get(id));
            (id, matter)
        }
    };
    // Validate legal-validity metadata before doing any ingest work.
    let meta = meta_from_fields(
        &body.jurisdiction,
        &body.effective_from,
        &body.effective_to,
        &body.superseded_by,
        &body.forum,
        &body.state,
        &body.decided_on,
        &body.applicant,
    )?;
    // Take the file password out of the request body so it cannot leak
    // through any later use of `body`; zeroize it the moment decryption
    // has returned, on success and on error alike.
    let mut file_password = body.file_password.take();
    let scope = legal_rag_rag::usage::new_scope();
    let report_result = legal_rag_rag::usage::scope_usage(scope.clone(), async {
        state
            .rag
            .process_document_complete_with_password(
                &body.file_name,
                &bytes,
                Some(body.title.clone()),
                None,
                file_password.as_deref(),
                None,
            )
            .await
    })
    .await;
    if let Some(pw) = file_password.as_mut() {
        pw.zeroize();
    }
    drop(file_password);
    let report = report_result?;
    // Dedup gate (audit round 2): document ids are content-derived,
    // so a byte-identical re-upload lands on the existing document
    // (ingest skips it: 0 chunks) whose owner stays the first
    // uploader. Filing that document into a Space matter would
    // re-share someone else's document to every member (editors
    // could edit/delete it) — mirror attach: only the owner or an
    // admin may grant. Unowned pre-existing documents (legacy /
    // corpus) are admin-only here too. A non-owner dedup into a
    // spaceless/default matter is a no-op success: no filing, no
    // original overwrite, no metadata merge, and the doc_id is
    // returned only when the caller can already see the document
    // (no own copy is made — ownership is single-stamp by design).
    let dedup = report.chunks == 0;
    let owner = state
        .rag
        .doc_info(&report.doc_id)
        .and_then(|d| d.uploaded_by);
    let may_grant = !dedup || owner.as_deref() == Some(user.id.as_str()) || user.role == "admin";
    if !may_grant {
        if target.as_ref().map(|m| m.space_id.is_some()).unwrap_or(false) {
            return Err(legal_rag_common::Error::Forbidden(
                "this exact document already exists and belongs to another user; only its owner can file it into a Space workspace".to_string(),
            )
            .into());
        }
        crate::routes::billing::settle_matter(
            state,
            user,
            &scope,
            "upload",
            &body.file_name,
            "direct upload (duplicate of an existing document; nothing filed)",
            "0 chunks · duplicate",
            0,
            None,
        );
        return Ok(IngestReport {
            documents: 1,
            chunks: 0,
            entities: 0,
            relations: 0,
            modal_processed: 0,
            doc_id: crate::routes::matters::doc_visible(state, user, &report.doc_id)
                .then(|| report.doc_id.clone()),
            matter_id: None,
            skipped_encrypted: Vec::new(),
            failed: Vec::new(),
        });
    }
    // Piece 29: retain the ORIGINAL upload alongside the indexed
    // document, so a source can later open the file the user actually
    // sent — not just its extracted text. A failed save only logs:
    // the document is already indexed and searchable, and ingest must
    // never fail because bookkeeping did. (The Confidential Vault
    // seals through a different path and never lands here, so no
    // plaintext original of a private document is ever written.)
    {
        let (display_name, forced_ext) = if pasted_text {
            (format!("{}.txt", body.title.trim()), Some("txt"))
        } else {
            (body.file_name.clone(), None)
        };
        if let Err(e) = crate::originals::save_original(
            &report.doc_id,
            &display_name,
            forced_ext,
            &bytes,
        ) {
            tracing::warn!(
                doc_id = %report.doc_id,
                error = %e,
                "could not retain the original upload; the document is indexed without one"
            );
        }
    }
    if let Some(mid) = &target_matter {
        if let Err(e) = state.matters.add_document(mid, &report.doc_id) {
            tracing::error!(error = %e, "uploaded document filing not persisted");
        }
    }
    // Legal-validity metadata supplied with the upload, if any (already
    // validated before ingest, above). Merged, not replaced: an
    // explicit override wins for its own field, while ingest-inferred
    // fields the upload did not mention survive.
    if let Some(meta) = meta {
        state.rag.merge_document_meta(&report.doc_id, meta);
    }
    // Attribute a NEW document to its uploader — the admin
    // user-data purge keys off this. Never stamp a dedup hit: an
    // admin re-uploading corpus/legacy content must not turn it
    // into that admin's purgeable user data.
    if !dedup {
        state.rag.set_document_owner(&report.doc_id, &user.id);
    }
    crate::routes::billing::settle_matter(
        state,
        user,
        &scope,
        "upload",
        &body.file_name,
        "direct upload",
        &format!(
            "{} chunks · {} entities · {} relations",
            report.chunks, report.entities, report.relations
        ),
        0,
        target_matter.clone(),
    );
    Ok(IngestReport {
        documents: 1,
        chunks: report.chunks,
        entities: report.entities,
        relations: report.relations,
        modal_processed: report.modal_processed,
        doc_id: Some(report.doc_id),
        matter_id: target_matter,
        skipped_encrypted: Vec::new(),
        failed: Vec::new(),
    })
}

#[derive(Deserialize)]
pub struct UpdateMetaRequest {
    pub jurisdiction: Option<String>,
    pub effective_from: Option<String>,
    pub effective_to: Option<String>,
    pub superseded_by: Option<String>,
    pub forum: Option<String>,
    pub state: Option<String>,
    pub decided_on: Option<String>,
    pub applicant: Option<String>,
}

/// Replace a document's legal-validity metadata (jurisdiction, in-force
/// dates, superseded-by, plus citator forum/state/decided_on/applicant).
/// An all-empty body clears the metadata.
pub async fn update_document_meta(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<UpdateMetaRequest>,
) -> Result<Json<legal_rag_rag::DocumentInfo>, ApiError> {
    let meta = meta_from_fields(
        &body.jurisdiction,
        &body.effective_from,
        &body.effective_to,
        &body.superseded_by,
        &body.forum,
        &body.state,
        &body.decided_on,
        &body.applicant,
    )?
    .unwrap_or_default();
    if !crate::routes::matters::doc_editable(&state, &user, &id) {
        return Err(legal_rag_common::Error::NotFound(format!("document {id}")).into());
    }
    if !state.rag.set_document_meta(&id, meta) {
        return Err(legal_rag_common::Error::NotFound(format!("document {id}")).into());
    }
    state
        .rag
        .list_documents()
        .into_iter()
        .find(|d| d.id == id)
        .map(Json)
        .ok_or_else(|| legal_rag_common::Error::NotFound(format!("document {id}")).into())
}

#[derive(Deserialize)]
pub struct IngestQuery {
    pub prefix: Option<String>,
    /// Override LEGAL_RAG_S3_BUCKET for this call only; absent (or
    /// blank) falls back to the configured bucket. Lets the
    /// full-corpus driver address all four buckets per-call without
    /// restarting prod to switch the env.
    pub bucket: Option<String>,
}

/// Trigger an S3 ingestion run over the configured bucket/prefix.
/// Admin-only: corpus ingest (with a caller-chosen bucket) is an
/// operator action, never a regular user's.
///
/// Mirrors RAG-Anything's batch folder processing: extension filter +
/// concurrency-capped batch through the full document pipeline.
pub async fn ingest_s3(
    State(state): State<AppState>,
    AdminUser(user): AdminUser,
    Query(q): Query<IngestQuery>,
) -> Result<Json<IngestReport>, ApiError> {
    crate::routes::billing::ensure_quota(&state, &user.id)?;
    if !state.ingest.s3_configured() {
        return Err(legal_rag_common::Error::Config("S3 is not configured".to_string()).into());
    }
    let keys = state.ingest.list_s3_keys_in(q.prefix.as_deref(), q.bucket.as_deref()).await?;
    let supported = state.rag.config().supported_file_extensions.clone();
    let mut downloaded = Vec::new();
    let mut failed: Vec<FailedIngest> = Vec::new();
    // Provenance: keep each object's s3://bucket/key URI so the
    // document record (and everything derived from it) traces back
    // to its exact source object.
    let mut source_uris: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for key in filter_supported_files(&keys, &supported) {
        match state.ingest.download_s3_object_in(key, q.bucket.as_deref()).await {
            Ok((uri, bytes)) => {
                source_uris.insert(key.clone(), uri);
                downloaded.push((key.clone(), bytes));
            }
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "skipping object");
                failed.push(FailedIngest {
                    file: key.clone(),
                    error: e.to_string(),
                });
            }
        }
    }
    // P2: encrypted PDFs are skipped with a per-file record while the
    // batch continues — never batch-halting, never silent. (A per-file
    // password map for S3 objects is a later phase, not v1.)
    let (kept, skipped_encrypted) = split_encrypted_s3(downloaded);
    for key in &skipped_encrypted {
        tracing::warn!(key = %key, "skipping encrypted S3 object (no file password in v1)");
    }
    let items: Vec<(String, Vec<u8>, Option<String>, Option<String>)> = kept
        .into_iter()
        .map(|(k, b)| {
            let uri = source_uris.get(&k).cloned();
            (k, b, None, uri)
        })
        .collect();
    let scope = legal_rag_rag::usage::new_scope();
    let results = legal_rag_rag::usage::scope_usage(scope.clone(), async {
        state.rag.process_documents_batch(items).await
    })
    .await;
    let mut report = IngestReport {
        documents: 0,
        chunks: 0,
        entities: 0,
        relations: 0,
        modal_processed: 0,
        doc_id: None,
        matter_id: state.matters.default_id(),
        skipped_encrypted,
        failed,
    };
    for r in &results {
        if r.success {
            report.documents += 1;
            report.chunks += r.chunks;
            report.modal_processed += r.modal_processed;
            // S3 batch ingest is corpus ingest: documents stay
            // system-owned (no user owner stamp — the admin purge
            // must never read corpus as user data) and unfiled
            // (no default-matter adoption), so they never surface
            // as Vault documents. Retrieval/citations use them
            // through the corpus, not the Vault.
        } else {
            report.failed.push(FailedIngest {
                file: r.file_name.clone(),
                error: r.error.clone().unwrap_or_else(|| "batch item failed".to_string()),
            });
        }
    }
    // Entities/relations counted at corpus level; sum per-doc would double-count merges.
    report.entities = state.graph.entity_count().await;
    report.relations = state.graph.relation_count().await;
    crate::routes::billing::settle_matter(
        &state,
        &user,
        &scope,
        "upload",
        "S3 batch ingest",
        q.prefix.as_deref().unwrap_or(""),
        &format!("{} documents · {} chunks", report.documents, report.chunks),
        0,
        report.matter_id.clone(),
    );
    Ok(Json(report))
}

#[derive(Deserialize)]
pub struct ListDocsQuery {
    pub matter_id: Option<String>,
}

/// List indexed documents, optionally only those filed under a matter.
/// Under Spaces, documents filed only inside inaccessible space briefs
/// are hidden (see `doc_visible`).
pub async fn list_documents(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<ListDocsQuery>,
) -> Result<Json<Vec<legal_rag_rag::DocumentInfo>>, ApiError> {
    // Corpus documents (S3 batch ingest) are never Vault documents:
    // they power retrieval/citations but stay out of every Vault
    // listing, including matter-filtered ones (legacy filings of
    // corpus docs under the default matter are backfilled away at
    // boot, and filtered here regardless). One registry pass
    // cloning only visible matches (audit finding 12).
    let vis = crate::routes::matters::Visibility::of(&state, &user);
    match q.matter_id {
        Some(mid) if !mid.trim().is_empty() => {
            let matter = state
                .matters
                .get(&mid)
                .ok_or_else(|| legal_rag_common::Error::NotFound("workspace not found".to_string()))?;
            crate::routes::matters::require_read(&state, &user, &matter)?;
            let filed: std::collections::HashSet<String> =
                matter.document_ids.into_iter().collect();
            Ok(Json(state.rag.documents_where(|d| {
                filed.contains(&d.id) && !d.is_corpus() && vis.visible_info(d)
            })))
        }
        _ => Ok(Json(
            state.rag.documents_where(|d| !d.is_corpus() && vis.visible_info(d)),
        )),
    }
}

/// One parent chunk with its index-time augmentation, for the
/// Vault's "Indexing" view.
#[derive(Serialize)]
pub struct ChunkAugView {
    pub id: String,
    pub ordinal: usize,
    pub text_preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aug_keywords: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aug_questions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hyper_id: Option<String>,
}

/// GET /api/v1/vault/documents/{id}/chunks — the document's parent
/// chunks with the augmentation metadata generated at ingest
/// (keywords, generated questions, hyperedge membership).
pub async fn document_chunks(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<ChunkAugView>>, ApiError> {
    let doc = state
        .rag
        .list_documents()
        .into_iter()
        .find(|d| d.id == id)
        .ok_or_else(|| legal_rag_common::Error::NotFound(format!("document {id}")))?;
    crate::routes::matters::doc_visible(&state, &user, &doc.id)
        .then_some(())
        .ok_or_else(|| legal_rag_common::Error::NotFound(format!("document {id}")))?;
    // The Indexing view is a Vault management view: corpus
    // documents are not Vault documents (citations carry their
    // passages from retrieval, not this endpoint).
    if doc.is_corpus() {
        return Err(legal_rag_common::Error::NotFound(format!("document {id}")).into());
    }
    // Degraded store (B2-4): chunk text comes from the store; an
    // empty list would read as "not indexed", not "index down".
    crate::routes::knowledge::ensure_vector_store(&state)?;
    // Per-doc fetch: dumping the whole corpus (all_chunks) to
    // filter one document db-errored at corpus scale.
    let all = state.store.chunks_of_doc(&id).await?;
    let mut chunks: Vec<ChunkAugView> = all
        .into_iter()
        .filter(|c| {
            !matches!(
                c.metadata.get("pc").map(|s| s.as_str()),
                Some("child") | Some("aug") | Some("hyper")
            )
        })
        .map(|c| ChunkAugView {
            id: c.id.clone(),
            ordinal: c.ordinal,
            text_preview: c.text.chars().take(220).collect(),
            aug_keywords: c.metadata.get("aug_keywords").cloned(),
            aug_questions: c.metadata.get("aug_questions").cloned(),
            hyper_id: c.metadata.get("hyper_id").cloned(),
        })
        .collect();
    chunks.sort_by_key(|c| c.ordinal);
    Ok(Json(chunks))
}

#[derive(Deserialize)]
pub struct SearchDocsQuery {
    pub q: String,
}

#[derive(Serialize)]
pub struct DocSearchHit {
    pub doc_id: String,
    pub title: String,
    pub matches: usize,
    pub title_match: bool,
    pub snippets: Vec<String>,
}

/// Split a search query into lowercase terms. Document search is a TERM
/// search (the UI promises "any word inside them"): every term must
/// appear somewhere in the title or the text, in any order or position.
/// The previous implementation treated the whole query as ONE literal
/// phrase, so "incomes 86" matched nothing — not even the document
/// headed "Other incomes / 86. Income-tax shall not be payable…", where
/// the two words sit a punctuation mark apart.
fn search_terms(q: &str) -> Vec<String> {
    let q = q.trim().to_lowercase();
    if q.chars().count() < 2 {
        return Vec::new();
    }
    let mut terms: Vec<String> = q
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
        .filter(|t| !t.is_empty())
        .collect();
    terms.dedup();
    terms
}

struct DocMatch {
    /// Total text occurrences across all terms.
    count: usize,
    /// Every term appears in the title.
    title_match: bool,
    /// (byte index, term length) for each text occurrence, position-sorted.
    positions: Vec<(usize, usize)>,
}

/// AND-of-terms match against a document's lowercased title and text:
/// each term must occur in the title or the text. Returns None when any
/// term is absent from both.
fn match_document(terms: &[String], title_l: &str, text_l: &str) -> Option<DocMatch> {
    let mut count = 0usize;
    let mut positions: Vec<(usize, usize)> = Vec::new();
    let mut title_all = true;
    for term in terms {
        let in_title = title_l.contains(term.as_str());
        if !in_title {
            title_all = false;
        }
        let mut term_positions: Vec<(usize, usize)> = text_l
            .match_indices(term.as_str())
            .map(|(i, _)| (i, term.len()))
            .collect();
        if !in_title && term_positions.is_empty() {
            return None;
        }
        count += term_positions.len();
        positions.append(&mut term_positions);
    }
    positions.sort_unstable();
    positions.dedup();
    Some(DocMatch {
        count,
        title_match: title_all,
        positions,
    })
}

/// Keyword search across the corpus — titles and full document text —
/// returning context snippets around each match. (Semantic questions
/// belong to Ask; this is "find the document that mentions X".)
pub async fn search_documents(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<SearchDocsQuery>,
) -> Result<Json<Vec<DocSearchHit>>, ApiError> {
    crate::routes::knowledge::ensure_vector_store(&state)?;
    let terms = search_terms(&q.q);
    if terms.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let snap = |text: &str, mut i: usize, back: bool| -> usize {
        // Snap a byte index to a char boundary.
        if back {
            while i > 0 && !text.is_char_boundary(i) {
                i -= 1;
            }
        } else {
            while i < text.len() && !text.is_char_boundary(i) {
                i += 1;
            }
        }
        i
    };
    let mut hits: Vec<DocSearchHit> = Vec::new();
    // Vault search covers documents the caller may touch only;
    // corpus documents are found through Knowledge, not the Vault.
    // Summaries only — no corpus registry/chunk_ids clone per search.
    let vis = crate::routes::matters::Visibility::of(&state, &user);
    for (doc_id, doc_title) in state
        .rag
        .doc_summaries_where(|d| !d.is_corpus() && vis.visible_info(d))
    {
                let text = state
            .rag
            .document_text(&doc_id, 200_000)
            .await
            .unwrap_or_default();
        let lower = text.to_lowercase();
        let title_l = doc_title.to_lowercase();
        let Some(m) = match_document(&terms, &title_l, &lower) else {
            continue;
        };
        let mut snippets: Vec<String> = Vec::new();
        for (idx, term_len) in &m.positions {
            if snippets.len() >= 3 {
                break;
            }
            let start = snap(&text, idx.saturating_sub(90), true);
            let end = snap(&text, (idx + term_len + 110).min(text.len()), false);
            let mut snippet = text[start..end].replace('\n', " ");
            if start > 0 {
                snippet = format!("…{snippet}");
            }
            if end < text.len() {
                snippet.push('…');
            }
            snippets.push(snippet);
        }
        hits.push(DocSearchHit {
            doc_id,
            title: doc_title,
            matches: m.count,
            title_match: m.title_match,
            snippets,
        });
    }
    hits.sort_by(|a, b| {
        (b.title_match, b.matches)
            .cmp(&(a.title_match, a.matches))
            .then_with(|| a.title.cmp(&b.title))
    });
    hits.truncate(20);
    Ok(Json(hits))
}

/// Remove a document from the index.
pub async fn delete_document(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<HashMap<String, usize>>, ApiError> {
    // Corpus documents are not Vault documents: the Vault delete
    // route must not remove them (corpus removal is an ingest/admin
    // operation). Report as not found, consistent with their
    // absence from every Vault listing.
    if state
        .rag
        .doc_info(&id)
        .map(|d| d.is_corpus())
        .unwrap_or(false)
        || !crate::routes::matters::doc_editable(&state, &user, &id)
    {
        return Err(legal_rag_common::Error::NotFound(format!("document {id}")).into());
    }
    let removed = state.rag.remove_document(&id).await?;
    // Unfile it from every matter holding it (a document can be filed
    // in several briefs; the old code unfiled only the first).
    state
        .matters
        .unfile_document_everywhere(&id)
        .map_err(crate::error::storage)?;
    // Its retained original (Piece 29) goes with it.
    crate::originals::delete_original(&id);
    Ok(Json(HashMap::from([("removed_chunks".to_string(), removed)])))
}

/// GET /api/v1/vault/documents/{id}/original — the ORIGINAL uploaded
/// file (Piece 29), served inline under its original name. Visibility
/// follows the same Spaces rule as the source-document route. Only
/// documents ingested since originals were kept have one; older
/// documents 404 with an explanation the UI shows verbatim.
pub async fn download_original(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    if state.rag.doc_info(&id).is_none()
        || !crate::routes::matters::doc_visible(&state, &user, &id)
    {
        return Err(legal_rag_common::Error::NotFound("document not found".to_string()).into());
    }
    let Some((path, file_name, content_type)) = crate::originals::resolve_original(&id) else {
        return Err(legal_rag_common::Error::NotFound(
            "original file not retained for this document".to_string(),
        )
        .into());
    };
    let bytes = tokio::fs::read(&path).await.map_err(|_| {
        ApiError(legal_rag_common::Error::NotFound(
            "original file not retained for this document".to_string(),
        ))
    })?;
    let disposition = format!(
        "inline; filename=\"{}\"",
        file_name.replace(['"', '\\', '\n', '\r'], "")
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

    fn fixture(name: &str) -> Vec<u8> {
        let path = format!("{}/../ingest/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&path).unwrap_or_else(|e| panic!("missing fixture {path}: {e}"))
    }

    #[test]
    fn s3_split_skips_encrypted_pdfs_and_keeps_the_rest() {
        let items = vec![
            ("plain.pdf".to_string(), fixture("plain.pdf")),
            ("enc-aes256.pdf".to_string(), fixture("enc-aes256.pdf")),
            ("notes.txt".to_string(), b"plain text, never probed".to_vec()),
        ];
        let (kept, skipped) = split_encrypted_s3(items);
        assert_eq!(
            kept.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            vec!["plain.pdf", "notes.txt"]
        );
        assert_eq!(skipped, vec!["enc-aes256.pdf".to_string()]);
    }

    #[test]
    fn search_terms_split_trim_and_reject_tiny_queries() {
        assert_eq!(search_terms("  Incomes  86. "), vec!["incomes", "86"]);
        assert_eq!(search_terms("royalty"), vec!["royalty"]);
        assert!(search_terms("x").is_empty());
        assert!(search_terms("   ").is_empty());
    }

    /// Regression: "incomes 86" found nothing under the old whole-phrase
    /// matcher, in the very document headed "Other incomes / 86.".
    #[test]
    fn multi_term_search_matches_terms_in_any_position() {
        let terms = search_terms("incomes 86");
        let m = match_document(
            &terms,
            "section 86 it act",
            "other incomes  86. income-tax shall not be payable by an assessee",
        )
        .expect("both terms are present, just not adjacent");
        assert!(m.count >= 2);
        assert!(!m.positions.is_empty());
    }

    #[test]
    fn multi_term_search_requires_every_term() {
        let terms = search_terms("incomes 999");
        assert!(match_document(
            &terms,
            "section 86 it act",
            "other incomes  86. income-tax shall not be payable",
        )
        .is_none());
    }

    #[test]
    fn title_match_needs_every_term_in_the_title() {
        let terms = search_terms("section 86");
        let m = match_document(&terms, "section 86 it act", "no numbers here")
            .expect("title alone can satisfy a term search");
        assert!(m.title_match);
        let terms = search_terms("section royalty");
        let m = match_document(&terms, "section 86 it act", "royalty is rs 310 per tonne")
            .expect("terms split across title and text still match");
        assert!(!m.title_match);
    }
}
