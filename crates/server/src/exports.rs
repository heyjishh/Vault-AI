//! Document exports handed over by the agent (Piece 94).
//!
//! When the Agent Chat's `export_document` tool runs, the server
//! records the hand-over here: which document, which format, for
//! which owner. An export is a *record*, not a stored file — NO
//! bytes are kept. The download endpoint re-renders the file at
//! click time (pdf / docx / rtf from the document's CURRENT text
//! through the Piece 85 converters, or the retained original), so
//! an export can never serve a stale copy and the store stays
//! tiny.
//!
//! Persisted to `exports.json` in the data directory, mirroring
//! the edits/runs stores (one JSON document, atomic tmp+rename).

use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Records kept (newest survive).
pub const EXPORTS_CAP: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRecord {
    pub id: String,
    pub owner_email: String,
    /// The exported document (shared vault only — the agent never
    /// exports Confidential Vault documents).
    pub doc_id: String,
    pub doc_title: String,
    /// pdf | docx | rtf | original
    pub format: String,
    /// The download's file name, fixed at creation time (slugged
    /// title + extension; the original's own name for originals).
    pub filename: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ExportData {
    exports: Vec<ExportRecord>,
}

pub struct ExportStore {
    data: RwLock<ExportData>,
    path: PathBuf,
}

impl ExportStore {
    pub fn load(path: PathBuf) -> Self {
        let data: ExportData = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            data: RwLock::new(data),
            path,
        }
    }

    fn save(&self) {
        if let Ok(data) = self.data.read() {
            if let Ok(bytes) = serde_json::to_vec(&*data) {
                let tmp = self.path.with_extension("json.tmp");
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(tmp, &self.path);
                }
            }
        }
    }

    /// Record a new export; returns the stored record.
    pub fn record(
        &self,
        owner_email: &str,
        doc_id: &str,
        doc_title: &str,
        format: &str,
        filename: &str,
    ) -> ExportRecord {
        let record = ExportRecord {
            id: legal_rag_common::new_id(),
            owner_email: owner_email.to_string(),
            doc_id: doc_id.to_string(),
            doc_title: doc_title.to_string(),
            format: format.to_string(),
            filename: filename.to_string(),
            created_at: Utc::now(),
        };
        {
            let mut data = self.data.write().unwrap();
            data.exports.push(record.clone());
            if data.exports.len() > EXPORTS_CAP {
                let excess = data.exports.len() - EXPORTS_CAP;
                data.exports.drain(0..excess);
            }
        }
        self.save();
        record
    }

    /// One export, owner-scoped: another owner's id reads as absent.
    pub fn get(&self, owner_email: &str, id: &str) -> Option<ExportRecord> {
        let data = self.data.read().unwrap();
        data.exports
            .iter()
            .find(|e| e.id == id && e.owner_email == owner_email)
            .cloned()
    }

    /// The owner's exports, newest first — the chat resolves a
    /// message's export ids against this list, exactly like it
    /// resolves edit ids against the edit store's list.
    pub fn list_for(&self, owner_email: &str) -> Vec<ExportRecord> {
        let data = self.data.read().unwrap();
        data.exports
            .iter()
            .filter(|e| e.owner_email == owner_email)
            .rev()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> ExportStore {
        ExportStore::load(std::env::temp_dir().join(format!(
            "legal-rag-exports-test-{}.json",
            legal_rag_common::new_id()
        )))
    }

    #[test]
    fn records_are_owner_scoped_and_newest_first() {
        let s = store();
        let a = s.record("a@x.test", "doc-1", "Tenancy note", "pdf", "Tenancy-note.pdf");
        s.record("b@x.test", "doc-2", "Other doc", "rtf", "Other-doc.rtf");
        let c = s.record("a@x.test", "doc-3", "Third doc", "docx", "Third-doc.docx");
        // Owner scoping: a's id is invisible to b and vice versa.
        assert_eq!(s.get("a@x.test", &a.id).unwrap().doc_id, "doc-1");
        assert!(s.get("b@x.test", &a.id).is_none());
        assert!(s.get("a@x.test", "no-such-id").is_none());
        let mine = s.list_for("a@x.test");
        assert_eq!(mine.len(), 2);
        assert_eq!(mine[0].id, c.id, "newest first");
        assert_eq!(mine[1].id, a.id);
        assert_eq!(s.list_for("b@x.test").len(), 1);
    }

    #[test]
    fn records_round_trip_through_disk() {
        let path = std::env::temp_dir().join(format!(
            "legal-rag-exports-test-{}.json",
            legal_rag_common::new_id()
        ));
        let s = ExportStore::load(path.clone());
        let rec = s.record("a@x.test", "doc-1", "Tenancy note", "original", "note.rtf");
        let reloaded = ExportStore::load(path);
        let got = reloaded.get("a@x.test", &rec.id).expect("record persisted");
        assert_eq!(got.doc_title, "Tenancy note");
        assert_eq!(got.format, "original");
        assert_eq!(got.filename, "note.rtf");
    }
}
