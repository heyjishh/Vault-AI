//! Chunk-manifest events: the done-docs resume record for
//! full-corpus chunking.
//!
//! The ingest pipeline emits one event per text chunk as it moves
//! through `pending -> processing -> done/failed`. The server
//! installs a hook ([`RagAnything::set_manifest_hook`]) that records
//! these rows in Postgres (`chunk_manifest`); with no hook installed
//! nothing happens and chunking is unaffected.
//!
//! The hook contract is strict: it MUST NOT fail, block, or panic.
//! The server's hook only enqueues a fire-and-forget write on the
//! system-DB writer (dropped + counted when the writer is gone or
//! the channel is full), and the pipeline additionally guards every
//! call with [`std::panic::catch_unwind`]. A missing table, a failed
//! write, or a panicking hook can never fail a chunk — the manifest
//! is observability and a resume record, never a gate.

use std::sync::Arc;

/// One chunk's lifecycle event in the ingest pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestEvent {
    /// The chunker produced this chunk; work has not started.
    Pending { doc_id: String, chunk_index: i32 },
    /// Embedding/indexing of this chunk is underway.
    Processing { doc_id: String, chunk_index: i32 },
    /// The chunk was upserted to the vector store.
    Done { doc_id: String, chunk_index: i32 },
    /// The chunk could not be indexed (embedding/upsert failed).
    Failed { doc_id: String, chunk_index: i32, error: String },
    /// The document was deleted; its manifest rows must be removed
    /// so no orphan resume records survive the cascading delete.
    Deleted { doc_id: String },
}

impl ManifestEvent {
    pub fn doc_id(&self) -> &str {
        match self {
            ManifestEvent::Pending { doc_id, .. }
            | ManifestEvent::Processing { doc_id, .. }
            | ManifestEvent::Done { doc_id, .. }
            | ManifestEvent::Failed { doc_id, .. }
            | ManifestEvent::Deleted { doc_id } => doc_id,
        }
    }

    pub fn chunk_index(&self) -> i32 {
        match self {
            ManifestEvent::Pending { chunk_index, .. }
            | ManifestEvent::Processing { chunk_index, .. }
            | ManifestEvent::Done { chunk_index, .. }
            | ManifestEvent::Failed { chunk_index, .. } => *chunk_index,
            ManifestEvent::Deleted { .. } => -1,
        }
    }

    /// The status string stored in `chunk_manifest.status`.
    pub fn status(&self) -> &'static str {
        match self {
            ManifestEvent::Pending { .. } => "pending",
            ManifestEvent::Processing { .. } => "processing",
            ManifestEvent::Done { .. } => "done",
            ManifestEvent::Failed { .. } => "failed",
            ManifestEvent::Deleted { .. } => "deleted",
        }
    }
}

/// The manifest hook: called once per event, from the ingest path.
/// Must be infallible and non-blocking (enqueue only).
pub type ManifestHook = Arc<dyn Fn(ManifestEvent) + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_strings_match_the_schema_check() {
        assert_eq!(
            ManifestEvent::Pending { doc_id: "d".into(), chunk_index: 0 }.status(),
            "pending"
        );
        assert_eq!(
            ManifestEvent::Processing { doc_id: "d".into(), chunk_index: 0 }.status(),
            "processing"
        );
        assert_eq!(
            ManifestEvent::Done { doc_id: "d".into(), chunk_index: 0 }.status(),
            "done"
        );
        assert_eq!(
            ManifestEvent::Failed { doc_id: "d".into(), chunk_index: 0, error: "e".into() }
                .status(),
            "failed"
        );
        let deleted = ManifestEvent::Deleted { doc_id: "d".into() };
        assert_eq!(deleted.status(), "deleted");
        assert_eq!(deleted.doc_id(), "d");
        assert_eq!(deleted.chunk_index(), -1);
    }
}
