//! Document edit flow (Piece 85): propose → approve / reject →
//! write-back as a new version.
//!
//! - **Propose**: an LLM edit pass (`legal_rag_rag::apply_edit`) over
//!   the document's text — the retained original's own text for
//!   text-native files, the pipeline's extracted text otherwise —
//!   plus a paragraph diff. NOTHING is written back at this stage;
//!   the proposal waits in the edit store, the Piece 80 approval
//!   pattern applied to documents.
//! - **Approve (shared)**: the edited text is re-ingested through the
//!   very same pipeline entry the upload route uses
//!   (`process_document_complete`), retained as the new version's
//!   original, filed into the source's Workspaces IN PLACE of the
//!   previous version (which stays in the vault, downloadable, in the
//!   version list), with the source's legal-validity metadata carried
//!   over. Format: txt/md are stored natively, RTF is regenerated
//!   from the edited text, and formats with no server-side writer
//!   (PDF, DOCX) fall back to a stored text version — the receipt
//!   says which happened, never silently.
//! - **Approve (private)**: the edited text is chunked/embedded with
//!   the confidential path (`extract_chunks_with` + the private
//!   embeddings provider) and sealed as a NEW encrypted document via
//!   `PrivateVault::add_doc`. Plaintext never enters the shared
//!   corpus, the snapshots, or the originals directory. A locked
//!   vault refuses at propose time and again at write-back (add_doc
//!   itself requires the session key).
//! - **Reject**: the proposal is discarded (held text dropped) and
//!   the outcome recorded.
//!
//! Every step lands in the run history (kind `document_edit`) and on
//! the edit record itself: instruction, editor run id, approver,
//! timestamps, diff summary, and the write-back receipt.

use axum::extract::{Path, Query, State};
use axum::Json;
use legal_rag_auth::AuthUser;
use serde::{Deserialize, Serialize};

use crate::edits::EditRecord;
use crate::error::ApiError;
use crate::state::AppState;

/// An edit pass sends the whole document to the model; beyond this
/// the honest answer is "too large for one pass", not a silent
/// truncation the approver cannot see.
const EDIT_TEXT_LIMIT: usize = 120_000;

/// Whitespace-insensitive text comparison for the Piece 93
/// moot checks (an RTF round-trip may re-space a document
/// without changing its words).
fn normalize_text(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn bad_request(msg: String) -> ApiError {
    legal_rag_common::Error::BadRequest(msg).into()
}

fn not_found(msg: &str) -> ApiError {
    legal_rag_common::Error::NotFound(msg.to_string()).into()
}

#[derive(Deserialize)]
pub struct ProposeEditRequest {
    pub doc_id: String,
    pub instruction: String,
    /// True when `doc_id` names a Confidential Vault document.
    #[serde(default)]
    pub private: bool,
}

/// The editable text of a shared document: the retained original's
/// own bytes when the file is text-native, else the pipeline's
/// extracted text (the only faithful text a PDF/DOCX has here).
async fn shared_source_text(state: &AppState, doc_id: &str) -> Result<String, ApiError> {
    if let Some((path, name, _)) = crate::originals::resolve_original(doc_id) {
        let ext = crate::originals::sanitize_extension(&name);
        if ext == "txt" || ext == "md" {
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(text) = String::from_utf8(bytes) {
                    if !text.trim().is_empty() {
                        return Ok(text);
                    }
                }
            }
        }
    }
    Ok(state.rag.document_text(doc_id, EDIT_TEXT_LIMIT + 1).await?)
}

/// Can this user edit this shared document? The uploader can; so can
/// an editor of any Workspace the document is filed in.
pub(crate) fn can_edit_shared(state: &AppState, user: &legal_rag_auth::User, doc_id: &str) -> bool {
    // Owner / admin / Space-editor only. A spaceless (default)
    // matter filing grants nothing — it holds every user's uploads.
    crate::routes::matters::doc_editable(state, user, doc_id)
}

/// POST /api/v1/knowledge/agents/edits/propose — run the edit pass
/// and park the proposal for approval. Writes nothing back.
pub async fn propose_edit(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<ProposeEditRequest>,
) -> Result<Json<EditRecord>, ApiError> {
    let instruction = body.instruction.trim().to_string();
    if instruction.is_empty() {
        return Err(bad_request("instruction is empty".to_string()));
    }
    if body.doc_id.trim().is_empty() {
        return Err(bad_request("doc_id is empty".to_string()));
    }
    crate::routes::billing::ensure_quota(&state, &user.id)?;
    let record = create_edit_proposal(&state, &user, &body.doc_id, &instruction, body.private).await?;
    Ok(Json(record))
}

/// The propose core, shared by the propose route above and the
/// Agent Chat's edit seam (Piece 86): visibility and edit-access
/// checks, the edit pass on the uncached LLM (the confidential path
/// when `private`), the parked proposal, its run-history record,
/// and the billing settle for the pass. Callers own quota checks
/// and request validation. Writes nothing back — a proposal is all
/// this ever creates.
pub(crate) async fn create_edit_proposal(
    state: &AppState,
    user: &legal_rag_auth::User,
    doc_id: &str,
    instruction: &str,
    private: bool,
) -> Result<EditRecord, ApiError> {
    let (source, title, text) = if private {
        // Locked vaults refuse here — doc_text requires the key.
        let (title, text) = state
            .private_vault
            .doc_text(&user.id, doc_id)
            .map_err(bad_request)?;
        ("private", title, text)
    } else {
        if !crate::routes::matters::doc_visible(&state, &user, doc_id) {
            return Err(not_found("document not found"));
        }
        if !can_edit_shared(&state, &user, doc_id) {
            return Err(bad_request(
                "you do not have edit access to this document".to_string(),
            ));
        }
        let info = state
            .rag
            .doc_info(doc_id)
            .ok_or_else(|| not_found("document not found"))?;
        let text = shared_source_text(&state, doc_id).await?;
        ("shared", info.title, text)
    };
    if text.trim().is_empty() {
        return Err(bad_request("document has no editable text".to_string()));
    }
    if text.chars().count() > EDIT_TEXT_LIMIT {
        return Err(bad_request(format!(
            "document is too large for a single edit pass ({} chars, limit {EDIT_TEXT_LIMIT})",
            text.chars().count()
        )));
    }

    // Edit passes never go through the cached LLM (a document's text
    // must not land in the shared completion cache); confidential
    // documents use the dedicated private LLM when configured — the
    // Interact Private path's handles, unchanged.
    let llm = if source == "private" {
        state
            .private_llm
            .clone()
            .unwrap_or_else(|| state.llm_uncached.clone())
    } else {
        state.llm_uncached.clone()
    };
    let scope = legal_rag_rag::usage::new_scope();
    let edited = legal_rag_rag::usage::scope_usage(scope.clone(), async {
        legal_rag_rag::apply_edit(llm.as_ref(), &title, &text, &instruction).await
    })
    .await?;
    let diff = legal_rag_rag::compute_diff(&text, &edited);
    // Piece 93 (P0) — a moot proposal is refused here, not
    // parked: when the edit pass produces the document's current
    // text unchanged, there is nothing to approve. (In the
    // production incident, already-applied changes were
    // re-proposed and re-approved as phantom versions.)
    if diff.is_empty() {
        return Err(bad_request(
            "this change is already in the document — the edit pass produced no change, so there is nothing to propose"
                .to_string(),
        ));
    }
    let root = state.edits.root_of(doc_id);
    let record = state.edits.propose(
        &user.email,
        &user.id,
        source,
        doc_id,
        &root,
        &title,
        &instruction,
        &edited,
        diff.clone(),
    );
    let tokens = scope.lock().map(|t| t.total()).unwrap_or(0);
    let run = state.runs.record(
        &user.email,
        "document_edit",
        "Document edit (proposed)",
        &format!("{title} — {instruction}"),
        "pending",
        1,
        tokens,
        &format!(
            "Edit proposed for “{title}”: {}. Awaiting approval — nothing has been written back.",
            diff.summary_line()
        ),
        None,
    );
    state.edits.set_run_id(&record.id, &run.id);
    crate::routes::billing::settle_with_payload(
        &state,
        &user,
        &scope,
        "autonomous",
        &title,
        "Document edit proposal",
        &diff.summary_line(),
        0,
        Some(serde_json::json!({ "edit_id": record.id, "doc_id": doc_id, "private": source == "private" })),
    );
    Ok(state.edits.get(&user.email, &record.id).unwrap_or(record))
}

// ---------------------------------------------------------------------------
// Piece 90 — create / delete proposals: the same propose → decide
// lifecycle as edits, over the same store (kind-tagged records).
// The chat seams call these cores; approval/rejection flows
// through the SAME decide endpoints below, dispatched on kind.
// ---------------------------------------------------------------------------

/// The create-proposal core (Piece 90): validate, park the new
/// document's title + full content as a PENDING proposal, record
/// the run. NOTHING is ingested here — ingestion is the approve
/// path's job, exactly like an edit's write-back.
pub(crate) async fn create_create_proposal(
    state: &AppState,
    user: &legal_rag_auth::User,
    title: &str,
    content: &str,
    format: Option<&str>,
    matter_id: Option<&str>,
) -> Result<EditRecord, ApiError> {
    let title = title.trim();
    if title.is_empty() {
        return Err(bad_request("the new document's title is empty".to_string()));
    }
    if title.chars().count() > 300 {
        return Err(bad_request("the new document's title is too long (limit 300 chars)".to_string()));
    }
    if content.trim().is_empty() {
        return Err(bad_request("the new document's content is empty".to_string()));
    }
    if content.chars().count() > EDIT_TEXT_LIMIT {
        return Err(bad_request(format!(
            "the new document is too large for one proposal ({} chars, limit {EDIT_TEXT_LIMIT})",
            content.chars().count()
        )));
    }
    if let Some(mid) = matter_id {
        let matter = state
            .matters
            .get(mid)
            .ok_or_else(|| not_found("workspace not found"))?;
        crate::routes::matters::require_edit(state, user, &matter)?;
    }
    let format = match format {
        Some("txt") => Some("txt".to_string()),
        _ => Some("md".to_string()),
    };
    let instruction = format!("Create a new document titled “{title}”");
    let diff = legal_rag_rag::compute_diff("", content);
    let record = state.edits.propose_file_op(
        &user.email,
        &user.id,
        "create",
        "",
        title,
        &instruction,
        content,
        diff,
        matter_id.map(|s| s.to_string()),
        0,
        format,
    );
    let run = state.runs.record(
        &user.email,
        "document_create",
        "Document create (proposed)",
        &instruction,
        "pending",
        1,
        0,
        &format!(
            "Creation of “{title}” proposed ({} chars). Awaiting approval — nothing has been filed in the vault.",
            content.chars().count()
        ),
        None,
    );
    state.edits.set_run_id(&record.id, &run.id);
    Ok(state.edits.get(&user.email, &record.id).unwrap_or(record))
}

/// The delete-proposal core (Piece 90): ownership is the gate —
/// only the uploader's own documents, and Confidential Vault
/// documents are refused outright (they are not the agent's to
/// remove; the Private Vault page owns them). Parks the proposal;
/// removal is the approve path's job.
pub(crate) async fn create_delete_proposal(
    state: &AppState,
    user: &legal_rag_auth::User,
    doc_id: &str,
) -> Result<EditRecord, ApiError> {
    let is_private = state
        .private_vault
        .list_docs(&user.id)
        .map(|docs| docs.iter().any(|d| d.id == doc_id))
        .unwrap_or(false);
    if is_private {
        return Err(bad_request(
            "Confidential Vault documents cannot be deleted by the agent — manage them from the Private Vault page".to_string(),
        ));
    }
    let info = state
        .rag
        .doc_info(doc_id)
        .ok_or_else(|| not_found("document not found"))?;
    if info.uploaded_by.as_deref() != Some(user.id.as_str()) {
        return Err(bad_request(
            "only documents you uploaded can be deleted by the agent".to_string(),
        ));
    }
    let record = state.edits.propose_file_op(
        &user.email,
        &user.id,
        "delete",
        doc_id,
        &info.title,
        "Delete this document",
        "",
        legal_rag_rag::compute_diff("", ""),
        None,
        info.chunks,
        None,
    );
    let run = state.runs.record(
        &user.email,
        "document_delete",
        "Document delete (proposed)",
        &format!("{} — delete", info.title),
        "pending",
        1,
        0,
        &format!(
            "Deletion of “{}” proposed ({} chunks). Awaiting approval — nothing has been removed.",
            info.title, info.chunks
        ),
        None,
    );
    state.edits.set_run_id(&record.id, &run.id);
    Ok(state.edits.get(&user.email, &record.id).unwrap_or(record))
}

/// Approve a CREATE proposal: ingest the held content as a
/// brand-new document through the upload pipeline, retain it as
/// an original, stamp the owner, and file it into the run's
/// Workspace when the proposal carries one.
async fn approve_create(
    state: &AppState,
    user: &legal_rag_auth::User,
    rec: &EditRecord,
) -> Result<Json<EditRecord>, ApiError> {
    // Re-check access at approval (audit I5, mirroring
    // approve_delete): a target Workspace the caller has since
    // lost edit access to must not receive the new document.
    if let Some(mid) = &rec.matter_id {
        let matter = state
            .matters
            .get(mid)
            .ok_or_else(|| not_found("workspace no longer exists"))?;
        crate::routes::matters::require_filing_change(state, user, &matter, None)?;
    }
    let content = rec.edited_text.clone();
    if content.trim().is_empty() {
        return Err(bad_request("the proposal holds no content".to_string()));
    }
    let ext = rec.format.as_deref().unwrap_or("md");
    let slug: String = rec
        .doc_title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() { "document".to_string() } else { slug };
    let file_name = format!("{slug}.{ext}");
    // Piece 93 (P0) — snapshot the registry so the write-back
    // can tell "created" from "these exact bytes already exist".
    let pre_ids: std::collections::HashSet<String> =
        state.rag.list_documents().into_iter().map(|d| d.id).collect();
    let scope = legal_rag_rag::usage::new_scope();
    let report = legal_rag_rag::usage::scope_usage(scope.clone(), async {
        state
            .rag
            .process_document_complete(&file_name, content.as_bytes(), Some(rec.doc_title.clone()), None)
            .await
    })
    .await?;
    if pre_ids.contains(&report.doc_id) {
        // Identical bytes deduplicated onto an existing
        // document: the create is already satisfied — record it
        // honestly instead of claiming a new document.
        let receipt = format!(
            "This exact content already exists in the vault as document {} (identical bytes); nothing new was ingested.",
            report.doc_id
        );
        let done = state
            .edits
            .decide_with_receipt(
                &user.email,
                &rec.id,
                &user.email,
                true,
                Some(report.doc_id.clone()),
                None,
                Some(receipt),
            )
            .ok_or_else(|| not_found("proposal not found"))?;
        return Ok(Json(done));
    }
    if report.chunks == 0 {
        // Piece 93 (P0) — a 0-chunk write-back must FAIL, never
        // report success: the proposal stays pending and nothing
        // was registered.
        return Err(legal_rag_common::Error::Upstream(format!(
            "the create write-back produced 0 chunks for “{}” — nothing was ingested and the proposal stays pending; check the embeddings sidecar and retry the approval",
            rec.doc_title
        ))
        .into());
    }
    if let Err(e) = crate::originals::save_original(&report.doc_id, &file_name, None, content.as_bytes()) {
        tracing::warn!(
            doc_id = %report.doc_id,
            error = %e,
            "could not retain the created document's file; it is indexed without one"
        );
    }
    state.rag.set_document_owner(&report.doc_id, &user.id);
    let mut note = String::new();
    if let Some(mid) = &rec.matter_id {
        // Surface filing failure in the receipt (I9) instead of
        // silently claiming nothing: Err is logged + noted, a
        // vanished matter is noted as not filed.
        let filed = match state.matters.add_document(mid, &report.doc_id) {
            Ok(Some(_)) => Ok(true),
            Ok(None) => Ok(false),
            Err(e) => {
                tracing::error!(error = %e, matter_id = %mid, "created document filing not persisted");
                Err(e)
            }
        };
        note = filed_note(filed);
    }
    let receipt = format!(
        "Created “{}” as a new document in the vault ({} chunks) and made it searchable.{note}",
        rec.doc_title, report.chunks
    );
    crate::routes::billing::settle_with_payload(
        state,
        user,
        &scope,
        "upload",
        &rec.doc_title,
        "Document create",
        &format!("{} chunks", report.chunks),
        0,
        Some(serde_json::json!({ "proposal_id": rec.id, "doc_id": report.doc_id })),
    );
    let done = state
        .edits
        .decide_with_receipt(
            &user.email,
            &rec.id,
            &user.email,
            true,
            Some(report.doc_id.clone()),
            None,
            Some(receipt.clone()),
        )
        .ok_or_else(|| not_found("proposal not found"))?;
    state.runs.record(
        &user.email,
        "document_create",
        "Document create (approved)",
        &rec.doc_title,
        "completed",
        1,
        0,
        &receipt,
        None,
    );
    Ok(Json(done))
}

/// Approve a DELETE proposal: remove the document through the
/// user single-delete machinery — the SAME removal the Vault
/// page's delete performs (`RagAnything::remove_document` for the
/// registry + chunks + graph + treatments, unfile from every
/// Workspace, drop the retained original) — NOT the admin
/// user-data purge, which is a different, admin-only operation.
/// Ownership is re-verified at decision time.
async fn approve_delete(
    state: &AppState,
    user: &legal_rag_auth::User,
    rec: &EditRecord,
) -> Result<Json<EditRecord>, ApiError> {
    let info = state
        .rag
        .doc_info(&rec.doc_id)
        .ok_or_else(|| not_found("document no longer exists"))?;
    if info.uploaded_by.as_deref() != Some(user.id.as_str()) {
        return Err(bad_request(
            "only documents you uploaded can be deleted by the agent".to_string(),
        ));
    }
    let removed = state.rag.remove_document(&rec.doc_id).await?;
    let unfiled = state
        .matters
        .unfile_document_everywhere(&rec.doc_id)
        .map_err(crate::error::storage)?;
    crate::originals::delete_original(&rec.doc_id);
    let receipt = format!(
        "Deleted “{}” from the vault: {removed} chunk(s) removed and the document unfiled from {unfiled} workspace filing(s); its retained original file was removed too. Your account, billing, other documents, and the Confidential Vault are untouched.",
        rec.doc_title
    );
    let done = state
        .edits
        .decide_with_receipt(&user.email, &rec.id, &user.email, true, None, None, Some(receipt.clone()))
        .ok_or_else(|| not_found("proposal not found"))?;
    state.runs.record(
        &user.email,
        "document_delete",
        "Document delete (approved)",
        &rec.doc_title,
        "completed",
        1,
        0,
        &receipt,
        None,
    );
    Ok(Json(done))
}

#[derive(Deserialize)]
pub struct ListEditsQuery {
    pub status: Option<String>,
}

/// GET /api/v1/knowledge/agents/edits — the caller's edit proposals.
pub async fn list_edits(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<ListEditsQuery>,
) -> Result<Json<Vec<EditRecord>>, ApiError> {
    Ok(Json(state.edits.list_for(&user.email, q.status.as_deref())))
}

/// GET /api/v1/knowledge/agents/edits/{id} — one proposal, with the
/// pending edited text and its diff (the approval view).
pub async fn get_edit(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<EditRecord>, ApiError> {
    state
        .edits
        .get(&user.email, &id)
        .map(Json)
        .ok_or_else(|| not_found("edit not found"))
}

#[derive(Deserialize)]
pub struct DownloadQuery {
    pub format: Option<String>,
}

/// GET /api/v1/knowledge/agents/edits/{id}/download?format=…
/// (Piece 93, Part B) — download the PROPOSED document from the
/// approval card, before deciding: `original` (the format the
/// document lives in, Piece 85's rules: txt/md native, RTF
/// regenerated, PDF/DOCX sources yield the text version),
/// `docx` (a real OOXML document), `rtf`, or `pdf`. Owner-scoped
/// like every edit endpoint. The proposal's text is held only
/// while it is pending (it drops on any decision), so downloads
/// are a pending-state feature — a decided proposal answers
/// with that explanation, never stale bytes.
pub async fn download_edit(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<DownloadQuery>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let rec = state
        .edits
        .get(&user.email, &id)
        .ok_or_else(|| not_found("edit not found"))?;
    if rec.kind == "delete" {
        return Err(bad_request(
            "a delete proposal has no document to download".to_string(),
        ));
    }
    let text = rec.edited_text.clone();
    if text.trim().is_empty() {
        return Err(bad_request(
            "downloads are available while the proposal is pending — its text is dropped once it is decided"
                .to_string(),
        ));
    }
    let format = q.format.as_deref().unwrap_or("original");
    let slug: String = rec
        .doc_title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let slug = if slug.is_empty() { "document".to_string() } else { slug };
    let (bytes, ext, content_type): (Vec<u8>, &str, &str) = match format {
        "docx" => (
            legal_rag_rag::text_to_docx(&text),
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        "rtf" => (legal_rag_rag::text_to_rtf(&text).into_bytes(), "rtf", "application/rtf"),
        "pdf" => (legal_rag_rag::text_to_pdf(&text), "pdf", "application/pdf"),
        "original" => {
            if rec.kind == "create" {
                // A create's original format is the format it was
                // proposed in (md by default, txt when plain).
                if rec.format.as_deref() == Some("txt") {
                    (text.into_bytes(), "txt", "text/plain; charset=utf-8")
                } else {
                    (text.into_bytes(), "md", "text/markdown; charset=utf-8")
                }
            } else {
                // The source's own format, resolved exactly the
                // way the write-back resolves it (retained
                // original's name, else the pipeline source URI).
                let src_ext = match crate::originals::resolve_original(&rec.doc_id) {
                    Some((_, name, _)) => crate::originals::sanitize_extension(&name),
                    None => state
                        .rag
                        .doc_info(&rec.doc_id)
                        .map(|i| crate::originals::sanitize_extension(&i.source_uri))
                        .unwrap_or_default(),
                };
                match src_ext.as_str() {
                    "md" => (text.into_bytes(), "md", "text/markdown; charset=utf-8"),
                    // RTF sources: regenerated from the text
                    // (styling is not preserved — the Piece 85
                    // limit, stated on the receipt too).
                    "rtf" => (legal_rag_rag::text_to_rtf(&text).into_bytes(), "rtf", "application/rtf"),
                    // txt, unknown, PDF/DOCX and anything else:
                    // the text version, exactly as the write-back
                    // stores it.
                    _ => (text.into_bytes(), "txt", "text/plain; charset=utf-8"),
                }
            }
        }
        other => {
            return Err(bad_request(format!(
                "unknown download format “{other}” (use original, docx, rtf or pdf)"
            )))
        }
    };
    let file_name = format!("{slug}-proposed.{ext}");
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, content_type.to_string()),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{file_name}\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

/// Build the write-back file for a shared document: (file name,
/// bytes, format note for the receipt).
fn version_file(state: &AppState, rec: &EditRecord, edited: &str, version: usize) -> (String, Vec<u8>, String) {
    let (orig_name, ext) = match crate::originals::resolve_original(&rec.doc_id) {
        Some((_, name, _)) => {
            let ext = crate::originals::sanitize_extension(&name);
            (name, ext)
        }
        None => state
            .rag
            .doc_info(&rec.doc_id)
            .map(|i| {
                let ext = crate::originals::sanitize_extension(&i.source_uri);
                (i.source_uri.clone(), ext)
            })
            .unwrap_or_default(),
    };
    let base = orig_name
        .rsplit_once('.')
        .map(|(b, _)| b.to_string())
        .filter(|b| !b.trim().is_empty())
        .unwrap_or_else(|| rec.doc_title.clone());
    match ext.as_str() {
        "txt" | "md" | "" => (
            format!("{base} (v{version}).txt"),
            edited.as_bytes().to_vec(),
            "Stored in the document's own text format.".to_string(),
        ),
        "rtf" => (
            format!("{base} (v{version}).rtf"),
            legal_rag_rag::text_to_rtf(edited).into_bytes(),
            "Regenerated as RTF from the edited text (content faithful; the original's styling is not preserved).".to_string(),
        ),
        other => (
            format!("{base} (v{version}).txt"),
            edited.as_bytes().to_vec(),
            format!(
                "The original format ({other}) cannot be regenerated server-side, so the edited version is stored as a text document; the original {other} file remains downloadable as version 1."
            ),
        ),
    }
}

/// POST /api/v1/knowledge/agents/edits/{id}/approve — write the
/// edited text back as a NEW VERSION and record the receipt. The
/// original version is never modified.
/// Piece 93 — the panel's decide body: an approval may carry a
/// "don't ask again in this thread" grant for the proposal's
/// class, plus the thread it was decided from.
#[derive(serde::Deserialize, Default)]
pub struct DecideBody {
    #[serde(default)]
    pub grant: bool,
    #[serde(default)]
    pub thread_id: Option<String>,
}

pub async fn approve_edit(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    body: Option<Json<DecideBody>>,
) -> Result<Json<EditRecord>, ApiError> {
    let done = approve_proposal(&state, &user, &id).await?;
    // Piece 93 — record the approval grant as a session event in
    // the deciding thread's log (auditable, thread-scoped; the
    // propose path enforces it from the log). Owner-checked via
    // the thread store; a grant is only ever created by this
    // explicit tap on an approval.
    if let Some(Json(body)) = body {
        if body.grant {
            if let Some(tid) = body.thread_id.as_deref().filter(|s| !s.trim().is_empty()) {
                if state.agent_chats.get(&user.email, tid).is_some() {
                    state.agent_chats.append_events(
                        &user.email,
                        tid,
                        vec![legal_rag_rag::SessionEvent::ApprovalGrant {
                            class: done.kind.clone(),
                        }],
                    );
                }
            }
        }
    }
    Ok(Json(done))
}

/// The approval core (Piece 85/90 decide path, extracted in
/// Piece 93 so the chat seams can apply a proposal immediately
/// under a thread grant — the SAME write path, guards included,
/// never a second one).
pub(crate) async fn approve_proposal(
    state: &AppState,
    user: &legal_rag_auth::User,
    id: &str,
) -> Result<EditRecord, ApiError> {
    let rec = state
        .edits
        .get(&user.email, id)
        .ok_or_else(|| not_found("edit not found"))?;
    if rec.status != "pending" {
        return Err(bad_request(format!("edit is no longer pending (status: {})", rec.status)));
    }
    // Piece 90: the decide endpoints serve every proposal kind in
    // the store — dispatch before the edit-specific flow (a delete
    // proposal legitimately holds no text).
    if rec.kind == "create" {
        return approve_create(state, user, &rec).await.map(|j| j.0);
    }
    if rec.kind == "delete" {
        return approve_delete(state, user, &rec).await.map(|j| j.0);
    }
    // Re-check access at approval (audit I5): edit rights revoked
    // since the proposal (removed from the Space, document
    // unshared) must stop the write-back. Private proposals are
    // owner-sealed and re-checked by the vault unlock on write.
    if rec.source != "private" && !can_edit_shared(state, user, &rec.doc_id) {
        return Err(bad_request(
            "you no longer have edit access to this document".to_string(),
        ));
    }
    let edited = rec.edited_text.clone();
    if edited.trim().is_empty() {
        return Err(bad_request("the proposal holds no edited text".to_string()));
    }
    let version = state.edits.next_version(&rec.root_doc_id);

    // No textual change: approve on the record, create nothing.
    if rec.diff.is_empty() {
        let done = state
            .edits
            .decide(&user.email, id, &user.email, true, None)
            .ok_or_else(|| not_found("edit not found"))?;
        return Ok(done);
    }

    // Piece 93 (P0) — moot at approve time: if the proposal's
    // edited text already equals the CURRENT version's text (an
    // earlier approval applied this very change), the proposal
    // is SUPERSEDED — ingest nothing, claim no version, and say
    // exactly that on the receipt. This is what approvals 3–10
    // of the production incident should have been.
    if rec.source != "private" {
        let latest_id = state
            .edits
            .lineage(&rec.root_doc_id)
            .last()
            .and_then(|e| e.result_doc_id.clone())
            .unwrap_or_else(|| rec.root_doc_id.clone());
        if let Ok(current) = shared_source_text(state, &latest_id).await {
            if normalize_text(&current) == normalize_text(&edited) {
                let done = state
                    .edits
                    .supersede(
                        &user.email,
                        id,
                        &user.email,
                        format!(
                            "Superseded — this change is already in the document: the current version ({latest_id}) already has exactly this text, so an earlier approval applied it. Nothing was ingested and no new version was created."
                        ),
                        Some(latest_id.clone()),
                    )
                    .ok_or_else(|| not_found("edit not found"))?;
                state.runs.record(
                    &user.email,
                    "document_edit",
                    "Document edit (superseded)",
                    &format!("{} — {}", rec.doc_title, rec.instruction),
                    "completed",
                    1,
                    0,
                    done.receipt.as_deref().unwrap_or(""),
                    None,
                );
                return Ok(done);
            }
        }
    }

    let outcome: (String, usize, String) = if rec.source == "private" {
        // Confidential write-back: chunk + embed off-corpus with the
        // private provider, then seal under the vault key. add_doc
        // refuses while locked, so a vault locked since the proposal
        // cannot be written to.
        let new_title = format!("{} (edited v{version})", rec.doc_title);
        let chunks = state
            .rag
            .extract_chunks_with(
                "edited-document.txt",
                edited.as_bytes(),
                state.private_embeddings.clone(),
            )
            .await?;
        let pairs: Vec<(String, Vec<f32>)> =
            chunks.into_iter().map(|c| (c.text, c.vector)).collect();
        let meta = state
            .private_vault
            .add_doc(
                &user.id,
                &new_title,
                crate::private_vault::sha256_hex(edited.as_bytes()),
                pairs,
            )
            .map_err(bad_request)?;
        let receipt = format!(
            "Version {version} sealed into the Confidential Vault as a new encrypted document (AES-256-GCM, {} chunks); the original private document is unchanged, and no plaintext entered the shared corpus. Private documents are stored as text, so no file format applies.",
            meta.chunks
        );
        (meta.id, version, receipt)
    } else {
        let new_title = format!("{} (v{version})", rec.doc_title);
        let (file_name, bytes, format_note) = version_file(state, &rec, &edited, version);
        let scope = legal_rag_rag::usage::new_scope();
        let report = legal_rag_rag::usage::scope_usage(scope.clone(), async {
            state
                .rag
                .process_document_complete(&file_name, &bytes, Some(new_title.clone()), None)
                .await
        })
        .await?;
        if report.doc_id == rec.doc_id {
            // Identical bytes deduplicated onto the source document:
            // the edit changed nothing the pipeline can see.
            let done = state
                .edits
                .decide(&user.email, id, &user.email, true, None)
                .ok_or_else(|| not_found("edit not found"))?;
            return Ok(done);
        }
        // Piece 93 (P0) — 0-chunk write-backs must never pass as
        // success. Root cause of the production incident: the
        // pipeline content-dedupes by document id, so re-ingesting
        // identical bytes returns chunks: 0 as Ok — when that
        // dedupe lands on a SIBLING version of the same lineage,
        // the change is already in the document → supersede. Any
        // other 0-chunk result fails loudly and the proposal
        // stays pending.
        if report.chunks == 0 {
            if state.edits.root_of(&report.doc_id) == rec.root_doc_id {
                let done = state
                    .edits
                    .supersede(
                        &user.email,
                        id,
                        &user.email,
                        format!(
                            "Superseded — this change is already in the document: the write-back deduplicated onto version {} of the same document, which already carries exactly this text. Nothing new was ingested and no new version was created.",
                            report.doc_id
                        ),
                        Some(report.doc_id.clone()),
                    )
                    .ok_or_else(|| not_found("edit not found"))?;
                return Ok(done);
            }
            return Err(legal_rag_common::Error::Upstream(format!(
                "the write-back produced 0 chunks for “{}” — nothing was ingested and the proposal stays pending; check the embeddings sidecar and retry the approval",
                rec.doc_title
            ))
            .into());
        }
        // Retain the new version's file as its original (Piece 29).
        if let Err(e) = crate::originals::save_original(&report.doc_id, &file_name, None, &bytes) {
            tracing::warn!(
                doc_id = %report.doc_id,
                error = %e,
                "could not retain the edited version's file; the version is indexed without one"
            );
        }
        // File the new version wherever the source was filed, and
        // unfile the source there: Workspace retrieval now serves the
        // new version, while the source stays in the vault (and in
        // the version list) untouched.
        let owner = crate::routes::matters::doc_owner_or_admin(state, user, &rec.doc_id);
        let matters: Vec<_> = state
            .matters
            .matters_of_document(&rec.doc_id)
            .into_iter()
            .filter(|m| {
                owner
                    || crate::routes::matters::require_filing_change(state, user, m, Some(&rec.doc_id)).is_ok()
            })
            .collect();
        for matter in &matters {
            if let Err(e) = state.matters.remove_document(&matter.id, &rec.doc_id) {
                tracing::error!(error = %e, "version filing removal not persisted");
            }
            if let Err(e) = state.matters.add_document(&matter.id, &report.doc_id) {
                tracing::error!(error = %e, "version filing not persisted");
            }
        }
        // Carry the source's legal-validity metadata over — it is the
        // same document, a new version of it.
        if let Some(meta) = state.rag.document_meta(&rec.doc_id) {
            state.rag.merge_document_meta(&report.doc_id, meta);
        }
        state.rag.set_document_owner(&report.doc_id, &user.id);
        crate::routes::billing::settle_with_payload(
            state,
            user,
            &scope,
            "upload",
            &new_title,
            "Document edit write-back",
            &format!("{} chunks", report.chunks),
            0,
            Some(serde_json::json!({ "edit_id": rec.id, "doc_id": report.doc_id })),
        );
        let receipt = format!(
            "Version {version} ingested as a new document ({} chunks) and filed in place of the previous version in {} workspace(s); the original version remains in the vault, downloadable and listed. {format_note}",
            report.chunks,
            matters.len()
        );
        (report.doc_id, version, receipt)
    };

    let done = state
        .edits
        .decide(
            &user.email,
            id,
            &user.email,
            true,
            Some((outcome.0.clone(), outcome.1, outcome.2.clone())),
        )
        .ok_or_else(|| not_found("edit not found"))?;
    state.runs.record(
        &user.email,
        "document_edit",
        "Document edit (approved)",
        &format!("{} — {}", rec.doc_title, rec.instruction),
        "completed",
        1,
        0,
        &outcome.2,
        None,
    );
    Ok(done)
}

/// POST /api/v1/knowledge/agents/edits/{id}/reject — discard the
/// proposal; the outcome is recorded, nothing is written.
pub async fn reject_edit(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<EditRecord>, ApiError> {
    let rec = state
        .edits
        .get(&user.email, &id)
        .ok_or_else(|| not_found("edit not found"))?;
    if rec.status != "pending" {
        return Err(bad_request(format!("edit is no longer pending (status: {})", rec.status)));
    }
    let done = state
        .edits
        .decide(&user.email, &id, &user.email, false, None)
        .ok_or_else(|| not_found("edit not found"))?;
    // Piece 90: same rejection lifecycle for every kind; only the
    // run-history wording differs.
    let (kind, name, note) = match rec.kind.as_str() {
        "create" => (
            "document_create",
            "Document create (rejected)",
            "Proposal rejected by the approver; the content was discarded and no document was created.",
        ),
        "delete" => (
            "document_delete",
            "Document delete (rejected)",
            "Proposal rejected by the approver; the document is unchanged.",
        ),
        _ => (
            "document_edit",
            "Document edit (rejected)",
            "Proposal rejected by the approver; the edited text was discarded and nothing was written back.",
        ),
    };
    state.runs.record(
        &user.email,
        kind,
        name,
        &format!("{} — {}", rec.doc_title, rec.instruction),
        "rejected",
        1,
        0,
        note,
        None,
    );
    Ok(Json(done))
}

/// One version in a document's lineage (the versions view).
#[derive(Serialize)]
pub struct VersionView {
    pub version: usize,
    pub doc_id: String,
    pub title: String,
    pub current: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approver: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// GET /api/v1/vault/documents/{id}/versions — the version lineage
/// of a document (v1 = the original upload, then every approved
/// edit), with each version's provenance receipt.
pub async fn document_versions(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(doc_id): Path<String>,
) -> Result<Json<Vec<VersionView>>, ApiError> {
    let private = state
        .private_vault
        .list_docs(&user.id)
        .map(|docs| docs.iter().any(|d| d.id == doc_id))
        .unwrap_or(false);
    if !private && !crate::routes::matters::doc_visible(&state, &user, &doc_id) {
        return Err(not_found("document not found"));
    }
    let root = state.edits.root_of(&doc_id);
    let lineage = state.edits.lineage(&root);
    let latest = lineage
        .last()
        .and_then(|e| e.result_doc_id.clone())
        .unwrap_or_else(|| root.clone());
    let title_of = |id: &str, fallback: &str| -> String {
        if private {
            state
                .private_vault
                .list_docs(&user.id)
                .ok()
                .and_then(|docs| docs.into_iter().find(|d| d.id == id).map(|d| d.title))
                .unwrap_or_else(|| fallback.to_string())
        } else {
            state.rag.doc_title(id).unwrap_or_else(|| fallback.to_string())
        }
    };
    let root_title = lineage
        .first()
        .map(|e| e.doc_title.clone())
        .unwrap_or_else(|| title_of(&root, "Document"));
    let mut views = vec![VersionView {
        version: 1,
        doc_id: root.clone(),
        title: title_of(&root, &root_title),
        current: latest == root,
        instruction: None,
        approver: None,
        receipt: Some("The original document as uploaded.".to_string()),
        decided_at: None,
    }];
    for e in &lineage {
        let Some(result) = &e.result_doc_id else { continue };
        views.push(VersionView {
            version: e.version.unwrap_or(0),
            doc_id: result.clone(),
            title: title_of(result, &e.doc_title),
            current: *result == latest,
            instruction: Some(e.instruction.clone()),
            approver: e.approver.clone(),
            receipt: e.receipt.clone(),
            decided_at: e.decided_at,
        });
    }
    Ok(Json(views))
}

/// Receipt note for filing a created document into a Workspace:
/// failure is surfaced, never silently omitted (I9).
fn filed_note(filed: Result<bool, String>) -> String {
    match filed {
        Ok(true) => " Filed into the chat's Workspace.".to_string(),
        Ok(false) => " It was not filed into a Workspace (the Workspace no longer exists).".to_string(),
        Err(_) => " It could not be filed into the chat's Workspace (filing failed; the document is in the vault).".to_string(),
    }
}

#[cfg(test)]
mod filed_note_tests {
    use super::filed_note;

    #[test]
    fn filing_failure_is_surfaced_in_receipt_note() {
        assert!(filed_note(Ok(true)).contains("Filed into"));
        assert!(filed_note(Ok(false)).contains("not filed"));
        let note = filed_note(Err("db exploded".to_string()));
        assert!(note.contains("could not be filed"), "{note}");
    }
}
