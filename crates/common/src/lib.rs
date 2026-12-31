//! Shared configuration, error type, and helpers for the legal-rag workspace.

use std::env;

use serde::{Deserialize, Serialize};

/// Application-wide error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("quota exceeded: {0}")]
    Quota(String),
    #[error("too many requests: {0}")]
    TooManyRequests(String),
    #[error("upstream error: {0}")]
    Upstream(String),
    #[error("service unavailable: {0}")]
    Unavailable(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Newtype for ids used across crates.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn now_utc() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_opt(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// Boolean env flag, same spellings as `LEGAL_RAG_USE_MOCK_PROVIDERS`.
pub fn env_flag(key: &str) -> bool {
    matches!(env::var(key).as_deref(), Ok("1") | Ok("true") | Ok("yes"))
}

const DEV_JWT_SECRET: &str = "dev-only-change-me";

/// Resolve the JWT signing secret. Fail fast (like `DATABASE_URL`)
/// when `LEGAL_RAG_JWT_SECRET` is unset/blank or still the public
/// dev default; that default is usable only with the explicit
/// dev/test opt-in `LEGAL_RAG_ALLOW_DEV_JWT_SECRET=1`.
fn jwt_secret_from(secret: Option<String>, allow_dev: bool) -> Result<String> {
    // Trim before comparing (and use the trimmed value): whitespace
    // from a copy-pasted env value must not disguise the dev default
    // or silently change the signing key.
    match secret
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        Some(v) if v != DEV_JWT_SECRET => Ok(v),
        _ if allow_dev => Ok(DEV_JWT_SECRET.to_string()),
        _ => Err(Error::Config(
            "LEGAL_RAG_JWT_SECRET is not set (or is the public dev default) — \
             set a real secret; for local dev/test only, set \
             LEGAL_RAG_ALLOW_DEV_JWT_SECRET=1"
                .into(),
        )),
    }
}

/// Loud boot warning for a short JWT secret. Warn, never refuse:
/// rotating a live secret logs everyone out, so that stays an
/// operator decision — but it must not pass unnoticed.
fn jwt_secret_warning(secret: &str) -> Option<String> {
    (secret.chars().count() < 32).then(|| {
        format!(
            "WARNING: LEGAL_RAG_JWT_SECRET is only {} characters — use at least 32 \
             random characters; a short secret can be brute-forced offline from any token",
            secret.chars().count()
        )
    })
}

/// S3 / Vault configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct S3Config {
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    /// S3-compatible endpoint override (`LEGAL_RAG_S3_ENDPOINT_URL`).
    /// Set for Cloudflare R2 (`https://<account-id>.r2.cloudflarestorage.com`)
    /// or any other S3-compatible store; `None` keeps stock AWS
    /// endpoints. When set, the client uses path-style addressing
    /// (`<endpoint>/<bucket>/<key>`), which is what R2-style stores
    /// expect, instead of virtual-hosted addressing.
    #[serde(default)]
    pub endpoint_url: Option<String>,
}

/// Embedding provider configuration (OpenAI-compatible HTTP API).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingConfig {
    pub url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub dims: usize,
}

/// LLM configuration (OpenAI-compatible chat completions API).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    pub url: String,
    pub api_key: Option<String>,
    pub model: String,
    /// Backend selector (`LEGAL_RAG_LLM_PROVIDER`: `openai` | `bedrock`).
    /// `openai` is the default and keeps the existing behaviour:
    /// POST `url` with a bearer key. `bedrock` signs the same
    /// chat-completions shape with SigV4 against the Bedrock
    /// OpenAI-compatible endpoint for the region in `region`.
    #[serde(default)]
    pub provider: LlmProvider,
    /// AWS region for the Bedrock backend (`LEGAL_RAG_AWS_REGION`,
    /// default `ap-south-1`).
    #[serde(default)]
    pub region: Option<String>,
    /// Reasoning effort for reasoning models (`LEGAL_RAG_LLM_REASONING_EFFORT`:
    /// `low` | `medium` | `high`; default `medium`). gpt-oss bills
    /// reasoning as output tokens, so ingest batch calls use `low`.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

/// Which LLM backend serves chat completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmProvider {
    /// OpenAI-compatible `/chat/completions` endpoint (Cloudflare
    /// Workers AI, OpenAI, Ollama, vLLM...). The default.
    #[default]
    OpenAi,
    /// AWS Bedrock, OpenAI-compatible endpoint with SigV4 signing.
    Bedrock,
}

impl LlmProvider {
    pub fn from_env_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "bedrock" => Self::Bedrock,
            _ => Self::OpenAi,
        }
    }
}

/// Bedrock Batch Inference configuration for the bulk ingest
/// (augment + graph-extraction prompts submitted as one
/// `CreateModelInvocationJob` per chunk of documents, 50% off
/// on-demand). Input/output are S3 JSONL; the role is the IAM role
/// Bedrock assumes to read the input and write the output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BedrockBatchConfig {
    /// Bedrock model id (`LEGAL_RAG_BATCH_MODEL`).
    pub model_id: String,
    /// AWS region (`LEGAL_RAG_AWS_REGION`, default `ap-south-1`).
    pub region: String,
    /// IAM role ARN Bedrock assumes (`LEGAL_RAG_BATCH_ROLE_ARN`).
    /// Required to run a batch job; empty means batch is unconfigured.
    pub role_arn: Option<String>,
    /// S3 bucket holding the input JSONL (`LEGAL_RAG_BATCH_INPUT_BUCKET`,
    /// defaults to the vault S3 bucket).
    pub input_bucket: String,
    /// Prefix for input JSONL objects (`LEGAL_RAG_BATCH_INPUT_PREFIX`).
    pub input_prefix: String,
    /// S3 bucket for the output JSONL (`LEGAL_RAG_BATCH_OUTPUT_BUCKET`,
    /// defaults to the input bucket).
    pub output_bucket: String,
    /// Prefix for output JSONL objects (`LEGAL_RAG_BATCH_OUTPUT_PREFIX`).
    pub output_prefix: String,
    /// Prefix for the Bedrock job name (`LEGAL_RAG_BATCH_JOB_PREFIX`).
    pub job_name_prefix: String,
    /// Reasoning effort for batch calls (`LEGAL_RAG_BATCH_REASONING_EFFORT`,
    /// default `low` — gpt-oss bills reasoning as output tokens).
    pub reasoning_effort: String,
}

/// The Bedrock model id for gpt-oss-120b in ap-south-1 (in-region,
/// Chat Completions + structured outputs supported).
pub const BEDROCK_GPT_OSS_120B_MODEL_ID: &str = "openai.gpt-oss-120b-1:0";

/// Auth0 / OIDC configuration (optional).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub redirect_uri: String,
}

/// JWT configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtConfig {
    pub secret: String,
    pub access_ttl_secs: i64,
    pub refresh_ttl_secs: i64,
}

/// Full application configuration, loaded from the environment.
#[derive(Debug, Clone)]
pub struct Config {
    pub server_addr: String,
    pub jwt: JwtConfig,
    pub s3: Option<S3Config>,
    pub embedding: EmbeddingConfig,
    pub llm: LlmConfig,
    /// Confidential-vault-only providers (`LEGAL_RAG_PRIVATE_*`): when
    /// set, private uploads, private question embeddings and private
    /// answer generation use these (typically local) endpoints instead
    /// of the main providers, so confidential text and the questions
    /// about it never leave the deployment.
    pub private_embedding: Option<EmbeddingConfig>,
    pub private_llm: Option<LlmConfig>,
    pub oidc: Option<OidcConfig>,
    /// Bedrock Batch Inference settings for the bulk ingest.
    pub batch: BedrockBatchConfig,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
    /// Default retrieval depth when a request does not specify `top_k`
    /// (`LEGAL_RAG_DEFAULT_TOP_K`, 1..=20, default 5). Raising it fights
    /// corpus dilution in larger corpora at some reranker-latency cost.
    pub default_top_k: usize,
    /// Emails promoted to the `admin` role on login/register
    /// (`LEGAL_RAG_ADMIN_EMAILS`, comma-separated).
    pub admin_emails: Vec<String>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let s3 = match (env_opt("LEGAL_RAG_S3_BUCKET"), env_opt("LEGAL_RAG_S3_REGION")) {
            (Some(bucket), Some(region)) => Some(S3Config {
                bucket,
                region,
                prefix: env_or("LEGAL_RAG_S3_PREFIX", ""),
                endpoint_url: env_opt("LEGAL_RAG_S3_ENDPOINT_URL"),
            }),
            _ => None,
        };
        let oidc = match (
            env_opt("LEGAL_RAG_OIDC_ISSUER"),
            env_opt("LEGAL_RAG_OIDC_CLIENT_ID"),
        ) {
            (Some(issuer), Some(client_id)) => Some(OidcConfig {
                issuer,
                client_id,
                client_secret: env_opt("LEGAL_RAG_OIDC_CLIENT_SECRET"),
                redirect_uri: env_or(
                    "LEGAL_RAG_OIDC_REDIRECT_URI",
                    "http://localhost:3000/api/v1/auth/oidc/callback",
                ),
            }),
            _ => None,
        };
        // Batch buckets default to the vault S3 bucket.
        let vault_bucket = s3
            .as_ref()
            .map(|s| s.bucket.clone())
            .unwrap_or_default();
        let jwt_secret = jwt_secret_from(
            env_opt("LEGAL_RAG_JWT_SECRET"),
            env_flag("LEGAL_RAG_ALLOW_DEV_JWT_SECRET"),
        )?;
        if let Some(warning) = jwt_secret_warning(&jwt_secret) {
            eprintln!("{warning}");
        }
        Ok(Self {
            server_addr: env_or("LEGAL_RAG_ADDR", "127.0.0.1:3000"),
            jwt: JwtConfig {
                secret: jwt_secret,
                access_ttl_secs: env_or("LEGAL_RAG_JWT_ACCESS_TTL", "900").parse().unwrap_or(900),
                refresh_ttl_secs: env_or("LEGAL_RAG_JWT_REFRESH_TTL", "2592000")
                    .parse()
                    .unwrap_or(2592000),
            },
            s3,
            embedding: EmbeddingConfig {
                url: env_or("LEGAL_RAG_EMBEDDING_URL", "http://localhost:11434/v1/embeddings"),
                api_key: env_opt("LEGAL_RAG_EMBEDDING_API_KEY"),
                model: env_or("LEGAL_RAG_EMBEDDING_MODEL", "nomic-embed-text"),
                dims: env_or("LEGAL_RAG_EMBEDDING_DIMS", "768").parse().unwrap_or(768),
            },
            llm: LlmConfig {
                url: env_or("LEGAL_RAG_LLM_URL", "http://localhost:11434/v1/chat/completions"),
                api_key: env_opt("LEGAL_RAG_LLM_API_KEY"),
                // Live LLM defaults to Cloudflare (openai). gpt-oss is
                // BATCH-ONLY: it is never called directly (on-demand quota
                // is 0 and direct calls 429). The Bedrock Batch driver is
                // the only path that invokes it; see bedrock_batch.rs.
                model: {
                    let provider =
                        LlmProvider::from_env_str(&env_or("LEGAL_RAG_LLM_PROVIDER", "openai"));
                    let default_model = if provider == LlmProvider::Bedrock {
                        BEDROCK_GPT_OSS_120B_MODEL_ID
                    } else {
                        "llama3.1"
                    };
                    env_or("LEGAL_RAG_LLM_MODEL", default_model)
                },
                provider: LlmProvider::from_env_str(&env_or("LEGAL_RAG_LLM_PROVIDER", "openai")),
                region: env_opt("LEGAL_RAG_AWS_REGION"),
                reasoning_effort: env_opt("LEGAL_RAG_LLM_REASONING_EFFORT"),
            },
            private_embedding: env_opt("LEGAL_RAG_PRIVATE_EMBEDDING_URL").map(|url| {
                EmbeddingConfig {
                    url,
                    api_key: env_opt("LEGAL_RAG_PRIVATE_EMBEDDING_API_KEY"),
                    model: env_or(
                        "LEGAL_RAG_PRIVATE_EMBEDDING_MODEL",
                        &env_or("LEGAL_RAG_EMBEDDING_MODEL", "nomic-embed-text"),
                    ),
                    dims: env_or(
                        "LEGAL_RAG_PRIVATE_EMBEDDING_DIMS",
                        &env_or("LEGAL_RAG_EMBEDDING_DIMS", "768"),
                    )
                    .parse()
                    .unwrap_or(768),
                }
            }),
            private_llm: env_opt("LEGAL_RAG_PRIVATE_LLM_URL").map(|url| LlmConfig {
                url,
                api_key: env_opt("LEGAL_RAG_PRIVATE_LLM_API_KEY"),
                model: env_or(
                    "LEGAL_RAG_PRIVATE_LLM_MODEL",
                    &env_or("LEGAL_RAG_LLM_MODEL", "llama3.1"),
                ),
                // The confidential path is always a plain
                // OpenAI-compatible endpoint (typically local), never
                // Bedrock: confidential text must not leave the box
                // unless the operator points it at a cloud endpoint.
                provider: LlmProvider::OpenAi,
                region: None,
                reasoning_effort: env_opt("LEGAL_RAG_PRIVATE_LLM_REASONING_EFFORT"),
            }),
            oidc,
            batch: {
                let region = env_or("LEGAL_RAG_AWS_REGION", "ap-south-1");
                // Batch buckets default to the vault S3 bucket.
                let input_bucket =
                    env_or("LEGAL_RAG_BATCH_INPUT_BUCKET", vault_bucket.as_str());
                let output_bucket = env_or("LEGAL_RAG_BATCH_OUTPUT_BUCKET", input_bucket.as_str());
                BedrockBatchConfig {
                    model_id: env_or(
                        "LEGAL_RAG_BATCH_MODEL",
                        BEDROCK_GPT_OSS_120B_MODEL_ID,
                    ),
                    region,
                    role_arn: env_opt("LEGAL_RAG_BATCH_ROLE_ARN"),
                    input_bucket,
                    input_prefix: env_or("LEGAL_RAG_BATCH_INPUT_PREFIX", "bedrock-batch/input/"),
                    output_bucket,
                    output_prefix: env_or(
                        "LEGAL_RAG_BATCH_OUTPUT_PREFIX",
                        "bedrock-batch/output/",
                    ),
                    job_name_prefix: env_or("LEGAL_RAG_BATCH_JOB_PREFIX", "jv-ingest"),
                    reasoning_effort: env_or("LEGAL_RAG_BATCH_REASONING_EFFORT", "low"),
                }
            },
            chunk_size: env_or("LEGAL_RAG_CHUNK_SIZE", "1200").parse().unwrap_or(1200),
            chunk_overlap: env_or("LEGAL_RAG_CHUNK_OVERLAP", "200").parse().unwrap_or(200),
            default_top_k: env_or("LEGAL_RAG_DEFAULT_TOP_K", "5")
                .parse::<usize>()
                .unwrap_or(5)
                .clamp(1, 20),
            admin_emails: env_or("LEGAL_RAG_ADMIN_EMAILS", "")
                .split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Config tests mutate process env, so they must not run in
    // parallel with each other.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn set_llm_env(provider: &str, model: Option<&str>) {
        std::env::set_var("LEGAL_RAG_LLM_PROVIDER", provider);
        match model {
            Some(m) => std::env::set_var("LEGAL_RAG_LLM_MODEL", m),
            None => std::env::remove_var("LEGAL_RAG_LLM_MODEL"),
        }
        std::env::remove_var("LEGAL_RAG_LLM_URL");
        std::env::remove_var("LEGAL_RAG_LLM_API_KEY");
        std::env::remove_var("LEGAL_RAG_AWS_REGION");
        std::env::remove_var("LEGAL_RAG_LLM_REASONING_EFFORT");
        std::env::remove_var("LEGAL_RAG_S3_BUCKET");
        std::env::remove_var("LEGAL_RAG_S3_REGION");
        std::env::remove_var("LEGAL_RAG_BATCH_ROLE_ARN");
        std::env::remove_var("LEGAL_RAG_BATCH_MODEL");
        std::env::remove_var("LEGAL_RAG_BATCH_INPUT_BUCKET");
        std::env::remove_var("LEGAL_RAG_BATCH_OUTPUT_BUCKET");
        std::env::set_var("LEGAL_RAG_JWT_SECRET", "test-secret-not-for-prod");
        std::env::remove_var("LEGAL_RAG_ALLOW_DEV_JWT_SECRET");
    }

    #[test]
    fn provider_parses_openai_and_bedrock() {
        let _guard = ENV_LOCK.lock().unwrap();
        assert_eq!(LlmProvider::from_env_str("openai"), LlmProvider::OpenAi);
        assert_eq!(LlmProvider::from_env_str("bedrock"), LlmProvider::Bedrock);
        assert_eq!(LlmProvider::from_env_str("BEDROCK"), LlmProvider::Bedrock);
        // Unknown values fall back to the OpenAI-compatible path.
        assert_eq!(LlmProvider::from_env_str("cloudflare"), LlmProvider::OpenAi);
        assert_eq!(LlmProvider::from_env_str(""), LlmProvider::OpenAi);
    }

    #[test]
    fn openai_provider_keeps_old_defaults() {
        let _guard = ENV_LOCK.lock().unwrap();
        set_llm_env("openai", None);
        let cfg = Config::from_env().unwrap();
        assert_eq!(cfg.llm.provider, LlmProvider::OpenAi);
        assert_eq!(cfg.llm.model, "llama3.1");
        assert_eq!(cfg.llm.url, "http://localhost:11434/v1/chat/completions");
        assert_eq!(cfg.llm.region, None);
    }

    #[test]
    fn bedrock_provider_defaults_to_gpt_oss_120b() {
        let _guard = ENV_LOCK.lock().unwrap();
        set_llm_env("bedrock", None);
        let cfg = Config::from_env().unwrap();
        assert_eq!(cfg.llm.provider, LlmProvider::Bedrock);
        assert_eq!(cfg.llm.model, BEDROCK_GPT_OSS_120B_MODEL_ID);
        // An explicit model still wins.
        set_llm_env("bedrock", Some("openai.gpt-oss-20b-1:0"));
        let cfg = Config::from_env().unwrap();
        assert_eq!(cfg.llm.model, "openai.gpt-oss-20b-1:0");
    }

    #[test]
    fn batch_config_defaults_to_vault_bucket_and_low_reasoning() {
        let _guard = ENV_LOCK.lock().unwrap();
        set_llm_env("openai", None);
        std::env::set_var("LEGAL_RAG_S3_BUCKET", "indian-tribunal-judgments-lex-149");
        std::env::set_var("LEGAL_RAG_S3_REGION", "ap-south-1");
        std::env::set_var(
            "LEGAL_RAG_BATCH_ROLE_ARN",
            "arn:aws:iam::149471546115:role/jv-bedrock-batch",
        );
        let cfg = Config::from_env().unwrap();
        assert_eq!(cfg.batch.model_id, BEDROCK_GPT_OSS_120B_MODEL_ID);
        assert_eq!(cfg.batch.region, "ap-south-1");
        assert_eq!(
            cfg.batch.role_arn.as_deref(),
            Some("arn:aws:iam::149471546115:role/jv-bedrock-batch")
        );
        assert_eq!(cfg.batch.input_bucket, "indian-tribunal-judgments-lex-149");
        assert_eq!(cfg.batch.output_bucket, "indian-tribunal-judgments-lex-149");
        assert_eq!(cfg.batch.input_prefix, "bedrock-batch/input/");
        assert_eq!(cfg.batch.output_prefix, "bedrock-batch/output/");
        assert_eq!(cfg.batch.job_name_prefix, "jv-ingest");
        assert_eq!(cfg.batch.reasoning_effort, "low");
    }

    #[test]
    fn batch_config_without_role_arn_is_unconfigured_but_present() {
        let _guard = ENV_LOCK.lock().unwrap();
        set_llm_env("openai", None);
        let cfg = Config::from_env().unwrap();
        assert_eq!(cfg.batch.role_arn, None);
        assert_eq!(cfg.batch.reasoning_effort, "low");
    }

    #[test]
    fn jwt_secret_missing_or_dev_default_is_refused() {
        assert!(jwt_secret_from(None, false).is_err());
        assert!(jwt_secret_from(Some("  ".into()), false).is_err());
        assert!(jwt_secret_from(Some("dev-only-change-me".into()), false).is_err());
        // Whitespace around the dev default does not disguise it.
        assert!(jwt_secret_from(Some("  dev-only-change-me \n".into()), false).is_err());
        // Explicit dev/test opt-in only.
        assert_eq!(jwt_secret_from(None, true).unwrap(), "dev-only-change-me");
        assert_eq!(
            jwt_secret_from(Some("real-secret".into()), false).unwrap(),
            "real-secret"
        );
        // Short secrets warn (boot continues); 32+ chars do not.
        assert!(jwt_secret_warning("real-secret").is_some());
        assert!(jwt_secret_warning(&"x".repeat(31)).is_some());
        assert!(jwt_secret_warning(&"x".repeat(32)).is_none());
    }
}
