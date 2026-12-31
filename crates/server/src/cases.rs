//! Case records (case management Phase 1): parties, hearings and
//! tasks/deadlines as child records of a Workspace (matter). Space
//! roles govern access (enforced in routes); every record carries
//! its `space_id` denormalised for those checks, so a legacy matter
//! with no Space can hold no case records. Persisted like
//! MatterStore: Postgres writer when attached, JSON file otherwise.
//! `next_hearing_at` is derived from hearings, never stored.

use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Party {
    pub id: String,
    pub matter_id: String,
    pub space_id: String,
    pub name: String,
    /// petitioner | respondent | accused | complainant | other
    #[serde(default = "default_party_role")]
    pub role: String,
    #[serde(default)]
    pub advocate: Option<String>,
    #[serde(default)]
    pub contact: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn default_party_role() -> String {
    "other".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hearing {
    pub id: String,
    pub matter_id: String,
    pub space_id: String,
    /// UTC instant, displayed Asia/Kolkata with weekday. Entered or
    /// confirmed by a human; AI may only propose.
    pub hearing_at: DateTime<Utc>,
    /// Court/bench override when it differs from the matter's.
    #[serde(default)]
    pub court: Option<String>,
    #[serde(default)]
    pub bench: Option<String>,
    #[serde(default)]
    pub purpose: String,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub next_date: Option<DateTime<Utc>>,
    /// Vault (user-uploaded) order document; never a corpus doc.
    #[serde(default)]
    pub order_document_id: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaseTask {
    pub id: String,
    pub matter_id: String,
    pub space_id: String,
    pub title: String,
    #[serde(default)]
    pub due_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub assignee_user_id: Option<String>,
    /// open | done
    #[serde(default = "default_task_status")]
    pub status: String,
    #[serde(default = "default_priority")]
    pub priority: String,
    /// task | deadline | limitation. Limitation tasks cannot be
    /// deleted and complete only with a note (enforced below).
    #[serde(default = "default_task_kind")]
    pub kind: String,
    #[serde(default)]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub completion_note: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn default_task_status() -> String {
    "open".to_string()
}
fn default_priority() -> String {
    "normal".to_string()
}
fn default_task_kind() -> String {
    "task".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CaseData {
    #[serde(default)]
    parties: Vec<Party>,
    #[serde(default)]
    hearings: Vec<Hearing>,
    #[serde(default)]
    tasks: Vec<CaseTask>,
}

pub struct CaseStore {
    data: RwLock<CaseData>,
    path: PathBuf,
    /// Postgres writer (RDS), attached by main.rs; when present,
    /// mutations are targeted single-row critical writes (acked),
    /// mirroring MatterStore — never whole-table replaces.
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

impl CaseStore {
    pub fn load(path: PathBuf) -> Self {
        let data: CaseData = crate::json_store::load(&path);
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
            data: RwLock::new(CaseData::default()),
            path: PathBuf::new(),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Replace the in-memory state with rows loaded from Postgres.
    pub fn restore(&self, parties: Vec<Party>, hearings: Vec<Hearing>, tasks: Vec<CaseTask>) {
        *self.data.write().unwrap() = CaseData {
            parties,
            hearings,
            tasks,
        };
    }

    /// Attach the Postgres writer; after this, `save()` writes
    /// through to Postgres and stops touching the JSON file.
    pub fn attach_db(&self, handle: crate::db::DbWriterHandle) {
        let _ = self.db.set(handle);
    }

    /// Critical commit: with Postgres, persist the targeted write
    /// FIRST (acked — Err leaves memory untouched, caller surfaces
    /// it); JSON fallback saves the would-be state, then applies.
    /// Storage failures are prefixed `storage: ` so routes can map
    /// them to 500 instead of the validation errors' 400.
    fn commit(
        &self,
        write: crate::db::DbWrite,
        data: &mut CaseData,
        apply: impl FnOnce(&mut CaseData),
    ) -> Result<(), String> {
        let result: Result<(), String> = if let Some(h) = self.db.get() {
            h.write_critical_sync(write).map(|()| apply(data))
        } else {
            let mut next = data.clone();
            apply(&mut next);
            self.save_json(&next).map(|()| *data = next)
        };
        result.map_err(|e| format!("storage: {e}"))
    }

    fn save_json(&self, data: &CaseData) -> Result<(), String> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec(data).map_err(|e| e.to_string())?;
        crate::json_store::write(&self.path, &bytes, false)
    }

    // ------------------------------------------------------------ parties ---

    pub fn list_parties(&self, matter_id: &str) -> Vec<Party> {
        let mut out: Vec<Party> = self
            .data
            .read()
            .unwrap()
            .parties
            .iter()
            .filter(|p| p.matter_id == matter_id)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        out
    }

    pub fn upsert_party(&self, mut party: Party) -> Result<Party, String> {
        if party.name.trim().is_empty() {
            return Err("party name is required".to_string());
        }
        if !matches!(
            party.role.as_str(),
            "petitioner" | "respondent" | "accused" | "complainant" | "other"
        ) {
            return Err(format!("unknown party role: {}", party.role));
        }
        check_scope(&party.matter_id, &party.space_id)?;
        if party.id.is_empty() {
            party.id = legal_rag_common::new_id();
        }
        party.updated_at = Utc::now();
        let mut data = self.data.write().unwrap();
        if let Some(existing) = data.parties.iter().find(|p| p.id == party.id) {
            check_same_scope(
                &existing.matter_id,
                &existing.space_id,
                &party.matter_id,
                &party.space_id,
            )?;
            party.created_by = existing.created_by.clone();
            party.created_at = existing.created_at;
        }
        let write = crate::db_sql::upsert_party(&party);
        let out = party.clone();
        self.commit(write, &mut data, move |d| {
            match d.parties.iter_mut().find(|p| p.id == party.id) {
                Some(slot) => *slot = party,
                None => d.parties.push(party),
            }
        })?;
        Ok(out)
    }

    pub fn get_party(&self, id: &str) -> Option<Party> {
        self.data.read().unwrap().parties.iter().find(|p| p.id == id).cloned()
    }

    pub fn delete_party(&self, id: &str) -> Result<bool, String> {
        self.delete_from(
            crate::db_sql::delete_party(id),
            |d| &mut d.parties,
            |p: &Party| &p.id,
            id,
        )
    }

    // ----------------------------------------------------------- hearings ---

    pub fn list_hearings(&self, matter_id: &str) -> Vec<Hearing> {
        let mut out: Vec<Hearing> = self
            .data
            .read()
            .unwrap()
            .hearings
            .iter()
            .filter(|h| h.matter_id == matter_id)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.hearing_at.cmp(&b.hearing_at));
        out
    }

    pub fn upsert_hearing(&self, mut hearing: Hearing) -> Result<Hearing, String> {
        check_scope(&hearing.matter_id, &hearing.space_id)?;
        if hearing.id.is_empty() {
            hearing.id = legal_rag_common::new_id();
        }
        hearing.updated_at = Utc::now();
        let mut data = self.data.write().unwrap();
        if let Some(existing) = data.hearings.iter().find(|h| h.id == hearing.id) {
            check_same_scope(
                &existing.matter_id,
                &existing.space_id,
                &hearing.matter_id,
                &hearing.space_id,
            )?;
            hearing.created_by = existing.created_by.clone();
            hearing.created_at = existing.created_at;
        }
        let write = crate::db_sql::upsert_hearing(&hearing);
        let out = hearing.clone();
        self.commit(write, &mut data, move |d| {
            match d.hearings.iter_mut().find(|h| h.id == hearing.id) {
                Some(slot) => *slot = hearing,
                None => d.hearings.push(hearing),
            }
        })?;
        Ok(out)
    }

    pub fn get_hearing(&self, id: &str) -> Option<Hearing> {
        self.data.read().unwrap().hearings.iter().find(|h| h.id == id).cloned()
    }

    /// Every hearing across matters (calendar; routes filter by the
    /// caller's Space membership before showing any of them).
    pub fn all_hearings(&self) -> Vec<Hearing> {
        self.data.read().unwrap().hearings.clone()
    }

    pub fn delete_hearing(&self, id: &str) -> Result<bool, String> {
        self.delete_from(
            crate::db_sql::delete_hearing(id),
            |d| &mut d.hearings,
            |h: &Hearing| &h.id,
            id,
        )
    }

    /// Earliest hearing at or after `now` — the derived
    /// `next_hearing_at`, never typed by hand.
    pub fn next_hearing(&self, matter_id: &str, now: DateTime<Utc>) -> Option<Hearing> {
        self.data
            .read()
            .unwrap()
            .hearings
            .iter()
            .filter(|h| h.matter_id == matter_id && h.hearing_at >= now)
            .min_by(|a, b| a.hearing_at.cmp(&b.hearing_at))
            .cloned()
    }

    // -------------------------------------------------------------- tasks ---

    pub fn list_tasks(&self, matter_id: &str) -> Vec<CaseTask> {
        let mut out: Vec<CaseTask> = self
            .data
            .read()
            .unwrap()
            .tasks
            .iter()
            .filter(|t| t.matter_id == matter_id)
            .cloned()
            .collect();
        // Due soonest first; undated tasks last.
        out.sort_by(|a, b| match (a.due_at, b.due_at) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.created_at.cmp(&b.created_at),
        });
        out
    }

    pub fn upsert_task(&self, mut task: CaseTask) -> Result<CaseTask, String> {
        if task.title.trim().is_empty() {
            return Err("task title is required".to_string());
        }
        if !matches!(task.kind.as_str(), "task" | "deadline" | "limitation") {
            return Err(format!("unknown task kind: {}", task.kind));
        }
        if !matches!(task.status.as_str(), "open" | "done") {
            return Err(format!("unknown task status: {}", task.status));
        }
        check_scope(&task.matter_id, &task.space_id)?;
        // A limitation task completes only with a note saying how it
        // was met; the single write path enforces it, so no caller
        // can bypass the rule.
        if task.kind == "limitation"
            && task.status == "done"
            && task
                .completion_note
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        {
            return Err(
                "a limitation task can be completed only with a completion note".to_string(),
            );
        }
        if task.id.is_empty() {
            task.id = legal_rag_common::new_id();
        }
        task.updated_at = Utc::now();
        if task.status == "done" && task.completed_at.is_none() {
            task.completed_at = Some(task.updated_at);
        }
        let mut data = self.data.write().unwrap();
        if let Some(existing) = data.tasks.iter().find(|t| t.id == task.id) {
            check_same_scope(
                &existing.matter_id,
                &existing.space_id,
                &task.matter_id,
                &task.space_id,
            )?;
            // Reclassifying a limitation task would dodge the
            // delete/note rules; refuse it.
            if existing.kind == "limitation" && task.kind != "limitation" {
                return Err("a limitation task cannot be reclassified".to_string());
            }
            task.created_by = existing.created_by.clone();
            task.created_at = existing.created_at;
        }
        let write = crate::db_sql::upsert_case_task(&task);
        let out = task.clone();
        self.commit(write, &mut data, move |d| {
            match d.tasks.iter_mut().find(|t| t.id == task.id) {
                Some(slot) => *slot = task,
                None => d.tasks.push(task),
            }
        })?;
        Ok(out)
    }

    pub fn get_task(&self, id: &str) -> Option<CaseTask> {
        self.data.read().unwrap().tasks.iter().find(|t| t.id == id).cloned()
    }

    /// Every task across matters (calendar; see `all_hearings`).
    pub fn all_tasks(&self) -> Vec<CaseTask> {
        self.data.read().unwrap().tasks.clone()
    }

    /// Does this matter hold any case child records? Gates unfiling
    /// it from its Space (routes).
    pub fn has_records(&self, matter_id: &str) -> bool {
        let data = self.data.read().unwrap();
        data.parties.iter().any(|p| p.matter_id == matter_id)
            || data.hearings.iter().any(|h| h.matter_id == matter_id)
            || data.tasks.iter().any(|t| t.matter_id == matter_id)
    }

    pub fn delete_task(&self, id: &str) -> Result<bool, String> {
        // Check and remove under one write lock (held across the
        // ack): a concurrent upsert reclassifying the task to
        // limitation must not slip between check and delete.
        let mut data = self.data.write().unwrap();
        match data.tasks.iter().find(|t| t.id == id) {
            Some(t) if t.kind == "limitation" => {
                return Err(
                    "a limitation task cannot be deleted; complete it with a note instead"
                        .to_string(),
                );
            }
            Some(_) => {}
            None => return Ok(false),
        }
        let write = crate::db_sql::delete_case_task(id);
        let id = id.to_string();
        self.commit(write, &mut data, move |d| {
            d.tasks.retain(|t| t.id != id)
        })?;
        Ok(true)
    }

    /// Remove every case record of a matter (matter deletion must
    /// not orphan parties/hearings/tasks in the store).
    pub fn delete_for_matter(&self, matter_id: &str) -> Result<(), String> {
        let mut data = self.data.write().unwrap();
        let any = data.parties.iter().any(|p| p.matter_id == matter_id)
            || data.hearings.iter().any(|h| h.matter_id == matter_id)
            || data.tasks.iter().any(|t| t.matter_id == matter_id);
        if !any {
            return Ok(());
        }
        let write = crate::db_sql::delete_case_records_for_matter(matter_id);
        let matter_id = matter_id.to_string();
        self.commit(write, &mut data, move |d| {
            d.parties.retain(|p| p.matter_id != matter_id);
            d.hearings.retain(|h| h.matter_id != matter_id);
            d.tasks.retain(|t| t.matter_id != matter_id);
        })
    }

    fn delete_from<T>(
        &self,
        write: crate::db::DbWrite,
        pick: impl Fn(&mut CaseData) -> &mut Vec<T>,
        id_of: impl Fn(&T) -> &String,
        id: &str,
    ) -> Result<bool, String> {
        let mut data = self.data.write().unwrap();
        if !pick(&mut data).iter().any(|r| id_of(r) == id) {
            return Ok(false);
        }
        let id = id.to_string();
        self.commit(write, &mut data, move |d| {
            pick(d).retain(|r| id_of(r) != &id)
        })?;
        Ok(true)
    }
}

/// An existing record's matter and Space are immutable: matching by
/// id alone must never move a record across matters/Spaces (which
/// would also cross the Space-role boundary governing it).
fn check_same_scope(
    existing_matter_id: &str,
    existing_space_id: &str,
    matter_id: &str,
    space_id: &str,
) -> Result<(), String> {
    if existing_matter_id != matter_id || existing_space_id != space_id {
        return Err("a case record cannot be moved to another matter or Space".to_string());
    }
    Ok(())
}

/// Case data requires a Space: a record with no matter or no space
/// is refused here, so legacy spaceless matters can never acquire
/// case records through the store.
fn check_scope(matter_id: &str, space_id: &str) -> Result<(), String> {
    if matter_id.trim().is_empty() {
        return Err("matter_id is required".to_string());
    }
    if space_id.trim().is_empty() {
        return Err("case records require a Space".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ts(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2027, 1, day, 10, 0, 0).unwrap()
    }

    fn temp_store() -> (CaseStore, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "cases-test-{}-{}.json",
            std::process::id(),
            legal_rag_common::new_id()
        ));
        let _ = std::fs::remove_file(&path);
        (CaseStore::load(path.clone()), path)
    }

    fn hearing(id: &str, matter_id: &str, at: DateTime<Utc>) -> Hearing {
        Hearing {
            id: id.to_string(),
            matter_id: matter_id.to_string(),
            space_id: "space-1".to_string(),
            hearing_at: at,
            court: None,
            bench: None,
            purpose: String::new(),
            outcome: None,
            next_date: None,
            order_document_id: None,
            created_by: "user-1".to_string(),
            created_at: ts(1),
            updated_at: ts(1),
        }
    }

    fn task(id: &str, kind: &str) -> CaseTask {
        CaseTask {
            id: id.to_string(),
            matter_id: "m-1".to_string(),
            space_id: "space-1".to_string(),
            title: "File reply".to_string(),
            due_at: Some(ts(20)),
            assignee_user_id: None,
            status: "open".to_string(),
            priority: "normal".to_string(),
            kind: kind.to_string(),
            completed_at: None,
            completion_note: None,
            created_by: "user-1".to_string(),
            created_at: ts(1),
            updated_at: ts(1),
        }
    }

    #[test]
    fn next_hearing_picks_earliest_future() {
        let (store, path) = temp_store();
        store.upsert_hearing(hearing("h-past", "m-1", ts(2))).unwrap();
        store.upsert_hearing(hearing("h-later", "m-1", ts(15))).unwrap();
        store.upsert_hearing(hearing("h-next", "m-1", ts(9))).unwrap();
        store.upsert_hearing(hearing("h-other", "m-2", ts(5))).unwrap();

        let next = store.next_hearing("m-1", ts(3)).expect("a future hearing");
        assert_eq!(next.id, "h-next");
        // All hearings in the past: no next hearing, never a stale one.
        assert!(store.next_hearing("m-1", ts(16)).is_none());
        assert!(store.next_hearing("m-none", ts(3)).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn next_hearing_includes_hearing_exactly_now() {
        let (store, path) = temp_store();
        store.upsert_hearing(hearing("h-now", "m-1", ts(9))).unwrap();
        store.upsert_hearing(hearing("h-later", "m-1", ts(15))).unwrap();

        // At exactly `now` the hearing is still the next one (>=).
        let next = store.next_hearing("m-1", ts(9)).expect("hearing at now");
        assert_eq!(next.id, "h-now");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn upsert_cannot_move_records_or_rewrite_creator() {
        let (store, path) = temp_store();
        let party = Party {
            id: "p-1".to_string(),
            matter_id: "m-1".to_string(),
            space_id: "space-1".to_string(),
            name: "Rao".to_string(),
            role: "petitioner".to_string(),
            advocate: None,
            contact: None,
            created_by: "user-1".to_string(),
            created_at: ts(1),
            updated_at: ts(1),
        };
        store.upsert_party(party.clone()).unwrap();
        store.upsert_hearing(hearing("h-1", "m-1", ts(9))).unwrap();
        store.upsert_task(task("t-1", "task")).unwrap();

        // Moving any record to another matter or Space is refused.
        let mut moved = party.clone();
        moved.matter_id = "m-2".to_string();
        assert!(store.upsert_party(moved).is_err());
        let mut moved = party.clone();
        moved.space_id = "space-2".to_string();
        assert!(store.upsert_party(moved).is_err());

        let mut moved = hearing("h-1", "m-2", ts(9));
        assert!(store.upsert_hearing(moved.clone()).is_err());
        moved.matter_id = "m-1".to_string();
        moved.space_id = "space-2".to_string();
        assert!(store.upsert_hearing(moved).is_err());

        let mut moved = task("t-1", "task");
        moved.matter_id = "m-2".to_string();
        assert!(store.upsert_task(moved.clone()).is_err());
        moved.matter_id = "m-1".to_string();
        moved.space_id = "space-2".to_string();
        assert!(store.upsert_task(moved).is_err());

        // Nothing moved.
        assert_eq!(store.list_parties("m-1").len(), 1);
        assert_eq!(store.list_hearings("m-1").len(), 1);
        assert_eq!(store.list_tasks("m-1").len(), 1);
        assert!(store.list_parties("m-2").is_empty());
        assert!(store.list_hearings("m-2").is_empty());
        assert!(store.list_tasks("m-2").is_empty());

        // A same-scope update by someone else keeps the original creator.
        let mut edit = party;
        edit.name = "Rao (amended)".to_string();
        edit.created_by = "user-2".to_string();
        assert_eq!(store.upsert_party(edit).unwrap().created_by, "user-1");

        let mut edit = hearing("h-1", "m-1", ts(10));
        edit.created_by = "user-2".to_string();
        assert_eq!(store.upsert_hearing(edit).unwrap().created_by, "user-1");

        let mut edit = task("t-1", "task");
        edit.title = "File amended reply".to_string();
        edit.created_by = "user-2".to_string();
        assert_eq!(store.upsert_task(edit).unwrap().created_by, "user-1");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn limitation_task_delete_refused() {
        let (store, path) = temp_store();
        store.upsert_task(task("t-lim", "limitation")).unwrap();
        store.upsert_task(task("t-plain", "task")).unwrap();

        assert!(store.delete_task("t-lim").is_err());
        assert_eq!(store.list_tasks("m-1").len(), 2, "refused delete keeps the task");
        assert_eq!(store.delete_task("t-plain"), Ok(true));
        assert_eq!(store.delete_task("t-missing"), Ok(false));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn task_completion_requires_note_for_limitation() {
        let (store, path) = temp_store();
        store.upsert_task(task("t-lim", "limitation")).unwrap();
        store.upsert_task(task("t-plain", "task")).unwrap();

        // Completing a limitation task with no note (or a blank one)
        // is refused and leaves it open.
        let mut done = task("t-lim", "limitation");
        done.status = "done".to_string();
        assert!(store.upsert_task(done.clone()).is_err());
        done.completion_note = Some("   ".to_string());
        assert!(store.upsert_task(done.clone()).is_err());
        assert_eq!(store.list_tasks("m-1")[0].status, "open");

        done.completion_note = Some("Filed on 2027-01-10, diary no. 42".to_string());
        let saved = store.upsert_task(done).unwrap();
        assert_eq!(saved.status, "done");

        // Ordinary tasks complete without a note.
        let mut plain = task("t-plain", "task");
        plain.status = "done".to_string();
        assert!(store.upsert_task(plain).is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parties_hearings_tasks_round_trip_through_json() {
        let (store, path) = temp_store();
        let party = Party {
            id: "p-1".to_string(),
            matter_id: "m-1".to_string(),
            space_id: "space-1".to_string(),
            name: "Rao".to_string(),
            role: "petitioner".to_string(),
            advocate: None,
            contact: None,
            created_by: "user-1".to_string(),
            created_at: ts(1),
            updated_at: ts(1),
        };
        store.upsert_party(party).unwrap();
        store.upsert_hearing(hearing("h-1", "m-1", ts(9))).unwrap();
        store.upsert_task(task("t-1", "deadline")).unwrap();

        let reloaded = CaseStore::load(path.clone());
        assert_eq!(reloaded.list_parties("m-1")[0].name, "Rao");
        assert_eq!(reloaded.list_hearings("m-1")[0].id, "h-1");
        assert_eq!(reloaded.list_tasks("m-1")[0].kind, "deadline");
        assert!(reloaded.list_parties("m-other").is_empty());

        assert_eq!(reloaded.delete_party("p-1"), Ok(true));
        assert_eq!(reloaded.delete_hearing("h-1"), Ok(true));
        assert!(reloaded.list_parties("m-1").is_empty());
        assert!(reloaded.list_hearings("m-1").is_empty());
        let _ = std::fs::remove_file(&path);
    }

    /// One edit = one targeted row write on the critical lane;
    /// a failed ack leaves memory untouched.
    #[test]
    fn single_edit_writes_one_row_and_ack_failure_keeps_memory() {
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        let store = std::sync::Arc::new(CaseStore::new());
        store.attach_db(handle);
        let s2 = store.clone();
        let t = std::thread::spawn(move || s2.upsert_task(task("t-1", "task")));
        let job = rx.critical.blocking_recv().expect("critical job");
        let crate::db::CriticalJob::Write { write, ack } = job else {
            panic!("expected write job");
        };
        match &write {
            crate::db::DbWrite::Sql { sql, .. } => {
                assert!(sql.contains("INSERT INTO case_tasks"), "{sql}");
                assert!(!sql.contains("DELETE"), "no whole-table replace: {sql}");
            }
            other => panic!("expected single-row sql, got {other:?}"),
        }
        assert!(rx.critical.try_recv().is_err(), "exactly one write");
        let _ = ack.send(Err("db exploded".to_string()));
        let err = t.join().unwrap().unwrap_err();
        assert!(err.starts_with("storage: "), "{err}");
        assert!(store.list_tasks("m-1").is_empty(), "failed ack must not apply in memory");
    }

    #[test]
    fn json_save_failure_leaves_memory_untouched() {
        let path = std::env::temp_dir().join("no-such-dir-b1b/cases.json");
        let store = CaseStore::load(path);
        assert!(store.upsert_task(task("t-1", "task")).is_err());
        assert!(store.list_tasks("m-1").is_empty());
    }
}
