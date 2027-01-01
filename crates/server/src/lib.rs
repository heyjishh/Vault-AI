#![recursion_limit = "256"]

//! HTTP API: auth, vault (S3 ingestion), knowledge (RAG query).
//!
//! Route map mirrors the reference product's surfaces:
//! - `/api/v1/auth/*`      — login wall (local JWT + Auth0-compatible OIDC)
//! - `/api/v1/vault/*`     — document vault (S3 ingestion)
//! - `/api/v1/knowledge/*` — RAG query over the indexed corpus

pub mod activity;
pub mod json_store;
pub mod writer_lock;
pub mod agent_chat;
pub mod alerts;
pub mod db;
pub mod db_migrate;
pub mod db_sql;
pub mod runs;
pub mod edits;
pub mod exports;
pub mod annotations;
pub mod cases;
pub mod court_cases;
pub mod court_registry;
pub mod court_summary;
pub mod court_sync;
pub mod cause_list;
pub mod open_data;
pub mod matters;
pub mod originals;
pub mod spaces;
pub mod private_vault;
pub mod settings;
pub mod billing;
pub mod durability;
pub mod error;
pub mod frontend;
pub mod feedback;
pub mod golden;
pub mod prompts;
pub mod templates;
pub mod translate;
pub mod connectors;
pub mod routes;
pub mod state;

pub use error::ApiError;
pub use state::AppState;
