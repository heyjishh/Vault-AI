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
    /// Set when the configured vector store (SereneDB/HNSW/S3
    /// Vectors) failed at boot and an EMPTY in-memory index is
    /// serving instead (audit finding 13). /health reports
    /// degraded and Ask/research answer 503 rather than empty
    /// success. None = configured store healthy (or memory chosen).
    pub vector_degraded: Option<String>,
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
        vector_degraded: None,
    };
    (state, tokens.access_token)
}
}
