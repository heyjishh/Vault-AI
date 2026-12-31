//! Activity capture: every user question, research run, workflow, draft,
//! interaction and upload is recorded here. It powers the user dashboard
//! ("what you researched"), the admin insights, and the golden ruleset
//! feedback loop (real queries become evaluation rules). Persisted to
//! `activity.json` in the data directory.

use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_EVENTS: usize = 5000;

/// Audit events kept in RAM (newest first). Postgres keeps the
/// full trail; boot loads only this window and `record` trims to
/// it in memory only (never a DB delete). JSON fallback keeps
/// everything, since the file is the store.
pub const MAX_AUDIT_IN_MEMORY: usize = 20_000;

/// Audit kinds are exempt from the activity cap: case/space/admin
/// history must not be truncated by ordinary user activity volume
/// (audit finding 8). Normal activity keeps the newest MAX_EVENTS.
pub fn is_audit_kind(kind: &str) -> bool {
    kind == "admin_purge"
        || kind.starts_with("case")
        || kind.starts_with("space")
        || kind.starts_with("audit")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub id: String,
    pub user_id: String,
    pub user_email: String,
    /// query | research | workflow | interact | draft | upload
    pub kind: String,
    /// The question, workflow input, draft title, or document name.
    pub title: String,
    /// Mode, workflow id, interact action, draft kind… ("" when n/a).
    pub detail: String,
    /// Matter this work belongs to, when scoped.
    #[serde(default)]
    pub matter_id: Option<String>,
    /// Space this event belongs to (client/membership/money
    /// audit), so Space members can read client changes that
    /// have no matter to hang off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    /// Short excerpt of the produced answer/output.
    pub result_excerpt: String,
    /// Full restorable result (answer + citations, research report,
    /// workflow run, draft…) so a history click can reopen the exact
    /// state instead of just the page. `None` for uploads and for
    /// private-vault queries, whose content never enters this log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    pub citations: usize,
    pub tokens: u64,
    pub created_at: DateTime<Utc>,
}

impl ActivityEvent {
    pub fn new(
        user_id: &str,
        user_email: &str,
        kind: &str,
        title: &str,
        detail: &str,
        result: &str,
        citations: usize,
        tokens: u64,
    ) -> Self {
        Self {
            id: legal_rag_common::new_id(),
            user_id: user_id.to_string(),
            user_email: user_email.to_string(),
            kind: kind.to_string(),
            title: excerpt(title, 300),
            detail: detail.to_string(),
            matter_id: None,
            space_id: None,
            result_excerpt: excerpt(result, 400),
            payload: None,
            citations,
            tokens,
            created_at: Utc::now(),
        }
    }

    /// Tag this event with the matter it belongs to.
    pub fn with_matter(mut self, matter_id: Option<String>) -> Self {
        self.matter_id = matter_id;
        self
    }

    pub fn with_space(mut self, space_id: Option<String>) -> Self {
        self.space_id = space_id;
        self
    }

    /// Attach the full restorable result. Oversized payloads are dropped
    /// rather than bloating the log (the excerpt still records the work).
    pub fn with_payload(mut self, payload: Option<serde_json::Value>) -> Self {
        self.payload = payload.filter(|p| p.to_string().len() <= 48_000);
        self
    }
}

/// First `n` chars of `s`, on a char boundary.
pub fn excerpt(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n).collect();
        out.push('…');
        out
    }
}

pub struct ActivityStore {
    events: RwLock<Vec<ActivityEvent>>,
    path: PathBuf,
    /// Postgres writer (RDS). Attached by main.rs; when present,
    /// mutations write through to Postgres and `save()` is a no-op.
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

impl ActivityStore {
    pub fn load(path: PathBuf) -> Self {
        let events: Vec<ActivityEvent> = crate::json_store::load(&path);
        Self {
            events: RwLock::new(events),
            path,
            db: std::sync::OnceLock::new(),
        }
    }

    /// Empty store (no file backing); used with [`Self::restore`]
    /// when the state comes from Postgres.
    pub fn new() -> Self {
        Self {
            events: RwLock::new(Vec::new()),
            path: PathBuf::new(),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Replace the in-memory state with rows loaded from Postgres.
    pub fn restore(&self, mut events: Vec<ActivityEvent>) {
        // Bounded RAM window (newest first): older audit rows stay
        // in Postgres, they just do not load.
        Self::trim_in_memory(&mut events);
        *self.events.write().unwrap() = events;
    }

    /// Keep the newest MAX_EVENTS normal + MAX_AUDIT_IN_MEMORY
    /// audit events. Memory only — callers in Postgres mode have
    /// already persisted; JSON mode must not call this (the file
    /// would lose the trimmed audit trail).
    fn trim_in_memory(events: &mut Vec<ActivityEvent>) {
        let (mut normal, mut audit) = (0usize, 0usize);
        events.retain(|e| {
            if is_audit_kind(&e.kind) {
                audit += 1;
                audit <= MAX_AUDIT_IN_MEMORY
            } else {
                normal += 1;
                normal <= MAX_EVENTS
            }
        });
    }

    /// Attach the Postgres writer; after this, every mutation is
    /// written through and `save()` stops touching the JSON file.
    pub fn attach_db(&self, handle: crate::db::DbWriterHandle) {
        let _ = self.db.set(handle);
    }

    /// Critical commit under the store lock (C1/C2): with
    /// Postgres, persist FIRST (acked — Err leaves memory
    /// untouched); JSON fallback saves the would-be state first
    /// and applies only after the file write succeeds (I10).
    /// Callers hold the events write lock across the ack, so
    /// record/remove cannot interleave.
    fn commit(
        &self,
        events: &mut Vec<ActivityEvent>,
        write: crate::db::DbWrite,
        apply: impl FnOnce(&mut Vec<ActivityEvent>),
    ) -> Result<(), String> {
        if let Some(h) = self.db.get() {
            h.write_critical_sync(write)?;
            apply(events);
            Ok(())
        } else {
            let mut next = events.clone();
            apply(&mut next);
            self.save_json(&next)?;
            *events = next;
            Ok(())
        }
    }

    fn save_json(&self, events: &[ActivityEvent]) -> Result<(), String> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec(events).map_err(|e| e.to_string())?;        crate::json_store::write(&self.path, &bytes, false)
    }

    pub fn record(&self, event: ActivityEvent) -> Result<(), String> {
        let mut events = self.events.write().unwrap();
        // Cap counts NORMAL activity only; audit kinds are never
        // dropped here, in memory or in Postgres.
        let keep_normal = MAX_EVENTS - usize::from(!is_audit_kind(&event.kind));
        let mut seen_normal = 0usize;
        let dropped: Vec<String> = events
            .iter()
            .filter(|e| !is_audit_kind(&e.kind))
            .filter(|_| {
                seen_normal += 1;
                seen_normal > keep_normal
            })
            .map(|e| e.id.clone())
            .collect();
        let dropped_set: std::collections::HashSet<String> =
            dropped.iter().cloned().collect();
        let mut writes = vec![crate::db_sql::insert_event(&event)];
        if !dropped.is_empty() {
            writes.push(crate::db_sql::delete_events(&dropped));
        }
        let bounded = self.db.get().is_some();
        self.commit(&mut events, crate::db::DbWrite::Batch(writes), move |evs| {
            evs.insert(0, event);
            evs.retain(|e| !dropped_set.contains(&e.id));
            if bounded {
                Self::trim_in_memory(evs);
            }
        })
    }

    /// An audit event already persisted inside another write's
    /// acked batch (money audit atomic with the money write in
    /// Postgres): insert into memory only. JSON fallback has no
    /// cross-file transaction, so it records normally there.
    pub fn record_bundled(&self, event: ActivityEvent) -> Result<(), String> {
        if self.db.get().is_none() {
            return self.record(event);
        }
        let mut events = self.events.write().unwrap();
        events.insert(0, event);
        Self::trim_in_memory(&mut events);
        Ok(())
    }

    /// Space-level audit with no matter (client + membership
    /// changes), newest first. Fee audit is excluded: amounts
    /// stay behind the fee gate on the matter timeline.
    pub fn for_space(&self, space_id: &str, limit: usize) -> Vec<ActivityEvent> {
        self.events
            .read()
            .unwrap()
            .iter()
            .filter(|e| {
                e.space_id.as_deref() == Some(space_id)
                    && e.matter_id.is_none()
                    && (e.kind == "case" || e.kind == "space")
            })
            .take(limit)
            .cloned()
            .collect()
    }

    /// Events belonging to one matter, newest first (its living history).
    pub fn for_matter(&self, matter_id: &str, limit: usize) -> Vec<ActivityEvent> {
        self.events
            .read()
            .unwrap()
            .iter()
            .filter(|e| e.matter_id.as_deref() == Some(matter_id))
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn for_user(&self, user_id: &str, limit: usize) -> Vec<ActivityEvent> {
        self.events
            .read()
            .unwrap()
            .iter()
            .filter(|e| e.user_id == user_id)
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn recent(&self, limit: usize) -> Vec<ActivityEvent> {
        self.events.read().unwrap().iter().take(limit).cloned().collect()
    }

    pub fn all(&self) -> Vec<ActivityEvent> {
        self.events.read().unwrap().clone()
    }

    pub fn by_id(&self, id: &str) -> Option<ActivityEvent> {
        self.events.read().unwrap().iter().find(|e| e.id == id).cloned()
    }

    /// Kind of the system record written when an admin purges a
    /// user's data. Such records are SYSTEM data: the purge never
    /// removes them (the audit trail of the purge itself must stay),
    /// whoever authored them.
    pub const PURGE_KIND: &str = "admin_purge";

    /// Audit kinds a user (or an admin user-data purge) must never
    /// delete: system purge records, case audit entries (kind
    /// `case` — the case trail must not be erasable from the
    /// dashboard), and Space membership changes (kind `space` —
    /// who was granted case access). Matter deletion preserves
    /// audit kinds too (`remove_for_matter`).
    fn is_audit_kind(kind: &str) -> bool {
        crate::activity::is_audit_kind(kind)
    }

    /// How many of a user's entries a purge would remove (their
    /// history, excluding system purge records).
    pub fn count_for_user(&self, user_id: &str) -> usize {
        self.events
            .read()
            .unwrap()
            .iter()
            .filter(|e| e.user_id == user_id && !Self::is_audit_kind(&e.kind))
            .count()
    }

    /// Remove a user's history (admin user-data purge). Returns how
    /// many entries were removed. System purge records and every
    /// other user's entries are preserved. Idempotent: a second call
    /// removes nothing.
    pub fn remove_for_user(&self, user_id: &str) -> Result<usize, String> {
        let mut events = self.events.write().unwrap();
        let removed_ids: Vec<String> = events
            .iter()
            .filter(|e| e.user_id == user_id && !Self::is_audit_kind(&e.kind))
            .map(|e| e.id.clone())
            .collect();
        let removed = removed_ids.len();
        if removed == 0 {
            return Ok(0);
        }
        let user_id = user_id.to_string();
        self.commit(&mut events, crate::db_sql::delete_events(&removed_ids), move |evs| {
            evs.retain(|e| e.user_id != user_id || Self::is_audit_kind(&e.kind));
        })?;
        Ok(removed)
    }

    /// Remove history entries belonging to one matter (Brief) —
    /// used when the brief is deleted: its Ask / Interact / research /
    /// draft / upload history goes with it, so a deleted brief leaves
    /// nothing restorable behind. A brief is a shared scope, so the
    /// removal crosses users. System purge records
    /// (`PURGE_KIND`) are never removed, even when tagged to the
    /// matter — that audit trail is system data. Unscoped events and
    /// other matters' events are untouched. Billing, token-usage and
    /// payment records live in other stores and are NOT touched here —
    /// only this history store. Returns how many entries were removed.
    /// Idempotent: a second call removes nothing.
    pub fn remove_for_matter(&self, matter_id: &str) -> Result<usize, String> {
        let mut events = self.events.write().unwrap();
        let removed_ids: Vec<String> = events
            .iter()
            .filter(|e| {
                e.matter_id.as_deref() == Some(matter_id) && !Self::is_audit_kind(&e.kind)
            })
            .map(|e| e.id.clone())
            .collect();
        let removed = removed_ids.len();
        if removed == 0 {
            return Ok(0);
        }
        let matter_id = matter_id.to_string();
        self.commit(&mut events, crate::db_sql::delete_events(&removed_ids), move |evs| {
            evs.retain(|e| {
                e.matter_id.as_deref() != Some(matter_id.as_str())
                    || Self::is_audit_kind(&e.kind)
            });
        })?;
        Ok(removed)
    }

    /// Remove SEVERAL of a user's history entries in one pass
    /// (Piece 64: multi-select delete on the Dashboard history).
    /// Same ownership rules as the single-entry delete: only the
    /// caller's own entries go, system purge records never, and
    /// unknown or foreign ids are silently skipped. Returns how many
    /// entries were removed; persisted once.
    pub fn remove_entries_for_user(&self, user_id: &str, event_ids: &[String]) -> Result<usize, String> {
        if event_ids.is_empty() {
            return Ok(0);
        }
        let ids: std::collections::HashSet<String> = event_ids.iter().cloned().collect();
        let mut events = self.events.write().unwrap();
        let removed_ids: Vec<String> = events
            .iter()
            .filter(|e| {
                ids.contains(&e.id) && e.user_id == user_id && !Self::is_audit_kind(&e.kind)
            })
            .map(|e| e.id.clone())
            .collect();
        let removed = removed_ids.len();
        if removed == 0 {
            return Ok(0);
        }
        let user_id = user_id.to_string();
        self.commit(&mut events, crate::db_sql::delete_events(&removed_ids), move |evs| {
            evs.retain(|e| {
                !(ids.contains(&e.id) && e.user_id == user_id && !Self::is_audit_kind(&e.kind))
            });
        })?;
        Ok(removed)
    }

    /// Remove ONE history entry, only when it belongs to `user_id`
    /// (Piece 33: the per-entry delete on the user's own history).
    /// Another user's entry is never removed through here, and system
    /// purge records are untouchable as everywhere else in this store.
    /// Returns true when an entry was removed (and persisted).
    pub fn remove_entry_for_user(&self, user_id: &str, event_id: &str) -> Result<bool, String> {
        let mut events = self.events.write().unwrap();
        let exists = events
            .iter()
            .any(|e| e.id == event_id && e.user_id == user_id && !Self::is_audit_kind(&e.kind));
        if !exists {
            return Ok(false);
        }
        let user_id = user_id.to_string();
        let event_id_owned = event_id.to_string();
        self.commit(
            &mut events,
            crate::db_sql::delete_events(&[event_id.to_string()]),
            move |evs| {
                evs.retain(|e| {
                    !(e.id == event_id_owned
                        && e.user_id == user_id
                        && !Self::is_audit_kind(&e.kind))
                });
            },
        )?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (ActivityStore, PathBuf) {
        // Unique per call: tests in one binary run on parallel
        // threads, and a pid-only name made every activity test share
        // ONE file — concurrent load/save across tests raced and
        // flaked (first seen when the Piece 33 test joined the set).
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "activity-test-{}-{}.json",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_file(&path);
        (ActivityStore::load(path.clone()), path)
    }

    fn ev(user: &str, kind: &str) -> ActivityEvent {
        ActivityEvent::new(user, "u@example.test", kind, "t", "", "r", 0, 0)
    }

    /// The purge contract: a user's own history goes; system purge
    /// records and other users' entries stay; the operation is
    /// idempotent and the count preview matches the removal.
    #[test]
    fn remove_for_user_keeps_system_records_and_other_users() {
        let (store, path) = temp_store();
        store.record(ev("user-b", "query")).unwrap();
        store.record(ev("user-b", "upload")).unwrap();
        store.record(ev("user-b", ActivityStore::PURGE_KIND)).unwrap();
        store.record(ev("admin-1", "query")).unwrap();
        store.record(ev("admin-1", ActivityStore::PURGE_KIND)).unwrap();

        assert_eq!(store.count_for_user("user-b"), 2);
        assert_eq!(store.remove_for_user("user-b").unwrap(), 2);

        let remaining = store.all();
        // user-b's purge record (system data) + both admin entries.
        assert_eq!(remaining.len(), 3);
        assert!(remaining
            .iter()
            .all(|e| e.user_id != "user-b" || e.kind == ActivityStore::PURGE_KIND));
        assert_eq!(
            remaining
                .iter()
                .filter(|e| e.user_id == "admin-1")
                .count(),
            2
        );

        // Idempotent, and persisted to disk.
        assert_eq!(store.remove_for_user("user-b").unwrap(), 0);
        let reloaded = ActivityStore::load(path.clone());
        assert_eq!(reloaded.all().len(), 3);
        let _ = std::fs::remove_file(&path);
    }

    /// The brief-delete contract (Piece 27): deleting a brief removes
    /// every history entry tagged to it, across users — but never a
    /// system purge record, never an unscoped entry, and never another
    /// brief's history. Idempotent and persisted.
    #[test]
    fn remove_for_matter_takes_only_that_matters_history() {
        let (store, path) = temp_store();
        store.record(ev("user-a", "query").with_matter(Some("matter-1".into()))).unwrap();
        store.record(ev("user-b", "interact").with_matter(Some("matter-1".into()))).unwrap();
        store.record(ev("user-a", "research").with_matter(Some("matter-2".into()))).unwrap();
        store.record(ev("user-a", "query")).unwrap(); // unscoped
        store
            .record(ev("admin-1", ActivityStore::PURGE_KIND).with_matter(Some("matter-1".into())))
            .unwrap();
        store.record(ev("user-a", "case_fee").with_matter(Some("matter-1".into()))).unwrap();

        assert_eq!(store.remove_for_matter("matter-1").unwrap(), 2);

        let remaining = store.all();
        assert_eq!(remaining.len(), 4);
        assert!(remaining
            .iter()
            .all(|e| e.matter_id.as_deref() != Some("matter-1")
                || is_audit_kind(&e.kind)));
        assert_eq!(
            remaining
                .iter()
                .filter(|e| e.matter_id.as_deref() == Some("matter-2"))
                .count(),
            1
        );
        assert_eq!(remaining.iter().filter(|e| e.matter_id.is_none()).count(), 1);

        // Idempotent, and persisted to disk.
        assert_eq!(store.remove_for_matter("matter-1").unwrap(), 0);
        let reloaded = ActivityStore::load(path.clone());
        assert_eq!(reloaded.all().len(), 4);
        let _ = std::fs::remove_file(&path);
    }

    /// The per-entry delete contract (Piece 33): a user can delete
    /// their own history entry by id — nobody else's, and never a
    /// system purge record. Unknown ids remove nothing.
    #[test]
    fn remove_entry_for_user_takes_only_own_entry() {
        let (store, path) = temp_store();
        let mine = ev("user-a", "query");
        let mine_id = mine.id.clone();
        let other = ev("user-b", "query");
        let other_id = other.id.clone();
        let purge = ev("user-a", ActivityStore::PURGE_KIND);
        let purge_id = purge.id.clone();
        store.record(mine).unwrap();
        store.record(other).unwrap();
        store.record(purge).unwrap();

        // Another user's entry: not removable by user-a.
        assert!(!store.remove_entry_for_user("user-a", &other_id).unwrap());
        // A system purge record: not removable even by its author.
        assert!(!store.remove_entry_for_user("user-a", &purge_id).unwrap());
        // Unknown id: nothing removed.
        assert!(!store.remove_entry_for_user("user-a", "no-such-id").unwrap());
        assert_eq!(store.all().len(), 3);

        // The owner's own entry: removed and persisted.
        assert!(store.remove_entry_for_user("user-a", &mine_id).unwrap());
        let remaining = store.all();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|e| e.id != mine_id));
        let reloaded = ActivityStore::load(path.clone());
        assert_eq!(reloaded.all().len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    /// The bulk delete contract (Piece 64): several of the caller's
    /// own entries go in one call; foreign ids, purge records and
    /// unknown ids in the same list are skipped without failing.
    #[test]
    fn remove_entries_for_user_takes_only_own_entries() {
        let (store, path) = temp_store();
        let a = ev("user-a", "query");
        let a_id = a.id.clone();
        let b = ev("user-a", "research");
        let b_id = b.id.clone();
        let other = ev("user-b", "query");
        let other_id = other.id.clone();
        let purge = ev("user-a", ActivityStore::PURGE_KIND);
        let purge_id = purge.id.clone();
        store.record(a).unwrap();
        store.record(b).unwrap();
        store.record(other).unwrap();
        store.record(purge).unwrap();

        let removed = store.remove_entries_for_user(
            "user-a",
            &[
                a_id.clone(),
                b_id.clone(),
                other_id.clone(),
                purge_id.clone(),
                "no-such-id".to_string(),
            ],
        ).unwrap();
        assert_eq!(removed, 2);
        let remaining = store.all();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().any(|e| e.id == other_id));
        assert!(remaining.iter().any(|e| e.id == purge_id));
        // Idempotent.
        assert_eq!(store.remove_entries_for_user("user-a", &[a_id]).unwrap(), 0);
        let reloaded = ActivityStore::load(path.clone());
        assert_eq!(reloaded.all().len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    /// Case/space audit entries are undeletable: not by their author
    /// (single or bulk dashboard delete), not by an admin user-data
    /// purge; the purge count preview excludes them too.
    #[test]
    fn case_and_space_audit_entries_survive_user_deletion() {
        let (store, path) = temp_store();
        let case = ev("user-a", "case");
        let case_id = case.id.clone();
        let space = ev("user-a", "space");
        let space_id = space.id.clone();
        let plain = ev("user-a", "query");
        let plain_id = plain.id.clone();
        store.record(case).unwrap();
        store.record(space).unwrap();
        store.record(plain).unwrap();

        assert!(!store.remove_entry_for_user("user-a", &case_id).unwrap());
        assert_eq!(
            store.remove_entries_for_user("user-a", &[case_id.clone(), space_id.clone()]).unwrap(),
            0
        );
        assert_eq!(store.count_for_user("user-a"), 1);
        assert_eq!(store.remove_for_user("user-a").unwrap(), 1);
        let remaining = store.all();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|e| e.id != plain_id));
        let reloaded = ActivityStore::load(path.clone());
        assert_eq!(reloaded.all().len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remove_ack_failure_leaves_events_in_memory() {
        let store = std::sync::Arc::new(ActivityStore::new());
        store.record(ev("user-a", "query")).unwrap();
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        store.attach_db(handle);
        let s2 = store.clone();
        let t = std::thread::spawn(move || s2.remove_for_user("user-a"));
        let job = rx.critical.blocking_recv().expect("critical job");
        let crate::db::CriticalJob::Write { ack, .. } = job else { panic!("write job") };
        let _ = ack.send(Err("db exploded".to_string()));
        assert!(t.join().unwrap().is_err());
        assert_eq!(store.all().len(), 1, "failed ack must not remove from memory");
    }

    #[test]
    fn record_and_remove_are_serialized_across_ack() {
        let store = std::sync::Arc::new(ActivityStore::new());
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        store.attach_db(handle);
        let s2 = store.clone();
        let rec = std::thread::spawn(move || s2.record(ev("user-a", "query")));
        let job = rx.critical.blocking_recv().expect("record job");
        let crate::db::CriticalJob::Write { ack, .. } = job else { panic!("write job") };
        let s3 = store.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || { let _ = done_tx.send(s3.remove_for_user("user-a")); });
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(rx.critical.try_recv().is_err(), "remove must wait for record ack (store lock held)");
        let _ = ack.send(Ok(()));
        rec.join().unwrap().unwrap();
        // Ack the remove job when it arrives; collect its result.
        let removed = loop {
            if let Ok(job) = rx.critical.try_recv() {
                let crate::db::CriticalJob::Write { ack, .. } = job else { panic!("write job") };
                let _ = ack.send(Ok(()));
            }
            match done_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(r) => break r.unwrap(),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(e) => panic!("remove thread died: {e}"),
            }
        };
        assert_eq!(removed, 1, "remove serialized after record must see the new event");
        assert!(store.all().is_empty());
    }

    #[test]
    fn json_save_failure_surfaces_and_leaves_memory_untouched() {
        let path = std::env::temp_dir().join("no-such-dir-b1b/activity.json");
        let store = ActivityStore::load(path);
        assert!(store.record(ev("user-a", "query")).is_err());
        assert!(store.all().is_empty());
    }

    #[test]
    fn cap_drops_oldest_when_seeded_newest_first_as_pg_loads() {
        // I9: PG restore is ORDER BY created_at DESC (newest
        // first, the in-memory invariant). Seeded that way, the
        // cap must drop the OLDEST normal events, never the newest.
        let (store, path) = temp_store();
        let mut seed: Vec<ActivityEvent> = (0..MAX_EVENTS)
            .rev()
            .map(|i| {
                let mut e = ev("user-a", "query");
                e.title = format!("t{i}");
                e
            })
            .collect();
        let mut audit = ev("admin-1", "case_created");
        audit.title = "audit-oldest".to_string();
        seed.push(audit);
        store.restore(seed);
        let mut fresh = ev("user-a", "query");
        fresh.title = "fresh".to_string();
        store.record(fresh).unwrap();
        let all = store.all();
        assert_eq!(all[0].title, "fresh");
        assert!(!all.iter().any(|e| e.title == "t0"), "oldest normal dropped");
        assert!(all.iter().any(|e| e.title == "t1"), "second-oldest kept");
        assert!(all.iter().any(|e| e.title == format!("t{}", MAX_EVENTS - 1)), "newest kept");
        assert!(all.iter().any(|e| e.title == "audit-oldest"), "audit exempt");
        assert_eq!(all.iter().filter(|e| e.kind == "query").count(), MAX_EVENTS);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cap_exempts_audit_kinds_and_still_caps_normal_activity() {
        let (store, path) = temp_store();
        // Oldest entries are audit records; then a full cap of normal
        // activity on top (newest first, as restore/load provides).
        let mut seed: Vec<ActivityEvent> = (0..MAX_EVENTS).map(|_| ev("user-a", "query")).collect();
        for kind in ["admin_purge", "case_created", "space_member_added", "audit_export"] {
            seed.push(ev("admin-1", kind));
        }
        let audit_ids: Vec<String> = seed[MAX_EVENTS..].iter().map(|e| e.id.clone()).collect();
        store.restore(seed);
        store.record(ev("user-a", "query")).unwrap();
        let all = store.all();
        assert_eq!(all.iter().filter(|e| e.kind == "query").count(), MAX_EVENTS);
        for id in &audit_ids {
            assert!(all.iter().any(|e| &e.id == id), "audit event {id} truncated by cap");
        }
        let reloaded = ActivityStore::load(path.clone());
        assert_eq!(reloaded.all().len(), MAX_EVENTS + audit_ids.len());
        let _ = std::fs::remove_file(&path);
    }
    /// RAM bound: restore (Postgres boot) keeps only the newest
    /// audit window; the full trail stays in the database.
    #[test]
    fn restore_bounds_audit_in_memory() {
        let store = ActivityStore::new();
        let events: Vec<ActivityEvent> = (0..MAX_AUDIT_IN_MEMORY + 5)
            .map(|i| {
                let mut e = ev("u", "case_fee");
                e.title = format!("t{i}");
                e
            })
            .collect();
        store.restore(events);
        let kept = store.all();
        assert_eq!(kept.len(), MAX_AUDIT_IN_MEMORY);
        assert_eq!(kept[0].title, "t0", "newest kept");
    }
}
