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
//! * **One connection, one writer thread, two lanes.** Critical
//!   writes (users, payments, subscriptions, matters, spaces,
//!   activity/audit, settings) are acknowledged: the caller blocks
//!   for the writer's verdict and gets an error on queue-full or DB
//!   failure — never a silent drop behind a 200. Bulk writes (chunk
//!   manifest, graph/registry/citator snapshots, other targeted
//!   write-throughs) are fire-and-forget on a separate bounded lane;
//!   keyed bulk writes coalesce (latest snapshot per key wins) and
//!   drops are counted in `/health`. The writer runs on its own OS
//!   thread so ack-blocking callers can never starve it. It
//!   reconnects (3 tries, backoff) if the connection drops and
//!   retries the in-flight job once.
//! * **Snapshot generation guard.** Whole-table snapshot replaces
//!   carry this boot's epoch (claimed from `snapshot_meta` at boot,
//!   migration 002). A snapshot whose generation is older than the
//!   one recorded for its key is refused, so a stale second process
//!   cannot delete a newer process's rows.
//! * **Stores keep their in-memory `RwLock` caches.** Critical
//!   mutations persist-then-apply (a failed ack leaves memory
//!   untouched); `save()` writes the JSON file only when no writer
//!   is attached (tests / no-DB mode).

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
use crate::matters::Matter;
use crate::prompts::Prompt;
use crate::runs::RunRecord;
use crate::settings::Settings;
use crate::spaces::Space;

/// Schema migration SQL (applied by the migrate-json-to-pg binary).
/// 002 is additive + idempotent and also applied at server boot.
pub const SCHEMA_SQL: &str = concat!(
    include_str!("../../../migrations/001_system_db.sql"),
    "\n",
    include_str!("../../../migrations/002_snapshot_meta.sql")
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
    /// Whole-table snapshot replace guarded by boot generation:
    /// refused when `snapshot_meta[key]` already holds a newer
    /// generation (a stale process must not overwrite newer rows).
    Snapshot {
        key: String,
        generation: i64,
        writes: Vec<DbWrite>,
    },
}

/// May a snapshot of `incoming` generation replace the recorded one?
pub fn snapshot_guard_allows(existing: Option<i64>, incoming: i64) -> bool {
    existing.map_or(true, |e| incoming >= e)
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
        DbWrite::Batch(writes) | DbWrite::Snapshot { writes, .. } => {
            for w in writes {
                collect_leaves(w, out);
            }
        }
    }
}

/// What executing a write did. `StaleRefused` is not an error: the
/// generation guard rejected a stale snapshot and nothing changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecuteOutcome {
    Applied(u64),
    StaleRefused,
}

/// Execute one write against a live client.
pub async fn execute(
    client: &mut Client,
    write: &DbWrite,
) -> Result<ExecuteOutcome, tokio_postgres::Error> {
    match write {
        DbWrite::Sql { sql, params } => {
            let boxed = boxed_params(params);
            let refs = refs_of(&boxed);
            Ok(ExecuteOutcome::Applied(
                client.execute(sql.as_str(), &refs[..]).await?,
            ))
        }
        DbWrite::Batch(_) | DbWrite::Snapshot { .. } => {
            let tx = client.transaction().await?;
            if let DbWrite::Snapshot {
                key, generation, ..
            } = write
            {
                let rows = tx
                    .query(
                        "SELECT generation FROM snapshot_meta WHERE key = $1 FOR UPDATE",
                        &[key],
                    )
                    .await?;
                let existing: Option<i64> =
                    rows.first().map(|r| r.try_get(0)).transpose()?;
                if !snapshot_guard_allows(existing, *generation) {
                    tx.rollback().await?;
                    return Ok(ExecuteOutcome::StaleRefused);
                }
                tx.execute(
                    "INSERT INTO snapshot_meta (key, generation, updated_at) VALUES ($1, $2, now()) \
                     ON CONFLICT (key) DO UPDATE SET generation = EXCLUDED.generation, updated_at = now()",
                    &[key, generation],
                )
                .await?;
            }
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
            Ok(ExecuteOutcome::Applied(total))
        }
    }
}

// ---------------------------------------------------------------------------
// Writer handle + background task
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct DbStats {
    pub critical_queued: AtomicU64,
    pub critical_applied: AtomicU64,
    pub critical_failed: AtomicU64,
    pub bulk_queued: AtomicU64,
    pub bulk_applied: AtomicU64,
    pub bulk_failed: AtomicU64,
    /// Bulk writes dropped because the lane was full / writer gone.
    pub bulk_dropped: AtomicU64,
    /// Keyed bulk writes replaced by a newer write for the same key
    /// before the writer picked them up (snapshots, manifest).
    pub bulk_coalesced: AtomicU64,
    pub stale_snapshots_refused: AtomicU64,
}

/// One critical-lane job. Writes carry a std-mpsc ack so sync store
/// methods can block for the verdict; queries/flush ride the same
/// lane so reads observe earlier critical writes.
pub enum CriticalJob {
    Write {
        write: DbWrite,
        ack: std::sync::mpsc::Sender<Result<(), String>>,
    },
    Query {
        sql: String,
        params: Vec<DbParam>,
        reply: oneshot::Sender<Result<Vec<Row>, String>>,
    },
    Flush {
        ack: oneshot::Sender<()>,
    },
}

/// One bulk-lane job. Keyed jobs carry no write inline: the write
/// lives in the handle's pending map so a newer write for the key
/// replaces it in place (coalescing) instead of queueing behind it.
pub struct BulkJob {
    pub key: Option<String>,
    pub write: Option<DbWrite>,
}

/// Test seam: the receiving ends of both lanes, so tests can fill
/// queues, ack/fail critical writes, and count what a store wrote.
pub struct TestWriter {
    pub critical: mpsc::Receiver<CriticalJob>,
    pub bulk: mpsc::Receiver<BulkJob>,
}

/// Cloneable handle to the background writer thread.
#[derive(Debug, Clone)]
pub struct DbWriterHandle {
    critical_tx: mpsc::Sender<CriticalJob>,
    bulk_tx: mpsc::Sender<BulkJob>,
    bulk_pending: Arc<std::sync::Mutex<HashMap<String, DbWrite>>>,
    epoch: Arc<std::sync::atomic::AtomicI64>,
    pub stats: Arc<DbStats>,
}

pub const CRITICAL_QUEUE_CAP: usize = 1024;
pub const BULK_QUEUE_CAP: usize = 4096;
const CRITICAL_ACK_TIMEOUT: Duration = Duration::from_secs(30);

impl DbWriterHandle {
    fn new(
        critical_tx: mpsc::Sender<CriticalJob>,
        bulk_tx: mpsc::Sender<BulkJob>,
        stats: Arc<DbStats>,
    ) -> Self {
        Self {
            critical_tx,
            bulk_tx,
            bulk_pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            epoch: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            stats,
        }
    }

    /// Counting/fake writer for tests: no DB, caller drives the lanes.
    pub fn test_pair(critical_cap: usize, bulk_cap: usize) -> (Self, TestWriter) {
        let (critical_tx, critical) = mpsc::channel(critical_cap);
        let (bulk_tx, bulk) = mpsc::channel(bulk_cap);
        (
            Self::new(critical_tx, bulk_tx, Arc::new(DbStats::default())),
            TestWriter { critical, bulk },
        )
    }

    /// This boot's snapshot generation (0 until claimed at boot).
    pub fn snapshot_generation(&self) -> i64 {
        self.epoch.load(Ordering::Relaxed)
    }

    pub fn set_snapshot_generation(&self, generation: i64) {
        self.epoch.store(generation, Ordering::Relaxed);
    }

    /// Acknowledged critical write: blocks until the writer applied
    /// it. Queue-full, writer-gone, DB failure and ack timeout all
    /// return Err — the caller must surface it, never answer 200.
    pub fn write_critical_sync(&self, write: DbWrite) -> Result<(), String> {
        self.stats.critical_queued.fetch_add(1, Ordering::Relaxed);
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        match self
            .critical_tx
            .try_send(CriticalJob::Write { write, ack: ack_tx })
        {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.stats.critical_failed.fetch_add(1, Ordering::Relaxed);
                return Err("critical write queue full; write not persisted".to_string());
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.stats.critical_failed.fetch_add(1, Ordering::Relaxed);
                return Err("system-db writer is gone; write not persisted".to_string());
            }
        }
        // block_in_place lets the runtime replace this worker while
        // we wait; outside a multi-thread runtime just block (the
        // writer is its own OS thread, so this cannot starve it).
        let wait = move || ack_rx.recv_timeout(CRITICAL_ACK_TIMEOUT);
        let result = match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(wait)
            }
            _ => wait(),
        };
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.stats.critical_failed.fetch_add(1, Ordering::Relaxed);
                Err("critical write ack timed out; persistence unconfirmed".to_string())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.stats.critical_failed.fetch_add(1, Ordering::Relaxed);
                Err("system-db writer dropped the critical write".to_string())
            }
        }
    }

    /// Fire-and-forget bulk write. Full lane / gone writer drops and
    /// counts (exposed in /health), never blocks the caller.
    pub fn enqueue_bulk(&self, write: DbWrite) {
        self.stats.bulk_queued.fetch_add(1, Ordering::Relaxed);
        if self
            .bulk_tx
            .try_send(BulkJob { key: None, write: Some(write) })
            .is_err()
        {
            self.stats.bulk_dropped.fetch_add(1, Ordering::Relaxed);
            warn!("system-db bulk lane full/gone; bulk write dropped");
        }
    }

    /// Keyed bulk write with coalescing: if a write for `key` is
    /// still pending, the newer one replaces it (counted as
    /// coalesced, not dropped) — snapshots never pile up.
    pub fn enqueue_bulk_keyed(&self, key: &str, write: DbWrite) {
        self.stats.bulk_queued.fetch_add(1, Ordering::Relaxed);
        let replaced = {
            let mut pending = self.bulk_pending.lock().unwrap();
            pending.insert(key.to_string(), write).is_some()
        };
        if replaced {
            self.stats.bulk_coalesced.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self
            .bulk_tx
            .try_send(BulkJob {
                key: Some(key.to_string()),
                write: None,
            })
            .is_err()
        {
            self.bulk_pending.lock().unwrap().remove(key);
            self.stats.bulk_dropped.fetch_add(1, Ordering::Relaxed);
            warn!(key, "system-db bulk lane full/gone; keyed bulk write dropped");
        }
    }

    /// Legacy fire-and-forget entry: bulk lane. Critical stores must
    /// use `write_critical_sync` instead.
    pub fn enqueue(&self, write: DbWrite) {
        self.enqueue_bulk(write);
    }

    pub fn enqueue_sql(&self, sql: impl Into<String>, params: Vec<DbParam>) {
        self.enqueue_bulk(DbWrite::sql(sql, params));
    }

    /// Wait until every write enqueued so far (both lanes) applied.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self
            .critical_tx
            .send(CriticalJob::Flush { ack: tx })
            .await
            .is_err()
        {
            return;
        }
        let _ = rx.await;
    }

    /// One SELECT against the writer's connection (critical lane).
    pub async fn query(
        &self,
        sql: &str,
        params: Vec<DbParam>,
    ) -> Result<Vec<Row>, String> {
        let (tx, rx) = oneshot::channel();
        self.critical_tx
            .send(CriticalJob::Query {
                sql: sql.to_string(),
                params,
                reply: tx,
            })
            .await
            .map_err(|_| "system-db writer is gone".to_string())?;
        rx.await
            .map_err(|_| "system-db writer dropped the query".to_string())?
    }

    /// Lane counters for /health.
    pub fn health_json(&self) -> serde_json::Value {
        let s = &self.stats;
        serde_json::json!({
            "critical_queued": s.critical_queued.load(Ordering::Relaxed),
            "critical_applied": s.critical_applied.load(Ordering::Relaxed),
            "critical_failed": s.critical_failed.load(Ordering::Relaxed),
            "bulk_queued": s.bulk_queued.load(Ordering::Relaxed),
            "bulk_applied": s.bulk_applied.load(Ordering::Relaxed),
            "bulk_failed": s.bulk_failed.load(Ordering::Relaxed),
            "bulk_dropped": s.bulk_dropped.load(Ordering::Relaxed),
            "bulk_coalesced": s.bulk_coalesced.load(Ordering::Relaxed),
            "stale_snapshots_refused": s.stale_snapshots_refused.load(Ordering::Relaxed),
            "snapshot_generation": self.snapshot_generation(),
        })
    }
}

/// Apply migration 002 (additive, idempotent) and claim this boot's
/// snapshot epoch: each boot increments it, so snapshots from an
/// older process are refused once a newer one has booted.
pub async fn claim_snapshot_epoch(handle: &DbWriterHandle) -> Result<i64, String> {
    handle
        .query(
            "CREATE TABLE IF NOT EXISTS snapshot_meta (\
             key TEXT PRIMARY KEY, generation BIGINT NOT NULL, \
             updated_at TIMESTAMPTZ NOT NULL DEFAULT now())",
            vec![],
        )
        .await?;
    let rows = handle
        .query(
            "INSERT INTO snapshot_meta (key, generation, updated_at) VALUES ('__epoch__', 1, now()) \
             ON CONFLICT (key) DO UPDATE SET generation = snapshot_meta.generation + 1, updated_at = now() \
             RETURNING generation",
            vec![],
        )
        .await?;
    let generation: i64 = rows
        .first()
        .ok_or("snapshot epoch claim returned no row")?
        .try_get(0)
        .map_err(|e| e.to_string())?;
    handle.set_snapshot_generation(generation);
    Ok(generation)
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

/// Start the writer thread. Fails fast when the URL is bad or the
/// database is unreachable — the server must not boot against a
/// missing system DB. The writer owns a dedicated OS thread (with
/// its own current-thread runtime) so synchronous critical-ack
/// callers blocking axum workers can never starve it.
pub async fn spawn_writer(
    database_url: &str,
) -> Result<(DbWriterHandle, std::thread::JoinHandle<()>), String> {
    let (critical_tx, critical_rx) = mpsc::channel::<CriticalJob>(CRITICAL_QUEUE_CAP);
    let (bulk_tx, bulk_rx) = mpsc::channel::<BulkJob>(BULK_QUEUE_CAP);
    let stats = Arc::new(DbStats::default());
    let handle = DbWriterHandle::new(critical_tx, bulk_tx, stats.clone());
    let pending = handle.bulk_pending.clone();
    let url = database_url.to_string();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let join = std::thread::Builder::new()
        .name("system-db-writer".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("writer runtime");
            runtime.block_on(async move {
                match connect(&url).await {
                    Ok(client) => {
                        let _ = ready_tx.send(Ok(()));
                        writer_loop(client, url, critical_rx, bulk_rx, pending, stats).await;
                    }
                    Err(e) => {
                        let _ = ready_tx
                            .send(Err(format!("cannot connect to system DB: {e}")));
                    }
                }
            });
        })
        .map_err(|e| format!("cannot spawn system-db writer thread: {e}"))?;
    // Fail fast on connect, without blocking the async caller.
    match tokio::task::spawn_blocking(move || ready_rx.recv()).await {
        Ok(Ok(Ok(()))) => Ok((handle, join)),
        Ok(Ok(Err(e))) => Err(e),
        _ => Err("system-db writer thread died during connect".to_string()),
    }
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

/// Execute with one reconnect+retry when the connection dropped.
async fn execute_with_retry(
    client: &mut Client,
    url: &str,
    write: &DbWrite,
) -> Result<ExecuteOutcome, String> {
    match execute(client, write).await {
        Ok(outcome) => Ok(outcome),
        Err(e) => {
            if !client.is_closed() {
                return Err(format!(
                    "system-db write failed: {}",
                    db_error_detail(&e)
                ));
            }
            warn!(error = %e, detail = %db_error_detail(&e), "system-db connection dropped; reconnecting and retrying once");
            *client = reconnect(url)
                .await
                .map_err(|e| format!("system-db reconnect failed: {}", db_error_detail(&e)))?;
            execute(client, write)
                .await
                .map_err(|e| format!("system-db write failed after reconnect: {}", db_error_detail(&e)))
        }
    }
}

async fn apply_bulk(
    client: &mut Client,
    url: &str,
    write: &DbWrite,
    stats: &DbStats,
) {
    match execute_with_retry(client, url, write).await {
        Ok(ExecuteOutcome::Applied(_)) => {
            stats.bulk_applied.fetch_add(1, Ordering::Relaxed);
        }
        Ok(ExecuteOutcome::StaleRefused) => {
            stats.stale_snapshots_refused.fetch_add(1, Ordering::Relaxed);
            warn!("stale snapshot refused by generation guard; newer process owns the table");
        }
        Err(e) => {
            stats.bulk_failed.fetch_add(1, Ordering::Relaxed);
            warn!(error = %e, "system-db bulk write failed; write lost");
        }
    }
}

async fn writer_loop(
    mut client: Client,
    url: String,
    mut critical_rx: mpsc::Receiver<CriticalJob>,
    mut bulk_rx: mpsc::Receiver<BulkJob>,
    bulk_pending: Arc<std::sync::Mutex<HashMap<String, DbWrite>>>,
    stats: Arc<DbStats>,
) {
    let mut critical_open = true;
    let mut bulk_open = true;
    while critical_open || bulk_open {
        // Biased: critical lane always drains before bulk, so a
        // manifest/snapshot backlog cannot delay payments.
        tokio::select! {
            biased;
            job = critical_rx.recv(), if critical_open => {
                match job {
                    None => critical_open = false,
                    Some(CriticalJob::Write { write, ack }) => {
                        let result = match execute_with_retry(&mut client, &url, &write).await {
                            Ok(ExecuteOutcome::Applied(_)) => {
                                stats.critical_applied.fetch_add(1, Ordering::Relaxed);
                                Ok(())
                            }
                            Ok(ExecuteOutcome::StaleRefused) => {
                                stats.stale_snapshots_refused.fetch_add(1, Ordering::Relaxed);
                                Err("stale snapshot refused by generation guard".to_string())
                            }
                            Err(e) => {
                                stats.critical_failed.fetch_add(1, Ordering::Relaxed);
                                warn!(error = %e, "system-db critical write failed");
                                Err(e)
                            }
                        };
                        let _ = ack.send(result);
                    }
                    Some(CriticalJob::Query { sql, params, reply }) => {
                        let result = run_query(&client, &sql, &params)
                            .await
                            .map_err(|e| db_error_detail(&e));
                        let _ = reply.send(result);
                    }
                    Some(CriticalJob::Flush { ack }) => {
                        // Drain bulk queued before the flush so
                        // shutdown does not lose the final snapshot.
                        while let Ok(job) = bulk_rx.try_recv() {
                            if let Some(write) = resolve_bulk(job, &bulk_pending) {
                                apply_bulk(&mut client, &url, &write, &stats).await;
                            }
                        }
                        let _ = ack.send(());
                    }
                }
            }
            job = bulk_rx.recv(), if bulk_open => {
                match job {
                    None => bulk_open = false,
                    Some(job) => {
                        if let Some(write) = resolve_bulk(job, &bulk_pending) {
                            apply_bulk(&mut client, &url, &write, &stats).await;
                        }
                    }
                }
            }
        }
    }
    info!("system-db writer stopped (channels closed)");
}

fn resolve_bulk(
    job: BulkJob,
    pending: &std::sync::Mutex<HashMap<String, DbWrite>>,
) -> Option<DbWrite> {
    match (job.key, job.write) {
        (Some(key), _) => pending.lock().unwrap().remove(&key),
        (None, write) => write,
    }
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
            "SELECT id, title, client, kind, status, notes, document_ids::text, is_default, space_id, created_by, created_at, updated_at \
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
    #[test]
    fn critical_write_queue_full_errors_visibly() {
        let (handle, _rx) = DbWriterHandle::test_pair(1, 1);
        // Fill the critical lane without acking (writer stalled).
        let h2 = handle.clone();
        let t = std::thread::spawn(move || {
            h2.write_critical_sync(DbWrite::sql("SELECT 1", vec![]))
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        let err = handle
            .write_critical_sync(DbWrite::sql("SELECT 2", vec![]))
            .expect_err("full critical queue must error, not drop silently");
        assert!(err.contains("full"), "{err}");
        drop(_rx); // writer gone -> first caller also errors, never hangs
        assert!(t.join().unwrap().is_err());
    }

    #[test]
    fn critical_write_ack_failure_propagates() {
        let (handle, mut rx) = DbWriterHandle::test_pair(4, 4);
        let h2 = handle.clone();
        let t = std::thread::spawn(move || {
            h2.write_critical_sync(DbWrite::sql("INSERT INTO users", vec![]))
        });
        let job = rx.critical.blocking_recv().expect("critical job");
        let CriticalJob::Write { ack, .. } = job else {
            panic!("expected critical write job");
        };
        let _ = ack.send(Err("db exploded".to_string()));
        assert_eq!(t.join().unwrap().unwrap_err(), "db exploded");
    }

    #[test]
    fn bulk_drop_counted_and_keyed_bulk_coalesces() {
        let (handle, mut rx) = DbWriterHandle::test_pair(1, 1);
        handle.enqueue_bulk(DbWrite::sql("SELECT 1", vec![]));
        handle.enqueue_bulk(DbWrite::sql("SELECT 2", vec![])); // full -> dropped+counted
        assert_eq!(handle.stats.bulk_dropped.load(Ordering::Relaxed), 1);
        let health = handle.health_json();
        assert_eq!(health["bulk_dropped"], 1);
        // Keyed: second snapshot for same key replaces pending first.
        let (handle2, mut rx2) = DbWriterHandle::test_pair(1, 4);
        handle2.enqueue_bulk_keyed("graph", DbWrite::sql("OLD", vec![]));
        handle2.enqueue_bulk_keyed("graph", DbWrite::sql("NEW", vec![]));
        assert_eq!(handle2.stats.bulk_coalesced.load(Ordering::Relaxed), 1);
        let job = rx2.bulk.blocking_recv().expect("one coalesced job");
        assert_eq!(job.key.as_deref(), Some("graph"));
        let pending = handle2.bulk_pending.lock().unwrap();
        match pending.get("graph") {
            Some(DbWrite::Sql { sql, .. }) => assert_eq!(sql, "NEW"),
            other => panic!("expected pending NEW, got {other:?}"),
        }
        drop(pending);
        assert!(rx2.bulk.try_recv().is_err(), "coalesced to a single job");
        let _ = rx.bulk.blocking_recv();
    }

    #[test]
    fn stale_snapshot_generation_refused() {
        assert!(snapshot_guard_allows(None, 1));
        assert!(snapshot_guard_allows(Some(3), 3), "same epoch may re-snapshot");
        assert!(snapshot_guard_allows(Some(3), 4), "newer epoch wins");
        assert!(!snapshot_guard_allows(Some(4), 3), "stale process refused");
    }
}
