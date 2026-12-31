//! `/api/v1/auth/*` — registration, login, refresh, OIDC.
//!
//! Credential endpoints (register/login/refresh/password) are
//! failure-rate-limited in memory per client IP and per
//! account/token bucket: defaults 60 failures per IP and 10 per
//! account per 5 minutes (successes clear the account bucket),
//! env-tunable (`LEGAL_RAG_AUTH_RATE_LIMIT_IP`,
//! `LEGAL_RAG_AUTH_RATE_LIMIT_ACCOUNT`,
//! `LEGAL_RAG_AUTH_RATE_LIMIT_WINDOW_SECS`). Over the limit is a
//! plain 429. shortcut: per-process only — a restart resets the
//! counters, and multiple replicas would each count separately;
//! move to a shared store if the server ever scales out.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Query, State};
use axum::response::Redirect;
use axum::Json;
use legal_rag_auth::{AuthUser, TokenPair};
use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::state::AppState;

/// Sliding-window failure limiter keyed by IP / account / token.
/// Only failures are recorded; a success clears the account
/// bucket, so knowing a victim's email cannot lock them out of a
/// correct login for long and buckets are separate per endpoint
/// (login failures never lock password change).
///
/// Keys are bounded: at most MAX_LIMITER_KEYS, oldest-inserted
/// evicted first, and expired keys are swept amortized (one full
/// scan per 1024 operations) instead of on every request.
const MAX_LIMITER_KEYS: usize = 10_000;

#[derive(Default)]
struct RateLimiter {
    hits: HashMap<String, VecDeque<Instant>>,
    order: VecDeque<String>,
    ops: u64,
}

impl RateLimiter {
    fn prune(q: &mut VecDeque<Instant>, window: Duration, now: Instant) {
        while q.front().is_some_and(|t| now.duration_since(*t) >= window) {
            q.pop_front();
        }
    }

    fn sweep(&mut self, window: Duration, now: Instant) {
        self.ops += 1;
        if self.ops % 1024 == 0 {
            self.hits
                .retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < window));
            self.order.retain(|k| self.hits.contains_key(k));
        }
    }

    /// True when any key already has `limit` failures in window.
    /// Records nothing.
    fn over_limit(&mut self, keys: &[(&str, usize)], window: Duration, now: Instant) -> bool {
        self.sweep(window, now);
        keys.iter().any(|(key, limit)| {
            self.hits.get_mut(*key).is_some_and(|q| {
                Self::prune(q, window, now);
                q.len() >= *limit
            })
        })
    }

    /// Record one failure against every key.
    fn record(&mut self, keys: &[(&str, usize)], window: Duration, now: Instant) {
        self.sweep(window, now);
        for (key, _) in keys {
            if !self.hits.contains_key(*key) {
                while self.hits.len() >= MAX_LIMITER_KEYS {
                    match self.order.pop_front() {
                        Some(old) => {
                            self.hits.remove(&old);
                        }
                        None => break,
                    }
                }
                self.order.push_back(key.to_string());
            }
            let q = self.hits.entry(key.to_string()).or_default();
            Self::prune(q, window, now);
            q.push_back(now);
        }
    }

    fn clear(&mut self, key: &str) {
        self.hits.remove(key);
    }
}

fn limiter() -> &'static Mutex<RateLimiter> {
    static LIMITER: OnceLock<Mutex<RateLimiter>> = OnceLock::new();
    LIMITER.get_or_init(|| Mutex::new(RateLimiter::default()))
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

fn limit_window() -> Duration {
    Duration::from_secs(env_usize("LEGAL_RAG_AUTH_RATE_LIMIT_WINDOW_SECS", 300) as u64)
}

fn limit_keys<'a>(ip_key: &'a str, bucket_key: &'a str) -> [(&'a str, usize); 2] {
    [
        (ip_key, env_usize("LEGAL_RAG_AUTH_RATE_LIMIT_IP", 60)),
        (bucket_key, env_usize("LEGAL_RAG_AUTH_RATE_LIMIT_ACCOUNT", 10)),
    ]
}

/// 429 when this IP or account/token bucket is over its failure
/// budget. Checked before the attempt; records nothing.
fn check_rate_limit(ip: &ClientIp, bucket_key: &str) -> Result<(), ApiError> {
    let ip_key = format!("ip:{}", ip.0);
    let over = limiter().lock().unwrap().over_limit(
        &limit_keys(&ip_key, bucket_key),
        limit_window(),
        Instant::now(),
    );
    if over {
        Err(legal_rag_common::Error::TooManyRequests(
            "too many attempts — wait a few minutes and try again".into(),
        )
        .into())
    } else {
        Ok(())
    }
}

/// Record a failed attempt against the IP and bucket keys.
fn record_failure(ip: &ClientIp, bucket_key: &str) {
    let ip_key = format!("ip:{}", ip.0);
    limiter()
        .lock()
        .unwrap()
        .record(&limit_keys(&ip_key, bucket_key), limit_window(), Instant::now());
}

/// A success clears the account/token bucket (not the IP bucket,
/// so credential stuffing across accounts stays throttled).
fn clear_bucket(bucket_key: &str) {
    limiter().lock().unwrap().clear(bucket_key);
}

/// Client IP for rate limiting: `CF-Connecting-IP` (set by the
/// Cloudflare edge, not client-spoofable through it), else the
/// LAST `X-Forwarded-For` hop (the one the nearest proxy appended;
/// earlier hops are client-supplied), else the socket peer.
pub struct ClientIp(String);

fn pick_client_ip(cf: Option<&str>, xff: Option<&str>) -> Option<String> {
    let parse = |v: &str| v.trim().parse::<std::net::IpAddr>().ok().map(|ip| ip.to_string());
    if let Some(ip) = cf.and_then(parse) {
        return Some(ip);
    }
    xff.and_then(|v| v.rsplit(',').next()).and_then(parse)
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok());
        if let Some(ip) = pick_client_ip(header("cf-connecting-ip"), header("x-forwarded-for")) {
            return Ok(ClientIp(ip));
        }
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        Ok(ClientIp(ip))
    }
}

/// Bounded, non-identifying bucket key for an account/token value
/// (never the raw email/token, never attacker-sized).
fn bucket_key(bucket: &str, value: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{bucket}:{:016x}", hasher.finish())
}

#[derive(Deserialize)]
pub struct Credentials {
    pub email: String,
    pub password: String,
}

#[derive(Deserialize)]
pub struct RefreshRequest {
    pub refresh_token: String,
}

#[derive(Serialize)]
pub struct AuthResponse {
    pub user: UserView,
    pub tokens: TokenPair,
}

#[derive(Serialize)]
pub struct UserView {
    pub id: String,
    pub email: String,
    pub role: String,
}

impl From<legal_rag_auth::User> for UserView {
    fn from(u: legal_rag_auth::User) -> Self {
        Self { id: u.id, email: u.email, role: u.role }
    }
}

pub async fn register(
    State(state): State<AppState>,
    ip: ClientIp,
    Json(body): Json<Credentials>,
) -> Result<Json<AuthResponse>, ApiError> {
    let bucket = bucket_key("register", &body.email.trim().to_lowercase());
    check_rate_limit(&ip, &bucket)?;
    match state.auth.register(&body.email, &body.password) {
        Ok((user, tokens)) => {
            clear_bucket(&bucket);
            Ok(Json(AuthResponse { user: user.into(), tokens }))
        }
        Err(e) => {
            record_failure(&ip, &bucket);
            Err(e.into())
        }
    }
}

pub async fn login(
    State(state): State<AppState>,
    ip: ClientIp,
    Json(body): Json<Credentials>,
) -> Result<Json<AuthResponse>, ApiError> {
    let bucket = bucket_key("login", &body.email.trim().to_lowercase());
    check_rate_limit(&ip, &bucket)?;
    match state.auth.login(&body.email, &body.password) {
        Ok((user, tokens)) => {
            clear_bucket(&bucket);
            Ok(Json(AuthResponse { user: user.into(), tokens }))
        }
        Err(e) => {
            record_failure(&ip, &bucket);
            Err(e.into())
        }
    }
}

pub async fn refresh(
    State(state): State<AppState>,
    ip: ClientIp,
    Json(body): Json<RefreshRequest>,
) -> Result<Json<TokenPair>, ApiError> {
    let bucket = bucket_key("refresh", &body.refresh_token);
    check_rate_limit(&ip, &bucket)?;
    match state.auth.refresh(&body.refresh_token) {
        Ok(pair) => {
            clear_bucket(&bucket);
            Ok(Json(pair))
        }
        Err(e) => {
            record_failure(&ip, &bucket);
            Err(e.into())
        }
    }
}

/// Revoke the presented refresh token server-side. The access
/// token still expires on its own short TTL. Not rate-limited:
/// revocation must never be throttled into not happening, and the
/// endpoint is no credential oracle.
pub async fn logout(
    State(state): State<AppState>,
    Json(body): Json<RefreshRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.auth.logout(&body.refresh_token);
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct PasswordChange {
    pub current_password: String,
    pub new_password: String,
}

/// Change the signed-in user's password; revokes every refresh
/// session and returns a fresh pair for this one.
pub async fn change_password(
    State(state): State<AppState>,
    ip: ClientIp,
    AuthUser(user): AuthUser,
    Json(body): Json<PasswordChange>,
) -> Result<Json<TokenPair>, ApiError> {
    let bucket = bucket_key("password", &user.id);
    check_rate_limit(&ip, &bucket)?;
    match state
        .auth
        .change_password(&user.id, &body.current_password, &body.new_password)
    {
        Ok(pair) => {
            clear_bucket(&bucket);
            Ok(Json(pair))
        }
        Err(e) => {
            record_failure(&ip, &bucket);
            Err(e.into())
        }
    }
}

pub async fn me(AuthUser(user): AuthUser) -> Json<UserView> {
    Json(user.into())
}

/// Start the OIDC login: redirect to the identity provider (e.g. Auth0).
pub async fn oidc_login(State(state): State<AppState>) -> Result<Redirect, ApiError> {
    let oidc = state.oidc.as_ref().ok_or_else(|| {
        legal_rag_common::Error::Config("OIDC is not configured".to_string())
    })?;
    let (url, _state) = oidc.login_url();
    Ok(Redirect::to(&url))
}

/// OIDC callback: verify the code, provision the user, issue local tokens.
pub async fn oidc_callback(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<AuthResponse>, ApiError> {
    let oidc = state.oidc.as_ref().ok_or_else(|| {
        legal_rag_common::Error::Config("OIDC is not configured".to_string())
    })?;
    let code = params.get("code").ok_or_else(|| {
        legal_rag_common::Error::BadRequest("missing code".to_string())
    })?;
    let st = params.get("state").ok_or_else(|| {
        legal_rag_common::Error::BadRequest("missing state".to_string())
    })?;
    let (_sub, email) = oidc.callback(code, st).await?;
    let user = state.auth.upsert_oidc_user(&email)?;
    let tokens = state.auth.issue_for(&user)?;
    Ok(Json(AuthResponse { user: user.into(), tokens }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rate_limiter_counts_failures_only_and_success_clears() {
        let mut limiter = RateLimiter::default();
        let window = Duration::from_secs(300);
        let t0 = std::time::Instant::now();
        // Peeking (pre-attempt check) records nothing: successes
        // never consume the budget.
        for _ in 0..50 {
            assert!(!limiter.over_limit(&[("login:acct:a", 10)], window, t0));
        }
        for _ in 0..10 {
            limiter.record(&[("login:acct:a", 10)], window, t0);
        }
        assert!(limiter.over_limit(&[("login:acct:a", 10)], window, t0));
        // Separate buckets: password change is not locked by login
        // failures, other accounts are unaffected.
        assert!(!limiter.over_limit(&[("password:acct:a", 10)], window, t0));
        assert!(!limiter.over_limit(&[("login:acct:other", 10)], window, t0));
        // A success clears the account bucket.
        limiter.clear("login:acct:a");
        assert!(!limiter.over_limit(&[("login:acct:a", 10)], window, t0));
        // And the window passing recovers a saturated bucket.
        for _ in 0..10 {
            limiter.record(&[("login:acct:a", 10)], window, t0);
        }
        assert!(!limiter.over_limit(
            &[("login:acct:a", 10)],
            window,
            t0 + Duration::from_secs(301)
        ));
    }

    #[test]
    fn rate_limiter_keys_are_bounded() {
        let mut limiter = RateLimiter::default();
        let window = Duration::from_secs(300);
        let t0 = std::time::Instant::now();
        for i in 0..50_000 {
            let key = format!("login:acct:{i}");
            limiter.record(&[(&key, 10)], window, t0);
        }
        assert!(limiter.hits.len() <= MAX_LIMITER_KEYS, "{}", limiter.hits.len());
    }

    #[test]
    fn client_ip_prefers_cf_header_then_last_xff_hop() {
        // Client-supplied XFF first hop is attacker-controlled even
        // behind Cloudflare; CF-Connecting-IP wins, else last hop.
        assert_eq!(
            pick_client_ip(Some("198.51.100.9"), Some("1.2.3.4, 203.0.113.7")),
            Some("198.51.100.9".to_string())
        );
        assert_eq!(
            pick_client_ip(None, Some("1.2.3.4, 203.0.113.7")),
            Some("203.0.113.7".to_string())
        );
        assert_eq!(pick_client_ip(Some("not-an-ip"), Some("garbage")), None);
    }

    #[tokio::test]
    async fn login_attempts_are_rate_limited_with_429() {
        let (state, _admin) = crate::state::test_support::test_state(false);
        let app = crate::routes::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        // Unique account + IP so the process-global limiter state
        // from other tests cannot interfere. Default account budget
        // is 10 attempts per window.
        for attempt in 1..=11 {
            let resp = client
                .post(format!("http://{addr}/api/v1/auth/login"))
                .header("x-forwarded-for", "203.0.113.77")
                .json(&serde_json::json!({
                    "email": "rate-limit-probe@example.com",
                    "password": "wrong-password"
                }))
                .send()
                .await
                .unwrap();
            if attempt <= 10 {
                assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED, "attempt {attempt}");
            } else {
                assert_eq!(
                    resp.status(),
                    reqwest::StatusCode::TOO_MANY_REQUESTS,
                    "attempt {attempt}"
                );
            }
        }
    }
}
