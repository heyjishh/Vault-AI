//! Matters: the workspace unit of Juris Vault AI. Every document, question,
//! interaction and draft can belong to a matter, and the matter accumulates
//! a living memory — its documents, the entities they mention, and the full
//! activity history scoped to it. Persisted to `matters.json` in the data
//! directory, mirroring the activity/billing stores.

use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Matter {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub client: String,
    /// Matter type: Litigation, Corporate, Tax, Advisory… (free text).
    #[serde(default)]
    pub kind: String,
    /// Active | On hold | Closed
    #[serde(default = "default_status")]
    pub status: String,
    /// Free-form matter notes — part of the living memory.
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub document_ids: Vec<String>,
    #[serde(default)]
    pub is_default: bool,
    /// Owning Space (multi-tenant container). `None` = legacy brief with
    /// no space boundary — visible to every authenticated user.
    #[serde(default)]
    pub space_id: Option<String>,
    /// Case fields (case management Phase 1). All nullable: non-case
    /// workspaces and pre-change JSON/rows load with `None`.
    #[serde(default)]
    pub case_number: Option<String>,
    #[serde(default)]
    pub cnr: Option<String>,
    #[serde(default)]
    pub court: Option<String>,
    #[serde(default)]
    pub bench: Option<String>,
    #[serde(default)]
    pub case_type: Option<String>,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub filing_date: Option<DateTime<Utc>>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub responsible_user_id: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Matter {
    /// Any case field set (blank strings do not count). A matter
    /// with case data must stay in its Space: unfiling it would
    /// expose that data under the legacy visible-to-everyone rule.
    pub fn has_case_fields(&self) -> bool {
        let set = |v: &Option<String>| v.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());
        set(&self.case_number)
            || set(&self.cnr)
            || set(&self.court)
            || set(&self.bench)
            || set(&self.case_type)
            || set(&self.stage)
            || self.filing_date.is_some()
            || set(&self.client_id)
            || set(&self.responsible_user_id)
    }
}

/// Partial case-field update: outer `None` = unchanged, inner
/// `None` = clear. Routes gate this behind case write access.
#[derive(Debug, Default)]
pub struct CaseFieldUpdate {
    pub case_number: Option<Option<String>>,
    pub cnr: Option<Option<String>>,
    pub court: Option<Option<String>>,
    pub bench: Option<Option<String>>,
    pub case_type: Option<Option<String>>,
    pub stage: Option<Option<String>>,
    pub filing_date: Option<Option<DateTime<Utc>>>,
    pub client_id: Option<Option<String>>,
    pub responsible_user_id: Option<Option<String>>,
}

impl CaseFieldUpdate {
    pub fn is_empty(&self) -> bool {
        self.case_number.is_none()
            && self.cnr.is_none()
            && self.court.is_none()
            && self.bench.is_none()
            && self.case_type.is_none()
            && self.stage.is_none()
            && self.filing_date.is_none()
            && self.client_id.is_none()
            && self.responsible_user_id.is_none()
    }
}

fn default_status() -> String {
    "Active".to_string()
}

pub struct MatterStore {
    matters: RwLock<Vec<Matter>>,
    path: PathBuf,
    /// Postgres writer (RDS). Attached by main.rs; when present,
    /// `save()` replaces the whole table in Postgres instead of
    /// writing the JSON file (the store is tiny — a handful of rows).
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

impl MatterStore {
    pub fn load(path: PathBuf) -> Self {
        let matters: Vec<Matter> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            matters: RwLock::new(matters),
            path,
            db: std::sync::OnceLock::new(),
        }
    }

    /// Empty store (no file backing); used with [`Self::restore`]
    /// when the state comes from Postgres.
    pub fn new() -> Self {
        Self {
            matters: RwLock::new(Vec::new()),
            path: PathBuf::new(),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Replace the in-memory state with rows loaded from Postgres.
    pub fn restore(&self, matters: Vec<Matter>) {
        *self.matters.write().unwrap() = matters;
    }

    /// Attach the Postgres writer; after this, `save()` writes
    /// through to Postgres and stops touching the JSON file.
    pub fn attach_db(&self, handle: crate::db::DbWriterHandle) {
        let _ = self.db.set(handle);
    }

    /// Whole-table replace (one transaction): DELETE + INSERTs.
    fn persist_all(&self) -> crate::db::DbWrite {
        let mut writes = vec![crate::db::DbWrite::sql("DELETE FROM matters", vec![])];
        writes.extend(
            self.matters
                .read()
                .unwrap()
                .iter()
                .map(crate::db_sql::upsert_matter),
        );
        crate::db::DbWrite::Batch(writes)
    }

    fn save(&self) {
        if let Some(h) = self.db.get() {
            h.enqueue(self.persist_all());
            return;
        }
        if self.path.as_os_str().is_empty() {
            return;
        }
        if let Ok(matters) = self.matters.read() {
            if let Ok(bytes) = serde_json::to_vec(&*matters) {
                let tmp = self.path.with_extension("json.tmp");
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(tmp, &self.path);
                }
            }
        }
    }

    pub fn list(&self) -> Vec<Matter> {
        let mut out = self.matters.read().unwrap().clone();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        out
    }

    pub fn get(&self, id: &str) -> Option<Matter> {
        self.matters
            .read()
            .unwrap()
            .iter()
            .find(|m| m.id == id)
            .cloned()
    }

    pub fn default_id(&self) -> Option<String> {
        self.matters
            .read()
            .unwrap()
            .iter()
            .find(|m| m.is_default)
            .map(|m| m.id.clone())
    }

    pub fn create(
        &self,
        title: &str,
        client: &str,
        kind: &str,
        notes: &str,
        created_by: &str,
        space_id: Option<String>,
    ) -> Matter {
        let now = Utc::now();
        let matter = Matter {
            id: legal_rag_common::new_id(),
            title: title.to_string(),
            client: client.to_string(),
            kind: kind.to_string(),
            status: "Active".to_string(),
            notes: notes.to_string(),
            document_ids: Vec::new(),
            is_default: false,
            space_id,
            case_number: None,
            cnr: None,
            court: None,
            bench: None,
            case_type: None,
            stage: None,
            filing_date: None,
            client_id: None,
            responsible_user_id: None,
            created_by: created_by.to_string(),
            created_at: now,
            updated_at: now,
        };
        self.matters.write().unwrap().push(matter.clone());
        self.save();
        matter
    }

    /// Partial update; returns the updated matter. `space` moves the
    /// brief between spaces: outer `None` = unchanged, inner `None` =
    /// move out of any space.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        id: &str,
        title: Option<String>,
        client: Option<String>,
        kind: Option<String>,
        status: Option<String>,
        notes: Option<String>,
        space: Option<Option<String>>,
    ) -> Option<Matter> {
        let mut matters = self.matters.write().unwrap();
        let matter = matters.iter_mut().find(|m| m.id == id)?;
        if let Some(v) = space {
            matter.space_id = v;
        }
        if let Some(v) = title {
            matter.title = v;
        }
        if let Some(v) = client {
            matter.client = v;
        }
        if let Some(v) = kind {
            matter.kind = v;
        }
        if let Some(v) = status {
            matter.status = v;
        }
        if let Some(v) = notes {
            matter.notes = v;
        }
        matter.updated_at = Utc::now();
        let out = matter.clone();
        drop(matters);
        self.save();
        Some(out)
    }

    /// Apply a case-field update; returns the updated matter.
    /// Blank strings clear the field rather than storing blanks.
    pub fn update_case_fields(&self, id: &str, fields: CaseFieldUpdate) -> Option<Matter> {
        fn clean(v: Option<String>) -> Option<String> {
            v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        }
        let mut matters = self.matters.write().unwrap();
        let matter = matters.iter_mut().find(|m| m.id == id)?;
        if let Some(v) = fields.case_number { matter.case_number = clean(v); }
        if let Some(v) = fields.cnr { matter.cnr = clean(v); }
        if let Some(v) = fields.court { matter.court = clean(v); }
        if let Some(v) = fields.bench { matter.bench = clean(v); }
        if let Some(v) = fields.case_type { matter.case_type = clean(v); }
        if let Some(v) = fields.stage { matter.stage = clean(v); }
        if let Some(v) = fields.filing_date { matter.filing_date = v; }
        if let Some(v) = fields.client_id { matter.client_id = clean(v); }
        if let Some(v) = fields.responsible_user_id { matter.responsible_user_id = clean(v); }
        matter.updated_at = Utc::now();
        let out = matter.clone();
        drop(matters);
        self.save();
        Some(out)
    }

    pub fn delete(&self, id: &str) -> bool {
        let mut matters = self.matters.write().unwrap();
        let before = matters.len();
        matters.retain(|m| m.id != id);
        let removed = matters.len() != before;
        drop(matters);
        if removed {
            self.save();
        }
        removed
    }

    pub fn add_document(&self, id: &str, doc_id: &str) -> Option<Matter> {
        let mut matters = self.matters.write().unwrap();
        let matter = matters.iter_mut().find(|m| m.id == id)?;
        if !matter.document_ids.iter().any(|d| d == doc_id) {
            matter.document_ids.push(doc_id.to_string());
        }
        matter.updated_at = Utc::now();
        let out = matter.clone();
        drop(matters);
        self.save();
        Some(out)
    }

    pub fn remove_document(&self, id: &str, doc_id: &str) -> Option<Matter> {
        let mut matters = self.matters.write().unwrap();
        let matter = matters.iter_mut().find(|m| m.id == id)?;
        matter.document_ids.retain(|d| d != doc_id);
        matter.updated_at = Utc::now();
        let out = matter.clone();
        drop(matters);
        self.save();
        Some(out)
    }

    /// Remove a document's filing from EVERY brief holding it;
    /// returns how many filings were removed. (The single-delete
    /// route previously unfiled only from the first matching brief —
    /// a document filed in two briefs kept a dangling filing in the
    /// other.)
    pub fn unfile_document_everywhere(&self, doc_id: &str) -> usize {
        let mut removed = 0usize;
        {
            let mut matters = self.matters.write().unwrap();
            for matter in matters.iter_mut() {
                let before = matter.document_ids.len();
                matter.document_ids.retain(|d| d != doc_id);
                if matter.document_ids.len() != before {
                    matter.updated_at = Utc::now();
                    removed += 1;
                }
            }
        }
        if removed > 0 {
            self.save();
        }
        removed
    }

    /// Which matter (if any) a document belongs to.
    pub fn matter_of_document(&self, doc_id: &str) -> Option<String> {
        self.matters
            .read()
            .unwrap()
            .iter()
            .find(|m| m.document_ids.iter().any(|d| d == doc_id))
            .map(|m| m.id.clone())
    }

    /// Move every brief out of a space (used when the space is deleted):
    /// the briefs survive as legacy, spaceless briefs.
    pub fn clear_space(&self, space_id: &str) {
        let mut matters = self.matters.write().unwrap();
        let mut touched = false;
        for m in matters.iter_mut() {
            if m.space_id.as_deref() == Some(space_id) {
                m.space_id = None;
                m.updated_at = Utc::now();
                touched = true;
            }
        }
        drop(matters);
        if touched {
            self.save();
        }
    }

    /// Every matter that files this document.
    pub fn matters_of_document(&self, doc_id: &str) -> Vec<Matter> {
        self.matters
            .read()
            .unwrap()
            .iter()
            .filter(|m| m.document_ids.iter().any(|d| d == doc_id))
            .cloned()
            .collect()
    }

    /// File every document in `doc_ids` that currently belongs to no
    /// brief into the default brief; returns how many were adopted.
    /// The brief-only vault has no unfiled state: a document that
    /// loses its last filing (its brief was deleted, or it was
    /// detached from its only brief) lands in the default brief
    /// instead of becoming unreachable. Idempotent — documents filed
    /// in ANY brief (including the default) are left exactly where
    /// they are.
    pub fn adopt_unfiled(&self, doc_ids: &[String]) -> usize {
        let Some(default_id) = self.default_id() else {
            return 0;
        };
        let mut adopted = 0;
        for doc_id in doc_ids {
            if self.matter_of_document(doc_id).is_none()
                && self.add_document(&default_id, doc_id).is_some()
            {
                adopted += 1;
            }
        }
        adopted
    }

    /// Boot migration: guarantee a default matter exists and adopt every
    /// already-indexed document that belongs to no matter. Returns the
    /// default matter id.
    pub fn ensure_default(&self, existing_doc_ids: &[String]) -> String {
        let default_id = match self.default_id() {
            Some(id) => id,
            None => {
                let now = Utc::now();
                let matter = Matter {
                    id: legal_rag_common::new_id(),
                    title: "General".to_string(),
                    client: String::new(),
                    kind: "General".to_string(),
                    status: "Active".to_string(),
                    notes: "Default workspace for documents not filed under a specific workspace."
                        .to_string(),
                    document_ids: Vec::new(),
                    is_default: true,
                    space_id: None,
                    case_number: None,
                    cnr: None,
                    court: None,
                    bench: None,
                    case_type: None,
                    stage: None,
                    filing_date: None,
                    client_id: None,
                    responsible_user_id: None,
                    created_by: "system".to_string(),
                    created_at: now,
                    updated_at: now,
                };
                let id = matter.id.clone();
                self.matters.write().unwrap().push(matter);
                id
            }
        };
        let adopted = self.adopt_unfiled(existing_doc_ids);
        if adopted > 0 {
            tracing::info!(
                adopted,
                default_matter = %default_id,
                "boot migration: adopted unfiled documents into the default workspace"
            );
        }
        self.save();
        default_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pre-case-management JSON (no case fields) loads unchanged:
    /// every case field defaults to `None`.
    #[test]
    fn matter_without_case_fields_loads() {
        let old = r#"{
            "id": "m-old",
            "title": "Legacy workspace",
            "client": "Acme",
            "kind": "Litigation",
            "status": "Active",
            "notes": "",
            "document_ids": [],
            "is_default": false,
            "space_id": null,
            "created_by": "user-1",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }"#;
        let m: Matter = serde_json::from_str(old).expect("old JSON loads");
        assert_eq!(m.case_number, None);
        assert_eq!(m.cnr, None);
        assert_eq!(m.court, None);
        assert_eq!(m.bench, None);
        assert_eq!(m.case_type, None);
        assert_eq!(m.stage, None);
        assert_eq!(m.filing_date, None);
        assert_eq!(m.client_id, None);
        assert_eq!(m.responsible_user_id, None);
    }

    #[test]
    fn matter_case_fields_round_trip() {
        let (store, path) = temp_store();
        let mut m = store.create("Case", "", "", "", "user-1", None);
        m.case_number = Some("CS/123/2026".to_string());
        m.cnr = Some("DLHC010012342026".to_string());
        m.court = Some("Delhi High Court".to_string());
        m.bench = Some("Court 5".to_string());
        m.case_type = Some("Civil Suit".to_string());
        m.stage = Some("Arguments".to_string());
        m.filing_date = Some("2026-01-15T00:00:00Z".parse().unwrap());
        m.client_id = Some("client-1".to_string());
        m.responsible_user_id = Some("user-2".to_string());

        let json = serde_json::to_string(&m).unwrap();
        let back: Matter = serde_json::from_str(&json).unwrap();
        assert_eq!(back.case_number.as_deref(), Some("CS/123/2026"));
        assert_eq!(back.cnr.as_deref(), Some("DLHC010012342026"));
        assert_eq!(back.court.as_deref(), Some("Delhi High Court"));
        assert_eq!(back.bench.as_deref(), Some("Court 5"));
        assert_eq!(back.case_type.as_deref(), Some("Civil Suit"));
        assert_eq!(back.stage.as_deref(), Some("Arguments"));
        assert_eq!(back.filing_date, m.filing_date);
        assert_eq!(back.client_id.as_deref(), Some("client-1"));
        assert_eq!(back.responsible_user_id.as_deref(), Some("user-2"));
        let _ = std::fs::remove_file(&path);
    }

    fn temp_store() -> (MatterStore, PathBuf) {
        // Unique file per call: tests in this module run in parallel
        // threads of one process, and a shared backing file lets one
        // test's save wipe another test's matters from disk.
        let path = std::env::temp_dir().join(format!(
            "matters-test-{}-{}.json",
            std::process::id(),
            legal_rag_common::new_id()
        ));
        let _ = std::fs::remove_file(&path);
        (MatterStore::load(path.clone()), path)
    }

    /// Regression for the 2026-10-29 "Brief status change shows 5xx"
    /// report. The live path was verified healthy on :3001 (PATCH +
    /// detail/list/memory/timeline all 200 on the 26-document General
    /// brief; the failure coincided with stack downtime), and this
    /// test locks the store behaviour the route depends on: all three
    /// status transitions on a brief WITH a filed document, with the
    /// change persisted and the filing intact after a reload (the
    /// store-level equivalent of the UI's refetch).
    #[test]
    fn status_transitions_on_brief_with_filed_document() {
        let (store, path) = temp_store();
        let m = store.create("Status probe", "", "", "", "user-1", None);
        store
            .add_document(&m.id, "doc-filed-1")
            .expect("attach works");
        assert_eq!(store.get(&m.id).unwrap().status, "Active");

        for target in ["On hold", "Closed", "Active"] {
            let updated = store
                .update(
                    &m.id,
                    None,
                    None,
                    None,
                    Some(target.to_string()),
                    None,
                    None,
                )
                .expect("update returns the matter");
            assert_eq!(updated.status, target);

            // Refetch from memory (list + detail paths).
            assert_eq!(store.get(&m.id).unwrap().status, target);
            assert!(store
                .list()
                .iter()
                .any(|x| x.id == m.id && x.status == target));

            // Refetch from disk: persisted, filing preserved.
            let reloaded = MatterStore::load(path.clone());
            let from_disk = reloaded.get(&m.id).expect("matter persisted");
            assert_eq!(from_disk.status, target);
            assert_eq!(from_disk.document_ids, vec!["doc-filed-1".to_string()]);
        }
        let _ = std::fs::remove_file(&path);
    }

    /// A document filed in two briefs loses BOTH filings when it is
    /// deleted (the admin user-data purge relies on this); the briefs
    /// themselves survive as records.
    #[test]
    fn unfile_document_everywhere_clears_all_briefs() {
        let (store, path) = temp_store();
        let a = store.create("Brief A", "", "", "", "user-1", None);
        let b = store.create("Brief B", "", "", "", "user-2", None);
        store.add_document(&a.id, "doc-shared");
        store.add_document(&b.id, "doc-shared");
        store.add_document(&b.id, "doc-other");

        assert_eq!(store.unfile_document_everywhere("doc-shared"), 2);
        assert!(store.get(&a.id).unwrap().document_ids.is_empty());
        assert_eq!(
            store.get(&b.id).unwrap().document_ids,
            vec!["doc-other".to_string()]
        );
        // Briefs survive; a second pass is a no-op.
        assert_eq!(store.unfile_document_everywhere("doc-shared"), 0);
        assert_eq!(store.list().len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    /// Brief-only vault invariant (Piece 11): the boot migration
    /// files every unfiled document into the default brief, leaves
    /// documents filed in other briefs exactly where they are, and
    /// is idempotent — a second pass adopts nothing and changes no
    /// filing, so nothing can become invisible across restarts.
    #[test]
    fn ensure_default_adopts_unfiled_once_and_leaves_filed_docs_alone() {
        let (store, path) = temp_store();
        let other = store.create("Brief B", "", "", "", "user-1", None);
        store.add_document(&other.id, "doc-in-b");

        let default_id = store.ensure_default(&[
            "doc-in-b".to_string(),
            "doc-loose-1".to_string(),
            "doc-loose-2".to_string(),
        ]);
        let default = store.get(&default_id).expect("default brief exists");
        assert!(default.is_default);
        assert_eq!(
            default.document_ids,
            vec!["doc-loose-1".to_string(), "doc-loose-2".to_string()]
        );
        // The document filed only in brief B is NOT in the default
        // brief's list (and brief B's own list is untouched) — the
        // brief-scoped vault list data path filters on exactly these
        // per-brief filing sets.
        assert!(!default.document_ids.contains(&"doc-in-b".to_string()));
        assert_eq!(
            store.get(&other.id).unwrap().document_ids,
            vec!["doc-in-b".to_string()]
        );

        // Idempotent: re-running the migration adopts nothing and the
        // filings are byte-identical afterwards, on disk too.
        assert_eq!(
            store.adopt_unfiled(&[
                "doc-in-b".to_string(),
                "doc-loose-1".to_string(),
                "doc-loose-2".to_string(),
            ]),
            0
        );
        let again = store.ensure_default(&["doc-loose-1".to_string()]);
        assert_eq!(again, default_id);
        let reloaded = MatterStore::load(path.clone());
        assert_eq!(
            reloaded.get(&default_id).unwrap().document_ids,
            vec!["doc-loose-1".to_string(), "doc-loose-2".to_string()]
        );
        let _ = std::fs::remove_file(&path);
    }

    /// The runtime half of the invariant: when a brief is deleted,
    /// documents that were filed ONLY there are re-filed into the
    /// default brief (the delete route calls `adopt_unfiled` with
    /// the deleted brief's documents), while documents also filed
    /// elsewhere keep that filing and are not duplicated into the
    /// default brief.
    #[test]
    fn adopt_unfiled_rehomes_documents_orphaned_by_brief_deletion() {
        let (store, path) = temp_store();
        let default_id = store.ensure_default(&[]);
        let brief_b = store.create("Brief B", "", "", "", "user-1", None);
        let brief_c = store.create("Brief C", "", "", "", "user-1", None);
        store.add_document(&brief_b.id, "doc-only-b");
        store.add_document(&brief_b.id, "doc-b-and-c");
        store.add_document(&brief_c.id, "doc-b-and-c");
        let orphans = store.get(&brief_b.id).unwrap().document_ids;

        assert!(store.delete(&brief_b.id));
        assert_eq!(store.adopt_unfiled(&orphans), 1);
        let default = store.get(&default_id).unwrap();
        assert_eq!(default.document_ids, vec!["doc-only-b".to_string()]);
        assert_eq!(
            store.get(&brief_c.id).unwrap().document_ids,
            vec!["doc-b-and-c".to_string()]
        );
        // Every document is filed in at least one brief afterwards.
        for doc in ["doc-only-b", "doc-b-and-c"] {
            assert!(store.matter_of_document(doc).is_some(), "{doc} unfiled");
        }
        let _ = std::fs::remove_file(&path);
    }
}
