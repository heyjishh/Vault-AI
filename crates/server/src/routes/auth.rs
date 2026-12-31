//! `/api/v1/auth/*` — registration, login, refresh, OIDC.
//!
//! Credential endpoints (register/login/refresh/logout/password)
//! are rate-limited in memory per client IP and per account/token:
//! defaults 60 attempts per IP and 10 per account per 5 minutes,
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

/// Sliding-window attempt limiter keyed by IP / account / token.
#[derive(Default)]
struct RateLimiter {
    hits: HashMap<String, VecDeque<Instant>>,
}

impl RateLimiter {
    /// Record an attempt against every key if all are under their
    /// limit; refuse (recording nothing) if any is over.
    fn check_all(&mut self, keys: &[(&str, usize)], window: Duration, now: Instant) -> bool {
        for (key, limit) in keys {
            if let Some(q) = self.hits.get(*key) {
                let recent = q.iter().filter(|t| now.duration_since(**t) < window).count();
                if recent >= *limit {
                    return false;
                }
            }
        }
        // Bound memory: drop keys whose window has fully passed.
        if self.hits.len() > 10_000 {
            self.hits
                .retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < window));
        }
        for (key, _) in keys {
            let q = self.hits.entry(key.to_string()).or_default();
            while q.front().is_some_and(|t| now.duration_since(*t) >= window) {
                q.pop_front();
            }
            q.push_back(now);
        }
        true
    }

    #[cfg(test)]
    fn check(&mut self, key: &str, limit: usize, window: Duration, now: Instant) -> bool {
        self.check_all(&[(key, limit)], window, now)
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

/// Client IP for rate limiting: first `X-Forwarded-For` hop (set by
/// the Cloudflare tunnel/edge in production), else the socket peer.
/// shortcut: XFF is spoofable if the server is ever exposed
/// directly — the per-account limit still binds in that case.
pub struct ClientIp(String);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        if let Some(xff) = parts
            .headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        {
            if let Some(first) = xff.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
                return Ok(ClientIp(first.to_string()));
            }
        }
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        Ok(ClientIp(ip))
    }
}

/// 429 when this IP or account/token is over its attempt budget.
fn rate_limit(ip: &ClientIp, account_key: &str) -> Result<(), ApiError> {
    let ip_key = format!("ip:{}", ip.0);
    let ip_limit = env_usize("LEGAL_RAG_AUTH_RATE_LIMIT_IP", 60);
    let account_limit = env_usize("LEGAL_RAG_AUTH_RATE_LIMIT_ACCOUNT", 10);
    let window_secs = env_usize("LEGAL_RAG_AUTH_RATE_LIMIT_WINDOW_SECS", 300) as u64;
    let window = Duration::from_secs(window_secs);
    let allowed = limiter().lock().unwrap().check_all(
        &[(&ip_key, ip_limit), (account_key, account_limit)],
        window,
        Instant::now(),
    );
    if allowed {
        Ok(())
    } else {
        Err(legal_rag_common::Error::TooManyRequests(
            "too many attempts — wait a few minutes and try again".into(),
        )
        .into())
    }
}

/// Rate-limit key for a presented refresh token (never the token
/// itself in a loggable form).
fn token_key(token: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    token.hash(&mut hasher);
    format!("tok:{:016x}", hasher.finish())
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
    rate_limit(&ip, &format!("acct:{}", body.email.trim().to_lowercase()))?;
    let (user, tokens) = state.auth.register(&body.email, &body.password)?;
    Ok(Json(AuthResponse { user: user.into(), tokens }))
}

pub async fn login(
    State(state): State<AppState>,
    ip: ClientIp,
    Json(body): Json<Credentials>,
) -> Result<Json<AuthResponse>, ApiError> {
    rate_limit(&ip, &format!("acct:{}", body.email.trim().to_lowercase()))?;
    let (user, tokens) = state.auth.login(&body.email, &body.password)?;
    Ok(Json(AuthResponse { user: user.into(), tokens }))
}

pub async fn refresh(
    State(state): State<AppState>,
    ip: ClientIp,
    Json(body): Json<RefreshRequest>,
) -> Result<Json<TokenPair>, ApiError> {
    rate_limit(&ip, &token_key(&body.refresh_token))?;
    Ok(Json(state.auth.refresh(&body.refresh_token)?))
}

/// Revoke the presented refresh token server-side. The access
/// token still expires on its own short TTL.
pub async fn logout(
    State(state): State<AppState>,
    ip: ClientIp,
    Json(body): Json<RefreshRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    rate_limit(&ip, &token_key(&body.refresh_token))?;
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
    rate_limit(&ip, &format!("acct:{}", user.email))?;
    Ok(Json(state.auth.change_password(
        &user.id,
        &body.current_password,
        &body.new_password,
    )?))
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
    fn rate_limiter_blocks_after_limit_and_recovers() {
        let mut limiter = RateLimiter::default();
        let window = Duration::from_secs(300);
        let t0 = std::time::Instant::now();
        for _ in 0..10 {
            assert!(limiter.check("acct:a@b.c", 10, window, t0));
        }
        // 11th attempt inside the window is refused…
        assert!(!limiter.check("acct:a@b.c", 10, window, t0));
        // …other accounts are unaffected…
        assert!(limiter.check("acct:other@b.c", 10, window, t0));
        // …and the first account recovers once the window passes.
        assert!(limiter.check(
            "acct:a@b.c",
            10,
            window,
            t0 + Duration::from_secs(301)
        ));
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
