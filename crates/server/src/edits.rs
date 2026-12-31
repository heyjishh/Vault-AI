//! Document edit proposals and version lineage (Piece 85).
//!
//! An agent-proposed document edit is a durable, owner-scoped record
//! with the same lifecycle as a Piece 80 plan: proposed (with the
//! edited text and a passage diff held for review), then APPROVED —
//! written back as a new version — or REJECTED and discarded. The
//! record doubles as the version lineage and the provenance receipt:
//! every approved edit names its lineage root, its version number,
//! the instruction, the approver, and what the write-back actually
//! did (format regenerated, text fallback, private re-encryption).
//!
//! Persisted to `document_edits.json` in the data directory, mirroring
//! the runs/prompts stores (one JSON document, atomic tmp+rename).
//! The pending edited text is held ONLY while the edit is pending;
//! deciding (either way) drops it — after approval the new document
//! itself holds the text.

use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Records kept (newest survive).
pub const EDITS_CAP: usize = 200;
/// A pending edit's stored text cap — generous for real documents,
/// bounded on disk.
pub const EDIT_TEXT_CAP: usize = 1_000_000;

fn default_kind() -> String {
    "edit".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditRecord {
    pub id: String,
    pub owner_email: String,
    pub owner_id: String,
    /// shared | private
    pub source: String,
    /// The proposal's kind (Piece 90 generalized this store from
    /// edit-only to the agent's file-operation proposals):
    /// edit | create | delete. Absent in pre-90 records = edit.
    #[serde(default = "default_kind")]
    pub kind: String,
    /// create: the Workspace a scoped run asked the new document
    /// to be filed into on approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matter_id: Option<String>,
    /// delete: the target's chunk count at proposal time, shown on
    /// the approval card so the approver sees the blast radius.
    #[serde(default)]
    pub chunk_count: usize,
    /// create: the requested file format (md | txt), chosen at
    /// proposal time and used for the ingested file's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// The document version this edit applies to.
    pub doc_id: String,
    /// Lineage root: the first version's document id. An edit of v1
    /// has root == doc_id; an edit of a later version keeps the root.
    pub root_doc_id: String,
    pub doc_title: String,
    pub instruction: String,
    /// pending | approved | rejected
    pub status: String,
    /// The proposed edited text; held only while pending.
    #[serde(default)]
    pub edited_text: String,
    /// Piece 93 — sha256 of the held text, kept after the text
    /// itself is dropped on decision: the cross-run dedupe key
    /// (owner + lineage + resulting-text hash). Empty in
    /// pre-93 records (they simply never dedupe-match).
    #[serde(default)]
    pub text_hash: String,
    pub diff: legal_rag_rag::PassageDiff,
    /// Run-history id of the run recorded for the proposal.
    #[serde(default)]
    pub run_id: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub decided_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub approver: Option<String>,
    /// On approval: the NEW document created from the edited text.
    #[serde(default)]
    pub result_doc_id: Option<String>,
    /// On approval: the new version's number in the lineage (2, 3, …).
    #[serde(default)]
    pub version: Option<usize>,
    /// On approval: what the write-back did, in one human line.
    #[serde(default)]
    pub receipt: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct EditData {
    edits: Vec<EditRecord>,
}

pub struct EditStore {
    data: RwLock<EditData>,
    path: PathBuf,
    /// Postgres writer (RDS). Attached by main.rs; when present,
    /// mutations write through to Postgres and `save()` is a no-op.
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

fn cap_text(s: &str) -> String {
    if s.chars().count() <= EDIT_TEXT_CAP {
        s.to_string()
    } else {
        s.chars().take(EDIT_TEXT_CAP).collect()
    }
}

impl EditStore {
    pub fn load(path: PathBuf) -> Self {
        let data: EditData = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            data: RwLock::new(data),
            path,
            db: std::sync::OnceLock::new(),
        }
    }

    /// Empty store (no file backing); used with [`Self::restore`]
    /// when the state comes from Postgres.
    pub fn new() -> Self {
        Self {
            data: RwLock::new(EditData::default()),
            path: PathBuf::new(),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Replace the in-memory state with rows loaded from Postgres.
    pub fn restore(&self, edits: Vec<EditRecord>) {
        self.data.write().unwrap().edits = edits;
    }

    /// Attach the Postgres writer; after this, every mutation is
    /// written through and `save()` stops touching the JSON file.
    pub fn attach_db(&self, handle: crate::db::DbWriterHandle) {
        let _ = self.db.set(handle);
    }

    /// Enqueue a targeted bulk write. Callers hold the store
    /// lock (I7) so enqueue order matches mutation order.
    fn persist(&self, write: crate::db::DbWrite) {
        if let Some(h) = self.db.get() {
            h.enqueue_bulk(write);
        }
    }

    fn save(&self) {
        if self.db.get().is_some() || self.path.as_os_str().is_empty() {
            return;
        }
        if let Ok(data) = self.data.read() {
            if let Ok(bytes) = serde_json::to_vec(&*data) {
                let tmp = self.path.with_extension("json.tmp");
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(tmp, &self.path);
                }
            }
        }
    }

    /// Piece 93 — cross-run proposal dedupe: an existing
    /// proposal from the same owner, of the same kind, whose
    /// RESULTING text hash matches (for edits: within the same
    /// lineage; for creates: same title + content; for deletes:
    /// same target) is returned instead of storing a duplicate.
    /// Matched statuses: pending or approved — a REJECTED
    /// proposal deliberately does not dedupe, so a change the
    /// user rejected can be proposed again if they later ask
    /// for it in a new turn.
    fn find_duplicate(
        &self,
        owner_email: &str,
        kind: &str,
        root_doc_id: &str,
        doc_id: &str,
        doc_title: &str,
        text_hash: &str,
    ) -> Option<EditRecord> {
        let data = self.data.read().unwrap();
        data.edits
            .iter()
            .find(|e| {
                e.owner_email == owner_email
                    && e.kind == kind
                    && (e.status == "pending" || e.status == "approved")
                    && match kind {
                        "delete" => e.doc_id == doc_id,
                        "create" => {
                            !text_hash.is_empty()
                                && e.text_hash == text_hash
                                && e.doc_title.eq_ignore_ascii_case(doc_title)
                        }
                        _ => !text_hash.is_empty() && e.text_hash == text_hash && e.root_doc_id == root_doc_id,
                    }
            })
            .cloned()
    }

    /// Record a new pending edit; returns the stored record.
    #[allow(clippy::too_many_arguments)]
    pub fn propose(
        &self,
        owner_email: &str,
        owner_id: &str,
        source: &str,
        doc_id: &str,
        root_doc_id: &str,
        doc_title: &str,
        instruction: &str,
        edited_text: &str,
        diff: legal_rag_rag::PassageDiff,
    ) -> EditRecord {
        let capped = cap_text(edited_text);
        let text_hash = crate::private_vault::sha256_hex(capped.as_bytes());
        if let Some(existing) =
            self.find_duplicate(owner_email, "edit", root_doc_id, doc_id, doc_title, &text_hash)
        {
            return existing;
        }
        let record = EditRecord {
            id: legal_rag_common::new_id(),
            owner_email: owner_email.to_string(),
            owner_id: owner_id.to_string(),
            source: source.to_string(),
            kind: "edit".to_string(),
            matter_id: None,
            chunk_count: 0,
            format: None,
            doc_id: doc_id.to_string(),
            root_doc_id: root_doc_id.to_string(),
            doc_title: doc_title.to_string(),
            instruction: instruction.to_string(),
            status: "pending".to_string(),
            edited_text: capped,
            text_hash,
            diff,
            run_id: None,
            created_at: Utc::now(),
            decided_at: None,
            approver: None,
            result_doc_id: None,
            version: None,
            receipt: None,
        };
        let drained: Vec<String>;
        {
            let mut data = self.data.write().unwrap();
            data.edits.push(record.clone());
            if data.edits.len() > EDITS_CAP {
                let excess = data.edits.len() - EDITS_CAP;
                drained = data
                    .edits
                    .iter()
                    .take(excess)
                    .map(|e| e.id.clone())
                    .collect();
                data.edits.drain(0..excess);
            } else {
                drained = Vec::new();
            }
            self.persist(crate::db_sql::upsert_edit(&record));
            for id in &drained {
                self.persist(crate::db_sql::delete_edit(id));
            }
        }
        self.save();
        record
    }

    /// Record a new pending FILE-OPERATION proposal (Piece 90):
    /// a create (doc_id empty, `held_text` = the new document's
    /// full content, `diff` = the all-added diff of that content)
    /// or a delete (doc_id = the target, held text empty,
    /// `chunk_count` = the target's chunks). Same lifecycle as an
    /// edit proposal: held text drops on any decision.
    #[allow(clippy::too_many_arguments)]
    pub fn propose_file_op(
        &self,
        owner_email: &str,
        owner_id: &str,
        kind: &str,
        doc_id: &str,
        doc_title: &str,
        instruction: &str,
        held_text: &str,
        diff: legal_rag_rag::PassageDiff,
        matter_id: Option<String>,
        chunk_count: usize,
        format: Option<String>,
    ) -> EditRecord {
        let capped = cap_text(held_text);
        let text_hash = crate::private_vault::sha256_hex(capped.as_bytes());
        if let Some(existing) =
            self.find_duplicate(owner_email, kind, doc_id, doc_id, doc_title, &text_hash)
        {
            return existing;
        }
        let record = EditRecord {
            id: legal_rag_common::new_id(),
            owner_email: owner_email.to_string(),
            owner_id: owner_id.to_string(),
            source: "shared".to_string(),
            kind: kind.to_string(),
            matter_id,
            chunk_count,
            format,
            doc_id: doc_id.to_string(),
            root_doc_id: doc_id.to_string(),
            doc_title: doc_title.to_string(),
            instruction: instruction.to_string(),
            status: "pending".to_string(),
            edited_text: capped,
            text_hash,
            diff,
            run_id: None,
            created_at: Utc::now(),
            decided_at: None,
            approver: None,
            result_doc_id: None,
            version: None,
            receipt: None,
        };
        let drained: Vec<String>;
        {
            let mut data = self.data.write().unwrap();
            data.edits.push(record.clone());
            if data.edits.len() > EDITS_CAP {
                let excess = data.edits.len() - EDITS_CAP;
                drained = data
                    .edits
                    .iter()
                    .take(excess)
                    .map(|e| e.id.clone())
                    .collect();
                data.edits.drain(0..excess);
            } else {
                drained = Vec::new();
            }
            self.persist(crate::db_sql::upsert_edit(&record));
            for id in &drained {
                self.persist(crate::db_sql::delete_edit(id));
            }
        }
        self.save();
        record
    }

    /// Attach the proposal's run-history id (recorded just after the
    /// proposal, once the run store has minted it).
    pub fn set_run_id(&self, id: &str, run_id: &str) {
        let mut data = self.data.write().unwrap();
        if let Some(e) = data.edits.iter_mut().find(|e| e.id == id) {
            e.run_id = Some(run_id.to_string());
            let out = e.clone();
            self.persist(crate::db_sql::upsert_edit(&out));
            drop(data);
            self.save();
        }
    }

    /// One record, owner-checked.
    pub fn get(&self, owner_email: &str, id: &str) -> Option<EditRecord> {
        let data = self.data.read().unwrap();
        data.edits
            .iter()
            .find(|e| e.id == id && e.owner_email == owner_email)
            .cloned()
    }

    /// The owner's edits, newest first; `status` filters when given.
    pub fn list_for(&self, owner_email: &str, status: Option<&str>) -> Vec<EditRecord> {
        let data = self.data.read().unwrap();
        data.edits
            .iter()
            .rev()
            .filter(|e| e.owner_email == owner_email)
            .filter(|e| status.map(|s| e.status == s).unwrap_or(true))
            .take(100)
            .cloned()
            .collect()
    }

    /// The lineage root of a document: if this document is the result
    /// of an approved edit, that edit's root; otherwise the document
    /// is its own root.
    pub fn root_of(&self, doc_id: &str) -> String {
        let data = self.data.read().unwrap();
        data.edits
            .iter()
            .find(|e| e.result_doc_id.as_deref() == Some(doc_id) && e.status == "approved")
            .map(|e| e.root_doc_id.clone())
            .unwrap_or_else(|| doc_id.to_string())
    }

    /// The next version number for a lineage (approved edits + 2:
    /// the root is v1).
    pub fn next_version(&self, root_doc_id: &str) -> usize {
        let data = self.data.read().unwrap();
        data.edits
            .iter()
            .filter(|e| e.root_doc_id == root_doc_id && e.status == "approved")
            .count()
            + 2
    }

    /// Approved edits of a lineage, oldest first (version order).
    pub fn lineage(&self, root_doc_id: &str) -> Vec<EditRecord> {
        let data = self.data.read().unwrap();
        let mut out: Vec<EditRecord> = data
            .edits
            .iter()
            .filter(|e| e.root_doc_id == root_doc_id && e.status == "approved")
            .cloned()
            .collect();
        out.sort_by_key(|e| e.version.unwrap_or(0));
        out
    }

    /// Decide a pending edit. On approval the caller has ALREADY
    /// written the new version and passes its id, version, and
    /// receipt. Either way the held edited text is dropped. Returns
    /// the updated record, or None when the edit is not the owner's
    /// or no longer pending.
    pub fn decide(
        &self,
        owner_email: &str,
        id: &str,
        approver: &str,
        approved: bool,
        outcome: Option<(String, usize, String)>,
    ) -> Option<EditRecord> {
        match outcome {
            Some((doc, version, receipt)) => self.decide_with_receipt(
                owner_email,
                id,
                approver,
                approved,
                Some(doc),
                Some(version),
                Some(receipt),
            ),
            None => self.decide_with_receipt(owner_email, id, approver, approved, None, None, None),
        }
    }

    /// Decide a pending proposal of ANY kind (Piece 90) with an
    /// explicit outcome: the resulting document id (a create's new
    /// document; None for a delete), its lineage version (edits
    /// only), and the human receipt. An approval with no receipt
    /// keeps the historic edit semantics ("no textual change, no
    /// new version"). Held text is dropped either way.
    #[allow(clippy::too_many_arguments)]
    pub fn decide_with_receipt(
        &self,
        owner_email: &str,
        id: &str,
        approver: &str,
        approved: bool,
        result_doc_id: Option<String>,
        version: Option<usize>,
        receipt: Option<String>,
    ) -> Option<EditRecord> {
        let mut data = self.data.write().unwrap();
        let e = data
            .edits
            .iter_mut()
            .find(|e| e.id == id && e.owner_email == owner_email && e.status == "pending")?;
        e.status = if approved { "approved" } else { "rejected" }.to_string();
        e.decided_at = Some(Utc::now());
        e.approver = Some(approver.to_string());
        if approved && receipt.is_none() {
            e.receipt = Some(
                "Approved; the edit made no textual change, so no new version was created.".to_string(),
            );
        }
        if let Some(r) = receipt {
            e.receipt = Some(r);
        }
        if result_doc_id.is_some() {
            e.result_doc_id = result_doc_id;
        }
        if version.is_some() {
            e.version = version;
        }
        e.edited_text = String::new();
        let out = e.clone();
        self.persist(crate::db_sql::upsert_edit(&out));
        drop(data);
        self.save();
        Some(out)
    }

    /// Piece 93 — mark a pending proposal SUPERSEDED: at approve
    /// time its change turned out to already be in the document
    /// (an earlier approval applied it). Nothing is ingested and
    /// no version is claimed; the receipt says exactly that.
    /// Held text is dropped, like any decision. `already_in_doc`
    /// names the document version that already carries the
    /// change, when known.
    pub fn supersede(
        &self,
        owner_email: &str,
        id: &str,
        approver: &str,
        receipt: String,
        already_in_doc: Option<String>,
    ) -> Option<EditRecord> {
        let mut data = self.data.write().unwrap();
        let e = data
            .edits
            .iter_mut()
            .find(|e| e.id == id && e.owner_email == owner_email && e.status == "pending")?;
        e.status = "superseded".to_string();
        e.decided_at = Some(Utc::now());
        e.approver = Some(approver.to_string());
        e.receipt = Some(receipt);
        e.result_doc_id = already_in_doc;
        e.edited_text = String::new();
        let out = e.clone();
        self.persist(crate::db_sql::upsert_edit(&out));
        drop(data);
        self.save();
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> EditStore {
        let name = std::thread::current().name().unwrap_or("t").replace(|c: char| !c.is_alphanumeric(), "_");
        EditStore::load(PathBuf::from(format!("/tmp/legal-rag-edits-test-{}-{name}.json", std::process::id())))
    }

    fn diff() -> legal_rag_rag::PassageDiff {
        legal_rag_rag::compute_diff("a\n\nb", "a\n\nc")
    }

    #[test]
    fn propose_decide_and_lineage() {
        let s = store();
        let p = s.propose("a@x.test", "u1", "shared", "doc-1", "doc-1", "Note", "change b", "a\n\nc", diff());
        assert_eq!(p.status, "pending");
        assert_eq!(s.next_version("doc-1"), 2);
        // Another owner's decide must not touch it.
        assert!(s.decide("b@x.test", &p.id, "b@x.test", true, None).is_none());
        let done = s
            .decide("a@x.test", &p.id, "a@x.test", true, Some(("doc-2".into(), 2, "receipt".into())))
            .unwrap();
        assert_eq!(done.status, "approved");
        assert_eq!(done.result_doc_id.as_deref(), Some("doc-2"));
        assert!(done.edited_text.is_empty(), "held text is dropped once decided");
        // Lineage: doc-2's root is doc-1; the lineage's next version is 3.
        assert_eq!(s.root_of("doc-2"), "doc-1");
        assert_eq!(s.root_of("doc-1"), "doc-1");
        assert_eq!(s.next_version("doc-1"), 3);
        assert_eq!(s.lineage("doc-1").len(), 1);
        // A decided edit cannot be decided again.
        assert!(s.decide("a@x.test", &p.id, "a@x.test", false, None).is_none());
    }

    #[test]
    fn rejection_discards_and_records_the_outcome() {
        let s = store();
        let p = s.propose("a@x.test", "u1", "private", "pv-1", "pv-1", "Secret", "fix", "new text", diff());
        let done = s.decide("a@x.test", &p.id, "a@x.test", false, None).unwrap();
        assert_eq!(done.status, "rejected");
        assert!(done.result_doc_id.is_none());
        assert!(done.edited_text.is_empty());
        assert_eq!(s.list_for("a@x.test", Some("rejected")).len(), 1);
        assert_eq!(s.list_for("a@x.test", Some("pending")).len(), 0);
    }

    #[test]
    fn file_op_proposals_share_the_lifecycle() {
        let s = store();
        // Create: content held while pending, dropped on approval,
        // the new document id + receipt land on the record.
        let c = s.propose_file_op(
            "a@x.test",
            "u1",
            "create",
            "",
            "Harness check note",
            "Create a new document",
            "the landlord must give four months' notice",
            legal_rag_rag::compute_diff("", "the landlord must give four months' notice"),
            Some("matter-1".to_string()),
            0,
            Some("md".to_string()),
        );
        assert_eq!(c.kind, "create");
        assert_eq!(c.status, "pending");
        assert!(c.edited_text.contains("four months"));
        let done = s
            .decide_with_receipt(
                "a@x.test",
                &c.id,
                "a@x.test",
                true,
                Some("doc-new".to_string()),
                None,
                Some("Created.".to_string()),
            )
            .unwrap();
        assert_eq!(done.result_doc_id.as_deref(), Some("doc-new"));
        assert!(done.version.is_none());
        assert!(done.edited_text.is_empty(), "held content drops once decided");
        // Delete: a rejected proposal changes nothing but the record.
        let d = s.propose_file_op(
            "a@x.test",
            "u1",
            "delete",
            "doc-9",
            "Old note",
            "Delete this document",
            "",
            legal_rag_rag::compute_diff("", ""),
            None,
            7,
            None,
        );
        assert_eq!(d.kind, "delete");
        assert_eq!(d.chunk_count, 7);
        let rejected = s
            .decide_with_receipt("a@x.test", &d.id, "a@x.test", false, None, None, None)
            .unwrap();
        assert_eq!(rejected.status, "rejected");
        assert!(rejected.result_doc_id.is_none());
        // Legacy records (no kind field) still load as edits.
        let legacy = r#"{"edits":[{"id":"e-old","owner_email":"a@x.test","owner_id":"u1","source":"shared","doc_id":"doc-1","root_doc_id":"doc-1","doc_title":"T","instruction":"x","status":"approved","diff":{"added":[],"removed":[]},"created_at":"2026-01-01T00:00:00Z"}]}"#;
        let path = PathBuf::from(format!("/tmp/legal-rag-edits-legacy-{}.json", std::process::id()));
        std::fs::write(&path, legacy).unwrap();
        let s2 = EditStore::load(path);
        assert_eq!(s2.list_for("a@x.test", None)[0].kind, "edit");
    }

    #[test]
    fn private_vault_locked_gate() {
        // The route's private path gates on PrivateVault::doc_text:
        // locked → refusal; unlocked → the decrypted text.
        let dir = std::env::temp_dir().join(format!("jv-edit-gate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let v = crate::private_vault::PrivateVault::load(dir.join("private_vault.json"));
        v.set_password("u1", "correct horse").unwrap();
        let meta = v
            .add_doc("u1", "Secret Deed", crate::private_vault::sha256_hex(b"deed"), vec![
                ("the earnest money clause".to_string(), vec![1.0, 0.0]),
            ])
            .unwrap();
        let (title, text) = v.doc_text("u1", &meta.id).unwrap();
        assert_eq!(title, "Secret Deed");
        assert!(text.contains("earnest money"));
        v.lock("u1");
        let err = v.doc_text("u1", &meta.id).unwrap_err();
        assert!(err.contains("locked"), "{err}");
    }

    #[test]
    fn duplicate_proposals_dedupe_by_resulting_text_hash() {
        let s = store();
        // The incident shape: the same change proposed again and
        // again (across runs) must yield ONE record.
        let p1 = s.propose("a@x.test", "u1", "shared", "doc-1", "doc-1", "Note", "change 1961 to 1962", "text 1962", diff());
        let p2 = s.propose("a@x.test", "u1", "shared", "doc-1", "doc-1", "Note", "update the year to 1962", "text 1962", diff());
        assert_eq!(p1.id, p2.id, "identical resulting text dedupes to the existing proposal");
        assert_eq!(s.list_for("a@x.test", None).len(), 1);
        // A different resulting text is a different proposal.
        let p3 = s.propose("a@x.test", "u1", "shared", "doc-1", "doc-1", "Note", "change to 1963", "text 1963", diff());
        assert_ne!(p3.id, p1.id);
        // After approval the identical text still dedupes (the
        // change is already applied)…
        s.decide("a@x.test", &p1.id, "a@x.test", true, Some(("doc-2".into(), 2, "ok".into())));
        let p4 = s.propose("a@x.test", "u1", "shared", "doc-2", "doc-1", "Note", "change 1961 to 1962", "text 1962", diff());
        assert_eq!(p4.id, p1.id);
        assert_eq!(p4.status, "approved");
        // …but a REJECTED proposal does not block re-proposing.
        let p5 = s.propose("a@x.test", "u1", "shared", "doc-1", "doc-1", "Note", "change to 1970", "text 1970", diff());
        s.decide("a@x.test", &p5.id, "a@x.test", false, None);
        let p6 = s.propose("a@x.test", "u1", "shared", "doc-1", "doc-1", "Note", "change to 1970 please", "text 1970", diff());
        assert_ne!(p6.id, p5.id);
        assert_eq!(p6.status, "pending");
    }

    #[test]
    fn supersede_marks_decided_without_a_version() {
        let s = store();
        let p = s.propose("a@x.test", "u1", "shared", "doc-1", "doc-1", "Note", "change", "new text", diff());
        let done = s
            .supersede("a@x.test", &p.id, "a@x.test", "Superseded: already in the document.".into(), Some("doc-2".into()))
            .unwrap();
        assert_eq!(done.status, "superseded");
        assert!(done.version.is_none(), "a superseded approval claims no version");
        assert_eq!(done.result_doc_id.as_deref(), Some("doc-2"));
        assert!(done.edited_text.is_empty(), "held text drops on supersede too");
        // And it cannot be decided afterwards.
        assert!(s.decide("a@x.test", &p.id, "a@x.test", true, None).is_none());
    }
}
