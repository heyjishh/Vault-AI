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

/// One money amount (fee, rate, payment, invoice total) may not
/// exceed this: 10^13 paise = ₹10,000 crore, far above any real
/// legal bill, and far inside JS safe integers (9.007x10^15) so
/// the frontend formats every stored amount exactly. Aggregates
/// sum in i128 and clamp at the JS safe bound (routes).
pub const MAX_MONEY_PAISE: i64 = 10_000_000_000_000;

/// Asia/Kolkata calendar date of a UTC instant (UTC+05:30, no DST).
/// Due dates are IST calendar days: an invoice due 12 Mar is
/// overdue from 13 Mar IST, not from 00:01 on the 12th.
pub fn ist_date(d: DateTime<Utc>) -> chrono::NaiveDate {
    (d + chrono::Duration::minutes(330)).date_naive()
}

fn check_money(field: &str, amount_paise: i64) -> Result<(), String> {
    if amount_paise > MAX_MONEY_PAISE {
        return Err(format!("{field} is too large (max {MAX_MONEY_PAISE} paise)"));
    }
    Ok(())
}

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

/// A client invoice (Phase 3). `amount_paise` is the subtotal
/// derived from the linked fee entries and `tax_paise` from
/// `tax_bps` (integer basis points, half-up) — both recomputed by
/// the store on every draft write, never caller-supplied; the
/// stored pair is the snapshot a sent/void invoice keeps even
/// after void releases its fee entries. Status draft -> sent ->
/// paid (payments drive it) / overdue (derived from `due_on`, see
/// `effective_status`); void only before any payment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientInvoice {
    pub id: String,
    pub space_id: String,
    pub client_id: String,
    #[serde(default)]
    pub matter_id: Option<String>,
    /// Unique per Space (Unicode case-insensitive, matching the
    /// Postgres lower() index), enforced in the store
    /// and by a unique index (migration 006).
    pub number: String,
    pub amount_paise: i64,
    #[serde(default)]
    pub tax_bps: i64,
    #[serde(default)]
    pub tax_paise: i64,
    /// draft | sent | paid | overdue | void (overdue is derived on
    /// read; a stored "overdue" from older data reads as sent).
    #[serde(default = "default_invoice_status")]
    pub status: String,
    #[serde(default)]
    pub issued_on: Option<DateTime<Utc>>,
    #[serde(default)]
    pub due_on: Option<DateTime<Utc>>,
    /// Frozen at send (or void from draft): what the client was
    /// billed. Export/view render these once present, so renaming
    /// the client/matter or editing/releasing fee entries after
    /// send cannot rewrite the sent document. Null/empty on drafts
    /// and on invoices sent before snapshots existed (export then
    /// falls back to live records; void backfills from linked fees).
    #[serde(default)]
    pub snapshot_client_name: Option<String>,
    #[serde(default)]
    pub snapshot_matter_title: Option<String>,
    #[serde(default)]
    pub snapshot_lines: Vec<InvoiceLineSnapshot>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One fee line frozen onto an invoice at send time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceLineSnapshot {
    pub fee_entry_id: String,
    pub description: String,
    pub kind: String,
    pub entry_date: DateTime<Utc>,
    pub amount_paise: i64,
}

fn default_invoice_status() -> String {
    "draft".to_string()
}

impl ClientInvoice {
    pub fn total_paise(&self) -> i64 {
        self.amount_paise.saturating_add(self.tax_paise)
    }
}

/// A payment against an invoice. Partial payments are normal;
/// overpayment is refused in the store, never absorbed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientPayment {
    pub id: String,
    pub space_id: String,
    pub invoice_id: String,
    pub amount_paise: i64,
    pub paid_on: DateTime<Utc>,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub reference: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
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
    /// How this hearing got here: "manual-ecourts" for the next
    /// hearing a CNR status import created/moved (a corrected
    /// re-import moves this record instead of duplicating it);
    /// null for hand-entered hearings. Server-set only.
    #[serde(default)]
    pub source: Option<String>,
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
    #[serde(default)]
    invoices: Vec<ClientInvoice>,
    #[serde(default)]
    payments: Vec<ClientPayment>,
}

/// Who is making a money write, for its audit event. The store
/// builds the event from the final record and lands it in the
/// same acked batch as the money write (Postgres), so the audit
/// trail cannot silently miss a payment. `title: None` = store
/// derives it from the resulting invoice status.
pub struct MoneyAudit {
    pub user_id: String,
    pub user_email: String,
    pub matter_id: String,
    pub space_id: String,
    pub title: Option<String>,
}

impl MoneyAudit {
    fn event(&self, title: &str, detail: String) -> crate::activity::ActivityEvent {
        crate::activity::ActivityEvent::new(
            &self.user_id, &self.user_email, "case_fee", title, &detail, "", 0, 0,
        )
        .with_matter(Some(self.matter_id.clone()))
        .with_space(Some(self.space_id.clone()))
    }
    fn fee_event(&self, fee: &FeeEntry) -> crate::activity::ActivityEvent {
        self.event(
            self.title.as_deref().unwrap_or("Fee entry updated"),
            format!(
                "{} {} paise{}",
                fee.kind,
                fee.amount_paise,
                if fee.description.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", fee.description)
                }
            ),
        )
    }
    fn invoice_event(
        &self,
        invoice: &ClientInvoice,
        paid: i64,
        title: Option<&str>,
    ) -> crate::activity::ActivityEvent {
        let status = effective_status_with_paid(invoice, paid, Utc::now());
        self.event(
            title.or(self.title.as_deref()).unwrap_or("Invoice updated"),
            format!(
                "{} total {} paise (subtotal {} + tax {}), paid {} paise, status {}",
                invoice.number,
                invoice.total_paise(),
                invoice.amount_paise,
                invoice.tax_paise,
                paid,
                status
            ),
        )
    }
}

/// Overdue derivation from a known paid sum (no store scan):
/// grouped invoice views and audit details share this.
pub fn effective_status_with_paid(
    invoice: &ClientInvoice,
    paid: i64,
    now: DateTime<Utc>,
) -> String {
    match invoice.status.as_str() {
        "sent" | "overdue" => {
            if invoice.due_on.is_some_and(|d| ist_date(d) < ist_date(now))
                && invoice.total_paise() - paid > 0
            {
                "overdue".to_string()
            } else {
                "sent".to_string()
            }
        }
        other => other.to_string(),
    }
}

#[derive(Default)]
pub struct InvoiceExtras {
    pub fee_entry_ids: Vec<String>,
    pub payments: Vec<ClientPayment>,
    pub paid_paise: i64,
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
    /// Where bundled money-audit events land in memory after
    /// their batch acks (attached at boot / in test fixtures).
    audit_sink: std::sync::OnceLock<std::sync::Arc<crate::activity::ActivityStore>>,
}

/// A prepared CNR-import hearing change (upserts + duplicate
/// deletes), committed with the matter stamp in one batch.
pub struct CnrHearingChange {
    pub upserts: Vec<Hearing>,
    pub deletes: Vec<String>,
}

impl CnrHearingChange {
    pub fn write(&self) -> crate::db::DbWrite {
        let mut writes: Vec<crate::db::DbWrite> =
            self.upserts.iter().map(crate::db_sql::upsert_hearing).collect();
        writes.extend(self.deletes.iter().map(|id| crate::db_sql::delete_hearing(id)));
        crate::db::DbWrite::Batch(writes)
    }
}

impl CaseStore {
    pub fn load(path: PathBuf) -> Self {
        let data: CaseData = crate::json_store::load(&path);
        Self {
            data: RwLock::new(data),
            mutation_lock: std::sync::Mutex::new(()),
            path,
            db: std::sync::OnceLock::new(),
            audit_sink: std::sync::OnceLock::new(),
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
            audit_sink: std::sync::OnceLock::new(),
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
        invoices: Vec<ClientInvoice>,
        payments: Vec<ClientPayment>,
    ) {
        *self.data.write().unwrap() = CaseData {
            parties,
            hearings,
            tasks,
            clients,
            fee_entries,
            invoices,
            payments,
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

    pub fn attach_audit_sink(&self, sink: std::sync::Arc<crate::activity::ActivityStore>) {
        let _ = self.audit_sink.set(sink);
    }

    /// Money commit: the audit event rides the same acked batch
    /// in Postgres (atomic); JSON fallback records it after the
    /// case file lands (no cross-file transaction exists there).
    fn commit_money(
        &self,
        write: crate::db::DbWrite,
        data: &mut CaseData,
        apply: impl FnOnce(&mut CaseData),
        audit: Option<crate::activity::ActivityEvent>,
    ) -> Result<(), String> {
        let write = match (&audit, self.db.get()) {
            (Some(event), Some(_)) => crate::db::DbWrite::Batch(vec![
                write,
                crate::db_sql::insert_event(event),
            ]),
            _ => write,
        };
        self.commit(write, data, apply)?;
        if let Some(event) = audit {
            match self.audit_sink.get() {
                Some(sink) => {
                    if let Err(e) = sink.record_bundled(event) {
                        tracing::error!(error = %e, "money audit record not persisted");
                    }
                }
                None => tracing::error!("money audit sink not attached; audit event dropped"),
            }
        }
        Ok(())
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
            if hearing.source.is_none() {
                hearing.source = existing.source.clone();
            }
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
                                        source: None,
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


    /// Prepare the hearing change for a CNR status import without
    /// committing: the previous import's hearing (source =
    /// "manual-ecourts", no outcome yet) is MOVED to the corrected
    /// date, extra imported duplicates are removed, a same-IST-day
    /// hand-entered hearing is adopted, otherwise a fresh hearing
    /// is created. A held hearing (outcome set) is history and is
    /// never moved or adopted. The route commits this with the
    /// matter stamp in one acked batch (see `apply_cnr_hearing`).
    pub fn prepare_cnr_hearing(
        &self,
        matter_id: &str,
        space_id: &str,
        next: DateTime<Utc>,
        stage: Option<&str>,
        created_by: &str,
        now: DateTime<Utc>,
    ) -> CnrHearingChange {
        let data = self.data.read().unwrap();
        let mut candidates: Vec<Hearing> = data.hearings.iter()
            .filter(|h| h.matter_id == matter_id && h.space_id == space_id
                && h.outcome.is_none())
            .cloned().collect();
        candidates.sort_by(|a, b| a.hearing_at.cmp(&b.hearing_at));
        let imported: Vec<&Hearing> = candidates.iter()
            .filter(|h| h.source.as_deref() == Some("manual-ecourts")).collect();
        let mut deletes: Vec<String> = Vec::new();
        let picked = if let Some(first) = imported.first() {
            // Legacy duplicate imports: drop the extras that carry
            // no data of their own.
            for extra in &imported[1..] {
                if extra.next_date.is_none() && extra.order_document_id.is_none() {
                    deletes.push(extra.id.clone());
                }
            }
            Some((*first).clone())
        } else {
            candidates.iter()
                .find(|h| ist_date(h.hearing_at) == ist_date(next)).cloned()
        };
        let hearing = match picked {
            Some(mut h) => {
                let was_imported = h.source.as_deref() == Some("manual-ecourts");
                h.hearing_at = next;
                h.source = Some("manual-ecourts".to_string());
                if let Some(stage) = stage {
                    if was_imported || h.purpose.trim().is_empty() {
                        h.purpose = stage.to_string();
                    }
                }
                h.updated_at = now;
                h
            }
            None => Hearing {
                id: legal_rag_common::new_id(),
                matter_id: matter_id.to_string(),
                space_id: space_id.to_string(),
                hearing_at: next,
                court: None,
                bench: None,
                purpose: stage.unwrap_or_default().to_string(),
                outcome: None,
                next_date: None,
                next_hearing_id: None,
                order_document_id: None,
                source: Some("manual-ecourts".to_string()),
                created_by: created_by.to_string(),
                created_at: now,
                updated_at: now,
            },
        };
        // A parent hearing linked to the moved record follows it;
        // a parent linked to a deleted duplicate is unlinked.
        let mut upserts = vec![hearing.clone()];
        for parent in data.hearings.iter().filter(|h| h.id != hearing.id) {
            if parent.next_hearing_id.as_deref() == Some(hearing.id.as_str())
                && parent.next_date != Some(next)
            {
                let mut parent = parent.clone();
                parent.next_date = Some(next);
                parent.updated_at = now;
                upserts.push(parent);
            } else if parent.next_hearing_id.as_ref()
                .is_some_and(|lid| deletes.contains(lid))
            {
                let mut parent = parent.clone();
                parent.next_date = None;
                parent.next_hearing_id = None;
                parent.updated_at = now;
                upserts.push(parent);
            }
        }
        CnrHearingChange { upserts, deletes }
    }

    /// Apply a prepared CNR hearing change. `already_persisted`
    /// when the route already acked it in the matter batch
    /// (Postgres): memory only. Otherwise commit it here (JSON
    /// fallback: hearing first, matter stamp after).
    pub fn apply_cnr_hearing(
        &self,
        change: CnrHearingChange,
        already_persisted: bool,
    ) -> Result<(), String> {
        let mut data = self.data.write().unwrap();
        let apply = |d: &mut CaseData| {
            for rec in &change.upserts {
                match d.hearings.iter_mut().find(|h| h.id == rec.id) {
                    Some(slot) => *slot = rec.clone(),
                    None => d.hearings.push(rec.clone()),
                }
            }
            d.hearings.retain(|h| !change.deletes.contains(&h.id));
        };
        if already_persisted {
            apply(&mut data);
            Ok(())
        } else {
            let write = change.write();
            self.commit(write, &mut data, apply)
        }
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

    /// The one "is this matter a case" record test, shared by
    /// unfiling, the practice list, workload and reports: parties,
    /// hearings, tasks, fee entries AND invoices all count — a
    /// fee/invoice-only matter is a case everywhere, so reports
    /// and Outstanding cannot disagree about its money.
    fn record_keys(data: &CaseData) -> std::collections::HashSet<(String, String)> {
        let mut out = std::collections::HashSet::new();
        for p in &data.parties { out.insert((p.matter_id.clone(), p.space_id.clone())); }
        for h in &data.hearings { out.insert((h.matter_id.clone(), h.space_id.clone())); }
        for t in &data.tasks { out.insert((t.matter_id.clone(), t.space_id.clone())); }
        for f in &data.fee_entries { out.insert((f.matter_id.clone(), f.space_id.clone())); }
        for i in &data.invoices {
            if let Some(m) = &i.matter_id { out.insert((m.clone(), i.space_id.clone())); }
        }
        out
    }

    /// (matter_id, space_id) pairs holding any case records.
    pub fn matter_ids_with_records(&self) -> std::collections::HashSet<(String, String)> {
        Self::record_keys(&self.data.read().unwrap())
    }

    /// Does this matter hold any case child records? Gates unfiling
    /// it from its Space (routes).
    pub fn has_records(&self, matter_id: &str) -> bool {
        Self::record_keys(&self.data.read().unwrap())
            .iter().any(|(m, _)| m == matter_id)
    }

    pub fn has_db(&self) -> bool {
        self.db.get().is_some()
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
        // Invoices/payments are money history: never cascade-delete
        // them with the matter (routes refuse earlier with a 409).
        if data.invoices.iter().any(|i| i.matter_id.as_deref() == Some(matter_id)) {
            return Err(
                "this workspace has client invoices — it cannot be deleted while they exist"
                    .to_string(),
            );
        }
        // Uninvoiced fees are billing history too: never cascade.
        let fees = data.fee_entries.iter()
            .filter(|f| f.matter_id == matter_id).count();
        if fees > 0 {
            return Err(format!(
                "this workspace has {fees} fee entr{} — delete or invoice them before deleting the workspace",
                if fees == 1 { "y" } else { "ies" }
            ));
        }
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
        // Invoices are money history naming this client (Task 9
        // note): any invoice, void included, refuses the delete.
        let invoices = self.count_invoices_for_client(id);
        if invoices > 0 {
            return Err(format!(
                "this client has {invoices} invoice(s) — a client with invoices cannot be deleted (void invoices can be deleted from the Fees tab)"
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

    pub fn upsert_fee_entry(&self, fee: FeeEntry) -> Result<FeeEntry, String> {
        self.upsert_fee_entry_audited(fee, None)
    }

    pub fn upsert_fee_entry_audited(
        &self,
        mut fee: FeeEntry,
        audit: Option<MoneyAudit>,
    ) -> Result<FeeEntry, String> {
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
            check_money("rate_paise_per_hour", rate)?;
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
        check_money("amount_paise", fee.amount_paise)?;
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
        let event = audit.as_ref().map(|a| a.fee_event(&fee));
        self.commit_money(write, &mut data, move |d| {
            match d.fee_entries.iter_mut().find(|f| f.id == fee.id) {
                Some(slot) => *slot = fee,
                None => d.fee_entries.push(fee),
            }
        }, event)?;
        Ok(out)
    }

    pub fn delete_fee_entry(&self, id: &str) -> Result<bool, String> {
        self.delete_fee_entry_audited(id, None)
    }

    pub fn delete_fee_entry_audited(
        &self,
        id: &str,
        audit: Option<MoneyAudit>,
    ) -> Result<bool, String> {
        let mut data = self.data.write().unwrap();
        let fee = match data.fee_entries.iter().find(|f| f.id == id) {
            Some(f) if f.invoice_id.is_some() => {
                return Err(
                    "this fee entry is on an invoice and cannot be deleted"
                        .to_string(),
                );
            }
            Some(f) => f.clone(),
            None => return Ok(false),
        };
        let write = crate::db_sql::delete_fee_entry(id);
        let event = audit.as_ref().map(|a| a.fee_event(&fee));
        let id = id.to_string();
        self.commit_money(write, &mut data, move |d| {
            d.fee_entries.retain(|f| f.id != id)
        }, event)?;
        Ok(true)
    }

    // ------------------------------------------------- invoices/payments ---

    pub fn list_invoices(&self, matter_id: &str) -> Vec<ClientInvoice> {
        let mut out: Vec<ClientInvoice> = self
            .data
            .read()
            .unwrap()
            .invoices
            .iter()
            .filter(|i| i.matter_id.as_deref() == Some(matter_id))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        out
    }

    /// Every invoice across matters (outstanding; routes filter by
    /// the caller's fee access per Space before showing any).
    pub fn all_invoices(&self) -> Vec<ClientInvoice> {
        self.data.read().unwrap().invoices.clone()
    }

    pub fn get_invoice(&self, id: &str) -> Option<ClientInvoice> {
        self.data.read().unwrap().invoices.iter().find(|i| i.id == id).cloned()
    }

    pub fn list_payments(&self, invoice_id: &str) -> Vec<ClientPayment> {
        let mut out: Vec<ClientPayment> = self
            .data
            .read()
            .unwrap()
            .payments
            .iter()
            .filter(|p| p.invoice_id == invoice_id)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.paid_on.cmp(&b.paid_on).then(a.created_at.cmp(&b.created_at)));
        out
    }

    /// Every payment across invoices (reports; routes filter by
    /// the caller's fee access per Space before showing any).
    pub fn all_payments(&self) -> Vec<ClientPayment> {
        self.data.read().unwrap().payments.clone()
    }

    pub fn get_payment(&self, id: &str) -> Option<ClientPayment> {
        self.data.read().unwrap().payments.iter().find(|p| p.id == id).cloned()
    }

    pub fn invoice_fee_entry_ids(&self, invoice_id: &str) -> Vec<String> {
        self.data
            .read()
            .unwrap()
            .fee_entries
            .iter()
            .filter(|f| f.invoice_id.as_deref() == Some(invoice_id))
            .map(|f| f.id.clone())
            .collect()
    }

    pub fn invoice_paid_paise(&self, invoice_id: &str) -> i64 {
        let paid: i128 = self.data
            .read()
            .unwrap()
            .payments
            .iter()
            .filter(|p| p.invoice_id == invoice_id)
            .map(|p| p.amount_paise as i128)
            .sum();
        i64::try_from(paid).unwrap_or(i64::MAX)
    }

    pub fn invoice_balance_paise(&self, invoice: &ClientInvoice) -> i64 {
        invoice.total_paise() - self.invoice_paid_paise(&invoice.id)
    }

    /// Overdue is derived, never stored stale: a sent invoice past
    /// its due date with a balance is overdue; paid/void/draft are
    /// themselves. A stored "overdue" (older data) reads as sent.
    pub fn effective_status(&self, invoice: &ClientInvoice, now: DateTime<Utc>) -> String {
        effective_status_with_paid(invoice, self.invoice_paid_paise(&invoice.id), now)
    }

    pub fn has_invoices_for_matter(&self, matter_id: &str) -> bool {
        self.data
            .read()
            .unwrap()
            .invoices
            .iter()
            .any(|i| i.matter_id.as_deref() == Some(matter_id))
    }

    pub fn count_invoices_for_client(&self, client_id: &str) -> usize {
        self.data
            .read()
            .unwrap()
            .invoices
            .iter()
            .filter(|i| i.client_id == client_id)
            .count()
    }

    pub fn has_invoices_in_space(&self, space_id: &str) -> bool {
        self.data.read().unwrap().invoices.iter().any(|i| i.space_id == space_id)
    }

    /// Invoices naming a client other than `client_id` (None =
    /// unlink): relinking a matter under those is refused.
    pub fn count_invoices_for_matter_other_client(
        &self,
        matter_id: &str,
        client_id: Option<&str>,
    ) -> usize {
        self.data.read().unwrap().invoices.iter()
            .filter(|i| i.matter_id.as_deref() == Some(matter_id)
                && Some(i.client_id.as_str()) != client_id)
            .count()
    }

    /// Uninvoiced fee entries on a matter (matter-delete guard).
    pub fn count_uninvoiced_fees(&self, matter_id: &str) -> usize {
        self.data.read().unwrap().fee_entries.iter()
            .filter(|f| f.matter_id == matter_id && f.invoice_id.is_none())
            .count()
    }

    /// Records in the given Spaces only (reports/workload/
    /// outstanding clone their scope, not every tenant's).
    pub fn invoices_in_spaces(
        &self,
        spaces: &std::collections::HashSet<&str>,
    ) -> Vec<ClientInvoice> {
        self.data.read().unwrap().invoices.iter()
            .filter(|i| spaces.contains(i.space_id.as_str())).cloned().collect()
    }

    pub fn payments_in_spaces(
        &self,
        spaces: &std::collections::HashSet<&str>,
    ) -> Vec<ClientPayment> {
        self.data.read().unwrap().payments.iter()
            .filter(|p| spaces.contains(p.space_id.as_str())).cloned().collect()
    }

    pub fn hearings_in_spaces(
        &self,
        spaces: &std::collections::HashSet<&str>,
    ) -> Vec<Hearing> {
        self.data.read().unwrap().hearings.iter()
            .filter(|h| spaces.contains(h.space_id.as_str())).cloned().collect()
    }

    pub fn tasks_in_spaces(
        &self,
        spaces: &std::collections::HashSet<&str>,
    ) -> Vec<CaseTask> {
        self.data.read().unwrap().tasks.iter()
            .filter(|t| spaces.contains(t.space_id.as_str())).cloned().collect()
    }

    pub fn clients_in_spaces(
        &self,
        spaces: &std::collections::HashSet<&str>,
    ) -> Vec<Client> {
        let mut out: Vec<Client> = self.data.read().unwrap().clients.iter()
            .filter(|c| spaces.contains(c.space_id.as_str())).cloned().collect();
        out.sort_by(|a, b| {
            a.name.to_lowercase().cmp(&b.name.to_lowercase())
                .then(a.created_at.cmp(&b.created_at))
        });
        out
    }

    /// Per-invoice view extras grouped in one pass each over fee
    /// entries and payments (not one scan per invoice).
    pub fn invoice_extras(
        &self,
        invoices: &[ClientInvoice],
    ) -> std::collections::HashMap<String, InvoiceExtras> {
        let data = self.data.read().unwrap();
        let wanted: std::collections::HashSet<&str> =
            invoices.iter().map(|i| i.id.as_str()).collect();
        let mut out: std::collections::HashMap<String, InvoiceExtras> = Default::default();
        for f in &data.fee_entries {
            if let Some(inv) = f.invoice_id.as_deref().filter(|id| wanted.contains(id)) {
                out.entry(inv.to_string()).or_default().fee_entry_ids.push(f.id.clone());
            }
        }
        for p in &data.payments {
            if wanted.contains(p.invoice_id.as_str()) {
                let e = out.entry(p.invoice_id.clone()).or_default();
                e.paid_paise = e.paid_paise.saturating_add(p.amount_paise);
                e.payments.push(p.clone());
            }
        }
        for e in out.values_mut() {
            e.payments.sort_by(|a, b| a.paid_on.cmp(&b.paid_on).then(a.created_at.cmp(&b.created_at)));
        }
        out
    }

    /// Validate the fee entries an invoice links and derive its
    /// subtotal + tax in exact integer paise. Every entry must be
    /// billable, on the invoice's matter/Space, and not already on
    /// another invoice (entries already on THIS invoice are fine —
    /// draft relink).
    fn derive_invoice_total(
        data: &CaseData,
        invoice: &ClientInvoice,
        fee_entry_ids: &[String],
    ) -> Result<(i64, i64), String> {
        if fee_entry_ids.is_empty() {
            return Err("an invoice needs at least one fee entry".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        let mut subtotal: i128 = 0;
        for id in fee_entry_ids {
            if !seen.insert(id.as_str()) {
                return Err("a fee entry is listed twice on this invoice".to_string());
            }
            let fee = data
                .fee_entries
                .iter()
                .find(|f| &f.id == id)
                .ok_or_else(|| "fee entry not found".to_string())?;
            if fee.space_id != invoice.space_id
                || invoice.matter_id.as_deref() != Some(fee.matter_id.as_str())
            {
                return Err(
                    "a fee entry on this invoice belongs to another workspace".to_string(),
                );
            }
            if !fee.billable {
                return Err("a non-billable fee entry cannot be invoiced".to_string());
            }
            if let Some(other) = &fee.invoice_id {
                if other != &invoice.id {
                    return Err("a fee entry is already on an invoice".to_string());
                }
            }
            subtotal += fee.amount_paise as i128;
        }
        let subtotal = i64::try_from(subtotal)
            .map_err(|_| "invoice subtotal is too large".to_string())?;
        check_money("invoice subtotal", subtotal)?;
        // tax_bps is integer basis points; half-up to the paise.
        let tax = (subtotal as i128 * invoice.tax_bps as i128 + 5_000) / 10_000;
        let tax = i64::try_from(tax).map_err(|_| "invoice tax is too large".to_string())?;
        let total = subtotal
            .checked_add(tax)
            .ok_or_else(|| "invoice total is too large".to_string())?;
        check_money("invoice total", total)?;
        Ok((subtotal, tax))
    }

    fn check_invoice_fields(invoice: &ClientInvoice) -> Result<(), String> {
        if invoice.space_id.trim().is_empty() {
            return Err("invoices require a Space".to_string());
        }
        if invoice.client_id.trim().is_empty() {
            return Err("client_id is required".to_string());
        }
        if invoice.matter_id.as_deref().map(str::trim).unwrap_or("").is_empty() {
            return Err("matter_id is required".to_string());
        }
        if invoice.number.is_empty() {
            return Err("invoice number is required".to_string());
        }
        check_len("invoice number", &invoice.number, 100)?;
        if !(0..=10_000).contains(&invoice.tax_bps) {
            return Err("tax_bps must be between 0 and 10000 (0-100%)".to_string());
        }
        if let Some(d) = invoice.issued_on {
            check_date("issued_on", d)?;
        }
        if let Some(d) = invoice.due_on {
            check_date("due_on", d)?;
        }
        if let (Some(issued), Some(due)) = (invoice.issued_on, invoice.due_on) {
            // IST calendar days: due the same IST day as issued is
            // fine even though due is stored at IST midnight.
            if ist_date(due) < ist_date(issued) {
                return Err("due_on cannot be before issued_on".to_string());
            }
        }
        Ok(())
    }

    fn check_invoice_number_unique(
        data: &CaseData,
        invoice: &ClientInvoice,
    ) -> Result<(), String> {
        if data.invoices.iter().any(|i| {
            i.id != invoice.id
                && i.space_id == invoice.space_id
                && i.number.to_lowercase() == invoice.number.to_lowercase()
        }) {
            return Err(format!(
                "invoice number {} is already used in this Space",
                invoice.number
            ));
        }
        Ok(())
    }

    /// Create a draft invoice linking fee entries; the link, the
    /// derived totals and the invoice land in one acked batch.
    pub fn create_invoice(
        &self,
        invoice: ClientInvoice,
        fee_entry_ids: &[String],
    ) -> Result<ClientInvoice, String> {
        self.create_invoice_audited(invoice, fee_entry_ids, None)
    }

    pub fn create_invoice_audited(
        &self,
        mut invoice: ClientInvoice,
        fee_entry_ids: &[String],
        audit: Option<MoneyAudit>,
    ) -> Result<ClientInvoice, String> {
        invoice.number = invoice.number.trim().to_string();
        invoice.snapshot_client_name = None;
        invoice.snapshot_matter_title = None;
        invoice.snapshot_lines = Vec::new();
        Self::check_invoice_fields(&invoice)?;
        if invoice.status != "draft" {
            return Err("a new invoice starts as a draft".to_string());
        }
        if invoice.id.is_empty() {
            invoice.id = legal_rag_common::new_id();
        }
        let now = Utc::now();
        invoice.updated_at = now;
        let mut data = self.data.write().unwrap();
        if data.invoices.iter().any(|i| i.id == invoice.id) {
            return Err("an invoice with this id already exists".to_string());
        }
        Self::check_invoice_number_unique(&data, &invoice)?;
        let (subtotal, tax) = Self::derive_invoice_total(&data, &invoice, fee_entry_ids)?;
        invoice.amount_paise = subtotal;
        invoice.tax_paise = tax;
        let linked: Vec<FeeEntry> = fee_entry_ids
            .iter()
            .map(|id| {
                let mut fee = data.fee_entries.iter().find(|f| &f.id == id).unwrap().clone();
                fee.invoice_id = Some(invoice.id.clone());
                fee.updated_at = now;
                fee
            })
            .collect();
        let mut writes = vec![crate::db_sql::upsert_client_invoice(&invoice)];
        writes.extend(linked.iter().map(crate::db_sql::upsert_fee_entry));
        let out = invoice.clone();
        let event = audit.as_ref().map(|a| a.invoice_event(&invoice, 0, None));
        self.commit_money(crate::db::DbWrite::Batch(writes), &mut data, move |d| {
            d.invoices.push(invoice);
            for fee in linked {
                if let Some(slot) = d.fee_entries.iter_mut().find(|f| f.id == fee.id) {
                    *slot = fee;
                }
            }
        }, event)?;
        Ok(out)
    }

    /// Update an invoice: draft edits (number/tax/dates/relink)
    /// re-derive the total; status moves draft -> sent -> paid
    /// (balance zero only; payments normally drive it) and void
    /// only before any payment, releasing the fee entries. Money
    /// fields freeze once sent; due_on may still move.
    pub fn update_invoice(
        &self,
        invoice: ClientInvoice,
        fee_entry_ids: Option<Vec<String>>,
    ) -> Result<ClientInvoice, String> {
        self.update_invoice_audited(invoice, fee_entry_ids, None)
    }

    pub fn update_invoice_audited(
        &self,
        mut invoice: ClientInvoice,
        fee_entry_ids: Option<Vec<String>>,
        audit: Option<MoneyAudit>,
    ) -> Result<ClientInvoice, String> {
        invoice.number = invoice.number.trim().to_string();
        Self::check_invoice_fields(&invoice)?;
        if !matches!(invoice.status.as_str(), "draft" | "sent" | "paid" | "void") {
            return Err(format!(
                "unknown invoice status: {} (overdue is derived from due_on)",
                invoice.status
            ));
        }
        let now = Utc::now();
        invoice.updated_at = now;
        let mut data = self.data.write().unwrap();
        let existing = data
            .invoices
            .iter()
            .find(|i| i.id == invoice.id)
            .cloned()
            .ok_or_else(|| "invoice not found".to_string())?;
        if existing.space_id != invoice.space_id
            || existing.client_id != invoice.client_id
            || existing.matter_id != invoice.matter_id
        {
            return Err("an invoice cannot be moved to another client, workspace or Space".to_string());
        }
        invoice.created_by = existing.created_by.clone();
        invoice.created_at = existing.created_at;
        // Snapshot is server-captured at send; a caller-supplied
        // matter title is only a capture hint for that transition
        // (the store does not know matter titles), never an edit.
        let capture_title = invoice.snapshot_matter_title.take();
        invoice.snapshot_client_name = existing.snapshot_client_name.clone();
        invoice.snapshot_matter_title = existing.snapshot_matter_title.clone();
        invoice.snapshot_lines = existing.snapshot_lines.clone();
        Self::check_invoice_number_unique(&data, &invoice)?;
        let paid: i64 = data
            .payments
            .iter()
            .filter(|p| p.invoice_id == invoice.id)
            .map(|p| p.amount_paise)
            .sum();
        let from = if existing.status == "overdue" { "sent" } else { existing.status.as_str() };
        let to = invoice.status.clone();
        let transition_ok = matches!(
            (from, to.as_str()),
            ("draft", "draft")
                | ("draft", "sent")
                | ("draft", "void")
                | ("sent", "sent")
                | ("sent", "paid")
                | ("sent", "void")
                | ("paid", "paid")
                | ("void", "void")
        );
        if !transition_ok {
            return Err(format!("an invoice cannot move from {from} to {to}"));
        }
        if to == "void" && from != "void" && paid > 0 {
            return Err(
                "this invoice has a payment recorded and cannot be voided".to_string(),
            );
        }
        if to == "paid" && from != "paid" && paid < existing.total_paise() {
            return Err(
                "this invoice is not fully paid — record the payment instead of marking it paid"
                    .to_string(),
            );
        }
        if from == "draft" {
            let ids = fee_entry_ids.unwrap_or_else(|| {
                data.fee_entries
                    .iter()
                    .filter(|f| f.invoice_id.as_deref() == Some(invoice.id.as_str()))
                    .map(|f| f.id.clone())
                    .collect()
            });
            let (subtotal, tax) = Self::derive_invoice_total(&data, &invoice, &ids)?;
            invoice.amount_paise = subtotal;
            invoice.tax_paise = tax;
            if to == "sent" && invoice.issued_on.is_none() {
                invoice.issued_on = Some(now);
            }
            // Re-check after stamping issued_on: sending a draft
            // whose due day already passed would birth an invoice
            // issued after its due date, overdue immediately.
            if to == "sent" {
                if let (Some(issued), Some(due)) = (invoice.issued_on, invoice.due_on) {
                    if ist_date(due) < ist_date(issued) {
                        return Err(
                            "due_on is in the past — move the due date before sending"
                                .to_string(),
                        );
                    }
                }
            }
            // Leaving draft freezes what was billed: client name,
            // matter title (capture hint) and the fee lines.
            if to == "sent" || to == "void" {
                invoice.snapshot_client_name = data.clients.iter()
                    .find(|c| c.id == invoice.client_id).map(|c| c.name.clone());
                if capture_title.is_some() {
                    invoice.snapshot_matter_title = capture_title.clone();
                }
                invoice.snapshot_lines = ids.iter().filter_map(|id| {
                    data.fee_entries.iter().find(|f| &f.id == id).map(|f| {
                        InvoiceLineSnapshot {
                            fee_entry_id: f.id.clone(),
                            description: f.description.clone(),
                            kind: f.kind.clone(),
                            entry_date: f.entry_date,
                            amount_paise: f.amount_paise,
                        }
                    })
                }).collect();
            }
            // A zero-total invoice has nothing to collect: sending
            // it settles it (no payment could ever land on it).
            if to == "sent" && invoice.total_paise() == 0 {
                invoice.status = "paid".to_string();
            }
            // Relink (or release on void) in the same commit.
            let keep: std::collections::HashSet<&str> =
                if to == "void" { Default::default() } else { ids.iter().map(|s| s.as_str()).collect() };
            let mut changed_fees: Vec<FeeEntry> = Vec::new();
            for fee in data.fee_entries.iter().filter(|f| {
                f.invoice_id.as_deref() == Some(invoice.id.as_str()) || keep.contains(f.id.as_str())
            }) {
                let want = keep.contains(fee.id.as_str()).then(|| invoice.id.clone());
                if fee.invoice_id != want {
                    let mut fee = fee.clone();
                    fee.invoice_id = want;
                    fee.updated_at = now;
                    changed_fees.push(fee);
                }
            }
            let mut writes = vec![crate::db_sql::upsert_client_invoice(&invoice)];
            writes.extend(changed_fees.iter().map(crate::db_sql::upsert_fee_entry));
            let out = invoice.clone();
            let event = audit.as_ref().map(|a| {
                let title = match invoice.status.as_str() {
                    "sent" => "Invoice sent",
                    "void" => "Invoice voided",
                    "paid" => "Invoice paid",
                    _ => "Invoice updated",
                };
                a.invoice_event(&invoice, paid, Some(title))
            });
            self.commit_money(crate::db::DbWrite::Batch(writes), &mut data, move |d| {
                if let Some(slot) = d.invoices.iter_mut().find(|i| i.id == invoice.id) {
                    *slot = invoice;
                }
                for fee in changed_fees {
                    if let Some(slot) = d.fee_entries.iter_mut().find(|f| f.id == fee.id) {
                        *slot = fee;
                    }
                }
            }, event)?;
            return Ok(out);
        }
        // Sent/paid/void: only due_on (and the transitions above)
        // may change; everything money-shaped is the snapshot.
        // Re-sending the unchanged fee set is not a change.
        let fees_changed = fee_entry_ids.as_ref().is_some_and(|ids| {
            let mut want: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
            let mut have: Vec<&str> = data
                .fee_entries
                .iter()
                .filter(|f| f.invoice_id.as_deref() == Some(invoice.id.as_str()))
                .map(|f| f.id.as_str())
                .collect();
            want.sort_unstable();
            have.sort_unstable();
            want != have
        });
        if invoice.number != existing.number
            || invoice.tax_bps != existing.tax_bps
            || invoice.issued_on != existing.issued_on
            || fees_changed
        {
            return Err(
                "this invoice has been sent — its number, tax, issued date and fee entries cannot be changed"
                    .to_string(),
            );
        }
        invoice.amount_paise = existing.amount_paise;
        invoice.tax_paise = existing.tax_paise;
        if from == "sent" && to == "void" {
            // Legacy invoice sent before snapshots: freeze the
            // lines/client now, before releasing the fees, so the
            // void document still says what was billed.
            if invoice.snapshot_lines.is_empty() {
                invoice.snapshot_client_name = data.clients.iter()
                    .find(|c| c.id == invoice.client_id).map(|c| c.name.clone());
                if capture_title.is_some() && invoice.snapshot_matter_title.is_none() {
                    invoice.snapshot_matter_title = capture_title.clone();
                }
                invoice.snapshot_lines = data.fee_entries.iter()
                    .filter(|f| f.invoice_id.as_deref() == Some(invoice.id.as_str()))
                    .map(|f| InvoiceLineSnapshot {
                        fee_entry_id: f.id.clone(),
                        description: f.description.clone(),
                        kind: f.kind.clone(),
                        entry_date: f.entry_date,
                        amount_paise: f.amount_paise,
                    }).collect();
            }
            // Release the fee entries so they can be re-invoiced.
            let released: Vec<FeeEntry> = data
                .fee_entries
                .iter()
                .filter(|f| f.invoice_id.as_deref() == Some(invoice.id.as_str()))
                .map(|f| {
                    let mut fee = f.clone();
                    fee.invoice_id = None;
                    fee.updated_at = now;
                    fee
                })
                .collect();
            let mut writes = vec![crate::db_sql::upsert_client_invoice(&invoice)];
            writes.extend(released.iter().map(crate::db_sql::upsert_fee_entry));
            let out = invoice.clone();
            let event = audit.as_ref()
                .map(|a| a.invoice_event(&invoice, paid, Some("Invoice voided")));
            self.commit_money(crate::db::DbWrite::Batch(writes), &mut data, move |d| {
                if let Some(slot) = d.invoices.iter_mut().find(|i| i.id == invoice.id) {
                    *slot = invoice;
                }
                for fee in released {
                    if let Some(slot) = d.fee_entries.iter_mut().find(|f| f.id == fee.id) {
                        *slot = fee;
                    }
                }
            }, event)?;
            return Ok(out);
        }
        let write = crate::db_sql::upsert_client_invoice(&invoice);
        let out = invoice.clone();
        let event = audit.as_ref().map(|a| {
            let title = match invoice.status.as_str() {
                "sent" => "Invoice sent",
                "void" => "Invoice voided",
                "paid" => "Invoice paid",
                _ => "Invoice updated",
            };
            a.invoice_event(&invoice, paid, Some(title))
        });
        self.commit_money(write, &mut data, move |d| {
            if let Some(slot) = d.invoices.iter_mut().find(|i| i.id == invoice.id) {
                *slot = invoice;
            }
        }, event)?;
        Ok(out)
    }

    /// Delete a draft or void invoice, releasing any fee entries
    /// still linked (draft). Sent/paid invoices are never deleted
    /// (money history); deleting a void invoice is the archive
    /// exit that unlocks its client/matter/Space — the audit
    /// event (number, totals, snapshot detail) is preserved.
    pub fn delete_invoice(&self, id: &str) -> Result<bool, String> {
        self.delete_invoice_audited(id, None)
    }

    pub fn delete_invoice_audited(
        &self,
        id: &str,
        audit: Option<MoneyAudit>,
    ) -> Result<bool, String> {
        let mut data = self.data.write().unwrap();
        let Some(invoice) = data.invoices.iter().find(|i| i.id == id).cloned() else {
            return Ok(false);
        };
        if invoice.status != "draft" && invoice.status != "void" {
            return Err(
                "only a draft or void invoice can be deleted — void it first".to_string());
        }
        if data.payments.iter().any(|p| p.invoice_id == id) {
            return Err("this invoice has a payment recorded and cannot be deleted".to_string());
        }
        let now = Utc::now();
        let released: Vec<FeeEntry> = data
            .fee_entries
            .iter()
            .filter(|f| f.invoice_id.as_deref() == Some(id))
            .map(|f| {
                let mut fee = f.clone();
                fee.invoice_id = None;
                fee.updated_at = now;
                fee
            })
            .collect();
        let mut writes: Vec<crate::db::DbWrite> =
            released.iter().map(crate::db_sql::upsert_fee_entry).collect();
        writes.push(crate::db_sql::delete_client_invoice(id));
        let event = audit.as_ref()
            .map(|a| a.invoice_event(&invoice, 0, Some("Invoice deleted")));
        let id = id.to_string();
        self.commit_money(crate::db::DbWrite::Batch(writes), &mut data, move |d| {
            for fee in released {
                if let Some(slot) = d.fee_entries.iter_mut().find(|f| f.id == fee.id) {
                    *slot = fee;
                }
            }
            d.invoices.retain(|i| i.id != id);
        }, event)?;
        Ok(true)
    }

    /// Record a payment: partial is fine, overpayment is refused,
    /// and paying the exact balance moves the invoice to paid —
    /// payment + invoice status in one acked batch.
    pub fn add_payment(&self, payment: ClientPayment) -> Result<ClientPayment, String> {
        self.add_payment_audited(payment, None)
    }

    pub fn add_payment_audited(
        &self,
        mut payment: ClientPayment,
        audit: Option<MoneyAudit>,
    ) -> Result<ClientPayment, String> {
        payment.method = payment.method.trim().to_string();
        payment.reference = clean_opt(payment.reference);
        if payment.amount_paise <= 0 {
            return Err("amount_paise must be greater than zero".to_string());
        }
        check_money("amount_paise", payment.amount_paise)?;
        check_date("paid_on", payment.paid_on)?;
        check_len("method", &payment.method, 100)?;
        check_len_opt("reference", &payment.reference, 500)?;
        if payment.id.is_empty() {
            payment.id = legal_rag_common::new_id();
        }
        let now = Utc::now();
        payment.updated_at = now;
        let mut data = self.data.write().unwrap();
        let mut invoice = data
            .invoices
            .iter()
            .find(|i| i.id == payment.invoice_id)
            .cloned()
            .ok_or_else(|| "invoice not found".to_string())?;
        if payment.space_id != invoice.space_id {
            return Err("a payment cannot be recorded against an invoice in another Space".to_string());
        }
        match invoice.status.as_str() {
            "sent" | "overdue" => {}
            "draft" => return Err("send the invoice before recording a payment".to_string()),
            "paid" => return Err("this invoice is already paid in full".to_string()),
            _ => return Err("a void invoice cannot take payments".to_string()),
        }
        if data.payments.iter().any(|p| p.id == payment.id) {
            return Err("a payment with this id already exists".to_string());
        }
        let paid: i64 = data
            .payments
            .iter()
            .filter(|p| p.invoice_id == invoice.id)
            .map(|p| p.amount_paise)
            .sum();
        let balance = invoice.total_paise() - paid;
        if payment.amount_paise > balance {
            return Err(format!(
                "payment of {} paise exceeds the outstanding balance of {balance} paise",
                payment.amount_paise
            ));
        }
        invoice.status = if payment.amount_paise == balance {
            "paid".to_string()
        } else {
            "sent".to_string()
        };
        invoice.updated_at = now;
        let writes = vec![
            crate::db_sql::upsert_client_payment(&payment),
            crate::db_sql::upsert_client_invoice(&invoice),
        ];
        let out = payment.clone();
        let event = audit.as_ref().map(|a| {
            let detail = format!(
                "{} payment {} paise{}; {} total {} paise (subtotal {} + tax {}), paid {} paise, status {}",
                invoice.number,
                payment.amount_paise,
                if payment.method.is_empty() {
                    String::new()
                } else {
                    format!(" via {}", payment.method)
                },
                invoice.number,
                invoice.total_paise(),
                invoice.amount_paise,
                invoice.tax_paise,
                paid + payment.amount_paise,
                effective_status_with_paid(&invoice, paid + payment.amount_paise, Utc::now()),
            );
            a.event(a.title.as_deref().unwrap_or("Payment recorded"), detail)
        });
        self.commit_money(crate::db::DbWrite::Batch(writes), &mut data, move |d| {
            d.payments.push(payment);
            if let Some(slot) = d.invoices.iter_mut().find(|i| i.id == invoice.id) {
                *slot = invoice;
            }
        }, event)?;
        Ok(out)
    }

    /// Remove a mistaken payment; a paid invoice reopens to sent
    /// (overdue re-derives from due_on) in the same commit.
    pub fn delete_payment(&self, id: &str) -> Result<bool, String> {
        self.delete_payment_audited(id, None)
    }

    pub fn delete_payment_audited(
        &self,
        id: &str,
        audit: Option<MoneyAudit>,
    ) -> Result<bool, String> {
        let mut data = self.data.write().unwrap();
        let Some(payment) = data.payments.iter().find(|p| p.id == id).cloned() else {
            return Ok(false);
        };
        let now = Utc::now();
        let mut writes = vec![crate::db_sql::delete_client_payment(id)];
        let mut reopened: Option<ClientInvoice> = None;
        let mut invoice_after: Option<ClientInvoice> = None;
        if let Some(invoice) = data.invoices.iter().find(|i| i.id == payment.invoice_id) {
            let mut invoice = invoice.clone();
            if invoice.status == "paid" {
                invoice.status = "sent".to_string();
                invoice.updated_at = now;
                writes.push(crate::db_sql::upsert_client_invoice(&invoice));
                reopened = Some(invoice.clone());
            }
            invoice_after = Some(invoice);
        }
        let paid_after: i64 = data.payments.iter()
            .filter(|p| p.invoice_id == payment.invoice_id && p.id != id)
            .map(|p| p.amount_paise).sum();
        let event = audit.as_ref().and_then(|a| {
            invoice_after.as_ref().map(|invoice| {
                let detail = format!(
                    "{} payment {} paise removed; {} total {} paise (subtotal {} + tax {}), paid {} paise, status {}",
                    invoice.number,
                    payment.amount_paise,
                    invoice.number,
                    invoice.total_paise(),
                    invoice.amount_paise,
                    invoice.tax_paise,
                    paid_after,
                    effective_status_with_paid(invoice, paid_after, Utc::now()),
                );
                a.event(a.title.as_deref().unwrap_or("Payment removed"), detail)
            })
        });
        let id = id.to_string();
        self.commit_money(crate::db::DbWrite::Batch(writes), &mut data, move |d| {
            d.payments.retain(|p| p.id != id);
            if let Some(invoice) = reopened {
                if let Some(slot) = d.invoices.iter_mut().find(|i| i.id == invoice.id) {
                    *slot = invoice;
                }
            }
        }, event)?;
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
            source: None,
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
        reloaded.restore(vec![], vec![], vec![], vec![], vec![linked], vec![], vec![]);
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

    fn invoice(id: &str, number: &str, tax_bps: i64) -> ClientInvoice {
        ClientInvoice {
            id: id.to_string(),
            space_id: "space-1".to_string(),
            client_id: "c-1".to_string(),
            matter_id: Some("m-1".to_string()),
            number: number.to_string(),
            amount_paise: 0,
            tax_bps,
            tax_paise: 0,
            status: "draft".to_string(),
            issued_on: None,
            due_on: Some(ts(20)),
            snapshot_client_name: None,
            snapshot_matter_title: None,
            snapshot_lines: Vec::new(),
            created_by: "user-1".to_string(),
            created_at: ts(1),
            updated_at: ts(1),
        }
    }

    fn payment(id: &str, invoice_id: &str, amount_paise: i64) -> ClientPayment {
        ClientPayment {
            id: id.to_string(),
            space_id: "space-1".to_string(),
            invoice_id: invoice_id.to_string(),
            amount_paise,
            paid_on: ts(10),
            method: "upi".to_string(),
            reference: None,
            created_by: "user-1".to_string(),
            created_at: ts(1),
            updated_at: ts(1),
        }
    }

    /// Store with fees f-1 (Rs 1,000) + f-2 (Rs 555.55) invoiced at
    /// 18% GST (1800 bps): subtotal 155_555, tax half-up
    /// 155_555*1800/10000 = 27_999.9 -> 28_000, total 183_555.
    fn invoiced_store() -> CaseStore {
        let store = CaseStore::new();
        store.upsert_fee_entry(fee("f-1", "fee", 100_000)).unwrap();
        store.upsert_fee_entry(fee("f-2", "expense", 55_555)).unwrap();
        store
            .create_invoice(invoice("inv-1", "INV-1", 1800), &["f-1".into(), "f-2".into()])
            .unwrap();
        store
    }

    fn send(store: &CaseStore, id: &str) -> ClientInvoice {
        let mut inv = store.get_invoice(id).unwrap();
        inv.status = "sent".to_string();
        store.update_invoice(inv, None).unwrap()
    }

    #[test]
    fn invoice_total_in_paise() {
        let store = invoiced_store();
        let inv = store.get_invoice("inv-1").unwrap();
        assert_eq!(inv.amount_paise, 155_555, "subtotal = linked fees");
        assert_eq!(inv.tax_paise, 28_000, "18% half-up to the paise");
        assert_eq!(inv.total_paise(), 183_555);
        assert_eq!(store.invoice_paid_paise("inv-1"), 0);
        assert_eq!(store.invoice_balance_paise(&inv), 183_555);
        // Fees are linked and locked; re-invoicing one is refused.
        assert_eq!(store.get_fee_entry("f-1").unwrap().invoice_id.as_deref(), Some("inv-1"));
        let err = store
            .create_invoice(invoice("inv-2", "INV-2", 0), &["f-1".into()])
            .unwrap_err();
        assert!(err.contains("already on an invoice"), "{err}");
        // Number unique per Space (case-insensitive), free elsewhere.
        store.upsert_fee_entry(fee("f-3", "fee", 100)).unwrap();
        let err = store
            .create_invoice(invoice("inv-3", " inv-1 ", 0), &["f-3".into()])
            .unwrap_err();
        assert!(err.contains("already used"), "{err}");
        // Draft relink + tax change re-derives the total exactly.
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.tax_bps = 0;
        let inv = store.update_invoice(inv, Some(vec!["f-1".into()])).unwrap();
        assert_eq!((inv.amount_paise, inv.tax_paise, inv.total_paise()), (100_000, 0, 100_000));
        assert_eq!(store.get_fee_entry("f-2").unwrap().invoice_id, None, "unlinked");
    }

    #[test]
    fn overpayment_rejected() {
        let store = invoiced_store();
        // Draft takes no payments.
        assert!(store.add_payment(payment("p-0", "inv-1", 1)).is_err());
        send(&store, "inv-1");
        // Partial payment lands; balance drops exactly.
        store.add_payment(payment("p-1", "inv-1", 83_555)).unwrap();
        let inv = store.get_invoice("inv-1").unwrap();
        assert_eq!(inv.status, "sent");
        assert_eq!(store.invoice_balance_paise(&inv), 100_000);
        // One paise over the balance is refused, nothing stored.
        let err = store.add_payment(payment("p-2", "inv-1", 100_001)).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");
        assert_eq!(store.list_payments("inv-1").len(), 1);
        assert!(store.add_payment(payment("p-3", "inv-1", 0)).is_err(), "non-positive");
        assert!(store.add_payment(payment("p-3", "inv-1", -5)).is_err(), "negative");
        // Exact remainder pays it off; further payments refuse.
        store.add_payment(payment("p-2", "inv-1", 100_000)).unwrap();
        assert_eq!(store.get_invoice("inv-1").unwrap().status, "paid");
        assert!(store.add_payment(payment("p-4", "inv-1", 1)).is_err());
        // Removing a payment reopens the balance (sent again).
        assert_eq!(store.delete_payment("p-2"), Ok(true));
        let inv = store.get_invoice("inv-1").unwrap();
        assert_eq!(inv.status, "sent");
        assert_eq!(store.invoice_balance_paise(&inv), 100_000);
    }

    #[test]
    fn void_after_payment_rejected() {
        let store = invoiced_store();
        send(&store, "inv-1");
        store.add_payment(payment("p-1", "inv-1", 1)).unwrap();
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.status = "void".to_string();
        let err = store.update_invoice(inv, None).unwrap_err();
        assert!(err.contains("payment"), "{err}");
        assert_eq!(store.get_invoice("inv-1").unwrap().status, "sent");
        // Void before any payment works and releases the fees.
        let store = invoiced_store();
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.status = "void".to_string();
        let inv = store.update_invoice(inv, None).unwrap();
        assert_eq!(inv.status, "void");
        assert_eq!(inv.total_paise(), 183_555, "void keeps its snapshot total");
        assert_eq!(store.get_fee_entry("f-1").unwrap().invoice_id, None, "fees released");
        // Terminal: void cannot be sent or paid.
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.status = "sent".to_string();
        assert!(store.update_invoice(inv, None).is_err());
        assert!(store.add_payment(payment("p-1", "inv-1", 1)).is_err());
    }

    #[test]
    fn invoice_status_transitions_and_overdue_derived() {
        let store = invoiced_store();
        // draft -> paid directly is refused (balance outstanding).
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.status = "paid".to_string();
        assert!(store.update_invoice(inv, None).is_err());
        let inv = send(&store, "inv-1");
        assert!(inv.issued_on.is_some(), "send stamps issued_on");
        // Sent invoice money fields are frozen.
        let mut edit = inv.clone();
        edit.tax_bps = 500;
        assert!(store.update_invoice(edit, None).is_err(), "tax frozen after send");
        let mut edit = inv.clone();
        edit.number = "INV-9".to_string();
        assert!(store.update_invoice(edit, None).is_err(), "number frozen after send");
        // Overdue is derived from due_on, never stored stale.
        assert_eq!(store.effective_status(&inv, ts(19)), "sent");
        assert_eq!(store.effective_status(&inv, ts(21)), "overdue");
        // Draft delete unlinks fees; sent delete refuses.
        assert!(store.delete_invoice("inv-1").is_err());
        // Zero-total invoice settles on send.
        let store = CaseStore::new();
        store.upsert_fee_entry(fee("f-0", "fee", 0)).unwrap();
        store.create_invoice(invoice("inv-0", "INV-0", 1800), &["f-0".into()]).unwrap();
        assert_eq!(send(&store, "inv-0").status, "paid");
        let store = invoiced_store();
        assert_eq!(store.delete_invoice("inv-1"), Ok(true));
        assert_eq!(store.get_fee_entry("f-1").unwrap().invoice_id, None);
    }

    #[test]
    fn invoices_payments_json_round_trip_and_client_delete_blocked() {
        let (store, path) = temp_store();
        store.upsert_client(client("c-1")).unwrap();
        store.upsert_fee_entry(fee("f-1", "fee", 100_000)).unwrap();
        store.create_invoice(invoice("inv-1", "INV-1", 1800), &["f-1".into()]).unwrap();
        send(&store, "inv-1");
        store.add_payment(payment("p-1", "inv-1", 50_000)).unwrap();
        // Client with an invoice cannot be deleted (Task 9 note).
        let err = store.delete_client("c-1", 0).unwrap_err();
        assert!(err.contains("invoice"), "{err}");
        assert!(store.has_invoices_for_matter("m-1"));
        assert!(store.has_records("m-1"));
        let reloaded = CaseStore::load(path.clone());
        let inv = reloaded.get_invoice("inv-1").unwrap();
        assert_eq!((inv.amount_paise, inv.tax_bps, inv.tax_paise), (100_000, 1800, 18_000));
        assert_eq!(reloaded.list_payments("inv-1")[0].amount_paise, 50_000);
        assert_eq!(reloaded.invoice_balance_paise(&inv), 68_000);
        let _ = std::fs::remove_file(&path);
    }

    /// Invoice create = one acked batch (invoice + fee links); a
    /// failed ack leaves memory untouched — no half-linked fees.
    #[test]
    fn invoice_create_ack_failure_keeps_memory() {
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        let store = std::sync::Arc::new(CaseStore::new());
        store.restore(vec![], vec![], vec![], vec![], vec![fee("f-1", "fee", 100)], vec![], vec![]);
        store.attach_db(handle);
        let s2 = store.clone();
        let t = std::thread::spawn(move || {
            s2.create_invoice(invoice("inv-1", "INV-1", 0), &["f-1".to_string()])
        });
        let job = rx.critical.blocking_recv().expect("critical job");
        let crate::db::CriticalJob::Write { write, ack } = job else {
            panic!("expected write job");
        };
        match &write {
            crate::db::DbWrite::Batch(writes) => {
                assert_eq!(writes.len(), 2, "invoice + one fee link: {writes:?}");
            }
            other => panic!("expected batch, got {other:?}"),
        }
        assert!(rx.critical.try_recv().is_err(), "exactly one batch");
        let _ = ack.send(Err("db exploded".to_string()));
        assert!(t.join().unwrap().unwrap_err().starts_with("storage: "));
        assert!(store.get_invoice("inv-1").is_none());
        assert_eq!(store.get_fee_entry("f-1").unwrap().invoice_id, None);
    }

    #[test]
    fn money_amounts_capped_at_safe_bound() {
        let store = CaseStore::new();
        // Cap is 10^13 paise: at cap ok, one paise over refused.
        store.upsert_fee_entry(fee("f-cap", "fee", 10_000_000_000_000)).unwrap();
        let err = store.upsert_fee_entry(fee("f-over", "fee", 10_000_000_000_001)).unwrap_err();
        assert!(err.contains("too large"), "{err}");
        // Time rate is money too, and the derived amount is capped.
        let mut t = fee("f-t", "time", 0);
        t.minutes = Some(60);
        t.rate_paise_per_hour = Some(10_000_000_000_001);
        assert!(store.upsert_fee_entry(t).is_err(), "rate over cap");
        // Two at-cap fees cannot make an over-cap invoice total.
        store.upsert_fee_entry(fee("f-cap2", "fee", 10_000_000_000_000)).unwrap();
        assert!(store.create_invoice(invoice("inv-big", "INV-BIG", 0),
            &["f-cap".into(), "f-cap2".into()]).is_err(), "invoice total over cap");
        // Payments capped at the same bound.
        let store = invoiced_store();
        send(&store, "inv-1");
        assert!(store.add_payment(payment("p-big", "inv-1", 10_000_000_000_001)).is_err());
    }

    #[test]
    fn overdue_only_after_due_day_ends_ist_and_send_rejects_past_due() {
        let store = invoiced_store();
        let mut inv = store.get_invoice("inv-1").unwrap();
        // Due 20 Jan IST: stored as IST midnight = 19 Jan 18:30Z.
        inv.due_on = Some("2027-01-19T18:30:00Z".parse().unwrap());
        let inv = store.update_invoice(inv, None).unwrap();
        let inv = send(&store, "inv-1");
        let _ = inv;
        let inv = store.get_invoice("inv-1").unwrap();
        // All of 20 Jan IST is still "sent", overdue from 21 Jan IST.
        assert_eq!(store.effective_status(&inv, "2027-01-19T19:30:00Z".parse().unwrap()), "sent");
        assert_eq!(store.effective_status(&inv, "2027-01-20T18:29:00Z".parse().unwrap()), "sent");
        assert_eq!(store.effective_status(&inv, "2027-01-20T18:31:00Z".parse().unwrap()), "overdue");

        // Sending a draft whose due date already passed (issued_on
        // would stamp to now, after due) is refused, still draft.
        let store = invoiced_store();
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.due_on = Some(Utc::now() - chrono::Duration::days(1));
        store.update_invoice(inv, None).unwrap();
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.status = "sent".to_string();
        let err = store.update_invoice(inv, None).unwrap_err();
        assert!(err.contains("due"), "{err}");
        assert_eq!(store.get_invoice("inv-1").unwrap().status, "draft");
        // Due today (IST) sends fine.
        let store = invoiced_store();
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.due_on = Some(Utc::now());
        store.update_invoice(inv, None).unwrap();
        assert_eq!(send(&store, "inv-1").status, "sent");
    }

    #[test]
    fn sent_invoice_snapshots_client_and_lines_void_keeps_them() {
        let store = CaseStore::new();
        store.upsert_client(client("c-1")).unwrap();
        store.upsert_fee_entry(fee("f-1", "fee", 100_000)).unwrap();
        store.create_invoice(invoice("inv-1", "INV-1", 0), &["f-1".into()]).unwrap();
        let inv = send(&store, "inv-1");
        assert_eq!(inv.snapshot_client_name.as_deref(), Some("Rao"));
        assert_eq!(inv.snapshot_lines.len(), 1);
        assert_eq!(inv.snapshot_lines[0].description, "Appearance");
        assert_eq!(inv.snapshot_lines[0].amount_paise, 100_000);
        // Rename client + edit fee description after send, then void:
        // snapshot is what was sent, fees are released.
        let mut c = client("c-1");
        c.name = "Renamed".to_string();
        store.upsert_client(c).unwrap();
        let mut f = fee("f-1", "fee", 100_000);
        f.description = "Changed later".to_string();
        store.upsert_fee_entry(f).unwrap();
        let mut inv = store.get_invoice("inv-1").unwrap();
        inv.status = "void".to_string();
        let inv = store.update_invoice(inv, None).unwrap();
        assert_eq!(inv.snapshot_client_name.as_deref(), Some("Rao"));
        assert_eq!(inv.snapshot_lines[0].description, "Appearance");
        assert_eq!(store.get_fee_entry("f-1").unwrap().invoice_id, None, "released");
        // JSON round-trip keeps the snapshot.
        let (store2, path) = temp_store();
        store2.restore(vec![], vec![], vec![], vec![], vec![], vec![inv], vec![]);
        let bytes = serde_json::to_string(&store2.get_invoice("inv-1").unwrap()).unwrap();
        let back: ClientInvoice = serde_json::from_str(&bytes).unwrap();
        assert_eq!(back.snapshot_lines[0].description, "Appearance");
        let _ = std::fs::remove_file(&path);
    }
}
