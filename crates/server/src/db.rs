//! Postgres system database (RDS) — transport, loading, snapshots.
//!
//! Design (see the RDS migration task):
//!
//! * **tokio-postgres, not sqlx.** crates.io is blocked by the VM's
//!   egress proxy and sqlx is not in the registry cache; tokio-postgres
//!   0.7 is already a dependency of the rag crate (SereneDB) and
//!   resolves offline. Only runtime-checked SQL is used — no
//!   compile-time macros, so the code compiles with no live DB.
//! * **No chrono/serde_json features on tokio-postgres** in this
//!   lockfile: timestamps travel as `SystemTime`, JSON binds as
//!   `serde_json::Value` (the `::jsonb` casts in SQL give the
//!   placeholders their type). (Read back the same way: JSONB columns
//!   are selected as `col::text`.)
//! * **One connection, one writer task.** Every write goes through a
//!   bounded mpsc channel, in order; reads (startup load, manifest
//!   resume) go through the same connection via oneshot replies. A
//!   single connection is plenty for this system DB — a handful of
//!   writes per user action. The writer reconnects (3 tries, backoff)
//!   if the connection drops, retries the in-flight job once, and
//!   otherwise logs + counts the failure instead of crashing the
//!   server. A crash between the in-memory change and the writer
//!   flushing loses at most that one write.
//! * **Stores keep their in-memory `RwLock` caches.** Their (sync)
//!   mutation methods enqueue a targeted write after the in-memory
//!   change; `save()` writes the JSON file only when no writer is
//!   attached (tests / no-DB mode). The server binary requires
//!   `DATABASE_URL` and fails fast without it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use tokio::sync::{mpsc, oneshot};
use tokio_postgres::{Client, NoTls, Row};
use tracing::{info, warn};

use legal_rag_auth::UserSnapshot;
use legal_rag_rag::{
    citator_v2::StoredV2Edge, graph::Entity, graph::Relation, DocStatusRecord, DocumentInfo,
    TreatmentEdge,
};

use crate::activity::ActivityEvent;
use crate::agent_chat::{ChatMessage, ChatThread};
use crate::annotations::AnnotationRecord;
use crate::billing::{Payment, PaymentSettings, Subscription, UsagePeriod};
use crate::edits::EditRecord;
use crate::golden::{GoldenRule, RunSummary};
use crate::cases::{CaseTask, Hearing, Party};
use crate::matters::Matter;
use crate::prompts::Prompt;
use crate::runs::RunRecord;
use crate::settings::Settings;
use crate::spaces::Space;

/// Schema migration SQL (applied by the migrate-json-to-pg binary).
/// Both migrations are idempotent (`IF NOT EXISTS` throughout), so
/// applying the concatenation to an existing database is additive.
pub const SCHEMA_SQL: &str = concat!(
    include_str!("../../../migrations/001_system_db.sql"),
    "\n",
    include_str!("../../../migrations/002_case_management.sql")
);

// ---------------------------------------------------------------------------
// Parameters and writes
// ---------------------------------------------------------------------------

/// One bound parameter. JSON values bind as `serde_json::Value`
/// (postgres-types accepts Value for JSON/JSONB — a String does
/// NOT: `&str` only accepts text-like types, so a String bound to
/// a `::jsonb` placeholder fails `to_sql_checked`); timestamps
/// travel as `SystemTime`.
#[derive(Debug, Clone)]
pub enum DbParam {
    Text(String),
    TextOpt(Option<String>),
    Int(i64),
    IntOpt(Option<i64>),
    Bool(bool),
    Time(SystemTime),
    TimeOpt(Option<SystemTime>),
    Json(serde_json::Value),
    /// Nullable JSONB: None binds SQL NULL (not JSON `null`).
    JsonOpt(Option<serde_json::Value>),
}

impl DbParam {
    pub fn text(s: impl Into<String>) -> Self {
        DbParam::Text(s.into())
    }
    pub fn text_opt(s: Option<String>) -> Self {
        DbParam::TextOpt(s)
    }
    pub fn int(v: i64) -> Self {
        DbParam::Int(v)
    }
    pub fn int_usize(v: usize) -> Self {
        DbParam::Int(v as i64)
    }
    pub fn int_u64(v: u64) -> Self {
        DbParam::Int(v as i64)
    }
    pub fn bool(v: bool) -> Self {
        DbParam::Bool(v)
    }
    pub fn time(t: DateTime<Utc>) -> Self {
        DbParam::Time(t.into())
    }
    pub fn time_opt(t: Option<DateTime<Utc>>) -> Self {
        DbParam::TimeOpt(t.map(SystemTime::from))
    }
    pub fn json<T: serde::Serialize>(v: &T) -> Self {
        DbParam::Json(serde_json::to_value(v).unwrap_or(serde_json::Value::Null))
    }
    pub fn json_opt<T: serde::Serialize>(v: Option<&T>) -> Self {
        DbParam::JsonOpt(
            v.map(|x| serde_json::to_value(x).unwrap_or(serde_json::Value::Null)),
        )
    }

    fn to_boxed(&self) -> Box<dyn tokio_postgres::types::ToSql + Send + Sync> {
        match self {
            DbParam::Text(s) => Box::new(s.clone()),
            DbParam::TextOpt(s) => Box::new(s.clone()),
            DbParam::Int(v) => Box::new(*v),
            DbParam::IntOpt(v) => Box::new(*v),
            DbParam::Bool(v) => Box::new(*v),
            DbParam::Time(t) => Box::new(*t),
            DbParam::TimeOpt(t) => Box::new(*t),
            DbParam::Json(v) => Box::new(v.clone()),
            DbParam::JsonOpt(v) => Box::new(v.clone()),
        }
    }
}

/// One unit of work for the writer: a single statement, or a batch run
/// inside one transaction (used by the 5-minute snapshots, which replace
/// a whole table atomically: DELETE + INSERTs).
#[derive(Debug, Clone)]
pub enum DbWrite {
    Sql { sql: String, params: Vec<DbParam> },
    Batch(Vec<DbWrite>),
}

impl DbWrite {
    pub fn sql(sql: impl Into<String>, params: Vec<DbParam>) -> Self {
        DbWrite::Sql {
            sql: sql.into(),
            params,
        }
    }
}

fn boxed_params(
    params: &[DbParam],
) -> Vec<Box<dyn tokio_postgres::types::ToSql + Send + Sync>> {
    params.iter().map(|p| p.to_boxed()).collect()
}

fn refs_of<'a>(
    boxed: &'a [Box<dyn tokio_postgres::types::ToSql + Send + Sync>],
) -> Vec<&'a (dyn tokio_postgres::types::ToSql + Sync)> {
    boxed
        .iter()
        .map(|b| b.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect()
}

/// Flatten a write tree into its leaf statements (batches nest).
fn collect_leaves<'a>(write: &'a DbWrite, out: &mut Vec<&'a DbWrite>) {
    match write {
        DbWrite::Sql { .. } => out.push(write),
        DbWrite::Batch(writes) => {
            for w in writes {
                collect_leaves(w, out);
            }
        }
    }
}

/// Execute one write against a live client.
pub async fn execute(client: &mut Client, write: &DbWrite) -> Result<u64, tokio_postgres::Error> {
    match write {
        DbWrite::Sql { sql, params } => {
            let boxed = boxed_params(params);
            let refs = refs_of(&boxed);
            client.execute(sql.as_str(), &refs[..]).await
        }
        DbWrite::Batch(_) => {
            let tx = client.transaction().await?;
            let mut leaves = Vec::new();
            collect_leaves(write, &mut leaves);
            let mut total = 0u64;
            for leaf in leaves {
                let DbWrite::Sql { sql, params } = leaf else {
                    continue;
                };
                let boxed = boxed_params(params);
                let refs = refs_of(&boxed);
                total += tx.execute(sql.as_str(), &refs[..]).await?;
            }
            tx.commit().await?;
            Ok(total)
        }
    }
}

// ---------------------------------------------------------------------------
// Writer handle + background task
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct DbStats {
    pub queued: AtomicU64,
    pub applied: AtomicU64,
    pub failed: AtomicU64,
    pub dropped: AtomicU64,
}

enum DbJob {
    Write(DbWrite),
    Query {
        sql: String,
        params: Vec<DbParam>,
        reply: oneshot::Sender<Result<Vec<Row>, String>>,
    },
    Flush {
        ack: oneshot::Sender<()>,
    },
}

/// Cloneable handle to the background writer. Safe to hold in stores:
/// `enqueue` is sync and never blocks the caller.
#[derive(Debug, Clone)]
pub struct DbWriterHandle {
    tx: mpsc::Sender<DbJob>,
    pub stats: Arc<DbStats>,
}

impl DbWriterHandle {
    /// Fire-and-forget, in order. When the channel is full or the
    /// writer is gone the write is dropped and counted, never panics.
    pub fn enqueue(&self, write: DbWrite) {
        self.stats.queued.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = self.tx.try_send(DbJob::Write(write)) {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
            warn!(error = %e, "system-db writer unavailable; write dropped");
        }
    }

    pub fn enqueue_sql(&self, sql: impl Into<String>, params: Vec<DbParam>) {
        self.enqueue(DbWrite::sql(sql, params));
    }

    /// Wait until every write enqueued so far has been applied.
    /// Used at shutdown (and by the migration binary's flush step).
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(DbJob::Flush { ack: tx }).await.is_err() {
            return;
        }
        let _ = rx.await;
    }

    /// One SELECT against the writer's connection.
    pub async fn query(
        &self,
        sql: &str,
        params: Vec<DbParam>,
    ) -> Result<Vec<Row>, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DbJob::Query {
                sql: sql.to_string(),
                params,
                reply: tx,
            })
            .await
            .map_err(|_| "system-db writer is gone".to_string())?;
        rx.await.map_err(|_| "system-db writer dropped the query".to_string())?
    }
}

async fn connect(url: &str) -> Result<Client, tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            warn!(error = %e, "system-db connection ended");
        }
    });
    Ok(client)
}

/// Start the writer task. Fails fast when the URL is bad or the
/// database is unreachable — the server must not boot against a
/// missing system DB.
pub async fn spawn_writer(
    database_url: &str,
) -> Result<(DbWriterHandle, tokio::task::JoinHandle<()>), String> {
    let client = connect(database_url)
        .await
        .map_err(|e| format!("cannot connect to system DB: {e}"))?;
    let (tx, rx) = mpsc::channel::<DbJob>(4096);
    let stats = Arc::new(DbStats::default());
    let handle = DbWriterHandle {
        tx,
        stats: stats.clone(),
    };
    let url = database_url.to_string();
    let join = tokio::spawn(writer_loop(client, url, rx, stats));
    Ok((handle, join))
}

async fn run_query(
    client: &Client,
    sql: &str,
    params: &[DbParam],
) -> Result<Vec<Row>, tokio_postgres::Error> {
    let boxed: Vec<Box<dyn tokio_postgres::types::ToSql + Send + Sync>> =
        params.iter().map(|p| p.to_boxed()).collect();
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        boxed.iter().map(|b| b.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
    client.query(sql, &refs[..]).await
}

/// The server-side message behind a tokio-postgres error, when the
/// server sent one. `Display` for these errors is terse (`db error`
/// with no detail), so logs and the migration binary use this to
/// name the actual failure (constraint, FK, type).
pub fn db_error_detail(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(d) => format!("{} (code {:?})", d.message(), d.code()),
        None => e.to_string(),
    }
}

async fn writer_loop(
    mut client: Client,
    url: String,
    mut rx: mpsc::Receiver<DbJob>,
    stats: Arc<DbStats>,
) {
    while let Some(job) = rx.recv().await {
        match job {
            DbJob::Write(write) => {
                match execute(&mut client, &write).await {
                    Ok(_) => {
                        stats.applied.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        warn!(error = %e, detail = %db_error_detail(&e), "system-db write failed; reconnecting and retrying once");
                        if client.is_closed() {
                            match reconnect(&url).await {
                                Ok(c) => client = c,
                                Err(e) => {
                                    stats.failed.fetch_add(1, Ordering::Relaxed);
                                    warn!(error = %e, detail = %db_error_detail(&e), "system-db reconnect failed; write lost");
                                    continue;
                                }
                            }
                            match execute(&mut client, &write).await {
                                Ok(_) => {
                                    stats.applied.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(e) => {
                                    stats.failed.fetch_add(1, Ordering::Relaxed);
                                    warn!(error = %e, detail = %db_error_detail(&e), "system-db write failed after reconnect; write lost");
                                }
                            }
                        } else {
                            stats.failed.fetch_add(1, Ordering::Relaxed);
                            warn!(error = %e, detail = %db_error_detail(&e), "system-db write failed; write lost");
                        }
                    }
                }
            }
            DbJob::Query { sql, params, reply } => {
                let result = run_query(&client, &sql, &params)
                    .await
                    .map_err(|e| e.to_string());
                let _ = reply.send(result);
            }
            DbJob::Flush { ack } => {
                let _ = ack.send(());
            }
        }
    }
    info!("system-db writer stopped (channel closed)");
}

async fn reconnect(url: &str) -> Result<Client, tokio_postgres::Error> {
    let mut delay = Duration::from_millis(200);
    let mut last: Option<tokio_postgres::Error> = None;
    for _ in 0..3 {
        match connect(url).await {
            Ok(c) => return Ok(c),
            Err(e) => {
                last = Some(e);
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
        }
    }
    Err(last.expect("reconnect loop always sets last"))
}

/// Read `DATABASE_URL` from the environment. The server fails fast
/// without it (see main.rs) — there is no JSON fallback for the
/// system DB.
pub fn database_url_from_env() -> Result<String, String> {
    std::env::var("DATABASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "DATABASE_URL is not set — the system DB (RDS PostgreSQL) is required; \
             set DATABASE_URL=postgres://<user>:<password>@<rds-endpoint>:5432/<db>"
                .to_string()
        })
}

/// Redact the password out of a Postgres connection URL for logs and
/// error messages: `postgres://user:password@host:5432/db` becomes
/// `postgres://user:***@host:5432/db`. Host, port, database and query
/// string are kept, so the hint stays useful for debugging, but the
/// password can never reach a log line. Input that cannot be parsed
/// as a URL (no `://`) is replaced wholesale — a keyword/value-style
/// string could carry `password=...`, so none of it is ever printed.
/// A URL without userinfo, or a user without a password, has nothing
/// to hide and is returned unchanged.
pub fn redact_database_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<redacted-database-url>".to_string();
    };
    // Userinfo is everything before the LAST '@' — a password may
    // itself contain '@'.
    let Some((userinfo, hostpart)) = rest.rsplit_once('@') else {
        return url.to_string();
    };
    match userinfo.split_once(':') {
        Some((user, _password)) => format!("{scheme}://{user}:***@{hostpart}"),
        None => url.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Row decoding helpers
// ---------------------------------------------------------------------------

fn row_json<T: DeserializeOwned>(row: &Row, idx: usize) -> Result<T, String> {
    let text: String = row
        .try_get(idx)
        .map_err(|e| format!("column {idx}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("column {idx} is not valid JSON: {e}"))
}

fn row_time(row: &Row, idx: usize) -> Result<DateTime<Utc>, String> {
    let st: SystemTime = row
        .try_get(idx)
        .map_err(|e| format!("column {idx}: {e}"))?;
    Ok(DateTime::<Utc>::from(st))
}

fn row_opt_time(row: &Row, idx: usize) -> Result<Option<DateTime<Utc>>, String> {
    let st: Option<SystemTime> = row
        .try_get(idx)
        .map_err(|e| format!("column {idx}: {e}"))?;
    Ok(st.map(DateTime::<Utc>::from))
}

fn row_opt_text(row: &Row, idx: usize) -> Result<Option<String>, String> {
    row.try_get(idx).map_err(|e| format!("column {idx}: {e}"))
}

// ---------------------------------------------------------------------------
// Startup load
// ---------------------------------------------------------------------------

/// Everything the server restores from Postgres at boot.
#[derive(Debug, Default)]
pub struct LoadedState {
    pub users: Vec<UserSnapshot>,
    pub threads: Vec<ChatThread>,
    pub runs: Vec<RunRecord>,
    pub activity: Vec<ActivityEvent>,
    pub matters: Vec<Matter>,
    pub parties: Vec<Party>,
    pub hearings: Vec<Hearing>,
    pub case_tasks: Vec<CaseTask>,
    pub documents: HashMap<String, DocumentInfo>,
    pub doc_status: HashMap<String, DocStatusRecord>,
    pub settings: Settings,
    pub prompts: Vec<Prompt>,
    pub stars: HashMap<String, Vec<String>>,
    pub spaces: Vec<Space>,
    pub annotations: Vec<AnnotationRecord>,
    pub subscriptions: HashMap<String, Subscription>,
    pub usage: HashMap<String, UsagePeriod>,
    pub payments: Vec<Payment>,
    pub billing_settings: PaymentSettings,
    pub edits: Vec<EditRecord>,
    pub rules: Vec<GoldenRule>,
    pub last_run: Option<RunSummary>,
    pub entities: Vec<Entity>,
    pub relations: Vec<Relation>,
    pub citator: Vec<TreatmentEdge>,
    pub citator_v2: Vec<StoredV2Edge>,
}

/// Load every moved table. Missing tables (schema not applied yet)
/// surface as an error naming the migration step.
pub async fn load_all(handle: &DbWriterHandle) -> Result<LoadedState, String> {
    let mut out = LoadedState::default();

    for row in handle
        .query(
            "SELECT id, email, password_hash, created_at, role FROM users ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.users.push(UserSnapshot {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            email: row.try_get(1).map_err(|e| e.to_string())?,
            password_hash: row.try_get(2).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 3)?,
            role: row.try_get(4).map_err(|e| e.to_string())?,
        });
    }

    // Threads + their messages (messages are a separate table).
    let mut thread_idx: HashMap<String, usize> = HashMap::new();
    for row in handle
        .query(
            "SELECT id, owner_email, matter_id, matter_ids::text, title, events::text, profile, created_at, updated_at \
             FROM agent_chats ORDER BY updated_at",
            vec![],
        )
        .await?
    {
        let thread = ChatThread {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            owner_email: row.try_get(1).map_err(|e| e.to_string())?,
            matter_id: row_opt_text(&row, 2)?,
            matter_ids: row_json(&row, 3)?,
            title: row.try_get(4).map_err(|e| e.to_string())?,
            messages: Vec::new(),
            events: row_json(&row, 5)?,
            profile: row.try_get(6).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 7)?,
            updated_at: row_time(&row, 8)?,
        };
        thread_idx.insert(thread.id.clone(), out.threads.len());
        out.threads.push(thread);
    }
    for row in handle
        .query(
            "SELECT thread_id, idx, role, text, created_at, run_id, tokens, stopped, \
             trace::text, citations::text, edit_ids::text, export_ids::text, doc_ids::text, thinking::text \
             FROM chat_messages ORDER BY thread_id, idx",
            vec![],
        )
        .await?
    {
        let thread_id: String = row.try_get(0).map_err(|e| e.to_string())?;
        let Some(&ti) = thread_idx.get(&thread_id) else {
            continue;
        };
        out.threads[ti].messages.push(ChatMessage {
            role: row.try_get(2).map_err(|e| e.to_string())?,
            text: row.try_get(3).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 4)?,
            run_id: row_opt_text(&row, 5)?,
            tokens: row
                .try_get::<usize, i64>(6)
                .map_err(|e| e.to_string())? as u64,
            stopped: row_opt_text(&row, 7)?,
            trace: row_json(&row, 8)?,
            citations: row_json(&row, 9)?,
            edit_ids: row_json(&row, 10)?,
            export_ids: row_json(&row, 11)?,
            doc_ids: row_json(&row, 12)?,
            thinking: row_json(&row, 13)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, owner_email, kind, name, input, status, steps, tokens, report, error, trace::text, created_at \
             FROM agent_runs ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.runs.push(RunRecord {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            owner_email: row.try_get(1).map_err(|e| e.to_string())?,
            kind: row.try_get(2).map_err(|e| e.to_string())?,
            name: row.try_get(3).map_err(|e| e.to_string())?,
            input: row.try_get(4).map_err(|e| e.to_string())?,
            status: row.try_get(5).map_err(|e| e.to_string())?,
            steps: row.try_get::<usize, i64>(6).map_err(|e| e.to_string())? as usize,
            tokens: row.try_get::<usize, i64>(7).map_err(|e| e.to_string())? as u64,
            report: row.try_get(8).map_err(|e| e.to_string())?,
            error: row_opt_text(&row, 9)?,
            trace: row_json(&row, 10)?,
            created_at: row_time(&row, 11)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, user_id, user_email, kind, title, detail, matter_id, result_excerpt, payload::text, citations, tokens, created_at \
             FROM activity ORDER BY created_at",
            vec![],
        )
        .await?
    {
        let payload_text: Option<String> = row_opt_text(&row, 8)?;
        out.activity.push(ActivityEvent {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            user_id: row.try_get(1).map_err(|e| e.to_string())?,
            user_email: row.try_get(2).map_err(|e| e.to_string())?,
            kind: row.try_get(3).map_err(|e| e.to_string())?,
            title: row.try_get(4).map_err(|e| e.to_string())?,
            detail: row.try_get(5).map_err(|e| e.to_string())?,
            matter_id: row_opt_text(&row, 6)?,
            result_excerpt: row.try_get(7).map_err(|e| e.to_string())?,
            payload: match payload_text {
                Some(t) => Some(serde_json::from_str(&t).map_err(|e| e.to_string())?),
                None => None,
            },
            citations: row.try_get::<usize, i64>(9).map_err(|e| e.to_string())? as usize,
            tokens: row.try_get::<usize, i64>(10).map_err(|e| e.to_string())? as u64,
            created_at: row_time(&row, 11)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, title, client, kind, status, notes, document_ids::text, is_default, space_id, created_by, created_at, updated_at, \
             case_number, cnr, court, bench, case_type, stage, filing_date, client_id, responsible_user_id \
             FROM matters ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.matters.push(Matter {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            title: row.try_get(1).map_err(|e| e.to_string())?,
            client: row.try_get(2).map_err(|e| e.to_string())?,
            kind: row.try_get(3).map_err(|e| e.to_string())?,
            status: row.try_get(4).map_err(|e| e.to_string())?,
            notes: row.try_get(5).map_err(|e| e.to_string())?,
            document_ids: row_json(&row, 6)?,
            is_default: row.try_get(7).map_err(|e| e.to_string())?,
            space_id: row_opt_text(&row, 8)?,
            created_by: row.try_get(9).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 10)?,
            updated_at: row_time(&row, 11)?,
            case_number: row_opt_text(&row, 12)?,
            cnr: row_opt_text(&row, 13)?,
            court: row_opt_text(&row, 14)?,
            bench: row_opt_text(&row, 15)?,
            case_type: row_opt_text(&row, 16)?,
            stage: row_opt_text(&row, 17)?,
            filing_date: row_opt_time(&row, 18)?,
            client_id: row_opt_text(&row, 19)?,
            responsible_user_id: row_opt_text(&row, 20)?,
        });
    }

    // Case records (migration 002): parties, hearings, tasks.
    for row in handle
        .query(
            "SELECT id, matter_id, space_id, name, role, advocate, contact, created_by, created_at, updated_at \
             FROM case_parties ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.parties.push(Party {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            matter_id: row.try_get(1).map_err(|e| e.to_string())?,
            space_id: row.try_get(2).map_err(|e| e.to_string())?,
            name: row.try_get(3).map_err(|e| e.to_string())?,
            role: row.try_get(4).map_err(|e| e.to_string())?,
            advocate: row_opt_text(&row, 5)?,
            contact: row_opt_text(&row, 6)?,
            created_by: row.try_get(7).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 8)?,
            updated_at: row_time(&row, 9)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, matter_id, space_id, hearing_at, court, bench, purpose, outcome, next_date, order_document_id, created_by, created_at, updated_at \
             FROM hearings ORDER BY hearing_at",
            vec![],
        )
        .await?
    {
        out.hearings.push(Hearing {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            matter_id: row.try_get(1).map_err(|e| e.to_string())?,
            space_id: row.try_get(2).map_err(|e| e.to_string())?,
            hearing_at: row_time(&row, 3)?,
            court: row_opt_text(&row, 4)?,
            bench: row_opt_text(&row, 5)?,
            purpose: row.try_get(6).map_err(|e| e.to_string())?,
            outcome: row_opt_text(&row, 7)?,
            next_date: row_opt_time(&row, 8)?,
            order_document_id: row_opt_text(&row, 9)?,
            created_by: row.try_get(10).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 11)?,
            updated_at: row_time(&row, 12)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, matter_id, space_id, title, due_at, assignee_user_id, status, priority, kind, completed_at, completion_note, created_by, created_at, updated_at \
             FROM case_tasks ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.case_tasks.push(CaseTask {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            matter_id: row.try_get(1).map_err(|e| e.to_string())?,
            space_id: row.try_get(2).map_err(|e| e.to_string())?,
            title: row.try_get(3).map_err(|e| e.to_string())?,
            due_at: row_opt_time(&row, 4)?,
            assignee_user_id: row_opt_text(&row, 5)?,
            status: row.try_get(6).map_err(|e| e.to_string())?,
            priority: row.try_get(7).map_err(|e| e.to_string())?,
            kind: row.try_get(8).map_err(|e| e.to_string())?,
            completed_at: row_opt_time(&row, 9)?,
            completion_note: row_opt_text(&row, 10)?,
            created_by: row.try_get(11).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 12)?,
            updated_at: row_time(&row, 13)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, title, source_uri, chars, chunks, chunk_ids::text, ingested_at, meta::text, uploaded_by \
             FROM documents ORDER BY ingested_at",
            vec![],
        )
        .await?
    {
        let doc = DocumentInfo {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            title: row.try_get(1).map_err(|e| e.to_string())?,
            source_uri: row.try_get(2).map_err(|e| e.to_string())?,
            chars: row.try_get::<usize, i64>(3).map_err(|e| e.to_string())? as usize,
            chunks: row.try_get::<usize, i64>(4).map_err(|e| e.to_string())? as usize,
            chunk_ids: row_json(&row, 5)?,
            ingested_at: row_time(&row, 6)?,
            meta: row_json(&row, 7)?,
            uploaded_by: row_opt_text(&row, 8)?,
        };
        out.documents.insert(doc.id.clone(), doc);
    }
    for row in handle
        .query(
            "SELECT doc_id, file_name, status, error, chunks, modal_items, updated_at FROM document_status",
            vec![],
        )
        .await?
    {
        let status_str: String = row.try_get(2).map_err(|e| e.to_string())?;
        let status = match status_str.as_str() {
            "pending" => legal_rag_rag::DocStatus::Pending,
            "processing" => legal_rag_rag::DocStatus::Processing,
            "ready" => legal_rag_rag::DocStatus::Ready,
            _ => legal_rag_rag::DocStatus::Failed,
        };
        let rec = DocStatusRecord {
            doc_id: row.try_get(0).map_err(|e| e.to_string())?,
            file_name: row.try_get(1).map_err(|e| e.to_string())?,
            status,
            error: row_opt_text(&row, 3)?,
            chunks: row.try_get::<usize, i64>(4).map_err(|e| e.to_string())? as usize,
            modal_items: row.try_get::<usize, i64>(5).map_err(|e| e.to_string())? as usize,
            updated_at: row_time(&row, 6)?,
        };
        out.doc_status.insert(rec.doc_id.clone(), rec);
    }

    if let Some(row) = handle
        .query("SELECT value::text FROM settings WHERE key = 'settings'", vec![])
        .await?
        .into_iter()
        .next()
    {
        out.settings = row_json(&row, 0)?;
    }
    for row in handle
        .query(
            "SELECT id, title, body, category, owner_email, shared, suggested, created_at, updated_at \
             FROM prompts ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.prompts.push(Prompt {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            title: row.try_get(1).map_err(|e| e.to_string())?,
            body: row.try_get(2).map_err(|e| e.to_string())?,
            category: row.try_get(3).map_err(|e| e.to_string())?,
            owner_email: row_opt_text(&row, 4)?,
            shared: row.try_get(5).map_err(|e| e.to_string())?,
            suggested: row.try_get(6).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 7)?,
            updated_at: row_time(&row, 8)?,
        });
    }
    for row in handle
        .query("SELECT user_email, prompt_id FROM prompt_stars", vec![])
        .await?
    {
        let user: String = row.try_get(0).map_err(|e| e.to_string())?;
        let prompt: String = row.try_get(1).map_err(|e| e.to_string())?;
        out.stars.entry(user).or_default().push(prompt);
    }

    for row in handle
        .query(
            "SELECT id, name, owner_id, members::text, created_at, updated_at FROM spaces ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.spaces.push(Space {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            name: row.try_get(1).map_err(|e| e.to_string())?,
            owner_id: row.try_get(2).map_err(|e| e.to_string())?,
            members: row_json(&row, 3)?,
            created_at: row_time(&row, 4)?,
            updated_at: row_time(&row, 5)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, question, answer, citations::text, qvec::text, scope_doc_ids::text, corpus_fp, source, created_by, created_at, enabled \
             FROM annotations ORDER BY created_at",
            vec![],
        )
        .await?
    {
        let scope_text: Option<String> = row_opt_text(&row, 5)?;
        out.annotations.push(AnnotationRecord {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            question: row.try_get(1).map_err(|e| e.to_string())?,
            answer: row.try_get(2).map_err(|e| e.to_string())?,
            citations: row_json(&row, 3)?,
            qvec: row_json(&row, 4)?,
            scope_doc_ids: match scope_text {
                Some(t) => Some(serde_json::from_str(&t).map_err(|e| e.to_string())?),
                None => None,
            },
            corpus_fp: row.try_get(6).map_err(|e| e.to_string())?,
            source: row.try_get(7).map_err(|e| e.to_string())?,
            created_by: row.try_get(8).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 9)?,
            enabled: row.try_get(10).map_err(|e| e.to_string())?,
        });
    }

    for row in handle
        .query(
            "SELECT user_id, plan_id, status, period_start, period_end, updated_at FROM billing_subscriptions",
            vec![],
        )
        .await?
    {
        let sub = Subscription {
            user_id: row.try_get(0).map_err(|e| e.to_string())?,
            plan_id: row.try_get(1).map_err(|e| e.to_string())?,
            status: row.try_get(2).map_err(|e| e.to_string())?,
            period_start: row_time(&row, 3)?,
            period_end: row_time(&row, 4)?,
            updated_at: row_time(&row, 5)?,
        };
        out.subscriptions.insert(sub.user_id.clone(), sub);
    }
    for row in handle
        .query(
            "SELECT user_id, period_start, llm_prompt_tokens, llm_completion_tokens, embedding_tokens FROM billing_usage",
            vec![],
        )
        .await?
    {
        let usage = UsagePeriod {
            period_start: row_time(&row, 1)?,
            llm_prompt_tokens: row.try_get::<usize, i64>(2).map_err(|e| e.to_string())? as u64,
            llm_completion_tokens: row.try_get::<usize, i64>(3).map_err(|e| e.to_string())? as u64,
            embedding_tokens: row.try_get::<usize, i64>(4).map_err(|e| e.to_string())? as u64,
        };
        let user_id: String = row.try_get(0).map_err(|e| e.to_string())?;
        out.usage.insert(user_id, usage);
    }
    for row in handle
        .query(
            "SELECT id, order_id, user_id, user_email, plan_id, amount_inr, provider, provider_payment_id, checkout_url, status, utr, created_at, completed_at \
             FROM billing_payments ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.payments.push(Payment {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            order_id: row.try_get(1).map_err(|e| e.to_string())?,
            user_id: row.try_get(2).map_err(|e| e.to_string())?,
            user_email: row.try_get(3).map_err(|e| e.to_string())?,
            plan_id: row.try_get(4).map_err(|e| e.to_string())?,
            amount_inr: row.try_get::<usize, i64>(5).map_err(|e| e.to_string())? as u64,
            provider: row.try_get(6).map_err(|e| e.to_string())?,
            provider_payment_id: row_opt_text(&row, 7)?,
            checkout_url: row_opt_text(&row, 8)?,
            status: row.try_get(9).map_err(|e| e.to_string())?,
            utr: row_opt_text(&row, 10)?,
            created_at: row_time(&row, 11)?,
            completed_at: row_opt_time(&row, 12)?,
        });
    }
    if let Some(row) = handle
        .query(
            "SELECT value::text FROM billing_settings WHERE key = 'settings'",
            vec![],
        )
        .await?
        .into_iter()
        .next()
    {
        out.billing_settings = row_json(&row, 0)?;
    }

    for row in handle
        .query(
            "SELECT id, owner_email, owner_id, source, kind, matter_id, chunk_count, format, doc_id, root_doc_id, doc_title, instruction, status, edited_text, text_hash, diff::text, run_id, created_at, decided_at, approver, result_doc_id, version, receipt \
             FROM document_edits ORDER BY created_at",
            vec![],
        )
        .await?
    {
        let version: Option<i64> = row.try_get(21).map_err(|e| e.to_string())?;
        out.edits.push(EditRecord {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            owner_email: row.try_get(1).map_err(|e| e.to_string())?,
            owner_id: row.try_get(2).map_err(|e| e.to_string())?,
            source: row.try_get(3).map_err(|e| e.to_string())?,
            kind: row.try_get(4).map_err(|e| e.to_string())?,
            matter_id: row_opt_text(&row, 5)?,
            chunk_count: row.try_get::<usize, i64>(6).map_err(|e| e.to_string())? as usize,
            format: row_opt_text(&row, 7)?,
            doc_id: row.try_get(8).map_err(|e| e.to_string())?,
            root_doc_id: row.try_get(9).map_err(|e| e.to_string())?,
            doc_title: row.try_get(10).map_err(|e| e.to_string())?,
            instruction: row.try_get(11).map_err(|e| e.to_string())?,
            status: row.try_get(12).map_err(|e| e.to_string())?,
            edited_text: row.try_get(13).map_err(|e| e.to_string())?,
            text_hash: row.try_get(14).map_err(|e| e.to_string())?,
            diff: row_json(&row, 15)?,
            run_id: row_opt_text(&row, 16)?,
            created_at: row_time(&row, 17)?,
            decided_at: row_opt_time(&row, 18)?,
            approver: row_opt_text(&row, 19)?,
            result_doc_id: row_opt_text(&row, 20)?,
            version: version.map(|v| v as usize),
            receipt: row_opt_text(&row, 22)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, question, expected_terms::text, expected_sources::text, notes, source, created_at, last_result::text \
             FROM golden_rules ORDER BY created_at",
            vec![],
        )
        .await?
    {
        let last_text: Option<String> = row_opt_text(&row, 7)?;
        out.rules.push(GoldenRule {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            question: row.try_get(1).map_err(|e| e.to_string())?,
            expected_terms: row_json(&row, 2)?,
            expected_sources: row_json(&row, 3)?,
            notes: row.try_get(4).map_err(|e| e.to_string())?,
            source: row.try_get(5).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 6)?,
            last_result: match last_text {
                Some(t) => Some(serde_json::from_str(&t).map_err(|e| e.to_string())?),
                None => None,
            },
        });
    }
    if let Some(row) = handle
        .query("SELECT value::text FROM golden_meta WHERE key = 'last_run'", vec![])
        .await?
        .into_iter()
        .next()
    {
        out.last_run = Some(row_json(&row, 0)?);
    }

    for row in handle
        .query("SELECT name, kind, description, chunk_ids::text FROM graph_entities", vec![])
        .await?
    {
        out.entities.push(Entity {
            name: row.try_get(0).map_err(|e| e.to_string())?,
            kind: row.try_get(1).map_err(|e| e.to_string())?,
            description: row.try_get(2).map_err(|e| e.to_string())?,
            chunk_ids: row_json(&row, 3)?,
        });
    }
    for row in handle
        .query("SELECT from_name, to_name, description, chunk_ids::text FROM graph_relations", vec![])
        .await?
    {
        out.relations.push(Relation {
            from: row.try_get(0).map_err(|e| e.to_string())?,
            to: row.try_get(1).map_err(|e| e.to_string())?,
            description: row.try_get(2).map_err(|e| e.to_string())?,
            chunk_ids: row_json(&row, 3)?,
        });
    }

    for row in handle
        .query(
            "SELECT target, kind, source_doc_id, source_chunk_id, source_title, passage FROM citator_edges",
            vec![],
        )
        .await?
    {
        let kind_str: String = row.try_get(1).map_err(|e| e.to_string())?;
        let kind = match kind_str.as_str() {
            "overruled" => legal_rag_rag::citator::TreatmentKind::Overruled,
            "followed" => legal_rag_rag::citator::TreatmentKind::Followed,
            "distinguished" => legal_rag_rag::citator::TreatmentKind::Distinguished,
            "applied" => legal_rag_rag::citator::TreatmentKind::Applied,
            "affirmed" => legal_rag_rag::citator::TreatmentKind::Affirmed,
            other => {
                warn!(kind = %other, "unknown citator kind in DB; skipping edge");
                continue;
            }
        };
        out.citator.push(TreatmentEdge {
            target: row.try_get(0).map_err(|e| e.to_string())?,
            kind,
            source_doc_id: row.try_get(2).map_err(|e| e.to_string())?,
            source_chunk_id: row.try_get(3).map_err(|e| e.to_string())?,
            source_title: row_opt_text(&row, 4)?,
            passage: row.try_get(5).map_err(|e| e.to_string())?,
        });
    }
    for row in handle
        .query(
            "SELECT target_name, target_doc_id, kind, source_doc_id, source_chunk_id, source_title, passage, linkage \
             FROM citator_v2_edges",
            vec![],
        )
        .await?
    {
        let kind_str: String = row.try_get(2).map_err(|e| e.to_string())?;
        let kind = match kind_str.as_str() {
            "overruled" => legal_rag_rag::citator_v2::StoredV2Kind::Overruled,
            "reversed" => legal_rag_rag::citator_v2::StoredV2Kind::Reversed,
            "followed" => legal_rag_rag::citator_v2::StoredV2Kind::Followed,
            "distinguished" => legal_rag_rag::citator_v2::StoredV2Kind::Distinguished,
            "applied" => legal_rag_rag::citator_v2::StoredV2Kind::Applied,
            "affirmed" => legal_rag_rag::citator_v2::StoredV2Kind::Affirmed,
            other => {
                warn!(kind = %other, "unknown citator-v2 kind in DB; skipping edge");
                continue;
            }
        };
        out.citator_v2.push(StoredV2Edge {
            target_name: row.try_get(0).map_err(|e| e.to_string())?,
            target_doc_id: row_opt_text(&row, 1)?,
            kind,
            source_doc_id: row.try_get(3).map_err(|e| e.to_string())?,
            source_chunk_id: row.try_get(4).map_err(|e| e.to_string())?,
            source_title: row_opt_text(&row, 5)?,
            passage: row.try_get(6).map_err(|e| e.to_string())?,
            linkage: row_opt_text(&row, 7)?,
        });
    }

    info!(
        users = out.users.len(),
        threads = out.threads.len(),
        runs = out.runs.len(),
        activity = out.activity.len(),
        matters = out.matters.len(),
        parties = out.parties.len(),
        hearings = out.hearings.len(),
        case_tasks = out.case_tasks.len(),
        documents = out.documents.len(),
        "system state loaded from Postgres"
    );
    Ok(out)
}

// ---------------------------------------------------------------------------
// Chunk manifest — resume reads
// ---------------------------------------------------------------------------

/// Doc ids whose every manifest row is `done`: the resume record for
/// full-corpus chunking. A doc counts as done only when all of its
/// chunks are done; a doc with any pending/processing/failed row — or
/// with no rows at all (e.g. textless/modal-only) — is NOT done and
/// is a candidate for (re)submission. The chunking driver queries
/// this to skip docs that are already done.
pub async fn manifest_done_doc_ids(handle: &DbWriterHandle) -> Result<Vec<String>, String> {
    let rows = handle
        .query(
            "SELECT doc_id FROM chunk_manifest GROUP BY doc_id HAVING bool_and(status = 'done')",
            vec![],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(row.try_get(0).map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// Per-chunk status of one document, for resume/diagnostics:
/// `(chunk_index, status, error)`, ordered by chunk.
pub async fn manifest_doc_status(
    handle: &DbWriterHandle,
    doc_id: &str,
) -> Result<Vec<(i64, String, Option<String>)>, String> {
    let rows = handle
        .query(
            "SELECT chunk_index, status, error FROM chunk_manifest WHERE doc_id = $1 ORDER BY chunk_index",
            vec![DbParam::text(doc_id)],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push((
            row.try_get(0).map_err(|e| e.to_string())?,
            row.try_get(1).map_err(|e| e.to_string())?,
            row.try_get(2).map_err(|e| e.to_string())?,
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use legal_rag_rag::ManifestEvent;

    /// The password must never survive redaction: the migrate
    /// binary's connect error used to print the full DATABASE_URL.
    #[test]
    fn redact_database_url_hides_password_keeps_hint() {
        let url = "postgres://jv_admin:s3cret-pw@jurisvault-db.example.ap-south-1.rds.amazonaws.com:5432/jurisvault";
        let redacted = redact_database_url(url);
        assert!(!redacted.contains("s3cret-pw"), "password leaked: {redacted}");
        assert_eq!(
            redacted,
            "postgres://jv_admin:***@jurisvault-db.example.ap-south-1.rds.amazonaws.com:5432/jurisvault"
        );
    }

    #[test]
    fn redact_database_url_leaves_passwordless_urls_alone() {
        assert_eq!(
            redact_database_url("postgres://jv_admin@db.internal:5432/jurisvault"),
            "postgres://jv_admin@db.internal:5432/jurisvault"
        );
        assert_eq!(
            redact_database_url("postgres://db.internal:5432/jurisvault"),
            "postgres://db.internal:5432/jurisvault"
        );
    }

    #[test]
    fn redact_database_url_hides_unparseable_input_entirely() {
        // Keyword/value form can carry password=... — never print it.
        let redacted = redact_database_url("host=db.internal password=s3cret-pw dbname=jv");
        assert!(!redacted.contains("s3cret-pw"), "password leaked: {redacted}");
        assert_eq!(redacted, "<redacted-database-url>");
    }

    #[test]
    fn redact_database_url_handles_at_sign_in_password() {
        let redacted = redact_database_url("postgres://u:p@ss@db.internal:5432/jv");
        assert!(!redacted.contains("p@ss"), "password leaked: {redacted}");
        assert_eq!(redacted, "postgres://u:***@db.internal:5432/jv");
    }

    /// Live-DB round-trip. Gated on TEST_DATABASE_URL (skipped when
    /// unset) and requires the schema to be applied (see the
    /// migrate-json-to-pg binary). Exercises the real writer:
    /// enqueue -> flush -> load_all, plus the manifest resume reads.
    /// Uses fresh ids per run so re-runs are independent.
    #[tokio::test]
    async fn live_round_trip_writer_load_and_manifest() {
        let url = match std::env::var("TEST_DATABASE_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => {
                eprintln!("skipping live DB test: TEST_DATABASE_URL is unset");
                return;
            }
        };
        let (handle, _join) = spawn_writer(&url).await.expect("spawn writer");
        let stamp = legal_rag_common::new_id();
        let user_id = format!("u-live-{stamp}");
        let doc_done = format!("doc-live-done-{stamp}");
        let doc_partial = format!("doc-live-partial-{stamp}");

        // A user round-trips through the writer into load_all.
        handle.enqueue(crate::db_sql::upsert_user(&UserSnapshot {
            id: user_id.clone(),
            email: format!("live-{stamp}@example.test"),
            password_hash: "hash".to_string(),
            created_at: Utc::now(),
            role: "user".to_string(),
        }));
        // Manifest lifecycle for two docs: one fully done, one with
        // a failed chunk (must NOT count as done).
        for (doc, idx) in [(&doc_done, 0), (&doc_done, 1), (&doc_partial, 0)] {
            handle.enqueue(crate::db_sql::manifest_write(
                &ManifestEvent::Pending { doc_id: doc.clone(), chunk_index: idx },
                "bge-m3",
            ));
        }
        for (doc, idx) in [(&doc_done, 0), (&doc_done, 1), (&doc_partial, 0)] {
            handle.enqueue(crate::db_sql::manifest_write(
                &ManifestEvent::Processing { doc_id: doc.clone(), chunk_index: idx },
                "bge-m3",
            ));
        }
        handle.enqueue(crate::db_sql::manifest_write(
            &ManifestEvent::Done { doc_id: doc_done.clone(), chunk_index: 0 },
            "bge-m3",
        ));
        handle.enqueue(crate::db_sql::manifest_write(
            &ManifestEvent::Done { doc_id: doc_done.clone(), chunk_index: 1 },
            "bge-m3",
        ));
        handle.enqueue(crate::db_sql::manifest_write(
            &ManifestEvent::Failed {
                doc_id: doc_partial.clone(),
                chunk_index: 0,
                error: "boom".to_string(),
            },
            "bge-m3",
        ));
        handle.flush().await;

        let done = manifest_done_doc_ids(&handle).await.expect("done docs");
        assert!(done.contains(&doc_done), "fully-done doc must list as done");
        assert!(!done.contains(&doc_partial), "doc with a failed chunk must not list as done");

        let rows = manifest_doc_status(&handle, &doc_done).await.expect("doc status");
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|(_, s, _)| s == "done"));
        let rows = manifest_doc_status(&handle, &doc_partial).await.expect("doc status");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "failed");
        assert_eq!(rows[0].2.as_deref(), Some("boom"));

        let loaded = load_all(&handle).await.expect("load_all");
        assert!(
            loaded.users.iter().any(|u| u.id == user_id),
            "written user must load back"
        );
    }
}
