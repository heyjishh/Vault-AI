//! `POST /api/v1/admin/phasec/apply-doc` — Phase C corpus apply.
//!
//! Phase C prepares corpus documents off-box (Spot shards run
//! chunking, embeddings and LLM extraction); this endpoint is the
//! only door back into the live stores, so the server stays the
//! single writer (the graph and registry are in-memory with a
//! 5-minute wholesale Postgres snapshot — an applied document is
//! in the next snapshot like any pilot-ingested one).
//!
//! Gating, in order:
//! 1. `LEGAL_RAG_PHASEC_APPLY=1` at boot (AppState flag) — else
//!    404, before auth or body handling, so prod behavior is
//!    unchanged while the gate is off.
//! 2. Admin auth, mirroring the `AdminUser` extractor exactly
//!    (401 without a valid bearer token, 403 for non-admins) —
//!    checked manually because the gate must answer first.
//! 3. JSON shape, then the rag crate's validation (400, nothing
//!    stored), then the apply itself (500 with the reason on a
//!    mid-apply failure, after cleanup).

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use legal_rag_rag::{
    PreparedChunk, PreparedDocument, PreparedEntity, PreparedRelation,
};
use serde::{Deserialize, Serialize};

use crate::state::AppState;

#[derive(Deserialize)]
pub struct ApplyDocRequest {
    pub doc_id: String,
    pub source_uri: String,
    pub title: String,
    pub shard_id: String,
    pub route: String,
    pub model: String,
    pub prompt_version: String,
    /// Chunk-first apply: chunks + embeddings only, LLM extraction
    /// pending. Stored Ready + retrievable; a later non-pending
    /// apply of the same doc_id enriches it (see
    /// `apply_prepared_document`). Absent = false (full apply).
    #[serde(default)]
    pub llm_pending: bool,
    pub chunks: Vec<ApplyChunk>,
    #[serde(default)]
    pub entities: Vec<ApplyEntity>,
    #[serde(default)]
    pub relations: Vec<ApplyRelation>,
}

#[derive(Deserialize)]
pub struct ApplyChunk {
    pub chunk_id: String,
    pub ordinal: usize,
    pub text: String,
    pub embedding: Vec<f32>,
    /// `"parent"` | `"child"` | `"aug"`.
    pub pc: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub aug_kind: Option<String>,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub aug_keywords: Option<String>,
}

#[derive(Deserialize)]
pub struct ApplyEntity {
    pub name: String,
    #[serde(default)]
    pub kind: String,
    pub chunk_ids: Vec<String>,
}

#[derive(Deserialize)]
pub struct ApplyRelation {
    pub from: String,
    pub to: String,
    pub predicate: String,
    pub chunk_ids: Vec<String>,
}

#[derive(Serialize)]
pub struct ApplyDocResponse {
    pub doc_id: String,
    pub skipped: bool,
    /// True when this apply enriched a chunk-first (llm_pending)
    /// document instead of skipping it.
    pub enriched: bool,
    pub chunks_stored: usize,
    pub entities: usize,
    pub relations: usize,
}

fn error_response(status: StatusCode, message: String) -> axum::response::Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

/// Admin check mirroring the `AdminUser` extractor: a missing or
/// invalid bearer token is 401, a non-admin is 403 with the same
/// message. Returns the error response on failure.
fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<(), axum::response::Response> {
    let header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            error_response(
                StatusCode::UNAUTHORIZED,
                "authentication failed: missing Authorization header".to_string(),
            )
        })?;
    let token = header.strip_prefix("Bearer ").ok_or_else(|| {
        error_response(
            StatusCode::UNAUTHORIZED,
            "authentication failed: expected Bearer token".to_string(),
        )
    })?;
    let user = state
        .auth
        .authenticate(token)
        .map_err(|e| error_response(StatusCode::UNAUTHORIZED, e.to_string()))?;
    if user.role != legal_rag_auth::ROLE_ADMIN {
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "bad request: admin role required".to_string(),
        ));
    }
    Ok(())
}

fn to_prepared(body: ApplyDocRequest) -> PreparedDocument {
    PreparedDocument {
        doc_id: body.doc_id,
        source_uri: body.source_uri,
        title: body.title,
        shard_id: body.shard_id,
        route: body.route,
        model: body.model,
        prompt_version: body.prompt_version,
        llm_pending: body.llm_pending,
        chunks: body
            .chunks
            .into_iter()
            .map(|c| PreparedChunk {
                chunk_id: c.chunk_id,
                ordinal: c.ordinal,
                text: c.text,
                embedding: c.embedding,
                pc: c.pc,
                parent_id: c.parent_id,
                aug_kind: c.aug_kind,
                source_id: c.source_id,
                aug_keywords: c.aug_keywords,
            })
            .collect(),
        entities: body
            .entities
            .into_iter()
            .map(|e| PreparedEntity {
                name: e.name,
                kind: e.kind,
                chunk_ids: e.chunk_ids,
            })
            .collect(),
        relations: body
            .relations
            .into_iter()
            .map(|r| PreparedRelation {
                from: r.from,
                to: r.to,
                predicate: r.predicate,
                chunk_ids: r.chunk_ids,
            })
            .collect(),
    }
}

/// Apply one prepared corpus document. The body is read as raw
/// bytes (not the `Json` extractor) so the gate and auth checks
/// answer before any body rejection can.
pub async fn apply_doc(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if !state.phasec_apply_enabled {
        return error_response(StatusCode::NOT_FOUND, "not found".to_string());
    }
    if let Err(resp) = require_admin(&state, &headers) {
        return resp;
    }
    let request: ApplyDocRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!("bad request: invalid apply-doc JSON: {e}"),
            );
        }
    };
    match state.rag.apply_prepared_document(to_prepared(request)).await {
        Ok(report) => Json(ApplyDocResponse {
            doc_id: report.doc_id,
            skipped: report.skipped,
            enriched: report.enriched,
            chunks_stored: report.chunks_stored,
            entities: report.entities,
            relations: report.relations,
        })
        .into_response(),
        Err(legal_rag_common::Error::BadRequest(m)) => {
            error_response(StatusCode::BAD_REQUEST, format!("bad request: {m}"))
        }
        Err(legal_rag_common::Error::Conflict(m)) => {
            error_response(StatusCode::CONFLICT, format!("conflict: {m}"))
        }
        // Mid-apply failure: the rag layer already cleaned up.
        // The caller is a machine ledgering per-document outcomes,
        // so the reason is included (admin-only endpoint).
        Err(e) => {
            tracing::warn!(error = %e, "phasec apply failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn test_state(phasec_enabled: bool) -> (AppState, String) {
        crate::state::test_support::test_state(phasec_enabled)
    }

    async fn serve(state: AppState) -> String {
        let app = crate::routes::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    fn apply_body() -> serde_json::Value {
        serde_json::json!({
            "doc_id": "doc-0123456789ab",
            "source_uri": "s3://corpus-bucket/CESTAT/2026/case.pdf",
            "title": "Acme v. Beta",
            "shard_id": "shard-001",
            "route": "spot-vllm",
            "model": "gpt-oss-120b",
            "prompt_version": "v3",
            "chunks": [
                {"chunk_id": "p0", "ordinal": 0, "text": "Acme Corp pays Beta LLC.", "embedding": vec![0.1; 16], "pc": "parent"},
                {"chunk_id": "p1", "ordinal": 1, "text": "The notice period is two months.", "embedding": vec![0.2; 16], "pc": "parent"}
            ],
            "entities": [{"name": "Acme Corp", "kind": "party", "chunk_ids": ["p0"]}],
            "relations": [{"from": "Acme Corp", "to": "Beta LLC", "predicate": "pays", "chunk_ids": ["p0"]}]
        })
    }

    /// Cross-crate contract: the exact JSON shape phasec-bin's
    /// build_doc_payload emits (explicit nulls for absent optionals,
    /// pc always a string, aug_keywords top-level) must deserialize
    /// and convert losslessly. The pre-alignment shape (pc: null +
    /// metadata map) must be rejected, so the two sides cannot drift
    /// back apart silently.
    #[test]
    fn phasec_bin_payload_shape_deserializes() {
        let body = serde_json::json!({
            "doc_id": "doc-0123456789ab",
            "source_uri": "s3://indian-tribunal-judgments-lex-149/CESTAT/2026/case.pdf",
            "title": "Acme v. Beta",
            "shard_id": "Trib-00001",
            "route": "spot-vllm",
            "model": "gpt-oss-120b",
            "prompt_version": "appendix-a-v1",
            "chunks": [
                {"chunk_id": "doc-0123456789ab#0", "ordinal": 0,
                 "text": "Acme Corp pays Beta LLC.", "embedding": vec![0.1; 16],
                 "pc": "parent", "parent_id": null, "aug_kind": null,
                 "source_id": null, "aug_keywords": "notice period, section 34"},
                {"chunk_id": "doc-0123456789ab#0#c0", "ordinal": 0,
                 "text": "Acme Corp pays Beta LLC.", "embedding": vec![0.1; 16],
                 "pc": "child", "parent_id": "doc-0123456789ab#0",
                 "aug_kind": null, "source_id": null, "aug_keywords": null},
                {"chunk_id": "doc-0123456789ab#0#kw", "ordinal": 0,
                 "text": "notice period section 34", "embedding": vec![0.1; 16],
                 "pc": "aug", "parent_id": null, "aug_kind": "keywords",
                 "source_id": "doc-0123456789ab#0", "aug_keywords": null}
            ],
            "entities": [{"name": "Acme Corp", "kind": "party",
                          "chunk_ids": ["doc-0123456789ab#0"]}],
            "relations": [{"from": "Acme Corp", "to": "Beta LLC",
                           "predicate": "HELD_AGAINST",
                           "chunk_ids": ["doc-0123456789ab#0"]}]
        });
        let req: ApplyDocRequest = serde_json::from_value(body).unwrap();
        let prepared = to_prepared(req);
        assert_eq!(prepared.chunks.len(), 3);
        assert_eq!(prepared.chunks[0].pc, "parent");
        assert_eq!(
            prepared.chunks[0].aug_keywords.as_deref(),
            Some("notice period, section 34")
        );
        assert_eq!(prepared.chunks[1].parent_id.as_deref(), Some("doc-0123456789ab#0"));
        assert_eq!(prepared.chunks[2].aug_kind.as_deref(), Some("keywords"));
        assert_eq!(prepared.relations[0].predicate, "HELD_AGAINST");

        // Pre-alignment shape (pc: null + metadata map) is rejected.
        let old = serde_json::json!({
            "doc_id": "doc-0123456789ab",
            "source_uri": "s3://b/k.pdf", "title": "t", "shard_id": "Trib-00001",
            "route": "spot-vllm", "model": "gpt-oss-120b",
            "prompt_version": "appendix-a-v1",
            "chunks": [{"chunk_id": "doc-0123456789ab#0", "ordinal": 0,
                        "text": "x", "embedding": vec![0.1; 16], "pc": null,
                        "parent_id": null, "aug_kind": null, "source_id": null,
                        "metadata": {}}],
            "entities": [], "relations": []
        });
        assert!(serde_json::from_value::<ApplyDocRequest>(old).is_err());
    }

    #[tokio::test]
    async fn gate_off_answers_404_before_auth() {
        let (state, _token) = test_state(false);
        let base = serve(state).await;
        let resp = reqwest::Client::new()
            .post(format!("{base}/api/v1/admin/phasec/apply-doc"))
            .json(&apply_body())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn gate_on_requires_admin_auth() {
        let (state, _token) = test_state(true);
        let base = serve(state).await;
        let client = reqwest::Client::new();
        // No token at all: 401 (mirrors the AdminUser extractor).
        let resp = client
            .post(format!("{base}/api/v1/admin/phasec/apply-doc"))
            .json(&apply_body())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
        // A non-admin token: 403.
        let (_user, tokens) = {
            // Register a plain user through the auth API surface
            // the state was built with is awkward here; use the
            // register route instead.
            let resp = client
                .post(format!("{base}/api/v1/auth/register"))
                .json(&serde_json::json!({"email": "plain@phasec.test", "password": "phasec-test-password"}))
                .send()
                .await
                .unwrap();
            assert!(resp.status().is_success(), "register: {}", resp.status());
            let v: serde_json::Value = resp.json().await.unwrap();
            ((), v)
        };
        let plain_token = tokens["tokens"]["access_token"].as_str().unwrap().to_string();
        let resp = client
            .post(format!("{base}/api/v1/admin/phasec/apply-doc"))
            .bearer_auth(plain_token)
            .json(&apply_body())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn happy_path_applies_then_skips() {
        let (state, token) = test_state(true);
        let base = serve(state).await;
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{base}/api/v1/admin/phasec/apply-doc"))
            .bearer_auth(&token)
            .json(&apply_body())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let v: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(v["doc_id"], "doc-0123456789ab");
        assert_eq!(v["skipped"], false);
        assert_eq!(v["chunks_stored"], 2);
        assert_eq!(v["entities"], 1);
        assert_eq!(v["relations"], 1);
        // Idempotent re-apply.
        let resp = client
            .post(format!("{base}/api/v1/admin/phasec/apply-doc"))
            .bearer_auth(&token)
            .json(&apply_body())
            .send()
            .await
            .unwrap();
        let v: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(v["skipped"], true);
        assert_eq!(v["chunks_stored"], 0);
        // Validation failure is a 400 and stores nothing.
        let mut bad = apply_body();
        bad["doc_id"] = serde_json::json!("doc-ffffffffffff");
        bad["chunks"][0]["embedding"] = serde_json::json!(vec![0.1; 4]);
        let resp = client
            .post(format!("{base}/api/v1/admin/phasec/apply-doc"))
            .bearer_auth(&token)
            .json(&bad)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    fn chunk_first_body() -> serde_json::Value {
        // Same chunks as apply_body(), no graph: the chunk/embed-
        // first form of the same document.
        let mut body = apply_body();
        body["route"] = serde_json::json!("chunk-first");
        body["model"] = serde_json::json!("BAAI/bge-m3");
        body["prompt_version"] = serde_json::json!("chunker-v1-1200x200");
        body["llm_pending"] = serde_json::json!(true);
        body["entities"] = serde_json::json!([]);
        body["relations"] = serde_json::json!([]);
        body
    }

    /// Chunk-first lifecycle: pending apply stores + marks pending;
    /// pending re-apply skips; the full apply enriches (graph lands,
    /// chunks replaced, enriched=true); further applies of either
    /// form skip — a chunk-first replay never downgrades.
    #[tokio::test]
    async fn chunk_first_then_enrich() {
        let (state, token) = test_state(true);
        let base = serve(state).await;
        let client = reqwest::Client::new();
        let post = |body: serde_json::Value| {
            let client = client.clone();
            let base = base.clone();
            let token = token.clone();
            async move {
                let resp = client
                    .post(format!("{base}/api/v1/admin/phasec/apply-doc"))
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                let status = resp.status();
                let v: serde_json::Value = resp.json().await.unwrap();
                (status, v)
            }
        };

        // 1. Chunk-first apply: stored, not enriched, no graph.
        let (status, v) = post(chunk_first_body()).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{v}");
        assert_eq!(v["skipped"], false);
        assert_eq!(v["enriched"], false);
        assert_eq!(v["chunks_stored"], 2);
        assert_eq!(v["entities"], 0);
        assert_eq!(v["relations"], 0);

        // 2. Pending re-apply: idempotent skip.
        let (_, v) = post(chunk_first_body()).await;
        assert_eq!(v["skipped"], true);
        assert_eq!(v["enriched"], false);

        // 3. Full apply enriches: graph lands on the same chunks.
        let (status, v) = post(apply_body()).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{v}");
        assert_eq!(v["skipped"], false);
        assert_eq!(v["enriched"], true);
        assert_eq!(v["chunks_stored"], 2);
        assert_eq!(v["entities"], 1);
        assert_eq!(v["relations"], 1);

        // 4. Full re-apply skips; chunk-first replay cannot downgrade.
        let (_, v) = post(apply_body()).await;
        assert_eq!(v["skipped"], true);
        let (_, v) = post(chunk_first_body()).await;
        assert_eq!(v["skipped"], true);
        assert_eq!(v["enriched"], false);

        // 5. A pending payload carrying graph is a 400.
        let mut bad = chunk_first_body();
        bad["doc_id"] = serde_json::json!("doc-eeeeeeeeeeee");
        bad["entities"] = serde_json::json!([{"name": "X", "kind": "party", "chunk_ids": ["p0"]}]);
        let (status, _) = post(bad).await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    }
}
