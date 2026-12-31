//! Case records (case management Phase 1), clients (Phase 2) and
//! fee entries (Phase 3):
//! parties, hearings and tasks/deadlines as child records of a
//! Workspace (matter); clients as Space-scoped records linked from
//! matters (`matters.client_id`, one client, many matters). Space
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

/// A client of the practice (Phase 2). Scoped to one Space — the
/// firm/chamber — never to a single matter and never world-visible:
/// viewer reads, editor writes, owner deletes (routes enforce).
/// Matter.client free text stays until a matter is linked here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Client {
    pub id: String,
    pub space_id: String,
    pub name: String,
    /// individual | company
    #[serde(default = "default_client_kind")]
    pub kind: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn default_client_kind() -> String {
    "individual".to_string()
}

/// A fee / expense / time entry on a case (Phase 3). Money is
/// integer paise, never a float; negative amounts are refused at
/// the store write path (and by the DB CHECK). A time entry's
/// `amount_paise` is derived server-side from minutes x hourly
/// rate — the caller's amount is never trusted. Access is owner /
/// granted-editor only (routes, `spaces::fee_access`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeeEntry {
    pub id: String,
    pub matter_id: String,
    pub space_id: String,
    /// fee | expense | time
    #[serde(default = "default_fee_kind")]
    pub kind: String,
    pub amount_paise: i64,
    #[serde(default)]
    pub description: String,
    pub entry_date: DateTime<Utc>,
    #[serde(default = "default_true")]
    pub billable: bool,
    /// Set when invoiced (Task 13); an invoiced entry's money
    /// fields are immutable and it cannot be deleted.
    #[serde(default)]
    pub invoice_id: Option<String>,
    /// Time entries only: minutes worked and hourly rate in paise.
    #[serde(default)]
    pub minutes: Option<i64>,
    #[serde(default)]
    pub rate_paise_per_hour: Option<i64>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn default_fee_kind() -> String {
    "fee".to_string()
}
fn default_true() -> bool {
    true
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
    /// The hearing record `next_date` created (maintained by
    /// `upsert_hearing`): correcting `next_date` moves this record,
    /// clearing it removes it. Never set by clients.
    #[serde(default)]
    pub next_hearing_id: Option<String>,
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
    #[serde(default)]
    clients: Vec<Client>,
    #[serde(default)]
    fee_entries: Vec<FeeEntry>,
}

pub struct CaseStore {
    data: RwLock<CaseData>,
    /// One lock around case mutations plus matter/Space deletion
    /// (routes hold it): a create can never land after the cascade
    /// that was supposed to remove it, and an optimistic-locking
    /// check-then-write is atomic within the process.
    mutation_lock: std::sync::Mutex<()>,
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
            mutation_lock: std::sync::Mutex::new(()),
            path,
            db: std::sync::OnceLock::new(),
        }
    }

    /// Empty store (no file backing); used with [`Self::restore`]
    /// when the state comes from Postgres.
    pub fn new() -> Self {
        Self {
            data: RwLock::new(CaseData::default()),
            mutation_lock: std::sync::Mutex::new(()),
            path: PathBuf::new(),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Replace the in-memory state with rows loaded from Postgres.
    pub fn restore(
        &self,
        parties: Vec<Party>,
        hearings: Vec<Hearing>,
        tasks: Vec<CaseTask>,
        clients: Vec<Client>,
        fee_entries: Vec<FeeEntry>,
    ) {
        *self.data.write().unwrap() = CaseData {
            parties,
            hearings,
            tasks,
            clients,
            fee_entries,
        };
    }

    /// Hold across a case mutation (or matter/Space deletion) in
    /// routes; see `mutation_lock`.
    pub fn mutation_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        // Poison recovery: one panicking mutation must not wedge
        // every later case write behind a poisoned lock.
        self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every party across matters (practice list grouping; routes
    /// filter by Space membership before showing any of them).
    pub fn all_parties(&self) -> Vec<Party> {
        self.data.read().unwrap().parties.clone()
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
        party.name = party.name.trim().to_string();
        party.advocate = clean_opt(party.advocate);
        party.contact = clean_opt(party.contact);
        if party.name.is_empty() {
            return Err("party name is required".to_string());
        }
        check_len("party name", &party.name, 500)?;
        check_len_opt("advocate", &party.advocate, 500)?;
        check_len_opt("contact", &party.contact, 500)?;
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
        hearing.purpose = hearing.purpose.trim().to_string();
        hearing.court = clean_opt(hearing.court);
        hearing.bench = clean_opt(hearing.bench);
        hearing.outcome = clean_opt(hearing.outcome);
        check_scope(&hearing.matter_id, &hearing.space_id)?;
        check_date("hearing_at", hearing.hearing_at)?;
        check_len("purpose", &hearing.purpose, 500)?;
        check_len_opt("court", &hearing.court, 500)?;
        check_len_opt("bench", &hearing.bench, 500)?;
        check_len_opt("outcome", &hearing.outcome, 5000)?;
        if let Some(next) = hearing.next_date {
            check_date("next_date", next)?;
            if next <= hearing.hearing_at {
                return Err("next_date must be after hearing_at".to_string());
            }
        }
        if hearing.id.is_empty() {
            hearing.id = legal_rag_common::new_id();
        }
        let now = Utc::now();
        hearing.updated_at = now;
        let mut data = self.data.write().unwrap();
        let existing_hearing = data.hearings.iter().find(|h| h.id == hearing.id).cloned();
        if let Some(existing) = &existing_hearing {
            check_same_scope(
                &existing.matter_id,
                &existing.space_id,
                &hearing.matter_id,
                &hearing.space_id,
            )?;
            hearing.created_by = existing.created_by.clone();
            hearing.created_at = existing.created_at;
            if hearing.next_hearing_id.is_none() {
                hearing.next_hearing_id = existing.next_hearing_id.clone();
            }
        }
        if hearing.next_hearing_id.as_deref() == Some(hearing.id.as_str()) {
            hearing.next_hearing_id = None;
        }
        // Only a changed next_date re-syncs the linked hearing: an
        // unrelated parent edit must not revert a direct edit of
        // the child's date (C1) or resurrect a removed link.
        let next_changed = existing_hearing.as_ref().map(|e| e.next_date)
            != Some(hearing.next_date);
        // Sync the linked next hearing in the same commit: the
        // calendar, reminders and next-hearing read hearing records
        // only, so a next_date with no record is a dead end and a
        // corrected next_date must move its record, not strand the
        // wrong date. A linked hearing that already has an outcome
        // is history: it stays, and a fresh record takes the link.
        let mut extra_upserts: Vec<Hearing> = Vec::new();
        let mut deletes: Vec<String> = Vec::new();
        if next_changed {
            match hearing.next_date {
                Some(next) => {
                    let linked = hearing.next_hearing_id.as_ref().and_then(|lid| {
                        data.hearings.iter().find(|h| {
                            &h.id == lid
                                && h.matter_id == hearing.matter_id
                                && h.space_id == hearing.space_id
                        }).cloned()
                    });
                    match linked {
                        Some(mut linked) if linked.outcome.is_none() => {
                            linked.hearing_at = next;
                            linked.updated_at = now;
                            hearing.next_hearing_id = Some(linked.id.clone());
                            extra_upserts.push(linked);
                        }
                        _ => {
                            // Adopt a standalone hearing already at that
                            // instant (the old browser flow created one)
                            // unless another hearing already links it.
                            // Legacy-looking only: the old browser flow
                            // created a bare copy (parent purpose or
                            // "Hearing", same court/bench, no outcome,
                            // next date or order document). A real
                            // hearing at the same instant is never
                            // adopted (and so never deleted by a clear).
                            let adopt = data.hearings.iter().find(|h| {
                                h.id != hearing.id
                                    && h.matter_id == hearing.matter_id
                                    && h.space_id == hearing.space_id
                                    && h.hearing_at == next
                                    && h.outcome.is_none()
                                    && h.next_date.is_none()
                                    && h.order_document_id.is_none()
                                    && h.court == hearing.court
                                    && h.bench == hearing.bench
                                    && (h.purpose == hearing.purpose
                                        || h.purpose == "Hearing")
                                    && !data.hearings.iter().any(|p| {
                                        p.id != hearing.id
                                            && p.next_hearing_id.as_deref() == Some(h.id.as_str())
                                    })
                            }).map(|h| h.id.clone());
                            match adopt {
                                Some(id) => hearing.next_hearing_id = Some(id),
                                None => {
                                    let child = Hearing {
                                        id: legal_rag_common::new_id(),
                                        matter_id: hearing.matter_id.clone(),
                                        space_id: hearing.space_id.clone(),
                                        hearing_at: next,
                                        court: hearing.court.clone(),
                                        bench: hearing.bench.clone(),
                                        purpose: if hearing.purpose.trim().is_empty() {
                                            "Hearing".to_string()
                                        } else {
                                            hearing.purpose.clone()
                                        },
                                        outcome: None,
                                        next_date: None,
                                        next_hearing_id: None,
                                        order_document_id: None,
                                        created_by: hearing.created_by.clone(),
                                        created_at: now,
                                        updated_at: now,
                                    };
                                    hearing.next_hearing_id = Some(child.id.clone());
                                    extra_upserts.push(child);
                                }
                            }
                        }
                    }
                }
                None => {
                    if let Some(lid) = hearing.next_hearing_id.take() {
                        if let Some(child) = data.hearings.iter().find(|h| {
                            h.id == lid
                                && h.matter_id == hearing.matter_id
                                && h.space_id == hearing.space_id
                        }) {
                            // Clearing deletes the linked hearing, so it
                            // refuses when that hearing has acquired its
                            // own data (next date, order document,
                            // outcome, or edits diverging from the
                            // parent copy) instead of destroying it.
                            let own_data = child.next_date.is_some()
                                || child.order_document_id.is_some()
                                || child.outcome.is_some()
                                || child.court != hearing.court
                                || child.bench != hearing.bench
                                || (child.purpose != hearing.purpose
                                    && child.purpose != "Hearing");
                            if own_data {
                                return Err(
                                    "the linked next hearing has its own details (next date, order document, outcome or edits) and cannot be removed by clearing the next date — edit or delete that hearing itself"
                                        .to_string(),
                                );
                            }
                            deletes.push(lid);
                        }
                    }
                }
            }
        }
        // Direct edit of a linked child's date: the parent's
        // next_date follows in the same commit (C1).
        if let Some(existing) = &existing_hearing {
            if hearing.hearing_at != existing.hearing_at {
                for parent in data.hearings.iter().filter(|h| {
                    h.id != hearing.id
                        && h.next_hearing_id.as_deref() == Some(hearing.id.as_str())
                        && h.next_date != Some(hearing.hearing_at)
                }) {
                    if hearing.hearing_at <= parent.hearing_at {
                        return Err(
                            "next_date must be after the parent hearing".to_string(),
                        );
                    }
                    let mut parent = parent.clone();
                    parent.next_date = Some(hearing.hearing_at);
                    parent.updated_at = now;
                    extra_upserts.push(parent);
                }
            }
        }
        // One row, one upsert per commit even if a hearing is both
        // a linked child and a parent in a chain.
        extra_upserts.sort_by(|a, b| a.id.cmp(&b.id));
        extra_upserts.dedup_by(|a, b| a.id == b.id);
        let mut writes = vec![crate::db_sql::upsert_hearing(&hearing)];
        writes.extend(extra_upserts.iter().map(crate::db_sql::upsert_hearing));
        writes.extend(deletes.iter().map(|id| crate::db_sql::delete_hearing(id)));
        let write = if writes.len() == 1 {
            writes.pop().unwrap()
        } else {
            crate::db::DbWrite::Batch(writes)
        };
        let out = hearing.clone();
        self.commit(write, &mut data, move |d| {
            for rec in std::iter::once(hearing).chain(extra_upserts) {
                match d.hearings.iter_mut().find(|h| h.id == rec.id) {
                    Some(slot) => *slot = rec,
                    None => d.hearings.push(rec),
                }
            }
            d.hearings.retain(|h| !deletes.contains(&h.id));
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
        let mut data = self.data.write().unwrap();
        if !data.hearings.iter().any(|h| h.id == id) {
            return Ok(false);
        }
        // Deleting a linked next hearing clears the parent's
        // next_date too, in the same commit: the parent must not
        // keep advertising a date whose record is gone.
        let now = Utc::now();
        let parents: Vec<Hearing> = data.hearings.iter()
            .filter(|h| h.next_hearing_id.as_deref() == Some(id))
            .map(|h| {
                let mut p = h.clone();
                p.next_date = None;
                p.next_hearing_id = None;
                p.updated_at = now;
                p
            })
            .collect();
        let mut writes: Vec<crate::db::DbWrite> =
            parents.iter().map(crate::db_sql::upsert_hearing).collect();
        writes.push(crate::db_sql::delete_hearing(id));
        let write = if writes.len() == 1 {
            writes.pop().unwrap()
        } else {
            crate::db::DbWrite::Batch(writes)
        };
        let id = id.to_string();
        self.commit(write, &mut data, move |d| {
            for p in parents {
                if let Some(slot) = d.hearings.iter_mut().find(|h| h.id == p.id) {
                    *slot = p;
                }
            }
            d.hearings.retain(|h| h.id != id);
        })?;
        Ok(true)
    }

    // ---------------------------------------------------------------- tasks ---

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
        task.title = task.title.trim().to_string();
        task.completion_note = clean_opt(task.completion_note);
        if task.title.is_empty() {
            return Err("task title is required".to_string());
        }
        if !matches!(task.kind.as_str(), "task" | "deadline" | "limitation") {
            return Err(format!("unknown task kind: {}", task.kind));
        }
        if !matches!(task.status.as_str(), "open" | "done") {
            return Err(format!("unknown task status: {}", task.status));
        }
        if !matches!(task.priority.as_str(), "low" | "normal" | "high") {
            return Err(format!("unknown task priority: {}", task.priority));
        }
        check_len("task title", &task.title, 500)?;
        check_len_opt("completion note", &task.completion_note, 5000)?;
        if let Some(due) = task.due_at {
            check_date("due_at", due)?;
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
            || data.fee_entries.iter().any(|f| f.matter_id == matter_id)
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
            || data.tasks.iter().any(|t| t.matter_id == matter_id)
            || data.fee_entries.iter().any(|f| f.matter_id == matter_id);
        if !any {
            return Ok(());
        }
        let write = crate::db_sql::delete_case_records_for_matter(matter_id);
        let matter_id = matter_id.to_string();
        self.commit(write, &mut data, move |d| {
            d.parties.retain(|p| p.matter_id != matter_id);
            d.hearings.retain(|h| h.matter_id != matter_id);
            d.tasks.retain(|t| t.matter_id != matter_id);
            d.fee_entries.retain(|f| f.matter_id != matter_id);
        })
    }

    // ------------------------------------------------------------ clients ---

    /// Every client across Spaces (routes filter by the caller's
    /// Space membership before showing any of them), name order.
    pub fn list_clients(&self) -> Vec<Client> {
        let mut out = self.data.read().unwrap().clients.clone();
        out.sort_by(|a, b| {
            a.name.to_lowercase().cmp(&b.name.to_lowercase())
                .then(a.created_at.cmp(&b.created_at))
        });
        out
    }

    pub fn get_client(&self, id: &str) -> Option<Client> {
        self.data.read().unwrap().clients.iter().find(|c| c.id == id).cloned()
    }

    /// Does this Space hold any clients? Gates Space deletion
    /// (routes): deleting the Space would orphan client records.
    pub fn has_clients_in_space(&self, space_id: &str) -> bool {
        self.data.read().unwrap().clients.iter().any(|c| c.space_id == space_id)
    }

    pub fn upsert_client(&self, mut client: Client) -> Result<Client, String> {
        client.name = client.name.trim().to_string();
        client.email = clean_opt(client.email);
        client.phone = clean_opt(client.phone);
        client.address = clean_opt(client.address);
        client.notes = clean_opt(client.notes);
        if client.name.is_empty() {
            return Err("client name is required".to_string());
        }
        if client.space_id.trim().is_empty() {
            return Err("clients require a Space".to_string());
        }
        if !matches!(client.kind.as_str(), "individual" | "company") {
            return Err(format!("unknown client kind: {}", client.kind));
        }
        check_len("client name", &client.name, 500)?;
        check_len_opt("email", &client.email, 500)?;
        check_len_opt("phone", &client.phone, 50)?;
        check_len_opt("address", &client.address, 2000)?;
        check_len_opt("notes", &client.notes, 5000)?;
        if let Some(email) = &client.email {
            let mut parts = email.split('@');
            let shape_ok = matches!((parts.next(), parts.next(), parts.next()),
                (Some(local), Some(domain), None)
                    if !local.is_empty() && domain.contains('.')
                        && !domain.starts_with('.') && !domain.ends_with('.'))
                && !email.chars().any(char::is_whitespace);
            if !shape_ok {
                return Err("email is not a valid email address".to_string());
            }
        }
        if let Some(phone) = &client.phone {
            if !phone.chars().all(|c| c.is_ascii_digit() || "+-() ".contains(c)) {
                return Err("phone may contain only digits, spaces and + - ( )".to_string());
            }
        }
        if client.id.is_empty() {
            client.id = legal_rag_common::new_id();
        }
        client.updated_at = Utc::now();
        let mut data = self.data.write().unwrap();
        if let Some(existing) = data.clients.iter().find(|c| c.id == client.id) {
            // A client's Space is immutable: moving it would cross
            // the Space-role boundary governing it (and its matters).
            if existing.space_id != client.space_id {
                return Err("a client cannot be moved to another Space".to_string());
            }
            client.created_by = existing.created_by.clone();
            client.created_at = existing.created_at;
        }
        let write = crate::db_sql::upsert_client(&client);
        let out = client.clone();
        self.commit(write, &mut data, move |d| {
            match d.clients.iter_mut().find(|c| c.id == client.id) {
                Some(slot) => *slot = client,
                None => d.clients.push(client),
            }
        })?;
        Ok(out)
    }

    /// Delete a client. `linked_matters` is the count of matters
    /// whose `client_id` names it, computed by the caller under the
    /// mutation lock (the store does not own matters): any link
    /// refuses the delete, so a matter never points at a gone
    /// client. Unlink first (matter PATCH `client_id: null`).
    pub fn delete_client(&self, id: &str, linked_matters: usize) -> Result<bool, String> {
        if linked_matters > 0 {
            return Err(format!(
                "this client is linked to {linked_matters} workspace(s) — unlink them before deleting the client"
            ));
        }
        self.delete_from(
            crate::db_sql::delete_client(id),
            |d| &mut d.clients,
            |c: &Client| &c.id,
            id,
        )
    }

    // -------------------------------------------------------- fee entries ---

    pub fn list_fee_entries(&self, matter_id: &str) -> Vec<FeeEntry> {
        let mut out: Vec<FeeEntry> = self
            .data
            .read()
            .unwrap()
            .fee_entries
            .iter()
            .filter(|f| f.matter_id == matter_id)
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            a.entry_date.cmp(&b.entry_date).then(a.created_at.cmp(&b.created_at))
        });
        out
    }

    pub fn get_fee_entry(&self, id: &str) -> Option<FeeEntry> {
        self.data.read().unwrap().fee_entries.iter().find(|f| f.id == id).cloned()
    }

    pub fn upsert_fee_entry(&self, mut fee: FeeEntry) -> Result<FeeEntry, String> {
        fee.description = fee.description.trim().to_string();
        if !matches!(fee.kind.as_str(), "fee" | "expense" | "time") {
            return Err(format!("unknown fee entry kind: {}", fee.kind));
        }
        check_scope(&fee.matter_id, &fee.space_id)?;
        check_date("entry_date", fee.entry_date)?;
        check_len("description", &fee.description, 2000)?;
        if fee.kind == "time" {
            // Derived, never caller-supplied: minutes x rate / 60
            // in exact integer arithmetic (i128 headroom), half-up
            // to the paise when it does not divide evenly.
            let minutes = fee.minutes.filter(|m| *m > 0).ok_or(
                "a time entry needs minutes greater than zero".to_string(),
            )?;
            let rate = fee.rate_paise_per_hour.filter(|r| *r > 0).ok_or(
                "a time entry needs a rate_paise_per_hour greater than zero"
                    .to_string(),
            )?;
            if minutes > 60 * 24 * 366 {
                return Err("minutes is implausibly large for one time entry".to_string());
            }
            let amount = (minutes as i128 * rate as i128 + 30) / 60;
            fee.amount_paise = i64::try_from(amount)
                .map_err(|_| "time entry amount is too large".to_string())?;
        } else {
            if fee.minutes.is_some() || fee.rate_paise_per_hour.is_some() {
                return Err(
                    "minutes and rate_paise_per_hour apply only to time entries"
                        .to_string(),
                );
            }
            if fee.amount_paise < 0 {
                return Err("amount_paise cannot be negative".to_string());
            }
        }
        if fee.id.is_empty() {
            fee.id = legal_rag_common::new_id();
        }
        fee.updated_at = Utc::now();
        let mut data = self.data.write().unwrap();
        match data.fee_entries.iter().find(|f| f.id == fee.id) {
            Some(existing) => {
                check_same_scope(
                    &existing.matter_id,
                    &existing.space_id,
                    &fee.matter_id,
                    &fee.space_id,
                )?;
                // An invoiced entry's money is locked: changing it
                // would silently rewrite the invoice total. The
                // description may still be corrected.
                if existing.invoice_id.is_some()
                    && (fee.kind != existing.kind
                        || fee.amount_paise != existing.amount_paise
                        || fee.minutes != existing.minutes
                        || fee.rate_paise_per_hour != existing.rate_paise_per_hour
                        || fee.billable != existing.billable
                        || fee.entry_date != existing.entry_date)
                {
                    return Err(
                        "this fee entry is on an invoice and its amount cannot be                          changed — void or adjust the invoice instead"
                            .to_string(),
                    );
                }
                fee.invoice_id = existing.invoice_id.clone();
                fee.created_by = existing.created_by.clone();
                fee.created_at = existing.created_at;
            }
            // New entries are never born invoiced; Task 13 links
            // them explicitly.
            None => fee.invoice_id = None,
        }
        let write = crate::db_sql::upsert_fee_entry(&fee);
        let out = fee.clone();
        self.commit(write, &mut data, move |d| {
            match d.fee_entries.iter_mut().find(|f| f.id == fee.id) {
                Some(slot) => *slot = fee,
                None => d.fee_entries.push(fee),
            }
        })?;
        Ok(out)
    }

    pub fn delete_fee_entry(&self, id: &str) -> Result<bool, String> {
        let mut data = self.data.write().unwrap();
        match data.fee_entries.iter().find(|f| f.id == id) {
            Some(f) if f.invoice_id.is_some() => {
                return Err(
                    "this fee entry is on an invoice and cannot be deleted"
                        .to_string(),
                );
            }
            Some(_) => {}
            None => return Ok(false),
        }
        let write = crate::db_sql::delete_fee_entry(id);
        let id = id.to_string();
        self.commit(write, &mut data, move |d| {
            d.fee_entries.retain(|f| f.id != id)
        })?;
        Ok(true)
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

fn clean_opt(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn check_len(field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.chars().count() > max {
        return Err(format!("{field} is too long (max {max} characters)"));
    }
    Ok(())
}

fn check_len_opt(field: &str, value: &Option<String>, max: usize) -> Result<(), String> {
    match value {
        Some(v) => check_len(field, v, max),
        None => Ok(()),
    }
}

/// Case dates are human-entered court dates: a year outside
/// 1900..=2100 is a typo (or a millisecond epoch), never a date
/// worth reminding on.
fn check_date(field: &str, value: DateTime<Utc>) -> Result<(), String> {
    use chrono::Datelike;
    if !(1900..=2100).contains(&value.year()) {
        return Err(format!("{field} is not a sane date"));
    }
    Ok(())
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
            next_hearing_id: None,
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

    /// Wave C #2: a hearing's next_date is a real linked hearing,
    /// maintained by the store: created on save, moved (not
    /// duplicated) when the next date is corrected, removed when
    /// the next date is cleared.
    #[test]
    fn next_date_creates_moves_and_clears_linked_hearing() {
        let store = CaseStore::new();
        let mut h = hearing("h-1", "m-1", ts(9));
        h.purpose = "Arguments".to_string();
        h.next_date = Some(ts(20));
        let saved = store.upsert_hearing(h).unwrap();
        let all = store.list_hearings("m-1");
        assert_eq!(all.len(), 2, "next_date must create the next hearing: {all:?}");
        let linked = all.iter().find(|x| x.id != "h-1").unwrap().clone();
        assert_eq!(linked.hearing_at, ts(20));
        assert_eq!(saved.next_hearing_id.as_deref(), Some(linked.id.as_str()));

        // Adjourned: correcting the next date moves the same record;
        // the wrong date must not survive as a hearing.
        let mut edit = saved.clone();
        edit.next_date = Some(ts(25));
        store.upsert_hearing(edit).unwrap();
        let all = store.list_hearings("m-1");
        assert_eq!(all.len(), 2, "correction must not duplicate: {all:?}");
        assert!(all.iter().all(|x| x.hearing_at != ts(20)), "wrong date alive: {all:?}");
        assert_eq!(store.get_hearing(&linked.id).unwrap().hearing_at, ts(25));

        // Clearing the next date removes the linked hearing.
        let mut edit = store.get_hearing("h-1").unwrap();
        edit.next_date = None;
        let saved = store.upsert_hearing(edit).unwrap();
        assert_eq!(saved.next_hearing_id, None);
        assert_eq!(store.list_hearings("m-1").len(), 1);
    }

    #[test]
    fn next_date_adopts_existing_hearing_at_same_instant() {
        // Legacy browser flow already created the next hearing as a
        // standalone record: link it instead of duplicating.
        let store = CaseStore::new();
        store.upsert_hearing(hearing("h-next", "m-1", ts(20))).unwrap();
        let mut h = hearing("h-1", "m-1", ts(9));
        h.next_date = Some(ts(20));
        let saved = store.upsert_hearing(h).unwrap();
        assert_eq!(saved.next_hearing_id.as_deref(), Some("h-next"));
        assert_eq!(store.list_hearings("m-1").len(), 2);
    }

    #[test]
    fn deleting_linked_hearing_clears_parent_next_date() {
        let store = CaseStore::new();
        let mut h = hearing("h-1", "m-1", ts(9));
        h.next_date = Some(ts(20));
        let saved = store.upsert_hearing(h).unwrap();
        let linked_id = saved.next_hearing_id.clone().unwrap();
        assert_eq!(store.delete_hearing(&linked_id), Ok(true));
        let parent = store.get_hearing("h-1").unwrap();
        assert_eq!(parent.next_date, None);
        assert_eq!(parent.next_hearing_id, None);
    }

    /// Wave C #6: vocabularies, sane dates and length caps are
    /// enforced at the single write path.
    #[test]
    fn case_record_validation() {
        let store = CaseStore::new();
        let mut t = task("t-1", "task");
        t.priority = "urgent!!!".to_string();
        assert!(store.upsert_task(t).is_err(), "priority vocabulary");
        let mut t = task("t-1", "task");
        t.title = "x".repeat(501);
        assert!(store.upsert_task(t).is_err(), "title length cap");
        let mut t = task("t-1", "task");
        t.due_at = Some(Utc.with_ymd_and_hms(1800, 1, 1, 0, 0, 0).unwrap());
        assert!(store.upsert_task(t).is_err(), "due_at sane range");

        let mut h = hearing("h-1", "m-1", ts(9));
        h.next_date = Some(ts(9));
        assert!(store.upsert_hearing(h).is_err(), "next_date after hearing_at");
        let mut h = hearing("h-1", "m-1", Utc.with_ymd_and_hms(2200, 1, 1, 0, 0, 0).unwrap());
        h.next_date = None;
        assert!(store.upsert_hearing(h).is_err(), "hearing_at sane range");
    }
    /// Wave C-b C1: editing the linked child's date directly moves
    /// the parent's next_date in the same commit, and a later parent
    /// edit that does not change next_date must not revert it.
    #[test]
    fn direct_linked_child_date_edit_updates_parent() {
        let store = CaseStore::new();
        let mut h = hearing("h-1", "m-1", ts(9));
        h.next_date = Some(ts(20));
        let saved = store.upsert_hearing(h).unwrap();
        let linked_id = saved.next_hearing_id.clone().unwrap();
        let mut child = store.get_hearing(&linked_id).unwrap();
        child.hearing_at = ts(22);
        store.upsert_hearing(child).unwrap();
        assert_eq!(store.get_hearing("h-1").unwrap().next_date, Some(ts(22)));
        // Parent purpose-only edit: next_date unchanged, no revert.
        let mut parent = store.get_hearing("h-1").unwrap();
        parent.purpose = "Arguments".to_string();
        store.upsert_hearing(parent).unwrap();
        assert_eq!(store.get_hearing(&linked_id).unwrap().hearing_at, ts(22));
        assert_eq!(store.list_hearings("m-1").len(), 2);
    }

    /// Wave C-b C2: adoption only for legacy-looking records, and
    /// clearing next_date refuses when the child has its own data.
    #[test]
    fn adoption_and_clear_do_not_swallow_real_hearings() {
        let store = CaseStore::new();
        // A real standalone hearing at the same instant (own purpose
        // and outcome) must not be adopted.
        let mut real = hearing("h-real", "m-1", ts(20));
        real.purpose = "Evidence".to_string();
        store.upsert_hearing(real).unwrap();
        let mut h = hearing("h-1", "m-1", ts(9));
        h.purpose = "Arguments".to_string();
        h.next_date = Some(ts(20));
        let saved = store.upsert_hearing(h).unwrap();
        assert_ne!(saved.next_hearing_id.as_deref(), Some("h-real"));
        assert_eq!(store.list_hearings("m-1").len(), 3);
        // Give the linked child its own next_date, then clearing the
        // parent's next_date must refuse instead of deleting it.
        let linked_id = saved.next_hearing_id.clone().unwrap();
        let mut child = store.get_hearing(&linked_id).unwrap();
        child.next_date = Some(ts(27));
        store.upsert_hearing(child).unwrap();
        let mut parent = store.get_hearing("h-1").unwrap();
        parent.next_date = None;
        assert!(store.upsert_hearing(parent).is_err(),
            "clear must refuse when child has its own next_date");
        assert!(store.get_hearing(&linked_id).is_some());
        assert_eq!(store.get_hearing("h-1").unwrap().next_date, Some(ts(20)));
    }

    fn client(id: &str) -> Client {
        Client {
            id: id.to_string(),
            space_id: "space-1".to_string(),
            name: "Rao".to_string(),
            kind: "individual".to_string(),
            email: Some("rao@example.test".to_string()),
            phone: None,
            address: None,
            notes: None,
            created_by: "user-1".to_string(),
            created_at: ts(1),
            updated_at: ts(1),
        }
    }

    #[test]
    fn client_delete_refused_when_linked() {
        let (store, path) = temp_store();
        store.upsert_client(client("c-1")).unwrap();
        // One matter links to it: refused, record kept.
        let err = store.delete_client("c-1", 1).unwrap_err();
        assert!(err.contains("linked"), "{err}");
        assert!(store.get_client("c-1").is_some());
        // Unlinked: deletes; missing id is Ok(false).
        assert_eq!(store.delete_client("c-1", 0), Ok(true));
        assert_eq!(store.delete_client("c-1", 0), Ok(false));
        assert!(store.list_clients().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn client_validation_scope_and_json_round_trip() {
        let (store, path) = temp_store();
        let mut bad = client("c-bad");
        bad.kind = "trust".to_string();
        assert!(store.upsert_client(bad).is_err(), "kind vocabulary");
        let mut bad = client("c-bad");
        bad.name = "   ".to_string();
        assert!(store.upsert_client(bad).is_err(), "name required");
        let mut bad = client("c-bad");
        bad.email = Some("not-an-email".to_string());
        assert!(store.upsert_client(bad).is_err(), "email shape");
        let mut bad = client("c-bad");
        bad.space_id = String::new();
        assert!(store.upsert_client(bad).is_err(), "clients require a Space");

        store.upsert_client(client("c-1")).unwrap();
        // Space is immutable; creator is preserved on edit.
        let mut moved = client("c-1");
        moved.space_id = "space-2".to_string();
        assert!(store.upsert_client(moved).is_err());
        let mut edit = client("c-1");
        edit.name = "Rao S.".to_string();
        edit.created_by = "user-2".to_string();
        assert_eq!(store.upsert_client(edit).unwrap().created_by, "user-1");
        assert!(store.has_clients_in_space("space-1"));
        assert!(!store.has_clients_in_space("space-2"));

        let reloaded = CaseStore::load(path.clone());
        assert_eq!(reloaded.list_clients()[0].name, "Rao S.");
        let _ = std::fs::remove_file(&path);
    }

    fn fee(id: &str, kind: &str, amount_paise: i64) -> FeeEntry {
        FeeEntry {
            id: id.to_string(),
            matter_id: "m-1".to_string(),
            space_id: "space-1".to_string(),
            kind: kind.to_string(),
            amount_paise,
            description: "Appearance".to_string(),
            entry_date: ts(5),
            billable: true,
            invoice_id: None,
            minutes: None,
            rate_paise_per_hour: None,
            created_by: "user-1".to_string(),
            created_at: ts(1),
            updated_at: ts(1),
        }
    }

    #[test]
    fn negative_amount_rejected() {
        let store = CaseStore::new();
        let err = store.upsert_fee_entry(fee("f-1", "fee", -1)).unwrap_err();
        assert!(err.contains("negative"), "{err}");
        assert!(store.list_fee_entries("m-1").is_empty());
        // Zero is allowed (schema CHECK amount_paise >= 0); kind
        // vocabulary is enforced at the same write path.
        store.upsert_fee_entry(fee("f-0", "expense", 0)).unwrap();
        assert!(store.upsert_fee_entry(fee("f-2", "retainer", 100)).is_err());
    }

    #[test]
    fn time_entry_amount_derived_exact_paise() {
        let store = CaseStore::new();
        // 90 min at Rs 2,000/hr (200_000 paise) = Rs 3,000 exactly,
        // whatever amount the caller sent.
        let mut t = fee("f-t", "time", 999);
        t.minutes = Some(90);
        t.rate_paise_per_hour = Some(200_000);
        assert_eq!(store.upsert_fee_entry(t).unwrap().amount_paise, 300_000);
        // Non-divisible: integer arithmetic, half-up to the paise.
        // 10 min at Rs 1,000/hr = 16666.66.. paise -> 16667.
        let mut t = fee("f-t2", "time", 0);
        t.minutes = Some(10);
        t.rate_paise_per_hour = Some(100_000);
        assert_eq!(store.upsert_fee_entry(t).unwrap().amount_paise, 16_667);
        // Missing / non-positive minutes or rate refused.
        let mut t = fee("f-t3", "time", 0);
        assert!(store.upsert_fee_entry(t.clone()).is_err());
        t.minutes = Some(0);
        t.rate_paise_per_hour = Some(100_000);
        assert!(store.upsert_fee_entry(t.clone()).is_err());
        t.minutes = Some(30);
        t.rate_paise_per_hour = Some(-5);
        assert!(store.upsert_fee_entry(t).is_err());
        // minutes/rate on a non-time entry refused, not stored.
        let mut f = fee("f-f", "fee", 100);
        f.minutes = Some(30);
        assert!(store.upsert_fee_entry(f).is_err());
    }

    #[test]
    fn fee_entries_json_round_trip_and_invoiced_immutable() {
        let (store, path) = temp_store();
        store.upsert_fee_entry(fee("f-1", "fee", 150_000)).unwrap();
        let reloaded = CaseStore::load(path.clone());
        assert_eq!(reloaded.list_fee_entries("m-1")[0].amount_paise, 150_000);
        assert!(reloaded.has_records("m-1"), "fees are case records");

        // Simulate Task 13 linking an invoice (restore is the only
        // way in until then): amount edits and delete then refuse,
        // description fix still lands, link cannot be stripped.
        let mut linked = fee("f-1", "fee", 150_000);
        linked.invoice_id = Some("inv-1".to_string());
        reloaded.restore(vec![], vec![], vec![], vec![], vec![linked]);
        let mut edit = fee("f-1", "fee", 1);
        assert!(reloaded.upsert_fee_entry(edit.clone()).is_err(), "amount edit");
        assert!(reloaded.delete_fee_entry("f-1").is_err(), "delete invoiced");
        edit.amount_paise = 150_000;
        edit.description = "Appearance (corrected)".to_string();
        let saved = reloaded.upsert_fee_entry(edit).unwrap();
        assert_eq!(saved.invoice_id.as_deref(), Some("inv-1"));
        let _ = std::fs::remove_file(&path);
    }

    /// One fee edit = one targeted row write on the critical lane;
    /// a failed ack leaves memory untouched (money never half-lands).
    #[test]
    fn fee_edit_writes_one_row_and_ack_failure_keeps_memory() {
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        let store = std::sync::Arc::new(CaseStore::new());
        store.attach_db(handle);
        let s2 = store.clone();
        let t = std::thread::spawn(move || s2.upsert_fee_entry(fee("f-1", "fee", 100)));
        let job = rx.critical.blocking_recv().expect("critical job");
        let crate::db::CriticalJob::Write { write, ack } = job else {
            panic!("expected write job");
        };
        match &write {
            crate::db::DbWrite::Sql { sql, .. } => {
                assert!(sql.contains("INSERT INTO fee_entries"), "{sql}");
                assert!(!sql.contains("DELETE FROM fee_entries WHERE matter_id"), "{sql}");
            }
            other => panic!("expected single-row sql, got {other:?}"),
        }
        assert!(rx.critical.try_recv().is_err(), "exactly one write");
        let _ = ack.send(Err("db exploded".to_string()));
        assert!(t.join().unwrap().unwrap_err().starts_with("storage: "));
        assert!(store.list_fee_entries("m-1").is_empty());
    }
}
