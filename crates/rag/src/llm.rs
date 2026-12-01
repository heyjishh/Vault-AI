//! LLM clients: OpenAI-compatible chat completions + mock.

use async_trait::async_trait;
use legal_rag_common::{Error, LlmProvider, Result};
use serde::{Deserialize, Serialize};

use crate::bedrock::{BedrockLlm, ReasoningEffort};

/// Callback receiving generated text chunks during streaming.
pub type ChunkSink<'a> = dyn FnMut(&str) + Send + 'a;

/// Text generation backend.
#[async_trait]
pub trait LlmClient: Send + Sync {
    async fn complete(&self, system: &str, user: &str) -> Result<String>;

    /// Streaming completion: forwards text chunks to `sink` as they are
    /// generated and returns the full assembled text. Default: one chunk.
    async fn complete_stream(
        &self,
        system: &str,
        user: &str,
        sink: &mut ChunkSink<'_>,
    ) -> Result<String> {
        let full = self.complete(system, user).await?;
        if !full.is_empty() {
            sink(&full);
        }
        Ok(full)
    }

    /// Completion that asks the provider to return a JSON object
    /// (structured output, e.g. `response_format: json_object` on
    /// providers that support it). Default: plain `complete()` —
    /// providers without a JSON mode just answer the prompt, and the
    /// callers' tolerant JSON parse handles the rest. The graph
    /// extractor uses this so Bedrock can enforce a JSON object for
    /// the entity/relation schema.
    async fn complete_json(&self, system: &str, user: &str) -> Result<String> {
        self.complete(system, user).await
    }
}

/// Word-sized reveal chunks for an already-complete answer: the one
/// chunking rule shared by every path that replays a finished answer
/// to a streaming client (semantic-cache hits, verified annotations,
/// and the non-streaming fallback in [`generate_with_fallback`]).
/// Splitting inclusively on spaces keeps each chunk a whole word plus
/// its trailing space, so concatenated chunks reproduce the answer
/// byte-for-byte.
pub fn answer_chunks(text: &str) -> impl Iterator<Item = &str> + '_ {
    text.split_inclusive(' ').filter(|c| !c.is_empty())
}

/// Streaming generation with a non-streaming safety net (Piece 23).
///
/// Some providers answer the plain completion call correctly but
/// cannot serve the streaming variant — the Gemini web bridge is the
/// observed case: its stream yields no content at all, so a streaming
/// Ask died after the sources with "llm stream returned no content"
/// and zero answer text, while the blocking endpoint answered the
/// same question fine. Generation therefore tries the stream first
/// (real token-by-token delivery where the provider supports it) and,
/// when the stream errors or produces no text, falls back to
/// `complete()` with the same prompt and reveals the returned answer
/// in word chunks, so the client still receives deltas and the
/// caller's normal completion path (audit, metering, Done). Only
/// when both calls fail does the error propagate.
///
/// Caveat: if a stream dies *mid*-answer, chunks already delivered
/// stay delivered and the fallback re-reveals the full answer after
/// them; the client's final render comes from the completed-answer
/// event, which carries the authoritative text.
pub async fn generate_with_fallback(
    llm: &dyn LlmClient,
    system: &str,
    user: &str,
    sink: &mut ChunkSink<'_>,
) -> Result<String> {
    match llm.complete_stream(system, user, sink).await {
        Ok(text) if !text.trim().is_empty() => Ok(text),
        Ok(_) => {
            tracing::warn!(
                "streaming generation produced no content; falling back to non-streaming completion"
            );
            reveal_completion(llm, system, user, sink).await
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "streaming generation failed; falling back to non-streaming completion"
            );
            reveal_completion(llm, system, user, sink).await
        }
    }
}

/// The fallback half of [`generate_with_fallback`]: one blocking
/// completion, revealed to the sink in [`answer_chunks`]. An empty
/// completion is an upstream failure, never an empty success — the
/// caller must end in an error state, not a blank answer.
async fn reveal_completion(
    llm: &dyn LlmClient,
    system: &str,
    user: &str,
    sink: &mut ChunkSink<'_>,
) -> Result<String> {
    let full = llm.complete(system, user).await?;
    if full.trim().is_empty() {
        return Err(Error::Upstream("llm returned no content".into()));
    }
    for chunk in answer_chunks(&full) {
        sink(chunk);
    }
    Ok(full)
}

/// Whole-output provider failure pages, lowercased. Web-backed model
/// bridges return their failure page as an ordinary HTTP 200 completion
/// (the Gemini web bridge behind the test instance is the observed
/// case: a transient Gemini failure arrives as the assistant text
/// "Sorry, something went wrong. Please try your request again.").
/// Nothing in that text marks it as an error — it must be recognised
/// here, at the provider boundary, or it is indistinguishable from a
/// real answer and every downstream cache will store and re-serve it
/// as one (Piece 14, pinned live 2026-10-29: an Interact chat's
/// one-off bridge failure was cached and replayed in 0s forever).
/// The Gemini web UI has more than one failure page: Piece 15 (same
/// evening) caught a second variant — "I seem to be encountering an
/// error. Can I try something else for you?" — served as an Ask answer
/// and cached the same way. The list below covers both observed pages
/// plus the UI's other known failure phrasings; each entry is a full
/// opening phrase, not a lone keyword, so genuine prose that merely
/// mentions a failure cannot match (the ≤200-char whole-output cap in
/// `is_failure_output` is the second guard).
const FAILURE_OUTPUT_PREFIXES: &[&str] = &[
    // Observed on :3001 (Piece 14).
    "sorry, something went wrong",
    // Observed on :3001 (Piece 15): Gemini's could-not-generate page.
    "i seem to be encountering an error",
    "sorry, i seem to be encountering an error",
    // Gemini web's generic failure pages (same UI family). The
    // trouble page is keyed on its connection-specific opening —
    // a bare "I'm having trouble…" is NOT used, because a genuine
    // short answer can plausibly open that way ("I'm having trouble
    // locating any royalty clause…") and must never be eaten.
    "something went wrong. please try again",
    "something went wrong. try again",
    "i'm having trouble connecting",
    "i am having trouble connecting",
];

/// True when a completion is a provider failure page rather than a
/// generated answer. Deliberately conservative: the ENTIRE trimmed
/// output must be short (≤ 200 chars) and begin with a known failure
/// prefix — a genuine answer that merely discusses a failure, or
/// quotes one inside a longer analysis, never matches.
pub fn is_failure_output(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.chars().count() > 200 {
        return false;
    }
    let lower = t.to_lowercase();
    FAILURE_OUTPUT_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// The error a failure page becomes: an upstream failure, so callers
/// surface an honest error status and a retry reaches the provider.
/// (The wording deliberately contains no HTTP status code —
/// `retry_upstream` pattern-matches codes in error text, and a
/// failure page is not a retryable HTTP transient at this layer.)
pub(crate) fn failure_output_error() -> Error {
    Error::Upstream(
        "llm provider returned a failure message instead of a completion".into(),
    )
}

/// Retry an upstream call on 429 / transient 5xx with exponential backoff.
/// Mistral's test/free tiers rate-limit aggressively, so this is essential.
pub(crate) async fn retry_upstream<T, F, Fut>(op: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut delay_ms: u64 = 2000;
    for attempt in 1..=4 {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                let msg = e.to_string();
                let retryable = ["429", "500", "502", "503", "504"]
                    .iter()
                    .any(|code| msg.contains(code));
                if !retryable || attempt == 4 {
                    return Err(e);
                }
                tracing::warn!(attempt, delay_ms, error = %msg, "upstream busy; backing off");
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                delay_ms *= 3;
            }
        }
    }
    unreachable!("retry loop always returns")
}

#[derive(Serialize)]
pub(crate) struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Serialize)]
pub(crate) struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    stream: bool,
    /// Reasoning effort for reasoning models (`low` | `medium` |
    /// `high`). gpt-oss bills reasoning as output tokens; ingest
    /// batch calls use `low`. Omitted for providers that don't use it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<String>,
    /// Structured-output request, e.g. `{"type": "json_object"}`.
    /// Omitted unless the client asked for JSON mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) response_format: Option<serde_json::Value>,
}

impl<'a> ChatRequest<'a> {
    pub(crate) fn new(
        model: &'a str,
        system: &'a str,
        user: &'a str,
        temperature: f32,
        max_tokens: Option<u32>,
        stream: bool,
    ) -> Self {
        Self {
            model,
            messages: vec![
                ChatMessage { role: "system", content: system },
                ChatMessage { role: "user", content: user },
            ],
            temperature,
            max_tokens,
            stream,
            reasoning_effort: None,
            response_format: None,
        }
    }
}

/// One chat-completions response: shared by the OpenAI-compatible
/// client and the Bedrock client (same wire shape).
#[derive(Deserialize)]
pub(crate) struct ChatResponse {
    choices: Vec<ChatChoice>,
    usage: Option<ChatUsage>,
}

#[derive(Deserialize, Clone, Copy)]
struct ChatUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessageContent,
}

#[derive(Deserialize)]
struct ChatMessageContent {
    content: Option<String>,
}

/// OpenAI-compatible `/chat/completions` endpoint (OpenAI, Azure, Ollama,
/// vLLM, Cloudflare Workers AI...).
pub struct OpenAiLlm {
    client: reqwest::Client,
    url: String,
    api_key: Option<String>,
    model: String,
    max_tokens: Option<u32>,
}

impl OpenAiLlm {
    pub fn new(url: &str, api_key: Option<&str>, model: &str) -> Self {
        Self {
            // Bounded client: an unbounded reqwest client lets a hung or
            // rate-limited provider stall query preparation and generation
            // indefinitely (observed live 2026-12-02: Knowledge queries
            // hanging past the proxy timeout). Prep-path calls add tighter
            // per-call timeouts at their call sites.
            client: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            url: url.to_string(),
            api_key: api_key.map(|s| s.to_string()),
            model: model.to_string(),
            max_tokens: None,
        }
    }

    /// Cap on generated tokens (important: some providers default to tiny
    /// limits that truncate JSON extraction output mid-string).
    pub fn with_max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = Some(n);
        self
    }
}

#[async_trait]
impl LlmClient for OpenAiLlm {
    async fn complete(&self, system: &str, user: &str) -> Result<String> {
        let est_prompt = crate::usage::estimate_tokens(system) + crate::usage::estimate_tokens(user);
        retry_upstream(|| async {
            let mut req = self
                .client
                .post(&self.url)
                .json(&ChatRequest::new(&self.model, system, user, 0.1, self.max_tokens, false));
            if let Some(key) = &self.api_key {
                req = req.bearer_auth(key);
            }
            let resp: ChatResponse = req
                .send()
                .await
                .map_err(|e| Error::Upstream(format!("llm request failed: {e}")))?
                .error_for_status()
                .map_err(|e| Error::Upstream(format!("llm request failed: {e}")))?
                .json()
                .await
                .map_err(|e| Error::Upstream(format!("bad llm response: {e}")))?;
            handle_chat_response(resp, est_prompt)
        })
        .await
    }

    /// Real token streaming over the provider's SSE channel: each generated
    /// chunk is forwarded to `sink` the moment it arrives, so the UI can
    /// render word-by-word with no perceived latency.
    async fn complete_stream(
        &self,
        system: &str,
        user: &str,
        sink: &mut ChunkSink<'_>,
    ) -> Result<String> {
        let est_prompt = crate::usage::estimate_tokens(system) + crate::usage::estimate_tokens(user);
        let mut req = self
            .client
            .post(&self.url)
            .json(&ChatRequest::new(&self.model, system, user, 0.1, self.max_tokens, true));
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Upstream(format!("llm stream request failed: {e}")))?
            .error_for_status()
            .map_err(|e| Error::Upstream(format!("llm stream request failed: {e}")))?;
        read_sse_chat_stream(resp, est_prompt, sink).await
    }
}

/// Shared chat-completions response handling for the OpenAI-compatible
/// clients (plain OpenAI + Bedrock): a provider failure page delivered
/// as HTTP 200 content is a failure, not a completion (see
/// [`is_failure_output`]) — never meter it, cache it, or serve it as
/// an answer. Metering: provider-reported usage wins; estimate otherwise.
pub(crate) fn handle_chat_response(resp: ChatResponse, est_prompt: u64) -> Result<String> {
    let usage = resp.usage;
    let content = resp
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .ok_or_else(|| Error::Upstream("llm returned no content".into()))?;
    if is_failure_output(&content) {
        return Err(failure_output_error());
    }
    match usage {
        Some(u) => crate::usage::record_llm(u.prompt_tokens, u.completion_tokens),
        None => crate::usage::record_llm(est_prompt, crate::usage::estimate_tokens(&content)),
    }
    Ok(content)
}

/// Drain an SSE chat-completions stream (`data: {...}` lines ending in
/// `data: [DONE]`), forwarding each content delta to `sink` as it
/// arrives. Shared by the OpenAI-compatible clients; the Bedrock
/// client signs the same shape of request and reads the same stream.
pub(crate) async fn read_sse_chat_stream(
    resp: reqwest::Response,
    est_prompt: u64,
    sink: &mut ChunkSink<'_>,
) -> Result<String> {
    use futures::StreamExt as _;

    let mut stream = resp.bytes_stream();
    let mut buffer = String::new();
    let mut full = String::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| Error::Upstream(format!("llm stream read failed: {e}")))?;
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        // SSE events are newline-delimited; process complete lines only.
        while let Some(nl) = buffer.find('\n') {
            let line: String = buffer.drain(..=nl).collect();
            let line = line.trim();
            let Some(payload) = line.strip_prefix("data:") else { continue };
            let payload = payload.trim();
            if payload == "[DONE]" {
                crate::usage::record_llm(est_prompt, crate::usage::estimate_tokens(&full));
                return finish_stream(full);
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else { continue };
            if let Some(delta) = v
                .pointer("/choices/0/delta/content")
                .and_then(|c| c.as_str())
            {
                if !delta.is_empty() {
                    full.push_str(delta);
                    sink(delta);
                }
            }
        }
    }
    crate::usage::record_llm(est_prompt, crate::usage::estimate_tokens(&full));
    finish_stream(full)
}

fn finish_stream(full: String) -> Result<String> {
    if full.is_empty() {
        Err(Error::Upstream("llm stream returned no content".into()))
    } else if is_failure_output(&full) {
        // A streamed provider failure page is a failure, not an
        // answer (see is_failure_output).
        Err(failure_output_error())
    } else {
        Ok(full)
    }
}

/// Fixed-response mock for tests and offline development.
/// An LLM client whose model can be swapped at runtime (admin
/// customization): delegates to the current inner client; `set_model`
/// rebuilds the client for the configured provider — an `OpenAiLlm`
/// against the same endpoint/key, or a `BedrockLlm` for the region —
/// with a new model id. In mock mode (no endpoint) swapping is refused
/// for the OpenAI-compatible path.
pub struct DynamicLlm {
    inner: std::sync::RwLock<std::sync::Arc<dyn LlmClient>>,
    endpoint: Option<(String, Option<String>)>,
    model: std::sync::RwLock<String>,
    /// Backend the inner client speaks (OpenAI-compatible or Bedrock).
    provider: LlmProvider,
    /// AWS region for the Bedrock backend.
    region: String,
    /// Reasoning effort for Bedrock reasoning models.
    reasoning_effort: ReasoningEffort,
}

impl DynamicLlm {
    pub fn new(
        inner: std::sync::Arc<dyn LlmClient>,
        url: Option<&str>,
        api_key: Option<&str>,
        model: &str,
    ) -> Self {
        Self::new_with_provider(
            inner,
            LlmProvider::OpenAi,
            url,
            api_key,
            "ap-south-1",
            ReasoningEffort::Medium,
            model,
        )
    }

    pub fn new_with_provider(
        inner: std::sync::Arc<dyn LlmClient>,
        provider: LlmProvider,
        url: Option<&str>,
        api_key: Option<&str>,
        region: &str,
        reasoning_effort: ReasoningEffort,
        model: &str,
    ) -> Self {
        Self {
            inner: std::sync::RwLock::new(inner),
            endpoint: url.map(|u| (u.to_string(), api_key.map(str::to_string))),
            model: std::sync::RwLock::new(model.to_string()),
            provider,
            region: region.to_string(),
            reasoning_effort,
        }
    }

    pub fn model(&self) -> String {
        self.model.read().unwrap().clone()
    }

    pub fn set_model(&self, model: &str) -> Result<()> {
        let client: std::sync::Arc<dyn LlmClient> = match self.provider {
            LlmProvider::Bedrock => std::sync::Arc::new(
                BedrockLlm::new(&self.region, model)
                    .with_reasoning_effort(self.reasoning_effort)
                    .with_max_tokens(2000),
            ),
            LlmProvider::OpenAi => {
                let (url, key) = self.endpoint.clone().ok_or_else(|| {
                    Error::BadRequest(
                        "model swapping is unavailable with the mock LLM".to_string(),
                    )
                })?;
                std::sync::Arc::new(
                    OpenAiLlm::new(&url, key.as_deref(), model).with_max_tokens(2000),
                )
            }
        };
        *self.inner.write().unwrap() = client;
        *self.model.write().unwrap() = model.to_string();
        Ok(())
    }
}

#[async_trait]
impl LlmClient for DynamicLlm {
    async fn complete(&self, system: &str, user: &str) -> Result<String> {
        let inner = self.inner.read().unwrap().clone();
        inner.complete(system, user).await
    }

    async fn complete_json(&self, system: &str, user: &str) -> Result<String> {
        // Delegate so a Bedrock inner keeps its structured-output mode.
        let inner = self.inner.read().unwrap().clone();
        inner.complete_json(system, user).await
    }

    async fn complete_stream(
        &self,
        system: &str,
        user: &str,
        sink: &mut ChunkSink<'_>,
    ) -> Result<String> {
        let inner = self.inner.read().unwrap().clone();
        inner.complete_stream(system, user, sink).await
    }
}

pub struct MockLlm {
    response: String,
}

impl MockLlm {
    pub fn new(response: &str) -> Self {
        Self { response: response.to_string() }
    }
}

#[async_trait]
impl LlmClient for MockLlm {
    async fn complete(&self, system: &str, user: &str) -> Result<String> {
        crate::usage::record_llm(
            crate::usage::estimate_tokens(system) + crate::usage::estimate_tokens(user),
            crate::usage::estimate_tokens(&self.response),
        );
        Ok(self.response.clone())
    }

    async fn complete_stream(
        &self,
        _system: &str,
        _user: &str,
        sink: &mut ChunkSink<'_>,
    ) -> Result<String> {
        // Emit word-chunks so the mock path exercises the same UI code.
        for chunk in answer_chunks(&self.response) {
            sink(chunk);
        }
        crate::usage::record_llm(
            crate::usage::estimate_tokens(&self.response) / 4,
            crate::usage::estimate_tokens(&self.response),
        );
        Ok(self.response.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_output_detects_the_bridge_failure_page() {
        // The exact text the Gemini web bridge delivered as a 200
        // completion on :3001 (2026-10-29), plus trivial variants.
        assert!(is_failure_output(
            "Sorry, something went wrong. Please try your request again."
        ));
        assert!(is_failure_output("  sorry, something went wrong\n"));
        assert!(is_failure_output("Sorry, something went wrong."));
    }

    #[test]
    fn failure_output_detects_the_second_bridge_failure_page() {
        // Piece 15: the exact text the Gemini web bridge delivered as
        // an Ask answer on :3001 (2026-10-29) and got cached — the
        // Piece 14 list missed it because it does not open with
        // "sorry".
        assert!(is_failure_output(
            "I seem to be encountering an error. Can I try something else for you?"
        ));
        assert!(is_failure_output(
            "  i seem to be encountering an error. can i try something else for you?\n"
        ));
        assert!(is_failure_output(
            "Sorry, I seem to be encountering an error."
        ));
        // The same UI's other failure phrasings.
        assert!(is_failure_output("Something went wrong. Please try again."));
        assert!(is_failure_output("Something went wrong. Try again later."));
        assert!(is_failure_output(
            "I'm having trouble connecting right now. Please try again later."
        ));
    }

    #[test]
    fn failure_output_ignores_genuine_answers() {
        assert!(!is_failure_output(""));
        assert!(!is_failure_output("   "));
        assert!(!is_failure_output("The notice period is 30 days [doc:0]."));
        // A longer answer that merely opens by discussing a failure
        // is an answer, not a failure page: the whole-output length
        // cap keeps it out.
        let long = format!(
            "Sorry, something went wrong in the transaction. {}",
            "The agreement provides a cure period and a termination right \
             for the non-defaulting party, exercisable on fifteen days' \
             written notice to the defaulting party's registered address. "
                .repeat(3)
        );
        assert!(long.chars().count() > 200);
        assert!(!is_failure_output(&long));
        // Same guard for the Piece 15 variant: a genuine analysis
        // that quotes the failure page inside a longer answer is an
        // answer, not a failure page.
        let long_variant = format!(
            "I seem to be encountering an error in the premise of the question. {}",
            "The bye-laws contain no provision for a mining royalty; \
             the only charges they authorise are the subscription and \
             the maintenance levy described in the schedule. ".repeat(3)
        );
        assert!(long_variant.chars().count() > 200);
        assert!(!is_failure_output(&long_variant));
        // Short genuine prose that shares words with the failure
        // pages but not their exact opening phrasing never matches.
        assert!(!is_failure_output(
            "Something went wrong in the negotiation: the draft was never executed."
        ));
        assert!(!is_failure_output(
            "I am having trouble locating any royalty clause in these bye-laws."
        ));
    }

    /// Piece 23 fake: a provider whose streaming call fails the way
    /// the Gemini bridge's does ("llm stream returned no content")
    /// while the plain completion works.
    struct StreamDeadLlm {
        answer: String,
        completion_called: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl LlmClient for StreamDeadLlm {
        async fn complete(&self, _system: &str, _user: &str) -> Result<String> {
            self.completion_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(self.answer.clone())
        }

        async fn complete_stream(
            &self,
            _system: &str,
            _user: &str,
            _sink: &mut ChunkSink<'_>,
        ) -> Result<String> {
            Err(Error::Upstream("llm stream returned no content".into()))
        }
    }

    #[tokio::test]
    async fn stream_failure_falls_back_to_completion_and_reveals_chunks() {
        let llm = StreamDeadLlm {
            answer: "The royalty is Rs 310 per tonne, payable quarterly.".to_string(),
            completion_called: std::sync::atomic::AtomicBool::new(false),
        };
        let mut chunks: Vec<String> = Vec::new();
        let mut sink = |t: &str| chunks.push(t.to_string());
        let full = generate_with_fallback(&llm, "sys", "user", &mut sink)
            .await
            .expect("the fallback must succeed when complete() works");
        assert_eq!(full, llm.answer);
        assert!(llm
            .completion_called
            .load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            chunks.len() > 3,
            "fallback must reveal the answer in word chunks, got {} chunk(s)",
            chunks.len()
        );
        assert_eq!(chunks.concat(), full);
    }

    /// Piece 23 fake: the stream "succeeds" but yields no content.
    struct StreamEmptyLlm {
        answer: String,
    }

    #[async_trait]
    impl LlmClient for StreamEmptyLlm {
        async fn complete(&self, _system: &str, _user: &str) -> Result<String> {
            Ok(self.answer.clone())
        }

        async fn complete_stream(
            &self,
            _system: &str,
            _user: &str,
            _sink: &mut ChunkSink<'_>,
        ) -> Result<String> {
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn stream_with_no_content_falls_back_to_completion() {
        let llm = StreamEmptyLlm {
            answer: "A stream that returns nothing must not end the answer.".to_string(),
        };
        let mut chunks: Vec<String> = Vec::new();
        let mut sink = |t: &str| chunks.push(t.to_string());
        let full = generate_with_fallback(&llm, "sys", "user", &mut sink)
            .await
            .expect("an empty stream must fall back, not succeed empty");
        assert_eq!(full, llm.answer);
        assert_eq!(chunks.concat(), full);
    }

    /// Piece 23 fake: a healthy streaming provider — the fallback
    /// must stay out of its way entirely.
    struct StreamOkLlm {
        completion_called: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl LlmClient for StreamOkLlm {
        async fn complete(&self, _system: &str, _user: &str) -> Result<String> {
            self.completion_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok("the fallback answer that must never be used".to_string())
        }

        async fn complete_stream(
            &self,
            _system: &str,
            _user: &str,
            sink: &mut ChunkSink<'_>,
        ) -> Result<String> {
            sink("Streamed ");
            sink("answer.");
            Ok("Streamed answer.".to_string())
        }
    }

    #[tokio::test]
    async fn healthy_stream_never_calls_the_fallback() {
        let llm = StreamOkLlm {
            completion_called: std::sync::atomic::AtomicBool::new(false),
        };
        let mut chunks: Vec<String> = Vec::new();
        let mut sink = |t: &str| chunks.push(t.to_string());
        let full = generate_with_fallback(&llm, "sys", "user", &mut sink)
            .await
            .expect("a healthy stream succeeds as-is");
        assert_eq!(full, "Streamed answer.");
        assert_eq!(chunks, vec!["Streamed ".to_string(), "answer.".to_string()]);
        assert!(!llm
            .completion_called
            .load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn chat_request_omits_optional_fields_by_default() {
        let req = ChatRequest::new("m", "sys", "user", 0.1, Some(2000), false);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["model"], "m");
        assert_eq!(v["stream"], false);
        assert_eq!(v["max_tokens"], 2000);
        assert!(v.get("reasoning_effort").is_none());
        assert!(v.get("response_format").is_none());
        // System first, user second — the wire order providers expect.
        assert_eq!(v["messages"][0]["role"], "system");
        assert_eq!(v["messages"][1]["role"], "user");
    }

    #[test]
    fn chat_request_carries_reasoning_effort_and_json_mode_when_set() {
        let mut req = ChatRequest::new("openai.gpt-oss-120b-1:0", "sys", "user", 0.1, None, false);
        req.reasoning_effort = Some("low".to_string());
        req.response_format = Some(serde_json::json!({"type": "json_object"}));
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["reasoning_effort"], "low");
        assert_eq!(v["response_format"]["type"], "json_object");
        assert!(v.get("max_tokens").is_none());
    }

    #[tokio::test]
    async fn complete_json_defaults_to_plain_complete() {
        // Providers without a JSON mode (OpenAI-compatible path, mock)
        // answer through complete(); the trait default must not change
        // what the callers receive.
        let llm = MockLlm::new(r#"{"entities":[],"relations":[]}"#);
        let out = llm.complete_json("sys", "user").await.unwrap();
        assert_eq!(out, r#"{"entities":[],"relations":[]}"#);
    }

    #[test]
    fn handle_chat_response_rejects_failure_pages_and_meters_usage() {
        let resp = ChatResponse {
            choices: vec![ChatChoice {
                message: ChatMessageContent {
                    content: Some("The royalty is Rs 310 per tonne.".to_string()),
                },
            }],
            usage: Some(ChatUsage { prompt_tokens: 10, completion_tokens: 8 }),
        };
        let out = handle_chat_response(resp, 99).unwrap();
        assert_eq!(out, "The royalty is Rs 310 per tonne.");

        let failure = ChatResponse {
            choices: vec![ChatChoice {
                message: ChatMessageContent {
                    content: Some("Sorry, something went wrong. Please try your request again.".to_string()),
                },
            }],
            usage: None,
        };
        assert!(handle_chat_response(failure, 99).is_err());

        let empty = ChatResponse { choices: vec![], usage: None };
        assert!(handle_chat_response(empty, 99).is_err());
    }

    #[test]
    fn dynamic_llm_rebuilds_a_bedrock_client_on_model_swap() {
        // Provider-aware set_model: with the Bedrock provider, swapping
        // the model rebuilds a BedrockLlm (no network — credentials
        // resolve lazily, so construction never calls AWS).
        let inner: std::sync::Arc<dyn LlmClient> =
            std::sync::Arc::new(MockLlm::new("mock"));
        let dyn_llm = DynamicLlm::new_with_provider(
            inner,
            LlmProvider::Bedrock,
            None,
            None,
            "ap-south-1",
            ReasoningEffort::Low,
            "openai.gpt-oss-120b-1:0",
        );
        assert_eq!(dyn_llm.model(), "openai.gpt-oss-120b-1:0");
        dyn_llm.set_model("openai.gpt-oss-20b-1:0").unwrap();
        assert_eq!(dyn_llm.model(), "openai.gpt-oss-20b-1:0");
    }

    #[test]
    fn dynamic_llm_openai_swap_still_needs_an_endpoint() {
        let inner: std::sync::Arc<dyn LlmClient> =
            std::sync::Arc::new(MockLlm::new("mock"));
        let dyn_llm = DynamicLlm::new(inner, None, None, "llama3.1");
        assert!(dyn_llm.set_model("other").is_err());
    }
}
