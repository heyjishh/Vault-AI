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
}

impl FromRef<AppState> for Arc<AuthService> {
    fn from_ref(state: &AppState) -> Arc<AuthService> {
        state.auth.clone()
    }
}
