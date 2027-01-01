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
pub mod cases;
pub mod court_cases;
pub mod court_registry;
pub mod order_proposal;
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
    // G1/G2 operator ingest: a JSONL shard / cause-list text
    // exceeds axum's 2 MB Json default; admin-only, 64 MB cap
    // matching the fetch path.
    let court_ingest = Router::new()
        .route("/api/v1/court-cases/open-data/ingest", post(court_cases::open_data_ingest))
        .route("/api/v1/court-cases/cause-list/ingest", post(court_cases::cause_list_ingest))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024));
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
        // Case management (Phase 1): parties, hearings, tasks under a
        // Workspace; practice list + calendar across cases. Every
        // handler runs the Space case gate (legacy matter = 403).
        .route("/api/v1/matters/{id}/parties", get(cases::list_parties).post(cases::create_party))
        .route("/api/v1/parties/{id}", patch(cases::update_party).delete(cases::delete_party))
        .route("/api/v1/matters/{id}/hearings", get(cases::list_hearings).post(cases::create_hearing))
        // Phase 4: propose outcome/next date from an uploaded order.
        // Writes nothing — human confirms via hearing create.
        .route(
            "/api/v1/matters/{id}/hearings/propose-from-order",
            post(cases::propose_hearing_from_order),
        )
        .route("/api/v1/hearings/{id}", patch(cases::update_hearing).delete(cases::delete_hearing))
        .route("/api/v1/matters/{id}/tasks", get(cases::list_tasks).post(cases::create_task))
        .route("/api/v1/tasks/{id}", patch(cases::update_task).delete(cases::delete_task))
        // Fee entries (Phase 3): owner or editor with explicit fee
        // grant only — viewer/ungranted editor denied read+write.
        .route("/api/v1/matters/{id}/fees", get(cases::list_fees).post(cases::create_fee))
        .route("/api/v1/fees/{id}", patch(cases::update_fee).delete(cases::delete_fee))
        // Invoices + payments (Phase 3 Task 13): same fee gate;
        // totals derived from linked fee entries + tax_bps.
        .route(
            "/api/v1/matters/{id}/invoices",
            get(cases::list_invoices).post(cases::create_invoice),
        )
        .route(
            "/api/v1/invoices/{id}",
            get(cases::get_invoice).patch(cases::update_invoice).delete(cases::delete_invoice),
        )
        .route(
            "/api/v1/invoices/{id}/payments",
            get(cases::list_payments).post(cases::create_payment),
        )
        .route("/api/v1/payments/{id}", delete(cases::delete_payment))
        // Invoice PDF/CSV export (Phase 3 Task 14): fee-gated,
        // rendered through the existing text_to_pdf exports path.
        .route("/api/v1/invoices/{id}/export", get(cases::export_invoice))
        .route("/api/v1/cases/outstanding", get(cases::outstanding))
        .route("/api/v1/cases", get(cases::list_cases))
        .route("/api/v1/cases/calendar", get(cases::calendar))
        .route("/api/v1/cases/reminders", get(cases::reminders))
        .route("/api/v1/cases/workload", get(cases::workload))
        // Phase 4: CNR manual status import (no external call)
        // and practice reports (own Spaces, fee-gated money).
        .route("/api/v1/matters/{id}/cnr-status", post(cases::import_cnr_status))
        .route("/api/v1/cases/reports", get(cases::reports))
        // Court registry (Phase A): dropdown cascade + CNR detect.
        // Auth required, read-only embedded config.
        .route("/api/v1/court-registry/families", get(court_registry::families))
        .route("/api/v1/court-registry/courts", get(court_registry::courts))
        .route("/api/v1/court-registry/courts/{code}/benches", get(court_registry::benches))
        .route("/api/v1/court-registry/case-types", get(court_registry::case_types))
        .route("/api/v1/court-registry/detect", get(court_registry::detect))
        // Court cases (Phase B): corpus-grouped search/detail +
        // backfill dry-run counts. Auth; linked matters Space-gated.
        .route("/api/v1/court-cases/search", get(court_cases::search))
        // G5: coverage dashboard counts (our records only).
        .route("/api/v1/court-cases/coverage", get(court_cases::coverage))
        .route("/api/v1/court-cases/backfill/dry-run", get(court_cases::backfill_dry_run))
        // G1/G2 ingest routes live in court_ingest (64 MB body).
        .route("/api/v1/court-cases/cause-list/adapters", get(court_cases::cause_list_adapters))
        // Phase C: DB-first lookup + public delta, manual import,
        // matter linking (Space editor/owner, no admin bypass).
        .route("/api/v1/court-cases/lookup", post(court_cases::lookup))
        .route(
            "/api/v1/court-cases/{canonical_key}/import",
            post(court_cases::import_manual),
        )
        .route("/api/v1/court-cases/{canonical_key}", get(court_cases::detail))
        // G4: duplicate-check prefill + add-to-workspace receipt
        // (Space editor, no admin bypass; hearing = proposal).
        .route(
            "/api/v1/court-cases/{canonical_key}/workspace-check",
            post(court_cases::workspace_check),
        )
        .route(
            "/api/v1/court-cases/{canonical_key}/add-to-workspace",
            post(court_cases::add_to_workspace),
        )
        // Phase E: summary/headnote, cached by latest-order hash.
        .route(
            "/api/v1/court-cases/{canonical_key}/summary",
            get(court_cases::get_summary).post(court_cases::generate_summary),
        )
        // G5: consolidated whole-case analysis, cited, cached by
        // latest-order hash + order count.
        .route(
            "/api/v1/court-cases/{canonical_key}/analysis",
            get(court_cases::get_analysis).post(court_cases::generate_analysis),
        )
        .route(
            "/api/v1/matters/{id}/court-case-link",
            get(court_cases::matter_links)
                .post(court_cases::link_matter)
                .delete(court_cases::unlink_matter),
        )
        // Phase D: daily sync + alerts + hearing proposals.
        .route("/api/v1/court-cases/sync/run", post(court_cases::sync_run))
        .route("/api/v1/court-cases/alerts", get(court_cases::alerts))
        .route(
            "/api/v1/court-cases/{canonical_key}/refresh",
            post(court_cases::refresh),
        )
        .route(
            "/api/v1/court-cases/{canonical_key}/proposals",
            get(court_cases::proposals),
        )
        .route(
            "/api/v1/court-cases/proposals/{id}/confirm",
            post(court_cases::confirm_proposal),
        )
        .route(
            "/api/v1/court-cases/proposals/{id}/discard",
            post(court_cases::discard_proposal),
        )
        // Clients (Phase 2): Space-scoped; viewer reads, editor
        // writes, owner deletes. Matter linking via matter PATCH.
        .route("/api/v1/clients", get(cases::list_clients).post(cases::create_client))
        .route(
            "/api/v1/clients/{id}",
            get(cases::get_client).patch(cases::update_client).delete(cases::delete_client),
        )
        // Space audit (client/membership changes): members only.
        .route("/api/v1/spaces/{id}/activity", get(cases::space_activity))
        // Spaces: multi-tenant containers above Briefs.
        .route("/api/v1/spaces", get(spaces::list_spaces).post(spaces::create_space))
        .route(
            "/api/v1/spaces/{id}",
            get(spaces::get_space).patch(spaces::update_space).delete(spaces::delete_space),
        )
        .route("/api/v1/spaces/{id}/members", post(spaces::add_member))
        .route("/api/v1/spaces/{id}/members/{user_id}", delete(spaces::remove_member))
        .route(
            "/api/v1/spaces/{id}/members/{user_id}/fee-access",
            patch(spaces::set_member_fee_access),
        )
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
        .merge(court_ingest)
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
/// request. Cached 15s, recompute single-flight (I5); `?fresh=1`
/// bypasses the cache and requires an admin token, since an
/// unauthenticated fresh recompute is a free GROUP BY per request.
/// Status: 503 when degraded (store down / empty fallback) so
/// monitors see it — except while standby, where warm-up health
/// must pass for the deploy flip; merely hollow stays 200.
/// Unauthenticated callers get a plain reason; the internal
/// detail rides only on admin fresh responses (and logs).
const HEALTH_TTL: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(serde::Deserialize)]
struct HealthQuery {
    fresh: Option<String>,
}

async fn health(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<HealthQuery>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let fresh = q.fresh.as_deref() == Some("1");
    let mut admin = false;
    if fresh {
        let token = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        match token.and_then(|t| state.auth.authenticate(t).ok()) {
            Some(user) if user.role == legal_rag_auth::ROLE_ADMIN => admin = true,
            Some(_) => {
                return (
                    axum::http::StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": "admin role required" })),
                )
                    .into_response();
            }
            None => {
                return (
                    axum::http::StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({ "error": "admin authentication required" })),
                )
                    .into_response();
            }
        }
    }
    let counts = health_counts(&state, fresh).await;
    let degraded = state.degraded_reason();
    let is_degraded = counts.store_error.is_some() || degraded.is_some();
    let detail = counts.store_error.clone().or_else(|| degraded.clone());
    let value = serde_json::json!({
        "status": if is_degraded { "degraded" } else { "ok" },
        "documents_total": counts.documents_total,
        "documents_hollow": counts.documents_hollow,
        "vector_store_error": if admin {
            detail
        } else if is_degraded {
            Some("corpus index unavailable".to_string())
        } else {
            None
        },
        "standby": state.is_standby(),
        // Writer lane counters: bulk drops/coalescing and critical
        // failures must be visible, never only in logs.
        "db": state.db_writer.as_ref().map(|h| h.health_json()),
        "billing": {
            "webhook_unknown_payment_success": state.billing.unknown_webhook_successes(),
        },
    });
    let status = if is_degraded && !state.is_standby() {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    } else {
        axum::http::StatusCode::OK
    };
    (status, Json(value)).into_response()
}

/// Cached counts with single-flight recompute: concurrent
/// cache misses (or concurrent admin fresh requests) share one
/// hollow check instead of stampeding the store.
async fn health_counts(state: &AppState, fresh: bool) -> crate::state::HealthCounts {
    let started = std::time::Instant::now();
    if !fresh {
        if let Ok(cache) = state.health_cache.counts.lock() {
            if let Some((at, counts)) = &*cache {
                if at.elapsed() < HEALTH_TTL {
                    return counts.clone();
                }
            }
        }
    }
    let _guard = state.health_cache.recompute.lock().await;
    // Another request recomputed while we waited: share it.
    if let Ok(cache) = state.health_cache.counts.lock() {
        if let Some((at, counts)) = &*cache {
            if *at >= started || (!fresh && at.elapsed() < HEALTH_TTL) {
                return counts.clone();
            }
        }
    }
    let documents = state.rag.doc_chunk_counts();
    let hollow =
        crate::durability::hollow_documents_checked(state.store.as_ref(), &documents).await;
    let counts = match hollow {
        Ok(h) => {
            // Runtime recovery: a store that died after boot and
            // answers again clears its runtime degraded flag.
            // Boot-fallback degraded clears only via snapshot
            // heal in main, never by an empty-registry health.
            if state
                .degraded_reason()
                .is_some_and(|r| r.starts_with("vector store read failed"))
            {
                state.clear_degraded();
                tracing::info!("vector store recovered; degraded cleared");
            }
            crate::state::HealthCounts {
                documents_total: documents.len(),
                documents_hollow: h.len(),
                store_error: None,
            }
        }
        Err(e) => {
            // Runtime death (I4): gate retrieval until it recovers.
            tracing::error!(error = %e, "vector store read failed in health check; marking degraded");
            state.set_degraded(format!("vector store read failed: {e}"));
            crate::state::HealthCounts {
                documents_total: documents.len(),
                documents_hollow: documents.len(),
                store_error: Some(e),
            }
        }
    };
    if let Ok(mut cache) = state.health_cache.counts.lock() {
        *cache = Some((std::time::Instant::now(), counts.clone()));
    }
    counts
}

#[cfg(test)]
pub(crate) async fn spawn_test_server(state: AppState) -> String {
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

#[cfg(test)]
mod standby_tests {
    use super::*;

    /// I3: while standby (warming up / reloading after promotion),
    /// mutations answer a plain 503; reads still serve. Once
    /// promoted+reloaded, mutations flow again.
    #[tokio::test]
    async fn standby_blocks_mutations_with_plain_503_until_promoted() {
        let (state, _token) = crate::state::test_support::test_state(false);
        state.set_standby(true);
        let base = spawn_test_server(state.clone()).await;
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

#[cfg(test)]
mod degraded_tests {
    use super::*;

    /// I4: a degraded vector store gates EVERY retrieval surface
    /// with a plain 503 (no internal detail), not just Ask. The
    /// only exception is an actual private-only scope (Interact
    /// source=private, Draft corpus-off) — Ask private=true still
    /// searches the corpus, so it is gated too.
    #[tokio::test]
    async fn degraded_store_gates_all_retrieval_surfaces() {
        let (state, token) = crate::state::test_support::test_state(false);
        state.set_degraded("SereneDB unavailable at boot: connection refused to 10.0.0.9:7890");
        let base = spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let post = |path: &'static str, body: serde_json::Value| {
            let client = client.clone();
            let base = base.clone();
            let token = token.clone();
            async move {
                client
                    .post(format!("{base}{path}"))
                    .bearer_auth(token)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
            }
        };
        let gated: Vec<(&str, serde_json::Value)> = vec![
            ("/api/v1/knowledge/query", serde_json::json!({"query": "q"})),
            ("/api/v1/knowledge/query", serde_json::json!({"query": "q", "private": true})),
            ("/api/v1/knowledge/query/stream", serde_json::json!({"query": "q"})),
            ("/api/v1/knowledge/research", serde_json::json!({"query": "q"})),
            ("/api/v1/knowledge/workflows/run", serde_json::json!({"workflow_id": "x", "input": "q"})),
            ("/api/v1/knowledge/agents/autonomous", serde_json::json!({"goal": "q"})),
            ("/api/v1/knowledge/agents/autonomous/plan", serde_json::json!({"goal": "q"})),
            ("/api/v1/knowledge/agents/tools/plan", serde_json::json!({"goal": "q"})),
            ("/api/v1/knowledge/agents/tools/run", serde_json::json!({"goal": "q"})),
            ("/api/v1/agent/chat", serde_json::json!({"message": "q"})),
            ("/api/v1/agent/chat/stream", serde_json::json!({"message": "q"})),
            ("/api/v1/knowledge/interact", serde_json::json!({"action": "chat", "question": "q", "document_id": "d1"})),
            ("/api/v1/knowledge/interact", serde_json::json!({"action": "chat", "question": "q", "document_id": "d1", "source": "both"})),
            ("/api/v1/knowledge/draft", serde_json::json!({"kind": "custom", "instructions": "draft it"})),
            ("/api/v1/knowledge/draft", serde_json::json!({"kind": "custom", "instructions": "draft it", "private": true})),
            ("/mcp", serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "vault_search", "arguments": {"query": "q"}}})),
        ];
        for (path, body) in gated {
            let resp = post(path, body).await;
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                "{path} must 503 while degraded"
            );
            let text = resp.text().await.unwrap();
            assert!(!text.contains("10.0.0.9"), "{path} leaks internal detail: {text}");
            assert!(!text.contains("SereneDB"), "{path} leaks internal detail: {text}");
        }
        // MCP initialize/list are not retrieval: still serve.
        let resp = post("/mcp", serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        // Actual private-only scope: Interact source=private reads
        // only the confidential vault (locked here -> 400, not 503).
        let resp = post(
            "/api/v1/knowledge/interact",
            serde_json::json!({"action": "chat", "question": "q", "source": "private"}),
        )
        .await;
        assert_ne!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE, "private-only interact must not be gated");
        // Draft with corpus off is template+private only: serves.
        let resp = post(
            "/api/v1/knowledge/draft",
            serde_json::json!({"kind": "custom", "instructions": "draft it", "use_corpus": false}),
        )
        .await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "corpus-off draft must not be gated");
    }

    /// B2-4: document_chunks and the export text-render download
    /// read chunk text from the store — while degraded they must
    /// 503 plain, not serve an empty chunk list / blank document.
    /// An `original` export serves retained bytes, not the store,
    /// so it is not gated (404 here: nothing retained).
    #[tokio::test]
    async fn degraded_store_gates_document_chunks_and_export_render() {
        let (state, token) = crate::state::test_support::test_state(false);
        let mut docs = std::collections::HashMap::new();
        docs.insert(
            "doc-1".to_string(),
            legal_rag_rag::DocumentInfo {
                id: "doc-1".to_string(),
                title: "Note".to_string(),
                source_uri: "note.pdf".to_string(),
                chars: 10,
                chunks: 1,
                chunk_ids: vec!["c1".to_string()],
                ingested_at: chrono::Utc::now(),
                meta: Default::default(),
                uploaded_by: None,
            },
        );
        state.rag.restore_documents(docs, std::collections::HashMap::new());
        let pdf = state.exports.record("admin@phasec.test", "doc-1", "Note", "pdf", "Note.pdf");
        let original = state.exports.record("admin@phasec.test", "doc-1", "Note", "original", "note.pdf");
        state.set_degraded("SereneDB unavailable at boot: refused 10.0.0.9");
        let base = spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        for path in [
            "/api/v1/vault/documents/doc-1/chunks".to_string(),
            format!("/api/v1/agent/exports/{}/download", pdf.id),
        ] {
            let resp = client.get(format!("{base}{path}")).bearer_auth(&token).send().await.unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE, "{path} must 503 while degraded");
            let text = resp.text().await.unwrap();
            assert!(!text.contains("10.0.0.9") && !text.contains("SereneDB"), "{path} leaks detail: {text}");
        }
        let resp = client
            .get(format!("{base}/api/v1/agent/exports/{}/download", original.id))
            .bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND, "original export is not store-backed");
        state.clear_degraded();
        let resp = client
            .get(format!("{base}/api/v1/vault/documents/doc-1/chunks"))
            .bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "healed store serves chunks again");
    }

    /// I5: /health is 503 when degraded (plain reason), 200 while
    /// standby (deploy warm-up must pass) and 200 when merely
    /// hollow (alert, never restart). ?fresh=1 needs admin.
    #[tokio::test]
    async fn health_status_codes_and_fresh_auth() {
        let (state, token) = crate::state::test_support::test_state(false);
        let base = spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();

        let resp = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);

        state.set_degraded("SereneDB unavailable at boot: refused 10.0.0.9");
        let resp = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE, "degraded health must 503");
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "degraded");
        assert!(
            !body.to_string().contains("10.0.0.9"),
            "unauthenticated health must not leak detail: {body}"
        );

        // Standby + degraded: warm-up health still passes.
        state.set_standby(true);
        let resp = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "standby health must pass");
        state.set_standby(false);

        // ?fresh=1 without admin auth is refused; with admin it
        // recomputes (and still reports degraded 503 + detail).
        let resp = client.get(format!("{base}/health?fresh=1")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
        let resp = client
            .get(format!("{base}/health?fresh=1"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(
            body.to_string().contains("10.0.0.9"),
            "admin fresh health carries the detail: {body}"
        );

        // Healed: degraded cleared, health 200 again.
        state.clear_degraded();
        let resp = client.get(format!("{base}/health?fresh=1")).bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }

    /// I5: concurrent health requests share ONE recompute
    /// (single-flight) instead of stampeding the store with
    /// GROUP BY scans on every cache miss.
    #[tokio::test]
    async fn health_recompute_is_single_flight() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingStore {
            inner: legal_rag_rag::InMemoryVectorStore,
            calls: std::sync::Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl legal_rag_rag::VectorStore for CountingStore {
            async fn upsert(&self, r: Vec<legal_rag_rag::ChunkRecord>) -> legal_rag_common::Result<()> { self.inner.upsert(r).await }
            async fn search(&self, q: &[f32], k: usize) -> legal_rag_common::Result<Vec<legal_rag_rag::ScoredChunk>> { self.inner.search(q, k).await }
            async fn get_by_ids(&self, ids: &[String]) -> legal_rag_common::Result<Vec<legal_rag_rag::ChunkRecord>> { self.inner.get_by_ids(ids).await }
            async fn len(&self) -> usize { self.inner.len().await }
            async fn remove_doc(&self, id: &str) -> legal_rag_common::Result<usize> { self.inner.remove_doc(id).await }
            async fn chunks_of_doc(&self, id: &str) -> legal_rag_common::Result<Vec<legal_rag_rag::ChunkRecord>> { self.inner.chunks_of_doc(id).await }
            async fn chunk_ids(&self) -> legal_rag_common::Result<Vec<String>> { self.inner.chunk_ids().await }
            async fn all_chunks(&self) -> legal_rag_common::Result<Vec<legal_rag_rag::ChunkRecord>> { self.inner.all_chunks().await }
            async fn chunk_counts_by_doc(&self) -> legal_rag_common::Result<std::collections::HashMap<String, usize>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                self.inner.chunk_counts_by_doc().await
            }
        }
        let (mut state, _token) = crate::state::test_support::test_state(false);
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        state.store = std::sync::Arc::new(CountingStore {
            inner: legal_rag_rag::InMemoryVectorStore::new(),
            calls: calls.clone(),
        });
        let base = spawn_test_server(state).await;
        let client = reqwest::Client::new();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let client = client.clone();
            let url = format!("{base}/health");
            handles.push(tokio::spawn(async move { client.get(url).send().await.unwrap().status() }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap(), reqwest::StatusCode::OK);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one recompute for 8 concurrent health checks");
    }

    /// I5: merely hollow (registered doc, no chunks, store alive)
    /// is 200 with the count — alerting, not a restart signal.
    #[tokio::test]
    async fn health_hollow_only_is_200() {
        let (state, _token) = crate::state::test_support::test_state(false);
        let mut docs = std::collections::HashMap::new();
        docs.insert(
            "doc-1".to_string(),
            legal_rag_rag::DocumentInfo {
                id: "doc-1".to_string(),
                title: "Hollow".to_string(),
                source_uri: "doc-1.pdf".to_string(),
                chars: 10,
                chunks: 1,
                chunk_ids: vec!["c1".to_string()],
                ingested_at: chrono::Utc::now(),
                meta: Default::default(),
                uploaded_by: None,
            },
        );
        state.rag.restore_documents(docs, std::collections::HashMap::new());
        let base = spawn_test_server(state.clone()).await;
        let resp = reqwest::Client::new()
            .get(format!("{base}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["documents_hollow"], 1);
        assert_eq!(body["status"], "ok");
    }
}
