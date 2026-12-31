use axum::extract::{DefaultBodyLimit, State};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};

use crate::state::AppState;

pub mod admin;
pub mod agent_chat;
pub mod alerts;
pub mod annotations;
pub mod auth;
pub mod billing;
pub mod create;
pub mod feedback;
pub mod golden;
pub mod insights;
pub mod knowledge;
pub mod matters;
pub mod mcp;
pub mod prompts;
pub mod templates;
pub mod connectors;
pub mod doc_edits;
pub mod exports;
pub mod spaces;
pub mod private_vault;
pub mod uploads;
pub mod settings;
pub mod vault;
pub mod phasec;
pub mod translate;

/// Shared citator context normalization for the Ask-family routes
/// (Ask, research, draft, autonomous): state through the shared
/// vocabulary (unknown codes become None, never a crash), applicant
/// trimmed with empty becoming None. One implementation so every
/// surface normalizes identically.
pub(crate) fn citator_context(
    state: Option<&str>,
    applicant: Option<&str>,
) -> legal_rag_rag::CitatorContext {
    legal_rag_rag::CitatorContext {
        state: state.and_then(legal_rag_rag::citator_v2::normalize_request_state),
        applicant: applicant
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    }
}

/// Assemble the full API router.
pub fn router(state: AppState) -> Router {
    // Upload body limits (Piece 25). Axum's Json extractor caps bodies
    // at 2 MB by default, which silently 413'd every real-world file.
    // The two document POST routes accept a whole file as base64 JSON:
    // a 100 MB file is ~133 MB of base64, so their limit is 145 MB
    // (the handlers enforce the exact 100 MB decoded cap). Chunked
    // upload sessions (routes::uploads) take small parts instead —
    // 10 MB of room for an 8 MB part plus its envelope — because no
    // single request may approach the tunnel/edge ceilings.
    let big_uploads = Router::new()
        .route("/api/v1/vault/documents", post(vault::upload_document))
        .route("/api/v1/private-vault/documents", post(private_vault::upload_document))
        .layer(DefaultBodyLimit::max(145 * 1024 * 1024));
    // Translate upload: whole PDF as multipart, handler caps at 500 MB.
    let translate_upload = Router::new()
        .route("/api/v1/translate/jobs", post(translate::create_job))
        .layer(DefaultBodyLimit::max(510 * 1024 * 1024));
    let chunked_uploads = Router::new()
        .route("/api/v1/vault/uploads", post(uploads::vault_init))
        .route("/api/v1/vault/uploads/{id}/parts/{index}", post(uploads::vault_part))
        .route("/api/v1/vault/uploads/{id}/complete", post(uploads::vault_complete))
        .route("/api/v1/vault/uploads/{id}", delete(uploads::vault_abort))
        .route("/api/v1/private-vault/uploads", post(uploads::pv_init))
        .route("/api/v1/private-vault/uploads/{id}/parts/{index}", post(uploads::pv_part))
        .route("/api/v1/private-vault/uploads/{id}/complete", post(uploads::pv_complete))
        .route("/api/v1/private-vault/uploads/{id}", delete(uploads::pv_abort))
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024));
    // Phase C apply: one prepared document per request — chunk
    // texts plus a JSON embedding per chunk (parents, children
    // and aux units), so a large judgment runs to tens of MB.
    // The largest SC judgment (1,006 pages, ~25k texts) exceeds
    // 256 MB of JSON; 1 GiB covers it with headroom. Admin-only
    // and boot-gated (the handler 404s while off).
    let phasec_apply = Router::new()
        .route("/api/v1/admin/phasec/apply-doc", post(phasec::apply_doc))
        .layer(DefaultBodyLimit::max(1024 * 1024 * 1024));
    Router::new()
        .route("/", get(crate::frontend::index))
        .route("/admin", get(crate::frontend::admin_index))
        .route("/admin/", get(crate::frontend::admin_index))
        .route("/admin/{*path}", get(crate::frontend::admin_fallback))
        .route("/health", get(health))
        // Auth wall: local JWT + Auth0-compatible OIDC.
        .route("/api/v1/auth/register", post(auth::register))
        .route("/api/v1/auth/login", post(auth::login))
        .route("/api/v1/auth/refresh", post(auth::refresh))
        .route("/api/v1/auth/logout", post(auth::logout))
        .route("/api/v1/auth/password", post(auth::change_password))
        .route("/api/v1/auth/me", get(auth::me))
        .route("/api/v1/auth/oidc/login", get(auth::oidc_login))
        .route("/api/v1/auth/oidc/callback", get(auth::oidc_callback))
        // Vault: document ingestion (S3 + direct upload).
        .route("/api/v1/vault/search", get(vault::search_documents))
        .route("/api/v1/vault/documents", get(vault::list_documents))
        .route("/api/v1/vault/documents/{id}", delete(vault::delete_document))
        .route("/api/v1/vault/documents/{id}/original", get(vault::download_original))
        .route("/api/v1/vault/documents/{id}/chunks", get(vault::document_chunks))
        .route(
            "/api/v1/vault/documents/{id}/metadata",
            patch(vault::update_document_meta),
        )
        .route("/api/v1/vault/ingest", post(vault::ingest_s3))
        // MCP: Model Context Protocol server for external clients.
        .route("/mcp", post(mcp::handle).get(mcp::info))
        .route("/api/v1/admin/mcp", get(mcp::admin_info))
        // Knowledge: RAG query.
        .route("/api/v1/knowledge/query", post(knowledge::query))
        .route("/api/v1/knowledge/feedback", post(feedback::submit_vote))
        .route("/api/v1/admin/feedback", get(feedback::list_votes))
        .route("/api/v1/knowledge/source-document", post(knowledge::source_document))
        .route("/api/v1/knowledge/query/stream", post(knowledge::query_stream))
        .route("/api/v1/knowledge/research", post(knowledge::research))
        .route("/api/v1/knowledge/refine", post(knowledge::refine))
        .route("/api/v1/knowledge/cache-stats", get(knowledge::cache_stats))
        .route("/api/v1/admin/hit-test", post(knowledge::hit_test))
        .route("/api/v1/admin/retrieval-status", get(knowledge::retrieval_status))
        .route("/api/v1/knowledge/workflows", get(knowledge::workflow_list))
        .route("/api/v1/knowledge/workflows/run", post(knowledge::workflow_run))
        .route("/api/v1/knowledge/agents/autonomous", post(knowledge::autonomous_run))
        .route("/api/v1/knowledge/agents/autonomous/plan", post(knowledge::autonomous_plan))
        .route("/api/v1/knowledge/agents/runs", get(knowledge::agent_runs_list))
        .route("/api/v1/knowledge/agents/runs/{id}", get(knowledge::agent_run_get))
        .route("/api/v1/knowledge/agents/tools/plan", post(knowledge::tool_plan))
        .route("/api/v1/knowledge/agents/tools/run", post(knowledge::tool_agent_run))
        .route("/api/v1/knowledge/agents/edits/propose", post(doc_edits::propose_edit))
        .route("/api/v1/knowledge/agents/edits", get(doc_edits::list_edits))
        .route("/api/v1/knowledge/agents/edits/{id}", get(doc_edits::get_edit))
        .route("/api/v1/knowledge/agents/edits/{id}/download", get(doc_edits::download_edit))
        .route("/api/v1/knowledge/agents/edits/{id}/approve", post(doc_edits::approve_edit))
        .route("/api/v1/knowledge/agents/edits/{id}/reject", post(doc_edits::reject_edit))
        .route("/api/v1/vault/documents/{id}/versions", get(doc_edits::document_versions))
        // Agent Chat (Piece 86): one textbox — the model picks its tools.
        .route("/api/v1/agent/chat", post(agent_chat::chat_blocking))
        .route("/api/v1/agent/chat/stream", post(agent_chat::chat_stream))
        .route("/api/v1/agent/chat/web", get(agent_chat::web_status))
        .route("/api/v1/agent/chat/threads", get(agent_chat::list_threads))
        .route("/api/v1/agent/chat/threads/{id}", get(agent_chat::get_thread))
        .route("/api/v1/agent/chat/threads/{id}/fork", post(agent_chat::fork_thread))
        .route("/api/v1/agent/chat/threads/{id}/cancel", post(agent_chat::cancel_thread))
        .route("/api/v1/agent/chat/threads/{id}/grants/revoke", post(agent_chat::revoke_grant))
        // Agent exports (Piece 94): the export_document tool's records + downloads.
        .route("/api/v1/agent/exports", get(exports::list_exports))
        .route("/api/v1/agent/exports/{id}/download", get(exports::download_export))
        .route("/api/v1/knowledge/stats", get(knowledge::stats))
        .route("/api/v1/knowledge/graph", get(knowledge::graph_view))
        // Create: Interact with a document + Draft generation.
        .route("/api/v1/knowledge/interact", post(create::interact))
        .route("/api/v1/knowledge/interact/stream", post(create::interact_stream))
        .route("/api/v1/knowledge/draft", post(create::draft))
        .route("/api/v1/translate/status", get(translate::status))
        .route("/api/v1/translate/sources", get(translate::sources))
        .route("/api/v1/translate/jobs/from-vault", post(translate::create_job_from_vault))
        .route("/api/v1/translate/jobs", get(translate::list_jobs))
        .route("/api/v1/translate/jobs/{id}", get(translate::get_job).delete(translate::delete_job))
        .route("/api/v1/translate/jobs/{id}/rerun", post(translate::rerun_job))
        .route("/api/v1/translate/jobs/{id}/download", get(translate::download))
        .route("/api/v1/translate/jobs/{id}/view", get(translate::view))
        // Matters: workspaces with living memory.
        .route("/api/v1/matters", get(matters::list_matters).post(matters::create_matter))
        .route(
            "/api/v1/matters/{id}",
            get(matters::get_matter).patch(matters::update_matter).delete(matters::delete_matter),
        )
        .route("/api/v1/matters/{id}/documents", post(matters::attach_document))
        .route("/api/v1/matters/{id}/documents/{doc_id}", delete(matters::detach_document))
        .route("/api/v1/matters/{id}/timeline", get(matters::matter_timeline))
        .route("/api/v1/matters/{id}/memory", get(matters::matter_memory))
        // Spaces: multi-tenant containers above Briefs.
        .route("/api/v1/spaces", get(spaces::list_spaces).post(spaces::create_space))
        .route(
            "/api/v1/spaces/{id}",
            get(spaces::get_space).patch(spaces::update_space).delete(spaces::delete_space),
        )
        .route("/api/v1/spaces/{id}/members", post(spaces::add_member))
        .route("/api/v1/spaces/{id}/members/{user_id}", delete(spaces::remove_member))
        .route("/api/v1/settings/public", get(settings::public_settings))
        .route(
            "/api/v1/admin/settings",
            get(settings::admin_get).put(settings::admin_put),
        )
        .route("/api/v1/private-vault/status", get(private_vault::status))
        .route("/api/v1/private-vault/password", post(private_vault::set_password))
        .route(
            "/api/v1/private-vault/password/change",
            post(private_vault::change_password),
        )
        .route("/api/v1/private-vault/unlock", post(private_vault::unlock))
        .route("/api/v1/private-vault/lock", post(private_vault::lock))
        .route(
            "/api/v1/private-vault/documents",
            get(private_vault::list_documents),
        )
        .route("/api/v1/private-vault/documents/{id}", delete(private_vault::delete_document))
        // Prompt library (Piece 63): curated collection + user prompts.
        .route("/api/v1/prompts", get(prompts::list_prompts).post(prompts::create_prompt))
        .route(
            "/api/v1/prompts/{id}",
            patch(prompts::update_prompt).delete(prompts::delete_prompt),
        )
        .route("/api/v1/prompts/{id}/star", post(prompts::star_prompt))
        .route("/api/v1/prompts/{id}/share", post(prompts::share_prompt))
        // Template library (Piece 68): curated collection + user templates.
        .route("/api/v1/templates", get(templates::list_templates).post(templates::create_template))
        .route(
            "/api/v1/templates/{id}",
            patch(templates::update_template).delete(templates::delete_template),
        )
        .route("/api/v1/templates/from-document", post(templates::from_document))
        .route("/api/v1/templates/{id}/star", post(templates::star_template))
        .route("/api/v1/templates/{id}/share", post(templates::share_template))
        // Workspace alerts (Piece 79): case/query watches anchored to a
        // Workspace; a background loop re-checks them every 6 hours and
        // the owner can check on demand.
        .route("/api/v1/matters/{id}/alerts", get(alerts::list_alerts).post(alerts::create_alert))
        .route("/api/v1/alerts/{id}", delete(alerts::delete_alert))
        .route("/api/v1/alerts/{id}/check", post(alerts::check_alert))
        .route("/api/v1/alerts/{id}/read", post(alerts::read_alert))
        // Document-source connectors (Piece 70): OAuth connect +
        // browse + import into the Vault. The callback carries no
        // session — the state nonce identifies the user.
        .route("/api/v1/connectors", get(connectors::list_connectors))
        .route("/api/v1/connectors/{provider}/auth-url", get(connectors::auth_url))
        .route("/api/v1/connectors/{provider}/callback", get(connectors::callback))
        .route("/api/v1/connectors/{provider}/disconnect", post(connectors::disconnect))
        .route("/api/v1/connectors/{provider}/files", get(connectors::list_files))
        .route("/api/v1/connectors/{provider}/import", post(connectors::import_file))
        // Dashboard (user home).
        .route("/api/v1/dashboard/me", get(insights::my_dashboard))
        .route("/api/v1/dashboard/activity/{id}", delete(insights::delete_my_activity))
        .route("/api/v1/dashboard/activity/delete-many", post(insights::delete_my_activities))
        // Billing: token plans, subscriptions, payments (YouPI-PG UPI).
        .route("/api/v1/billing/plans", get(billing::list_plans))
        .route("/api/v1/billing/me", get(billing::my_billing))
        .route("/api/v1/billing/checkout", post(billing::checkout))
        .route("/api/v1/billing/payments", get(billing::my_payments))
        .route("/api/v1/billing/payments/{id}", get(billing::payment_status))
        .route("/api/v1/billing/payments/{id}/complete-mock", post(billing::complete_mock))
        .route("/api/v1/billing/webhook/youpi", post(billing::youpi_webhook))
        // Command Center: user administration (admin role required).
        .route("/api/v1/admin/citator/backfill", post(admin::backfill_citator))
        .route("/api/v1/admin/citator/v2/backfill", post(admin::backfill_citator_v2))
        .route(
            "/api/v1/admin/corpus/documents/{id}/delete",
            post(admin::delete_corpus_document),
        )
        .route("/api/v1/admin/users", get(admin::list_users))
        .route("/api/v1/admin/users/{id}/role", post(admin::set_role))
        .route("/api/v1/admin/users/{id}", delete(admin::delete_user))
        .route(
            "/api/v1/admin/users/{id}/data",
            get(admin::user_data_summary).delete(admin::delete_user_data),
        )
        .route("/api/v1/admin/billing/overview", get(billing::admin_overview))
        .route("/api/v1/admin/billing/settings", get(billing::admin_get_settings).put(billing::admin_update_settings))
        .route("/api/v1/admin/insights", get(insights::admin_insights))
        .route("/api/v1/admin/insights/users/{id}/activity", get(insights::admin_user_activity))
        // Golden ruleset: evaluation questions + runs.
        .route("/api/v1/admin/golden/rules", get(golden::list_rules).post(golden::add_rule))
        .route("/api/v1/admin/golden/rules/from-activity", post(golden::from_activity))
        .route("/api/v1/admin/golden/rules/{id}", delete(golden::delete_rule).put(golden::update_rule))
        .route("/api/v1/admin/golden/run", post(golden::run_rules))
        .route("/api/v1/admin/golden/stages", post(golden::run_stages))
        // Verified annotations: curated answers served verbatim.
        .route("/api/v1/admin/annotations", get(annotations::list_annotations).post(annotations::create_annotation))
        .route("/api/v1/admin/annotations/from-activity", post(annotations::from_activity))
        .route("/api/v1/admin/annotations/{id}", delete(annotations::delete_annotation))
        .route("/api/v1/admin/annotations/{id}/toggle", post(annotations::toggle_annotation))
        .merge(big_uploads)
        .merge(chunked_uploads)
        .merge(phasec_apply)
        .merge(translate_upload)
        .with_state(state.clone())
        .fallback(crate::frontend::fallback)
        .layer(axum::middleware::from_fn_with_state(state, standby_gate))
}

/// Standby mutation gate (I3): while this process is standby
/// (blue-green warm-up, or promotion reload in flight) every
/// mutation answers a plain 503 — its in-memory state is stale
/// by definition and must not write. Reads serve normally.
/// GET callbacks (OIDC / connector OAuth) mutate too, so they
/// are gated despite being GETs.
async fn standby_gate(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let read_only = matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) && !req.uri().path().ends_with("/callback");
    if state.is_standby() && !read_only {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "server is in standby (deploy in progress); retry in a few seconds"
            })),
        )
            .into_response();
    }
    next.run(req).await
}

/// Liveness + corpus-durability surface. `documents_total` counts the
/// registered documents; `documents_hollow` counts registered documents
/// the vector store holds no chunks for (Piece 20) — the health watch
/// alerts on hollowness but never restarts for it, since a restart
/// cannot heal it.
/// /health counts cache (audit finding 12): the hollow check is a
/// GROUP BY over ~10M chunks in SereneDB; it must not run per
/// request. Cached 15s; `?fresh=1` bypasses.
const HEALTH_TTL: std::time::Duration = std::time::Duration::from_secs(15);

fn health_cache() -> &'static std::sync::Mutex<Option<(std::time::Instant, serde_json::Value)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, serde_json::Value)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

#[derive(serde::Deserialize)]
struct HealthQuery {
    fresh: Option<String>,
}

async fn health(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<HealthQuery>,
) -> Json<serde_json::Value> {
    if q.fresh.as_deref() != Some("1") {
        if let Ok(cache) = health_cache().lock() {
            if let Some((at, value)) = &*cache {
                if at.elapsed() < HEALTH_TTL {
                    return Json(value.clone());
                }
            }
        }
    }
    let documents = state.rag.doc_chunk_counts();
    let hollow = crate::durability::hollow_documents_checked(state.store.as_ref(), &documents).await;
    let (status, documents_hollow, vector_error) = match (&hollow, &state.vector_degraded) {
        (Ok(h), None) => ("ok", h.len(), None),
        (Ok(h), Some(d)) => ("degraded", h.len(), Some(d.clone())),
        (Err(e), _) => ("degraded", documents.len(), Some(e.clone())),
    };
    let value = serde_json::json!({
        "status": status,
        "documents_total": documents.len(),
        "documents_hollow": documents_hollow,
        "vector_store_error": vector_error,
        "standby": state.is_standby(),
        // Writer lane counters: bulk drops/coalescing and critical
        // failures must be visible, never only in logs.
        "db": state.db_writer.as_ref().map(|h| h.health_json()),
        "billing": {
            "webhook_unknown_payment_success": state.billing.unknown_webhook_successes(),
        },
    });
    if let Ok(mut cache) = health_cache().lock() {
        *cache = Some((std::time::Instant::now(), value.clone()));
    }
    Json(value)
}

#[cfg(test)]
mod standby_tests {
    use super::*;

    async fn spawn(state: AppState) -> String {
        let app = router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap()
        });
        format!("http://{addr}")
    }

    /// I3: while standby (warming up / reloading after promotion),
    /// mutations answer a plain 503; reads still serve. Once
    /// promoted+reloaded, mutations flow again.
    #[tokio::test]
    async fn standby_blocks_mutations_with_plain_503_until_promoted() {
        let (state, _token) = crate::state::test_support::test_state(false);
        state.set_standby(true);
        let base = spawn(state.clone()).await;
        let client = reqwest::Client::new();

        let resp = client
            .post(format!("{base}/api/v1/auth/login"))
            .json(&serde_json::json!({"email": "a@test.io", "password": "whatever-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = resp.json().await.unwrap();
        let msg = body["error"].as_str().unwrap_or("");
        assert!(msg.contains("standby"), "plain standby reason: {msg}");

        // Reads serve while standby; health says so.
        let resp = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["standby"], true);

        // Promoted + reloaded: mutations reach the handler again.
        state.set_standby(false);
        let resp = client
            .post(format!("{base}/api/v1/auth/login"))
            .json(&serde_json::json!({"email": "a@test.io", "password": "whatever-123"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
}
