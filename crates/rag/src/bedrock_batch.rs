//! Bedrock Batch Inference driver for the bulk ingest.
//!
//! The live ingest path calls the LLM once per document (augment) and
//! once per chunk (graph extraction) — at corpus scale that is tens of
//! millions of calls. This driver instead collects the exact same
//! prompts ([`build_batch_jobs`]), submits them as one Bedrock Batch
//! Inference job ([`BatchClient::run_batch`], 50% off on-demand),
//! polls to completion, and applies the results back through the same
//! parsing + store mapping the live path uses
//! ([`apply_batch_results`]).
//!
//! Flow per batch of documents:
//! 1. Build jobs from the documents' chunks (one augment job per
//!    document, one graph job per chunk).
//! 2. Upload the input JSONL to
//!    `s3://{input_bucket}/{input_prefix}{job_name}.jsonl`.
//! 3. `CreateModelInvocationJob` with the output prefix
//!    `s3://{output_bucket}/{output_prefix}{job_name}/`.
//! 4. Poll `GetModelInvocationJob` until a terminal status.
//! 5. Download + parse the output JSONL under the output prefix.
//! 6. Apply: graph entities/relations upserted into the graph store,
//!    augment keywords/questions stamped onto the chunk records; the
//!    auxiliary question texts are returned for the caller to embed
//!    (embedding is outside this driver, same as the live path's aux
//!    embedding step).
//!
//! Batch input records use the OpenAI chat-completions shape as
//! `modelInput` — gpt-oss is an OpenAI-format model (the live path
//! posts to `/openai/v1/chat/completions`), and its batch
//! deserializer rejects the Converse shape (`Invalid 'content':
//! value did not match any expected variant`, proven by the live
//! smoke on 2026-12-01). Outputs carry the chat-completion response
//! as `modelOutput`; the parser also accepts the Converse response
//! shape so a future Converse-native model needs no parser change.
//!
//! No live Bedrock or S3 call is made in tests — the builders, parsers
//! and apply step are exercised with canned JSON and an in-memory
//! graph store.

use std::sync::Arc;

use legal_rag_common::{BedrockBatchConfig, Error, Result};
use legal_rag_ingest::s3::S3Source;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::bedrock::{bedrock_signing_headers, CredentialCache, ReasoningEffort};
use crate::graph::{build_extraction_prompt, extraction_to_elements, parse_extraction, GraphStore};
use crate::pipeline::{build_augment_prompt, AugmentItem};
use crate::vector_store::ChunkRecord;

/// What one batch record asks the model to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchJobKind {
    /// One batched augment call for a whole document.
    Augment,
    /// One graph-extraction call for a single chunk.
    Graph,
}

/// One LLM call in a batch job: the exact prompt the live path would
/// send, plus routing metadata so the output can be applied back.
#[derive(Debug, Clone)]
pub struct BatchLlmJob {
    /// Unique within a job: `doc-{doc_id}-augment` or
    /// `doc-{doc_id}-chunk-{ordinal}-graph` (sanitized to
    /// `[A-Za-z0-9_-]`).
    pub record_id: String,
    pub kind: BatchJobKind,
    pub doc_id: String,
    /// Chunk ordinal for graph jobs; `None` for augment jobs.
    pub chunk_ordinal: Option<usize>,
    /// Chunk id for graph jobs (used to stamp provenance on the
    /// extracted entities/relations); `None` for augment jobs.
    pub chunk_id: Option<String>,
    pub system: String,
    pub user: String,
}

/// Sanitize a record id to the characters Bedrock accepts
/// (`[A-Za-z0-9_-]`); anything else becomes `-`.
fn sanitize_record_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Bedrock Batch rejects a job with fewer than 100 input records
/// (account minimum, enforced at validation: "contains less records
/// (N) than the required minimum of: 100"). Small batches — a
/// single-document ingest is ~50 records — are padded with filler
/// records whose outputs are discarded, so the real records ride in
/// the same job. Filler record ids carry the `pad-` prefix.
pub const BATCH_MIN_RECORDS: usize = 100;
pub const PAD_RECORD_PREFIX: &str = "pad-";

/// Return `jobs` padded with filler records up to
/// [`BATCH_MIN_RECORDS`]; batches already at or above the minimum
/// are returned unchanged (cloned).
pub fn pad_to_minimum(jobs: &[BatchLlmJob]) -> Vec<BatchLlmJob> {
    let mut all: Vec<BatchLlmJob> = jobs.to_vec();
    for i in all.len()..BATCH_MIN_RECORDS {
        all.push(BatchLlmJob {
            record_id: format!("{PAD_RECORD_PREFIX}{i}"),
            kind: BatchJobKind::Augment,
            doc_id: "pad".to_string(),
            chunk_ordinal: None,
            chunk_id: None,
            system: "Reply with OK.".to_string(),
            user: "OK".to_string(),
        });
    }
    all
}

/// Build the batch jobs for one document: one augment job for the
/// whole document plus one graph job per chunk, using the same prompt
/// builders as the live path.
pub fn build_batch_jobs(
    doc_id: &str,
    title: Option<&str>,
    chunks: &[ChunkRecord],
) -> Vec<BatchLlmJob> {
    let mut jobs = Vec::with_capacity(chunks.len() + 1);
    let (system, user) = build_augment_prompt(title, chunks);
    jobs.push(BatchLlmJob {
        record_id: sanitize_record_id(&format!("doc-{doc_id}-augment")),
        kind: BatchJobKind::Augment,
        doc_id: doc_id.to_string(),
        chunk_ordinal: None,
        chunk_id: None,
        system: system.to_string(),
        user,
    });
    for chunk in chunks {
        let (system, user) = build_extraction_prompt(chunk);
        jobs.push(BatchLlmJob {
            record_id: sanitize_record_id(&format!(
                "doc-{doc_id}-chunk-{}-graph",
                chunk.ordinal
            )),
            kind: BatchJobKind::Graph,
            doc_id: doc_id.to_string(),
            chunk_ordinal: Some(chunk.ordinal),
            chunk_id: Some(chunk.id.clone()),
            system: system.to_string(),
            user,
        });
    }
    jobs
}

/// OpenAI chat-completions-shaped `modelInput` for one batch
/// record: the same body the live path posts to
/// `/openai/v1/chat/completions`, minus `model` (bound by the job)
/// and `stream` (batch is non-streaming). `content` is a plain
/// string — the gpt-oss batch deserializer rejects Converse-style
/// content parts.
#[derive(Serialize)]
struct ChatModelInput<'a> {
    messages: Vec<ChatMessageIn<'a>>,
    max_tokens: u32,
    temperature: f32,
    reasoning_effort: &'a str,
}

#[derive(Serialize)]
struct ChatMessageIn<'a> {
    role: &'a str,
    content: &'a str,
}

/// Build the batch input JSONL: one line per job,
/// `{"recordId": "...", "modelInput": {...}}`.
pub fn build_input_jsonl(
    jobs: &[BatchLlmJob],
    reasoning_effort: ReasoningEffort,
    max_tokens: u32,
) -> Result<String> {
    let mut out = String::new();
    for job in jobs {
        let mut messages = Vec::with_capacity(2);
        if !job.system.is_empty() {
            messages.push(ChatMessageIn {
                role: "system",
                content: &job.system,
            });
        }
        messages.push(ChatMessageIn {
            role: "user",
            content: &job.user,
        });
        let input = ChatModelInput {
            messages,
            max_tokens,
            temperature: 0.1,
            reasoning_effort: reasoning_effort.as_str(),
        };
        let line = serde_json::json!({
            "recordId": job.record_id,
            "modelInput": input,
        });
        out.push_str(&serde_json::to_string(&line).map_err(|e| {
            Error::Upstream(format!("batch input encode failed: {e}"))
        })?);
        out.push('\n');
    }
    Ok(out)
}

/// One parsed output record from a batch job.
#[derive(Debug, Clone)]
pub struct BatchOutput {
    pub record_id: String,
    /// The model's reply text (chat-completion
    /// `choices[0].message.content`, or the Converse
    /// `output.message.content[].text` joined), or `None` when the
    /// record errored.
    pub text: Option<String>,
    /// The record-level error, if Bedrock reported one.
    pub error: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Parse the output JSONL Bedrock writes under the output prefix: one
/// line per record, `{"recordId", "modelOutput": {...}}` or
/// `{"recordId", "error": {...}}`.
pub fn parse_output_jsonl(text: &str) -> Vec<BatchOutput> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            warn!("batch output line is not JSON, skipping");
            continue;
        };
        let Some(record_id) = v.get("recordId").and_then(|r| r.as_str()) else {
            continue;
        };
        if let Some(err) = v.get("error") {
            out.push(BatchOutput {
                record_id: record_id.to_string(),
                text: None,
                error: Some(err.to_string()),
                input_tokens: 0,
                output_tokens: 0,
            });
            continue;
        }
        // OpenAI chat-completion shape first (gpt-oss), Converse
        // shape as fallback.
        let text = v
            .pointer("/modelOutput/choices/0/message/content")
            .and_then(|c| c.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                v.pointer("/modelOutput/output/message/content")
                    .and_then(|c| c.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|c| c.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("")
                    })
            });
        let input_tokens = v
            .pointer("/modelOutput/usage/prompt_tokens")
            .and_then(|n| n.as_u64())
            .or_else(|| {
                v.pointer("/modelOutput/usage/inputTokens")
                    .and_then(|n| n.as_u64())
            })
            .unwrap_or(0);
        let output_tokens = v
            .pointer("/modelOutput/usage/completion_tokens")
            .and_then(|n| n.as_u64())
            .or_else(|| {
                v.pointer("/modelOutput/usage/outputTokens")
                    .and_then(|n| n.as_u64())
            })
            .unwrap_or(0);
        out.push(BatchOutput {
            record_id: record_id.to_string(),
            text,
            error: None,
            input_tokens,
            output_tokens,
        });
    }
    out
}

/// Status of a batch job as reported by `GetModelInvocationJob`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchJobStatus {
    Submitted,
    InProgress,
    Completed,
    PartiallyCompleted,
    Failed,
    Stopped,
    Stopping,
    Unknown(String),
}

impl BatchJobStatus {
    pub fn from_str(s: &str) -> Self {
        match s {
            "Submitted" => Self::Submitted,
            "InProgress" => Self::InProgress,
            "Completed" => Self::Completed,
            "PartiallyCompleted" => Self::PartiallyCompleted,
            "Failed" => Self::Failed,
            "Stopped" => Self::Stopped,
            "Stopping" => Self::Stopping,
            other => Self::Unknown(other.to_string()),
        }
    }

    /// Terminal statuses: the job will not change again. Outputs
    /// exist for `Completed` and `PartiallyCompleted`.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::PartiallyCompleted | Self::Failed | Self::Stopped
        )
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Self::Completed | Self::PartiallyCompleted)
    }
}

#[derive(Debug, Deserialize)]
struct CreateJobResponse {
    #[serde(rename = "jobArn")]
    job_arn: String,
}

#[derive(Debug, Deserialize)]
struct GetJobResponse {
    #[serde(rename = "jobArn")]
    #[allow(dead_code)]
    job_arn: String,
    status: String,
    #[serde(rename = "statusDetails", default)]
    status_details: Option<String>,
}

/// Percent-encode one URL path segment (RFC 3986 unreserved set
/// passes through; everything else becomes `%XX`). Used for the job
/// ARN in the `GetModelInvocationJob` path.
fn percent_encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '~' {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Report for one finished batch run.
#[derive(Debug, Clone, Default)]
pub struct BatchRunReport {
    pub job_arn: String,
    pub status: String,
    pub submitted: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub outputs: Vec<BatchOutput>,
}

/// One auxiliary match-unit text from the augment output, with the
/// parent chunk it belongs to — the same (text, kind, source)
/// triple the live path embeds as `pc=aug` units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchAuxText {
    pub text: String,
    /// `question` or `keywords`.
    pub kind: String,
    /// Parent chunk id this unit maps back to.
    pub source_id: String,
}

/// Report for applying batch outputs to a document.
#[derive(Debug, Clone, Default)]
pub struct BatchApplyReport {
    /// Augment results applied (one per document job).
    pub augment_applied: usize,
    /// Augment outputs that failed to parse.
    pub augment_failed: usize,
    /// Chunks whose graph output was upserted.
    pub graph_applied_chunks: usize,
    /// Graph outputs that failed to parse or errored.
    pub graph_failed_chunks: usize,
    pub entities: usize,
    pub relations: usize,
    /// Auxiliary match-unit texts for the caller to embed (the
    /// live path embeds these as `pc=aug` units; embedding is
    /// outside this driver).
    pub aux_texts: Vec<BatchAuxText>,
}

/// Bedrock Batch Inference client: submits jobs, polls them, and
/// downloads + parses the outputs. Created from the same config as
/// the live client; the S3 source handles the JSONL IO.
pub struct BatchClient {
    client: reqwest::Client,
    region: String,
    model_id: String,
    role_arn: String,
    input_bucket: String,
    input_prefix: String,
    output_bucket: String,
    output_prefix: String,
    job_name_prefix: String,
    reasoning_effort: ReasoningEffort,
    max_tokens: u32,
    creds: Arc<CredentialCache>,
    s3: S3Source,
}

/// Build a Bedrock control-plane URL. Callers pass paths with a
/// leading slash ("/model-invocation-job"); the slash between host
/// and path must survive — dropping it yields
/// "...amazonaws.commodel-invocation-job", which never resolves.
fn control_plane_url_for(region: &str, path: &str) -> String {
    format!(
        "https://bedrock.{}.amazonaws.com/{}",
        region,
        path.trim_start_matches('/')
    )
}

impl BatchClient {
    pub fn new(config: &BedrockBatchConfig, s3: S3Source) -> Result<Self> {
        let role_arn = config.role_arn.clone().ok_or_else(|| {
            Error::Config(
                "Bedrock batch is unconfigured: set LEGAL_RAG_BATCH_ROLE_ARN \
                 to the IAM role Bedrock assumes for batch jobs"
                    .to_string(),
            )
        })?;
        Ok(Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("reqwest client builds"),
            region: config.region.clone(),
            model_id: config.model_id.clone(),
            role_arn,
            input_bucket: config.input_bucket.clone(),
            input_prefix: config.input_prefix.clone(),
            output_bucket: config.output_bucket.clone(),
            output_prefix: config.output_prefix.clone(),
            job_name_prefix: config.job_name_prefix.clone(),
            reasoning_effort: ReasoningEffort::from_env_str(&config.reasoning_effort),
            // gpt-oss bills reasoning as output tokens and a
            // whole-document augment reply scales with chunk count;
            // 2000 truncated both. 16000 covers large documents at
            // low reasoning effort.
            max_tokens: 16000,
            creds: Arc::new(CredentialCache::new(&config.region)),
            s3,
        })
    }

    /// Cap on generated tokens per record (mirrors the live client's
    /// 2000-token cap so JSON extraction output is not truncated).
    pub fn with_max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = n;
        self
    }

    fn control_plane_url(&self, path: &str) -> String {
        control_plane_url_for(&self.region, path)
    }

    /// Sign + send a control-plane request, returning the parsed JSON
    /// body. `service` is always `bedrock` for these calls.
    async fn signed_json(
        &self,
        method: &str,
        url: &str,
        body: Vec<u8>,
    ) -> Result<serde_json::Value> {
        let creds = self.creds.credentials().await?;
        let headers =
            bedrock_signing_headers(method, url, &body, &creds, &self.region, "bedrock")?;
        let mut rb = self
            .client
            .request(
                method
                    .parse()
                    .map_err(|e| Error::Config(format!("bad batch HTTP method: {e}")))?,
                url,
            )
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(body);
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| Error::Upstream(format!("bedrock batch request failed: {e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::Upstream(format!("bedrock batch read failed: {e}")))?;
        if !status.is_success() {
            return Err(Error::Upstream(format!(
                "bedrock batch request failed ({status}): {text}"
            )));
        }
        serde_json::from_str(&text)
            .map_err(|e| Error::Upstream(format!("bad bedrock batch response: {e}")))
    }

    /// Submit a batch job for the given input S3 URI; returns the job ARN.
    pub async fn create_job(
        &self,
        job_name: &str,
        input_s3_uri: &str,
        output_s3_uri: &str,
    ) -> Result<String> {
        let url = self.control_plane_url("/model-invocation-job");
        let body = serde_json::json!({
            "jobName": job_name,
            "modelId": self.model_id,
            "roleArn": self.role_arn,
            "inputDataConfig": {"s3InputDataConfig": {"s3Uri": input_s3_uri}},
            "outputDataConfig": {"s3OutputDataConfig": {"s3Uri": output_s3_uri}},
        });
        let body = serde_json::to_vec(&body)
            .map_err(|e| Error::Upstream(format!("batch create encode failed: {e}")))?;
        let v = self.signed_json("POST", &url, body).await?;
        let parsed: CreateJobResponse = serde_json::from_value(v)
            .map_err(|e| Error::Upstream(format!("bad batch create response: {e}")))?;
        info!(job_arn = %parsed.job_arn, job_name = %job_name, "bedrock batch job created");
        Ok(parsed.job_arn)
    }

    /// Fetch a job's status. The ARN is percent-encoded into the path
    /// (a job ARN contains `:` and `/`).
    pub async fn get_job(&self, job_arn: &str) -> Result<(BatchJobStatus, Option<String>)> {
        let encoded = percent_encode_path_segment(job_arn);
        let url = self.control_plane_url(&format!("/model-invocation-job/{encoded}"));
        let v = self.signed_json("GET", &url, Vec::new()).await?;
        let parsed: GetJobResponse = serde_json::from_value(v)
            .map_err(|e| Error::Upstream(format!("bad batch status response: {e}")))?;
        Ok((
            BatchJobStatus::from_str(&parsed.status),
            parsed.status_details,
        ))
    }

    /// Poll until the job reaches a terminal status (or the deadline
    /// passes). Returns the final status + details.
    pub async fn poll_job(
        &self,
        job_arn: &str,
        poll_interval: std::time::Duration,
        timeout: std::time::Duration,
    ) -> Result<(BatchJobStatus, Option<String>)> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let (status, details) = self.get_job(job_arn).await?;
            if status.is_terminal() {
                return Ok((status, details));
            }
            if std::time::Instant::now() + poll_interval > deadline {
                return Err(Error::Upstream(format!(
                    "bedrock batch job {job_arn} did not finish within {timeout:?} (last status: {status:?})"
                )));
            }
            tokio::time::sleep(poll_interval).await;
        }
    }

    /// Run one batch end-to-end: upload the input JSONL, create the
    /// job, poll to completion, download + parse the outputs.
    /// `job_suffix` is the run's unique suffix (the caller typically
    /// passes a timestamp); the full job name is
    /// `{job_name_prefix}-{job_suffix}`, the input object is
    /// `{input_prefix}{job_name}.jsonl` and outputs land under
    /// `{output_prefix}{job_name}/`.
    pub async fn run_batch(
        &self,
        jobs: &[BatchLlmJob],
        job_suffix: &str,
    ) -> Result<BatchRunReport> {
        if jobs.is_empty() {
            return Ok(BatchRunReport::default());
        }
        let job_name = format!("{}-{}", self.job_name_prefix, job_suffix);
        let all_jobs = pad_to_minimum(jobs);
        if all_jobs.len() > jobs.len() {
            info!(
                real = jobs.len(),
                padded_to = all_jobs.len(),
                "bedrock batch padded to the 100-record minimum"
            );
        }
        let input_jsonl = build_input_jsonl(&all_jobs, self.reasoning_effort, self.max_tokens)?;
        let input_key = format!("{}{}.jsonl", self.input_prefix, job_name);
        self.s3
            .with_bucket(&self.input_bucket)
            .put(&input_key, input_jsonl.into_bytes())
            .await?;
        let input_s3_uri = format!("s3://{}/{}", self.input_bucket, input_key);
        let output_prefix = format!("{}{}/", self.output_prefix, job_name);
        let output_s3_uri = format!("s3://{}/{}", self.output_bucket, output_prefix);
        let job_arn = self.create_job(&job_name, &input_s3_uri, &output_s3_uri).await?;
        info!(job_arn = %job_arn, jobs = jobs.len(), "bedrock batch job submitted, polling");
        let (status, details) = self
            .poll_job(
                &job_arn,
                std::time::Duration::from_secs(60),
                std::time::Duration::from_secs(24 * 3600),
            )
            .await?;
        if !status.is_success() {
            return Err(Error::Upstream(format!(
                "bedrock batch job {job_arn} ended {status:?}: {}",
                details.unwrap_or_default()
            )));
        }
        // Outputs land under the job's output prefix as .jsonl files.
        let s3_out = self.s3.with_bucket(&self.output_bucket);
        let keys = s3_out.list_keys(&output_prefix).await?;
        let mut outputs: Vec<BatchOutput> = Vec::new();
        for key in keys {
            if !(key.ends_with(".jsonl") || key.ends_with(".jsonl.out")) {
                continue;
            }
            let bytes = s3_out.download(&key).await?;
            let text = String::from_utf8_lossy(&bytes);
            outputs.extend(parse_output_jsonl(&text));
        }
        outputs.retain(|o| !o.record_id.starts_with(PAD_RECORD_PREFIX));
        let succeeded = outputs.iter().filter(|o| o.error.is_none()).count();
        if succeeded == 0 && !jobs.is_empty() {
            // A job can "Complete" with every record errored (e.g. a
            // request-shape rejection). That is a driver failure,
            // not a result: surface it so the caller falls back to
            // the live path instead of silently indexing without
            // graph/augment.
            let first_error = outputs
                .iter()
                .find_map(|o| o.error.clone())
                .unwrap_or_default();
            return Err(Error::Upstream(format!(
                "bedrock batch job {job_arn} completed with 0 successful records; first error: {first_error}"
            )));
        }
        let failed = outputs.len() - succeeded;
        let input_tokens = outputs.iter().map(|o| o.input_tokens).sum();
        let output_tokens = outputs.iter().map(|o| o.output_tokens).sum();
        Ok(BatchRunReport {
            job_arn,
            status: format!("{status:?}"),
            submitted: jobs.len(),
            succeeded,
            failed,
            input_tokens,
            output_tokens,
            outputs,
        })
    }
}

/// Apply batch outputs to one document: upsert the graph
/// entities/relations into the graph store and stamp the augment
/// keywords/questions onto the chunk records (the same mapping the
/// live path uses). `jobs` is the job list the outputs belong to;
/// outputs are matched by record id. Returns the apply report
/// including the auxiliary question texts for the caller to embed.
pub async fn apply_batch_results(
    graph: &dyn GraphStore,
    records: &mut [ChunkRecord],
    jobs: &[BatchLlmJob],
    outputs: &[BatchOutput],
) -> Result<BatchApplyReport> {
    let mut report = BatchApplyReport::default();
    // Data-integrity guard: 100-record padding is marked with
    // PAD_RECORD_PREFIX and must never create stored chunks,
    // vectors, or graph records. run_batch already drops pad
    // outputs; this apply-side filter keeps the invariant local to
    // the code that writes graph and chunk records.
    let by_id: std::collections::HashMap<&str, &BatchOutput> = outputs
        .iter()
        .filter(|o| !o.record_id.starts_with(PAD_RECORD_PREFIX))
        .map(|o| (o.record_id.as_str(), o))
        .collect();
    for job in jobs {
        if job.record_id.starts_with(PAD_RECORD_PREFIX) {
            continue;
        }
        let Some(output) = by_id.get(job.record_id.as_str()) else {
            warn!(record_id = %job.record_id, "batch output missing for job");
            match job.kind {
                BatchJobKind::Augment => report.augment_failed += 1,
                BatchJobKind::Graph => report.graph_failed_chunks += 1,
            }
            continue;
        };
        let Some(text) = output.text.as_deref() else {
            warn!(record_id = %job.record_id, error = ?output.error, "batch record errored");
            match job.kind {
                BatchJobKind::Augment => report.augment_failed += 1,
                BatchJobKind::Graph => report.graph_failed_chunks += 1,
            }
            continue;
        };
        match job.kind {
            BatchJobKind::Augment => {
                match crate::graph::parse_llm_json::<Vec<AugmentItem>>(text) {
                    Some(items) => {
                        // Same stamping as the live path: per parent
                        // chunk in order, keywords + questions into
                        // metadata, questions collected as aux texts.
                        for (i, parent) in records.iter_mut().enumerate() {
                            let Some(item) = items.get(i) else { continue };
                            if !item.keywords.is_empty() {
                                parent
                                    .metadata
                                    .insert("aug_keywords".to_string(), item.keywords.join(", "));
                            }
                            if !item.questions.is_empty() {
                                let joined = item.questions.join(" ;; ");
                                parent.metadata.insert(
                                    "aug_questions".to_string(),
                                    joined.chars().take(1000).collect(),
                                );
                                for q in &item.questions {
                                    report.aux_texts.push(BatchAuxText {
                                        text: q.clone(),
                                        kind: "question".to_string(),
                                        source_id: parent.id.clone(),
                                    });
                                }
                            }
                            if !item.keywords.is_empty() {
                                report.aux_texts.push(BatchAuxText {
                                    text: item.keywords.join(" "),
                                    kind: "keywords".to_string(),
                                    source_id: parent.id.clone(),
                                });
                            }
                        }
                        report.augment_applied += 1;
                    }
                    None => {
                        warn!(record_id = %job.record_id, "batch augment parse failed");
                        report.augment_failed += 1;
                    }
                }
            }
            BatchJobKind::Graph => {
                let chunk_id = job.chunk_id.clone().unwrap_or_else(|| {
                    job.chunk_ordinal
                        .map(|o| format!("{}#{}", job.doc_id, o))
                        .unwrap_or_default()
                });
                match parse_extraction(text) {
                    Some(parsed) => {
                        let (entities, relations) =
                            extraction_to_elements(parsed, &chunk_id);
                        report.entities += entities.len();
                        report.relations += relations.len();
                        if !entities.is_empty() {
                            graph.upsert_entities(entities).await?;
                        }
                        if !relations.is_empty() {
                            graph.upsert_relations(relations).await?;
                        }
                        report.graph_applied_chunks += 1;
                    }
                    None => {
                        warn!(record_id = %job.record_id, "batch graph parse failed");
                        report.graph_failed_chunks += 1;
                    }
                }
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    #[test]
    fn pad_to_minimum_pads_small_batches() {
        let jobs = vec![BatchLlmJob {
            record_id: "doc-x-augment".to_string(),
            kind: BatchJobKind::Augment,
            doc_id: "x".to_string(),
            chunk_ordinal: None,
            chunk_id: None,
            system: "s".to_string(),
            user: "u".to_string(),
        }];
        let padded = pad_to_minimum(&jobs);
        assert_eq!(padded.len(), BATCH_MIN_RECORDS);
        assert_eq!(padded[0].record_id, "doc-x-augment");
        assert!(padded[1..]
            .iter()
            .all(|j| j.record_id.starts_with(PAD_RECORD_PREFIX)));
    }

    #[test]
    fn pad_to_minimum_leaves_large_batches_alone() {
        let jobs: Vec<BatchLlmJob> = (0..150)
            .map(|i| BatchLlmJob {
                record_id: format!("doc-x-chunk-{i}-graph"),
                kind: BatchJobKind::Graph,
                doc_id: "x".to_string(),
                chunk_ordinal: Some(i),
                chunk_id: None,
                system: "s".to_string(),
                user: "u".to_string(),
            })
            .collect();
        let padded = pad_to_minimum(&jobs);
        assert_eq!(padded.len(), 150);
        assert!(padded
            .iter()
            .all(|j| !j.record_id.starts_with(PAD_RECORD_PREFIX)));
    }

    use super::*;
    use crate::graph::InMemoryGraphStore;

    fn test_chunks() -> Vec<ChunkRecord> {
        vec![
            ChunkRecord {
                id: "c0".into(),
                doc_id: "d1".into(),
                ordinal: 0,
                text: "Acme pays Beta.".into(),
                embedding: vec![],
                metadata: Default::default(),
            },
            ChunkRecord {
                id: "c1".into(),
                doc_id: "d1".into(),
                ordinal: 1,
                text: "Section 86 saves other laws.".into(),
                embedding: vec![],
                metadata: Default::default(),
            },
        ]
    }

    #[test]
    fn batch_jobs_are_one_augment_plus_one_graph_per_chunk() {
        let chunks = test_chunks();
        let jobs = build_batch_jobs("d1", Some("t"), &chunks);
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[0].kind, BatchJobKind::Augment);
        assert_eq!(jobs[0].record_id, "doc-d1-augment");
        assert_eq!(jobs[1].kind, BatchJobKind::Graph);
        assert_eq!(jobs[1].record_id, "doc-d1-chunk-0-graph");
        assert_eq!(jobs[1].chunk_id.as_deref(), Some("c0"));
        assert_eq!(jobs[2].record_id, "doc-d1-chunk-1-graph");
        // The augment job carries the same prompt the live path sends.
        assert!(jobs[0].user.contains("[0] Acme pays Beta."));
        assert!(jobs[1].user.contains("Acme pays Beta."));
    }

    #[test]
    fn control_plane_url_keeps_slash_between_host_and_path() {
        // Regression: trim_start_matches('/') without re-adding the slash
        // produced "...amazonaws.commodel-invocation-job", which can
        // never reach Bedrock. Callers pass "/model-invocation-job".
        assert_eq!(
            control_plane_url_for("ap-south-1", "/model-invocation-job"),
            "https://bedrock.ap-south-1.amazonaws.com/model-invocation-job"
        );
        assert_eq!(
            control_plane_url_for("ap-south-1", "model-invocation-job/abc"),
            "https://bedrock.ap-south-1.amazonaws.com/model-invocation-job/abc"
        );
    }

    #[test]
    fn record_ids_sanitize_unsafe_characters() {
        assert_eq!(sanitize_record_id("doc-a/b:c augment"), "doc-a-b-c-augment");
        assert_eq!(sanitize_record_id("doc-abc-123_def"), "doc-abc-123_def");
    }

    #[test]
    fn input_jsonl_is_openai_shaped_with_low_reasoning() {
        let chunks = test_chunks();
        let jobs = build_batch_jobs("d1", None, &chunks);
        let jsonl = build_input_jsonl(&jobs, ReasoningEffort::Low, 2000).unwrap();
        let lines: Vec<&str> = jsonl.lines().collect();
        assert_eq!(lines.len(), 3);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["recordId"], "doc-d1-augment");
        let input = &first["modelInput"];
        // OpenAI chat-completions shape: system + user messages with
        // plain-string content (the gpt-oss batch deserializer
        // rejects Converse content parts).
        assert_eq!(input["messages"][0]["role"], "system");
        assert!(input["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("JSON array"));
        assert_eq!(input["messages"][1]["role"], "user");
        assert!(input["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("[0] Acme pays Beta."));
        assert_eq!(input["max_tokens"], 2000);
        // f32 0.1 serializes as 0.10000000149011612; compare loosely.
        let temp = input["temperature"]
            .as_f64()
            .expect("temperature is a number");
        assert!((temp - 0.1).abs() < 1e-6, "temperature {temp}");
        assert_eq!(input["reasoning_effort"], "low");
        assert!(input.get("inferenceConfig").is_none());
        assert!(input.get("model").is_none());
    }

    #[test]
    fn output_jsonl_parses_openai_outputs_errors_and_converse_fallback() {
        let text = concat!(
            "{\"recordId\":\"doc-d1-augment\",\"modelOutput\":{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"[{\\\"keywords\\\":[\\\"a\\\"]}]\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}}\n",
            "{\"recordId\":\"doc-d1-chunk-0-graph\",\"error\":{\"errorCode\":400,\"errorMessage\":\"bad input\"}}\n",
            "not json at all\n",
            "{\"recordId\":\"doc-d1-chunk-1-graph\",\"modelOutput\":{\"output\":{\"message\":{\"role\":\"assistant\",\"content\":[{\"text\":\"part1 \"},{\"text\":\"part2\"}]}}}}\n",
        );
        let outputs = parse_output_jsonl(text);
        assert_eq!(outputs.len(), 3);
        assert_eq!(outputs[0].record_id, "doc-d1-augment");
        assert_eq!(outputs[0].text.as_deref(), Some("[{\"keywords\":[\"a\"]}]"));
        assert_eq!(outputs[0].input_tokens, 10);
        assert_eq!(outputs[0].output_tokens, 5);
        assert!(outputs[1].error.is_some());
        assert_eq!(outputs[1].text, None);
        // Converse fallback: multi-part content joins in order.
        assert_eq!(outputs[2].text.as_deref(), Some("part1 part2"));
    }

    #[test]
    fn job_statuses_classify_terminal_and_success() {
        assert!(!BatchJobStatus::from_str("InProgress").is_terminal());
        assert!(!BatchJobStatus::from_str("Submitted").is_terminal());
        assert!(BatchJobStatus::from_str("Completed").is_terminal());
        assert!(BatchJobStatus::from_str("Completed").is_success());
        assert!(BatchJobStatus::from_str("PartiallyCompleted").is_terminal());
        assert!(BatchJobStatus::from_str("PartiallyCompleted").is_success());
        assert!(BatchJobStatus::from_str("Failed").is_terminal());
        assert!(!BatchJobStatus::from_str("Failed").is_success());
        assert_eq!(
            BatchJobStatus::from_str("Weird"),
            BatchJobStatus::Unknown("Weird".to_string())
        );
    }

    #[tokio::test]
    async fn apply_routes_augment_and_graph_to_the_same_mapping_as_live() {
        let graph = InMemoryGraphStore::new();
        let mut records = test_chunks();
        let jobs = build_batch_jobs("d1", Some("t"), &records);
        let outputs = vec![
            BatchOutput {
                record_id: "doc-d1-augment".into(),
                text: Some(
                    r#"[{"keywords":["acme","beta"],"questions":["Who pays whom?"]},{"keywords":["section 86"],"questions":[]}]"#.to_string(),
                ),
                error: None,
                input_tokens: 0,
                output_tokens: 0,
            },
            BatchOutput {
                record_id: "doc-d1-chunk-0-graph".into(),
                text: Some(
                    r#"{"entities":[{"name":"Acme","kind":"party","description":"buyer"}],"relations":[{"from":"Acme","to":"Beta","description":"pays"}]}"#.to_string(),
                ),
                error: None,
                input_tokens: 0,
                output_tokens: 0,
            },
            BatchOutput {
                record_id: "doc-d1-chunk-1-graph".into(),
                text: Some(r#"{"entities":[],"relations":[]}"#.to_string()),
                error: None,
                input_tokens: 0,
                output_tokens: 0,
            },
        ];
        let report = apply_batch_results(&graph, &mut records, &jobs, &outputs)
            .await
            .unwrap();
        assert_eq!(report.augment_applied, 1);
        assert_eq!(report.augment_failed, 0);
        assert_eq!(report.graph_applied_chunks, 2);
        assert_eq!(report.entities, 1);
        assert_eq!(report.relations, 1);
        assert_eq!(
            report.aux_texts,
            vec![
                BatchAuxText {
                    text: "Who pays whom?".to_string(),
                    kind: "question".to_string(),
                    source_id: "c0".to_string(),
                },
                BatchAuxText {
                    text: "acme beta".to_string(),
                    kind: "keywords".to_string(),
                    source_id: "c0".to_string(),
                },
                BatchAuxText {
                    text: "section 86".to_string(),
                    kind: "keywords".to_string(),
                    source_id: "c1".to_string(),
                },
            ]
        );
        assert_eq!(
            records[0].metadata.get("aug_keywords").map(String::as_str),
            Some("acme, beta")
        );
        assert_eq!(graph.entity_count().await, 1);
        assert_eq!(graph.relation_count().await, 1);
    }

    #[tokio::test]
    async fn apply_counts_missing_and_errored_outputs_as_failures() {
        let graph = InMemoryGraphStore::new();
        let mut records = test_chunks();
        let jobs = build_batch_jobs("d1", None, &records);
        // Only the augment output arrives, and it is unparseable.
        let outputs = vec![BatchOutput {
            record_id: "doc-d1-augment".into(),
            text: Some("not json".into()),
            error: None,
            input_tokens: 0,
            output_tokens: 0,
        }];
        let report = apply_batch_results(&graph, &mut records, &jobs, &outputs)
            .await
            .unwrap();
        assert_eq!(report.augment_applied, 0);
        assert_eq!(report.augment_failed, 1);
        assert_eq!(report.graph_applied_chunks, 0);
        assert_eq!(report.graph_failed_chunks, 2);
        assert_eq!(graph.entity_count().await, 0);
    }

    #[tokio::test]
    async fn apply_discards_padding_outputs() {
        let graph = InMemoryGraphStore::new();
        let mut records = test_chunks();
        let jobs = build_batch_jobs("d1", Some("t"), &records);
        let outputs = vec![
            BatchOutput {
                record_id: format!("{PAD_RECORD_PREFIX}0"),
                text: Some(
                    r#"{"entities":[{"name":"PadEntity","kind":"party","description":"filler"}],"relations":[]}"#
                        .to_string(),
                ),
                error: None,
                input_tokens: 0,
                output_tokens: 0,
            },
            BatchOutput {
                record_id: "doc-d1-chunk-0-graph".into(),
                text: Some(
                    r#"{"entities":[{"name":"Acme","kind":"party","description":"buyer"}],"relations":[]}"#
                        .to_string(),
                ),
                error: None,
                input_tokens: 0,
                output_tokens: 0,
            },
        ];
        let report = apply_batch_results(&graph, &mut records, &jobs, &outputs)
            .await
            .unwrap();
        // Only the real graph record applies; the pad output is inert.
        assert_eq!(report.graph_applied_chunks, 1);
        assert_eq!(report.entities, 1);
        assert_eq!(graph.entity_count().await, 1);
    }
}
