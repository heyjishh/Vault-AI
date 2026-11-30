//! AWS Bedrock LLM client (gpt-oss-120b) over the OpenAI-compatible
//! endpoint with SigV4 signing.
//!
//! Design note — why the OpenAI-compatible endpoint and not
//! `aws-sdk-bedrock-runtime`: the Bedrock service crates are not
//! fetchable in this environment (the crates.io index is unreachable
//! from the build VM), while `aws-config`, `aws-sigv4` and `aws-sdk-s3`
//! are cached. The endpoint speaks the exact chat-completions shape
//! the pipeline already uses, so this client reuses `ChatRequest` /
//! `ChatResponse`, the retry loop, failure-page rejection, metering and
//! the SSE drain from [`crate::llm`]; signing is the only
//! Bedrock-specific part, and it is one helper
//! ([`bedrock_signing_headers`]) shared with the batch driver.
//! Credentials resolve lazily through the aws-config default chain
//! (env -> profile -> EC2 instance role) and refresh before expiry, so
//! a long-running server survives instance-role credential rotation.
//! No live Bedrock call is made in tests — the client is exercised
//! against a local mock HTTP server with dummy env credentials.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::Credentials;
use legal_rag_common::{Error, Result};
use tokio::sync::RwLock;

use crate::llm::{
    handle_chat_response, read_sse_chat_stream, retry_upstream, ChatRequest, ChatResponse,
};

/// gpt-oss-120b on Bedrock (ap-south-1, in-region; Chat Completions +
/// structured outputs supported).
pub const BEDROCK_DEFAULT_MODEL: &str = "openai.gpt-oss-120b-1:0";

/// Reasoning effort for gpt-oss. The model bills reasoning as output
/// tokens, so ingest batch calls use `Low`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReasoningEffort {
    Low,
    #[default]
    Medium,
    High,
}

impl ReasoningEffort {
    pub fn from_env_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "low" => Self::Low,
            "high" => Self::High,
            _ => Self::Medium,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Lazily-resolved AWS credentials with expiry-aware refresh.
/// Shared with the batch driver, which signs control-plane calls with
/// the same chain.
pub(crate) struct CredentialCache {
    region: String,
    cached: RwLock<Option<Credentials>>,
}

impl CredentialCache {
    pub(crate) fn new(region: &str) -> Self {
        Self {
            region: region.to_string(),
            cached: RwLock::new(None),
        }
    }

    pub(crate) async fn credentials(&self) -> Result<Credentials> {
        {
            let guard = self.cached.read().await;
            if let Some(c) = guard.as_ref() {
                if !expiring_soon(c) {
                    return Ok(c.clone());
                }
            }
        }
        let creds = load_credentials(&self.region).await?;
        *self.cached.write().await = Some(creds.clone());
        Ok(creds)
    }
}

/// True when the credentials expire within five minutes (or have
/// already expired). Static env credentials have no expiry and never
/// trigger a refresh.
fn expiring_soon(c: &Credentials) -> bool {
    match c.expiry() {
        Some(t) => t <= SystemTime::now() + Duration::from_secs(300),
        None => false,
    }
}

async fn load_credentials(region: &str) -> Result<Credentials> {
    let sdk_config = aws_config::defaults(BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await;
    let provider = sdk_config.credentials_provider().ok_or_else(|| {
        Error::Config(
            "no AWS credentials provider configured (set AWS_ACCESS_KEY_ID / \
             AWS_SECRET_ACCESS_KEY, or run on an EC2 instance with a role)"
                .to_string(),
        )
    })?;
    provider
        .provide_credentials()
        .await
        .map_err(|e| Error::Config(format!("AWS credentials unavailable: {e}")))
}

/// SigV4-sign an HTTP request for a Bedrock service and return the
/// headers to attach (`Authorization`, `X-Amz-Date`, and
/// `X-Amz-Security-Token` when the credentials are session
/// credentials). The caller sends the request itself (reqwest);
/// signing only computes headers, so no `http::Request` conversion is
/// needed. Shared with the batch driver (the control-plane service
/// name is also `bedrock`).
pub(crate) fn bedrock_signing_headers(
    method: &str,
    uri: &str,
    body: &[u8],
    creds: &Credentials,
    region: &str,
    service: &str,
) -> Result<Vec<(String, String)>> {
    use aws_sigv4::http_request::{sign, SignableBody, SignableRequest, SigningSettings};
    use aws_sigv4::sign::v4;

    let identity = creds.clone().into();
    let signing_params: aws_sigv4::http_request::SigningParams = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(service)
        .time(SystemTime::now())
        .settings(SigningSettings::default())
        .build()
        .map_err(|e| Error::Config(format!("bedrock signing params: {e}")))?
        .into();
    let signable = SignableRequest::new(
        method,
        uri,
        [
            ("content-type", "application/json"),
            ("accept", "application/json"),
        ]
        .into_iter(),
        SignableBody::Bytes(body),
    )
    .map_err(|e| Error::Config(format!("bedrock signable request: {e}")))?;
    let (instructions, _signature) = sign(signable, &signing_params)
        .map_err(|e| Error::Upstream(format!("bedrock signing failed: {e}")))?
        .into_parts();
    Ok(instructions
        .headers()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect())
}

/// Bedrock chat client over the OpenAI-compatible endpoint
/// (`https://bedrock-runtime.{region}.amazonaws.com/openai/v1/chat/completions`).
///
/// Construction never touches the network and never fails for missing
/// credentials — they resolve lazily on the first request, through the
/// aws-config default chain.
pub struct BedrockLlm {
    client: reqwest::Client,
    endpoint: String,
    region: String,
    model: String,
    reasoning_effort: ReasoningEffort,
    max_tokens: Option<u32>,
    creds: Arc<CredentialCache>,
}

impl BedrockLlm {
    /// `region` like `ap-south-1`; `model` is the Bedrock model id
    /// (`openai.gpt-oss-120b-1:0`).
    pub fn new(region: &str, model: &str) -> Self {
        Self {
            // No proxy: the backend reaches AWS directly, and a
            // proxy must never intercept SigV4-signed Bedrock calls
            // (or the local mock endpoint in tests).
            client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("reqwest client builds"),
            endpoint: format!("https://bedrock-runtime.{region}.amazonaws.com"),
            region: region.to_string(),
            model: model.to_string(),
            reasoning_effort: ReasoningEffort::default(),
            max_tokens: None,
            creds: Arc::new(CredentialCache::new(region)),
        }
    }

    /// Reasoning effort for this client (`low` for ingest batch calls).
    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Cap on generated tokens (important: some providers default to
    /// tiny limits that truncate JSON extraction output mid-string).
    pub fn with_max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = Some(n);
        self
    }

    /// Override the endpoint (tests point it at a local mock server).
    pub fn with_endpoint(mut self, endpoint: &str) -> Self {
        self.endpoint = endpoint.trim_end_matches('/').to_string();
        self
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn completions_url(&self) -> String {
        format!("{}/openai/v1/chat/completions", self.endpoint)
    }

    fn build_request<'a>(
        &'a self,
        system: &'a str,
        user: &'a str,
        stream: bool,
        response_format: Option<serde_json::Value>,
    ) -> ChatRequest<'a> {
        let mut req = ChatRequest::new(&self.model, system, user, 0.1, self.max_tokens, stream);
        req.reasoning_effort = Some(self.reasoning_effort.as_str().to_string());
        req.response_format = response_format;
        req
    }

    /// Sign + send one chat-completions request, returning the raw
    /// response (status errors become `Error::Upstream`).
    async fn send(&self, body: Vec<u8>) -> Result<reqwest::Response> {
        let url = self.completions_url();
        let creds = self.creds.credentials().await?;
        let headers =
            bedrock_signing_headers("POST", &url, &body, &creds, &self.region, "bedrock")?;
        let mut rb = self
            .client
            .post(&url)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(body);
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| Error::Upstream(format!("bedrock request failed: {e}")))?;
        resp.error_for_status()
            .map_err(|e| Error::Upstream(format!("bedrock request failed: {e}")))
    }

    async fn complete_inner(
        &self,
        system: &str,
        user: &str,
        response_format: Option<serde_json::Value>,
    ) -> Result<String> {
        let est_prompt =
            crate::usage::estimate_tokens(system) + crate::usage::estimate_tokens(user);
        retry_upstream(|| async {
            let req = self.build_request(system, user, false, response_format.clone());
            let body = serde_json::to_vec(&req)
                .map_err(|e| Error::Upstream(format!("bedrock request encode failed: {e}")))?;
            let resp: ChatResponse = self
                .send(body)
                .await?
                .json()
                .await
                .map_err(|e| Error::Upstream(format!("bad bedrock response: {e}")))?;
            handle_chat_response(resp, est_prompt)
        })
        .await
    }
}

#[async_trait]
impl crate::llm::LlmClient for BedrockLlm {
    async fn complete(&self, system: &str, user: &str) -> Result<String> {
        self.complete_inner(system, user, None).await
    }

    /// Structured output: asks Bedrock for a JSON object
    /// (`response_format: json_object`). Used by the graph extractor;
    /// gpt-oss-120b supports structured outputs on Bedrock.
    async fn complete_json(&self, system: &str, user: &str) -> Result<String> {
        self.complete_inner(
            system,
            user,
            Some(serde_json::json!({"type": "json_object"})),
        )
        .await
    }

    async fn complete_stream(
        &self,
        system: &str,
        user: &str,
        sink: &mut crate::llm::ChunkSink<'_>,
    ) -> Result<String> {
        let est_prompt =
            crate::usage::estimate_tokens(system) + crate::usage::estimate_tokens(user);
        let req = self.build_request(system, user, true, None);
        let body = serde_json::to_vec(&req)
            .map_err(|e| Error::Upstream(format!("bedrock request encode failed: {e}")))?;
        let resp = self.send(body).await?;
        read_sse_chat_stream(resp, est_prompt, sink).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::LlmClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn test_env_creds() {
        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE");
        std::env::set_var(
            "AWS_SECRET_ACCESS_KEY",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        );
        std::env::remove_var("AWS_SESSION_TOKEN");
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    }

    #[test]
    fn reasoning_effort_parses_and_renders() {
        assert_eq!(ReasoningEffort::from_env_str("low"), ReasoningEffort::Low);
        assert_eq!(ReasoningEffort::from_env_str("HIGH"), ReasoningEffort::High);
        assert_eq!(ReasoningEffort::from_env_str("bogus"), ReasoningEffort::Medium);
        assert_eq!(ReasoningEffort::Low.as_str(), "low");
        assert_eq!(ReasoningEffort::Medium.as_str(), "medium");
        assert_eq!(ReasoningEffort::High.as_str(), "high");
        assert_eq!(ReasoningEffort::default(), ReasoningEffort::Medium);
    }

    #[test]
    fn completions_url_is_the_bedrock_openai_endpoint() {
        let llm = BedrockLlm::new("ap-south-1", BEDROCK_DEFAULT_MODEL);
        assert_eq!(
            llm.completions_url(),
            "https://bedrock-runtime.ap-south-1.amazonaws.com/openai/v1/chat/completions"
        );
        assert_eq!(llm.model(), BEDROCK_DEFAULT_MODEL);
    }

    #[test]
    fn signing_headers_carry_a_v4_authorization() {
        // Static example credentials (the AWS SigV4 documentation
        // values) and a fixed body: the Authorization header must be
        // well-formed and name the bedrock service + region.
        let creds = Credentials::new(
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            None,
            None,
            "test",
        );
        let headers = bedrock_signing_headers(
            "POST",
            "https://bedrock-runtime.ap-south-1.amazonaws.com/openai/v1/chat/completions",
            br#"{"model":"openai.gpt-oss-120b-1:0"}"#,
            &creds,
            "ap-south-1",
            "bedrock",
        )
        .unwrap();
        let auth = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .expect("Authorization header present");
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"));
        assert!(auth.contains("ap-south-1/bedrock/aws4_request"));
        assert!(auth.contains("SignedHeaders="));
        assert!(auth.contains("Signature="));
        assert!(headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-amz-date")));
        // No session token header for static credentials.
        assert!(!headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-amz-security-token")));
    }

    #[test]
    fn signing_headers_include_session_token_for_session_credentials() {
        let creds = Credentials::new(
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            Some("FQoGZXIvYXdzEBYaD".to_string()),
            None,
            "test",
        );
        let headers = bedrock_signing_headers(
            "POST",
            "https://bedrock.ap-south-1.amazonaws.com/model-invocation-job",
            br#"{}"#,
            &creds,
            "ap-south-1",
            "bedrock",
        )
        .unwrap();
        assert!(headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-amz-security-token")));
    }

    #[test]
    fn expiring_soon_flags_near_expiry_only() {
        let far = Credentials::new(
            "AKIDEXAMPLE",
            "secret",
            None,
            Some(SystemTime::now() + Duration::from_secs(3600)),
            "test",
        );
        assert!(!expiring_soon(&far));
        let near = Credentials::new(
            "AKIDEXAMPLE",
            "secret",
            None,
            Some(SystemTime::now() + Duration::from_secs(60)),
            "test",
        );
        assert!(expiring_soon(&near));
        // Static credentials never expire.
        let static_creds = Credentials::new("AKIDEXAMPLE", "secret", None, None, "test");
        assert!(!expiring_soon(&static_creds));
    }

    /// One-shot mock HTTP server: reads a single request (headers +
    /// body), then replies with `response_bytes`. Returns the base URL
    /// and a handle yielding the recorded request line, headers and body.
    async fn mock_server(
        response_bytes: Vec<u8>,
    ) -> (
        String,
        tokio::task::JoinHandle<(String, Vec<(String, String)>, Vec<u8>)>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            // Read headers.
            let header_end = loop {
                let n = stream.read(&mut tmp).await.unwrap();
                if n == 0 {
                    panic!("mock server: connection closed before headers");
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let mut lines = head.lines();
            let request_line = lines.next().unwrap_or("").to_string();
            let mut headers: Vec<(String, String)> = Vec::new();
            let mut content_length = 0usize;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            // Read the body.
            while buf.len() < header_end + content_length {
                let n = stream.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = buf[header_end..(header_end + content_length).min(buf.len())].to_vec();
            stream.write_all(&response_bytes).await.unwrap();
            stream.flush().await.unwrap();
            (request_line, headers, body)
        });
        (format!("http://{addr}"), handle)
    }

    fn chat_response_json(content: &str) -> Vec<u8> {
        let body = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": content}}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 9}
        })
        .to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn complete_signs_and_parses_a_chat_response() {
        test_env_creds();
        let (url, handle) = mock_server(chat_response_json("The royalty is Rs 310 per tonne.")).await;
        let llm = BedrockLlm::new("ap-south-1", BEDROCK_DEFAULT_MODEL)
            .with_endpoint(&url)
            .with_reasoning_effort(ReasoningEffort::Low)
            .with_max_tokens(2000);
        let out = llm.complete("sys", "user").await.unwrap();
        assert_eq!(out, "The royalty is Rs 310 per tonne.");
        let (request_line, headers, body) = handle.await.unwrap();
        assert!(request_line.starts_with("POST /openai/v1/chat/completions"));
        assert!(headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization")));
        let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sent["model"], BEDROCK_DEFAULT_MODEL);
        assert_eq!(sent["reasoning_effort"], "low");
        assert_eq!(sent["max_tokens"], 2000);
        assert_eq!(sent["stream"], false);
        assert!(sent.get("response_format").is_none());
    }

    #[tokio::test]
    async fn complete_json_requests_a_json_object() {
        test_env_creds();
        let (url, handle) =
            mock_server(chat_response_json(r#"{"entities":[],"relations":[]}"#)).await;
        let llm = BedrockLlm::new("ap-south-1", BEDROCK_DEFAULT_MODEL).with_endpoint(&url);
        let out = llm.complete_json("sys", "user").await.unwrap();
        assert_eq!(out, r#"{"entities":[],"relations":[]}"#);
        let (_, _, body) = handle.await.unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sent["response_format"]["type"], "json_object");
    }

    #[tokio::test]
    async fn complete_stream_reads_sse_deltas() {
        test_env_creds();
        let sse_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Streamed \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"answer.\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
            sse_body.len(),
            sse_body
        )
        .into_bytes();
        let (url, handle) = mock_server(response).await;
        let llm = BedrockLlm::new("ap-south-1", BEDROCK_DEFAULT_MODEL).with_endpoint(&url);
        let mut chunks: Vec<String> = Vec::new();
        let mut sink = |t: &str| chunks.push(t.to_string());
        let out = llm
            .complete_stream("sys", "user", &mut sink)
            .await
            .unwrap();
        assert_eq!(out, "Streamed answer.");
        assert_eq!(chunks.concat(), "Streamed answer.");
        let (request_line, _, body) = handle.await.unwrap();
        assert!(request_line.starts_with("POST /openai/v1/chat/completions"));
        let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sent["stream"], true);
    }

    #[tokio::test]
    async fn complete_rejects_a_provider_failure_page() {
        test_env_creds();
        let (url, _handle) =
            mock_server(chat_response_json("Sorry, something went wrong. Please try your request again.")).await;
        let llm = BedrockLlm::new("ap-south-1", BEDROCK_DEFAULT_MODEL).with_endpoint(&url);
        assert!(llm.complete("sys", "user").await.is_err());
    }
}
