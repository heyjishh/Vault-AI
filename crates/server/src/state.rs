//! Shared application state.

use std::sync::Arc;

use axum::extract::FromRef;
use legal_rag_auth::{AuthService, OidcClient};
use legal_rag_common::Config;
use legal_rag_ingest::IngestService;
use legal_rag_rag::{Embeddings, GraphStore, LlmClient, QueryService, RagAnything, SemanticCache, VectorStore, WebSearch, WorkflowEngine};

/// Everything handlers need, built once at startup.
#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub auth: Arc<AuthService>,
    pub ingest: IngestService,
    pub rag: Arc<RagAnything>,
    pub query: Arc<QueryService>,
    pub oidc: Option<OidcClient>,
    pub embeddings: Arc<dyn Embeddings>,
    pub store: Arc<dyn VectorStore>,
    pub graph: Arc<dyn GraphStore>,
    pub llm: Arc<dyn LlmClient>,
    /// The same provider client WITHOUT the `CachedLlm` decorator.
    /// Confidential generation (Interact Private/Both modes, Piece 16)
    /// goes through this handle — or the dedicated `private_llm` when
    /// configured — so a completion whose prompt or text contains
    /// private-vault material is never written to, or served from,
    /// the shared completion cache.
    pub llm_uncached: Arc<dyn LlmClient>,
    pub web: Arc<dyn WebSearch>,
    pub llm_cache: Option<Arc<SemanticCache>>,
    pub emb_cache: Option<Arc<SemanticCache>>,
    pub workflows: Arc<WorkflowEngine>,
    pub agent: Arc<legal_rag_rag::AutonomousAgent>,
    pub orchestrator: Arc<legal_rag_rag::SubAgentOrchestrator>,
    /// Piece 84 tool-use agent (tool-calling loop over the registry).
    pub tool_agent: Arc<legal_rag_rag::ToolAgent>,
    pub billing: Arc<crate::billing::BillingStore>,
    pub activity: Arc<crate::activity::ActivityStore>,
    pub golden: Arc<crate::golden::GoldenStore>,
    pub feedback: Arc<crate::feedback::FeedbackStore>,
    pub prompts: Arc<crate::prompts::PromptStore>,
    pub templates: Arc<crate::templates::TemplateStore>,
    pub alerts: Arc<crate::alerts::AlertStore>,
    pub runs: Arc<crate::runs::RunStore>,
    /// Piece 85: document edit proposals + version lineage.
    pub edits: Arc<crate::edits::EditStore>,
    /// Piece 86: Agent Chat threads (one-box agent conversations).
    pub agent_chats: Arc<crate::agent_chat::ChatStore>,
    /// Piece 94: agent document exports (records only; the bytes
    /// are rendered at download time).
    pub exports: Arc<crate::exports::ExportStore>,
    pub connectors: Arc<crate::connectors::ConnectorStore>,
    pub annotations: Arc<crate::annotations::AnnotationStore>,
    pub matters: Arc<crate::matters::MatterStore>,
    /// Case records (parties, hearings, tasks) for matters.
    pub cases: Arc<crate::cases::CaseStore>,
    /// Corpus-grouped court cases (Phase B), in-memory/JSON-mode.
    pub court_cases: Arc<crate::court_cases::CourtCaseStore>,
    pub spaces: Arc<crate::spaces::SpaceStore>,
    pub private_vault: Arc<crate::private_vault::PrivateVault>,
    /// Embeddings provider for confidential-vault traffic only — the
    /// dedicated local endpoint when `LEGAL_RAG_PRIVATE_EMBEDDING_URL`
    /// is set, otherwise the main provider.
    pub private_embeddings: Arc<dyn Embeddings>,
    /// LLM override for private answer generation, when
    /// `LEGAL_RAG_PRIVATE_LLM_URL` is set.
    pub private_llm: Option<Arc<dyn LlmClient>>,
    pub settings: Arc<crate::settings::SettingsStore>,
    /// Hot-swappable LLM handle (admin model changes); None in mock mode.
    pub dyn_llm: Option<Arc<legal_rag_rag::DynamicLlm>>,
    /// The deployment's configured LLM model (revert target).
    pub default_llm_model: String,
    /// The embedding model this boot actually applied.
    pub boot_embedding_model: String,
    /// Phase C apply endpoint gate, read once at boot from
    /// `LEGAL_RAG_PHASEC_APPLY` ("1" enables). Off (the default)
    /// keeps prod behavior unchanged: the route answers 404
    /// before any auth or body handling.
    pub phasec_apply_enabled: bool,
    /// PDF translation jobs (Translate feature).
    pub translate: Arc<crate::translate::TranslateStore>,
    /// System-DB writer handle for /health lane counters.
    /// `None` in tests / JSON mode.
    pub db_writer: Option<crate::db::DbWriterHandle>,
    /// Blue-green standby: true while another process holds the
    /// single-writer lock, and during promotion until state has
    /// been reloaded + the snapshot epoch claimed (C1/I3).
    /// Mutations answer 503 while set; reads serve.
    pub standby: Arc<std::sync::atomic::AtomicBool>,
    /// Set when the configured vector store (SereneDB/HNSW/S3
    /// Vectors) failed at boot and an EMPTY in-memory index is
    /// serving instead (audit finding 13), or when the store
    /// dies at runtime (health recompute sets it). /health
    /// reports degraded and every retrieval surface answers a
    /// plain 503 rather than empty success; the detail here is
    /// for logs/admin health only. Cleared when the fallback is
    /// healed from the chunk snapshot or the store recovers.
    pub vector_degraded: Arc<std::sync::RwLock<Option<String>>>,
    /// /health counts cache + single-flight recompute lock (I5).
    pub health_cache: Arc<HealthCache>,
}

impl AppState {
    pub fn is_standby(&self) -> bool {
        self.standby.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn set_standby(&self, standby: bool) {
        self.standby
            .store(standby, std::sync::atomic::Ordering::SeqCst);
    }

    /// Internal degraded detail (logs/admin only; users get a
    /// plain message from the gate).
    pub fn degraded_reason(&self) -> Option<String> {
        self.vector_degraded.read().unwrap().clone()
    }

    pub fn set_degraded(&self, reason: impl Into<String>) {
        *self.vector_degraded.write().unwrap() = Some(reason.into());
    }

    pub fn clear_degraded(&self) {
        *self.vector_degraded.write().unwrap() = None;
    }
}

/// Cached /health counts. The hollow check is a GROUP BY over
/// the whole chunk store; it recomputes at most once per TTL
/// window and concurrent requests share one recompute (I5).
#[derive(Default)]
pub struct HealthCache {
    pub counts: std::sync::Mutex<Option<(std::time::Instant, HealthCounts)>>,
    pub recompute: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct HealthCounts {
    pub documents_total: usize,
    pub documents_hollow: usize,
    /// Store read failure detail (admin/logs only).
    pub store_error: Option<String>,
}

/// Re-read every JSON-backed store from disk (C1 promotion
/// reload): the old writer's changes during warm-up replace this
/// process's stale in-memory copies before writes are served.
pub fn reload_json_stores(state: &AppState) {
    state.feedback.reload();
    state.templates.reload();
    state.alerts.reload();
    state.exports.reload();
    state.connectors.reload();
    state.private_vault.reload();
    state.court_cases.reload();
}

/// Default-matter adoption + corpus unfiling, run at writer boot
/// and again after promotion reload (never while standby: both
/// write). Idempotent.
pub fn ensure_default_and_backfill(
    rag: &legal_rag_rag::RagAnything,
    matters: &crate::matters::MatterStore,
) -> Result<(), String> {
    let known_docs: Vec<String> = rag
        .list_documents()
        .into_iter()
        .filter(|d| !d.is_corpus())
        .map(|d| d.id)
        .collect();
    let default_matter = matters.ensure_default(&known_docs)?;
    tracing::info!(default_matter = %default_matter, matters = matters.list().len(), "matters ready");
    let mut corpus_unfiled = 0usize;
    let mut corpus_owner_cleared = 0usize;
    for doc in rag.list_documents() {
        if doc.is_corpus() {
            corpus_unfiled += matters.unfile_document_everywhere(&doc.id)?;
            if rag.clear_document_owner(&doc.id) {
                corpus_owner_cleared += 1;
            }
        }
    }
    if corpus_unfiled > 0 || corpus_owner_cleared > 0 {
        tracing::info!(
            corpus_unfiled,
            corpus_owner_cleared,
            "corpus backfill: corpus documents unfiled and owner stamps cleared"
        );
    }
    Ok(())
}

/// Full promotion reload (C1): Postgres state, then JSON stores,
/// then default-matter/corpus backfill. Chunk snapshot restore
/// stays in main (it owns the mem/external store handles). The
/// caller claims the snapshot epoch and clears standby only
/// after this succeeds.
pub async fn reload_state(
    state: &AppState,
    user_store: &legal_rag_auth::InMemoryUserStore,
    graph_store: &legal_rag_rag::InMemoryGraphStore,
) -> Result<(), String> {
    if let Some(db) = &state.db_writer {
        let loaded = crate::db::load_all(db).await?;
        user_store.restore(loaded.users);
        state.settings.restore(loaded.settings);
        graph_store.restore(loaded.entities, loaded.relations);
        state.rag.restore_documents(loaded.documents, loaded.doc_status);
        state.rag.treatments().restore(loaded.citator);
        state.rag.v2_treatments().restore(loaded.citator_v2);
        state.billing.restore(
            loaded.subscriptions,
            loaded.usage,
            loaded.payments,
            loaded.billing_settings,
        );
        state.activity.restore(loaded.activity);
        state.golden.restore(loaded.rules, loaded.last_run);
        state.prompts.restore(loaded.prompts, loaded.stars);
        state.runs.restore(loaded.runs);
        state.edits.restore(loaded.edits);
        state.agent_chats.restore(loaded.threads);
        state.annotations.restore(loaded.annotations);
        state.matters.restore(loaded.matters);
        state.cases.restore(loaded.parties, loaded.hearings, loaded.case_tasks, loaded.clients, loaded.fee_entries, loaded.client_invoices, loaded.client_payments);
        state.spaces.restore(loaded.spaces);
        tracing::info!("promotion reload: Postgres state reloaded");
    }
    reload_json_stores(state);
    if let Err(e) = state.billing.seed_from_env() {
        tracing::error!(error = %e, "billing settings seed not persisted; env seed will retry next boot");
    }
    ensure_default_and_backfill(&state.rag, &state.matters)
}

/// `reload_state` under catch_unwind (B2-3): reload panics by
/// design on corrupt JSON (json_store quarantine + panic) and on
/// poisoned locks. Uncaught, that panic kills the promotion task
/// and strands the process standby forever — mutations 503 with
/// no retry and no writer. As an Err, the promotion loop logs it
/// loud and keeps retrying; standby stays set meanwhile, so no
/// writes ever serve on stale state.
pub async fn reload_state_guarded(
    state: &AppState,
    user_store: &legal_rag_auth::InMemoryUserStore,
    graph_store: &legal_rag_rag::InMemoryGraphStore,
) -> Result<(), String> {
    use futures::FutureExt;
    match std::panic::AssertUnwindSafe(reload_state(state, user_store, graph_store))
        .catch_unwind()
        .await
    {
        Ok(result) => result,
        Err(panic) => {
            let detail = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic payload".to_string());
            Err(format!("promotion reload panicked: {detail}"))
        }
    }
}

impl FromRef<AppState> for Arc<AuthService> {
    fn from_ref(state: &AppState) -> Arc<AuthService> {
        state.auth.clone()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

pub(crate) fn test_config(admin_email: &str) -> legal_rag_common::Config {
    legal_rag_common::Config {
        server_addr: "127.0.0.1:0".to_string(),
        jwt: legal_rag_common::JwtConfig {
            secret: "phasec-test-secret".to_string(),
            access_ttl_secs: 900,
            refresh_ttl_secs: 3600,
        },
        s3: None,
        embedding: legal_rag_common::EmbeddingConfig {
            url: "http://localhost:0/embeddings".to_string(),
            api_key: None,
            model: "mock".to_string(),
            dims: 16,
        },
        llm: legal_rag_common::LlmConfig {
            url: "http://localhost:0/chat".to_string(),
            api_key: None,
            model: "mock".to_string(),
            provider: legal_rag_common::LlmProvider::OpenAi,
            region: None,
            reasoning_effort: None,
        },
        private_embedding: None,
        private_llm: None,
        oidc: None,
        batch: legal_rag_common::BedrockBatchConfig {
            model_id: "mock".to_string(),
            region: "ap-south-1".to_string(),
            role_arn: None,
            input_bucket: String::new(),
            input_prefix: String::new(),
            output_bucket: String::new(),
            output_prefix: String::new(),
            job_name_prefix: "test".to_string(),
            reasoning_effort: "low".to_string(),
        },
        chunk_size: 500,
        chunk_overlap: 50,
        default_top_k: 5,
        admin_emails: vec![admin_email.to_string()],
    }
}

pub(crate) fn test_state(phasec_enabled: bool) -> (AppState, String) {
    let admin_email = "admin@phasec.test";
    let config = test_config(admin_email);
    let user_store = Arc::new(legal_rag_auth::InMemoryUserStore::new());
    let auth = Arc::new(legal_rag_auth::AuthService::new(user_store, &config));
    let (_user, tokens) = auth.register(admin_email, "phasec-test-password").unwrap();
    let embeddings: Arc<dyn legal_rag_rag::Embeddings> =
        Arc::new(legal_rag_rag::MockEmbeddings::new(16));
    let store: Arc<dyn legal_rag_rag::VectorStore> =
        Arc::new(legal_rag_rag::InMemoryVectorStore::new());
    let graph: Arc<dyn legal_rag_rag::GraphStore> =
        Arc::new(legal_rag_rag::InMemoryGraphStore::new());
    let llm: Arc<dyn legal_rag_rag::LlmClient> =
        Arc::new(legal_rag_rag::MockLlm::new("{}"));
    let rag = Arc::new(legal_rag_rag::RagAnything::new(
        legal_rag_rag::RagAnythingConfig::default(),
        embeddings.clone(),
        store.clone(),
        graph.clone(),
        llm.clone(),
        500,
        50,
    ));
    let rag_for_query = rag.clone();
    let query = Arc::new(legal_rag_rag::query_service_for(
        &rag,
        Arc::new(move |id: &str| rag_for_query.doc_title(id)),
        Arc::new(legal_rag_rag::NoopWebSearch),
        None,
    ));
    let tmp = std::env::temp_dir().join(format!(
        "phasec-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let state = AppState {
        config,
        auth,
        ingest: legal_rag_ingest::IngestService::for_tests(500, 50),
        rag: rag.clone(),
        query: query.clone(),
        oidc: None,
        embeddings: embeddings.clone(),
        store,
        graph,
        llm: llm.clone(),
        llm_uncached: llm,
        web: Arc::new(legal_rag_rag::NoopWebSearch),
        llm_cache: None,
        emb_cache: None,
        workflows: Arc::new(legal_rag_rag::WorkflowEngine::new(query.clone())),
        agent: Arc::new(legal_rag_rag::AutonomousAgent::new(query.clone())),
        orchestrator: Arc::new(legal_rag_rag::SubAgentOrchestrator::new(query.clone())),
        tool_agent: Arc::new(legal_rag_rag::ToolAgent::new(
            query,
            rag as Arc<dyn legal_rag_rag::DocCatalog>,
        )),
        billing: Arc::new(crate::billing::BillingStore::new()),
        activity: Arc::new(crate::activity::ActivityStore::new()),
        golden: Arc::new(crate::golden::GoldenStore::new()),
        feedback: Arc::new(crate::feedback::FeedbackStore::load(tmp.join("feedback.json"))),
        prompts: Arc::new(crate::prompts::PromptStore::new()),
        templates: Arc::new(crate::templates::TemplateStore::load(tmp.join("templates.json"))),
        alerts: Arc::new(crate::alerts::AlertStore::load(tmp.join("alerts.json"))),
        runs: Arc::new(crate::runs::RunStore::new()),
        edits: Arc::new(crate::edits::EditStore::new()),
        agent_chats: Arc::new(crate::agent_chat::ChatStore::new()),
        exports: Arc::new(crate::exports::ExportStore::load(tmp.join("exports.json"))),
        connectors: Arc::new(crate::connectors::ConnectorStore::load(tmp.join("connectors.json"))),
        annotations: Arc::new(crate::annotations::AnnotationStore::new()),
        matters: Arc::new(crate::matters::MatterStore::new()),
        cases: Arc::new(crate::cases::CaseStore::new()),
        court_cases: Arc::new(crate::court_cases::CourtCaseStore::new()),
        spaces: Arc::new(crate::spaces::SpaceStore::new()),
        private_vault: Arc::new(crate::private_vault::PrivateVault::load(tmp.join("private_vault.json"))),
        private_embeddings: embeddings,
        private_llm: None,
        settings: Arc::new(crate::settings::SettingsStore::new()),
        translate: crate::translate::TranslateStore::new(),
        dyn_llm: None,
        default_llm_model: "mock".to_string(),
        boot_embedding_model: "mock".to_string(),
        phasec_apply_enabled: phasec_enabled,
        db_writer: None,
        standby: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        vector_degraded: Arc::new(std::sync::RwLock::new(None)),
        health_cache: Arc::new(HealthCache::default()),
    };
    state.cases.attach_audit_sink(state.activity.clone());
    (state, tokens.access_token)
}
}

#[cfg(test)]
mod reload_tests {
    use super::*;

    /// C1: promotion reload — JSON stores must pick up everything
    /// the old writer wrote while this process was standby, so the
    /// promoted process never serves (or overwrites with) stale
    /// in-memory state.
    #[test]
    fn reload_json_stores_picks_up_writer_changes() {
        let dir = std::env::temp_dir().join(format!(
            "reload-json-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut state, _token) = test_support::test_state(false);
        state.feedback = Arc::new(crate::feedback::FeedbackStore::load(dir.join("feedback.json")));
        state.alerts = Arc::new(crate::alerts::AlertStore::load(dir.join("alerts.json")));
        state.exports = Arc::new(crate::exports::ExportStore::load(dir.join("exports.json")));
        state.templates = Arc::new(crate::templates::TemplateStore::load(dir.join("templates.json")));
        state.private_vault = Arc::new(crate::private_vault::PrivateVault::load(dir.join("private_vault.json")));
        state.connectors = Arc::new(crate::connectors::ConnectorStore::load(dir.join("connectors.json")));
        state.court_cases = Arc::new(crate::court_cases::CourtCaseStore::load(dir.join("court_cases.json")));

        // Standby-era state.
        state.feedback.vote("a@test.io", "q1", "ans", "up");
        state.alerts.create("a@test.io", "m1", "query", "watch one");
        state.exports.record("a@test.io", "d1", "Doc", "pdf", "d.pdf");
        state.private_vault.set_password("user-1", "pw-one-123").unwrap();

        // The writer keeps working on the same files.
        let w_feedback = crate::feedback::FeedbackStore::load(dir.join("feedback.json"));
        w_feedback.vote("a@test.io", "q2", "ans", "down");
        let w_alerts = crate::alerts::AlertStore::load(dir.join("alerts.json"));
        w_alerts.create("a@test.io", "m1", "query", "watch two");
        let w_exports = crate::exports::ExportStore::load(dir.join("exports.json"));
        w_exports.record("a@test.io", "d2", "Doc2", "pdf", "d2.pdf");
        let w_templates = crate::templates::TemplateStore::load(dir.join("templates.json"));
        w_templates.create("a@test.io", "Writer template", "body", "custom");
        let w_vault = crate::private_vault::PrivateVault::load(dir.join("private_vault.json"));
        w_vault.set_password("user-2", "pw-two-123").unwrap();
        let w_conn = crate::connectors::ConnectorStore::load(dir.join("connectors.json"));
        w_conn.set_connection(
            "a@test.io",
            "google",
            crate::connectors::StoredConnection {
                access_token: "writer-token".to_string(),
                refresh_token: None,
                account_email: Some("a@test.io".into()),
                expires_at: None,
            },
        );

        // Stale until reload.
        assert_eq!(state.feedback.list().len(), 1);
        assert_eq!(state.alerts.all_watches().len(), 1);
        assert!(!state.private_vault.has_password("user-2"));

        let w_court = crate::court_cases::CourtCaseStore::load(dir.join("court_cases.json"));
        w_court.upsert_shell(crate::court_cases::CourtCase {
            canonical_key: "K1".into(), court_code: "NCLT".into(), ..Default::default()
        });
        assert!(state.court_cases.get("K1").is_none(), "court cases stale until reload");

        reload_json_stores(&state);
        assert!(state.court_cases.get("K1").is_some(), "court cases reloaded");

        assert_eq!(state.feedback.list().len(), 2, "feedback reloaded");
        assert_eq!(state.alerts.all_watches().len(), 2, "alerts reloaded");
        assert_eq!(state.exports.list_for("a@test.io").len(), 2, "exports reloaded");
        assert!(
            state.templates.list_for("a@test.io").iter().any(|v| v.template.title == "Writer template"),
            "templates reloaded"
        );
        assert!(state.private_vault.has_password("user-1"));
        assert!(state.private_vault.has_password("user-2"), "private vault reloaded");
        assert_eq!(
            state.connectors.connection("a@test.io", "google").unwrap().access_token,
            "writer-token",
            "connectors reloaded"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B2-3: promotion reload panics on corrupt JSON by design
    /// (json_store) — the guarded reload must turn that panic into
    /// an Err the retry loop logs and retries, not kill the
    /// promotion task and strand the process standby forever.
    /// After the file is fixed, the retry must succeed (no
    /// poisoned lock left behind).
    #[tokio::test]
    async fn guarded_reload_turns_corrupt_json_panic_into_retryable_err() {
        let dir = std::env::temp_dir().join(format!(
            "reload-guarded-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut state, _token) = test_support::test_state(false);
        state.feedback = Arc::new(crate::feedback::FeedbackStore::load(dir.join("feedback.json")));
        let user_store = legal_rag_auth::InMemoryUserStore::new();
        let graph_store = legal_rag_rag::InMemoryGraphStore::new();

        std::fs::write(dir.join("feedback.json"), "{corrupt").unwrap();
        let err = reload_state_guarded(&state, &user_store, &graph_store)
            .await
            .expect_err("corrupt JSON reload must be an Err, not a dead task");
        assert!(err.contains("panic"), "panic named in the error: {err}");

        std::fs::write(dir.join("feedback.json"), r#"{"votes":[]}"#).unwrap();
        reload_state_guarded(&state, &user_store, &graph_store)
            .await
            .expect("retry after fixing the file must succeed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
