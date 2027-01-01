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
//!   migration 003). A snapshot whose generation is older than the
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
use crate::cases::{
    CaseTask, Client as CaseClient, ClientInvoice, ClientPayment, FeeEntry, Hearing, Party,
};
use crate::matters::Matter;
use crate::prompts::Prompt;
use crate::runs::RunRecord;
use crate::settings::Settings;
use crate::spaces::Space;

/// Schema migration SQL (applied by the migrate-json-to-pg binary,
/// `--schema-only` before a deploy that needs new tables). All
/// migrations are idempotent (`IF NOT EXISTS` throughout), so
/// applying the concatenation to an existing database is additive.
/// 003 is also applied at server boot.
pub const SCHEMA_SQL: &str = concat!(
    include_str!("../../../migrations/001_system_db.sql"),
    "\n",
    include_str!("../../../migrations/002_case_management.sql"),
    "\n",
    include_str!("../../../migrations/003_snapshot_meta.sql"),
    "\n",
    include_str!("../../../migrations/004_clients_money.sql"),
    "\n",
    include_str!("../../../migrations/005_fee_time_entries.sql"),
    "\n",
    include_str!("../../../migrations/006_invoice_tax_bps.sql"),
    "\n",
    include_str!("../../../migrations/007_cnr_status.sql"),
    "\n",
    include_str!("../../../migrations/008_invoice_snapshot_cnr_hearing.sql"),
    "\n",
    include_str!("../../../migrations/009_activity_space.sql"),
    "\n",
    include_str!("../../../migrations/010_court_registry.sql"),
    "\n",
    include_str!("../../../migrations/011_court_cases.sql"),
    "\n",
    include_str!("../../../migrations/012_court_sync.sql"),
    "\n",
    include_str!("../../../migrations/013_court_proposals.sql"),
    "\n",
    include_str!("../../../migrations/014_court_summary_aliases.sql")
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
    /// Usage-counter delta (C5): adds to the stored totals instead
    /// of replacing them, so concurrent/coalesced usage writes
    /// cannot lose tokens. Coalescing merges deltas for the same
    /// user+period by summing (see `enqueue_bulk_keyed`).
    UsageDelta {
        user_id: String,
        period_start: DateTime<Utc>,
        llm_prompt_tokens: u64,
        llm_completion_tokens: u64,
        embedding_tokens: u64,
    },
}

/// May a snapshot of `incoming` generation replace the recorded one?
pub fn snapshot_guard_allows(existing: Option<i64>, incoming: i64) -> bool {
    existing.map_or(true, |e| incoming >= e)
}

/// Snapshot guard statements, in execution order (C3). The
/// insert-or-ignore MUST come first: `SELECT .. FOR UPDATE` on a
/// missing row locks nothing, so two first snapshots for a key
/// could both pass the check and interleave. Inserting (or
/// waiting on a concurrent inserter) guarantees the row exists
/// before it is locked; the final update is conditional on the
/// recorded generation not having moved past ours.
pub(crate) fn snapshot_guard_sql() -> [&'static str; 3] {
    [
        "INSERT INTO snapshot_meta (key, generation, updated_at) VALUES ($1, $2, now()) \
         ON CONFLICT (key) DO NOTHING",
        "SELECT generation FROM snapshot_meta WHERE key = $1 FOR UPDATE",
        "UPDATE snapshot_meta SET generation = $2, updated_at = now() \
         WHERE key = $1 AND generation <= $2",
    ]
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
        DbWrite::Sql { .. } | DbWrite::UsageDelta { .. } => out.push(write),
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
        DbWrite::UsageDelta { .. } => {
            let (sql, params) = usage_delta_statement(write);
            let boxed = boxed_params(&params);
            let refs = refs_of(&boxed);
            Ok(ExecuteOutcome::Applied(
                client.execute(sql, &refs[..]).await?,
            ))
        }
        DbWrite::Batch(_) | DbWrite::Snapshot { .. } => {
            let tx = client.transaction().await?;
            if let DbWrite::Snapshot {
                key, generation, ..
            } = write
            {
                let guard = snapshot_guard_sql();
                // Insert-or-ignore first so the row exists to lock.
                tx.execute(guard[0], &[key, generation]).await?;
                let rows = tx.query(guard[1], &[key]).await?;
                let existing: Option<i64> =
                    rows.first().map(|r| r.try_get(0)).transpose()?;
                if !snapshot_guard_allows(existing, *generation) {
                    tx.rollback().await?;
                    return Ok(ExecuteOutcome::StaleRefused);
                }
                let updated = tx.execute(guard[2], &[key, generation]).await?;
                if updated == 0 {
                    tx.rollback().await?;
                    return Ok(ExecuteOutcome::StaleRefused);
                }
            }
            let mut leaves = Vec::new();
            collect_leaves(write, &mut leaves);
            let mut total = 0u64;
            for leaf in leaves {
                let (sql, params): (&str, Vec<DbParam>) = match leaf {
                    DbWrite::Sql { sql, params } => (sql.as_str(), params.clone()),
                    DbWrite::UsageDelta { .. } => usage_delta_statement(leaf),
                    _ => continue,
                };
                let boxed = boxed_params(&params);
                let refs = refs_of(&boxed);
                total += tx.execute(sql, &refs[..]).await?;
            }
            tx.commit().await?;
            Ok(ExecuteOutcome::Applied(total))
        }
    }
}

/// SQL + params for a usage delta. Adds to the stored totals when
/// the stored period is the same (within the 1s alignment slack
/// the store uses); resets to the delta when the stored period is
/// older; the WHERE clause makes a stale delta (queued before a
/// payment reset the period) a no-op instead of adding old tokens
/// into the new period.
fn usage_delta_statement(write: &DbWrite) -> (&'static str, Vec<DbParam>) {
    let DbWrite::UsageDelta {
        user_id,
        period_start,
        llm_prompt_tokens,
        llm_completion_tokens,
        embedding_tokens,
    } = write
    else {
        unreachable!("usage_delta_statement on non-delta write")
    };
    (
        crate::db_sql::usage_delta_sql(),
        vec![
            DbParam::text(user_id.clone()),
            DbParam::time(*period_start),
            DbParam::int_u64(*llm_prompt_tokens),
            DbParam::int_u64(*llm_completion_tokens),
            DbParam::int_u64(*embedding_tokens),
        ],
    )
}

// ---------------------------------------------------------------------------
// Writer handle + background task
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct DbStats {
    pub critical_queued: AtomicU64,
    pub critical_applied: AtomicU64,
    pub critical_failed: AtomicU64,
    /// Critical acks that timed out. NOT counted in
    /// `critical_failed`: the write may still land, and then the
    /// writer counts it applied (or failed) — so
    /// queued = applied + failed + in-flight always reconciles,
    /// with timed-out a subset of in-flight until the verdict.
    pub critical_timed_out: AtomicU64,
    pub bulk_queued: AtomicU64,
    pub bulk_applied: AtomicU64,
    pub bulk_failed: AtomicU64,
    /// Bulk writes dropped because the lane was full / writer gone.
    pub bulk_dropped: AtomicU64,
    /// Keyed bulk writes superseded before the writer picked them
    /// up: replaced by a newer write for the same key (snapshots,
    /// manifest) or dropped by a critical write that replaces
    /// them (billing usage reset, `drop_pending_keyed`).
    pub bulk_coalesced: AtomicU64,
    pub stale_snapshots_refused: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Critical,
    Bulk,
}

/// Count one writer verdict (I12). A stale-snapshot refusal counts
/// in `stale_snapshots_refused` AND the lane's failed counter, so
/// per-lane queued = applied + failed + dropped + coalesced +
/// in-flight reconciles in /health.
pub(crate) fn count_outcome(
    stats: &DbStats,
    lane: Lane,
    outcome: &Result<ExecuteOutcome, String>,
) {
    let (applied, failed) = match lane {
        Lane::Critical => (&stats.critical_applied, &stats.critical_failed),
        Lane::Bulk => (&stats.bulk_applied, &stats.bulk_failed),
    };
    match outcome {
        Ok(ExecuteOutcome::Applied(_)) => {
            applied.fetch_add(1, Ordering::Relaxed);
        }
        Ok(ExecuteOutcome::StaleRefused) => {
            stats.stale_snapshots_refused.fetch_add(1, Ordering::Relaxed);
            failed.fetch_add(1, Ordering::Relaxed);
        }
        Err(_) => {
            failed.fetch_add(1, Ordering::Relaxed);
        }
    }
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
    /// Keyed bulk writes awaiting pickup, generation-tagged (I6)
    /// so a sender rolling back a full-lane enqueue removes only
    /// its own write, never a newer replacement.
    bulk_pending: Arc<std::sync::Mutex<HashMap<String, (u64, DbWrite)>>>,
    bulk_generation: Arc<AtomicU64>,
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
            bulk_generation: Arc::new(AtomicU64::new(0)),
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
        self.write_critical_sync_timeout(write, CRITICAL_ACK_TIMEOUT)
    }

    pub(crate) fn write_critical_sync_timeout(
        &self,
        write: DbWrite,
        timeout: Duration,
    ) -> Result<(), String> {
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
        let wait = move || ack_rx.recv_timeout(timeout);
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
                self.stats.critical_timed_out.fetch_add(1, Ordering::Relaxed);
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
    /// coalesced, not dropped) — snapshots never pile up. Usage
    /// deltas merge by summing instead of replacing (C5).
    ///
    /// The pending lock is held across insert + try_send +
    /// rollback (I6): without it, a sender that finds the lane
    /// full could remove a newer replacement that arrived while
    /// it was discovering the failure, losing that write with no
    /// job queued for it. The generation tag makes the rollback
    /// remove only this sender's own entry regardless.
    pub fn enqueue_bulk_keyed(&self, key: &str, write: DbWrite) {
        self.stats.bulk_queued.fetch_add(1, Ordering::Relaxed);
        let generation = self.bulk_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let mut pending = self.bulk_pending.lock().unwrap();
        if let Some((_, existing)) = pending.get_mut(key) {
            if merge_usage_delta(existing, &write) {
                self.stats.bulk_coalesced.fetch_add(1, Ordering::Relaxed);
                return;
            }
            *existing = write;
            // Keep the original generation: the queued job is the
            // one that will pick this (newest) write up.
            self.stats.bulk_coalesced.fetch_add(1, Ordering::Relaxed);
            return;
        }
        pending.insert(key.to_string(), (generation, write));
        if self
            .bulk_tx
            .try_send(BulkJob {
                key: Some(key.to_string()),
                write: None,
            })
            .is_err()
        {
            remove_pending_if_gen(&mut pending, key, generation);
            self.stats.bulk_dropped.fetch_add(1, Ordering::Relaxed);
            warn!(key, "system-db bulk lane full/gone; keyed bulk write dropped");
        }
    }

    /// Drop the pending keyed bulk write for `key`, returning it
    /// (counted as coalesced: superseded before pickup). The
    /// queued job for the key then resolves to nothing, unless a
    /// newer write for the key lands first. For a critical write
    /// that supersedes the pending bulk write (billing usage
    /// reset): the caller drops under its store lock before the
    /// critical ack, so the bulk write cannot land after the
    /// critical one (critical lane drains first) or absorb newer
    /// writes by merging into it, and restores the returned
    /// write if the critical write fails.
    pub fn drop_pending_keyed(&self, key: &str) -> Option<DbWrite> {
        let dropped = self.bulk_pending.lock().unwrap().remove(key).map(|(_, w)| w);
        if dropped.is_some() {
            self.stats.bulk_coalesced.fetch_add(1, Ordering::Relaxed);
        }
        dropped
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
    /// Bounded (I11): a wedged writer times out and retries once
    /// instead of hanging shutdown forever; Err surfaces to the
    /// caller. Producers must be stopped first — writes enqueued
    /// after the flush job is processed are not covered.
    pub async fn flush(&self) -> Result<(), String> {
        self.flush_with_timeout(CRITICAL_ACK_TIMEOUT, 2).await
    }

    pub(crate) async fn flush_with_timeout(
        &self,
        timeout: Duration,
        attempts: usize,
    ) -> Result<(), String> {
        let mut last_err = "system-db flush timed out".to_string();
        for _ in 0..attempts.max(1) {
            let (tx, rx) = oneshot::channel();
            let attempt = async {
                self.critical_tx
                    .send(CriticalJob::Flush { ack: tx })
                    .await
                    .map_err(|_| "system-db writer is gone".to_string())?;
                rx.await
                    .map_err(|_| "system-db writer dropped the flush".to_string())
            };
            match tokio::time::timeout(timeout, attempt).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(e)) => last_err = e,
                Err(_) => last_err = "system-db flush timed out".to_string(),
            }
        }
        Err(last_err)
    }

    /// One SELECT against the writer's connection (critical lane).
    /// Bounded with one retry (I11): boot-time loads must fail
    /// visibly instead of hanging on a wedged writer. All callers
    /// are idempotent (SELECTs, CREATE TABLE IF NOT EXISTS, the
    /// epoch claim whose double-increment is harmless), so a retry
    /// after a timeout cannot corrupt state.
    pub async fn query(
        &self,
        sql: &str,
        params: Vec<DbParam>,
    ) -> Result<Vec<Row>, String> {
        self.query_with_timeout(sql, params, CRITICAL_ACK_TIMEOUT, 2)
            .await
    }

    pub(crate) async fn query_with_timeout(
        &self,
        sql: &str,
        params: Vec<DbParam>,
        timeout: Duration,
        attempts: usize,
    ) -> Result<Vec<Row>, String> {
        let mut last_err = "system-db query timed out".to_string();
        for _ in 0..attempts.max(1) {
            let (tx, rx) = oneshot::channel();
            let attempt = async {
                self.critical_tx
                    .send(CriticalJob::Query {
                        sql: sql.to_string(),
                        params: params.clone(),
                        reply: tx,
                    })
                    .await
                    .map_err(|_| "system-db writer is gone".to_string())?;
                rx.await
                    .map_err(|_| "system-db writer dropped the query".to_string())?
            };
            match tokio::time::timeout(timeout, attempt).await {
                Ok(Ok(rows)) => return Ok(rows),
                Ok(Err(e)) => last_err = e,
                Err(_) => last_err = "system-db query timed out".to_string(),
            }
        }
        Err(last_err)
    }

    /// Lane counters for /health. Reconciliation: critical_queued
    /// = critical_applied + critical_failed + in-flight (timed-out
    /// acks are in-flight until the writer's verdict lands in
    /// applied/failed); bulk_queued = bulk_applied + bulk_failed
    /// + bulk_dropped + bulk_coalesced + in-flight. Stale snapshot
    /// refusals are inside the failed counters and also broken out
    /// in stale_snapshots_refused.
    pub fn health_json(&self) -> serde_json::Value {
        let s = &self.stats;
        serde_json::json!({
            "critical_queued": s.critical_queued.load(Ordering::Relaxed),
            "critical_applied": s.critical_applied.load(Ordering::Relaxed),
            "critical_failed": s.critical_failed.load(Ordering::Relaxed),
            "critical_timed_out": s.critical_timed_out.load(Ordering::Relaxed),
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

/// Apply migration 003 (additive, idempotent) and claim this boot's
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

/// DB TLS is opt-in via `LEGAL_RAG_DB_TLS` (1/true/require/
/// verify-full). Default off: prod RDS runs the `jv-pg16-nossl`
/// parameter group, so NoTls must stay the default or prod cannot
/// connect. When on, TLS is required and the server certificate
/// is verified against the OS trust store (set `SSL_CERT_FILE`
/// to the RDS CA bundle if the OS store lacks it).
pub fn db_tls_enabled(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on" | "require" | "verify-full")
    )
}

fn db_tls_from_env() -> bool {
    db_tls_enabled(std::env::var("LEGAL_RAG_DB_TLS").ok().as_deref())
}

/// Minimal rustls connector for tokio-postgres (no postgres-rustls
/// crate in the offline registry cache; rustls/tokio-rustls are
/// already locked via reqwest). Channel binding is `none`:
/// SCRAM without channel binding, as with NoTls today.
struct RustlsConnect(std::sync::Arc<rustls::ClientConfig>);

struct RustlsConnector {
    config: std::sync::Arc<rustls::ClientConfig>,
    domain: String,
}

struct PgTlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>
    tokio_postgres::tls::MakeTlsConnect<S> for RustlsConnect
{
    type Stream = PgTlsStream<S>;
    type TlsConnect = RustlsConnector;
    type Error = std::io::Error;
    fn make_tls_connect(&mut self, domain: &str) -> Result<RustlsConnector, std::io::Error> {
        Ok(RustlsConnector {
            config: self.0.clone(),
            domain: domain.to_string(),
        })
    }
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>
    tokio_postgres::tls::TlsConnect<S> for RustlsConnector
{
    type Stream = PgTlsStream<S>;
    type Error = std::io::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<PgTlsStream<S>, std::io::Error>> + Send>,
    >;
    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let name = rustls_pki_types::ServerName::try_from(self.domain)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
            let tls = tokio_rustls::TlsConnector::from(self.config)
                .connect(name, stream)
                .await?;
            Ok(PgTlsStream(tls))
        })
    }
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> tokio::io::AsyncRead for PgTlsStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for PgTlsStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>
    tokio_postgres::tls::TlsStream for PgTlsStream<S>
{
    fn channel_binding(&self) -> tokio_postgres::tls::ChannelBinding {
        tokio_postgres::tls::ChannelBinding::none()
    }
}

fn rustls_client_config() -> Result<std::sync::Arc<rustls::ClientConfig>, String> {
    let loaded = rustls_native_certs::load_native_certs();
    if loaded.certs.is_empty() && !loaded.errors.is_empty() {
        return Err(format!(
            "LEGAL_RAG_DB_TLS: cannot load OS trust store: {:?}",
            loaded.errors
        ));
    }
    let certs = loaded.certs;
    let mut roots = rustls::RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(certs);
    if added == 0 {
        return Err(
            "LEGAL_RAG_DB_TLS: no usable root certificates (set SSL_CERT_FILE to the RDS CA bundle)"
                .to_string(),
        );
    }
    Ok(std::sync::Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

/// Connect to the system DB, spawning the connection driver.
/// NoTls unless `LEGAL_RAG_DB_TLS` opts in (see `db_tls_enabled`);
/// when on, `sslmode` is forced to require regardless of the URL.
pub async fn connect_client(url: &str) -> Result<Client, String> {
    if db_tls_from_env() {
        let mut config: tokio_postgres::Config = url
            .parse()
            .map_err(|e| format!("cannot parse DATABASE_URL: {e}"))?;
        config.ssl_mode(tokio_postgres::config::SslMode::Require);
        let (client, connection) = config
            .connect(RustlsConnect(rustls_client_config()?))
            .await
            .map_err(|e| format!("cannot connect to system DB over TLS: {e}"))?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                warn!(error = %e, "system-db connection ended");
            }
        });
        Ok(client)
    } else {
        let (client, connection) = tokio_postgres::connect(url, NoTls)
            .await
            .map_err(|e| format!("cannot connect to system DB: {e}"))?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                warn!(error = %e, "system-db connection ended");
            }
        });
        Ok(client)
    }
}

async fn connect(url: &str) -> Result<Client, String> {
    connect_client(url).await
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
                        let _ = ready_tx.send(Err(e));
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
                .map_err(|e| format!("system-db reconnect failed: {e}"))?;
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
    let outcome = execute_with_retry(client, url, write).await;
    match &outcome {
        Ok(ExecuteOutcome::StaleRefused) => {
            warn!("stale snapshot refused by generation guard; newer process owns the table");
        }
        Err(e) => {
            warn!(error = %e, "system-db bulk write failed; write lost");
        }
        Ok(ExecuteOutcome::Applied(_)) => {}
    }
    count_outcome(stats, Lane::Bulk, &outcome);
}

async fn writer_loop(
    mut client: Client,
    url: String,
    mut critical_rx: mpsc::Receiver<CriticalJob>,
    mut bulk_rx: mpsc::Receiver<BulkJob>,
    bulk_pending: Arc<std::sync::Mutex<HashMap<String, (u64, DbWrite)>>>,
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
                        let outcome = execute_with_retry(&mut client, &url, &write).await;
                        count_outcome(&stats, Lane::Critical, &outcome);
                        let result = match outcome {
                            Ok(ExecuteOutcome::Applied(_)) => Ok(()),
                            Ok(ExecuteOutcome::StaleRefused) => {
                                Err("stale snapshot refused by generation guard".to_string())
                            }
                            Err(e) => {
                                warn!(error = %e, "system-db critical write failed");
                                Err(e)
                            }
                        };
                        let _ = ack.send(result);
                    }
                    Some(CriticalJob::Query { sql, params, reply }) => {
                        let result = match run_query(&client, &sql, &params).await {
                            Ok(rows) => Ok(rows),
                            Err(e) if client.is_closed() => {
                                // Connection dropped: reconnect and
                                // retry the (idempotent) query once.
                                warn!(error = %e, "system-db connection dropped on query; reconnecting");
                                match reconnect(&url).await {
                                    Ok(c) => {
                                        client = c;
                                        run_query(&client, &sql, &params)
                                            .await
                                            .map_err(|e| db_error_detail(&e))
                                    }
                                    Err(e) => Err(format!(
                                        "system-db reconnect failed: {e}"
                                    )),
                                }
                            }
                            Err(e) => Err(db_error_detail(&e)),
                        };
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
    pending: &std::sync::Mutex<HashMap<String, (u64, DbWrite)>>,
) -> Option<DbWrite> {
    match (job.key, job.write) {
        // Take the newest pending write for the key (coalescing).
        (Some(key), _) => pending.lock().unwrap().remove(&key).map(|(_, w)| w),
        (None, write) => write,
    }
}

/// Remove a pending keyed write only if it is still the caller's
/// own generation (I6 rollback on a full lane).
pub(crate) fn remove_pending_if_gen(
    pending: &mut HashMap<String, (u64, DbWrite)>,
    key: &str,
    generation: u64,
) -> bool {
    if pending.get(key).map(|(g, _)| *g) == Some(generation) {
        pending.remove(key);
        true
    } else {
        false
    }
}

/// Merge an incoming usage delta into a pending one (C5). Returns
/// false when the pair is not mergeable (not both deltas for the
/// same user) and the caller should replace instead. Same period
/// (1s slack): sum. Incoming newer period: replace (the old
/// period's tokens were reset away). Incoming older period: keep
/// the pending newer delta, drop the stale one.
fn merge_usage_delta(existing: &mut DbWrite, incoming: &DbWrite) -> bool {
    let (
        DbWrite::UsageDelta { user_id: eu, period_start: ep, .. },
        DbWrite::UsageDelta { user_id: iu, period_start: ip, .. },
    ) = (&*existing, incoming)
    else {
        return false;
    };
    if eu != iu {
        return false;
    }
    let diff = (*ip - *ep).num_seconds();
    if diff > 1 {
        *existing = incoming.clone();
    } else if diff >= -1 {
        if let (
            DbWrite::UsageDelta {
                llm_prompt_tokens: e_prompt,
                llm_completion_tokens: e_completion,
                embedding_tokens: e_embedding,
                ..
            },
            DbWrite::UsageDelta {
                llm_prompt_tokens: i_prompt,
                llm_completion_tokens: i_completion,
                embedding_tokens: i_embedding,
                ..
            },
        ) = (&mut *existing, incoming)
        {
            *e_prompt += i_prompt;
            *e_completion += i_completion;
            *e_embedding += i_embedding;
        }
    }
    true
}

async fn reconnect(url: &str) -> Result<Client, String> {
    let mut delay = Duration::from_millis(200);
    let mut last: Option<String> = None;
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
    pub clients: Vec<CaseClient>,
    pub fee_entries: Vec<FeeEntry>,
    pub client_invoices: Vec<ClientInvoice>,
    pub client_payments: Vec<ClientPayment>,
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

/// Activity restore order (I9): newest first, matching the
/// in-memory invariant (record inserts at 0, cap drops the tail).
/// ASC here made the cap drop the NEWEST events after a restart.
pub const ACTIVITY_LOAD_SQL: &str = "SELECT id, user_id, user_email, kind, title, detail, matter_id, result_excerpt, payload::text, citations, tokens, created_at, space_id FROM activity ORDER BY created_at DESC LIMIT 25000";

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
            ACTIVITY_LOAD_SQL,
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
            space_id: row_opt_text(&row, 12)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, title, client, kind, status, notes, document_ids::text, is_default, space_id, created_by, created_at, updated_at, \
             case_number, cnr, court, bench, case_type, stage, filing_date, responsible_user_id, client_id, \
             cnr_court_level, status_source, status_checked_at, status_checked_by, last_order_date \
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
            responsible_user_id: row_opt_text(&row, 19)?,
            client_id: row_opt_text(&row, 20)?,
            cnr_court_level: row_opt_text(&row, 21)?,
            status_source: row_opt_text(&row, 22)?,
            status_checked_at: row_opt_time(&row, 23)?,
            status_checked_by: row_opt_text(&row, 24)?,
            last_order_date: row_opt_time(&row, 25)?,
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
            "SELECT id, matter_id, space_id, hearing_at, court, bench, purpose, outcome, next_date, next_hearing_id, order_document_id, created_by, created_at, updated_at, source \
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
            next_hearing_id: row_opt_text(&row, 9)?,
            order_document_id: row_opt_text(&row, 10)?,
            source: row_opt_text(&row, 14)?,
            created_by: row.try_get(11).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 12)?,
            updated_at: row_time(&row, 13)?,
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

    // Clients (migration 004): Space-scoped, linked from matters.
    for row in handle
        .query(
            "SELECT id, space_id, name, kind, email, phone, address, notes, created_by, created_at, updated_at \
             FROM clients ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.clients.push(CaseClient {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            space_id: row.try_get(1).map_err(|e| e.to_string())?,
            name: row.try_get(2).map_err(|e| e.to_string())?,
            kind: row.try_get(3).map_err(|e| e.to_string())?,
            email: row_opt_text(&row, 4)?,
            phone: row_opt_text(&row, 5)?,
            address: row_opt_text(&row, 6)?,
            notes: row_opt_text(&row, 7)?,
            created_by: row.try_get(8).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 9)?,
            updated_at: row_time(&row, 10)?,
        });
    }

    // Fee entries (migrations 004 + 005): integer paise; time
    // entries carry minutes + hourly rate, amount derived in app.
    for row in handle
        .query(
            "SELECT id, matter_id, space_id, kind, amount_paise, description, entry_date, billable, invoice_id, minutes, rate_paise_per_hour, created_by, created_at, updated_at \
             FROM fee_entries ORDER BY entry_date, created_at",
            vec![],
        )
        .await?
    {
        out.fee_entries.push(FeeEntry {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            matter_id: row.try_get(1).map_err(|e| e.to_string())?,
            space_id: row.try_get(2).map_err(|e| e.to_string())?,
            kind: row.try_get(3).map_err(|e| e.to_string())?,
            amount_paise: row.try_get(4).map_err(|e| e.to_string())?,
            description: row.try_get(5).map_err(|e| e.to_string())?,
            entry_date: row_time(&row, 6)?,
            billable: row.try_get(7).map_err(|e| e.to_string())?,
            invoice_id: row_opt_text(&row, 8)?,
            minutes: row.try_get(9).map_err(|e| e.to_string())?,
            rate_paise_per_hour: row.try_get(10).map_err(|e| e.to_string())?,
            created_by: row.try_get(11).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 12)?,
            updated_at: row_time(&row, 13)?,
        });
    }

    // Invoices + payments (migrations 004 + 006): integer paise,
    // tax_bps integer basis points, totals derived in the app.
    for row in handle
        .query(
            "SELECT id, space_id, client_id, matter_id, number, amount_paise, tax_bps, tax_paise, status, issued_on, due_on, created_by, created_at, updated_at, snapshot_client_name, snapshot_matter_title, snapshot_lines::text \
             FROM client_invoices ORDER BY created_at",
            vec![],
        )
        .await?
    {
        out.client_invoices.push(ClientInvoice {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            space_id: row.try_get(1).map_err(|e| e.to_string())?,
            client_id: row.try_get(2).map_err(|e| e.to_string())?,
            matter_id: row_opt_text(&row, 3)?,
            number: row.try_get(4).map_err(|e| e.to_string())?,
            amount_paise: row.try_get(5).map_err(|e| e.to_string())?,
            tax_bps: row.try_get(6).map_err(|e| e.to_string())?,
            tax_paise: row.try_get(7).map_err(|e| e.to_string())?,
            status: row.try_get(8).map_err(|e| e.to_string())?,
            issued_on: row_opt_time(&row, 9)?,
            due_on: row_opt_time(&row, 10)?,
            snapshot_client_name: row_opt_text(&row, 14)?,
            snapshot_matter_title: row_opt_text(&row, 15)?,
            snapshot_lines: row_opt_text(&row, 16)?
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default(),
            created_by: row.try_get(11).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 12)?,
            updated_at: row_time(&row, 13)?,
        });
    }

    for row in handle
        .query(
            "SELECT id, space_id, invoice_id, amount_paise, paid_on, method, reference, created_by, created_at, updated_at \
             FROM client_payments ORDER BY paid_on, created_at",
            vec![],
        )
        .await?
    {
        out.client_payments.push(ClientPayment {
            id: row.try_get(0).map_err(|e| e.to_string())?,
            space_id: row.try_get(1).map_err(|e| e.to_string())?,
            invoice_id: row.try_get(2).map_err(|e| e.to_string())?,
            amount_paise: row.try_get(3).map_err(|e| e.to_string())?,
            paid_on: row_time(&row, 4)?,
            method: row.try_get(5).map_err(|e| e.to_string())?,
            reference: row_opt_text(&row, 6)?,
            created_by: row.try_get(7).map_err(|e| e.to_string())?,
            created_at: row_time(&row, 8)?,
            updated_at: row_time(&row, 9)?,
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
    fn schema_sql_covers_001_to_014() {
        for marker in [
            "court_families",          // 010 registry
            "court_cases",             // 011
            "NULLS NOT DISTINCT",      // 011 uniques
            "court_ingest_queue",      // 012
            "court_hearing_proposals", // 013
            "summary_hash",            // 014
            "aliases",                 // 014
        ] {
            assert!(SCHEMA_SQL.contains(marker), "SCHEMA_SQL missing {marker}");
        }
    }

    #[test]
    fn activity_loads_newest_first() {
        // I9: in-memory activity is newest-first; PG restore must
        // match or the cap drops the newest events.
        assert!(
            ACTIVITY_LOAD_SQL.contains("ORDER BY created_at DESC"),
            "{ACTIVITY_LOAD_SQL}"
        );
    }

    #[test]
    fn db_tls_env_is_opt_in_only() {
        // Prod RDS runs nossl (jv-pg16-nossl): unset/off stays NoTls.
        for off in [None, Some(""), Some("0"), Some("false"), Some("off"), Some("no")] {
            assert!(!db_tls_enabled(off), "{off:?}");
        }
        for on in ["1", "true", "TRUE", "require", "verify-full"] {
            assert!(db_tls_enabled(Some(on)), "{on}");
        }
    }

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

    /// Live tests share one scratch DB and both apply SCHEMA_SQL:
    /// serialize them (parallel DDL deadlocks).
    static LIVE_DB_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        let _live_guard = LIVE_DB_LOCK.lock().await;
        let mut client = connect_client(&url).await.expect("connect scratch DB");
        client.batch_execute(SCHEMA_SQL).await.expect("apply migrations 001-014");
        drop(client);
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
        handle.flush().await.expect("flush");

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

    /// Live-DB case-money round-trip (A12): applies SCHEMA_SQL
    /// (migrations 001-014) itself, then writes one matter (CNR
    /// fields, 007), client, fee (time columns, 005), invoice
    /// (tax_bps 006 + snapshot 008), payment, CNR-imported
    /// hearing (008) and Space-stamped audit event (009) through
    /// the real writer and reads them back via load_all.
    /// Gated on TEST_DATABASE_URL; point it at a SCRATCH database
    /// (schema is applied, rows are left behind with fresh ids).
    #[tokio::test]
    async fn live_case_money_migrations_round_trip() {
        let url = match std::env::var("TEST_DATABASE_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => {
                eprintln!("skipping live case-money test: TEST_DATABASE_URL is unset");
                return;
            }
        };
        let _live_guard = LIVE_DB_LOCK.lock().await;
        let mut client = connect_client(&url).await.expect("connect scratch DB");
        client.batch_execute(SCHEMA_SQL).await.expect("apply migrations 001-014");
        drop(client);
        let (handle, _join) = spawn_writer(&url).await.expect("spawn writer");
        let stamp = legal_rag_common::new_id();
        let (space_id, matter_id, client_id) = (
            format!("sp-live-{stamp}"),
            format!("m-live-{stamp}"),
            format!("c-live-{stamp}"),
        );
        let now = Utc::now();
        handle.enqueue(crate::db_sql::upsert_matter(&Matter {
            id: matter_id.clone(),
            title: "Live v Test".into(),
            client: "Live Client".into(),
            kind: "Litigation".into(),
            status: "Active".into(),
            notes: String::new(),
            document_ids: Vec::new(),
            is_default: false,
            space_id: Some(space_id.clone()),
            case_number: Some("CS/1/2027".into()),
            cnr: Some("DLHC010012342027".into()),
            court: Some("Delhi High Court".into()),
            bench: None,
            case_type: None,
            stage: Some("Arguments".into()),
            filing_date: None,
            responsible_user_id: None,
            client_id: Some(client_id.clone()),
            cnr_court_level: Some("high_court".into()),
            status_source: Some("manual-ecourts".into()),
            status_checked_at: Some(now),
            status_checked_by: Some("live@example.test".into()),
            last_order_date: Some(now),
            created_by: "live@example.test".into(),
            created_at: now,
            updated_at: now,
        }));
        handle.enqueue(crate::db_sql::upsert_client(&CaseClient {
            id: client_id.clone(),
            space_id: space_id.clone(),
            name: "Live Client".into(),
            kind: "individual".into(),
            email: None,
            phone: None,
            address: None,
            notes: None,
            created_by: "u-live".into(),
            created_at: now,
            updated_at: now,
        }));
        handle.enqueue(crate::db_sql::upsert_fee_entry(&FeeEntry {
            id: format!("f-live-{stamp}"),
            matter_id: matter_id.clone(),
            space_id: space_id.clone(),
            kind: "time".into(),
            amount_paise: 300_000,
            description: "Drafting".into(),
            entry_date: now,
            billable: true,
            invoice_id: Some(format!("inv-live-{stamp}")),
            minutes: Some(90),
            rate_paise_per_hour: Some(200_000),
            created_by: "u-live".into(),
            created_at: now,
            updated_at: now,
        }));
        handle.enqueue(crate::db_sql::upsert_client_invoice(&ClientInvoice {
            id: format!("inv-live-{stamp}"),
            space_id: space_id.clone(),
            client_id: client_id.clone(),
            matter_id: Some(matter_id.clone()),
            number: format!("Ä-LIVE-{stamp}"),
            amount_paise: 300_000,
            tax_bps: 1800,
            tax_paise: 54_000,
            status: "sent".into(),
            issued_on: Some(now),
            due_on: Some(now),
            snapshot_client_name: Some("Live Client".into()),
            snapshot_matter_title: Some("Live v Test".into()),
            snapshot_lines: vec![crate::cases::InvoiceLineSnapshot {
                fee_entry_id: format!("f-live-{stamp}"),
                description: "Drafting".into(),
                kind: "time".into(),
                entry_date: now,
                amount_paise: 300_000,
            }],
            created_by: "u-live".into(),
            created_at: now,
            updated_at: now,
        }));
        handle.enqueue(crate::db_sql::upsert_client_payment(&ClientPayment {
            id: format!("p-live-{stamp}"),
            space_id: space_id.clone(),
            invoice_id: format!("inv-live-{stamp}"),
            amount_paise: 100_000,
            paid_on: now,
            method: "upi".into(),
            reference: Some("UTR-LIVE".into()),
            created_by: "u-live".into(),
            created_at: now,
            updated_at: now,
        }));
        handle.enqueue(crate::db_sql::upsert_hearing(&Hearing {
            id: format!("h-live-{stamp}"),
            matter_id: matter_id.clone(),
            space_id: space_id.clone(),
            hearing_at: now,
            court: None,
            bench: None,
            purpose: "Arguments".into(),
            outcome: None,
            next_date: None,
            next_hearing_id: None,
            order_document_id: None,
            source: Some("manual-ecourts".into()),
            created_by: "u-live".into(),
            created_at: now,
            updated_at: now,
        }));
        handle.enqueue(crate::db_sql::insert_event(
            &ActivityEvent::new("u-live", "live@example.test", "case",
                "Client added", "Live Client (individual)", "", 0, 0)
                .with_space(Some(space_id.clone())),
        ));
        handle.flush().await.expect("flush");

        let loaded = load_all(&handle).await.expect("load_all");
        let matter = loaded.matters.iter().find(|m| m.id == matter_id)
            .expect("matter round-trips");
        assert_eq!(matter.client_id.as_deref(), Some(client_id.as_str()));
        assert_eq!(matter.cnr_court_level.as_deref(), Some("high_court"));
        assert_eq!(matter.status_source.as_deref(), Some("manual-ecourts"));
        assert!(loaded.clients.iter().any(|c| c.id == client_id));
        let fee = loaded.fee_entries.iter()
            .find(|f| f.id == format!("f-live-{stamp}")).expect("fee round-trips");
        assert_eq!((fee.minutes, fee.rate_paise_per_hour), (Some(90), Some(200_000)));
        let inv = loaded.client_invoices.iter()
            .find(|i| i.id == format!("inv-live-{stamp}")).expect("invoice round-trips");
        assert_eq!((inv.tax_bps, inv.tax_paise), (1800, 54_000));
        assert_eq!(inv.snapshot_client_name.as_deref(), Some("Live Client"));
        assert_eq!(inv.snapshot_lines.len(), 1);
        assert_eq!(inv.snapshot_lines[0].amount_paise, 300_000);
        assert!(loaded.client_payments.iter()
            .any(|p| p.id == format!("p-live-{stamp}") && p.amount_paise == 100_000));
        let hearing = loaded.hearings.iter()
            .find(|h| h.id == format!("h-live-{stamp}")).expect("hearing round-trips");
        assert_eq!(hearing.source.as_deref(), Some("manual-ecourts"));
        assert!(loaded.activity.iter().any(|e|
            e.space_id.as_deref() == Some(space_id.as_str()) && e.title == "Client added"),
            "Space-stamped audit round-trips");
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
            Some((_, DbWrite::Sql { sql, .. })) => assert_eq!(sql, "NEW"),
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

    #[test]
    fn keyed_full_lane_rollback_removes_only_own_generation() {
        // I6: a newer write replacing pending while the first sender
        // discovers the lane is full must not be removed by the first.
        let mut pending: HashMap<String, (u64, DbWrite)> = HashMap::new();
        pending.insert("graph".into(), (2, DbWrite::sql("NEW", vec![])));
        assert!(!remove_pending_if_gen(&mut pending, "graph", 1), "stale sender must not remove newer write");
        assert!(pending.contains_key("graph"));
        assert!(remove_pending_if_gen(&mut pending, "graph", 2));
        assert!(pending.is_empty());
        // Full lane: keyed write dropped + counted, nothing left pending.
        let (handle, _rx) = DbWriterHandle::test_pair(1, 1);
        handle.enqueue_bulk(DbWrite::sql("FILL", vec![]));
        handle.enqueue_bulk_keyed("graph", DbWrite::sql("SNAP", vec![]));
        assert_eq!(handle.stats.bulk_dropped.load(Ordering::Relaxed), 1);
        assert!(handle.bulk_pending.lock().unwrap().is_empty());
    }

    #[test]
    fn snapshot_guard_inserts_or_ignores_before_locking() {
        // C3: SELECT..FOR UPDATE on a missing row locks nothing, so
        // two first snapshots can both pass. Insert-or-ignore first.
        let sql = snapshot_guard_sql();
        assert!(sql[0].contains("ON CONFLICT (key) DO NOTHING"), "{}", sql[0]);
        assert!(sql[1].contains("FOR UPDATE"), "{}", sql[1]);
        assert!(sql[2].contains("generation <= $2"), "conditional update: {}", sql[2]);
    }

    #[test]
    fn usage_deltas_merge_when_coalesced() {
        // C5: coalescing must sum deltas, not replace (lost tokens).
        let (handle, mut rx) = DbWriterHandle::test_pair(4, 4);
        let period = Utc::now();
        let delta = |n: u64| DbWrite::UsageDelta {
            user_id: "u1".into(),
            period_start: period,
            llm_prompt_tokens: n,
            llm_completion_tokens: 0,
            embedding_tokens: 0,
        };
        handle.enqueue_bulk_keyed("usage:u1", delta(10));
        handle.enqueue_bulk_keyed("usage:u1", delta(5));
        assert_eq!(handle.stats.bulk_coalesced.load(Ordering::Relaxed), 1);
        let job = rx.bulk.blocking_recv().expect("one job");
        assert_eq!(job.key.as_deref(), Some("usage:u1"));
        assert!(rx.bulk.try_recv().is_err());
        let pending = handle.bulk_pending.lock().unwrap();
        match pending.get("usage:u1") {
            Some((_, DbWrite::UsageDelta { llm_prompt_tokens, .. })) => {
                assert_eq!(*llm_prompt_tokens, 15, "deltas summed");
            }
            other => panic!("expected merged usage delta, got {other:?}"),
        }
    }

    /// Store with an active basic subscription, a second (renewing)
    /// payment initiated, and 40k pre-renewal usage sitting as a
    /// pending bulk delta (writer attached, bulk not drained).
    fn renewing_store_with_pending_usage() -> (
        Arc<crate::billing::BillingStore>,
        DbWriterHandle,
        TestWriter,
        String,
    ) {
        use legal_rag_rag::usage::UsageTotals;
        let store = Arc::new(crate::billing::BillingStore::new());
        let basic = crate::billing::plan_by_id("basic").unwrap();
        let p1 = store.create_payment("u1", "a@b.c", &basic, "mock").unwrap();
        store.mark_paid(&p1.id, None).unwrap().unwrap();
        let p2 = store.create_payment("u1", "a@b.c", &basic, "mock").unwrap();
        let (handle, rx) = DbWriterHandle::test_pair(4, 4);
        store.attach_db(handle.clone());
        store
            .add_usage("u1", &UsageTotals { llm_prompt_tokens: 40_000, ..Default::default() })
            .unwrap();
        (store, handle, rx, p2.id)
    }

    /// Drain queued bulk jobs the way the writer does and sum the
    /// usage-delta tokens that would land in the DB.
    fn drain_bulk_usage_tokens(rx: &mut TestWriter, handle: &DbWriterHandle) -> u64 {
        let mut total = 0;
        while let Ok(job) = rx.bulk.try_recv() {
            if let Some(DbWrite::UsageDelta { llm_prompt_tokens, .. }) =
                resolve_bulk(job, &handle.bulk_pending)
            {
                total += llm_prompt_tokens;
            }
        }
        total
    }

    #[test]
    fn renewing_mark_paid_drops_pending_usage_delta() {
        // C5 renewal: renewing keeps period_start and resets usage
        // via the critical lane, which drains before bulk. The
        // pending same-period delta would land after the reset
        // and resurrect pre-renewal tokens, and post-reset usage
        // would merge into it. mark_paid must drop it.
        use legal_rag_rag::usage::UsageTotals;
        let (store, handle, mut rx, payment_id) = renewing_store_with_pending_usage();
        let (_, sub_before) = store.current_plan("u1");
        let s = store.clone();
        let paid = std::thread::spawn(move || s.mark_paid(&payment_id, None));
        let job = rx.critical.blocking_recv().expect("mark_paid critical job");
        let CriticalJob::Write { ack, .. } = job else { panic!("write job") };
        let _ = ack.send(Ok(()));
        paid.join().unwrap().unwrap().unwrap();
        let (_, sub_after) = store.current_plan("u1");
        assert_eq!(sub_after.period_start, sub_before.period_start, "renewal keeps period_start");
        assert!(sub_after.period_end > sub_before.period_end, "renewal extends period_end");
        assert_eq!(store.usage_of("u1").total(), 0, "usage reset on renewal");
        // Post-reset usage lands before the bulk lane drains.
        store
            .add_usage("u1", &UsageTotals { llm_prompt_tokens: 7, ..Default::default() })
            .unwrap();
        assert_eq!(store.usage_of("u1").total(), 7, "post-reset usage counts in memory");
        // Drain bulk onto the reset DB row (0): only the
        // post-reset 7 may land, not the pre-renewal 40k.
        assert_eq!(
            drain_bulk_usage_tokens(&mut rx, &handle),
            7,
            "pre-renewal pending delta must not resurrect after reset"
        );
    }

    #[test]
    fn failed_mark_paid_restores_pending_usage_delta() {
        // Dropping the pending delta for the reset must not lose
        // usage when the critical write fails: no reset happened,
        // so the delta still has to land.
        let (store, handle, mut rx, payment_id) = renewing_store_with_pending_usage();
        let s = store.clone();
        let paid = std::thread::spawn(move || s.mark_paid(&payment_id, None));
        let job = rx.critical.blocking_recv().expect("mark_paid critical job");
        let CriticalJob::Write { ack, .. } = job else { panic!("write job") };
        let _ = ack.send(Err("db exploded".to_string()));
        assert!(paid.join().unwrap().is_err(), "failed ack surfaces");
        assert_eq!(store.usage_of("u1").total(), 40_000, "no reset on failure");
        assert_eq!(
            drain_bulk_usage_tokens(&mut rx, &handle),
            40_000,
            "pending delta restored after failed mark_paid"
        );
    }

    #[test]
    fn critical_timeout_has_own_counter_and_stale_counts_as_failed() {
        // I12: timeout is not a failure (write may still land and
        // count applied); stale refusal counts in the lane failed
        // counter too, so queued = applied + failed + in-flight.
        let (handle, _rx) = DbWriterHandle::test_pair(4, 4);
        let err = handle
            .write_critical_sync_timeout(DbWrite::sql("SELECT 1", vec![]), Duration::from_millis(50))
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert_eq!(handle.stats.critical_timed_out.load(Ordering::Relaxed), 1);
        assert_eq!(handle.stats.critical_failed.load(Ordering::Relaxed), 0);
        assert_eq!(handle.health_json()["critical_timed_out"], 1);

        let stats = DbStats::default();
        count_outcome(&stats, Lane::Bulk, &Ok(ExecuteOutcome::StaleRefused));
        count_outcome(&stats, Lane::Critical, &Ok(ExecuteOutcome::StaleRefused));
        assert_eq!(stats.stale_snapshots_refused.load(Ordering::Relaxed), 2);
        assert_eq!(stats.bulk_failed.load(Ordering::Relaxed), 1);
        assert_eq!(stats.critical_failed.load(Ordering::Relaxed), 1);
        assert_eq!(stats.bulk_applied.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn query_and_flush_time_out_and_retry_once() {
        // I11: a wedged writer must not hang boot/shutdown forever.
        let (handle, mut rx) = DbWriterHandle::test_pair(8, 8);
        let h = handle.clone();
        let q = tokio::spawn(async move {
            h.query_with_timeout("SELECT 1", vec![], Duration::from_millis(50), 2).await
        });
        let mut held = Vec::new();
        for _ in 0..2 {
            let job = rx.critical.recv().await.expect("query attempt");
            assert!(matches!(job, CriticalJob::Query { .. }));
            held.push(job); // never reply: writer wedged
        }
        let err = q.await.unwrap().unwrap_err();
        assert!(err.contains("timed out"), "{err}");

        let h = handle.clone();
        let f = tokio::spawn(async move {
            h.flush_with_timeout(Duration::from_millis(50), 2).await
        });
        let mut held = Vec::new();
        for _ in 0..2 {
            let job = rx.critical.recv().await.expect("flush attempt");
            assert!(matches!(job, CriticalJob::Flush { .. }));
            held.push(job);
        }
        assert!(f.await.unwrap().is_err());
    }
}
