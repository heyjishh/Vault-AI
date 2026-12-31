//! Case API routes (case management Phase 1): parties, hearings and
//! tasks/deadlines under a Workspace, the practice list (`/cases`)
//! and the calendar. Every handler runs the Task 3 Space gate
//! (`require_case_read` / `require_case_write`) — legacy spaceless
//! matters get a plain 403, non-members a 404, viewers cannot write,
//! and there is no admin bypass. Changes write Activity.

use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use legal_rag_auth::AuthUser;
use serde::{Deserialize, Serialize};

use crate::cases::{CaseTask, Hearing, Party};
use crate::error::ApiError;
use crate::matters::Matter;
use crate::routes::matters::{require_case_read, require_case_write};
use crate::state::AppState;

fn not_found(what: &str) -> ApiError {
    legal_rag_common::Error::NotFound(what.to_string()).into()
}

fn bad_request(msg: String) -> ApiError {
    legal_rag_common::Error::BadRequest(msg).into()
}

/// Case-store errors: validation is a 400; a critical-write ack
/// failure (prefixed `storage: ` by the store) is a 500, never a
/// silent success or a client-blaming 400.
fn case_store_error(msg: String) -> ApiError {
    match msg.strip_prefix("storage: ") {
        Some(rest) => crate::error::storage(rest.to_string()),
        None => bad_request(msg),
    }
}

/// Load a matter and run the case gate; returns it with its Space id
/// (the gate guarantees one exists).
fn gate(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter_id: &str,
    write: bool,
) -> Result<(Matter, String), ApiError> {
    let matter = state
        .matters
        .get(matter_id)
        .ok_or_else(|| not_found("brief not found"))?;
    if write {
        require_case_write(state, user, &matter)?;
    } else {
        require_case_read(state, user, &matter)?;
    }
    let space_id = matter.space_id.clone().unwrap_or_default();
    Ok((matter, space_id))
}

/// Gate for a child record addressed by its own id: resolve its
/// matter, then the same gate. A record whose matter is gone (or
/// whose Space no longer matches the matter's) is a 404.
fn gate_record(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter_id: &str,
    record_space_id: &str,
    write: bool,
) -> Result<Matter, ApiError> {
    let (matter, space_id) = gate(state, user, matter_id, write)?;
    if space_id != record_space_id {
        return Err(not_found("case record not found"));
    }
    Ok(matter)
}

fn record_activity(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter: &Matter,
    title: &str,
    detail: String,
) {
    if let Err(e) = state.activity.record(
        crate::activity::ActivityEvent::new(
            &user.id,
            &user.email,
            "case",
            title,
            &detail,
            "",
            0,
            0,
        )
        .with_matter(Some(matter.id.clone())),
    ) {
        tracing::error!(error = %e, "case audit record not persisted");
    }
}

fn fmt_opt_date(d: Option<DateTime<Utc>>) -> String {
    d.map(|d| d.to_rfc3339()).unwrap_or_else(|| "none".to_string())
}

/// `Option<Option<T>>` PATCH field: absent = unchanged, explicit
/// null = clear, value = set.
pub(crate) fn double_option<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::deserialize(de)?))
}

fn clean(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

// -------------------------------------------------------------- parties ---

#[derive(Deserialize)]
pub struct PartyRequest {
    pub name: Option<String>,
    pub role: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub advocate: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub contact: Option<Option<String>>,
}

pub async fn list_parties(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
) -> Result<Json<Vec<Party>>, ApiError> {
    let (_, space_id) = gate(&state, &user, &matter_id, false)?;
    Ok(Json(
        state.cases.list_parties(&matter_id).into_iter()
            .filter(|x| x.space_id == space_id).collect(),
    ))
}

pub async fn create_party(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
    Json(body): Json<PartyRequest>,
) -> Result<Json<Party>, ApiError> {
    let (matter, space_id) = gate(&state, &user, &matter_id, true)?;
    let now = Utc::now();
    let party = state
        .cases
        .upsert_party(Party {
            id: String::new(),
            matter_id,
            space_id,
            name: body.name.unwrap_or_default(),
            role: body.role.unwrap_or_else(|| "other".to_string()),
            advocate: clean(body.advocate.flatten()),
            contact: clean(body.contact.flatten()),
            created_by: user.id.clone(),
            created_at: now,
            updated_at: now,
        })
        .map_err(case_store_error)?;
    record_activity(
        &state,
        &user,
        &matter,
        "Party added",
        format!("{} ({})", party.name, party.role),
    );
    Ok(Json(party))
}

pub async fn update_party(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<PartyRequest>,
) -> Result<Json<Party>, ApiError> {
    let mut party = state
        .cases
        .get_party(&id)
        .ok_or_else(|| not_found("party not found"))?;
    let matter = gate_record(&state, &user, &party.matter_id, &party.space_id, true)?;
    if let Some(v) = body.name {
        party.name = v;
    }
    if let Some(v) = body.role {
        party.role = v;
    }
    if let Some(v) = body.advocate {
        party.advocate = clean(v);
    }
    if let Some(v) = body.contact {
        party.contact = clean(v);
    }
    let party = state.cases.upsert_party(party).map_err(case_store_error)?;
    record_activity(
        &state,
        &user,
        &matter,
        "Party updated",
        format!("{} ({})", party.name, party.role),
    );
    Ok(Json(party))
}

pub async fn delete_party(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let party = state
        .cases
        .get_party(&id)
        .ok_or_else(|| not_found("party not found"))?;
    let matter = gate_record(&state, &user, &party.matter_id, &party.space_id, true)?;
    state.cases.delete_party(&id).map_err(case_store_error)?;
    record_activity(&state, &user, &matter, "Party removed", party.name);
    Ok(Json(serde_json::json!({ "deleted": true })))
}

// ------------------------------------------------------------- hearings ---

#[derive(Deserialize)]
pub struct HearingRequest {
    pub hearing_at: Option<DateTime<Utc>>,
    #[serde(default, deserialize_with = "double_option")]
    pub court: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub bench: Option<Option<String>>,
    pub purpose: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub outcome: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub next_date: Option<Option<DateTime<Utc>>>,
    #[serde(default, deserialize_with = "double_option")]
    pub order_document_id: Option<Option<String>>,
}

pub async fn list_hearings(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
) -> Result<Json<Vec<Hearing>>, ApiError> {
    let (_, space_id) = gate(&state, &user, &matter_id, false)?;
    Ok(Json(
        state.cases.list_hearings(&matter_id).into_iter()
            .filter(|x| x.space_id == space_id).collect(),
    ))
}

/// A hearing's order document is a Vault upload the caller may
/// touch (doc_visible, never corpus): attaching someone else's
/// document id would hand it to every Space member.
fn check_order_document(
    state: &AppState,
    user: &legal_rag_auth::User,
    doc_id: &Option<String>,
) -> Result<(), ApiError> {
    if let Some(id) = doc_id {
        let ok = state.rag.doc_info(id).map(|d| !d.is_corpus()).unwrap_or(false)
            && crate::routes::matters::doc_visible(state, user, id);
        if !ok {
            return Err(not_found("document not found"));
        }
    }
    Ok(())
}

pub async fn create_hearing(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
    Json(body): Json<HearingRequest>,
) -> Result<Json<Hearing>, ApiError> {
    let (matter, space_id) = gate(&state, &user, &matter_id, true)?;
    let hearing_at = body
        .hearing_at
        .ok_or_else(|| bad_request("hearing_at is required".to_string()))?;
    check_order_document(&state, &user, &clean(body.order_document_id.clone().flatten()))?;
    let now = Utc::now();
    let hearing = state
        .cases
        .upsert_hearing(Hearing {
            id: String::new(),
            matter_id,
            space_id,
            hearing_at,
            court: clean(body.court.flatten()),
            bench: clean(body.bench.flatten()),
            purpose: body.purpose.unwrap_or_default(),
            outcome: clean(body.outcome.flatten()),
            next_date: body.next_date.flatten(),
            next_hearing_id: None,
            order_document_id: clean(body.order_document_id.flatten()),
            created_by: user.id.clone(),
            created_at: now,
            updated_at: now,
        })
        .map_err(case_store_error)?;
    record_activity(
        &state,
        &user,
        &matter,
        "Hearing added",
        format!("{} {}", hearing.hearing_at.to_rfc3339(), hearing.purpose)
            .trim()
            .to_string(),
    );
    Ok(Json(hearing))
}

pub async fn update_hearing(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<HearingRequest>,
) -> Result<Json<Hearing>, ApiError> {
    let mut hearing = state
        .cases
        .get_hearing(&id)
        .ok_or_else(|| not_found("hearing not found"))?;
    let matter = gate_record(&state, &user, &hearing.matter_id, &hearing.space_id, true)?;
    let old_at = hearing.hearing_at;
    let old_next = hearing.next_date;
    if let Some(v) = body.hearing_at {
        hearing.hearing_at = v;
    }
    if let Some(v) = body.court {
        hearing.court = clean(v);
    }
    if let Some(v) = body.bench {
        hearing.bench = clean(v);
    }
    if let Some(v) = body.purpose {
        hearing.purpose = v;
    }
    if let Some(v) = body.outcome {
        hearing.outcome = clean(v);
    }
    if let Some(v) = body.next_date {
        hearing.next_date = v;
    }
    if let Some(v) = body.order_document_id {
        hearing.order_document_id = clean(v);
        check_order_document(&state, &user, &hearing.order_document_id)?;
    }
    let hearing = state.cases.upsert_hearing(hearing).map_err(case_store_error)?;
    // A moved hearing date is logged with old and new value: a wrong
    // date is the worst failure, so the change must be auditable.
    let mut detail = if hearing.hearing_at != old_at {
        format!(
            "date {} -> {}",
            old_at.to_rfc3339(),
            hearing.hearing_at.to_rfc3339()
        )
    } else {
        hearing.hearing_at.to_rfc3339()
    };
    if hearing.next_date != old_next {
        detail = format!(
            "{detail}; next date {} -> {}",
            fmt_opt_date(old_next),
            fmt_opt_date(hearing.next_date)
        );
    }
    record_activity(&state, &user, &matter, "Hearing updated", detail);
    Ok(Json(hearing))
}

pub async fn delete_hearing(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let hearing = state
        .cases
        .get_hearing(&id)
        .ok_or_else(|| not_found("hearing not found"))?;
    let matter = gate_record(&state, &user, &hearing.matter_id, &hearing.space_id, true)?;
    state.cases.delete_hearing(&id).map_err(case_store_error)?;
    record_activity(
        &state,
        &user,
        &matter,
        "Hearing removed",
        hearing.hearing_at.to_rfc3339(),
    );
    Ok(Json(serde_json::json!({ "deleted": true })))
}

// ---------------------------------------------------------------- tasks ---

#[derive(Deserialize)]
pub struct TaskRequest {
    pub title: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub due_at: Option<Option<DateTime<Utc>>>,
    #[serde(default, deserialize_with = "double_option")]
    pub assignee_user_id: Option<Option<String>>,
    pub status: Option<String>,
    pub priority: Option<String>,
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub completion_note: Option<Option<String>>,
}

pub async fn list_tasks(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
) -> Result<Json<Vec<CaseTask>>, ApiError> {
    let (_, space_id) = gate(&state, &user, &matter_id, false)?;
    Ok(Json(
        state.cases.list_tasks(&matter_id).into_iter()
            .filter(|x| x.space_id == space_id).collect(),
    ))
}

pub async fn create_task(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
    Json(body): Json<TaskRequest>,
) -> Result<Json<CaseTask>, ApiError> {
    let (matter, space_id) = gate(&state, &user, &matter_id, true)?;
    let now = Utc::now();
    let task = state
        .cases
        .upsert_task(CaseTask {
            id: String::new(),
            matter_id,
            space_id,
            title: body.title.unwrap_or_default(),
            due_at: body.due_at.flatten(),
            assignee_user_id: clean(body.assignee_user_id.flatten()),
            status: body.status.unwrap_or_else(|| "open".to_string()),
            priority: body.priority.unwrap_or_else(|| "normal".to_string()),
            kind: body.kind.unwrap_or_else(|| "task".to_string()),
            completed_at: None,
            completion_note: clean(body.completion_note.flatten()),
            created_by: user.id.clone(),
            created_at: now,
            updated_at: now,
        })
        .map_err(case_store_error)?;
    record_activity(&state, &user, &matter, "Task added", task.title.clone());
    Ok(Json(task))
}

pub async fn update_task(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<TaskRequest>,
) -> Result<Json<CaseTask>, ApiError> {
    let mut task = state
        .cases
        .get_task(&id)
        .ok_or_else(|| not_found("task not found"))?;
    let matter = gate_record(&state, &user, &task.matter_id, &task.space_id, true)?;
    let old_due = task.due_at;
    if let Some(v) = body.title {
        task.title = v;
    }
    if let Some(v) = body.due_at {
        task.due_at = v;
    }
    if let Some(v) = body.assignee_user_id {
        task.assignee_user_id = clean(v);
    }
    if let Some(v) = body.status {
        task.status = v;
        if task.status == "open" {
            task.completed_at = None;
        }
    }
    if let Some(v) = body.priority {
        task.priority = v;
    }
    if let Some(v) = body.kind {
        task.kind = v;
    }
    if let Some(v) = body.completion_note {
        task.completion_note = clean(v);
    }
    let task = state.cases.upsert_task(task).map_err(case_store_error)?;
    let mut detail = format!("{} ({})", task.title, task.status);
    if task.due_at != old_due {
        detail = format!(
            "{detail}; due date {} -> {}",
            fmt_opt_date(old_due),
            fmt_opt_date(task.due_at)
        );
    }
    record_activity(&state, &user, &matter, "Task updated", detail);
    Ok(Json(task))
}

pub async fn delete_task(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let task = state
        .cases
        .get_task(&id)
        .ok_or_else(|| not_found("task not found"))?;
    let matter = gate_record(&state, &user, &task.matter_id, &task.space_id, true)?;
    // Limitation tasks refuse here (store rule) with a plain reason.
    state.cases.delete_task(&id).map_err(case_store_error)?;
    record_activity(&state, &user, &matter, "Task removed", task.title);
    Ok(Json(serde_json::json!({ "deleted": true })))
}

// ---------------------------------------------------------- practice list ---

#[derive(Deserialize)]
pub struct CasesQuery {
    pub court: Option<String>,
    pub stage: Option<String>,
    pub responsible: Option<String>,
    /// ISO instant: only cases whose next hearing or an open task
    /// falls before it.
    pub due_before: Option<String>,
}

#[derive(Serialize)]
pub struct CaseSummary {
    #[serde(flatten)]
    pub matter: Matter,
    /// Derived from hearings, never stored on the matter.
    pub next_hearing_at: Option<DateTime<Utc>>,
    pub next_hearing: Option<Hearing>,
    pub open_task_count: usize,
}

fn eq_filter(value: &Option<String>, filter: &Option<String>) -> bool {
    match filter.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(f) => value
            .as_deref()
            .map(|v| v.trim().eq_ignore_ascii_case(f))
            .unwrap_or(false),
    }
}

/// The practice list: every matter the caller may case-read that
/// carries case data (case fields or child records), soonest next
/// hearing first.
pub async fn list_cases(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<CasesQuery>,
) -> Result<Json<Vec<CaseSummary>>, ApiError> {
    let due_before = match &q.due_before {
        None => None,
        Some(s) => Some(
            s.parse::<DateTime<Utc>>()
                .map_err(|_| bad_request("due_before must be an ISO date-time".to_string()))?,
        ),
    };
    let now = Utc::now();
    let mut out: Vec<CaseSummary> = Vec::new();
    for matter in state.matters.list() {
        if require_case_read(&state, &user, &matter).is_err() {
            continue;
        }
        // Only records whose Space still matches the matter's count
        // (same rule as reminders): a stale-space record is invisible.
        let space_id = matter.space_id.as_deref().unwrap_or_default();
        let hearings: Vec<Hearing> = state.cases.list_hearings(&matter.id)
            .into_iter().filter(|h| h.space_id == space_id).collect();
        let tasks: Vec<CaseTask> = state.cases.list_tasks(&matter.id)
            .into_iter().filter(|t| t.space_id == space_id).collect();
        let has_records = !hearings.is_empty() || !tasks.is_empty()
            || state.cases.list_parties(&matter.id).iter().any(|x| x.space_id == space_id);
        if !matter.has_case_fields() && !has_records {
            continue;
        }
        if !eq_filter(&matter.court, &q.court)
            || !eq_filter(&matter.stage, &q.stage)
            || !eq_filter(&matter.responsible_user_id, &q.responsible)
        {
            continue;
        }
        // list_hearings is hearing_at-sorted: first at/after now.
        let next_hearing = hearings.into_iter().find(|h| h.hearing_at >= now);
        let open: Vec<&CaseTask> = tasks.iter().filter(|t| t.status == "open").collect();
        if let Some(limit) = due_before {
            let hearing_due = next_hearing
                .as_ref()
                .map(|h| h.hearing_at < limit)
                .unwrap_or(false);
            let task_due = open
                .iter()
                .any(|t| t.due_at.map(|d| d < limit).unwrap_or(false));
            if !hearing_due && !task_due {
                continue;
            }
        }
        out.push(CaseSummary {
            next_hearing_at: next_hearing.as_ref().map(|h| h.hearing_at),
            next_hearing,
            open_task_count: open.len(),
            matter,
        });
    }
    out.sort_by(|a, b| match (a.next_hearing_at, b.next_hearing_at) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => b.matter.updated_at.cmp(&a.matter.updated_at),
    });
    Ok(Json(out))
}

// --------------------------------------------------------------- calendar ---

#[derive(Deserialize)]
pub struct CalendarQuery {
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Serialize)]
pub struct CalendarHearing {
    #[serde(flatten)]
    pub hearing: Hearing,
    pub matter_title: String,
}

#[derive(Serialize)]
pub struct CalendarTask {
    #[serde(flatten)]
    pub task: CaseTask,
    pub matter_title: String,
}

#[derive(Serialize)]
pub struct CalendarView {
    pub hearings: Vec<CalendarHearing>,
    pub tasks: Vec<CalendarTask>,
}

fn parse_instant(name: &str, value: &Option<String>) -> Result<DateTime<Utc>, ApiError> {
    value
        .as_deref()
        .ok_or_else(|| bad_request(format!("{name} is required (ISO date-time)")))?
        .parse::<DateTime<Utc>>()
        .map_err(|_| bad_request(format!("{name} must be an ISO date-time")))
}

/// Hearings and open due tasks in `[from, to]` (both ends inclusive,
/// UTC instants) across every case the caller may case-read.
pub async fn calendar(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<CalendarQuery>,
) -> Result<Json<CalendarView>, ApiError> {
    let from = parse_instant("from", &q.from)?;
    let to = parse_instant("to", &q.to)?;
    if from > to {
        return Err(bad_request("from must not be after to".to_string()));
    }
    // matter id -> title, for exactly the matters the caller may
    // case-read; everything else is invisible, not just unlabelled.
    let visible: std::collections::HashMap<String, (String, String)> = state
        .matters
        .list()
        .into_iter()
        .filter(|m| require_case_read(&state, &user, m).is_ok())
        .map(|m| (m.id, (m.title, m.space_id.unwrap_or_default())))
        .collect();
    let mut hearings: Vec<CalendarHearing> = state
        .cases
        .all_hearings()
        .into_iter()
        .filter(|h| h.hearing_at >= from && h.hearing_at <= to)
        .filter_map(|h| {
            let (title, space_id) = visible.get(&h.matter_id)?;
            (space_id == &h.space_id).then(|| CalendarHearing {
                matter_title: title.clone(),
                hearing: h,
            })
        })
        .collect();
    hearings.sort_by(|a, b| a.hearing.hearing_at.cmp(&b.hearing.hearing_at));
    let mut tasks: Vec<CalendarTask> = state
        .cases
        .all_tasks()
        .into_iter()
        .filter(|t| {
            t.status == "open"
                && t.due_at.map(|d| d >= from && d <= to).unwrap_or(false)
        })
        .filter_map(|t| {
            let (title, space_id) = visible.get(&t.matter_id)?;
            (space_id == &t.space_id).then(|| CalendarTask {
                matter_title: title.clone(),
                task: t,
            })
        })
        .collect();
    tasks.sort_by(|a, b| a.task.due_at.cmp(&b.task.due_at));
    Ok(Json(CalendarView { hearings, tasks }))
}

// -------------------------------------------------------------- reminders ---

#[derive(Serialize)]
pub struct ReminderView {
    #[serde(flatten)]
    pub reminder: crate::alerts::Reminder,
    pub matter_title: String,
}

/// In-app reminders due now (7d / 1d / morning-of IST), only for
/// cases the caller may case-read — no admin bypass, and a record
/// whose Space no longer matches its matter's is invisible.
pub async fn reminders(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> Result<Json<Vec<ReminderView>>, ApiError> {
    let visible: std::collections::HashMap<String, (String, String)> = state
        .matters
        .list()
        .into_iter()
        .filter(|m| require_case_read(&state, &user, m).is_ok())
        .map(|m| (m.id, (m.title, m.space_id.unwrap_or_default())))
        .collect();
    let out = crate::alerts::due_reminders(&state.cases, Utc::now())
        .into_iter()
        .filter_map(|reminder| {
            let (title, space_id) = visible.get(&reminder.matter_id)?;
            if *space_id != reminder.space_id {
                return None;
            }
            Some(ReminderView {
                matter_title: title.clone(),
                reminder,
            })
        })
        .collect();
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Fixture {
        state: AppState,
        base: String,
        owner: String,
        viewer: String,
        editor: String,
        outsider: String,
        admin: String,
        owner_id: String,
        space_id: String,
        matter_id: String,
        legacy_id: String,
        plain_id: String,
    }

    fn test_state() -> (AppState, Vec<(String, String)>) {
        // (user_id, access_token) for owner, viewer, outsider, admin.
        let config = legal_rag_common::Config {
            server_addr: "127.0.0.1:0".to_string(),
            jwt: legal_rag_common::JwtConfig {
                secret: "case-route-test-secret".to_string(),
                access_ttl_secs: 900,
                refresh_ttl_secs: 3600,
            },
            s3: None,
            embedding: legal_rag_common::EmbeddingConfig {
                url: "http://localhost:0/embeddings".to_string(),
                api_key: None,
                model: "mock".to_string(),
                dims: 16,
            },
            llm: legal_rag_common::LlmConfig {
                url: "http://localhost:0/chat".to_string(),
                api_key: None,
                model: "mock".to_string(),
                provider: legal_rag_common::LlmProvider::OpenAi,
                region: None,
                reasoning_effort: None,
            },
            private_embedding: None,
            private_llm: None,
            oidc: None,
            batch: legal_rag_common::BedrockBatchConfig {
                model_id: "mock".to_string(),
                region: "ap-south-1".to_string(),
                role_arn: None,
                input_bucket: String::new(),
                input_prefix: String::new(),
                output_bucket: String::new(),
                output_prefix: String::new(),
                job_name_prefix: "test".to_string(),
                reasoning_effort: "low".to_string(),
            },
            chunk_size: 500,
            chunk_overlap: 50,
            default_top_k: 5,
            admin_emails: vec!["admin@case.test".to_string()],
        };
        let user_store = Arc::new(legal_rag_auth::InMemoryUserStore::new());
        let auth = Arc::new(legal_rag_auth::AuthService::new(user_store, &config));
        let mut users = Vec::new();
        for email in [
            "owner@case.test",
            "viewer@case.test",
            "outsider@case.test",
            "admin@case.test",
            "editor@case.test",
        ] {
            let (user, tokens) = auth.register(email, "case-test-password").unwrap();
            users.push((user.id, tokens.access_token));
        }
        let embeddings: Arc<dyn legal_rag_rag::Embeddings> =
            Arc::new(legal_rag_rag::MockEmbeddings::new(16));
        let store: Arc<dyn legal_rag_rag::VectorStore> =
            Arc::new(legal_rag_rag::InMemoryVectorStore::new());
        let graph: Arc<dyn legal_rag_rag::GraphStore> =
            Arc::new(legal_rag_rag::InMemoryGraphStore::new());
        let llm: Arc<dyn legal_rag_rag::LlmClient> =
            Arc::new(legal_rag_rag::MockLlm::new("{}"));
        let rag = Arc::new(legal_rag_rag::RagAnything::new(
            legal_rag_rag::RagAnythingConfig::default(),
            embeddings.clone(),
            store.clone(),
            graph.clone(),
            llm.clone(),
            500,
            50,
        ));
        let rag_for_query = rag.clone();
        let query = Arc::new(legal_rag_rag::query_service_for(
            &rag,
            Arc::new(move |id: &str| rag_for_query.doc_title(id)),
            Arc::new(legal_rag_rag::NoopWebSearch),
            None,
        ));
        let tmp = std::env::temp_dir().join(format!(
            "case-route-test-{}-{}",
            std::process::id(),
            legal_rag_common::new_id()
        ));
        let state = AppState {
            config,
            auth,
            ingest: legal_rag_ingest::IngestService::for_tests(500, 50),
            rag: rag.clone(),
            query: query.clone(),
            oidc: None,
            embeddings: embeddings.clone(),
            store,
            graph,
            llm: llm.clone(),
            llm_uncached: llm,
            web: Arc::new(legal_rag_rag::NoopWebSearch),
            llm_cache: None,
            emb_cache: None,
            workflows: Arc::new(legal_rag_rag::WorkflowEngine::new(query.clone())),
            agent: Arc::new(legal_rag_rag::AutonomousAgent::new(query.clone())),
            orchestrator: Arc::new(legal_rag_rag::SubAgentOrchestrator::new(query.clone())),
            tool_agent: Arc::new(legal_rag_rag::ToolAgent::new(
                query,
                rag as Arc<dyn legal_rag_rag::DocCatalog>,
            )),
            billing: Arc::new(crate::billing::BillingStore::new()),
            activity: Arc::new(crate::activity::ActivityStore::new()),
            golden: Arc::new(crate::golden::GoldenStore::new()),
            feedback: Arc::new(crate::feedback::FeedbackStore::load(tmp.join("feedback.json"))),
            prompts: Arc::new(crate::prompts::PromptStore::new()),
            templates: Arc::new(crate::templates::TemplateStore::load(tmp.join("templates.json"))),
            alerts: Arc::new(crate::alerts::AlertStore::load(tmp.join("alerts.json"))),
            runs: Arc::new(crate::runs::RunStore::new()),
            edits: Arc::new(crate::edits::EditStore::new()),
            agent_chats: Arc::new(crate::agent_chat::ChatStore::new()),
            exports: Arc::new(crate::exports::ExportStore::load(tmp.join("exports.json"))),
            connectors: Arc::new(crate::connectors::ConnectorStore::load(tmp.join("connectors.json"))),
            annotations: Arc::new(crate::annotations::AnnotationStore::new()),
            matters: Arc::new(crate::matters::MatterStore::new()),
            cases: Arc::new(crate::cases::CaseStore::new()),
            spaces: Arc::new(crate::spaces::SpaceStore::new()),
            private_vault: Arc::new(crate::private_vault::PrivateVault::load(tmp.join("private_vault.json"))),
            private_embeddings: embeddings,
            private_llm: None,
            settings: Arc::new(crate::settings::SettingsStore::new()),
            dyn_llm: None,
            default_llm_model: "mock".to_string(),
            boot_embedding_model: "mock".to_string(),
            phasec_apply_enabled: false,
            translate: crate::translate::TranslateStore::new(),
            db_writer: None,
            standby: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            vector_degraded: Arc::new(std::sync::RwLock::new(None)),
            health_cache: Arc::new(crate::state::HealthCache::default()),
        };
        (state, users)
    }

    fn seeded_matter(id: &str, title: &str, space_id: Option<String>, with_case: bool) -> Matter {
        let now = Utc::now();
        Matter {
            id: id.to_string(),
            title: title.to_string(),
            client: String::new(),
            kind: "Litigation".to_string(),
            status: "Active".to_string(),
            notes: String::new(),
            document_ids: Vec::new(),
            is_default: false,
            space_id,
            case_number: with_case.then(|| "CS/123/2027".to_string()),
            cnr: with_case.then(|| "DLHC010012342027".to_string()),
            court: with_case.then(|| "Delhi High Court".to_string()),
            bench: None,
            case_type: None,
            stage: with_case.then(|| "Arguments".to_string()),
            filing_date: None,
            client_id: None,
            responsible_user_id: None,
            created_by: "owner@case.test".to_string(),
            created_at: now,
            updated_at: now,
        }
    }

    async fn fixture() -> Fixture {
        let (state, users) = test_state();
        let (owner_id, owner) = users[0].clone();
        let (viewer_id, viewer) = users[1].clone();
        let space = state.spaces.create("Chamber", &owner_id, "owner@case.test").unwrap();
        state
            .spaces
            .upsert_member(&space.id, &viewer_id, "viewer@case.test", "viewer")
            .unwrap();
        state.spaces.upsert_member(
            &space.id,
            &users[4].0,
            "editor@case.test",
            "editor",
        )
        .unwrap();
        let mut case_matter = seeded_matter("m-case", "Rao v State", Some(space.id.clone()), true);
        case_matter.responsible_user_id = Some(owner_id.clone());
        state.matters.restore(vec![
            case_matter,
            // Legacy spaceless matter that somehow holds case fields:
            // the leak the carry-forward closes.
            seeded_matter("m-legacy", "Legacy case", None, true),
            seeded_matter("m-plain", "Plain workspace", Some(space.id.clone()), false),
        ]);
        let app = crate::routes::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Fixture {
            state,
            base: format!("http://{addr}"),
            owner,
            viewer,
            outsider: users[2].1.clone(),
            admin: users[3].1.clone(),
            editor: users[4].1.clone(),
            owner_id,
            space_id: space.id,
            matter_id: "m-case".to_string(),
            legacy_id: "m-legacy".to_string(),
            plain_id: "m-plain".to_string(),
        }
    }

    async fn call(
        f: &Fixture,
        method: &str,
        path: &str,
        token: &str,
        body: Option<serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        let client = reqwest::Client::new();
        let url = format!("{}{}", f.base, path);
        let mut req = match method {
            "GET" => client.get(url),
            "POST" => client.post(url),
            "PATCH" => client.patch(url),
            "DELETE" => client.delete(url),
            _ => unreachable!(),
        }
        .bearer_auth(token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let value = resp.json().await.unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn legacy_matter_case_endpoints_403_and_case_fields_stripped() {
        let f = fixture().await;
        for path in [
            format!("/api/v1/matters/{}/parties", f.legacy_id),
            format!("/api/v1/matters/{}/hearings", f.legacy_id),
            format!("/api/v1/matters/{}/tasks", f.legacy_id),
        ] {
            let (status, body) = call(&f, "GET", &path, &f.owner, None).await;
            assert_eq!(status, 403, "{path}: {body}");
            assert!(
                body["error"].as_str().unwrap_or("").contains("Space"),
                "plain reason: {body}"
            );
        }
        let (status, _) = call(
            &f,
            "POST",
            &format!("/api/v1/matters/{}/hearings", f.legacy_id),
            &f.owner,
            Some(serde_json::json!({ "hearing_at": "2027-06-01T04:30:00Z" })),
        )
        .await;
        assert_eq!(status, 403);
        // Setting case fields on a legacy matter is likewise refused.
        let (status, _) = call(
            &f,
            "PATCH",
            &format!("/api/v1/matters/{}", f.legacy_id),
            &f.owner,
            Some(serde_json::json!({ "court": "Bombay High Court" })),
        )
        .await;
        assert_eq!(status, 403);

        // The legacy matter itself stays visible (legacy rule), but
        // its case fields are stripped for every caller — list and
        // detail, outsider and admin alike.
        for token in [&f.outsider, &f.admin] {
            let (status, body) = call(&f, "GET", "/api/v1/matters", token, None).await;
            assert_eq!(status, 200);
            let legacy = body
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == f.legacy_id.as_str())
                .expect("legacy matter listed");
            assert_eq!(legacy["case_number"], serde_json::Value::Null, "{legacy}");
            assert_eq!(legacy["cnr"], serde_json::Value::Null);
            assert_eq!(legacy["court"], serde_json::Value::Null);
            let (status, body) = call(
                &f,
                "GET",
                &format!("/api/v1/matters/{}", f.legacy_id),
                token,
                None,
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(body["case_number"], serde_json::Value::Null, "{body}");
            assert_eq!(body["court"], serde_json::Value::Null);
        }
        // A Space member still sees the case fields of their case.
        let (status, body) = call(
            &f,
            "GET",
            &format!("/api/v1/matters/{}", f.matter_id),
            &f.viewer,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["case_number"], "CS/123/2027");
        // But an admin who is not a member does not (no admin bypass
        // for case data), in detail or on the case endpoints.
        let (status, body) = call(
            &f,
            "GET",
            &format!("/api/v1/matters/{}", f.matter_id),
            &f.admin,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["case_number"], serde_json::Value::Null, "{body}");
        let (status, _) = call(
            &f,
            "GET",
            &format!("/api/v1/matters/{}/parties", f.matter_id),
            &f.admin,
            None,
        )
        .await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn unfiling_a_matter_with_case_data_is_refused() {
        let f = fixture().await;
        // Case fields set: unfiling refused, matter stays filed.
        let (status, body) = call(
            &f,
            "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner,
            Some(serde_json::json!({ "space_id": "" })),
        )
        .await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(
            f.state.matters.get(&f.matter_id).unwrap().space_id.as_deref(),
            Some(f.space_id.as_str())
        );
        // Child records alone (no case fields) also block unfiling.
        let (status, _) = call(
            &f,
            "POST",
            &format!("/api/v1/matters/{}/parties", f.plain_id),
            &f.owner,
            Some(serde_json::json!({ "name": "Rao", "role": "petitioner" })),
        )
        .await;
        assert_eq!(status, 200);
        let (status, _) = call(
            &f,
            "PATCH",
            &format!("/api/v1/matters/{}", f.plain_id),
            &f.owner,
            Some(serde_json::json!({ "space_id": "" })),
        )
        .await;
        assert_eq!(status, 403);
        // A matter with no case data unfiles as before.
        let plain = f.state.matters.create(
            "No case data",
            "",
            "General",
            "",
            "owner@case.test",
            Some(f.space_id.clone()),
        )
        .unwrap();
        let (status, body) = call(
            &f,
            "PATCH",
            &format!("/api/v1/matters/{}", plain.id),
            &f.owner,
            Some(serde_json::json!({ "space_id": "" })),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["space_id"], serde_json::Value::Null);
        // Deleting the Space would unfile its case matters the same
        // way, so it is refused while case data lives there.
        let (status, body) = call(
            &f,
            "DELETE",
            &format!("/api/v1/spaces/{}", f.space_id),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, 403, "{body}");
        assert!(f.state.spaces.get(&f.space_id).is_some());
        // Deleting a matter cascades to its case records: no orphans.
        let (status, _) = call(
            &f,
            "DELETE",
            &format!("/api/v1/matters/{}", f.plain_id),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert!(!f.state.cases.has_records(&f.plain_id));
    }

    #[tokio::test]
    async fn gate_denial_statuses() {
        let f = fixture().await;
        // Non-member: 404 (existence hidden), read and write.
        for (method, path, body) in [
            ("GET", format!("/api/v1/matters/{}/parties", f.matter_id), None),
            (
                "POST",
                format!("/api/v1/matters/{}/parties", f.matter_id),
                Some(serde_json::json!({ "name": "X" })),
            ),
        ] {
            let (status, _) = call(&f, method, &path, &f.outsider, body).await;
            assert_eq!(status, 404, "{method} {path}");
        }
        // Viewer reads, cannot write.
        let (status, _) = call(
            &f,
            "GET",
            &format!("/api/v1/matters/{}/parties", f.matter_id),
            &f.viewer,
            None,
        )
        .await;
        assert_eq!(status, 200);
        let (status, body) = call(
            &f,
            "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id),
            &f.viewer,
            Some(serde_json::json!({ "title": "Nope" })),
        )
        .await;
        assert_eq!(status, 403, "{body}");
        // Viewer cannot set case fields either.
        let (status, _) = call(
            &f,
            "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id),
            &f.viewer,
            Some(serde_json::json!({ "stage": "Evidence" })),
        )
        .await;
        assert_eq!(status, 403);
        // Missing matter / missing record: 404.
        let (status, _) = call(&f, "GET", "/api/v1/matters/nope/parties", &f.owner, None).await;
        assert_eq!(status, 404);
        let (status, _) = call(
            &f,
            "PATCH",
            "/api/v1/parties/nope",
            &f.owner,
            Some(serde_json::json!({ "name": "X" })),
        )
        .await;
        assert_eq!(status, 404);
        let (status, _) = call(&f, "DELETE", "/api/v1/tasks/nope", &f.owner, None).await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn hearing_create_derives_next_hearing_and_calendar_range() {
        let f = fixture().await;
        for at in [
            "2027-06-10T04:30:00Z",
            "2027-06-03T04:30:00Z",
            "2020-01-01T04:30:00Z",
        ] {
            let (status, body) = call(
                &f,
                "POST",
                &format!("/api/v1/matters/{}/hearings", f.matter_id),
                &f.owner,
                Some(serde_json::json!({ "hearing_at": at, "purpose": "Arguments" })),
            )
            .await;
            assert_eq!(status, 200, "{body}");
        }
        let (status, body) = call(
            &f,
            "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id),
            &f.owner,
            Some(serde_json::json!({ "title": "File reply", "due_at": "2027-06-05T04:30:00Z" })),
        )
        .await;
        assert_eq!(status, 200, "{body}");

        // Practice list derives the next hearing (earliest future).
        let (status, body) = call(&f, "GET", "/api/v1/cases", &f.owner, None).await;
        assert_eq!(status, 200, "{body}");
        let cases = body.as_array().unwrap();
        assert_eq!(cases.len(), 1, "{body}");
        assert_eq!(cases[0]["id"], f.matter_id.as_str());
        assert_eq!(cases[0]["next_hearing_at"], "2027-06-03T04:30:00Z");
        assert_eq!(cases[0]["open_task_count"], 1);
        // Outsider's practice list is empty: no case data leaks.
        let (_, body) = call(&f, "GET", "/api/v1/cases", &f.outsider, None).await;
        assert_eq!(body.as_array().unwrap().len(), 0, "{body}");

        // Filters.
        for (query, want) in [
            ("court=Delhi%20High%20Court", 1),
            ("court=Bombay", 0),
            ("stage=Arguments", 1),
            ("stage=Evidence", 0),
            ("due_before=2027-06-04T00:00:00Z", 1),
            ("due_before=2027-06-02T00:00:00Z", 0),
        ] {
            let (status, body) =
                call(&f, "GET", &format!("/api/v1/cases?{query}"), &f.owner, None).await;
            assert_eq!(status, 200, "{query}: {body}");
            assert_eq!(body.as_array().unwrap().len(), want, "{query}");
        }
        let (status, body) = call(
            &f,
            "GET",
            &format!("/api/v1/cases?responsible={}", f.owner_id),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body.as_array().unwrap().len(), 1);
        let (status, _) = call(&f, "GET", "/api/v1/cases?due_before=soon", &f.owner, None).await;
        assert_eq!(status, 400);

        // Calendar range: inclusive ends, only what falls inside.
        let (status, body) = call(
            &f,
            "GET",
            "/api/v1/cases/calendar?from=2027-06-03T04:30:00Z&to=2027-06-05T04:30:00Z",
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["hearings"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["hearings"][0]["matter_title"], "Rao v State");
        assert_eq!(body["tasks"].as_array().unwrap().len(), 1, "{body}");
        // Outsider sees an empty calendar.
        let (_, body) = call(
            &f,
            "GET",
            "/api/v1/cases/calendar?from=2027-06-01T00:00:00Z&to=2027-06-30T00:00:00Z",
            &f.outsider,
            None,
        )
        .await;
        assert_eq!(body["hearings"].as_array().unwrap().len(), 0);
        assert_eq!(body["tasks"].as_array().unwrap().len(), 0);
        // Bad ranges are a plain 400.
        for path in [
            "/api/v1/cases/calendar",
            "/api/v1/cases/calendar?from=2027-06-01T00:00:00Z",
            "/api/v1/cases/calendar?from=x&to=2027-06-01T00:00:00Z",
            "/api/v1/cases/calendar?from=2027-06-02T00:00:00Z&to=2027-06-01T00:00:00Z",
        ] {
            let (status, _) = call(&f, "GET", path, &f.owner, None).await;
            assert_eq!(status, 400, "{path}");
        }

        // A non-member admin's timeline carries no case entries.
        let (status, body) = call(
            &f,
            "GET",
            &format!("/api/v1/matters/{}/timeline", f.matter_id),
            &f.admin,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert!(
            body.as_array().unwrap().iter().all(|i| i["kind"] != "case"),
            "{body}"
        );
        // Activity recorded the hearing adds on the matter timeline.
        let (status, body) = call(
            &f,
            "GET",
            &format!("/api/v1/matters/{}/timeline", f.matter_id),
            &f.owner,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert!(
            body.as_array()
                .unwrap()
                .iter()
                .any(|i| i["kind"] == "case" && i["title"] == "Hearing added"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn parties_tasks_crud_and_limitation_rules_over_http() {
        let f = fixture().await;
        let (status, party) = call(
            &f,
            "POST",
            &format!("/api/v1/matters/{}/parties", f.matter_id),
            &f.owner,
            Some(serde_json::json!({ "name": "Rao", "role": "petitioner" })),
        )
        .await;
        assert_eq!(status, 200, "{party}");
        let party_id = party["id"].as_str().unwrap().to_string();
        // Viewer cannot patch or delete it.
        let (status, _) = call(
            &f,
            "PATCH",
            &format!("/api/v1/parties/{party_id}"),
            &f.viewer,
            Some(serde_json::json!({ "name": "Nope" })),
        )
        .await;
        assert_eq!(status, 403);
        let (status, body) = call(
            &f,
            "PATCH",
            &format!("/api/v1/parties/{party_id}"),
            &f.owner,
            Some(serde_json::json!({ "advocate": "Mehta" })),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["name"], "Rao");
        assert_eq!(body["advocate"], "Mehta");
        // Bad role is a 400 from the store rule.
        let (status, _) = call(
            &f,
            "POST",
            &format!("/api/v1/matters/{}/parties", f.matter_id),
            &f.owner,
            Some(serde_json::json!({ "name": "X", "role": "judge" })),
        )
        .await;
        assert_eq!(status, 400);
        let (status, _) = call(&f, "DELETE", &format!("/api/v1/parties/{party_id}"), &f.owner, None).await;
        assert_eq!(status, 200);
        let (status, _) = call(&f, "DELETE", &format!("/api/v1/parties/{party_id}"), &f.owner, None).await;
        assert_eq!(status, 404);

        // Limitation task: delete refused (400), completion needs a note.
        let (status, task) = call(
            &f,
            "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id),
            &f.owner,
            Some(serde_json::json!({
                "title": "Limitation: appeal",
                "kind": "limitation",
                "due_at": "2027-07-01T04:30:00Z"
            })),
        )
        .await;
        assert_eq!(status, 200, "{task}");
        let task_id = task["id"].as_str().unwrap().to_string();
        let (status, body) =
            call(&f, "DELETE", &format!("/api/v1/tasks/{task_id}"), &f.owner, None).await;
        assert_eq!(status, 400, "{body}");
        let (status, _) = call(
            &f,
            "PATCH",
            &format!("/api/v1/tasks/{task_id}"),
            &f.owner,
            Some(serde_json::json!({ "status": "done" })),
        )
        .await;
        assert_eq!(status, 400);
        let (status, body) = call(
            &f,
            "PATCH",
            &format!("/api/v1/tasks/{task_id}"),
            &f.owner,
            Some(serde_json::json!({
                "status": "done",
                "completion_note": "Appeal filed, diary no. 42"
            })),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "done");
        assert!(body["completed_at"].is_string(), "{body}");
    }

    #[tokio::test]
    async fn case_fields_set_and_cleared_via_matter_patch() {
        let f = fixture().await;
        let (status, body) = call(
            &f,
            "PATCH",
            &format!("/api/v1/matters/{}", f.plain_id),
            &f.owner,
            Some(serde_json::json!({
                "case_number": "WP/9/2027",
                "court": "Delhi High Court",
                "stage": "Admission",
                "filing_date": "2027-01-15T00:00:00Z"
            })),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["case_number"], "WP/9/2027");
        assert_eq!(body["court"], "Delhi High Court");
        // It now appears on the practice list.
        let (_, body) = call(&f, "GET", "/api/v1/cases", &f.owner, None).await;
        assert!(
            body.as_array().unwrap().iter().any(|c| c["id"] == f.plain_id.as_str()),
            "{body}"
        );
        // Explicit null clears; absent leaves unchanged.
        let (status, body) = call(
            &f,
            "PATCH",
            &format!("/api/v1/matters/{}", f.plain_id),
            &f.owner,
            Some(serde_json::json!({ "stage": null })),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["stage"], serde_json::Value::Null);
        assert_eq!(body["court"], "Delhi High Court");
        // Hearing date move logs old and new in Activity.
        let (status, hearing) = call(
            &f,
            "POST",
            &format!("/api/v1/matters/{}/hearings", f.matter_id),
            &f.owner,
            Some(serde_json::json!({ "hearing_at": "2027-06-03T04:30:00Z" })),
        )
        .await;
        assert_eq!(status, 200, "{hearing}");
        let hearing_id = hearing["id"].as_str().unwrap().to_string();
        let (status, _) = call(
            &f,
            "PATCH",
            &format!("/api/v1/hearings/{hearing_id}"),
            &f.owner,
            Some(serde_json::json!({ "hearing_at": "2027-06-17T04:30:00Z" })),
        )
        .await;
        assert_eq!(status, 200);
        let (_, body) = call(
            &f,
            "GET",
            &format!("/api/v1/matters/{}/timeline", f.matter_id),
            &f.owner,
            None,
        )
        .await;
        assert!(
            body.as_array().unwrap().iter().any(|i| {
                i["title"] == "Hearing updated"
                    && i["detail"].as_str().unwrap_or("").contains("2027-06-03")
                    && i["detail"].as_str().unwrap_or("").contains("2027-06-17")
            }),
            "{body}"
        );
    }

    #[tokio::test]
    async fn case_matter_delete_requires_space_owner_no_admin_bypass() {
        let f = fixture().await;
        // Non-case matter: editor+ delete unchanged.
        let (status, _) = call(&f, "DELETE", &format!("/api/v1/matters/{}", f.plain_id), &f.editor, None).await;
        assert_eq!(status, 200);
        // Case matter: editor and non-member admin are both denied.
        for token in [&f.editor, &f.admin] {
            let (status, _) = call(&f, "DELETE", &format!("/api/v1/matters/{}", f.matter_id), token, None).await;
            assert_eq!(status, 403);
        }
        let (status, _) = call(&f, "GET", &format!("/api/v1/matters/{}", f.matter_id), &f.owner, None).await;
        assert_eq!(status, 200, "denied deletes must not remove the matter");
        // Space owner may delete.
        let (status, _) = call(&f, "DELETE", &format!("/api/v1/matters/{}", f.matter_id), &f.owner, None).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn admin_insights_feeds_exclude_case_activity() {
        let f = fixture().await;
        let (status, _) = call(
            &f, "POST", &format!("/api/v1/matters/{}/parties", f.matter_id), &f.owner,
            Some(serde_json::json!({ "name": "Secret Party Name", "role": "petitioner" })),
        ).await;
        assert_eq!(status, 200);
        // A non-case entry still shows in the admin feeds.
        f.state.activity.record(crate::activity::ActivityEvent::new(
            &f.owner_id, "owner@case.test", "query", "ordinary question", "", "", 0, 0,
        ))
        .unwrap();
        let (status, body) = call(&f, "GET", "/api/v1/admin/insights", &f.admin, None).await;
        assert_eq!(status, 200, "{body}");
        assert!(!body.to_string().contains("Secret Party Name"), "{body}");
        assert!(body["recent_activity"].as_array().unwrap().iter().all(|i| i["kind"] != "case"), "{body}");
        assert!(body["recent_activity"].as_array().unwrap().iter().any(|i| i["kind"] == "query"), "{body}");
        let (status, body) = call(
            &f, "GET", &format!("/api/v1/admin/insights/users/{}/activity", f.owner_id), &f.admin, None,
        ).await;
        assert_eq!(status, 200, "{body}");
        assert!(!body.to_string().contains("Secret Party Name"), "{body}");
        assert!(body.as_array().unwrap().iter().all(|i| i["kind"] != "case"), "{body}");
        assert!(body.as_array().unwrap().iter().any(|i| i["kind"] == "query"), "{body}");
    }

    #[tokio::test]
    async fn task_due_and_hearing_next_date_changes_log_old_and_new() {
        let f = fixture().await;
        let (status, hearing) = call(
            &f, "POST", &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner,
            Some(serde_json::json!({ "hearing_at": "2027-06-03T04:30:00Z", "next_date": "2027-06-20T04:30:00Z" })),
        ).await;
        assert_eq!(status, 200, "{hearing}");
        let hearing_id = hearing["id"].as_str().unwrap().to_string();
        let (status, _) = call(
            &f, "PATCH", &format!("/api/v1/hearings/{hearing_id}"), &f.owner,
            Some(serde_json::json!({ "next_date": "2027-07-04T04:30:00Z" })),
        ).await;
        assert_eq!(status, 200);
        let (status, task) = call(
            &f, "POST", &format!("/api/v1/matters/{}/tasks", f.matter_id), &f.owner,
            Some(serde_json::json!({ "title": "File reply", "due_at": "2027-06-05T04:30:00Z" })),
        ).await;
        assert_eq!(status, 200, "{task}");
        let task_id = task["id"].as_str().unwrap().to_string();
        let (status, _) = call(
            &f, "PATCH", &format!("/api/v1/tasks/{task_id}"), &f.owner,
            Some(serde_json::json!({ "due_at": "2027-06-19T04:30:00Z" })),
        ).await;
        assert_eq!(status, 200);
        let (_, body) = call(&f, "GET", &format!("/api/v1/matters/{}/timeline", f.matter_id), &f.owner, None).await;
        let has = |title: &str, old: &str, new: &str| body.as_array().unwrap().iter().any(|i| {
            i["title"] == title
                && i["detail"].as_str().unwrap_or("").contains(old)
                && i["detail"].as_str().unwrap_or("").contains(new)
        });
        assert!(has("Hearing updated", "2027-06-20", "2027-07-04"), "{body}");
        assert!(has("Task updated", "2027-06-05", "2027-06-19"), "{body}");
    }

    #[tokio::test]
    async fn reminders_only_for_cases_caller_can_read() {
        let f = fixture().await;
        // Tomorrow noon IST: always the next IST calendar day (1d),
        // whatever time the test runs.
        use chrono::TimeZone as _;
        let ist = chrono::FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap();
        let tomorrow = Utc::now().with_timezone(&ist).date_naive() + chrono::Duration::days(1);
        let at = ist
            .from_local_datetime(&tomorrow.and_hms_opt(12, 0, 0).unwrap())
            .unwrap()
            .with_timezone(&Utc)
            .to_rfc3339();
        let (status, hearing) = call(
            &f, "POST", &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner,
            Some(serde_json::json!({ "hearing_at": at, "purpose": "Arguments" })),
        ).await;
        assert_eq!(status, 200, "{hearing}");

        for token in [&f.owner, &f.viewer] {
            let (status, body) = call(&f, "GET", "/api/v1/cases/reminders", token, None).await;
            assert_eq!(status, 200, "{body}");
            let rows = body.as_array().unwrap();
            assert_eq!(rows.len(), 1, "{body}");
            assert_eq!(rows[0]["rule"], "1d");
            assert_eq!(rows[0]["kind"], "hearing");
            assert_eq!(rows[0]["matter_id"], f.matter_id.as_str());
            assert_eq!(rows[0]["matter_title"], "Rao v State");
        }
        // Outsider and non-member admin: empty, no bypass, no leak.
        for token in [&f.outsider, &f.admin] {
            let (status, body) = call(&f, "GET", "/api/v1/cases/reminders", token, None).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body.as_array().unwrap().len(), 0, "{body}");
            assert!(!body.to_string().contains("Rao v State"), "{body}");
        }
    }

    #[tokio::test]
    async fn admin_cannot_self_join_space_to_gain_case_access() {
        let f = fixture().await;
        // Admin rename still works (settings), membership does not.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/spaces/{}", f.space_id),
            &f.admin, Some(serde_json::json!({ "name": "Chamber" }))).await;
        assert_eq!(status, 200);
        // Self-join as editor: refused, and case endpoints stay 404.
        let (status, body) = call(&f, "POST", &format!("/api/v1/spaces/{}/members", f.space_id),
            &f.admin, Some(serde_json::json!({ "email": "admin@case.test", "role": "editor" }))).await;
        assert_eq!(status, 403, "{body}");
        let (status, _) = call(&f, "GET", &format!("/api/v1/matters/{}/parties", f.matter_id),
            &f.admin, None).await;
        assert_eq!(status, 404);
        let (status, body) = call(&f, "GET", "/api/v1/cases", &f.admin, None).await;
        assert_eq!(status, 200);
        assert!(body.as_array().unwrap().is_empty(), "{body}");
        // Admin cannot remove a member either; editor cannot add.
        let viewer_id = f.state.spaces.get(&f.space_id).unwrap().members.iter()
            .find(|m| m.email == "viewer@case.test").unwrap().user_id.clone();
        let (status, _) = call(&f, "DELETE",
            &format!("/api/v1/spaces/{}/members/{viewer_id}", f.space_id), &f.admin, None).await;
        assert_eq!(status, 403);
        let (status, _) = call(&f, "POST", &format!("/api/v1/spaces/{}/members", f.space_id),
            &f.editor, Some(serde_json::json!({ "email": "outsider@case.test", "role": "viewer" }))).await;
        assert_eq!(status, 403);
        // Owner add/remove works and is audited in Activity.
        let (status, _) = call(&f, "POST", &format!("/api/v1/spaces/{}/members", f.space_id),
            &f.owner, Some(serde_json::json!({ "email": "outsider@case.test", "role": "viewer" }))).await;
        assert_eq!(status, 200);
        let outsider_id = f.state.spaces.get(&f.space_id).unwrap().members.iter()
            .find(|m| m.email == "outsider@case.test").unwrap().user_id.clone();
        let (status, _) = call(&f, "DELETE",
            &format!("/api/v1/spaces/{}/members/{outsider_id}", f.space_id), &f.owner, None).await;
        assert_eq!(status, 200);
        let audit: Vec<_> = f.state.activity.all().into_iter()
            .filter(|e| e.kind == "space").collect();
        assert_eq!(audit.len(), 2, "{audit:?}");
        assert!(audit.iter().all(|e| e.detail.contains("outsider@case.test")));
    }

    #[tokio::test]
    async fn aggregate_list_and_calendar_ignore_stale_space_records() {
        let f = fixture().await;
        // Records on the plain matter whose Space no longer matches
        // the matter's Space: invisible in list and calendar alike.
        let at = Utc::now() + chrono::Duration::days(3);
        f.state.cases.upsert_hearing(Hearing {
            id: String::new(), matter_id: f.plain_id.clone(),
            space_id: "some-other-space".into(), hearing_at: at,
            court: None, bench: None, purpose: "Stale".into(), outcome: None,
            next_date: None, next_hearing_id: None, order_document_id: None,
            created_by: "owner@case.test".into(),
            created_at: Utc::now(), updated_at: Utc::now(),
        }).unwrap();
        f.state.cases.upsert_task(CaseTask {
            id: String::new(), matter_id: f.plain_id.clone(),
            space_id: "some-other-space".into(), title: "Stale task".into(),
            due_at: Some(at), assignee_user_id: None, status: "open".into(),
            priority: "normal".into(), kind: "task".into(),
            completed_at: None, completion_note: None,
            created_by: "owner@case.test".into(),
            created_at: Utc::now(), updated_at: Utc::now(),
        }).unwrap();
        let (status, body) = call(&f, "GET", "/api/v1/cases", &f.owner, None).await;
        assert_eq!(status, 200);
        assert!(body.as_array().unwrap().iter().all(|c| c["id"] != f.plain_id.as_str()), "{body}");
        let from = (Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%dT%H:%M:%SZ");
        let to = (Utc::now() + chrono::Duration::days(7)).format("%Y-%m-%dT%H:%M:%SZ");
        let (status, body) = call(&f, "GET",
            &format!("/api/v1/cases/calendar?from={from}&to={to}"), &f.owner, None).await;
        assert_eq!(status, 200, "{body}");
        assert!(body["hearings"].as_array().unwrap().is_empty(), "{body}");
        assert!(body["tasks"].as_array().unwrap().is_empty(), "{body}");
    }
}
