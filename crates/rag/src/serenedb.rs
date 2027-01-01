//! Vector storage on [SereneDB](https://serenedb.com).
//!
//! SereneDB speaks the PostgreSQL wire protocol (v3.0, port 7890) and stores
//! embeddings in `FLOAT[N]` columns, searched with the `<=>` cosine-distance
//! operator. This implements the [`VectorStore`] trait over `tokio-postgres`,
//! so the rest of the pipeline is unchanged.
//!
//! ```sql
//! CREATE TABLE legal_chunks (
//!     chunk_id  TEXT PRIMARY KEY,
//!     doc_id    TEXT,
//!     ordinal   BIGINT,
//!     text      TEXT,
//!     metadata  TEXT,
//!     embedding FLOAT[1536]
//! );
//! CREATE INDEX legal_chunks_vec_idx ON legal_chunks
//!     USING inverted (embedding ivf (metric = 'cosine'));
//! ```

use async_trait::async_trait;
use legal_rag_common::Result;
use std::collections::HashMap;
use tracing::{info, warn};

use crate::vector_store::{ChunkRecord, ScoredChunk, VectorStore};

/// Escape a string for interpolation into a SQL literal.
fn esc(s: &str) -> String {
    // PostgreSQL text cannot carry NUL or most C0 controls; PDF text
    // layers do contain them (broken ToUnicode maps), and one such
    // chunk made the whole insert fail with "error encoding message
    // to server", dropping the document. Strip them at this boundary.
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
        .collect::<String>()
        .replace('\'', "''")
}

/// Format an embedding as a SereneDB vector literal: `[0.1,0.2,...]`.
fn vector_literal(embedding: &[f32]) -> String {
    let inner: Vec<String> = embedding.iter().map(|v| format!("{v:?}")).collect();
    format!("[{}]", inner.join(","))
}

/// Parse the bracketed text form for a `FLOAT[N]` value:
/// `[0.1,0.2,...]` (with `[]` for an empty vector). This is the form
/// [`vector_literal`] writes; it is retained as a read fallback for any
/// server build that presents the returned column as text.
fn parse_vector_literal(value: &str) -> std::result::Result<Vec<f32>, String> {
    let inner = value
        .trim()
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .ok_or_else(|| format!("vector value is not bracketed: {value:?}"))?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<f32>()
                .map_err(|e| format!("invalid vector component {part:?}: {e}"))
        })
        .collect()
}

/// Maximum number of valid records whose delete + insert are grouped in
/// one upsert batch. Keeping each delete with its insert bounds the blast
/// radius of a mid-upsert database failure to one batch; callers clean
/// up the whole document on failure, so the batch only needs to bound
/// statement size, not recovery scope. Raised 25 -> 500 (2026-12-04):
/// at 25 a ~1,800-record Phase C document cost 144 SQL statements and
/// ~5s of SereneDB index maintenance, capping SC apply at ~0.6 docs/s.
const MAX_UPSERT_BATCH: usize = 500;

/// A record rejected before any SQL is issued because its embedding
/// cannot be stored in this store's `FLOAT[dims]` column.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SkippedUpsertRecord {
    id: String,
    embedding_len: usize,
    expected_dims: usize,
    reason: String,
}

/// The SQL-facing upsert plan: valid records grouped into bounded
/// batches, plus every rejected record. Skipped ids occur only in
/// `skipped` — never in a batch — so the delete that precedes each batch
/// insert can never remove an existing row for a skipped id.
#[derive(Debug)]
struct UpsertPlan {
    batches: Vec<Vec<ChunkRecord>>,
    skipped: Vec<SkippedUpsertRecord>,
}

/// Validate and batch an upsert without touching the database. A record
/// is valid only when its embedding length equals the store's configured
/// dimensions exactly; empty and wrong-sized embeddings are reported as
/// skipped rather than being allowed to fail (or precede deletion for)
/// the whole upsert.
fn plan_upsert(records: Vec<ChunkRecord>, expected_dims: usize) -> UpsertPlan {
    let mut valid = Vec::new();
    let mut skipped = Vec::new();
    for record in records {
        let embedding_len = record.embedding.len();
        if embedding_len == expected_dims {
            valid.push(record);
        } else {
            skipped.push(SkippedUpsertRecord {
                id: record.id.clone(),
                embedding_len,
                expected_dims,
                reason: format!(
                    "embedding has {embedding_len} dimension(s); expected {expected_dims}"
                ),
            });
        }
    }
    UpsertPlan {
        batches: valid.chunks(MAX_UPSERT_BATCH).map(|batch| batch.to_vec()).collect(),
        skipped,
    }
}

/// Build the CREATE TABLE statement (pure, unit-testable).
fn create_table_sql(table: &str, dims: usize) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {table} (\
            chunk_id TEXT PRIMARY KEY, \
            doc_id TEXT, \
            ordinal BIGINT, \
            text TEXT, \
            metadata TEXT, \
            embedding FLOAT[{dims}])"
    )
}

/// Build the IVF vector index statement (pure, unit-testable).
fn create_index_sql(table: &str) -> String {
    format!(
        "CREATE INDEX IF NOT EXISTS {table}_vec_idx ON {table} \
         USING inverted (embedding ivf (metric = 'cosine'))"
    )
}

/// Vector store backed by SereneDB.
pub struct SereneDbVectorStore {
    // Behind a lock so a dropped connection can be replaced: SereneDB
    // closes sessions under load (checkpoint/compaction), and a bare
    // tokio_postgres Client never recovers — every later query fails
    // "connection closed" (SC apply 2026-12-04: 2,412 http_500s).
    // Arc so the periodic warm-up task can share the client.
    client: std::sync::Arc<tokio::sync::RwLock<tokio_postgres::Client>>,
    url: String,
    table: String,
    dims: usize,
    version: std::sync::atomic::AtomicU64,
}

impl SereneDbVectorStore {
    /// Connect and ensure the chunks table (+ IVF index) exists.
    pub async fn connect(url: &str, table: &str, dims: usize) -> Result<Self> {
        let (client, connection) =
            tokio_postgres::connect(url, tokio_postgres::NoTls)
                .await
                .map_err(|e| {
                    legal_rag_common::Error::Config(format!("serenedb connect failed: {e}"))
                })?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                warn!(error = %e, "serenedb connection closed");
            }
        });
        let store = Self {
            client: std::sync::Arc::new(tokio::sync::RwLock::new(client)),
            url: url.to_string(),
            table: table.to_string(),
            dims,
            version: std::sync::atomic::AtomicU64::new(0),
        };
        // Transaction probe (I10): a store that answers SELECTs
        // but cannot BEGIN (read-only replica, broken session)
        // would fail every upsert later. Probe at connect so the
        // failure lands in the boot degraded path instead.
        store
            .batch_execute("BEGIN; ROLLBACK")
            .await
            .map_err(|e| {
                legal_rag_common::Error::Config(format!(
                    "serenedb transaction probe (BEGIN; ROLLBACK) failed: {e}"
                ))
            })?;
        store.ensure_schema(dims).await?;
        // Warm the IVF index: the first ANN query after a restart
        // loads inverted-index segments and took 86.6s live
        // (2026-12-06 probe) vs 1.1s warm — past the 30s
        // vector-leg bound. Pay it here, before the listener
        // serves, bounded so a sick index cannot hang startup.
        let zero = vec![0.0; dims];
        let warm_sql = search_sql(&store.table, &zero, 1);
        let warm = store.query(&warm_sql);
        match tokio::time::timeout(std::time::Duration::from_secs(180), warm).await {
            Ok(Ok(_)) => info!("serenedb vector index warmed"),
            Ok(Err(e)) => warn!(error = %e, "serenedb vector warm-up failed"),
            Err(_) => warn!("serenedb vector warm-up timed out"),
        }
        // Keep the index warm: an apply batch adds fresh segments
        // and the next search pays the segment load again (38s
        // live 2026-12-09 after the SC-00007 apply, vs 0.2s warm;
        // the retrieval proof 502'd on the 30s leg bound). A
        // periodic top-1 search pays that load within one
        // interval of any apply instead of on a user query.
        //
        // The probe set must span the vector space: a zero-vector
        // probe only warms the IVF lists nearest zero. After the
        // citator backfills scanned 10.4M chunk texts (evicting
        // index pages from SereneDB's cache), real queries still
        // paid 18.5s cold vs 0.06s warm (2026-12-09) and 502'd
        // past the 30s leg bound. Probes are real stored
        // embeddings sampled across the doc-id hex space.
        {
            let client = store.client.clone();
            let table = store.table.clone();
            tokio::spawn(async move {
                let zero = vec![0.0; dims];
                let zero_sql = search_sql(&table, &zero, 1);
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    let probes = {
                        let c = client.read().await;
                        let mut out: Vec<Vec<f32>> = Vec::new();
                        for hex in "0123456789abcdef".chars() {
                            let sql = format!(
                                "SELECT embedding FROM {table} WHERE chunk_id > 'doc-{hex}' ORDER BY chunk_id ASC LIMIT 1"
                            );
                            if let Ok(rows) = c.query(&sql, &[]).await {
                                if let Some(row) = rows.first() {
                                    if let Ok(v) = row.try_get::<usize, Vec<f32>>(0) {
                                        if v.len() == dims {
                                            out.push(v);
                                        }
                                    }
                                }
                            }
                        }
                        out
                    };
                    let mut sqls: Vec<String> = vec![zero_sql.clone()];
                    for p in &probes {
                        sqls.push(search_sql(&table, p, 5));
                    }
                    for sql in &sqls {
                        let res = {
                            let c = client.read().await;
                            c.query(sql, &[]).await
                        };
                        if let Err(e) = res {
                            warn!(error = %e, "serenedb periodic warm-up failed");
                            break;
                        }
                    }
                }
            });
        }
        info!(url = %mask_url(url), table = %table, "connected to serenedb");
        Ok(store)
    }

    async fn ensure_schema(&self, dims: usize) -> Result<()> {
        self.batch_execute(&create_table_sql(&self.table, dims))
            .await
            .map_err(|e| {
                legal_rag_common::Error::Config(format!("serenedb create table failed: {e}"))
            })?;
        // IVF index is an optimization; exact search works without it.
        if let Err(e) = self.batch_execute(&create_index_sql(&self.table)).await {
            warn!(error = %e, "serenedb vector index creation failed; continuing without it");
        }
        Ok(())
    }

    /// Replace the client with a fresh connection (schema already
    /// ensured; SereneDB keeps table + indexes server-side).
    async fn reconnect(&self) -> std::result::Result<(), tokio_postgres::Error> {
        let (client, connection) =
            tokio_postgres::connect(&self.url, tokio_postgres::NoTls).await?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                warn!(error = %e, "serenedb connection closed");
            }
        });
        *self.client.write().await = client;
        warn!("serenedb reconnected after connection loss");
        Ok(())
    }

    /// Run one statement; on a closed-connection error, reconnect and
    /// retry exactly once. Statements here are idempotent by design
    /// (delete-then-insert batches, plain selects/deletes).
    async fn batch_execute(
        &self,
        sql: &str,
    ) -> std::result::Result<(), tokio_postgres::Error> {
        let first = {
            let client = self.client.read().await;
            client.batch_execute(sql).await
        };
        match first {
            Ok(()) => Ok(()),
            Err(e) if e.is_closed() => {
                self.reconnect().await?;
                let client = self.client.read().await;
                client.batch_execute(sql).await
            }
            Err(e) => Err(e),
        }
    }

    async fn query(
        &self,
        sql: &str,
    ) -> std::result::Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
        let first = {
            let client = self.client.read().await;
            client.query(sql, &[]).await
        };
        match first {
            Ok(rows) => Ok(rows),
            Err(e) if e.is_closed() => {
                self.reconnect().await?;
                let client = self.client.read().await;
                client.query(sql, &[]).await
            }
            Err(e) => Err(e),
        }
    }

    async fn execute(
        &self,
        sql: &str,
    ) -> std::result::Result<u64, tokio_postgres::Error> {
        let first = {
            let client = self.client.read().await;
            client.execute(sql, &[]).await
        };
        match first {
            Ok(n) => Ok(n),
            Err(e) if e.is_closed() => {
                self.reconnect().await?;
                let client = self.client.read().await;
                client.execute(sql, &[]).await
            }
            Err(e) => Err(e),
        }
    }

    /// Whole-corpus chunk fetch in bounded pages. One unpaged
    /// SELECT over ~1.7M chunks (embeddings included) db-errored
    /// against SereneDB's 5GB global limit and starved the single
    /// connection during apply (2026-12-05 citator backfills:
    /// "serenedb all_chunks failed: db error"). OFFSET paging over
    /// (doc_id, ordinal, chunk_id) then db-errored again at
    /// offset 74,000 (2026-12-06): every page re-sorts the whole
    /// table and discards the skipped prefix. Keyset paging on
    /// the chunk_id primary key makes each page an index range
    /// scan; consumers (citator, BM25 build, snapshot saver) are
    /// order-insensitive.
    async fn chunks_paged(&self, with_embedding: bool) -> Result<Vec<ChunkRecord>> {
        const PAGE: usize = 2000;
        let cols = if with_embedding {
            "chunk_id, doc_id, ordinal, text, metadata, embedding"
        } else {
            "chunk_id, doc_id, ordinal, text, metadata"
        };
        let mut out: Vec<ChunkRecord> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let sql = page_sql(&self.table, cols, after.as_deref(), PAGE);
            let rows = self.query(&sql).await.map_err(|e| {
                legal_rag_common::Error::BadRequest(format!(
                    "serenedb all_chunks failed after {:?}: {e}",
                    after.as_deref().unwrap_or("<start>")
                ))
            })?;
            let n = rows.len();
            for row in rows {
                let rec = decode_chunk_row(&row, with_embedding)?;
                after = Some(rec.id.clone());
                out.push(rec);
            }
            if n < PAGE {
                break;
            }
        }
        Ok(out)
    }
}

/// Build one keyset page query for the whole-corpus fetch (pure,
/// unit-testable). `after` is the last chunk_id of the previous
/// page; chunk_id is the primary key, so the predicate is an
/// index range bound, not a scan-and-discard.
fn page_sql(table: &str, cols: &str, after: Option<&str>, page: usize) -> String {
    match after {
        None => format!(
            "SELECT {cols} FROM {table} ORDER BY chunk_id ASC LIMIT {page}"
        ),
        Some(id) => format!(
            "SELECT {cols} FROM {table} WHERE chunk_id > '{}' \
             ORDER BY chunk_id ASC LIMIT {page}",
            esc(id)
        ),
    }
}

/// Build the bounded header-chunk text search (pure,
/// unit-testable). Needles are literal: LIKE wildcards are
/// stripped, never honoured, so a party name cannot widen the
/// search. Ordinal bound keeps it to header chunks — a body
/// citation of another case must not match.
fn text_search_sql(table: &str, needles: &[String], limit: usize) -> String {
    let likes: Vec<String> = needles
        .iter()
        .map(|n| {
            let clean: String = n.chars().filter(|c| !matches!(c, '%' | '_' | '\\')).collect();
            format!("text LIKE '%{}%'", esc(&clean))
        })
        .collect();
    format!(
        "SELECT chunk_id, doc_id, ordinal, text, metadata FROM {table} \
         WHERE ordinal <= 5 AND ({}) LIMIT {}",
        likes.join(" OR "),
        limit.max(1)
    )
}

/// Build the vector-search query (pure, unit-testable). SereneDB
/// ANN runs against the inverted-index relation, not the table:
/// `FROM {table}_vec_idx ORDER BY embedding <=> …` plans an
/// IRESEARCH_SCAN with cosine_distance Top-N, while the same
/// query against the table plans SEQ_SCAN + TOP_N — an exact
/// scan over 10.4M rows that timed out past 150s live
/// (2026-12-06 probe; prod vector leg bound is 30s). The index
/// relation resolves non-indexed columns via table lookup, so
/// full chunk rows come back in one query.
fn search_sql(table: &str, query: &[f32], top_k: usize) -> String {
    let lit = vector_literal(query);
    format!(
        "SELECT chunk_id, doc_id, ordinal, text, metadata, \
         (embedding <=> '{lit}')::float8 AS distance \
         FROM {table}_vec_idx ORDER BY embedding <=> '{lit}' ASC LIMIT {}",
        top_k.max(1),
    )
}

/// Exact-scan fallback for when the IVF index relation is
/// unavailable (index creation is best-effort at connect).
fn search_sql_table(table: &str, query: &[f32], top_k: usize) -> String {
    let lit = vector_literal(query);
    format!(
        "SELECT chunk_id, doc_id, ordinal, text, metadata, \
         (embedding <=> '{lit}')::float8 AS distance \
         FROM {table} ORDER BY embedding <=> '{lit}' ASC LIMIT {}",
        top_k.max(1),
    )
}

/// Decode one legal_chunks row. SereneDB writes vectors from the
/// bracketed text literal, but tokio-postgres exposes the returned
/// FLOAT[N] value as an f32 array; accept the typed form first and
/// the text form as a fallback.
fn decode_chunk_row(row: &tokio_postgres::Row, with_embedding: bool) -> Result<ChunkRecord> {
    let metadata: HashMap<String, String> = row
        .try_get::<_, String>("metadata")
        .ok()
        .and_then(|m| serde_json::from_str(&m).ok())
        .unwrap_or_default();
    let embedding = if !with_embedding {
        Vec::new()
    } else {
        match row.try_get::<_, Vec<f32>>("embedding") {
            Ok(embedding) => embedding,
            Err(array_err) => {
                let embedding_text: String = row.try_get("embedding").map_err(|text_err| {
                    legal_rag_common::Error::BadRequest(format!(
                        "serenedb embedding decode failed: array decode: {array_err}; \
                         text decode: {text_err}"
                    ))
                })?;
                parse_vector_literal(&embedding_text).map_err(|e| {
                    legal_rag_common::Error::BadRequest(format!(
                        "serenedb embedding decode failed: {e}"
                    ))
                })?
            }
        }
    };
    Ok(ChunkRecord {
        id: row.try_get("chunk_id").map_err(|e| {
            legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
        })?,
        doc_id: row.try_get("doc_id").map_err(|e| {
            legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
        })?,
        ordinal: row.try_get::<_, i64>("ordinal").map(|o| o as usize).unwrap_or(0),
        text: row.try_get("text").map_err(|e| {
            legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
        })?,
        embedding,
        metadata,
    })
}

/// Redact credentials from a URL for logging.
fn mask_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => match rest.split_once('@') {
            Some((_, host)) => format!("{scheme}://***@{host}"),
            None => url.to_string(),
        },
        None => url.to_string(),
    }
}


/// One transactional replace batch: BEGIN; DELETE conflicting ids;
/// INSERT replacements; COMMIT. Pure, unit-testable.
fn upsert_batch_sql(table: &str, batch: &[ChunkRecord]) -> String {
    let ids: Vec<String> = batch.iter().map(|r| format!("'{}'", esc(&r.id))).collect();
    let rows: Vec<String> = batch
        .iter()
        .map(|r| {
            let meta = serde_json::to_string(&r.metadata).unwrap_or_default();
            format!(
                "('{}','{}',{},'{}','{}','{}')",
                esc(&r.id),
                esc(&r.doc_id),
                r.ordinal,
                esc(&r.text),
                esc(&meta),
                vector_literal(&r.embedding),
            )
        })
        .collect();
    format!(
        "BEGIN; DELETE FROM {table} WHERE chunk_id IN ({}); \
         INSERT INTO {table} (chunk_id, doc_id, ordinal, text, metadata, embedding) VALUES {}; COMMIT;",
        ids.join(","),
        rows.join(",")
    )
}

#[async_trait]
impl VectorStore for SereneDbVectorStore {
    async fn upsert(&self, records: Vec<ChunkRecord>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }

        // Validate the complete input BEFORE issuing any DELETE. Records
        // whose embeddings cannot fit this store's FLOAT[dims] column are
        // skipped and logged; they are excluded from every delete batch,
        // so an existing row with a skipped id remains untouched.
        let plan = plan_upsert(records, self.dims);
        if !plan.skipped.is_empty() {
            let skipped_ids: Vec<&str> = plan.skipped.iter().map(|s| s.id.as_str()).collect();
            warn!(
                table = %self.table,
                expected_dims = self.dims,
                skipped_count = plan.skipped.len(),
                skipped_ids = ?skipped_ids,
                skipped = ?plan.skipped,
                "SERENEDB UPSERT SKIPPED records with invalid embeddings; \
                 existing rows for skipped ids were left untouched"
            );
        }

        // Transactional replace per batch (audit finding 13):
        // DELETE+INSERT in ONE batch_execute wrapped in
        // BEGIN/COMMIT — a failed insert can no longer leave the
        // batch deleted. On error, best-effort ROLLBACK so the
        // shared connection is not left in an aborted transaction.
        for batch in &plan.batches {
            let sql = upsert_batch_sql(&self.table, batch);
            if let Err(e) = self.batch_execute(&sql).await {
                let _ = self.batch_execute("ROLLBACK").await;
                return Err(legal_rag_common::Error::BadRequest(format!(
                    "serenedb upsert batch failed (rolled back): {e}"
                )));
            }
        }
        if !plan.batches.is_empty() {
            self.version.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }

    fn version(&self) -> u64 {
        self.version.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn search(&self, query: &[f32], top_k: usize) -> Result<Vec<ScoredChunk>> {
        // The embedding is consumed in-database to compute distance; hit
        // records intentionally do not carry a copy back to callers.
        // Primary path queries the IVF index relation; if that
        // relation is unavailable (index creation is best-effort),
        // fall back to the exact table scan rather than failing
        // retrieval outright.
        let rows = match self.query(&search_sql(&self.table, query, top_k)).await {
            Ok(rows) => rows,
            Err(e) => {
                warn!(error = %e, "serenedb index search failed; exact-scan fallback");
                self.query(&search_sql_table(&self.table, query, top_k))
                    .await
                    .map_err(|e| {
                        legal_rag_common::Error::BadRequest(format!(
                            "serenedb search failed: {e}"
                        ))
                    })?
            }
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let distance: f64 = row.try_get("distance").map_err(|e| {
                legal_rag_common::Error::BadRequest(format!("serenedb row decode failed: {e}"))
            })?;
            // Cosine distance in [0,2] → similarity score in (0,1], monotonic.
            let score = (1.0 / (1.0 + distance.max(0.0))) as f32;
            let metadata: HashMap<String, String> = row
                .try_get::<_, String>("metadata")
                .ok()
                .and_then(|m| serde_json::from_str(&m).ok())
                .unwrap_or_default();
            out.push(ScoredChunk {
                score,
                record: ChunkRecord {
                    id: row.try_get("chunk_id").map_err(|e| {
                        legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                    })?,
                    doc_id: row.try_get("doc_id").map_err(|e| {
                        legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                    })?,
                    ordinal: row
                        .try_get::<_, i64>("ordinal")
                        .map(|o| o as usize)
                        .unwrap_or(0),
                    text: row.try_get("text").map_err(|e| {
                        legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                    })?,
                    embedding: Vec::new(),
                    metadata,
                },
            });
        }
        Ok(out)
    }

    async fn get_by_ids(&self, ids: &[String]) -> Result<Vec<ChunkRecord>> {
        // Text/metadata projection: callers fetch records already chosen
        // by vector or keyword retrieval and do not consume embeddings.
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let list: Vec<String> = ids.iter().map(|id| format!("'{}'", esc(id))).collect();
        let sql = format!(
            "SELECT chunk_id, doc_id, ordinal, text, metadata FROM {} WHERE chunk_id IN ({})",
            self.table,
            list.join(",")
        );
        let rows = self.query(&sql).await.map_err(|e| {
            legal_rag_common::Error::BadRequest(format!("serenedb get_by_ids failed: {e}"))
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let metadata: HashMap<String, String> = row
                .try_get::<_, String>("metadata")
                .ok()
                .and_then(|m| serde_json::from_str(&m).ok())
                .unwrap_or_default();
            out.push(ChunkRecord {
                id: row.try_get("chunk_id").map_err(|e| {
                    legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                })?,
                doc_id: row.try_get("doc_id").map_err(|e| {
                    legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                })?,
                ordinal: row.try_get::<_, i64>("ordinal").map(|o| o as usize).unwrap_or(0),
                text: row.try_get("text").map_err(|e| {
                    legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                })?,
                embedding: Vec::new(),
                metadata,
            });
        }
        Ok(out)
    }

    async fn chunk_counts_by_doc(
        &self,
    ) -> Result<std::collections::HashMap<String, usize>> {
        let sql = format!(
            "SELECT doc_id, COUNT(*) AS n FROM {} GROUP BY doc_id",
            self.table
        );
        let rows = self.query(&sql).await.map_err(|e| {
            legal_rag_common::Error::BadRequest(format!("serenedb chunk counts failed: {e}"))
        })?;
        let mut counts = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let doc_id: String = row.try_get("doc_id").map_err(|e| {
                legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
            })?;
            let n: i64 = row.try_get("n").map_err(|e| {
                legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
            })?;
            counts.insert(doc_id, n.max(0) as usize);
        }
        Ok(counts)
    }

    async fn len(&self) -> usize {
        let sql = format!("SELECT COUNT(*) AS n FROM {}", self.table);
        match self.query(&sql).await {
            Ok(rows) => rows
                .first()
                .and_then(|row| row.try_get::<_, i64>("n").ok())
                .map(|n| n.max(0) as usize)
                .unwrap_or(0),
            Err(e) => {
                // 0 here means "unknown", not "empty" — /health's
                // hollow check is the degraded signal (finding 13).
                warn!(error = %e, "serenedb len failed; reporting 0");
                0
            }
        }
    }

    async fn remove_doc(&self, doc_id: &str) -> Result<usize> {
        let sql = format!("DELETE FROM {} WHERE doc_id = '{}'", self.table, esc(doc_id));
        let n = self.execute(&sql).await.map_err(|e| {
            legal_rag_common::Error::BadRequest(format!("serenedb delete failed: {e}"))
        })?;
        if n > 0 {
            self.version.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(n as usize)
    }

    async fn chunks_of_doc(&self, doc_id: &str) -> Result<Vec<ChunkRecord>> {
        // Text-only projection by design: callers use this for document
        // text and chunk-id presence, never for persistence.
        let sql = format!(
            "SELECT chunk_id, doc_id, ordinal, text, metadata FROM {} WHERE doc_id = '{}' ORDER BY ordinal ASC",
            self.table,
            esc(doc_id)
        );
        let rows = self.query(&sql).await.map_err(|e| {
            legal_rag_common::Error::BadRequest(format!("serenedb chunks_of_doc failed: {e}"))
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let metadata: HashMap<String, String> = row
                .try_get::<_, String>("metadata")
                .ok()
                .and_then(|m| serde_json::from_str(&m).ok())
                .unwrap_or_default();
            out.push(ChunkRecord {
                id: row.try_get("chunk_id").map_err(|e| {
                    legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                })?,
                doc_id: row.try_get("doc_id").map_err(|e| {
                    legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                })?,
                ordinal: row.try_get::<_, i64>("ordinal").map(|o| o as usize).unwrap_or(0),
                text: row.try_get("text").map_err(|e| {
                    legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
                })?,
                embedding: Vec::new(),
                metadata,
            });
        }
        Ok(out)
    }

    async fn chunk_ids(&self) -> Result<Vec<String>> {
        let sql = format!("SELECT chunk_id FROM {}", self.table);
        let rows = self.query(&sql).await.map_err(|e| {
            legal_rag_common::Error::BadRequest(format!("serenedb chunk_ids failed: {e}"))
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(row.try_get("chunk_id").map_err(|e| {
                legal_rag_common::Error::BadRequest(format!("row decode: {e}"))
            })?);
        }
        Ok(out)
    }

    async fn all_chunks(&self) -> Result<Vec<ChunkRecord>> {
        // Full backup projection, unlike the text-only projections above:
        // the server snapshot saver dumps through all_chunks, so every
        // record must carry its embedding or a later restore cannot write
        // it back to the FLOAT[dims] column.
        self.chunks_paged(true).await
    }

    async fn all_chunks_text(&self) -> Result<Vec<ChunkRecord>> {
        self.chunks_paged(false).await
    }

    async fn chunks_text_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ChunkRecord>> {
        let sql = page_sql(
            &self.table,
            "chunk_id, doc_id, ordinal, text, metadata",
            after,
            limit,
        );
        let rows = self.query(&sql).await.map_err(|e| {
            legal_rag_common::Error::BadRequest(format!(
                "serenedb chunks_text_page failed after {:?}: {e}",
                after.unwrap_or("<start>")
            ))
        })?;
        rows.iter().map(|row| decode_chunk_row(row, false)).collect()
    }

    async fn search_text_contains(
        &self,
        needles: &[String],
        limit: usize,
    ) -> Result<Vec<ChunkRecord>> {
        if needles.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let rows = self
            .query(&text_search_sql(&self.table, needles, limit))
            .await
            .map_err(|e| {
                legal_rag_common::Error::BadRequest(format!(
                    "serenedb text search failed: {e}"
                ))
            })?;
        rows.iter().map(|row| decode_chunk_row(row, false)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_strips_nul_and_controls_but_keeps_whitespace() {
        assert_eq!(esc("a\0b\u{1}c\td\ne\rf'g"), "abc\td\ne\rf''g");
    }

    #[test]
    fn ddl_matches_documented_syntax() {
        let ddl = create_table_sql("legal_chunks", 1536);
        assert!(ddl.contains("embedding FLOAT[1536]"));
        assert!(ddl.contains("chunk_id TEXT PRIMARY KEY"));
        let idx = create_index_sql("legal_chunks");
        assert!(idx.contains("USING inverted"));
        assert!(idx.contains("ivf (metric = 'cosine')"));
    }

    #[test]
    fn vector_literal_format() {
        assert_eq!(vector_literal(&[0.5, -1.25]), "[0.5,-1.25]");
    }

    #[test]
    fn page_sql_keysets_on_chunk_id() {
        let first = page_sql("legal_chunks", "chunk_id", None, 2000);
        assert!(first.contains("ORDER BY chunk_id ASC LIMIT 2000"));
        assert!(!first.contains("WHERE"));
        assert!(!first.contains("OFFSET"));
        let next = page_sql("legal_chunks", "chunk_id", Some("doc-1#0"), 2000);
        assert!(next.contains("WHERE chunk_id > 'doc-1#0'"));
        assert!(next.contains("ORDER BY chunk_id ASC LIMIT 2000"));
        assert!(!next.contains("OFFSET"));
    }

    #[test]
    fn text_search_sql_bounded_literal_needles() {
        let sql = text_search_sql(
            "legal_chunks",
            &["Civil Appeal No. 1926 of 2010".into(), "INSC 1407%_".into()],
            50,
        );
        assert!(sql.contains("ordinal <= 5"), "{sql}");
        assert!(sql.contains("text LIKE '%Civil Appeal No. 1926 of 2010%'"), "{sql}");
        assert!(sql.contains("text LIKE '%INSC 1407%'"), "wildcards stripped: {sql}");
        assert!(sql.ends_with("LIMIT 50"), "{sql}");
    }

    #[test]
    fn search_sql_orders_by_distance_expression() {
        let sql = search_sql("legal_chunks", &[0.5, -1.25], 200);
        assert!(sql.contains("FROM legal_chunks_vec_idx"));
        assert!(sql.contains("ORDER BY embedding <=> '[0.5,-1.25]' ASC"));
        assert!(!sql.contains("ORDER BY distance"));
        assert!(sql.ends_with("LIMIT 200"));
        let fb = search_sql_table("legal_chunks", &[0.5, -1.25], 200);
        assert!(fb.contains("FROM legal_chunks ORDER BY"));
        assert!(!fb.contains("_vec_idx"));
    }

    #[test]
    fn sql_escaping() {
        assert_eq!(esc("o'clock"), "o''clock");
    }

    fn plan_record(id: &str, embedding: Vec<f32>) -> ChunkRecord {
        ChunkRecord {
            id: id.into(),
            doc_id: "doc-plan".into(),
            ordinal: 0,
            text: id.into(),
            embedding,
            metadata: HashMap::new(),
        }
    }

    #[test]
    fn parse_vector_literal_reads_serenedb_text_form() {
        assert_eq!(
            parse_vector_literal("[0.5, -1.25, 1e-3]").unwrap(),
            vec![0.5, -1.25, 0.001]
        );
        assert_eq!(parse_vector_literal("[]").unwrap(), Vec::<f32>::new());
        assert!(parse_vector_literal("0.5,1.0").is_err());
        assert!(parse_vector_literal("[0.5,nope]").is_err());
    }

    #[test]
    fn plan_upsert_partitions_invalid_records_and_never_batches_skipped_ids() {
        let mut records = vec![
            plan_record("existing-but-invalid", Vec::new()),
            plan_record("wrong-dimensions", vec![1.0, 0.0]),
        ];
        records.extend(
            (0..MAX_UPSERT_BATCH + 5)
                .map(|i| plan_record(&format!("valid-{i}"), vec![0.0, 1.0, 0.0])),
        );
        records.push(plan_record("late-invalid", vec![1.0]));

        let plan = plan_upsert(records, 3);
        let batch_sizes: Vec<usize> = plan.batches.iter().map(|batch| batch.len()).collect();
        assert_eq!(batch_sizes, vec![MAX_UPSERT_BATCH, 5]);

        let batched_ids: Vec<&str> = plan
            .batches
            .iter()
            .flat_map(|batch| batch.iter().map(|record| record.id.as_str()))
            .collect();
        assert_eq!(batched_ids.len(), MAX_UPSERT_BATCH + 5);
        assert!(batched_ids.contains(&"valid-0"));
        assert!(batched_ids.contains(&format!("valid-{}", MAX_UPSERT_BATCH + 4).as_str()));
        for skipped in &plan.skipped {
            assert!(
                !batched_ids.contains(&skipped.id.as_str()),
                "skipped id {} must never enter a delete/insert batch",
                skipped.id
            );
        }
        assert_eq!(
            plan.skipped,
            vec![
                SkippedUpsertRecord {
                    id: "existing-but-invalid".into(),
                    embedding_len: 0,
                    expected_dims: 3,
                    reason: "embedding has 0 dimension(s); expected 3".into(),
                },
                SkippedUpsertRecord {
                    id: "wrong-dimensions".into(),
                    embedding_len: 2,
                    expected_dims: 3,
                    reason: "embedding has 2 dimension(s); expected 3".into(),
                },
                SkippedUpsertRecord {
                    id: "late-invalid".into(),
                    embedding_len: 1,
                    expected_dims: 3,
                    reason: "embedding has 1 dimension(s); expected 3".into(),
                },
            ]
        );
    }

    #[test]
    fn plan_upsert_batches_valid_records_at_max_batch() {
        let records = (0..MAX_UPSERT_BATCH + 1)
            .map(|i| plan_record(&format!("valid-{i}"), vec![1.0, 0.0]))
            .collect();
        let plan = plan_upsert(records, 2);
        let batch_sizes: Vec<usize> = plan.batches.iter().map(|batch| batch.len()).collect();
        assert_eq!(batch_sizes, vec![MAX_UPSERT_BATCH, 1]);
        assert!(plan.skipped.is_empty());

        let only_invalid = plan_upsert(vec![plan_record("empty", Vec::new())], 2);
        assert!(only_invalid.batches.is_empty());
        assert_eq!(only_invalid.skipped.len(), 1);
    }

    fn live_record(
        id: &str,
        doc_id: &str,
        text: &str,
        embedding: Vec<f32>,
    ) -> ChunkRecord {
        ChunkRecord {
            id: id.into(),
            doc_id: doc_id.into(),
            ordinal: 0,
            text: text.into(),
            embedding,
            metadata: HashMap::new(),
        }
    }

    async fn exercise_live_upsert_safety(
        store: &SereneDbVectorStore,
    ) -> std::result::Result<(), String> {
        store
            .upsert(vec![
                live_record(
                    "existing-invalid-target",
                    "seed-doc",
                    "original row must survive",
                    vec![1.0, 0.0, 0.0, 0.0],
                ),
                live_record(
                    "existing-keep",
                    "seed-doc",
                    "unrelated seeded row",
                    vec![0.0, 1.0, 0.0, 0.0],
                ),
            ])
            .await
            .map_err(|e| format!("seed upsert failed: {e}"))?;

        let mut second = vec![
            live_record(
                "existing-invalid-target",
                "replacement-doc",
                "this replacement must not land",
                Vec::new(),
            ),
            live_record(
                "invalid-wrong-dimensions",
                "invalid-doc",
                "this record must not land",
                vec![1.0, 0.0],
            ),
        ];
        second.extend((0..26).map(|i| {
            live_record(
                &format!("new-valid-{i}"),
                "new-doc",
                "new valid row",
                vec![0.0, 0.0, 1.0, 0.0],
            )
        }));
        store
            .upsert(second)
            .await
            .map_err(|e| format!("mixed upsert failed: {e}"))?;

        let all = store
            .all_chunks()
            .await
            .map_err(|e| format!("all_chunks failed: {e}"))?;
        let by_id: HashMap<String, ChunkRecord> =
            all.into_iter().map(|record| (record.id.clone(), record)).collect();
        if by_id.len() != 28 {
            return Err(format!("expected 28 rows after safe upsert, got {}", by_id.len()));
        }
        let existing = by_id
            .get("existing-invalid-target")
            .ok_or("seeded row targeted by an invalid record disappeared")?;
        if existing.text != "original row must survive"
            || existing.embedding != vec![1.0, 0.0, 0.0, 0.0]
        {
            return Err(format!(
                "seeded row targeted by an invalid record changed: {existing:?}"
            ));
        }
        if !by_id.contains_key("existing-keep") {
            return Err("unrelated seeded row disappeared".into());
        }
        if by_id.contains_key("invalid-wrong-dimensions") {
            return Err("wrong-dimension record was inserted".into());
        }
        for i in 0..26 {
            let id = format!("new-valid-{i}");
            let record = by_id
                .get(&id)
                .ok_or_else(|| format!("valid new row {id} did not land"))?;
            if record.embedding != vec![0.0, 0.0, 1.0, 0.0] {
                return Err(format!(
                    "all_chunks returned the wrong embedding for {id}: {:?}",
                    record.embedding
                ));
            }
        }
        Ok(())
    }

    /// Live upsert-safety test — runs only when SERENEDB_URL is set.
    /// Uses a unique scratch table and drops it after the assertions.
    #[tokio::test]
    async fn live_serenedb_upsert_skips_invalid_without_deleting_existing_rows() {
        let Some(url) = std::env::var("SERENEDB_URL").ok() else {
            eprintln!("skipping: SERENEDB_URL not set");
            return;
        };
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let table = format!("legal_chunks_p21_{}_{}", std::process::id(), suffix);
        let store = SereneDbVectorStore::connect(&url, &table, 4).await.unwrap();

        let outcome = exercise_live_upsert_safety(&store).await;
        let cleanup = store
            .client
            .read()
            .await
            .batch_execute(&format!("DROP TABLE IF EXISTS {table}"))
            .await;
        assert!(cleanup.is_ok(), "scratch table cleanup failed: {:?}", cleanup.err());
        assert!(outcome.is_ok(), "live upsert safety check failed: {:?}", outcome.err());
    }

    /// Live integration test — runs only when SERENEDB_URL is set.
    #[tokio::test]
    async fn live_serenedb_roundtrip() {
        let Some(url) = std::env::var("SERENEDB_URL").ok() else {
            eprintln!("skipping: SERENEDB_URL not set");
            return;
        };
        let store = SereneDbVectorStore::connect(&url, "legal_chunks_test", 4).await.unwrap();
        let rec = ChunkRecord {
            id: "test-chunk-1".into(),
            doc_id: "test-doc".into(),
            ordinal: 0,
            text: "hello world".into(),
            embedding: vec![1.0, 0.0, 0.0, 0.0],
            metadata: HashMap::new(),
        };
        store.upsert(vec![rec]).await.unwrap();
        let hits = store.search(&[1.0, 0.0, 0.0, 0.0], 5).await.unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].record.id, "test-chunk-1");
        assert!(store.len().await >= 1);
        let got = store.get_by_ids(&["test-chunk-1".to_string()]).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(store.remove_doc("test-doc").await.unwrap(), 1);
        assert_eq!(store.len().await, 0);
    }

    #[test]
    fn upsert_batch_is_one_transaction() {
        let rec = ChunkRecord {
            id: "c1".into(),
            doc_id: "d1".into(),
            ordinal: 0,
            text: "hello".into(),
            embedding: vec![0.1, 0.2],
            metadata: Default::default(),
        };
        let sql = upsert_batch_sql("legal_chunks", &[rec]);
        assert!(sql.starts_with("BEGIN; DELETE FROM legal_chunks"), "{sql}");
        assert!(sql.contains("INSERT INTO legal_chunks"), "{sql}");
        assert!(sql.trim_end().ends_with("COMMIT;"), "{sql}");
        assert!(sql.find("DELETE").unwrap() < sql.find("INSERT").unwrap());
    }
}
