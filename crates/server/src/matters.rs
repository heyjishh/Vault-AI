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
    pub responsible_user_id: Option<String>,
    /// Linked client record (Phase 2, migration 004); `client`
    /// free text above stays until a matter is linked. Case data:
    /// stripped from responses failing the case gate.
    #[serde(default)]
    pub client_id: Option<String>,
    /// CNR court level (Phase 4 Task 16): district | high_court —
    /// which official eCourts portal the CNR is checked on.
    #[serde(default)]
    pub cnr_court_level: Option<String>,
    /// Manual status import stamp: source ("manual-ecourts"),
    /// when, and by whom (email). Set only by the import route,
    /// never by a plain case-field PATCH.
    #[serde(default)]
    pub status_source: Option<String>,
    #[serde(default)]
    pub status_checked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub status_checked_by: Option<String>,
    #[serde(default)]
    pub last_order_date: Option<DateTime<Utc>>,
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
            || set(&self.responsible_user_id)
            || set(&self.client_id)
            || set(&self.cnr_court_level)
            || set(&self.status_source)
            || self.last_order_date.is_some()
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
    pub responsible_user_id: Option<Option<String>>,
    pub client_id: Option<Option<String>>,
    pub cnr_court_level: Option<Option<String>>,
    pub status_source: Option<Option<String>>,
    pub status_checked_at: Option<Option<DateTime<Utc>>>,
    pub status_checked_by: Option<Option<String>>,
    pub last_order_date: Option<Option<DateTime<Utc>>>,
}

/// Normalise a CNR (strip spaces/hyphens, uppercase) and check
/// its shape: 4 letters + 12 digits (state/district/establishment
/// + serial + filing year). Shape only — this never claims the
/// case exists; eCourts is the authority (see the CNR spike).
pub fn normalise_cnr(raw: &str) -> Option<String> {
    let cnr: String = raw.chars().filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>().to_ascii_uppercase();
    let b = cnr.as_bytes();
    (b.len() == 16
        && b[..4].iter().all(|c| c.is_ascii_uppercase())
        && b[4..].iter().all(|c| c.is_ascii_digit()))
    .then_some(cnr)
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
            && self.responsible_user_id.is_none()
            && self.client_id.is_none()
            && self.cnr_court_level.is_none()
            && self.status_source.is_none()
            && self.status_checked_at.is_none()
            && self.status_checked_by.is_none()
            && self.last_order_date.is_none()
    }
}

fn default_status() -> String {
    "Active".to_string()
}

impl Matter {
    /// Tombstoned by Space deletion: `space_id` holds a
    /// `deleted:<space-id>` sentinel (real Space ids are UUIDs, so
    /// it cannot collide; no schema change — the TEXT column and
    /// JSON store carry it as-is). A tombstoned matter is NOT
    /// spaceless-open: only its creator or an admin may read it,
    /// until the creator/admin reassigns it to a live Space or
    /// moves it out explicitly.
    pub fn is_tombstoned(&self) -> bool {
        self.space_id
            .as_deref()
            .map(|s| s.starts_with("deleted:"))
            .unwrap_or(false)
    }
}

pub struct MatterStore {
    matters: RwLock<Vec<Matter>>,
    path: PathBuf,
    /// Postgres writer (RDS). Attached by main.rs; when present,
    /// mutations are targeted single-row critical writes (acked)
    /// instead of JSON-file saves.
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

impl MatterStore {
    pub fn load(path: PathBuf) -> Self {
        let matters: Vec<Matter> = crate::json_store::load(&path);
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

    /// Critical commit: with Postgres, persist the targeted write
    /// FIRST (acked — Err leaves memory untouched, caller surfaces
    /// it); JSON fallback saves the would-be state, then applies.
    fn commit(
        &self,
        write: crate::db::DbWrite,
        matters: &mut Vec<Matter>,
        apply: impl FnOnce(&mut Vec<Matter>),
    ) -> Result<(), String> {
        if let Some(h) = self.db.get() {
            h.write_critical_sync(write)?;
            apply(matters);
            Ok(())
        } else {
            // JSON persist-then-apply (I10): save the would-be
            // state first; a failed save leaves memory untouched.
            let mut next = matters.clone();
            apply(&mut next);
            self.save_json(&next)?;
            *matters = next;
            Ok(())
        }
    }

    fn save_json(&self, matters: &[Matter]) -> Result<(), String> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec(matters).map_err(|e| e.to_string())?;        crate::json_store::write(&self.path, &bytes, false)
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
    ) -> Result<Matter, String> {
        let now = Utc::now();
        let matter = Matter {
            id: legal_rag_common::new_id(),
            title: title.trim().to_string(),
            client: client.trim().to_string(),
            kind: kind.trim().to_string(),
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
            responsible_user_id: None,
            client_id: None,
            cnr_court_level: None,
            status_source: None,
            status_checked_at: None,
            status_checked_by: None,
            last_order_date: None,
            created_by: created_by.to_string(),
            created_at: now,
            updated_at: now,
        };
        let mut matters = self.matters.write().unwrap();
        let write = crate::db_sql::upsert_matter(&matter);
        let out = matter.clone();
        self.commit(write, &mut matters, move |ms| ms.push(matter))?;
        Ok(out)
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
        case_fields: CaseFieldUpdate,
    ) -> Result<Option<Matter>, String> {
        self.update_batched(id, title, client, kind, status, notes, space, case_fields, None)
    }

    /// `update` plus one extra write in the SAME acked batch
    /// (CNR import: matter stamp + hearing land atomically in
    /// Postgres — a failure leaves neither). In JSON fallback the
    /// extra write is not persisted here; the caller persists the
    /// hearing first, then stamps, so a retry converges.
    #[allow(clippy::too_many_arguments)]
    pub fn update_batched(
        &self,
        id: &str,
        title: Option<String>,
        client: Option<String>,
        kind: Option<String>,
        status: Option<String>,
        notes: Option<String>,
        space: Option<Option<String>>,
        case_fields: CaseFieldUpdate,
        extra_write: Option<crate::db::DbWrite>,
    ) -> Result<Option<Matter>, String> {
        let mut matters = self.matters.write().unwrap();
        let Some(mut matter) = matters.iter().find(|m| m.id == id).cloned() else {
            return Ok(None);
        };
        if let Some(v) = space {
            matter.space_id = v;
        }
        if let Some(v) = title {
            matter.title = v.trim().to_string();
        }
        if let Some(v) = client {
            matter.client = v.trim().to_string();
        }
        if let Some(v) = kind {
            matter.kind = v.trim().to_string();
        }
        if let Some(v) = status {
            matter.status = v;
        }
        if let Some(v) = notes {
            matter.notes = v;
        }
        // Case fields ride the same targeted acked write, so a
        // combined space+case PATCH cannot half-apply. Blank
        // strings clear the field rather than storing blanks.
        fn clean(v: Option<String>) -> Option<String> {
            v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        }
        if let Some(v) = case_fields.case_number { matter.case_number = clean(v); }
        if let Some(v) = case_fields.cnr { matter.cnr = clean(v); }
        if let Some(v) = case_fields.court { matter.court = clean(v); }
        if let Some(v) = case_fields.bench { matter.bench = clean(v); }
        if let Some(v) = case_fields.case_type { matter.case_type = clean(v); }
        if let Some(v) = case_fields.stage { matter.stage = clean(v); }
        if let Some(v) = case_fields.filing_date { matter.filing_date = v; }
        if let Some(v) = case_fields.responsible_user_id { matter.responsible_user_id = clean(v); }
        if let Some(v) = case_fields.client_id { matter.client_id = clean(v); }
        if let Some(v) = case_fields.cnr_court_level { matter.cnr_court_level = clean(v); }
        if let Some(v) = case_fields.status_source { matter.status_source = clean(v); }
        if let Some(v) = case_fields.status_checked_at { matter.status_checked_at = v; }
        if let Some(v) = case_fields.status_checked_by { matter.status_checked_by = clean(v); }
        if let Some(v) = case_fields.last_order_date { matter.last_order_date = v; }
        matter.updated_at = Utc::now();
        let write = match extra_write {
            Some(extra) => crate::db::DbWrite::Batch(
                vec![crate::db_sql::upsert_matter(&matter), extra]),
            None => crate::db_sql::upsert_matter(&matter),
        };
        let out = matter.clone();
        self.commit(write, &mut matters, move |ms| {
            if let Some(slot) = ms.iter_mut().find(|m| m.id == matter.id) {
                *slot = matter;
            }
        })?;
        Ok(Some(out))
    }

    /// Client rename sync: every matter linked to the client
    /// shows the new name (display text + client-update draft).
    /// One acked batch in Postgres. Returns matters updated.
    pub fn sync_client_name(&self, client_id: &str, name: &str) -> Result<usize, String> {
        let mut matters = self.matters.write().unwrap();
        let now = Utc::now();
        let changed: Vec<Matter> = matters.iter()
            .filter(|m| m.client_id.as_deref() == Some(client_id) && m.client != name)
            .map(|m| {
                let mut m = m.clone();
                m.client = name.to_string();
                m.updated_at = now;
                m
            })
            .collect();
        if changed.is_empty() {
            return Ok(0);
        }
        let count = changed.len();
        let write = crate::db::DbWrite::Batch(
            changed.iter().map(crate::db_sql::upsert_matter).collect());
        self.commit(write, &mut matters, move |ms| {
            for m in changed {
                if let Some(slot) = ms.iter_mut().find(|x| x.id == m.id) {
                    *slot = m;
                }
            }
        })?;
        Ok(count)
    }

    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let mut matters = self.matters.write().unwrap();
        if !matters.iter().any(|m| m.id == id) {
            return Ok(false);
        }
        let write = crate::db_sql::delete_matter(id);
        let id = id.to_string();
        self.commit(write, &mut matters, move |ms| ms.retain(|m| m.id != id))?;
        Ok(true)
    }

    pub fn add_document(&self, id: &str, doc_id: &str) -> Result<Option<Matter>, String> {
        let mut matters = self.matters.write().unwrap();
        let Some(mut matter) = matters.iter().find(|m| m.id == id).cloned() else {
            return Ok(None);
        };
        if !matter.document_ids.iter().any(|d| d == doc_id) {
            matter.document_ids.push(doc_id.to_string());
        }
        matter.updated_at = Utc::now();
        let write = crate::db_sql::upsert_matter(&matter);
        let out = matter.clone();
        self.commit(write, &mut matters, move |ms| {
            if let Some(slot) = ms.iter_mut().find(|m| m.id == matter.id) {
                *slot = matter;
            }
        })?;
        Ok(Some(out))
    }

    pub fn remove_document(&self, id: &str, doc_id: &str) -> Result<Option<Matter>, String> {
        let mut matters = self.matters.write().unwrap();
        let Some(mut matter) = matters.iter().find(|m| m.id == id).cloned() else {
            return Ok(None);
        };
        matter.document_ids.retain(|d| d != doc_id);
        matter.updated_at = Utc::now();
        let write = crate::db_sql::upsert_matter(&matter);
        let out = matter.clone();
        self.commit(write, &mut matters, move |ms| {
            if let Some(slot) = ms.iter_mut().find(|m| m.id == matter.id) {
                *slot = matter;
            }
        })?;
        Ok(Some(out))
    }

    /// Remove a document's filing from EVERY brief holding it;
    /// returns how many filings were removed.
    pub fn unfile_document_everywhere(&self, doc_id: &str) -> Result<usize, String> {
        let mut matters = self.matters.write().unwrap();
        let mut changed: Vec<Matter> = Vec::new();
        for matter in matters.iter() {
            if matter.document_ids.iter().any(|d| d == doc_id) {
                let mut m = matter.clone();
                m.document_ids.retain(|d| d != doc_id);
                m.updated_at = Utc::now();
                changed.push(m);
            }
        }
        if changed.is_empty() {
            return Ok(0);
        }
        let removed = changed.len();
        let write = crate::db::DbWrite::Batch(
            changed.iter().map(crate::db_sql::upsert_matter).collect(),
        );
        self.commit(write, &mut matters, move |ms| {
            for c in changed {
                if let Some(slot) = ms.iter_mut().find(|m| m.id == c.id) {
                    *slot = c;
                }
            }
        })?;
        Ok(removed)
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

    /// Tombstone every brief in a space (used when the space is
    /// deleted): the briefs survive for creator/admin recovery but
    /// must NOT downgrade to spaceless, which every authenticated
    /// user can read (title/client/notes/created_by included).
    pub fn clear_space(&self, space_id: &str) -> Result<(), String> {
        let mut matters = self.matters.write().unwrap();
        let changed: Vec<Matter> = matters
            .iter()
            .filter(|m| m.space_id.as_deref() == Some(space_id))
            .map(|m| {
                let mut m = m.clone();
                m.space_id = Some(format!("deleted:{space_id}"));
                m.updated_at = Utc::now();
                m
            })
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        let write = crate::db::DbWrite::Batch(
            changed.iter().map(crate::db_sql::upsert_matter).collect(),
        );
        self.commit(write, &mut matters, move |ms| {
            for c in changed {
                if let Some(slot) = ms.iter_mut().find(|m| m.id == c.id) {
                    *slot = c;
                }
            }
        })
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
    /// Idempotent — documents filed in ANY brief are left alone.
    pub fn adopt_unfiled(&self, doc_ids: &[String]) -> Result<usize, String> {
        let mut matters = self.matters.write().unwrap();
        let Some(mut default) = matters.iter().find(|m| m.is_default).cloned() else {
            return Ok(0);
        };
        let filed: std::collections::HashSet<&str> = matters
            .iter()
            .flat_map(|m| m.document_ids.iter().map(String::as_str))
            .collect();
        let mut adopted = 0;
        for doc_id in doc_ids {
            if !filed.contains(doc_id.as_str())
                && !default.document_ids.iter().any(|d| d == doc_id)
            {
                default.document_ids.push(doc_id.clone());
                adopted += 1;
            }
        }
        if adopted == 0 {
            return Ok(0);
        }
        default.updated_at = Utc::now();
        let write = crate::db_sql::upsert_matter(&default);
        self.commit(write, &mut matters, move |ms| {
            if let Some(slot) = ms.iter_mut().find(|m| m.id == default.id) {
                *slot = default;
            }
        })?;
        Ok(adopted)
    }

    /// Boot migration: guarantee a default matter exists and adopt
    /// every already-indexed document that belongs to no matter.
    /// Returns the default matter id. One acked batch.
    pub fn ensure_default(&self, existing_doc_ids: &[String]) -> Result<String, String> {
        let mut matters = self.matters.write().unwrap();
        let mut default = match matters.iter().find(|m| m.is_default).cloned() {
            Some(m) => m,
            None => {
                let now = Utc::now();
                Matter {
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
                    responsible_user_id: None,
                    client_id: None,
                    cnr_court_level: None,
                    status_source: None,
                    status_checked_at: None,
                    status_checked_by: None,
                    last_order_date: None,
                    created_by: "system".to_string(),
                    created_at: now,
                    updated_at: now,
                }
            }
        };
        let filed: std::collections::HashSet<String> = matters
            .iter()
            .flat_map(|m| m.document_ids.iter().cloned())
            .collect();
        let mut adopted = 0;
        for doc_id in existing_doc_ids {
            if !filed.contains(doc_id) && !default.document_ids.iter().any(|d| d == doc_id) {
                default.document_ids.push(doc_id.clone());
                adopted += 1;
            }
        }
        let default_id = default.id.clone();
        if adopted > 0 {
            tracing::info!(
                adopted,
                default_matter = %default_id,
                "boot migration: adopted unfiled documents into the default workspace"
            );
        }
        default.updated_at = Utc::now();
        let write = crate::db_sql::upsert_matter(&default);
        self.commit(write, &mut matters, move |ms| {
            if let Some(slot) = ms.iter_mut().find(|m| m.id == default.id) {
                *slot = default;
            } else {
                ms.push(default);
            }
        })?;
        Ok(default_id)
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
        assert_eq!(m.responsible_user_id, None);
        assert_eq!(m.client_id, None);
    }

    #[test]
    fn matter_case_fields_round_trip() {
        let (store, path) = temp_store();
        let mut m = store.create("Case", "", "", "", "user-1", None).unwrap();
        m.case_number = Some("CS/123/2026".to_string());
        m.cnr = Some("DLHC010012342026".to_string());
        m.court = Some("Delhi High Court".to_string());
        m.bench = Some("Court 5".to_string());
        m.case_type = Some("Civil Suit".to_string());
        m.stage = Some("Arguments".to_string());
        m.filing_date = Some("2026-01-15T00:00:00Z".parse().unwrap());
        m.responsible_user_id = Some("user-2".to_string());
        m.client_id = Some("client-1".to_string());

        let json = serde_json::to_string(&m).unwrap();
        let back: Matter = serde_json::from_str(&json).unwrap();
        assert_eq!(back.case_number.as_deref(), Some("CS/123/2026"));
        assert_eq!(back.cnr.as_deref(), Some("DLHC010012342026"));
        assert_eq!(back.court.as_deref(), Some("Delhi High Court"));
        assert_eq!(back.bench.as_deref(), Some("Court 5"));
        assert_eq!(back.case_type.as_deref(), Some("Civil Suit"));
        assert_eq!(back.stage.as_deref(), Some("Arguments"));
        assert_eq!(back.filing_date, m.filing_date);
        assert_eq!(back.responsible_user_id.as_deref(), Some("user-2"));
        assert_eq!(back.client_id.as_deref(), Some("client-1"));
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
        let m = store.create("Status probe", "", "", "", "user-1", None).unwrap();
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
                    CaseFieldUpdate::default(),
                )
                .unwrap()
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
        let a = store.create("Brief A", "", "", "", "user-1", None).unwrap();
        let b = store.create("Brief B", "", "", "", "user-2", None).unwrap();
        store.add_document(&a.id, "doc-shared").unwrap();
        store.add_document(&b.id, "doc-shared").unwrap();
        store.add_document(&b.id, "doc-other").unwrap();

        assert_eq!(store.unfile_document_everywhere("doc-shared").unwrap(), 2);
        assert!(store.get(&a.id).unwrap().document_ids.is_empty());
        assert_eq!(
            store.get(&b.id).unwrap().document_ids,
            vec!["doc-other".to_string()]
        );
        // Briefs survive; a second pass is a no-op.
        assert_eq!(store.unfile_document_everywhere("doc-shared").unwrap(), 0);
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
        let other = store.create("Brief B", "", "", "", "user-1", None).unwrap();
        store.add_document(&other.id, "doc-in-b").unwrap();

        let default_id = store
            .ensure_default(&[
                "doc-in-b".to_string(),
                "doc-loose-1".to_string(),
                "doc-loose-2".to_string(),
            ])
            .unwrap();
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
            store
                .adopt_unfiled(&[
                    "doc-in-b".to_string(),
                    "doc-loose-1".to_string(),
                    "doc-loose-2".to_string(),
                ])
                .unwrap(),
            0
        );
        let again = store.ensure_default(&["doc-loose-1".to_string()]).unwrap();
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
        let default_id = store.ensure_default(&[]).unwrap();
        let brief_b = store.create("Brief B", "", "", "", "user-1", None).unwrap();
        let brief_c = store.create("Brief C", "", "", "", "user-1", None).unwrap();
        store.add_document(&brief_b.id, "doc-only-b").unwrap();
        store.add_document(&brief_b.id, "doc-b-and-c").unwrap();
        store.add_document(&brief_c.id, "doc-b-and-c").unwrap();
        let orphans = store.get(&brief_b.id).unwrap().document_ids;

        assert!(store.delete(&brief_b.id).unwrap());
        assert_eq!(store.adopt_unfiled(&orphans).unwrap(), 1);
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
    /// One edit = one targeted row write on the critical lane,
    /// acked; a failed ack leaves memory untouched.
    #[test]
    fn single_edit_writes_one_row_and_failure_is_atomic() {
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        let store = std::sync::Arc::new(MatterStore::new());
        store.attach_db(handle);
        let s2 = store.clone();
        let t = std::thread::spawn(move || s2.create("M", "", "General", "", "u@x", None));
        let job = rx.critical.blocking_recv().expect("critical job");
        let crate::db::CriticalJob::Write { write, ack } = job else {
            panic!("expected write job");
        };
        match &write {
            crate::db::DbWrite::Sql { sql, .. } => {
                assert!(sql.contains("INSERT INTO matters"), "{sql}");
                assert!(!sql.contains("DELETE"), "no whole-table replace: {sql}");
            }
            other => panic!("expected single-row sql, got {other:?}"),
        }
        assert!(rx.critical.try_recv().is_err(), "exactly one write");
        let _ = ack.send(Ok(()));
        let matter = t.join().unwrap().unwrap();
        assert_eq!(store.list().len(), 1);

        // Failed ack: error surfaces, memory unchanged.
        let s3 = store.clone();
        let id = matter.id.clone();
        let t = std::thread::spawn(move || s3.delete(&id));
        let job = rx.critical.blocking_recv().expect("critical job");
        let crate::db::CriticalJob::Write { ack, .. } = job else {
            panic!("expected write job");
        };
        let _ = ack.send(Err("db down".to_string()));
        assert_eq!(t.join().unwrap().unwrap_err(), "db down");
        assert_eq!(store.list().len(), 1, "failed delete must not apply");
    }

    #[test]
    fn json_save_failure_leaves_memory_untouched() {
        let path = std::env::temp_dir().join("no-such-dir-b1b/matters.json");
        let store = MatterStore::load(path);
        assert!(store.create("T", "", "", "", "u1", None).is_err());
        assert!(store.list().is_empty(), "failed JSON save must not apply in memory");
    }
}

