#![recursion_limit = "256"]

//! legal-rag-server: end-to-end legal RAG API.
//!
//! Boot order: config -> auth (local users + optional OIDC) -> vault (S3)
//! -> RAG pipeline (embeddings, vector store, graph, LLM) -> axum server.

use std::env;
use std::sync::Arc;

use legal_rag_auth::{AuthService, InMemoryUserStore, OidcClient};
use legal_rag_common::{Config, LlmProvider};
use legal_rag_ingest::IngestService;
use legal_rag_rag::{
    query_service_for, BedrockLlm, CachedEmbeddings, CachedLlm, Embeddings, GraphStore,
    InMemoryGraphStore, HnswParams, HnswVectorStore, InMemoryVectorStore, LlmClient, MockEmbeddings,
    MockLlm, NoopWebSearch, OpenAiEmbeddings, OpenAiLlm, RagAnything, RagAnythingConfig,
    ReasoningEffort, S3VectorsConfig, S3VectorsStore, SemanticCache, SereneDbVectorStore,
    StealthWebSearch, VectorStore, WebSearch,
};
use legal_rag_server::{durability, routes, AppState};
use tracing::info;

fn use_mocks() -> bool {
    matches!(
        env::var("LEGAL_RAG_USE_MOCK_PROVIDERS").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load .env first so file-based config works.
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let config = Config::from_env().expect("invalid configuration");
    info!("starting legal-rag-server");
    // Single-writer lock (blue-green): a second process sharing
    // this data dir starts standby — JSON writes refused, snapshot
    // saver skipped, mutations 503 — and promotes itself when the
    // writer exits, reloading state before serving writes (the
    // promotion task is spawned once AppState exists, below).
    let writer_lock = std::sync::Arc::new(std::sync::Mutex::new(
        legal_rag_server::writer_lock::WriterLock::acquire(
            &legal_rag_rag::persist::data_dir(),
        ),
    ));
    let standby = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        writer_lock.lock().unwrap().standby,
    ));
    let is_standby = || standby.load(std::sync::atomic::Ordering::SeqCst);
    // Chunked-upload sessions are in-memory: staged parts from a
    // previous process are orphans. Age-gated sweep before
    // serving, so a still-live process's sessions survive. A
    // standby process must not sweep the writer's staged parts.
    if !is_standby() {
        routes::uploads::sweep_orphans();
    }

    // System DB (RDS PostgreSQL): required. Fail fast when
    // DATABASE_URL is unset or the database is unreachable — the
    // server must not boot against a missing system DB. Apply
    // migrations 001-014 (via the migrate-json-to-pg binary,
    // --schema-only) before the first boot against a fresh
    // database, and before a deploy that needs new tables.
    let database_url = legal_rag_server::db::database_url_from_env()
        .map_err(|e| anyhow::anyhow!(e))?;
    let (db_writer, _db_writer_join) = legal_rag_server::db::spawn_writer(&database_url)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let legal_rag_server::db::LoadedState {
        users: pg_users,
        threads: pg_threads,
        runs: pg_runs,
        activity: pg_activity,
        matters: pg_matters,
        parties: pg_parties,
        hearings: pg_hearings,
        case_tasks: pg_case_tasks,
        clients: pg_clients,
        fee_entries: pg_fee_entries,
        client_invoices: pg_client_invoices,
        client_payments: pg_client_payments,
        documents: pg_documents,
        doc_status: pg_doc_status,
        settings: pg_settings,
        prompts: pg_prompts,
        stars: pg_stars,
        spaces: pg_spaces,
        annotations: pg_annotations,
        subscriptions: pg_subscriptions,
        usage: pg_usage,
        payments: pg_payments,
        billing_settings: pg_billing_settings,
        edits: pg_edits,
        rules: pg_rules,
        last_run: pg_last_run,
        entities: pg_entities,
        relations: pg_relations,
        citator: pg_citator,
        citator_v2: pg_citator_v2,
    } = legal_rag_server::db::load_all(&db_writer)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    info!("system DB connected; state loaded from Postgres");
    // Claim this boot's snapshot epoch (migration 003, additive)
    // only AFTER state loaded successfully (C3): a boot that
    // fails to load must not bump the epoch and thereby refuse
    // the still-running process's snapshots. A STANDBY boot never
    // claims it (C1): the epoch is claimed at promotion, after
    // the state reload, so the live writer's snapshots keep
    // landing throughout warm-up.
    if is_standby() {
        info!("standby: snapshot epoch claim deferred until promotion + reload");
    } else {
        let snapshot_epoch = legal_rag_server::db::claim_snapshot_epoch(&db_writer)
            .await
            .map_err(|e| anyhow::anyhow!("snapshot epoch claim failed: {e}"))?;
        info!(snapshot_epoch, "snapshot generation claimed");
        // Court registry seed (Phase A): idempotent upsert into the
        // migration-010 tables on the bulk lane. The API serves the
        // embedded seed regardless, so a dropped write (or 010 not
        // applied yet) only delays the DB copy to the next boot.
        // shortcut: standby promotion does not re-seed; next writer
        // boot does.
        let reg = legal_rag_server::court_registry::registry();
        info!(
            families = reg.families.len(),
            courts = reg.courts.len(),
            benches = reg.benches.len(),
            case_types = reg.case_types.len(),
            "court registry seed upsert queued"
        );
        db_writer.enqueue_bulk(legal_rag_server::court_registry::seed_writes());
    }

    // Auth: local user store + JWT; OIDC (Auth0-compatible) when configured.
    // Keep a concrete handle for persistence snapshots.
    let user_store = Arc::new(InMemoryUserStore::new());
    user_store.restore(pg_users);
    // Users write through to Postgres on every mutation (the auth
    // crate cannot depend on the server's writer, so it emits events).
    {
        let hook_writer = db_writer.clone();
        user_store.set_persist_hook(Arc::new(move |event| {
            let write = match &event {
                legal_rag_auth::UserPersistEvent::Upsert(u) => {
                    legal_rag_server::db_sql::upsert_user(u)
                }
                legal_rag_auth::UserPersistEvent::Delete(id) => {
                    legal_rag_server::db_sql::delete_user(id)
                }
            };
            // Users are critical: acked, error aborts the mutation.
            hook_writer
                .write_critical_sync(write)
                .map_err(legal_rag_common::Error::Storage)
        }));
    }
    let auth = Arc::new(AuthService::new(user_store.clone(), &config));
    let oidc = match &config.oidc {
        Some(oidc_config) => match OidcClient::discover(
            &oidc_config.issuer,
            &oidc_config.client_id,
            oidc_config.client_secret.as_deref(),
            &oidc_config.redirect_uri,
        )
        .await
        {
            Ok(client) => {
                info!(issuer = %oidc_config.issuer, "OIDC discovery succeeded");
                Some(client)
            }
            Err(e) => {
                tracing::warn!(error = %e, "OIDC discovery failed; continuing without OIDC");
                None
            }
        },
        None => {
            info!("OIDC not configured; local auth only");
            None
        }
    };

    // Vault: S3-backed ingestion.
    let ingest = IngestService::new(&config).await?;
    if ingest.s3_configured() {
        info!("S3 vault configured");
    } else {
        info!("S3 not configured; direct upload only");
    }

    // Admin customization settings load before providers: they can
    // override the embedding model (boot-applied) and the LLM model.
    // System state lives in Postgres now; the JSON file is only the
    // migration source.
    let settings = std::sync::Arc::new(legal_rag_server::settings::SettingsStore::new());
    settings.restore(pg_settings);
    settings.attach_db(db_writer.clone());
    let boot_settings = settings.get();
    let boot_embedding_model = boot_settings
        .embedding_model
        .clone()
        .unwrap_or_else(|| config.embedding.model.clone());
    let boot_llm_model = boot_settings
        .llm_model
        .clone()
        .unwrap_or_else(|| config.llm.model.clone());

    // RAG backends: real providers or deterministic mocks.
    let embeddings: Arc<dyn Embeddings> = if use_mocks() {
        info!("using mock embeddings");
        Arc::new(MockEmbeddings::new(config.embedding.dims))
    } else {
        Arc::new(OpenAiEmbeddings::new(
            &config.embedding.url,
            config.embedding.api_key.as_deref(),
            &boot_embedding_model,
            config.embedding.dims,
        ))
    };
    let (llm, dyn_llm): (Arc<dyn LlmClient>, Option<Arc<legal_rag_rag::DynamicLlm>>) =
        if use_mocks() {
            info!("using mock LLM");
            (
                Arc::new(MockLlm::new(
                    "Mock answer: configure LEGAL_RAG_LLM_URL to enable grounded generation. [doc:0]",
                )),
                None,
            )
        } else {
            // Provider switch (LEGAL_RAG_LLM_PROVIDER): Bedrock
            // gpt-oss-120b replaces the Cloudflare Workers AI Llama
            // endpoint as the pipeline LLM; the OpenAI-compatible path
            // is unchanged. Embeddings stay on the local bge-m3
            // sidecar either way.
            let region = config
                .llm
                .region
                .clone()
                .unwrap_or_else(|| "ap-south-1".to_string());
            let reasoning = ReasoningEffort::from_env_str(
                config
                    .llm
                    .reasoning_effort
                    .as_deref()
                    .unwrap_or("medium"),
            );
            let base: Arc<dyn LlmClient> = match config.llm.provider {
                LlmProvider::Bedrock => {
                    info!(region = %region, model = %boot_llm_model, "using Bedrock LLM");
                    Arc::new(
                        BedrockLlm::new(&region, &boot_llm_model)
                            .with_reasoning_effort(reasoning)
                            .with_max_tokens(2000),
                    )
                }
                LlmProvider::OpenAi => Arc::new(
                    OpenAiLlm::new(
                        &config.llm.url,
                        config.llm.api_key.as_deref(),
                        &boot_llm_model,
                    )
                    .with_max_tokens(2000),
                ),
            };
            let dyn_llm = Arc::new(legal_rag_rag::DynamicLlm::new_with_provider(
                base,
                config.llm.provider,
                Some(&config.llm.url),
                config.llm.api_key.as_deref(),
                &region,
                reasoning,
                &boot_llm_model,
            ));
            (dyn_llm.clone() as Arc<dyn LlmClient>, Some(dyn_llm))
        };

    // Undecorated handle on the same client, captured before the
    // cache wrap below: confidential generation (Piece 16) must never
    // flow through CachedLlm.
    let llm_uncached = llm.clone();

    // Semantic cache (application-level KV cache): extraction + embedding
    // results keyed by content hash. Disable with LEGAL_RAG_CACHE_ENABLED=0.
    let cache_enabled = !matches!(
        env::var("LEGAL_RAG_CACHE_ENABLED").as_deref(),
        Ok("0") | Ok("false") | Ok("no")
    );
    let (embeddings, llm, llm_cache, emb_cache): (
        Arc<dyn Embeddings>,
        Arc<dyn LlmClient>,
        Option<Arc<SemanticCache>>,
        Option<Arc<SemanticCache>>,
    ) = if cache_enabled {
        let lc = Arc::new(SemanticCache::new(1024));
        let ec = Arc::new(SemanticCache::new(8192));
        info!("semantic cache enabled (llm=1024, embeddings=8192 entries)");
        (
            Arc::new(CachedEmbeddings::new(embeddings, ec.clone())),
            Arc::new(CachedLlm::new(llm, lc.clone())),
            Some(lc),
            Some(ec),
        )
    } else {
        info!("semantic cache disabled");
        (embeddings, llm, None, None)
    };

    // Web search via the Playwright Chromium + playwright_stealth sidecar.
    // LEGAL_RAG_WEB_SIDECAR overrides the sidecar dir (default tools/web).
    let web: Arc<dyn WebSearch> = {
        let sidecar = env::var("LEGAL_RAG_WEB_SIDECAR").unwrap_or_else(|_| "tools/web".to_string());
        let sidecar_path = std::path::PathBuf::from(&sidecar);
        let enabled = !matches!(
            env::var("LEGAL_RAG_WEB_SEARCH").as_deref(),
            Ok("0") | Ok("false") | Ok("no")
        );
        if enabled && StealthWebSearch::available(&sidecar_path) {
            info!(sidecar = %sidecar, "web search enabled (stealth playwright)");
            Arc::new(StealthWebSearch::new(sidecar_path))
        } else {
            if enabled {
                info!(sidecar = %sidecar, "web sidecar not found; web search disabled");
            }
            Arc::new(NoopWebSearch)
        }
    };
    // Vector store selection (ADR-0020): LEGAL_RAG_VECTOR_STORE picks
    // the engine — `hnsw` (native HNSW, Spice's DuckDB-engine design),
    // `s3vectors` (Spice's external engine: AWS S3 Vectors), `serenedb`,
    // or `memory`. Unset keeps the legacy behavior: SereneDB when
    // SERENEDB_URL is set, else in-memory. Non-memory engines persist
    // themselves; the in-memory index needs disk snapshots, so keep its
    // concrete handle when used.
    let choice = env::var("LEGAL_RAG_VECTOR_STORE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .unwrap_or_else(|| {
            if env::var("SERENEDB_URL").ok().filter(|u| !u.is_empty()).is_some() {
                "serenedb".to_string()
            } else {
                "memory".to_string()
            }
        });
    let mem_store: Option<Arc<InMemoryVectorStore>>;
    let mut vector_degraded: Option<String> = None;
    let store: Arc<dyn VectorStore> = match choice.as_str() {
        "hnsw" => {
            let path = legal_rag_rag::persist::data_dir().join("hnsw-vectors.json");
            match HnswVectorStore::open(Some(path), HnswParams::from_env()) {
                Ok(s) => {
                    info!("using native HNSW vector store");
                    mem_store = None;
                    Arc::new(s)
                }
                Err(e) => {
                    tracing::error!(error = %e, "HNSW store unavailable; DEGRADED: empty in-memory index, Ask will 503");
                    vector_degraded = Some(format!("HNSW store unavailable at boot: {e}"));
                    let m = Arc::new(InMemoryVectorStore::new());
                    mem_store = Some(m.clone());
                    m
                }
            }
        }
        "s3vectors" => {
            let connected = match S3VectorsConfig::from_env() {
                Some(Ok(cfg)) => S3VectorsStore::connect(cfg, config.embedding.dims).await.map(|s| Arc::new(s) as Arc<dyn VectorStore>),
                Some(Err(e)) => Err(e),
                None => Err(legal_rag_common::Error::Other(anyhow::anyhow!(
                    "LEGAL_RAG_S3V_BUCKET not set"
                ))),
            };
            match connected {
                Ok(s) => {
                    mem_store = None;
                    s
                }
                Err(e) => {
                    tracing::error!(error = %e, "S3 Vectors unavailable; DEGRADED: empty in-memory index, Ask will 503");
                    vector_degraded = Some(format!("S3 Vectors unavailable at boot: {e}"));
                    let m = Arc::new(InMemoryVectorStore::new());
                    mem_store = Some(m.clone());
                    m
                }
            }
        }
        "serenedb" => {
            let url = env::var("SERENEDB_URL").unwrap_or_default();
            let table = env::var("SERENEDB_TABLE").unwrap_or_else(|_| "legal_chunks".to_string());
            match SereneDbVectorStore::connect(&url, &table, config.embedding.dims).await {
                Ok(s) => {
                    info!(table = %table, "using SereneDB vector store");
                    mem_store = None;
                    Arc::new(s)
                }
                Err(e) => {
                    tracing::error!(error = %e, "SereneDB unavailable; DEGRADED: empty in-memory index, Ask will 503");
                    vector_degraded = Some(format!("SereneDB unavailable at boot: {e}"));
                    let m = Arc::new(InMemoryVectorStore::new());
                    mem_store = Some(m.clone());
                    m
                }
            }
        }
        "memory" => {
            info!("using in-memory vector index");
            let m = Arc::new(InMemoryVectorStore::new());
            mem_store = Some(m.clone());
            m
        }
        other => {
            // Unknown LEGAL_RAG_VECTOR_STORE (typo): degrade
            // loudly instead of silently serving an empty
            // in-memory index as if memory was chosen.
            tracing::error!(choice = %other, "unknown LEGAL_RAG_VECTOR_STORE; DEGRADED: empty in-memory index, Ask will 503");
            vector_degraded = Some(format!(
                "unknown LEGAL_RAG_VECTOR_STORE '{other}' (expected hnsw|s3vectors|serenedb|memory)"
            ));
            let m = Arc::new(InMemoryVectorStore::new());
            mem_store = Some(m.clone());
            m
        }
    };
    let graph_store = Arc::new(InMemoryGraphStore::new());
    let graph: Arc<dyn GraphStore> = graph_store.clone();

    // RAG-Anything pipeline: parse -> content blocks -> chunk/embed/graph ->
    // modal processors -> LightRAG query modes.
    let rag_config = RagAnythingConfig::from_env();
    let rag = Arc::new(RagAnything::new(
        rag_config,
        embeddings.clone(),
        store.clone(),
        graph.clone(),
        llm.clone(),
        config.chunk_size,
        config.chunk_overlap,
    ));
    // Chunk manifest: record per-chunk progress in Postgres — the
    // done-docs resume record for full-corpus chunking. Best-effort
    // bulk lane, coalesced: pending->processing->done per chunk
    // collapses to the latest status, drained as one multi-row
    // upsert per document (every 2s, at 512 pending, or on delete),
    // so manifest traffic cannot flood the queue ahead of payments.
    let manifest_batcher = Arc::new(std::sync::Mutex::new(
        legal_rag_server::db_sql::ManifestBatcher::new(&boot_embedding_model),
    ));
    let manifest_flush_task;
    {
        let hook_writer = db_writer.clone();
        let batcher = manifest_batcher.clone();
        rag.set_manifest_hook(Arc::new(move |event| {
            // Enqueue under the batcher lock (I7): manifest batches
            // reach the bulk lane in drain order, so an older batch
            // cannot overwrite a newer chunk status.
            let mut b = batcher.lock().unwrap();
            if b.push(event) {
                for write in b.drain() {
                    hook_writer.enqueue_bulk(write);
                }
            }
        }));
        let flush_writer = db_writer.clone();
        let batcher = manifest_batcher.clone();
        manifest_flush_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
            loop {
                interval.tick().await;
                let mut b = batcher.lock().unwrap();
                for write in b.drain() {
                    flush_writer.enqueue_bulk(write);
                }
            }
        });
    }
    // Bedrock Batch ingest driver (gpt-oss is batch-only): when a
    // batch role + S3 are configured, document ingest sends its
    // augment + graph calls as batch jobs; the live LLM stays the
    // query-time provider. Absent config keeps the live path.
    if config.batch.role_arn.is_some() {
        if let Some(s3cfg) = config.s3.as_ref() {
            match legal_rag_ingest::s3::S3Source::connect(&s3cfg.bucket, &s3cfg.region).await {
                Ok(s3) => match legal_rag_rag::BatchClient::new(&config.batch, s3) {
                    Ok(client) => {
                        rag.set_batch_client(client);
                        info!("bedrock batch ingest driver installed");
                    }
                    Err(e) => tracing::warn!(error = %e, "bedrock batch client unavailable; live LLM ingest path"),
                },
                Err(e) => tracing::warn!(error = %e, "bedrock batch S3 connect failed; live LLM ingest path"),
            }
        }
    }
    let rag_for_query = rag.clone();
    // Reranker (precision pass over candidates). Default decision layer is
    // the local cross-encoder service (LEGAL_RAG_RERANKER=local +
    // LEGAL_RAG_RERANK_URL, see tools/rerank/); the LLM listwise reranker
    // stays available as an optional deep judge (LEGAL_RAG_RERANKER=llm).
    // Disable entirely with LEGAL_RAG_RERANK=0.
    let reranker: Option<Arc<dyn legal_rag_rag::Reranker>> = {
        let enabled = !matches!(
            env::var("LEGAL_RAG_RERANK").as_deref(),
            Ok("0") | Ok("false") | Ok("no")
        );
        if !enabled {
            info!("reranker disabled (LEGAL_RAG_RERANK=0)");
            None
        } else if use_mocks() {
            info!("reranker disabled (mock providers)");
            None
        } else {
            match env::var("LEGAL_RAG_RERANKER").as_deref() {
                Ok("llm") => {
                    info!("LLM reranker enabled (deep judge)");
                    Some(Arc::new(legal_rag_rag::LlmReranker::new(llm.clone())))
                }
                _ => match env::var("LEGAL_RAG_RERANK_URL") {
                    Ok(url) if !url.trim().is_empty() => {
                        info!(%url, "local cross-encoder reranker enabled");
                        Some(Arc::new(legal_rag_rag::HttpReranker::new(url)))
                    }
                    _ => {
                        tracing::warn!(
                            "LEGAL_RAG_RERANKER=local but LEGAL_RAG_RERANK_URL is unset; \
                             falling back to the LLM reranker"
                        );
                        Some(Arc::new(legal_rag_rag::LlmReranker::new(llm.clone())))
                    }
                },
            }
        }
    };
    let query = Arc::new(query_service_for(
        &rag,
        Arc::new(move |id: &str| rag_for_query.doc_title(id)),
        web.clone(),
        reranker,
    ));
    // Legal-validity metadata (jurisdiction / in-force / superseded) for
    // citation staleness flags, read live from the document registry.
    let rag_for_meta = rag.clone();
    query.set_doc_meta_source(Arc::new(move |id: &str| rag_for_meta.document_meta(id)));
    // Citator: the query service reads the same treatment store the
    // ingest pipeline writes (new uploads) and backfill populates.
    query.set_treatment_store(rag.treatments());
    query.set_v2_edge_store(rag.v2_treatments());
    // Let the retrieval cache spawn background revalidation tasks.
    query.bind_self(&query);
    // Warm the BM25 index in the background so no user query pays
    // the cold full-corpus build (rebuilds after that are async).
    {
        let query = query.clone();
        tokio::spawn(async move { query.warm_bm25().await });
    }
    // ColBERT late interaction (optional, Tier-2): LEGAL_RAG_COLBERT_URL
    // points at the MaxSim sidecar (tools/colbert). Unset = stage off;
    // sidecar failures degrade to the reranker's order.
    if !use_mocks() {
        if let Ok(url) = env::var("LEGAL_RAG_COLBERT_URL") {
            if !url.trim().is_empty() {
                info!(%url, "ColBERT late-interaction rescoring enabled");
                query.set_late_interactor(Arc::new(
                    legal_rag_rag::HttpLateInteractor::new(url),
                ));
            }
        }
    }
    let workflows = Arc::new(legal_rag_rag::WorkflowEngine::new(query.clone()));
    let agent = Arc::new(legal_rag_rag::AutonomousAgent::new(query.clone()));
    let orchestrator = Arc::new(legal_rag_rag::SubAgentOrchestrator::new(query.clone()));
    // Piece 84: the tool-use agent reads documents through the
    // pipeline itself (the DocCatalog seam), never a second store.
    let tool_agent = Arc::new(legal_rag_rag::ToolAgent::new(
        query.clone(),
        rag.clone() as Arc<dyn legal_rag_rag::DocCatalog>,
    ));

    // ---- Persistence: load snapshots, then save periodically + on shutdown.
    let data_dir = legal_rag_rag::persist::data_dir();
    // Rag-side state restores from Postgres (loaded at boot above);
    // the chunk snapshot still comes from chunks.json — vectors stay
    // out of the system DB (SereneDB / the in-memory fallback own
    // them). The Piece 75 sweep + hollow report run inside
    // restore_snapshots, after the registry is restored.
    {
        let n_entities = pg_entities.len();
        let n_relations = pg_relations.len();
        graph_store.restore(pg_entities, pg_relations);
        let n_docs = pg_documents.len();
        rag.restore_documents(pg_documents, pg_doc_status);
        let n_citator = pg_citator.len();
        rag.treatments().restore(pg_citator);
        let n_v2 = pg_citator_v2.len();
        rag.v2_treatments().restore(pg_citator_v2);
        info!(entities = n_entities, relations = n_relations, documents = n_docs, citator = n_citator, citator_v2 = n_v2, "restored rag state from Postgres");
    }
    let (restored_chunks, hollow_docs, snapshot_error) =
        restore_snapshots(&data_dir, mem_store.as_ref(), &store, &rag, is_standby()).await;
    if mem_store.is_some() {
        if let Some(e) = &snapshot_error {
            // Corrupt chunk snapshot + in-memory index = empty
            // corpus serving. Degrade plainly instead (I4/I8).
            if vector_degraded.is_none() {
                vector_degraded = Some(format!("chunk snapshot unreadable: {e}"));
            }
        } else if vector_degraded.is_some() && restored_chunks > 0 && hollow_docs == 0 {
            // Healed fallback: the snapshot restored the full
            // registered corpus into the in-memory index, so
            // retrieval can serve from it (I4).
            info!(restored_chunks, "chunk snapshot healed the fallback index; degraded cleared");
            vector_degraded = None;
        }
    }

    let snapshot_handles = SnapshotHandles {
        standby: standby.clone(),
        data_dir: data_dir.clone(),
        mem_store: mem_store.clone(),
        store: store.clone(),
        graph_store: graph_store.clone(),
        rag: rag.clone(),
        treatments: rag.treatments(),
        v2_treatments: rag.v2_treatments(),
        user_store: user_store.clone(),
        db_writer: Some(db_writer.clone()),
    };
    // Periodic saver every 5 minutes (also covers crash-durability between saves).
    let saver_handles = snapshot_handles.clone();
    let saver_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
        loop {
            interval.tick().await;
            if let Err(e) = saver_handles.save_all().await {
                tracing::warn!(error = %e, "periodic snapshot failed");
            }
        }
    });

    let billing = std::sync::Arc::new(legal_rag_server::billing::BillingStore::new());
    billing.restore(pg_subscriptions, pg_usage, pg_payments, pg_billing_settings);
    billing.attach_db(db_writer.clone());
    if !is_standby() {
        if let Err(e) = billing.seed_from_env() {
            tracing::error!(error = %e, "billing settings seed not persisted; env seed will retry next boot");
        }
    }
    tracing::info!(provider = %billing.settings().provider, "billing ready");
    let activity = std::sync::Arc::new(legal_rag_server::activity::ActivityStore::new());
    activity.restore(pg_activity);
    activity.attach_db(db_writer.clone());
    let golden = std::sync::Arc::new(legal_rag_server::golden::GoldenStore::new());
    golden.restore(pg_rules, pg_last_run);
    golden.attach_db(db_writer.clone());
    let feedback = std::sync::Arc::new(
        legal_rag_server::feedback::FeedbackStore::load(data_dir.join("feedback.json")),
    );
    let prompts = std::sync::Arc::new(legal_rag_server::prompts::PromptStore::new());
    prompts.restore(pg_prompts, pg_stars);
    prompts.attach_db(db_writer.clone());
    let templates = std::sync::Arc::new(
        legal_rag_server::templates::TemplateStore::load(data_dir.join("templates.json")),
    );
    let connectors = std::sync::Arc::new(
        legal_rag_server::connectors::ConnectorStore::load(data_dir.join("connectors.json")),
    );
    let alerts = std::sync::Arc::new(
        legal_rag_server::alerts::AlertStore::load(data_dir.join("alerts.json")),
    );
    let runs = std::sync::Arc::new(legal_rag_server::runs::RunStore::new());
    runs.restore(pg_runs);
    runs.attach_db(db_writer.clone());
    let edits = std::sync::Arc::new(legal_rag_server::edits::EditStore::new());
    edits.restore(pg_edits);
    edits.attach_db(db_writer.clone());
    let agent_chats = std::sync::Arc::new(legal_rag_server::agent_chat::ChatStore::new());
    agent_chats.restore(pg_threads);
    agent_chats.attach_db(db_writer.clone());
    let exports = std::sync::Arc::new(
        legal_rag_server::exports::ExportStore::load(data_dir.join("exports.json")),
    );
    let annotations = std::sync::Arc::new(
        legal_rag_server::annotations::AnnotationStore::new(),
    );
    annotations.restore(pg_annotations);
    annotations.attach_db(db_writer.clone());
    let matters = std::sync::Arc::new(legal_rag_server::matters::MatterStore::new());
    matters.restore(pg_matters);
    matters.attach_db(db_writer.clone());
    let cases = std::sync::Arc::new(legal_rag_server::cases::CaseStore::new());
    cases.restore(pg_parties, pg_hearings, pg_case_tasks, pg_clients, pg_fee_entries, pg_client_invoices, pg_client_payments);
    cases.attach_db(db_writer.clone());
    cases.attach_audit_sink(activity.clone());
    let spaces = std::sync::Arc::new(legal_rag_server::spaces::SpaceStore::new());
    spaces.restore(pg_spaces);
    spaces.attach_db(db_writer.clone());
    // Confidential-vault providers: dedicated (local) endpoints when
    // configured, never wrapped in the shared semantic cache — private
    // text must not land in shared caches.
    let private_embeddings: Arc<dyn Embeddings> = match &config.private_embedding {
        Some(pe) if !use_mocks() => {
            info!(url = %pe.url, model = %pe.model, "confidential vault: dedicated embeddings endpoint");
            Arc::new(OpenAiEmbeddings::new(
                &pe.url,
                pe.api_key.as_deref(),
                &pe.model,
                pe.dims,
            ))
        }
        _ => embeddings.clone(),
    };
    let private_llm: Option<Arc<dyn LlmClient>> = config.private_llm.as_ref().map(|pl| {
        info!(url = %pl.url, model = %pl.model, "confidential vault: dedicated LLM endpoint");
        Arc::new(OpenAiLlm::new(&pl.url, pl.api_key.as_deref(), &pl.model).with_max_tokens(2000))
            as Arc<dyn LlmClient>
    });
    let private_vault = std::sync::Arc::new(legal_rag_server::private_vault::PrivateVault::load(
        data_dir.join("private_vault.json"),
    ));
    // Boot migration: default-matter adoption + corpus unfiling.
    // Both write, so a standby boot skips them; promotion reload
    // runs them after taking the lock (C1).
    if !is_standby() {
        legal_rag_server::state::ensure_default_and_backfill(&rag, &matters)
            .map_err(|e| anyhow::anyhow!("default matter / corpus backfill failed: {e}"))?;
    }

    let state = AppState {
        config: config.clone(),
        auth,
        ingest,
        rag,
        query,
        oidc,
        embeddings,
        store,
        graph,
        llm,
        llm_uncached,
        web,
        llm_cache,
        emb_cache,
        workflows,
        agent,
        orchestrator,
        tool_agent,
        billing,
        activity,
        golden,
        feedback,
        prompts,
        templates,
        alerts,
        runs,
        edits,
        agent_chats,
        exports,
        connectors,
        annotations,
        matters,
        cases,
        court_cases: std::sync::Arc::new(legal_rag_server::court_cases::CourtCaseStore::load(data_dir.join("court_cases.json"))),
        spaces,
        private_vault,
        private_embeddings,
        private_llm,
        settings,
        dyn_llm,
        default_llm_model: config.llm.model.clone(),
        boot_embedding_model: boot_embedding_model.clone(),
        phasec_apply_enabled: env::var("LEGAL_RAG_PHASEC_APPLY").map(|v| v == "1").unwrap_or(false),
        translate: legal_rag_server::translate::TranslateStore::new(),
        db_writer: Some(db_writer.clone()),
        standby: standby.clone(),
        vector_degraded: std::sync::Arc::new(std::sync::RwLock::new(vector_degraded)),
        health_cache: std::sync::Arc::new(legal_rag_server::state::HealthCache::default()),
    };
    if state.phasec_apply_enabled {
        info!("phasec apply endpoint enabled (LEGAL_RAG_PHASEC_APPLY=1)");
    }
    // Workspace alerts (Piece 79): re-check watches whose last check is
    // older than 6 hours (or has never run — the first check sets the
    // baseline). Sequential on purpose: checks spend provider calls,
    // and a burst helps no one.
    {
        let alert_state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1800));
            loop {
                interval.tick().await;
                if alert_state.is_standby() {
                    continue;
                }
                for watch in alert_state.alerts.all_watches() {
                    let due = watch
                        .last_checked_at
                        .map(|t| chrono::Utc::now() - t > chrono::Duration::hours(6))
                        .unwrap_or(true);
                    if due {
                        let view = legal_rag_server::routes::alerts::run_watch_check(
                            &alert_state,
                            &watch,
                        )
                        .await;
                        if view.new_hits > 0 {
                            tracing::info!(
                                watch = %watch.id,
                                hits = view.new_hits,
                                "alert watch found new material"
                            );
                        }
                    }
                }
            }
        });
    }
    // Court case daily sync (Phase D): 6-hour tick, adaptive
    // cadence inside run_sync_due (daily near a hearing, weekly
    // otherwise, disposed stops). Public no-captcha routes only;
    // a captcha wall records needs_manual, never a solve attempt.
    {
        let sync_state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
            loop {
                interval.tick().await;
                if sync_state.is_standby() {
                    continue;
                }
                let counts =
                    legal_rag_server::routes::court_cases::run_sync_due(&sync_state).await;
                if counts["due"].as_u64().unwrap_or(0) > 0 {
                    tracing::info!(counts = %counts, "court case sync run");
                }
            }
        });
    }
    // Golden ruleset auto-run (Piece 81): on a 30-minute tick, when
    // rules exist and the last run is over 6 hours old (or never
    // ran), re-run the full ruleset so rule results stay current
    // without an admin pressing the button. Unbilled system
    // evaluation — the same precedent as the alert checks — and
    // bounded by the ruleset's size.
    {
        let golden_state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1800));
            loop {
                interval.tick().await;
                if golden_state.is_standby() || golden_state.degraded_reason().is_some() {
                    continue;
                }
                if golden_state.golden.list().is_empty() {
                    continue;
                }
                let stale = golden_state
                    .golden
                    .last_run()
                    .map(|s| chrono::Utc::now() - s.ran_at > chrono::Duration::hours(6))
                    .unwrap_or(true);
                if stale {
                    let scope = legal_rag_rag::usage::new_scope();
                    let run =
                        legal_rag_server::routes::golden::run_ruleset(&golden_state, &scope)
                            .await;
                    tracing::info!(
                        total = run.summary.total,
                        passed = run.summary.passed,
                        "golden ruleset auto-run complete"
                    );
                }
            }
        });
    }
    // Push verified annotations into the query service.
    legal_rag_server::routes::annotations::sync(&state);
    // Apply the admin's prompt overrides, if any are saved.
    legal_rag_server::routes::settings::apply_prompts(&state, &boot_settings);
    if boot_settings.prompts.ask.is_some()
        || boot_settings.prompts.research_frame.is_some()
        || boot_settings.prompts.research_adjudicate.is_some()
        || boot_settings.prompts.agent.is_some()
    {
        info!("custom prompts applied from settings");
    }

    // Promotion task (C1): a standby process polls the writer
    // lock; once the old writer exits it takes the lock, reloads
    // JSON + Postgres state + the chunk snapshot, claims the
    // snapshot epoch, and only then clears standby so mutations
    // serve. Reload/epoch failures retry with standby still set
    // (mutations 503, reads serve) — never serve writes on stale
    // state. The lock file itself is held from try_promote on.
    if is_standby() {
        let writer_lock = writer_lock.clone();
        let promo_state = state.clone();
        let promo_user_store = user_store.clone();
        let promo_graph = graph_store.clone();
        let promo_mem = mem_store.clone();
        let promo_store = state.store.clone();
        let promo_data_dir = data_dir.clone();
        let promo_db = db_writer.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let acquired = {
                    let mut lock = writer_lock.lock().unwrap();
                    lock.standby && lock.try_promote()
                };
                if !acquired {
                    continue;
                }
                info!("writer lock acquired; reloading state before serving writes");
                loop {
                    // Guarded (B2-3): a reload panic (corrupt JSON
                    // quarantines + panics by design) becomes an
                    // Err here — logged loud below, retried after
                    // the sleep, standby still set — instead of
                    // killing this task and stranding the process
                    // standby forever.
                    let reloaded = legal_rag_server::state::reload_state_guarded(
                        &promo_state,
                        &promo_user_store,
                        &promo_graph,
                    )
                    .await;
                    match reloaded {
                        Ok(()) => {
                            let (restored, hollow, snapshot_error) = restore_snapshots(
                                &promo_data_dir,
                                promo_mem.as_ref(),
                                &promo_store,
                                &promo_state.rag,
                                false,
                            )
                            .await;
                            if promo_mem.is_some() {
                                if let Some(e) = &snapshot_error {
                                    if promo_state.degraded_reason().is_none() {
                                        promo_state.set_degraded(format!(
                                            "chunk snapshot unreadable: {e}"
                                        ));
                                    }
                                } else if restored > 0 && hollow == 0 {
                                    promo_state.clear_degraded();
                                }
                            }
                            // BM25 re-warm (B2-2): the writer mutated
                            // the shared store during warm-up while
                            // this process's store version never
                            // moved, so the boot BM25 index is stale
                            // but version-fresh. Invalidate + rebuild
                            // before serving writes.
                            promo_state.query.warm_bm25().await;
                            legal_rag_server::routes::annotations::sync(&promo_state);
                            let settings = promo_state.settings.get();
                            legal_rag_server::routes::settings::apply_prompts(
                                &promo_state,
                                &settings,
                            );
                            if let Some(dyn_llm) = &promo_state.dyn_llm {
                                let target = settings
                                    .llm_model
                                    .clone()
                                    .unwrap_or_else(|| promo_state.default_llm_model.clone());
                                if dyn_llm.model() != target {
                                    if let Err(e) = dyn_llm.set_model(&target) {
                                        tracing::warn!(error = %e, "promotion reload: LLM model swap failed");
                                    }
                                }
                            }
                            match legal_rag_server::db::claim_snapshot_epoch(&promo_db).await {
                                Ok(epoch) => {
                                    promo_state.set_standby(false);
                                    info!(snapshot_epoch = epoch, "promoted from standby to writer; serving writes");
                                    return;
                                }
                                Err(e) => {
                                    tracing::error!(error = %e, "promotion: snapshot epoch claim failed; staying standby, retrying");
                                }
                            }
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "promotion reload failed; staying standby, retrying");
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            }
        });
    }

    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind(&config.server_addr).await?;
    info!(addr = %config.server_addr, data_dir = %data_dir.display(), "listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
        .await?;
    info!("shutting down; writing final snapshot");
    // Stop the periodic producers before the final drain (I11):
    // a manifest interval tick or periodic snapshot landing after
    // the flush would be lost (or overwrite the final state).
    manifest_flush_task.abort();
    saver_task.abort();
    if !is_standby() {
        let mut b = manifest_batcher.lock().unwrap();
        for write in b.drain() {
            db_writer.enqueue_bulk(write);
        }
    }
    if let Err(e) = snapshot_handles.save_all().await {
        tracing::warn!(error = %e, "final snapshot failed");
    }
    // Drain the system-DB writer so the final snapshot + any
    // in-flight write-throughs land before the process exits.
    if let Err(e) = db_writer.flush().await {
        tracing::error!(error = %e, "system-db flush on shutdown failed; final writes may be lost");
    }
    Ok(())
}

/// Waits for Ctrl-C or SIGTERM.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("ctrl_c handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("sigterm handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

use std::path::PathBuf;

/// Everything the snapshot saver needs; all behind Arcs.
#[derive(Clone)]
struct SnapshotHandles {
    standby: std::sync::Arc<std::sync::atomic::AtomicBool>,
    data_dir: PathBuf,
    mem_store: Option<Arc<InMemoryVectorStore>>,
    store: Arc<dyn VectorStore>,
    graph_store: Arc<InMemoryGraphStore>,
    rag: Arc<RagAnything>,
    treatments: Arc<legal_rag_rag::TreatmentStore>,
    v2_treatments: Arc<legal_rag_rag::citator_v2::V2EdgeStore>,
    user_store: Arc<InMemoryUserStore>,
    /// System-DB writer. When present, the 5-minute snapshot
    /// replaces the rag-side tables in Postgres instead of writing
    /// JSON files (users write through on mutation and need no
    /// snapshot). `None` keeps the legacy JSON snapshot path.
    db_writer: Option<legal_rag_server::db::DbWriterHandle>,
}

impl SnapshotHandles {
    /// Full snapshot: with an external vector store (SereneDB) the chunk
    /// snapshot is dumped from the active store, so a later boot on the
    /// in-memory fallback still finds every chunk on disk.
    ///
    /// Durability (Piece 20): the chunk snapshot is MONOTONIC — it is
    /// merged with the snapshot already on disk (registry-filtered)
    /// instead of replacing it, so a store that came back from an
    /// unclean shutdown missing committed chunks cannot propagate that
    /// loss into the backup. After each save, hollow documents
    /// (registered, but chunk-less in the store) are recomputed and
    /// re-logged while any exist.
    async fn save_all(&self) -> legal_rag_common::Result<()> {
        if self.standby.load(std::sync::atomic::Ordering::SeqCst) {
            // Standby (blue-green warm-up / promotion reload):
            // never snapshot over the writer's state, and never
            // snapshot stale state before the epoch claim.
            return Ok(());
        }
        // Bulk-apply guard (2026-12-04): the 5-minute chunk snapshot
        // dumps every vector from the store, merges with the on-disk
        // snapshot and rewrites chunks.json — O(corpus) IO + RAM per
        // cycle. During bulk Phase C apply that cycle filled the
        // disk and starved apply. LEGAL_RAG_SKIP_CHUNK_SNAPSHOT=1
        // skips only the chunk dump/merge/write; registry and other
        // snapshots still save, and SereneDB + the S3 shard artifacts
        // remain the durable sources (re-apply is idempotent). Take
        // one snapshot after bulk apply by unsetting the flag.
        let skip_chunk_snapshot = std::env::var("LEGAL_RAG_SKIP_CHUNK_SNAPSHOT")
            .map(|v| v == "1")
            .unwrap_or(false);
        if self.mem_store.is_none() && !skip_chunk_snapshot {
            match self.store.all_chunks().await {
                Ok(chunks) => {
                    // Corrupt on-disk snapshot aborts the whole
                    // save (I8) — never overwrite it active-only.
                    let merged = self.merge_with_disk(chunks)?;
                    legal_rag_rag::persist::save_json(&self.data_dir, "chunks.json", &merged)?;
                }
                Err(e) => tracing::warn!(error = %e, "chunk dump from vector store failed"),
            }
        }
        let result = self.save();
        self.report_hollow("snapshot save").await;
        result
    }

    /// Union an active chunk set with the `chunks.json` already on disk,
    /// keeping disk-only records whose document is still registered.
    /// The registry is read from the live pipeline — the same registry
    /// `save` writes to `documents.json` in this pass.
    fn merge_with_disk(
        &self,
        active: Vec<legal_rag_rag::ChunkRecord>,
    ) -> legal_rag_common::Result<Vec<legal_rag_rag::ChunkRecord>> {
        let (documents, _status) = self.rag.snapshot_documents();
        let registered: std::collections::HashSet<String> =
            documents.keys().cloned().collect();
        durability::merge_with_disk(&self.data_dir, active, &registered)
            .map_err(legal_rag_common::Error::Storage)
    }

    /// Recompute hollow documents against the active store and log them.
    async fn report_hollow(&self, when: &str) {
        let documents = self.rag.list_documents();
        if documents.is_empty() {
            return;
        }
        let hollow = durability::hollow_documents(self.store.as_ref(), &documents).await;
        durability::report_hollow(&hollow, when);
    }

    fn save(&self) -> legal_rag_common::Result<()> {
        use legal_rag_rag::persist;
        if let Some(store) = &self.mem_store {
            let merged = self.merge_with_disk(store.snapshot())?;
            persist::save_json(&self.data_dir, "chunks.json", &merged)?;
        }
        if let Some(db) = &self.db_writer {
            // Postgres path: replace the rag-side tables wholesale
            // (same 5-minute cadence as the old JSON snapshot).
            // Server-side stores and users write through on mutation.
            // Bulk lane, coalesced per key (a slow snapshot never
            // queues behind its own predecessor), generation-guarded
            // against stale processes.
            let generation = db.snapshot_generation();
            let (entities, relations) = self.graph_store.snapshot();
            db.enqueue_bulk_keyed(
                "graph",
                legal_rag_server::db_sql::snapshot_graph(&entities, &relations, generation),
            );
            let (documents, status) = self.rag.snapshot_documents();
            db.enqueue_bulk_keyed(
                "documents",
                legal_rag_server::db_sql::snapshot_documents(&documents, &status, generation),
            );
            db.enqueue_bulk_keyed(
                "citator",
                legal_rag_server::db_sql::snapshot_citator(&self.treatments.snapshot(), generation),
            );
            db.enqueue_bulk_keyed(
                "citator_v2",
                legal_rag_server::db_sql::snapshot_citator_v2(
                    &self.v2_treatments.snapshot(),
                    generation,
                ),
            );
        } else {
            let (entities, relations) = self.graph_store.snapshot();
            persist::save_json(
                &self.data_dir,
                "graph.json",
                &serde_json::json!({ "entities": entities, "relations": relations }),
            )?;
            let (documents, status) = self.rag.snapshot_documents();
            persist::save_json(
                &self.data_dir,
                "documents.json",
                &serde_json::json!({ "documents": documents, "status": status }),
            )?;
            persist::save_json(&self.data_dir, "citator.json", &self.treatments.snapshot())?;
            persist::save_json(
                &self.data_dir,
                "citator_v2.json",
                &self.v2_treatments.snapshot(),
            )?;
            persist::save_json(&self.data_dir, "users.json", &self.user_store.snapshot())?;
        }
        tracing::info!(dir = %self.data_dir.display(), "snapshot saved");
        Ok(())
    }
}

/// Load the chunk snapshot into the vector store. Rag-side system
/// state (graph, document registry, citator, users) restores from
/// Postgres in `main` — only the chunk snapshot still comes from
/// disk, because vectors stay out of the system DB.
async fn restore_snapshots(
    data_dir: &std::path::Path,
    mem_store: Option<&Arc<InMemoryVectorStore>>,
    store: &Arc<dyn VectorStore>,
    rag: &Arc<RagAnything>,
    read_only: bool,
) -> (usize, usize, Option<String>) {
    // (chunks restored, hollow documents, snapshot load error) —
    // the caller heals/clears degraded from these (I4).
    use legal_rag_rag::persist;
    let mut restored = 0usize;
    let mut load_error: Option<String> = None;
    // Bulk-apply mode (LEGAL_RAG_SKIP_CHUNK_SNAPSHOT=1): the external
    // store (SereneDB) already holds the vectors durably and the S3
    // shard artifacts are the apply source of truth, so skip loading
    // the multi-GB chunks.json snapshot into RAM + re-upserting it.
    // At ~2.8k docs that boot path alone OOM-killed prod (7.5GB
    // anon-rss, 2026-12-04). The hollow report below still runs
    // against the store. Unset the flag for the heal-path restore.
    let skip_chunk_snapshot = std::env::var("LEGAL_RAG_SKIP_CHUNK_SNAPSHOT")
        .map(|v| v == "1")
        .unwrap_or(false);
    if skip_chunk_snapshot && mem_store.is_none() {
        info!("chunk snapshot restore skipped (bulk-apply mode); external store is authoritative");
    } else {
        let loaded = if read_only {
            persist::load_json_readonly::<Vec<legal_rag_rag::ChunkRecord>>(data_dir, "chunks.json")
        } else {
            persist::load_json::<Vec<legal_rag_rag::ChunkRecord>>(data_dir, "chunks.json")
        };
        match loaded {
        Ok(Some(chunks)) => {
            restored = chunks.len();
            info!(chunks = chunks.len(), "restored chunk snapshot");
            if let Some(mem) = mem_store {
                mem.restore(chunks);
            } else if read_only {
                // Standby: the external store is the writer's —
                // upserting a stale snapshot could resurrect
                // chunks it deleted. Heal runs at promotion.
                info!("standby: chunk snapshot upsert into external store deferred until promotion");
            } else {
                // External store (SereneDB): load the snapshot corpus into
                // it — without this the running corpus is invisible to the
                // backed store on first boot. This upsert is also the
                // heal path for a store that lost committed chunks to an
                // unclean shutdown (Piece 20): the monotonic snapshot
                // still holds them.
                match durability::restore_chunk_snapshot(store.as_ref(), chunks).await {
                    Ok(()) => info!("chunk snapshot loaded into the vector store"),
                    Err(e) => tracing::warn!(error = %e, "chunk snapshot upsert failed"),
                }
            }
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(error = %e, "chunk snapshot load failed");
            load_error = Some(e.to_string());
        }
        }
    }
    // Piece 75: no ingest is running yet in this process, so any
    // upload still marked processing was orphaned by the previous
    // process dying mid-upload — mark it failed instead of leaving
    // it "processing" forever.
    // Standby must not mark the writer's in-flight uploads failed.
    let swept = if read_only { 0 } else { rag.sweep_interrupted_uploads() };
    if swept > 0 {
        info!(swept, "marked interrupted uploads as failed (server restarted mid-upload)");
    }
    // Corpus durability (Piece 20): with registry and store both
    // restored, name every registered document the store holds no
    // chunks for — loudly, at boot, instead of letting Interact/Ask
    // discover it per-request.
    let documents = rag.list_documents();
    let mut hollow_count = 0usize;
    if !documents.is_empty() {
        let hollow = durability::hollow_documents(store.as_ref(), &documents).await;
        hollow_count = hollow.len();
        durability::report_hollow(&hollow, "boot restore");
    }
    (restored, hollow_count, load_error)
}
