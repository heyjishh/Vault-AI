//! High-level authentication operations.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use legal_rag_common::{Config, Error, Result};

use crate::jwt::{issue_token_pair, validate_token, Claims, TokenKind, TokenPair};
use crate::password::{hash_password, verify_password};
use crate::store::{User, UserStore, ROLE_ADMIN};

/// Live refresh sessions kept per user; older ones are evicted
/// (their refresh tokens stop working, access tokens still expire
/// naturally). Bounds the in-memory registry.
const MAX_LIVE_REFRESH_PER_USER: usize = 20;

/// Coordinates user management and token issuance.
#[derive(Clone)]
pub struct AuthService {
    store: Arc<dyn UserStore>,
    jwt_secret: String,
    access_ttl_secs: i64,
    refresh_ttl_secs: i64,
    admin_emails: Vec<String>,
    /// Live refresh tokens: jti → (user_id, exp). Refresh tokens are
    /// single-use — rotation removes the presented jti and registers
    /// its successor, so a stolen token dies on reuse, logout, or
    /// password change instead of living until expiry.
    /// shortcut: in-memory only — a restart invalidates all refresh
    /// tokens (users re-login; access tokens still expire on their
    /// own TTL). Persist jtis alongside users if that ever matters.
    live_refresh: Arc<Mutex<HashMap<String, (String, i64)>>>,
    /// Rotated-out refresh jtis (tombstones): replaying one is the
    /// theft signal that revokes the whole family. Tokens revoked
    /// by logout/password change are NOT tombstoned, so presenting
    /// one cannot nuke the user's fresh sessions.
    spent_refresh: Arc<Mutex<HashMap<String, (String, i64)>>>,
}

impl AuthService {
    pub fn new(store: Arc<dyn UserStore>, config: &Config) -> Self {
        Self {
            store,
            jwt_secret: config.jwt.secret.clone(),
            access_ttl_secs: config.jwt.access_ttl_secs,
            refresh_ttl_secs: config.jwt.refresh_ttl_secs,
            admin_emails: config.admin_emails.clone(),
            live_refresh: Arc::new(Mutex::new(HashMap::new())),
            spent_refresh: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn revoke_all_refresh(&self, user_id: &str) {
        self.live_refresh
            .lock()
            .unwrap()
            .retain(|_, (uid, _)| uid != user_id);
    }

    /// Promote a user to admin when their email is configured as one.
    fn maybe_promote(&self, user: User) -> Result<User> {
        if user.role != ROLE_ADMIN && self.admin_emails.iter().any(|e| e == &user.email) {
            if let Some(promoted) = self.store.set_role(&user.id, ROLE_ADMIN)? {
                return Ok(promoted);
            }
        }
        Ok(user)
    }

    /// Register a new user and return a token pair.
    pub fn register(&self, email: &str, password: &str) -> Result<(User, TokenPair)> {
        let hash = hash_password(password)?;
        let user = self.maybe_promote(self.store.create_user(email, &hash)?)?;
        let tokens = self.issue_for(&user)?;
        Ok((user, tokens))
    }

    /// Verify credentials and return a token pair.
    pub fn login(&self, email: &str, password: &str) -> Result<(User, TokenPair)> {
        let user = self
            .store
            .find_by_email(email)?
            .ok_or_else(|| Error::Auth("invalid email or password".into()))?;
        if !verify_password(password, &user.password_hash)? {
            return Err(Error::Auth("invalid email or password".into()));
        }
        let user = self.maybe_promote(user)?;
        let tokens = self.issue_for(&user)?;
        Ok((user, tokens))
    }

    /// Exchange a refresh token for a fresh pair (rotation). The
    /// presented token is single-use: replaying a rotated-out token
    /// revokes all of the user's refresh sessions.
    pub fn refresh(&self, refresh_token: &str) -> Result<TokenPair> {
        let claims = validate_token(refresh_token, &self.jwt_secret, TokenKind::Refresh)?;
        let live = {
            let mut map = self.live_refresh.lock().unwrap();
            match map.remove(&claims.jti) {
                Some((uid, exp)) if uid == claims.sub => {
                    // Tombstone the rotated-out token until its exp.
                    self.spent_refresh
                        .lock()
                        .unwrap()
                        .insert(claims.jti.clone(), (uid, exp));
                    true
                }
                _ => false,
            }
        };
        if !live {
            // Replay of a rotated-out token = possible theft: kill
            // every session. A merely unknown/revoked token (logout,
            // password change, restart) is just refused.
            let replayed = self
                .spent_refresh
                .lock()
                .unwrap()
                .get(&claims.jti)
                .is_some_and(|(uid, _)| uid == &claims.sub);
            if replayed {
                self.revoke_all_refresh(&claims.sub);
            }
            return Err(Error::Auth(
                "refresh token revoked — sign in again".into(),
            ));
        }
        let user = self
            .store
            .find_by_id(&claims.sub)?
            .ok_or_else(|| Error::Auth("user no longer exists".into()))?;
        self.issue_for(&user)
    }

    /// Revoke the presented refresh token (one session). Idempotent:
    /// unknown/expired/garbage tokens are simply already dead.
    pub fn logout(&self, refresh_token: &str) {
        if let Ok(claims) = validate_token(refresh_token, &self.jwt_secret, TokenKind::Refresh) {
            self.live_refresh.lock().unwrap().remove(&claims.jti);
        }
    }

    /// Change a user's password after verifying the current one.
    /// Revokes every refresh session and returns a fresh pair for
    /// the caller, so other devices must sign in again.
    pub fn change_password(
        &self,
        user_id: &str,
        current_password: &str,
        new_password: &str,
    ) -> Result<TokenPair> {
        let user = self
            .store
            .find_by_id(user_id)?
            .ok_or_else(|| Error::Auth("user no longer exists".into()))?;
        // OIDC-only users have no usable password hash; that reads
        // as "current password incorrect", never a bypass.
        if !verify_password(current_password, &user.password_hash).unwrap_or(false) {
            return Err(Error::Auth("current password is incorrect".into()));
        }
        let hash = hash_password(new_password)?;
        let user = self
            .store
            .set_password_hash(user_id, &hash)?
            .ok_or_else(|| Error::Auth("user no longer exists".into()))?;
        self.revoke_all_refresh(user_id);
        self.issue_for(&user)
    }

    /// Resolve a bearer access token to its user.
    pub fn authenticate(&self, access_token: &str) -> Result<User> {
        let claims = validate_token(access_token, &self.jwt_secret, TokenKind::Access)?;
        self.store
            .find_by_id(&claims.sub)?
            .ok_or_else(|| Error::Auth("user no longer exists".into()))
    }

    /// Upsert a user that authenticated via OIDC (passwordless).
    pub fn upsert_oidc_user(&self, email: &str) -> Result<User> {
        if let Some(user) = self.store.find_by_email(email)? {
            return self.maybe_promote(user);
        }
        // Random unusable password hash marker; OIDC users never log in locally.
        let user = self.store.create_user(email, "oidc:external")?;
        self.maybe_promote(user)
    }

    // --- Command Center (admin) operations ---------------------------------

    /// Resolve a user by email (background legs keyed by owner
    /// email, e.g. alert watches, need the owner's identity).
    pub fn find_by_email(&self, email: &str) -> Result<Option<User>> {
        self.store.find_by_email(email)
    }

    /// All users, oldest first.
    pub fn list_users(&self) -> Result<Vec<User>> {
        self.store.list_users()
    }

    /// Delete a user by id.
    pub fn delete_user(&self, id: &str) -> Result<bool> {
        self.revoke_all_refresh(id);
        self.store.delete_user(id)
    }

    /// Set a user's role; returns the updated user.
    pub fn set_user_role(&self, id: &str, role: &str) -> Result<Option<User>> {
        self.store.set_role(id, role)
    }

    pub fn issue_for(&self, user: &User) -> Result<TokenPair> {
        let (pair, refresh_jti) = issue_token_pair(
            &user.id,
            &user.email,
            &self.jwt_secret,
            self.access_ttl_secs,
            self.refresh_ttl_secs,
        )?;
        let now = chrono::Utc::now().timestamp();
        self.spent_refresh
            .lock()
            .unwrap()
            .retain(|_, (_, exp)| *exp > now);
        let mut map = self.live_refresh.lock().unwrap();
        map.retain(|_, (_, exp)| *exp > now);
        // Evict this user's oldest sessions beyond the cap.
        let mut mine: Vec<(String, i64)> = map
            .iter()
            .filter(|(_, (uid, _))| uid == &user.id)
            .map(|(jti, (_, exp))| (jti.clone(), *exp))
            .collect();
        mine.sort_by_key(|(_, exp)| *exp);
        while mine.len() >= MAX_LIVE_REFRESH_PER_USER {
            let (oldest, _) = mine.remove(0);
            map.remove(&oldest);
        }
        map.insert(refresh_jti, (user.id.clone(), now + self.refresh_ttl_secs));
        Ok(pair)
    }

    /// Validate an access token and return its claims (for middleware).
    pub fn validate_access(&self, token: &str) -> Result<Claims> {
        validate_token(token, &self.jwt_secret, TokenKind::Access)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::InMemoryUserStore;

    fn service() -> AuthService {
        let config = Config {
            server_addr: String::new(),
            jwt: legal_rag_common::JwtConfig {
                secret: "test-secret".into(),
                access_ttl_secs: 900,
                refresh_ttl_secs: 3600,
            },
            s3: None,
            embedding: legal_rag_common::EmbeddingConfig {
                url: String::new(),
                api_key: None,
                model: String::new(),
                dims: 8,
            },
            llm: legal_rag_common::LlmConfig {
                url: String::new(),
                api_key: None,
                model: String::new(),
                provider: legal_rag_common::LlmProvider::OpenAi,
                region: None,
                reasoning_effort: None,
            },
            private_embedding: None,
            private_llm: None,
            oidc: None,
            batch: legal_rag_common::BedrockBatchConfig {
                model_id: String::new(),
                region: String::new(),
                role_arn: None,
                input_bucket: String::new(),
                input_prefix: String::new(),
                output_bucket: String::new(),
                output_prefix: String::new(),
                job_name_prefix: String::new(),
                reasoning_effort: "low".into(),
            },
            chunk_size: 100,
            chunk_overlap: 10,
            default_top_k: 5,
            admin_emails: vec!["boss@example.com".into()],
        };
        AuthService::new(Arc::new(InMemoryUserStore::new()), &config)
    }

    #[test]
    fn register_login_refresh_flow() {
        let svc = service();
        let (user, _) = svc.register("dev@example.com", "s3cret-pw!").unwrap();
        let (_, pair) = svc.login("dev@example.com", "s3cret-pw!").unwrap();
        assert!(svc.login("dev@example.com", "wrong").is_err());
        let authed = svc.authenticate(&pair.access_token).unwrap();
        assert_eq!(authed.id, user.id);
        let pair2 = svc.refresh(&pair.refresh_token).unwrap();
        assert!(svc.authenticate(&pair2.access_token).is_ok());
    }

    #[test]
    fn refresh_token_is_single_use_and_reuse_revokes_the_family() {
        let svc = service();
        svc.register("dev@example.com", "s3cret-pw!").unwrap();
        let (_, pair) = svc.login("dev@example.com", "s3cret-pw!").unwrap();
        let pair2 = svc.refresh(&pair.refresh_token).unwrap();
        // Replaying the rotated-out token is theft-shaped: rejected,
        // and the legitimately rotated successor dies with it.
        assert!(svc.refresh(&pair.refresh_token).is_err());
        assert!(svc.refresh(&pair2.refresh_token).is_err());
        // A fresh login still works.
        let (_, pair3) = svc.login("dev@example.com", "s3cret-pw!").unwrap();
        assert!(svc.refresh(&pair3.refresh_token).is_ok());
    }

    #[test]
    fn logout_revokes_the_refresh_token() {
        let svc = service();
        svc.register("dev@example.com", "s3cret-pw!").unwrap();
        let (_, pair) = svc.login("dev@example.com", "s3cret-pw!").unwrap();
        svc.logout(&pair.refresh_token);
        assert!(svc.refresh(&pair.refresh_token).is_err());
        // Logout is idempotent and tolerates garbage.
        svc.logout(&pair.refresh_token);
        svc.logout("not-a-token");
    }

    #[test]
    fn password_change_revokes_all_refresh_tokens() {
        let svc = service();
        let (user, pair) = svc.register("dev@example.com", "s3cret-pw!").unwrap();
        let (_, other_session) = svc.login("dev@example.com", "s3cret-pw!").unwrap();
        assert!(svc
            .change_password(&user.id, "wrong-current", "new-password-1")
            .is_err());
        let fresh = svc
            .change_password(&user.id, "s3cret-pw!", "new-password-1")
            .unwrap();
        // Every pre-change refresh token is dead; the fresh pair works.
        assert!(svc.refresh(&pair.refresh_token).is_err());
        assert!(svc.refresh(&other_session.refresh_token).is_err());
        assert!(svc.refresh(&fresh.refresh_token).is_ok());
        assert!(svc.login("dev@example.com", "s3cret-pw!").is_err());
        assert!(svc.login("dev@example.com", "new-password-1").is_ok());
    }
}
