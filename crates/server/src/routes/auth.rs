//! `/api/v1/auth/*` — registration, login, refresh, OIDC.
//!
//! Credential endpoints (register/login/refresh/password) are
//! failure-rate-limited in memory per client IP and per
//! account/token bucket, each endpoint with its own IP bucket
//! (login failures never block password change): defaults 60
//! failures per IP and 10 per account per 5 minutes (successes
//! clear the account bucket), env-tunable
//! (`LEGAL_RAG_AUTH_RATE_LIMIT_IP`,
//! `LEGAL_RAG_AUTH_RATE_LIMIT_ACCOUNT`,
//! `LEGAL_RAG_AUTH_RATE_LIMIT_WINDOW_SECS`). Attempts reserve
//! their slot atomically before the credential check, so
//! concurrent guessing cannot slip past a check-then-record gap;
//! a success releases the reservation. Over the limit is a plain
//! 429. shortcut: per-process only — a restart resets the
//! counters, and multiple replicas would each count separately;
//! move to a shared store if the server ever scales out.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, SocketAddr};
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
/// Only failures consume the budget: an attempt reserves a slot
/// in both buckets up front (atomically, under the lock), a
/// failure keeps it, a success releases the IP slot and clears
/// the account bucket. Buckets are separate per endpoint, IP
/// included, so login failures never lock password change and
/// knowing a victim's email cannot lock them out of a correct
/// login for long.
///
/// Keys are bounded: at most MAX_LIMITER_KEYS, `order` holding
/// exactly the live keys oldest-recorded first (refreshed on
/// every record, duplicates impossible). Eviction takes expired
/// keys first, then the oldest-idle non-saturated key, so
/// flooding fresh keys evicts the flood's own keys and cannot
/// reset a saturated (actively throttled) bucket; only when
/// every key is saturated does the oldest-idle go. Expired keys
/// are also swept amortized (one full scan per 1024 operations).
const MAX_LIMITER_KEYS: usize = 10_000;

struct Bucket {
    hits: VecDeque<Instant>,
    limit: usize,
}

#[derive(Default)]
struct RateLimiter {
    hits: HashMap<String, Bucket>,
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
                .retain(|_, b| b.hits.back().is_some_and(|t| now.duration_since(*t) < window));
            self.order.retain(|k| self.hits.contains_key(k));
        }
    }

    fn remove_key(&mut self, key: &str) {
        self.hits.remove(key);
        self.order.retain(|k| k != key);
    }

    /// Evict one key to make room: expired first (they sit at the
    /// front — order is by last record), then oldest-idle
    /// non-saturated, then oldest-idle overall. Keys in `protect`
    /// (the attempt being recorded) are never evicted.
    /// shortcut: the non-saturated scan is O(keys) when every key
    /// is saturated; saturating 10k buckets costs an attacker
    /// 100k failures first, and the scan is hash lookups only.
    fn evict_one(&mut self, window: Duration, now: Instant, protect: &[&str]) -> bool {
        while let Some(front) = self.order.front() {
            if protect.contains(&front.as_str()) {
                break;
            }
            let expired = self
                .hits
                .get(front)
                .is_some_and(|b| b.hits.back().is_none_or(|t| now.duration_since(*t) >= window));
            if !expired {
                break;
            }
            let front = self.order.pop_front().unwrap();
            self.hits.remove(&front);
            return true;
        }
        // Remove by index: a retain-scan per eviction would make
        // key-flooding quadratic in string compares.
        let mut oldest_idle: Option<usize> = None;
        for (idx, key) in self.order.iter().enumerate() {
            if protect.contains(&key.as_str()) {
                continue;
            }
            if oldest_idle.is_none() {
                oldest_idle = Some(idx);
            }
            let saturated = self.hits.get_mut(key).is_some_and(|b| {
                Self::prune(&mut b.hits, window, now);
                b.hits.len() >= b.limit
            });
            if !saturated {
                let key = self.order.remove(idx).unwrap();
                self.hits.remove(&key);
                return true;
            }
        }
        match oldest_idle {
            Some(idx) => {
                let key = self.order.remove(idx).unwrap();
                self.hits.remove(&key);
                true
            }
            None => false,
        }
    }

    /// Atomically check both budgets and reserve this attempt in
    /// every bucket. `None` = over the limit, nothing recorded.
    /// A kept reservation is the failure record; a success
    /// releases it (see `release`).
    fn reserve(
        &mut self,
        keys: &[(&str, usize)],
        window: Duration,
        now: Instant,
    ) -> Option<Instant> {
        self.sweep(window, now);
        let over = keys.iter().any(|(key, limit)| {
            self.hits.get_mut(*key).is_some_and(|b| {
                Self::prune(&mut b.hits, window, now);
                b.hits.len() >= *limit
            })
        });
        if over {
            return None;
        }
        let protect: Vec<&str> = keys.iter().map(|(k, _)| *k).collect();
        for (key, limit) in keys {
            match self.hits.get_mut(*key) {
                Some(bucket) => {
                    bucket.limit = *limit;
                    // Refresh recency: actively failing buckets
                    // drift to the back, idle ones to eviction.
                    self.order.retain(|k| k != key);
                    self.order.push_back(key.to_string());
                }
                None => {
                    while self.hits.len() >= MAX_LIMITER_KEYS
                        && self.evict_one(window, now, &protect)
                    {}
                    self.order.push_back(key.to_string());
                    self.hits.insert(
                        key.to_string(),
                        Bucket { hits: VecDeque::new(), limit: *limit },
                    );
                }
            }
            let bucket = self.hits.get_mut(*key).unwrap();
            Self::prune(&mut bucket.hits, window, now);
            bucket.hits.push_back(now);
        }
        Some(now)
    }

    /// Give back one reserved slot (the attempt succeeded).
    /// Removing any hit stamped `at` is count-equivalent.
    fn release(&mut self, key: &str, at: Instant) {
        let empty = match self.hits.get_mut(key) {
            Some(bucket) => {
                if let Some(pos) = bucket.hits.iter().position(|t| *t == at) {
                    bucket.hits.remove(pos);
                }
                bucket.hits.is_empty()
            }
            None => false,
        };
        if empty {
            self.remove_key(key);
        }
    }

    fn clear(&mut self, key: &str) {
        self.remove_key(key);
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

/// Per-endpoint IP bucket: login failures from an IP must never
/// block password change (or register/refresh) from the same IP.
fn ip_key(endpoint: &str, ip: &str) -> String {
    format!("ip:{endpoint}:{ip}")
}

/// One reserved attempt. Kept = failure record; on success call
/// `attempt_succeeded` to release the IP slot and clear the
/// account bucket.
struct Attempt {
    ip_key: String,
    bucket: String,
    at: Instant,
}

/// Reserve this attempt against the endpoint's IP bucket and the
/// account/token bucket, atomically; 429 when either is over its
/// failure budget.
fn reserve_attempt(ip: &ClientIp, endpoint: &str, bucket: &str) -> Result<Attempt, ApiError> {
    let ip_key = ip_key(endpoint, &ip.0);
    let keys = [
        (ip_key.as_str(), env_usize("LEGAL_RAG_AUTH_RATE_LIMIT_IP", 60)),
        (bucket, env_usize("LEGAL_RAG_AUTH_RATE_LIMIT_ACCOUNT", 10)),
    ];
    let at = limiter()
        .lock()
        .unwrap()
        .reserve(&keys, limit_window(), Instant::now());
    match at {
        Some(at) => Ok(Attempt { ip_key, bucket: bucket.to_string(), at }),
        None => Err(legal_rag_common::Error::TooManyRequests(
            "too many attempts — wait a few minutes and try again".into(),
        )
        .into()),
    }
}

/// A success consumes no budget: release the IP reservation and
/// clear the account/token bucket (earlier failures from this IP
/// against other accounts stay counted).
fn attempt_succeeded(attempt: &Attempt) {
    let mut limiter = limiter().lock().unwrap();
    limiter.release(&attempt.ip_key, attempt.at);
    limiter.clear(&attempt.bucket);
}

/// Client IP for rate limiting. Proxy headers (`CF-Connecting-IP`,
/// else the LAST `X-Forwarded-For` hop — the one the nearest
/// proxy appended; earlier hops are client-supplied) are only
/// believed when the socket peer is loopback/private or
/// `LEGAL_RAG_TRUST_PROXY_HEADERS=1`: prod runs behind Cloudflare
/// + nginx on the same host with the server bound to loopback, so
/// the peer is loopback and the headers are the proxy's word.
/// Directly exposed, a public peer's headers are client-spoofed
/// and ignored in favour of the socket peer. Set the env opt-in
/// only when the proxy peer is public AND the origin cannot be
/// reached except through that proxy.
pub struct ClientIp(String);

fn trust_proxy_headers(peer: Option<IpAddr>, env_opt_in: bool) -> bool {
    env_opt_in
        || peer.is_some_and(|ip| {
            ip.is_loopback()
                || match ip {
                    IpAddr::V4(v4) => v4.is_private(),
                    // Unique-local fc00::/7.
                    IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00,
                }
        })
}

fn pick_client_ip(cf: Option<&str>, xff: Option<&str>) -> Option<String> {
    let parse = |v: &str| v.trim().parse::<IpAddr>().ok().map(|ip| ip.to_string());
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
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip());
        let env_opt_in = std::env::var("LEGAL_RAG_TRUST_PROXY_HEADERS")
            .is_ok_and(|v| v.trim() == "1");
        if trust_proxy_headers(peer, env_opt_in) {
            let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok());
            if let Some(ip) =
                pick_client_ip(header("cf-connecting-ip"), header("x-forwarded-for"))
            {
                return Ok(ClientIp(ip));
            }
        }
        Ok(ClientIp(
            peer.map(|ip| ip.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        ))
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
    let attempt = reserve_attempt(&ip, "register", &bucket)?;
    match state.auth.register(&body.email, &body.password) {
        Ok((user, tokens)) => {
            attempt_succeeded(&attempt);
            Ok(Json(AuthResponse { user: user.into(), tokens }))
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn login(
    State(state): State<AppState>,
    ip: ClientIp,
    Json(body): Json<Credentials>,
) -> Result<Json<AuthResponse>, ApiError> {
    let bucket = bucket_key("login", &body.email.trim().to_lowercase());
    let attempt = reserve_attempt(&ip, "login", &bucket)?;
    match state.auth.login(&body.email, &body.password) {
        Ok((user, tokens)) => {
            attempt_succeeded(&attempt);
            Ok(Json(AuthResponse { user: user.into(), tokens }))
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn refresh(
    State(state): State<AppState>,
    ip: ClientIp,
    Json(body): Json<RefreshRequest>,
) -> Result<Json<TokenPair>, ApiError> {
    let bucket = bucket_key("refresh", &body.refresh_token);
    let attempt = reserve_attempt(&ip, "refresh", &bucket)?;
    match state.auth.refresh(&body.refresh_token) {
        Ok(pair) => {
            attempt_succeeded(&attempt);
            Ok(Json(pair))
        }
        Err(e) => Err(e.into()),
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
    let attempt = reserve_attempt(&ip, "password", &bucket)?;
    match state
        .auth
        .change_password(&user.id, &body.current_password, &body.new_password)
    {
        Ok(pair) => {
            attempt_succeeded(&attempt);
            Ok(Json(pair))
        }
        Err(e) => Err(e.into()),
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
    fn reservation_is_atomic_and_success_releases_it() {
        let mut limiter = RateLimiter::default();
        let window = Duration::from_secs(300);
        let t0 = Instant::now();
        let keys = [("ip:login:1.2.3.4", 60), ("login:acct:a", 10)];
        // In-flight attempts count immediately: the 11th concurrent
        // attempt is refused before any failure is recorded, so
        // parallel guessing cannot slip past the check.
        let mut held = Vec::new();
        for _ in 0..10 {
            held.push(limiter.reserve(&keys, window, t0).expect("under limit"));
        }
        assert!(limiter.reserve(&keys, window, t0).is_none());
        // Success releases the IP reservation and clears the account
        // bucket: a correct login consumes no budget.
        for at in held {
            limiter.release("ip:login:1.2.3.4", at);
        }
        limiter.clear("login:acct:a");
        assert!(limiter.reserve(&keys, window, t0).is_some());
        // Kept reservations are failures: 10 saturate the account,
        // the window passing recovers it.
        let mut limiter = RateLimiter::default();
        for _ in 0..10 {
            assert!(limiter.reserve(&keys, window, t0).is_some());
        }
        assert!(limiter.reserve(&keys, window, t0).is_none());
        assert!(limiter
            .reserve(&keys, window, t0 + Duration::from_secs(301))
            .is_some());
    }

    #[test]
    fn ip_bucket_is_per_endpoint() {
        // Login failures from an IP never block password change
        // (or register/refresh) from the same IP.
        let mut limiter = RateLimiter::default();
        let window = Duration::from_secs(300);
        let t0 = Instant::now();
        let login_ip = ip_key("login", "1.2.3.4");
        for i in 0..60 {
            let acct = format!("login:acct:{i}");
            assert!(limiter
                .reserve(&[(&login_ip, 60), (&acct, 10)], window, t0)
                .is_some());
        }
        let acct = "login:acct:next";
        assert!(limiter
            .reserve(&[(&login_ip, 60), (acct, 10)], window, t0)
            .is_none());
        let password_ip = ip_key("password", "1.2.3.4");
        assert!(limiter
            .reserve(&[(&password_ip, 60), ("password:acct:a", 10)], window, t0)
            .is_some());
    }

    #[test]
    fn eviction_cannot_reset_active_buckets() {
        let mut limiter = RateLimiter::default();
        let window = Duration::from_secs(300);
        let t0 = Instant::now();
        // Saturate a victim bucket first (oldest insertion).
        for _ in 0..10 {
            assert!(limiter.reserve(&[("login:acct:victim", 10)], window, t0).is_some());
        }
        // Flood far past the key cap with fresh one-hit keys: they
        // must evict each other (oldest idle), never the saturated
        // victim, and order stays bounded and duplicate-free.
        for i in 0..30_000 {
            let key = format!("login:acct:flood:{i}");
            limiter.reserve(&[(&key, 10)], window, t0);
        }
        assert!(limiter.hits.len() <= MAX_LIMITER_KEYS);
        assert_eq!(limiter.order.len(), limiter.hits.len());
        let mut seen = std::collections::HashSet::new();
        assert!(limiter.order.iter().all(|k| seen.insert(k)));
        assert!(
            limiter.reserve(&[("login:acct:victim", 10)], window, t0).is_none(),
            "victim bucket was reset by eviction"
        );
        // clear + re-record must not leave a stale order entry that
        // later evicts the live bucket.
        limiter.clear("login:acct:victim");
        assert_eq!(limiter.order.len(), limiter.hits.len());
        for _ in 0..10 {
            assert!(limiter.reserve(&[("login:acct:victim", 10)], window, t0).is_some());
        }
        assert_eq!(limiter.order.len(), limiter.hits.len());
        for i in 0..30_000 {
            let key = format!("login:acct:flood2:{i}");
            limiter.reserve(&[(&key, 10)], window, t0);
        }
        assert!(limiter.reserve(&[("login:acct:victim", 10)], window, t0).is_none());
    }

    #[test]
    fn proxy_headers_only_trusted_from_local_peer_or_env() {
        use std::net::IpAddr;
        let peer = |s: &str| s.parse::<IpAddr>().ok();
        // Prod: Cloudflare + nginx on the same host, server bound to
        // loopback — the socket peer is loopback/private, headers
        // are the proxy's word.
        assert!(trust_proxy_headers(peer("127.0.0.1"), false));
        assert!(trust_proxy_headers(peer("::1"), false));
        assert!(trust_proxy_headers(peer("10.0.0.5"), false));
        assert!(trust_proxy_headers(peer("192.168.1.5"), false));
        assert!(trust_proxy_headers(peer("172.16.0.5"), false));
        assert!(trust_proxy_headers(peer("fd00::5"), false));
        // Directly exposed: a public peer's CF/XFF headers are
        // client-spoofed and must be ignored.
        assert!(!trust_proxy_headers(peer("203.0.113.7"), false));
        assert!(!trust_proxy_headers(peer("2001:db8::7"), false));
        assert!(!trust_proxy_headers(None, false));
        // Explicit opt-in for a proxy on a public peer address.
        assert!(trust_proxy_headers(peer("203.0.113.7"), true));
        assert!(trust_proxy_headers(None, true));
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
        // ConnectInfo so the loopback peer makes XFF trustworthy,
        // exactly like prod behind local nginx.
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });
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
