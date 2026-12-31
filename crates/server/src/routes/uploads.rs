//! Chunked upload sessions (Piece 25).
//!
//! A single-shot JSON upload cannot carry a 100 MB file to the public
//! site: the request would be ~133 MB of base64 JSON, the tunnel's
//! WebSocket framing drops messages above ~32 MB, and the edge caps
//! any single request body at 100 MB (all measured live, Piece 25).
//! So large files travel as a sequence of small part requests — each
//! a few MB, comfortably inside every ceiling — and are assembled
//! server-side, then handed to the EXACT same completions as a
//! single-shot upload (`vault::run_upload` / `private_vault::seal_upload`).
//! Small files keep using the single-shot routes unchanged.
//!
//! Sessions live in memory with their parts as temp files; they are
//! owner-scoped, expire after two hours (pruned opportunistically on
//! init), and an unfinished session never touches the corpus.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::Json;
use base64::Engine as _;
use legal_rag_auth::AuthUser;
use legal_rag_common::Error as DomainError;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::state::AppState;

/// The per-file size cap the whole product promises: 100 MB
/// (a 480-page legal binder fits comfortably). Env-tunable via
/// `LEGAL_RAG_MAX_UPLOAD_BYTES`.
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Largest single chunk part the server accepts (decoded bytes). The
/// client sends 4 MiB parts; 8 MiB leaves retry/headroom while staying
/// far below the tunnel's per-message ceiling.
pub const MAX_PART_BYTES: usize = 8 * 1024 * 1024;
/// Parts per session (default 1024; `LEGAL_RAG_MAX_UPLOAD_PARTS`).
/// The client needs 25 parts for a max-size file at 4 MiB/part.
const MAX_PARTS_DEFAULT: u64 = 1024;
/// Concurrent unfinished sessions per user (default 8;
/// `LEGAL_RAG_MAX_UPLOAD_SESSIONS_PER_USER`). Bounds staged disk per
/// user to sessions × per-file cap.
const MAX_SESSIONS_PER_USER_DEFAULT: u64 = 8;
const SESSION_TTL: Duration = Duration::from_secs(2 * 3600);

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

pub fn max_file_bytes() -> u64 {
    env_u64("LEGAL_RAG_MAX_UPLOAD_BYTES", MAX_FILE_BYTES)
}

fn bad_request(msg: impl Into<String>) -> ApiError {
    ApiError(DomainError::BadRequest(msg.into()))
}
fn not_found() -> ApiError {
    ApiError(DomainError::NotFound("upload session not found".to_string()))
}

/// Reject a declared/received size above the per-file cap, with
/// the message the client also shows before sending.
pub fn check_file_size(file_name: &str, len: u64) -> Result<(), ApiError> {
    let cap = max_file_bytes();
    if len > cap {
        return Err(bad_request(format!(
            "{file_name} is {:.1} MB — the limit is {:.0} MB per file",
            len as f64 / 1_048_576.0,
            cap as f64 / 1_048_576.0
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Vault,
    Private,
}

struct Session {
    user_id: String,
    target: Target,
    file_name: String,
    title: Option<String>,
    total_size: u64,
    matter_id: Option<String>,
    parts: HashMap<u32, u64>,
    dir: PathBuf,
    created: Instant,
}

impl Session {
    fn received(&self) -> u64 {
        self.parts.values().sum()
    }
}

fn store() -> &'static Mutex<HashMap<String, Session>> {
    static STORE: OnceLock<Mutex<HashMap<String, Session>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn sessions_root() -> PathBuf {
    std::env::temp_dir().join("legal-rag-chunked-uploads")
}

/// Boot-sweep age gate: far beyond SESSION_TTL (2 h), so a
/// session a live process is still staging into (blue-green: two
/// processes share the temp root) can never be swept from under
/// it. Orphans are reclaimed on a later boot instead.
const ORPHAN_SWEEP_MIN_AGE: Duration = Duration::from_secs(24 * 3600);

/// Boot sweep: sessions live in memory, so staged part dirs from
/// a previous process are orphans — remove the ones older than
/// ORPHAN_SWEEP_MIN_AGE instead of leaking up to sessions×cap per
/// user forever. Younger dirs may belong to a live process and
/// are left alone.
pub fn sweep_orphans() {
    sweep_orphans_in(&sessions_root(), std::time::SystemTime::now());
}

fn sweep_orphans_in(root: &std::path::Path, now: std::time::SystemTime) {
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let old_enough = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > ORPHAN_SWEEP_MIN_AGE);
            if !old_enough {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn create_session(
    target: Target,
    user_id: &str,
    file_name: &str,
    title: Option<String>,
    total_size: u64,
    matter_id: Option<String>,
) -> Result<String, ApiError> {
    check_file_size(file_name, total_size)?;
    if total_size == 0 {
        return Err(bad_request("empty upload"));
    }
    if file_name.trim().is_empty() {
        return Err(bad_request("file_name is required"));
    }
    let mut map = store().lock().unwrap();
    // Opportunistic expiry: stale sessions (and their staged parts)
    // are dropped whenever a new session starts.
    let stale: Vec<String> = map
        .iter()
        .filter(|(_, s)| s.created.elapsed() > SESSION_TTL)
        .map(|(k, _)| k.clone())
        .collect();
    for k in stale {
        if let Some(s) = map.remove(&k) {
            let _ = std::fs::remove_dir_all(&s.dir);
        }
    }
    let max_sessions = env_u64(
        "LEGAL_RAG_MAX_UPLOAD_SESSIONS_PER_USER",
        MAX_SESSIONS_PER_USER_DEFAULT,
    );
    if map.values().filter(|s| s.user_id == user_id).count() as u64 >= max_sessions {
        return Err(ApiError(DomainError::TooManyRequests(format!(
            "too many unfinished uploads — finish or cancel one first (limit {max_sessions})"
        ))));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let dir = sessions_root().join(&id);
    std::fs::create_dir_all(&dir)
        .map_err(|e| bad_request(format!("could not stage upload: {e}")))?;
    map.insert(
        id.clone(),
        Session {
            user_id: user_id.to_string(),
            target,
            file_name: file_name.to_string(),
            title,
            total_size,
            matter_id,
            parts: HashMap::new(),
            dir,
            created: Instant::now(),
        },
    );
    Ok(id)
}

fn write_part(
    id: &str,
    user_id: &str,
    target: Target,
    index: u32,
    bytes: &[u8],
) -> Result<u64, ApiError> {
    if bytes.len() > MAX_PART_BYTES {
        return Err(bad_request(format!(
            "upload part is {:.1} MB — parts may be at most {} MB",
            bytes.len() as f64 / 1_048_576.0,
            MAX_PART_BYTES / 1_048_576
        )));
    }
    let max_parts = env_u64("LEGAL_RAG_MAX_UPLOAD_PARTS", MAX_PARTS_DEFAULT);
    if index as u64 >= max_parts {
        return Err(bad_request(format!(
            "upload part index {index} is out of range — at most {max_parts} parts per file"
        )));
    }
    let mut map = store().lock().unwrap();
    let session = map.get_mut(id).ok_or_else(not_found)?;
    if session.user_id != user_id || session.target != target {
        return Err(not_found());
    }
    // Enforce the declared total BEFORE touching disk: a part that
    // would push the session past its declared size (itself capped
    // at init) is refused and nothing is staged.
    let replaced = session.parts.get(&index).copied().unwrap_or(0);
    let projected = session.received() - replaced + bytes.len() as u64;
    if projected > session.total_size {
        return Err(bad_request("uploaded parts exceed the declared file size"));
    }
    // Temp + rename: a failed overwrite must not destroy the good
    // part already staged (the session map still counts it).
    let path = session.dir.join(format!("{index}.part"));
    let tmp = session
        .dir
        .join(format!("{index}.part.tmp-{}", uuid::Uuid::new_v4()));
    let staged = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, &path));
    if let Err(e) = staged {
        let _ = std::fs::remove_file(&tmp);
        return Err(bad_request(format!("could not stage upload part: {e}")));
    }
    session.parts.insert(index, bytes.len() as u64);
    Ok(session.received())
}

/// Remove a session and assemble its parts. Parts must be contiguous
/// from 0 and sum exactly to the declared size.
fn assemble(id: &str, user_id: &str, target: Target) -> Result<(Session, Vec<u8>), ApiError> {
    let session = {
        let mut map = store().lock().unwrap();
        let s = map.get(id).ok_or_else(not_found)?;
        if s.user_id != user_id || s.target != target {
            return Err(not_found());
        }
        map.remove(id).unwrap()
    };
    let finish = |session: &Session| {
        let _ = std::fs::remove_dir_all(&session.dir);
    };
    let mut indices: Vec<u32> = session.parts.keys().copied().collect();
    indices.sort_unstable();
    if indices.iter().copied().collect::<Vec<_>>()
        != (0..indices.len() as u32).collect::<Vec<_>>()
    {
        finish(&session);
        return Err(bad_request("upload is missing parts"));
    }
    if session.received() != session.total_size {
        let got = session.received();
        let want = session.total_size;
        finish(&session);
        return Err(bad_request(format!(
            "upload incomplete: received {got} of {want} bytes"
        )));
    }
    let mut bytes = Vec::with_capacity(session.total_size as usize);
    for idx in indices {
        let part = std::fs::read(session.dir.join(format!("{idx}.part"))).map_err(|e| {
            finish(&session);
            bad_request(format!("could not read staged upload part: {e}"))
        })?;
        bytes.extend_from_slice(&part);
    }
    finish(&session);
    Ok((session, bytes))
}

fn abort(id: &str, user_id: &str, target: Target) -> Result<(), ApiError> {
    let mut map = store().lock().unwrap();
    let s = map.get(id).ok_or_else(not_found)?;
    if s.user_id != user_id || s.target != target {
        return Err(not_found());
    }
    let s = map.remove(id).unwrap();
    let _ = std::fs::remove_dir_all(&s.dir);
    Ok(())
}

#[derive(Deserialize)]
pub struct InitRequest {
    pub file_name: String,
    pub title: Option<String>,
    pub total_size: u64,
    pub matter_id: Option<String>,
}

#[derive(Deserialize)]
pub struct PartRequest {
    pub content_base64: String,
}

fn decode_part(body: &PartRequest) -> Result<Vec<u8>, ApiError> {
    // Reject before allocating the decoded buffer: base64 expands
    // by 4/3, so anything longer cannot be a legal part.
    if body.content_base64.len() > MAX_PART_BYTES / 3 * 4 + 1024 {
        return Err(bad_request(format!(
            "upload part is too large — parts may be at most {} MB",
            MAX_PART_BYTES / 1_048_576
        )));
    }
    base64::engine::general_purpose::STANDARD
        .decode(body.content_base64.trim())
        .map_err(|e| bad_request(format!("invalid base64 content: {e}")))
}

// ---------- Vault (shared corpus) chunked uploads ----------

pub async fn vault_init(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<InitRequest>,
) -> Result<Json<Value>, ApiError> {
    crate::routes::billing::ensure_quota(&state, &user.id)?;
    let id = create_session(
        Target::Vault,
        &user.id,
        &body.file_name,
        body.title,
        body.total_size,
        body.matter_id,
    )?;
    Ok(Json(json!({ "upload_id": id, "max_part_bytes": MAX_PART_BYTES })))
}

pub async fn vault_part(
    AuthUser(user): AuthUser,
    Path((id, index)): Path<(String, u32)>,
    Json(body): Json<PartRequest>,
) -> Result<Json<Value>, ApiError> {
    let bytes = decode_part(&body)?;
    let received = write_part(&id, &user.id, Target::Vault, index, &bytes)?;
    Ok(Json(json!({ "received": received })))
}

pub async fn vault_complete(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    let (session, bytes) = assemble(&id, &user.id, Target::Vault)?;
    let title = session
        .title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| session.file_name.clone());
    let req = crate::routes::vault::UploadRequest {
        title,
        file_name: session.file_name,
        text: None,
        content_base64: None,
        matter_id: session.matter_id,
        file_password: None,
        jurisdiction: None,
        effective_from: None,
        effective_to: None,
        superseded_by: None,
        forum: None,
        state: None,
        decided_on: None,
        applicant: None,
    };
    // Piece 72: streamed completion (see vault::streaming_ingest_response).
    Ok(crate::routes::vault::streaming_ingest_response(async move {
        crate::routes::vault::run_upload(&state, &user, req, bytes, false)
            .await
            .map(|r| serde_json::to_value(&r).unwrap_or(Value::Null))
    }))
}

pub async fn vault_abort(
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    abort(&id, &user.id, Target::Vault)?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- Confidential vault chunked uploads ----------

fn pv_locked(state: &AppState, user: &legal_rag_auth::User) -> Result<(), ApiError> {
    if !state.private_vault.is_unlocked(&user.id) {
        return Err(bad_request(
            "your confidential vault is locked — unlock it first",
        ));
    }
    Ok(())
}

pub async fn pv_init(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<InitRequest>,
) -> Result<Json<Value>, ApiError> {
    pv_locked(&state, &user)?;
    let id = create_session(
        Target::Private,
        &user.id,
        &body.file_name,
        body.title,
        body.total_size,
        None,
    )?;
    Ok(Json(json!({ "upload_id": id, "max_part_bytes": MAX_PART_BYTES })))
}

pub async fn pv_part(
    AuthUser(user): AuthUser,
    Path((id, index)): Path<(String, u32)>,
    Json(body): Json<PartRequest>,
) -> Result<Json<Value>, ApiError> {
    let bytes = decode_part(&body)?;
    let received = write_part(&id, &user.id, Target::Private, index, &bytes)?;
    Ok(Json(json!({ "received": received })))
}

pub async fn pv_complete(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    pv_locked(&state, &user)?;
    let (session, bytes) = assemble(&id, &user.id, Target::Private)?;
    let req = crate::routes::private_vault::PrivateUpload {
        title: session.title,
        file_name: session.file_name,
        text: None,
        content_base64: None,
        file_password: None,
    };
    // Piece 72: streamed completion (see vault::streaming_ingest_response).
    Ok(crate::routes::vault::streaming_ingest_response(async move {
        crate::routes::private_vault::seal_upload(&state, &user, req, bytes).await
    }))
}

pub async fn pv_abort(
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    abort(&id, &user.id, Target::Private)?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ApiError has no Debug, so unwrap via these helpers.
    fn ok<T>(r: Result<T, ApiError>) -> T {
        match r {
            Ok(v) => v,
            Err(e) => panic!("unexpected error: {}", e.0),
        }
    }
    fn err<T>(r: Result<T, ApiError>) -> String {
        match r {
            Ok(_) => panic!("expected an error"),
            Err(e) => e.0.to_string(),
        }
    }

    #[test]
    fn size_cap_message_names_the_limit() {
        let msg = err(check_file_size("big.pdf", MAX_FILE_BYTES + 1));
        assert!(msg.contains("100 MB"), "{msg}");
        assert!(check_file_size("ok.pdf", MAX_FILE_BYTES).is_ok());
    }

    #[test]
    fn session_round_trip_assembles_in_order() {
        let id = ok(create_session(Target::Vault, "u1", "a.txt", None, 11, None));
        ok(write_part(&id, "u1", Target::Vault, 1, b"world"));
        ok(write_part(&id, "u1", Target::Vault, 0, b"hello "));
        // Another user (or the wrong surface) cannot touch the session.
        assert!(write_part(&id, "u2", Target::Vault, 2, b"!").is_err());
        assert!(assemble(&id, "u1", Target::Private).is_err());
        let (session, bytes) = ok(assemble(&id, "u1", Target::Vault));
        assert_eq!(session.file_name, "a.txt");
        assert_eq!(bytes, b"hello world");
    }

    #[test]
    fn assemble_rejects_gaps_and_short_uploads() {
        let id = ok(create_session(Target::Private, "u1", "b.txt", None, 10, None));
        ok(write_part(&id, "u1", Target::Private, 0, b"12345"));
        ok(write_part(&id, "u1", Target::Private, 2, b"12345"));
        assert!(assemble(&id, "u1", Target::Private).is_err());
        let id = ok(create_session(Target::Private, "u1", "b.txt", None, 10, None));
        ok(write_part(&id, "u1", Target::Private, 0, b"12345"));
        let msg = err(assemble(&id, "u1", Target::Private));
        assert!(msg.contains("incomplete"), "{msg}");
    }

    #[test]
    fn oversize_part_is_rejected_before_any_file_is_left() {
        let id = ok(create_session(Target::Vault, "u-oversize", "a.bin", None, 10, None));
        // Part alone exceeds the declared total: must be refused
        // without staging bytes on disk.
        assert!(write_part(&id, "u-oversize", Target::Vault, 0, &[7u8; 11]).is_err());
        assert!(!sessions_root().join(&id).join("0.part").exists());
        // Cumulative overflow across parts likewise leaves no new file.
        ok(write_part(&id, "u-oversize", Target::Vault, 0, &[7u8; 6]));
        assert!(write_part(&id, "u-oversize", Target::Vault, 1, &[7u8; 5]).is_err());
        assert!(!sessions_root().join(&id).join("1.part").exists());
        ok(abort(&id, "u-oversize", Target::Vault));
    }

    #[test]
    fn parts_per_session_are_capped() {
        let id = ok(create_session(
            Target::Vault,
            "u-parts",
            "a.bin",
            None,
            MAX_FILE_BYTES,
            None,
        ));
        for i in 0..1024u32 {
            ok(write_part(&id, "u-parts", Target::Vault, i, b"x"));
        }
        assert!(write_part(&id, "u-parts", Target::Vault, 1024, b"x").is_err());
        ok(abort(&id, "u-parts", Target::Vault));
    }

    #[test]
    fn concurrent_sessions_per_user_are_capped() {
        let mut ids = Vec::new();
        for _ in 0..8 {
            ids.push(ok(create_session(Target::Vault, "u-sessions", "a.bin", None, 10, None)));
        }
        assert!(create_session(Target::Vault, "u-sessions", "a.bin", None, 10, None).is_err());
        // Another user is unaffected.
        let other = ok(create_session(Target::Vault, "u-other", "a.bin", None, 10, None));
        ok(abort(&other, "u-other", Target::Vault));
        for id in ids {
            ok(abort(&id, "u-sessions", Target::Vault));
        }
    }

    #[test]
    fn oversize_sessions_are_refused_at_init() {
        assert!(create_session(Target::Vault, "u1", "big.pdf", None, MAX_FILE_BYTES + 1, None).is_err());
        assert!(create_session(Target::Vault, "u1", "empty.pdf", None, 0, None).is_err());
    }

    #[test]
    fn failed_part_overwrite_keeps_the_good_part() {
        let id = ok(create_session(Target::Vault, "u-overwrite", "a.bin", None, 5, None));
        ok(write_part(&id, "u-overwrite", Target::Vault, 0, b"hello"));
        // Sabotage the part path so the overwrite cannot land:
        // replace the file with a non-empty directory.
        let part = sessions_root().join(&id).join("0.part");
        std::fs::remove_file(&part).unwrap();
        std::fs::create_dir(&part).unwrap();
        std::fs::write(part.join("blocker"), b"x").unwrap();
        assert!(write_part(&id, "u-overwrite", Target::Vault, 0, b"world").is_err());
        // Session accounting still reflects the good part, and no
        // temp file is left behind.
        let leftovers: Vec<_> = std::fs::read_dir(sessions_root().join(&id))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        std::fs::remove_dir_all(&part).unwrap();
        std::fs::write(&part, b"hello").unwrap();
        let (_session, bytes) = ok(assemble(&id, "u-overwrite", Target::Vault));
        assert_eq!(bytes, b"hello");
    }

    #[test]
    fn boot_sweep_is_age_gated_so_live_sessions_survive() {
        let root = std::env::temp_dir().join(format!(
            "legal-rag-sweep-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(root.join("live-a")).unwrap();
        std::fs::write(root.join("live-a").join("0.part"), b"12345").unwrap();
        std::fs::create_dir_all(root.join("live-b")).unwrap();
        // A second process booting now (blue-green) must not wipe
        // this process's live staged sessions from the shared
        // temp root.
        sweep_orphans_in(&root, std::time::SystemTime::now());
        assert!(root.join("live-a").exists());
        assert!(root.join("live-b").exists());
        // Once older than the sweep age they are orphans: removed.
        sweep_orphans_in(
            &root,
            std::time::SystemTime::now() + ORPHAN_SWEEP_MIN_AGE + Duration::from_secs(60),
        );
        assert!(!root.join("live-a").exists());
        assert!(!root.join("live-b").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
