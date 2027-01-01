//! Case API routes: parties, hearings and tasks/deadlines under a
//! Workspace, the practice list (`/cases`), the calendar (Phase 1),
//! Space-scoped clients and per-member workload (Phase 2), fee
//! entries (Phase 3, owner / granted-editor only). Every handler runs the
//! Task 3 Space gate — legacy spaceless matters get a plain 403,
//! non-members a 404, viewers cannot write, client deletion is
//! Space-owner only, and there is no admin bypass. Changes write
//! Activity.

use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use legal_rag_auth::AuthUser;
use serde::{Deserialize, Serialize};

use crate::cases::{
    effective_status_with_paid, ist_date, CaseTask, Client, ClientInvoice,
    ClientPayment, FeeEntry, Hearing, InvoiceExtras, InvoiceLineSnapshot,
    MoneyAudit, Party,
};

/// Aggregate money sums clamp here: the largest integer JS
/// represents exactly, so a total can never render imprecisely
/// or wrap negative. Per-amount caps (cases::MAX_MONEY_PAISE)
/// make reaching it practically impossible.
const MAX_SAFE_PAISE: i128 = 9_007_199_254_740_991;

fn sum_paise(values: impl Iterator<Item = i64>) -> i64 {
    let total: i128 = values.map(|v| v as i128).sum();
    total.clamp(-MAX_SAFE_PAISE, MAX_SAFE_PAISE) as i64
}
use crate::error::ApiError;
use crate::matters::Matter;
use crate::routes::matters::{require_case_read, require_case_write};
use crate::routes::order_proposal::{
    extract_order_proposal, order_excerpt, parse_llm_proposal, sane_next_date,
};
use crate::state::AppState;

fn not_found(what: &str) -> ApiError {
    legal_rag_common::Error::NotFound(what.to_string()).into()
}

fn bad_request(msg: String) -> ApiError {
    legal_rag_common::Error::BadRequest(msg).into()
}

/// Optimistic locking: a patch carrying the `updated_at` the
/// editor opened is refused plainly when the record has since
/// changed, instead of silently overwriting the other edit.
/// Absent = unchecked (older clients). Callers hold the case
/// mutation lock, so check-then-write is atomic in-process.
fn check_expected(
    expected: Option<DateTime<Utc>>,
    current: DateTime<Utc>,
) -> Result<(), ApiError> {
    if let Some(expected) = expected {
        if expected != current {
            return Err(legal_rag_common::Error::Conflict(
                "This record changed since you opened it — reload and try again."
                    .to_string(),
            )
            .into());
        }
    }
    Ok(())
}

/// Money edits require the version (A15): fee/invoice PATCH,
/// payment create/delete and money deletes without
/// `expected_updated_at` are refused plainly instead of silently
/// last-write-wins. The frontend always sends it.
fn check_expected_required(
    expected: Option<DateTime<Utc>>,
    current: DateTime<Utc>,
) -> Result<(), ApiError> {
    if expected.is_none() {
        return Err(bad_request(
            "expected_updated_at is required for money edits — reload and try again"
                .to_string(),
        ));
    }
    check_expected(expected, current)
}

fn money_audit(
    user: &legal_rag_auth::User,
    matter: &Matter,
    title: Option<&str>,
) -> Option<MoneyAudit> {
    Some(MoneyAudit {
        user_id: user.id.clone(),
        user_email: user.email.clone(),
        matter_id: matter.id.clone(),
        space_id: matter.space_id.clone().unwrap_or_default(),
        title: title.map(str::to_string),
    })
}

/// Deletes carry the version the confirmer saw as a query param
/// (DELETE bodies are unreliable): stale = plain 409, record kept.
#[derive(Deserialize)]
pub struct DeleteQuery {
    pub expected_updated_at: Option<DateTime<Utc>>,
}

/// An assignee/responsible id must name a member of the Space, or
/// the UI ends up showing a raw id where a name belongs.
fn check_member(
    state: &AppState,
    space_id: &str,
    user_id: &Option<String>,
    field: &str,
) -> Result<(), ApiError> {
    if let Some(id) = user_id {
        let role = state
            .spaces
            .get(space_id)
            .and_then(|sp| sp.role_of(id).map(|r| r.to_string()));
        match role.as_deref() {
            None => {
                return Err(bad_request(format!(
                    "{field} must be a member of this Space"
                )));
            }
            // A viewer is read-only: assigning work to them strands it.
            Some(crate::spaces::ROLE_VIEWER) => {
                return Err(bad_request(format!(
                    "{field} cannot be a viewer — viewers are read-only;                      assign an editor or the Space owner"
                )));
            }
            Some(_) => {}
        }
    }
    Ok(())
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
        if matter.status == "Closed" {
            return Err(legal_rag_common::Error::Forbidden(
                "This case is Closed — reopen it (set its status to Active)                  before making changes."
                    .to_string(),
            )
            .into());
        }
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

/// Fee gate: stricter than the case gate — Space owner or editor
/// with an explicit fee grant, read and write alike; viewer and
/// ungranted editor get a plain 403, non-members (admins included)
/// the same 404 as a missing matter, legacy spaceless a plain 403.
/// Writes on a Closed case are refused like other case records.
fn fee_gate(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter_id: &str,
    write: bool,
) -> Result<(Matter, String), ApiError> {
    let matter = state
        .matters
        .get(matter_id)
        .ok_or_else(|| not_found("brief not found"))?;
    crate::spaces::fee_access(&state.spaces, &matter, &user.id)
        .map_err(crate::routes::matters::case_error)?;
    if write && matter.status == "Closed" {
        return Err(legal_rag_common::Error::Forbidden(
            "This case is Closed — reopen it (set its status to Active) \
             before making changes."
                .to_string(),
        )
        .into());
    }
    let space_id = matter.space_id.clone().unwrap_or_default();
    Ok((matter, space_id))
}

fn fee_gate_record(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter_id: &str,
    record_space_id: &str,
    write: bool,
) -> Result<Matter, ApiError> {
    let (matter, space_id) = fee_gate(state, user, matter_id, write)?;
    if space_id != record_space_id {
        return Err(not_found("fee entry not found"));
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
        .with_matter(Some(matter.id.clone()))
        .with_space(matter.space_id.clone()),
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
    pub expected_updated_at: Option<DateTime<Utc>>,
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
    let guard = state.cases.mutation_guard();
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
    drop(guard);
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
    let guard = state.cases.mutation_guard();
    let mut party = state
        .cases
        .get_party(&id)
        .ok_or_else(|| not_found("party not found"))?;
    let matter = gate_record(&state, &user, &party.matter_id, &party.space_id, true)?;
    check_expected(body.expected_updated_at, party.updated_at)?;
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
    drop(guard);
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
    Query(q): Query<DeleteQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let guard = state.cases.mutation_guard();
    let party = state
        .cases
        .get_party(&id)
        .ok_or_else(|| not_found("party not found"))?;
    let matter = gate_record(&state, &user, &party.matter_id, &party.space_id, true)?;
    check_expected(q.expected_updated_at, party.updated_at)?;
    state.cases.delete_party(&id).map_err(case_store_error)?;
    drop(guard);
    record_activity(&state, &user, &matter, "Party removed", party.name);
    Ok(Json(serde_json::json!({ "deleted": true })))
}


// -------------------------------------------------------------- clients ---

/// Client gate: the caller's role in the client's Space. Clients
/// are case data with no matter of their own, so the Space role is
/// the whole rule (spec: viewer reads, editor writes, owner
/// deletes). Non-members — platform admins included — get the same
/// 404 as a missing record, so client existence never leaks.
fn client_role(
    state: &AppState,
    user: &legal_rag_auth::User,
    space_id: &str,
    missing: &str,
) -> Result<String, ApiError> {
    state
        .spaces
        .get(space_id)
        .and_then(|sp| sp.role_of(&user.id).map(|r| r.to_string()))
        .filter(|r| crate::spaces::valid_role(r))
        .ok_or_else(|| not_found(missing))
}

fn require_client_write(role: &str) -> Result<(), ApiError> {
    if crate::spaces::role_can_edit(role) {
        Ok(())
    } else {
        Err(legal_rag_common::Error::Forbidden(
            "your role in this space is read-only".to_string(),
        )
        .into())
    }
}

fn record_client_activity(
    state: &AppState,
    user: &legal_rag_auth::User,
    title: &str,
    client: &Client,
) {
    if let Err(e) = state.activity.record(
        crate::activity::ActivityEvent::new(
            &user.id,
            &user.email,
            "case",
            title,
            &format!("{} ({})", client.name, client.kind),
            "",
            0,
            0,
        )
        .with_space(Some(client.space_id.clone())),
    ) {
        tracing::error!(error = %e, "client audit record not persisted");
    }
}

#[derive(Deserialize)]
pub struct ClientsQuery {
    pub space_id: Option<String>,
}

#[derive(Deserialize)]
pub struct ClientRequest {
    pub expected_updated_at: Option<DateTime<Utc>>,
    /// Create only: the Space the client belongs to. On PATCH it
    /// must match the client's Space (clients cannot move Spaces).
    pub space_id: Option<String>,
    pub name: Option<String>,
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub email: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub phone: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub address: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub notes: Option<Option<String>>,
}

/// Clients in every Space the caller belongs to, optionally one
/// Space (`?space_id=`; a Space the caller is not in is a 404).
pub async fn list_clients(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<ClientsQuery>,
) -> Result<Json<Vec<Client>>, ApiError> {
    if let Some(space_id) = q.space_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        client_role(&state, &user, space_id, "space not found")?;
        let only: std::collections::HashSet<&str> = [space_id].into_iter().collect();
        return Ok(Json(state.cases.clients_in_spaces(&only)));
    }
    let roles = state.spaces.roles_for(&user.id);
    let mine: std::collections::HashSet<&str> =
        roles.keys().map(String::as_str).collect();
    Ok(Json(state.cases.clients_in_spaces(&mine)))
}

pub async fn create_client(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<ClientRequest>,
) -> Result<Json<Client>, ApiError> {
    let guard = state.cases.mutation_guard();
    let space_id = body.space_id.as_deref().map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request("space_id is required".to_string()))?
        .to_string();
    let role = client_role(&state, &user, &space_id, "space not found")?;
    require_client_write(&role)?;
    let now = Utc::now();
    let client = state
        .cases
        .upsert_client(Client {
            id: String::new(),
            space_id,
            name: body.name.unwrap_or_default(),
            kind: body.kind.unwrap_or_else(|| "individual".to_string()),
            email: clean(body.email.flatten()),
            phone: clean(body.phone.flatten()),
            address: clean(body.address.flatten()),
            notes: clean(body.notes.flatten()),
            created_by: user.id.clone(),
            created_at: now,
            updated_at: now,
        })
        .map_err(case_store_error)?;
    drop(guard);
    record_client_activity(&state, &user, "Client added", &client);
    Ok(Json(client))
}

pub async fn get_client(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Client>, ApiError> {
    let client = state.cases.get_client(&id)
        .ok_or_else(|| not_found("client not found"))?;
    client_role(&state, &user, &client.space_id, "client not found")?;
    Ok(Json(client))
}

pub async fn update_client(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<ClientRequest>,
) -> Result<Json<Client>, ApiError> {
    let guard = state.cases.mutation_guard();
    let mut client = state.cases.get_client(&id)
        .ok_or_else(|| not_found("client not found"))?;
    let role = client_role(&state, &user, &client.space_id, "client not found")?;
    require_client_write(&role)?;
    check_expected(body.expected_updated_at, client.updated_at)?;
    if let Some(space_id) = body.space_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if space_id != client.space_id {
            return Err(bad_request(
                "a client cannot be moved to another Space".to_string(),
            ));
        }
    }
    if let Some(v) = body.name {
        client.name = v;
    }
    if let Some(v) = body.kind {
        client.kind = v;
    }
    if let Some(v) = body.email {
        client.email = clean(v);
    }
    if let Some(v) = body.phone {
        client.phone = clean(v);
    }
    if let Some(v) = body.address {
        client.address = clean(v);
    }
    if let Some(v) = body.notes {
        client.notes = clean(v);
    }
    let old_name = state.cases.get_client(&id).map(|c| c.name);
    let client = state.cases.upsert_client(client).map_err(case_store_error)?;
    // Rename sync: linked matters' display text (and the
    // client-update draft built from it) follows the client.
    if old_name.as_deref() != Some(client.name.as_str()) {
        if let Err(e) = state.matters.sync_client_name(&client.id, &client.name) {
            tracing::error!(error = %e, "client rename sync to matters failed");
        }
    }
    drop(guard);
    record_client_activity(&state, &user, "Client updated", &client);
    Ok(Json(client))
}

/// Owner-only (spec: owner deletes). Refused with 409 while any
/// matter links to the client; unlink via matter PATCH first.
/// The linked count and the delete run under the case mutation
/// lock, which matter PATCH also holds, so no link can land
/// between the check and the delete.
pub async fn delete_client(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let guard = state.cases.mutation_guard();
    let client = state.cases.get_client(&id)
        .ok_or_else(|| not_found("client not found"))?;
    let role = client_role(&state, &user, &client.space_id, "client not found")?;
    if role != crate::spaces::ROLE_OWNER {
        return Err(legal_rag_common::Error::Forbidden(
            "only the Space owner can delete a client".to_string(),
        )
        .into());
    }
    check_expected(q.expected_updated_at, client.updated_at)?;
    let linked = state.matters.list().iter()
        .filter(|m| m.client_id.as_deref() == Some(id.as_str()))
        .count();
    if linked > 0 {
        return Err(legal_rag_common::Error::Conflict(format!(
            "this client is linked to {linked} workspace(s) — unlink them before deleting the client"
        ))
        .into());
    }
    // Invoices naming this client are money history (Task 9 note).
    let invoices = state.cases.count_invoices_for_client(&id);
    if invoices > 0 {
        return Err(legal_rag_common::Error::Conflict(format!(
            "this client has {invoices} invoice(s) — a client with invoices cannot be deleted (void invoices can be deleted from the Fees tab)"
        ))
        .into());
    }
    state.cases.delete_client(&id, linked).map_err(case_store_error)?;
    drop(guard);
    record_client_activity(&state, &user, "Client removed", &client);
    Ok(Json(serde_json::json!({ "deleted": true })))
}

/// Space-level audit (client + membership changes): members
/// only, no admin bypass. Fee audit stays on matter timelines
/// behind the fee gate.
pub async fn space_activity(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(space_id): Path<String>,
) -> Result<Json<Vec<crate::activity::ActivityEvent>>, ApiError> {
    client_role(&state, &user, &space_id, "space not found")?;
    Ok(Json(state.activity.for_space(&space_id, 200)))
}

// ------------------------------------------------------------- hearings ---

#[derive(Deserialize)]
pub struct HearingRequest {
    pub expected_updated_at: Option<DateTime<Utc>>,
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
    let guard = state.cases.mutation_guard();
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
            source: None,
            created_by: user.id.clone(),
            created_at: now,
            updated_at: now,
        })
        .map_err(case_store_error)?;
    drop(guard);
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
    let guard = state.cases.mutation_guard();
    let mut hearing = state
        .cases
        .get_hearing(&id)
        .ok_or_else(|| not_found("hearing not found"))?;
    let matter = gate_record(&state, &user, &hearing.matter_id, &hearing.space_id, true)?;
    check_expected(body.expected_updated_at, hearing.updated_at)?;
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
        let new_doc = clean(v);
        // Only a CHANGED attachment is re-validated against the
        // editor: an unchanged order another editor attached
        // (and this editor cannot see) must not block the edit.
        if new_doc != hearing.order_document_id {
            check_order_document(&state, &user, &new_doc)?;
        }
        hearing.order_document_id = new_doc;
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
    drop(guard);
    record_activity(&state, &user, &matter, "Hearing updated", detail);
    Ok(Json(hearing))
}

pub async fn delete_hearing(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let guard = state.cases.mutation_guard();
    let hearing = state
        .cases
        .get_hearing(&id)
        .ok_or_else(|| not_found("hearing not found"))?;
    let matter = gate_record(&state, &user, &hearing.matter_id, &hearing.space_id, true)?;
    check_expected(q.expected_updated_at, hearing.updated_at)?;
    state.cases.delete_hearing(&id).map_err(case_store_error)?;
    drop(guard);
    record_activity(
        &state,
        &user,
        &matter,
        "Hearing removed",
        hearing.hearing_at.to_rfc3339(),
    );
    Ok(Json(serde_json::json!({ "deleted": true })))
}

// ------------------------------------------------- order-date proposal ---

#[derive(Deserialize)]
pub struct ProposeFromOrderRequest {
    pub document_id: String,
}

/// A hearing proposed from an uploaded order. Proposal only — the
/// handler writes nothing; a human confirms/edits/discards it in
/// the hearing create UI, and only that save creates a hearing.
#[derive(Serialize)]
pub struct HearingProposal {
    pub outcome: Option<String>,
    pub next_date: Option<DateTime<Utc>>,
    pub confidence: f64,
    pub source_document_id: String,
    pub source_title: Option<String>,
    /// "llm" when a configured provider extracted it, else
    /// "deterministic" (date scan over the document text).
    pub method: &'static str,
}

pub async fn propose_hearing_from_order(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
    Json(body): Json<ProposeFromOrderRequest>,
) -> Result<Json<HearingProposal>, ApiError> {
    // Case-write gate: viewers cannot propose, Closed is refused —
    // a proposal exists only to become a hearing on this case.
    let (_matter, _space_id) = gate(&state, &user, &matter_id, true)?;
    let doc_id = body.document_id.trim().to_string();
    if doc_id.is_empty() {
        return Err(bad_request("document_id is required".to_string()));
    }
    // Same rule as attaching an order document: doc_visible and
    // never corpus, else a plain 404 (no leak).
    check_order_document(&state, &user, &Some(doc_id.clone()))?;
    let title = state.rag.doc_info(&doc_id).map(|d| d.title);
    let text = state.rag.document_text(&doc_id, 60_000).await?;
    if text.trim().is_empty() {
        return Err(bad_request(
            "This document has no extracted text yet — wait for processing to finish, then try again."
                .to_string(),
        ));
    }
    let deterministic = extract_order_proposal(&text);
    // LLM extraction when a real provider is configured (dyn_llm is
    // None in mock mode); the uncached handle, because order text is
    // private Vault material. Any failure or dateless answer falls
    // back to the deterministic scan — never an error to the user.
    if state.dyn_llm.is_some() {
        // Metered like every other LLM endpoint: quota first, then
        // charge the usage scope whether or not the answer is used.
        crate::routes::billing::ensure_quota(&state, &user.id)?;
        let scope = legal_rag_rag::usage::new_scope();
        let llm_result = legal_rag_rag::usage::scope_usage(scope.clone(), async {
            llm_order_proposal(&state, &text).await
        }).await;
        let totals = scope.lock().map(|t| *t).unwrap_or_default();
        if let Err(e) = state.billing.add_usage(&user.id, &totals) {
            tracing::error!(error = %e, "usage not persisted");
        }
        if let Some(p) = llm_result {
            if p.1.is_some() || deterministic.1.is_none() {
                return Ok(Json(HearingProposal {
                    outcome: p.0.or(deterministic.0),
                    next_date: p.1,
                    confidence: p.2,
                    source_document_id: doc_id,
                    source_title: title,
                    method: "llm",
                }));
            }
        }
    }
    Ok(Json(HearingProposal {
        outcome: deterministic.0,
        next_date: deterministic.1,
        confidence: deterministic.2,
        source_document_id: doc_id,
        source_title: title,
        method: "deterministic",
    }))
}

async fn llm_order_proposal(
    state: &AppState,
    text: &str,
) -> Option<(Option<String>, Option<DateTime<Utc>>, f64)> {
    let system = "You extract the outcome and next hearing date from an Indian court order. \
        Reply with one JSON object only: {\"outcome\": string or null, \
        \"next_date\": \"YYYY-MM-DD\" or null, \"confidence\": number 0..1}. \
        next_date is the date the matter is next listed/adjourned to, never the order's own date. \
        If the order gives no next date, use null. Do not invent a date.";
    let excerpt = order_excerpt(text);
    let raw = state.llm_uncached.complete_json(system, &excerpt).await.ok()?;
    parse_llm_proposal(&raw, ist_date(Utc::now()))
}

// ---------------------------------------------------------------- tasks ---

#[derive(Deserialize)]
pub struct TaskRequest {
    pub expected_updated_at: Option<DateTime<Utc>>,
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
    let guard = state.cases.mutation_guard();
    let (matter, space_id) = gate(&state, &user, &matter_id, true)?;
    check_member(&state, &space_id, &clean(body.assignee_user_id.clone().flatten()), "assignee")?;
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
    drop(guard);
    record_activity(&state, &user, &matter, "Task added", task.title.clone());
    Ok(Json(task))
}

pub async fn update_task(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<TaskRequest>,
) -> Result<Json<CaseTask>, ApiError> {
    let guard = state.cases.mutation_guard();
    let mut task = state
        .cases
        .get_task(&id)
        .ok_or_else(|| not_found("task not found"))?;
    let matter = gate_record(&state, &user, &task.matter_id, &task.space_id, true)?;
    check_expected(body.expected_updated_at, task.updated_at)?;
    let old_due = task.due_at;
    if let Some(v) = body.title {
        task.title = v;
    }
    if let Some(v) = body.due_at {
        task.due_at = v;
    }
    if let Some(v) = body.assignee_user_id {
        task.assignee_user_id = clean(v);
        check_member(&state, &task.space_id.clone(), &task.assignee_user_id, "assignee")?;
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
    drop(guard);
    record_activity(&state, &user, &matter, "Task updated", detail);
    Ok(Json(task))
}

pub async fn delete_task(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let guard = state.cases.mutation_guard();
    let task = state
        .cases
        .get_task(&id)
        .ok_or_else(|| not_found("task not found"))?;
    let matter = gate_record(&state, &user, &task.matter_id, &task.space_id, true)?;
    check_expected(q.expected_updated_at, task.updated_at)?;
    // Limitation tasks refuse here (store rule) with a plain reason.
    state.cases.delete_task(&id).map_err(case_store_error)?;
    drop(guard);
    record_activity(&state, &user, &matter, "Task removed", task.title);
    Ok(Json(serde_json::json!({ "deleted": true })))
}

// ---------------------------------------------------------- fee entries ---

#[derive(Deserialize)]
pub struct FeeEntryRequest {
    pub expected_updated_at: Option<DateTime<Utc>>,
    pub kind: Option<String>,
    pub amount_paise: Option<i64>,
    pub description: Option<String>,
    pub entry_date: Option<DateTime<Utc>>,
    pub billable: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub minutes: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub rate_paise_per_hour: Option<Option<i64>>,
}

pub async fn list_fees(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
) -> Result<Json<Vec<FeeEntry>>, ApiError> {
    let (_, space_id) = fee_gate(&state, &user, &matter_id, false)?;
    Ok(Json(
        state.cases.list_fee_entries(&matter_id).into_iter()
            .filter(|x| x.space_id == space_id).collect(),
    ))
}

pub async fn create_fee(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
    Json(body): Json<FeeEntryRequest>,
) -> Result<Json<FeeEntry>, ApiError> {
    let guard = state.cases.mutation_guard();
    let (matter, space_id) = fee_gate(&state, &user, &matter_id, true)?;
    let kind = body.kind.unwrap_or_else(|| "fee".to_string());
    // A time entry's amount is derived in the store; sending one
    // is a client bug, refused plainly instead of silently ignored.
    if kind == "time" && body.amount_paise.is_some() {
        return Err(bad_request(
            "a time entry's amount_paise is derived from minutes and              rate_paise_per_hour — do not send it"
                .to_string(),
        ));
    }
    if kind != "time" && body.amount_paise.is_none() {
        return Err(bad_request("amount_paise is required".to_string()));
    }
    let now = Utc::now();
    let fee = state
        .cases
        .upsert_fee_entry_audited(FeeEntry {
            id: String::new(),
            matter_id,
            space_id,
            kind,
            amount_paise: body.amount_paise.unwrap_or(0),
            description: body.description.unwrap_or_default(),
            entry_date: body.entry_date.unwrap_or(now),
            billable: body.billable.unwrap_or(true),
            invoice_id: None,
            minutes: body.minutes.flatten(),
            rate_paise_per_hour: body.rate_paise_per_hour.flatten(),
            created_by: user.id.clone(),
            created_at: now,
            updated_at: now,
        }, money_audit(&user, &matter, Some("Fee entry added")))
        .map_err(case_store_error)?;
    drop(guard);
    Ok(Json(fee))
}

pub async fn update_fee(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<FeeEntryRequest>,
) -> Result<Json<FeeEntry>, ApiError> {
    let guard = state.cases.mutation_guard();
    let mut fee = state
        .cases
        .get_fee_entry(&id)
        .ok_or_else(|| not_found("fee entry not found"))?;
    let matter = fee_gate_record(&state, &user, &fee.matter_id, &fee.space_id, true)?;
    check_expected_required(body.expected_updated_at, fee.updated_at)?;
    if let Some(v) = body.kind {
        fee.kind = v;
    }
    if body.amount_paise.is_some() && fee.kind == "time" {
        return Err(bad_request(
            "a time entry's amount_paise is derived from minutes and              rate_paise_per_hour — do not send it"
                .to_string(),
        ));
    }
    if let Some(v) = body.amount_paise {
        fee.amount_paise = v;
    }
    if let Some(v) = body.description {
        fee.description = v;
    }
    if let Some(v) = body.entry_date {
        fee.entry_date = v;
    }
    if let Some(v) = body.billable {
        fee.billable = v;
    }
    if let Some(v) = body.minutes {
        fee.minutes = v;
    }
    if let Some(v) = body.rate_paise_per_hour {
        fee.rate_paise_per_hour = v;
    }
    // Switching away from time drops minutes/rate (the store
    // refuses them on fee/expense); the last derived amount stays
    // unless the patch carried a new one.
    if fee.kind != "time" && body.minutes.is_none() && body.rate_paise_per_hour.is_none() {
        fee.minutes = None;
        fee.rate_paise_per_hour = None;
    }
    let fee = state.cases
        .upsert_fee_entry_audited(fee, money_audit(&user, &matter, Some("Fee entry updated")))
        .map_err(case_store_error)?;
    drop(guard);
    Ok(Json(fee))
}

pub async fn delete_fee(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let guard = state.cases.mutation_guard();
    let fee = state
        .cases
        .get_fee_entry(&id)
        .ok_or_else(|| not_found("fee entry not found"))?;
    let matter = fee_gate_record(&state, &user, &fee.matter_id, &fee.space_id, true)?;
    check_expected_required(q.expected_updated_at, fee.updated_at)?;
    state.cases
        .delete_fee_entry_audited(&id, money_audit(&user, &matter, Some("Fee entry removed")))
        .map_err(case_store_error)?;
    drop(guard);
    Ok(Json(serde_json::json!({ "deleted": true })))
}

// ---------------------------------------------------- invoices/payments ---

/// Invoice as the API shows it: stored snapshot plus derived
/// totals in exact paise and the effective status (overdue is
/// derived from due_on, never stored stale).
#[derive(Serialize)]
pub struct InvoiceView {
    pub id: String,
    pub space_id: String,
    pub client_id: String,
    pub client_name: Option<String>,
    pub matter_id: Option<String>,
    pub matter_title: Option<String>,
    pub number: String,
    pub fee_entry_ids: Vec<String>,
    /// Subtotal derived from the linked fee entries.
    pub subtotal_paise: i64,
    pub tax_bps: i64,
    pub tax_paise: i64,
    pub total_paise: i64,
    pub paid_paise: i64,
    pub balance_paise: i64,
    pub status: String,
    pub issued_on: Option<DateTime<Utc>>,
    pub due_on: Option<DateTime<Utc>>,
    /// Fee lines frozen at send; empty on drafts/legacy invoices
    /// (render fee_entry_ids live then). Void keeps these.
    pub snapshot_lines: Vec<InvoiceLineSnapshot>,
    pub payments: Vec<ClientPayment>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn invoice_view(state: &AppState, invoice: &ClientInvoice) -> InvoiceView {
    let mut extras = state.cases.invoice_extras(std::slice::from_ref(invoice));
    invoice_view_grouped(state, invoice, extras.remove(&invoice.id).unwrap_or_default())
}

/// Grouped view: extras (fee ids, payments, paid sum) computed
/// once per request for all invoices, not scanned per invoice.
fn invoice_view_grouped(
    state: &AppState,
    invoice: &ClientInvoice,
    extras: InvoiceExtras,
) -> InvoiceView {
    let paid = extras.paid_paise;
    InvoiceView {
        id: invoice.id.clone(),
        space_id: invoice.space_id.clone(),
        client_id: invoice.client_id.clone(),
        // Sent invoice: the snapshot name/title, not today's.
        client_name: invoice.snapshot_client_name.clone()
            .or_else(|| state.cases.get_client(&invoice.client_id).map(|c| c.name)),
        matter_id: invoice.matter_id.clone(),
        matter_title: invoice.snapshot_matter_title.clone().or_else(|| invoice
            .matter_id
            .as_deref()
            .and_then(|id| state.matters.get(id))
            .map(|m| m.title)),
        number: invoice.number.clone(),
        fee_entry_ids: extras.fee_entry_ids,
        subtotal_paise: invoice.amount_paise,
        tax_bps: invoice.tax_bps,
        tax_paise: invoice.tax_paise,
        total_paise: invoice.total_paise(),
        paid_paise: paid,
        balance_paise: invoice.total_paise() - paid,
        status: effective_status_with_paid(invoice, paid, Utc::now()),
        issued_on: invoice.issued_on,
        due_on: invoice.due_on,
        snapshot_lines: invoice.snapshot_lines.clone(),
        payments: extras.payments,
        created_by: invoice.created_by.clone(),
        created_at: invoice.created_at,
        updated_at: invoice.updated_at,
    }
}

fn invoice_views(state: &AppState, invoices: Vec<ClientInvoice>) -> Vec<InvoiceView> {
    let mut extras = state.cases.invoice_extras(&invoices);
    invoices.iter()
        .map(|i| invoice_view_grouped(state, i, extras.remove(&i.id).unwrap_or_default()))
        .collect()
}

/// Gate an invoice addressed by id through its matter (fee gate,
/// same as Task 12). An invoice whose matter is gone or whose
/// Space no longer matches the matter's is a 404.
fn invoice_gate(
    state: &AppState,
    user: &legal_rag_auth::User,
    invoice: &ClientInvoice,
    write: bool,
) -> Result<Matter, ApiError> {
    let matter_id = invoice
        .matter_id
        .as_deref()
        .ok_or_else(|| not_found("invoice not found"))?;
    let (matter, space_id) = fee_gate(state, user, matter_id, write)?;
    if space_id != invoice.space_id {
        return Err(not_found("invoice not found"));
    }
    Ok(matter)
}

#[derive(Deserialize)]
pub struct InvoiceRequest {
    pub expected_updated_at: Option<DateTime<Utc>>,
    pub client_id: Option<String>,
    pub number: Option<String>,
    pub fee_entry_ids: Option<Vec<String>>,
    pub tax_bps: Option<i64>,
    pub status: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub issued_on: Option<Option<DateTime<Utc>>>,
    #[serde(default, deserialize_with = "double_option")]
    pub due_on: Option<Option<DateTime<Utc>>>,
}

pub async fn list_invoices(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
) -> Result<Json<Vec<InvoiceView>>, ApiError> {
    let (_, space_id) = fee_gate(&state, &user, &matter_id, false)?;
    let invoices: Vec<ClientInvoice> = state.cases.list_invoices(&matter_id)
        .into_iter().filter(|i| i.space_id == space_id).collect();
    Ok(Json(invoice_views(&state, invoices)))
}

pub async fn create_invoice(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
    Json(body): Json<InvoiceRequest>,
) -> Result<Json<InvoiceView>, ApiError> {
    let guard = state.cases.mutation_guard();
    let (matter, space_id) = fee_gate(&state, &user, &matter_id, true)?;
    // Client defaults to the matter's linked client; an explicit
    // one must be a client of this Space and must not contradict
    // the matter's link (billing the wrong client is the failure
    // this prevents).
    let client_id = clean(body.client_id.clone())
        .or_else(|| matter.client_id.clone())
        .ok_or_else(|| bad_request(
            "client_id is required — link a client to this workspace or pass client_id"
                .to_string(),
        ))?;
    if let Some(linked) = &matter.client_id {
        if linked != &client_id {
            return Err(bad_request(
                "client_id does not match the client linked to this workspace".to_string(),
            ));
        }
    }
    match state.cases.get_client(&client_id) {
        Some(c) if c.space_id == space_id => {}
        _ => return Err(bad_request("client not found in this Space".to_string())),
    }
    let fee_entry_ids = body.fee_entry_ids.clone().ok_or_else(|| {
        bad_request("fee_entry_ids is required — an invoice totals its linked fee entries".to_string())
    })?;
    let now = Utc::now();
    let invoice = state
        .cases
        .create_invoice_audited(
            ClientInvoice {
                id: String::new(),
                space_id,
                client_id,
                matter_id: Some(matter_id),
                number: body.number.clone().unwrap_or_default(),
                amount_paise: 0,
                tax_bps: body.tax_bps.unwrap_or(0),
                tax_paise: 0,
                status: "draft".to_string(),
                issued_on: body.issued_on.clone().flatten(),
                due_on: body.due_on.clone().flatten(),
                snapshot_client_name: None,
                snapshot_matter_title: None,
                snapshot_lines: Vec::new(),
                created_by: user.id.clone(),
                created_at: now,
                updated_at: now,
            },
            &fee_entry_ids,
            money_audit(&user, &matter, Some("Invoice created")),
        )
        .map_err(case_store_error)?;
    drop(guard);
    Ok(Json(invoice_view(&state, &invoice)))
}

pub async fn get_invoice(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<InvoiceView>, ApiError> {
    let invoice = state.cases.get_invoice(&id)
        .ok_or_else(|| not_found("invoice not found"))?;
    invoice_gate(&state, &user, &invoice, false)?;
    Ok(Json(invoice_view(&state, &invoice)))
}

pub async fn update_invoice(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<InvoiceRequest>,
) -> Result<Json<InvoiceView>, ApiError> {
    let guard = state.cases.mutation_guard();
    let mut invoice = state.cases.get_invoice(&id)
        .ok_or_else(|| not_found("invoice not found"))?;
    let matter = invoice_gate(&state, &user, &invoice, true)?;
    check_expected_required(body.expected_updated_at, invoice.updated_at)?;
    if let Some(client_id) = clean(body.client_id.clone()) {
        if client_id != invoice.client_id {
            return Err(bad_request("an invoice's client cannot be changed".to_string()));
        }
    }
    if let Some(v) = body.number.clone() {
        invoice.number = v;
    }
    if let Some(v) = body.tax_bps {
        invoice.tax_bps = v;
    }
    if let Some(v) = body.status.clone() {
        invoice.status = v;
    }
    if let Some(v) = body.issued_on.clone() {
        invoice.issued_on = v;
    }
    if let Some(v) = body.due_on.clone() {
        invoice.due_on = v;
    }
    // Capture hint only: the store freezes this title onto the
    // invoice when it leaves draft, and ignores it otherwise.
    invoice.snapshot_matter_title = Some(matter.title.clone());
    let invoice = state
        .cases
        .update_invoice_audited(
            invoice,
            body.fee_entry_ids.clone(),
            money_audit(&user, &matter, None),
        )
        .map_err(case_store_error)?;
    drop(guard);
    Ok(Json(invoice_view(&state, &invoice)))
}

pub async fn delete_invoice(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let guard = state.cases.mutation_guard();
    let invoice = state.cases.get_invoice(&id)
        .ok_or_else(|| not_found("invoice not found"))?;
    let matter = invoice_gate(&state, &user, &invoice, true)?;
    check_expected_required(q.expected_updated_at, invoice.updated_at)?;
    state.cases
        .delete_invoice_audited(&id, money_audit(&user, &matter, Some("Invoice deleted")))
        .map_err(case_store_error)?;
    drop(guard);
    Ok(Json(serde_json::json!({ "deleted": true })))
}

#[derive(Deserialize)]
pub struct PaymentRequest {
    /// Optimistic lock on the invoice version the payer saw.
    pub expected_updated_at: Option<DateTime<Utc>>,
    pub amount_paise: Option<i64>,
    pub paid_on: Option<DateTime<Utc>>,
    pub method: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub reference: Option<Option<String>>,
}

pub async fn list_payments(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<ClientPayment>>, ApiError> {
    let invoice = state.cases.get_invoice(&id)
        .ok_or_else(|| not_found("invoice not found"))?;
    invoice_gate(&state, &user, &invoice, false)?;
    Ok(Json(state.cases.list_payments(&id)))
}

pub async fn create_payment(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<PaymentRequest>,
) -> Result<Json<InvoiceView>, ApiError> {
    let guard = state.cases.mutation_guard();
    let invoice = state.cases.get_invoice(&id)
        .ok_or_else(|| not_found("invoice not found"))?;
    // Fee gate like Task 12, but a payment may land on a Closed
    // case: collecting money owed is not editing the case.
    let matter = invoice_gate(&state, &user, &invoice, false)?;
    check_expected_required(body.expected_updated_at, invoice.updated_at)?;
    let amount_paise = body.amount_paise
        .ok_or_else(|| bad_request("amount_paise is required".to_string()))?;
    let now = Utc::now();
    let payment = state
        .cases
        .add_payment_audited(ClientPayment {
            id: String::new(),
            space_id: invoice.space_id.clone(),
            invoice_id: id.clone(),
            amount_paise,
            paid_on: body.paid_on.unwrap_or(now),
            method: body.method.clone().unwrap_or_default(),
            reference: clean(body.reference.clone().flatten()),
            created_by: user.id.clone(),
            created_at: now,
            updated_at: now,
        }, money_audit(&user, &matter, Some("Payment recorded")))
        .map_err(case_store_error)?;
    let _ = payment;
    let invoice = state.cases.get_invoice(&id).unwrap_or(invoice);
    drop(guard);
    Ok(Json(invoice_view(&state, &invoice)))
}

pub async fn delete_payment(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<InvoiceView>, ApiError> {
    let guard = state.cases.mutation_guard();
    let payment = state.cases.get_payment(&id)
        .ok_or_else(|| not_found("payment not found"))?;
    let invoice = state.cases.get_invoice(&payment.invoice_id)
        .ok_or_else(|| not_found("payment not found"))?;
    let matter = invoice_gate(&state, &user, &invoice, false)?;
    check_expected_required(q.expected_updated_at, payment.updated_at)?;
    state.cases
        .delete_payment_audited(&id, money_audit(&user, &matter, Some("Payment removed")))
        .map_err(case_store_error)?;
    let invoice = state.cases.get_invoice(&invoice.id).unwrap_or(invoice);
    drop(guard);
    Ok(Json(invoice_view(&state, &invoice)))
}

/// Exact paise -> "₹1,23,456.78" (Indian grouping, string math).
/// The PDF renderer is Helvetica (no ₹ glyph, non-ASCII becomes
/// '?'), so PDF lines pass "Rs. " as the symbol instead.
fn fmt_paise(paise: i64, symbol: &str) -> String {
    let sign = if paise < 0 { "-" } else { "" };
    let digits = format!("{:03}", paise.unsigned_abs());
    let (int, frac) = digits.split_at(digits.len() - 2);
    let grouped = if int.len() <= 3 {
        int.to_string()
    } else {
        let (head, tail) = int.split_at(int.len() - 3);
        let mut parts: Vec<&str> = Vec::new();
        let mut rest = head;
        while rest.len() > 2 {
            let (a, b) = rest.split_at(rest.len() - 2);
            parts.push(b);
            rest = a;
        }
        parts.push(rest);
        parts.reverse();
        format!("{},{}", parts.join(","), tail)
    };
    format!("{sign}{symbol}{grouped}.{frac}")
}

fn csv_field(s: &str) -> String {
    // Spreadsheet formula injection: a cell starting (after
    // spaces/tabs) with = + - @, or with a tab/CR, becomes a live
    // formula in Excel/Sheets. Prefix a single quote so it reads
    // as text. Descriptions/names are editor-typed free text.
    let trimmed = s.trim_start_matches([' ', '\t']);
    let dangerous = trimmed.starts_with(['=', '+', '-', '@'])
        || s.starts_with(['\t', '\r']);
    let s = if dangerous { format!("'{s}") } else { s.to_string() };
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// Dates are entered/shown in Asia/Kolkata; a date-only IST
/// midnight is the previous UTC evening, so format in IST.
fn fmt_ist_date(d: Option<DateTime<Utc>>) -> String {
    let ist = chrono::FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
    d.map(|d| d.with_timezone(&ist).format("%d %b %Y").to_string())
        .unwrap_or_default()
}

#[derive(Deserialize)]
pub struct InvoiceExportQuery {
    pub format: Option<String>,
}

/// GET /api/v1/invoices/{id}/export?format=pdf|csv (default pdf):
/// the invoice rendered fresh through the existing exports path
/// (`text_to_pdf`), fee-gated like every invoice read — viewer /
/// ungranted editor 403, non-member 404, no admin bypass. CSV
/// carries raw paise columns beside the exact ₹ amounts.
pub async fn export_invoice(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Query(q): Query<InvoiceExportQuery>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let format = q.format.as_deref().unwrap_or("pdf");
    if !matches!(format, "pdf" | "csv") {
        return Err(bad_request(format!(
            "unknown export format “{format}” (invoice exports are pdf or csv)"
        )));
    }
    let invoice = state.cases.get_invoice(&id)
        .ok_or_else(|| not_found("invoice not found"))?;
    invoice_gate(&state, &user, &invoice, false)?;
    let view = invoice_view(&state, &invoice);
    // Frozen lines once sent; live linked fees only for drafts /
    // legacy invoices with no snapshot. Void keeps its lines.
    let fees: Vec<InvoiceLineSnapshot> = if !view.snapshot_lines.is_empty() {
        view.snapshot_lines.clone()
    } else {
        view.fee_entry_ids.iter()
            .filter_map(|fid| state.cases.get_fee_entry(fid))
            .map(|f| InvoiceLineSnapshot {
                fee_entry_id: f.id, description: f.description, kind: f.kind,
                entry_date: f.entry_date, amount_paise: f.amount_paise,
            }).collect()
    };
    let tax_label = {
        let whole = view.tax_bps / 100;
        let frac = format!("{:02}", (view.tax_bps % 100).abs());
        let frac = frac.trim_end_matches('0');
        if frac.is_empty() { format!("{whole}%") } else { format!("{whole}.{frac}%") }
    };
    let filename = crate::routes::exports::export_filename(
        &format!("invoice-{}", view.number), format, None);
    let (bytes, content_type): (Vec<u8>, &str) = if format == "csv" {
        let mut out = String::from("\u{feff}");
        let mut row = |cells: &[String]| {
            out.push_str(&cells.iter().map(|c| csv_field(c)).collect::<Vec<_>>().join(","));
            out.push('\n');
        };
        row(&["Invoice".into(), view.number.clone()]);
        row(&["Client".into(), view.client_name.clone().unwrap_or_default()]);
        row(&["Matter".into(), view.matter_title.clone().unwrap_or_default()]);
        row(&["Status".into(), view.status.clone()]);
        row(&["Issued".into(), fmt_ist_date(view.issued_on)]);
        row(&["Due".into(), fmt_ist_date(view.due_on)]);
        row(&[]);
        row(&["description".into(), "kind".into(), "date".into(),
              "amount_paise".into(), "amount".into()]);
        for fee in &fees {
            row(&[fee.description.clone(), fee.kind.clone(),
                  fmt_ist_date(Some(fee.entry_date)),
                  fee.amount_paise.to_string(), fmt_paise(fee.amount_paise, "₹")]);
        }
        for (label, paise) in [
            ("Subtotal".to_string(), view.subtotal_paise),
            (format!("Tax ({tax_label})"), view.tax_paise),
            ("Total".to_string(), view.total_paise),
            ("Paid".to_string(), view.paid_paise),
            ("Balance".to_string(), view.balance_paise),
        ] {
            row(&[label, String::new(), String::new(),
                  paise.to_string(), fmt_paise(paise, "₹")]);
        }
        if !view.payments.is_empty() {
            row(&[]);
            row(&["paid_on".into(), "method".into(), "reference".into(),
                  "amount_paise".into(), "amount".into()]);
            for p in &view.payments {
                row(&[fmt_ist_date(Some(p.paid_on)), p.method.clone(),
                      p.reference.clone().unwrap_or_default(),
                      p.amount_paise.to_string(), fmt_paise(p.amount_paise, "₹")]);
            }
        }
        (out.into_bytes(), "text/csv; charset=utf-8")
    } else {
        let mut lines = vec![
            format!("Invoice {}", view.number),
            String::new(),
            format!("Client: {}", view.client_name.clone().unwrap_or_default()),
            format!("Matter: {}", view.matter_title.clone().unwrap_or_default()),
            format!("Status: {}", view.status),
        ];
        if view.issued_on.is_some() {
            lines.push(format!("Issued: {}", fmt_ist_date(view.issued_on)));
        }
        if view.due_on.is_some() {
            lines.push(format!("Due: {}", fmt_ist_date(view.due_on)));
        }
        lines.push(String::new());
        for fee in &fees {
            lines.push(format!(
                "{} ({}, {}) - {}",
                if fee.description.is_empty() { fee.kind.clone() } else { fee.description.clone() },
                fee.kind, fmt_ist_date(Some(fee.entry_date)),
                fmt_paise(fee.amount_paise, "Rs. "),
            ));
        }
        lines.push(String::new());
        for (label, paise) in [
            ("Subtotal".to_string(), view.subtotal_paise),
            (format!("Tax ({tax_label})"), view.tax_paise),
            ("Total".to_string(), view.total_paise),
            ("Paid".to_string(), view.paid_paise),
            ("Balance".to_string(), view.balance_paise),
        ] {
            lines.push(format!("{label}: {}", fmt_paise(paise, "Rs. ")));
        }
        if !view.payments.is_empty() {
            lines.push(String::new());
            lines.push("Payments:".to_string());
            for p in &view.payments {
                lines.push(format!(
                    "{} - {}{}{}",
                    fmt_ist_date(Some(p.paid_on)),
                    fmt_paise(p.amount_paise, "Rs. "),
                    if p.method.is_empty() { String::new() } else { format!(" via {}", p.method) },
                    p.reference.as_deref().map(|r| format!(" ({r})")).unwrap_or_default(),
                ));
            }
        }
        (legal_rag_rag::text_to_pdf(&lines.join("\n")), "application/pdf")
    };
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, content_type.to_string()),
            (axum::http::header::CONTENT_DISPOSITION,
             format!("attachment; filename=\"{}\"", filename.replace(['"', '\\', '\n', '\r'], ""))),
        ],
        bytes,
    ).into_response())
}

#[derive(Deserialize)]
pub struct OutstandingQuery {
    pub space_id: Option<String>,
}

#[derive(Serialize)]
pub struct OutstandingView {
    pub invoices: Vec<InvoiceView>,
    pub total_outstanding_paise: i64,
    pub overdue_paise: i64,
    pub overdue_count: usize,
}

/// Practice-wide outstanding: sent/overdue invoices with a balance,
/// only in Spaces where the caller has fee access (owner / granted
/// editor — viewer and ungranted editor see none of it, no admin
/// bypass). `?space_id=` narrows to one Space: non-member 404,
/// member without fee access 403.
pub async fn outstanding(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<OutstandingQuery>,
) -> Result<Json<OutstandingView>, ApiError> {
    let only_space = q.space_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(space_id) = only_space {
        crate::spaces::fee_access_space(&state.spaces, space_id, &user.id)
            .map_err(crate::routes::matters::case_error)?;
    }
    // Fee-access Spaces computed once; only their invoices clone.
    let fee_spaces: std::collections::HashSet<String> = state.spaces.for_user(&user.id)
        .into_iter()
        .filter(|sp| only_space.is_none_or(|s| s == sp.id))
        .filter(|sp| crate::spaces::fee_access_space(&state.spaces, &sp.id, &user.id).is_ok())
        .map(|sp| sp.id)
        .collect();
    let fee_refs: std::collections::HashSet<&str> =
        fee_spaces.iter().map(String::as_str).collect();
    let matter_space: std::collections::HashMap<String, Option<String>> = state
        .matters.list().into_iter().map(|m| (m.id, m.space_id)).collect();
    let invoices: Vec<ClientInvoice> = state.cases.invoices_in_spaces(&fee_refs)
        .into_iter()
        // The matter must still exist in the same Space (same
        // stale-record rule as the other practice views).
        .filter(|i| {
            i.matter_id.as_deref().and_then(|id| matter_space.get(id))
                .is_some_and(|sid| sid.as_deref() == Some(i.space_id.as_str()))
        })
        .collect();
    let mut invoices: Vec<InvoiceView> = invoice_views(&state, invoices)
        .into_iter()
        .filter(|v| (v.status == "sent" || v.status == "overdue") && v.balance_paise > 0)
        .collect();
    invoices.sort_by(|a, b| match (a.due_on, b.due_on) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.created_at.cmp(&b.created_at),
    });
    Ok(Json(OutstandingView {
        total_outstanding_paise: sum_paise(invoices.iter().map(|v| v.balance_paise)),
        overdue_paise: sum_paise(invoices.iter()
            .filter(|v| v.status == "overdue")
            .map(|v| v.balance_paise)),
        overdue_count: invoices.iter().filter(|v| v.status == "overdue").count(),
        invoices,
    }))
}

#[derive(Deserialize)]
pub struct CasesQuery {
    pub court: Option<String>,
    pub stage: Option<String>,
    pub responsible: Option<String>,
    /// ISO instant: only cases whose next hearing or an open task
    /// falls before it.
    pub due_before: Option<String>,
    /// Closed cases are hidden by default; opt in to see them.
    pub include_closed: Option<bool>,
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
    let include_closed = q.include_closed.unwrap_or(false);
    // Visible matters first, then records grouped by matter in one
    // pass each — not a full scan per matter. Only records whose
    // Space still matches the matter's count (same rule as
    // reminders): a stale-space record is invisible.
    let matters: Vec<Matter> = state.matters.list().into_iter()
        .filter(|m| include_closed || m.status != "Closed")
        .filter(|m| require_case_read(&state, &user, m).is_ok())
        .collect();
    let space_of: std::collections::HashMap<&str, &str> = matters.iter()
        .map(|m| (m.id.as_str(), m.space_id.as_deref().unwrap_or_default()))
        .collect();
    let mut hearings_by: std::collections::HashMap<String, Vec<Hearing>> = Default::default();
    for h in state.cases.all_hearings() {
        if space_of.get(h.matter_id.as_str()) == Some(&h.space_id.as_str()) {
            hearings_by.entry(h.matter_id.clone()).or_default().push(h);
        }
    }
    let mut tasks_by: std::collections::HashMap<String, Vec<CaseTask>> = Default::default();
    for t in state.cases.all_tasks() {
        if space_of.get(t.matter_id.as_str()) == Some(&t.space_id.as_str()) {
            tasks_by.entry(t.matter_id.clone()).or_default().push(t);
        }
    }
    // Shared record test (includes fees/invoices): a fee-only
    // matter is a case here, in workload and in reports.
    let with_records = state.cases.matter_ids_with_records();
    let mut out: Vec<CaseSummary> = Vec::new();
    for matter in matters {
        let mut hearings = hearings_by.remove(&matter.id).unwrap_or_default();
        hearings.sort_by(|a, b| a.hearing_at.cmp(&b.hearing_at));
        let tasks = tasks_by.remove(&matter.id).unwrap_or_default();
        let has_records = with_records.contains(&(
            matter.id.clone(), matter.space_id.clone().unwrap_or_default()));
        if !matter.has_case_fields() && !has_records {
            continue;
        }
        if !eq_filter(&matter.court, &q.court)
            || !eq_filter(&matter.stage, &q.stage)
            || !eq_filter(&matter.responsible_user_id, &q.responsible)
        {
            continue;
        }
        let next_hearing = hearings.into_iter().find(|h| h.hearing_at >= now && h.outcome.is_none());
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
    /// Closed cases are excluded by default; opt in to see them.
    pub include_closed: Option<bool>,
    /// Open due tasks only, no hearings: the overdue-tasks route,
    /// exempt from the range cap below (open tasks are bounded by
    /// what is still open, hearings accumulate forever).
    pub tasks_only: Option<bool>,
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
    let tasks_only = q.tasks_only.unwrap_or(false);
    if !tasks_only && to - from > chrono::Duration::days(400) {
        return Err(bad_request(
            "calendar range is capped at 400 days; use tasks_only=true for open tasks over a longer range"
                .to_string(),
        ));
    }
    let include_closed = q.include_closed.unwrap_or(false);
    // matter id -> title, for exactly the matters the caller may
    // case-read; everything else is invisible, not just unlabelled.
    let visible: std::collections::HashMap<String, (String, String)> = state
        .matters
        .list()
        .into_iter()
        .filter(|m| include_closed || m.status != "Closed")
        .filter(|m| require_case_read(&state, &user, m).is_ok())
        .map(|m| (m.id, (m.title, m.space_id.unwrap_or_default())))
        .collect();
    let mut hearings: Vec<CalendarHearing> = if tasks_only {
        Vec::new()
    } else {
        state
        .cases
        .all_hearings()
        .into_iter()
        .filter(|h| h.hearing_at >= from && h.hearing_at <= to
            && !(h.hearing_at >= Utc::now() && h.outcome.is_some()))
        .filter_map(|h| {
            let (title, space_id) = visible.get(&h.matter_id)?;
            (space_id == &h.space_id).then(|| CalendarHearing {
                matter_title: title.clone(),
                hearing: h,
            })
        })
        .collect()
    };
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

// ------------------------------------------------------ CNR manual import ---

#[derive(Deserialize)]
pub struct CnrStatusRequest {
    pub stage: Option<String>,
    pub next_hearing_at: Option<DateTime<Utc>>,
    pub last_order_date: Option<DateTime<Utc>>,
    /// district | high_court, when the import also fixes which
    /// official portal this CNR belongs to.
    pub court_level: Option<String>,
}

/// Manual status import (Phase 4 Task 16, CNR spike v1): the
/// user checks the official eCourts portal themselves (human
/// solves the captcha there) and types stage / next hearing /
/// last order date back. The server makes NO external call —
/// no scraping, no polling. Writes land in the existing stage
/// and hearing fields, stamped source/checked-at/checked-by.
/// Case-write gate; Closed refused like other case writes.
pub async fn import_cnr_status(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(matter_id): Path<String>,
    Json(body): Json<CnrStatusRequest>,
) -> Result<Json<Matter>, ApiError> {
    let guard = state.cases.mutation_guard();
    let (matter, space_id) = gate(&state, &user, &matter_id, true)?;
    // No CNR, no "manual eCourts check" stamp: the check this
    // import claims cannot have happened without one.
    if matter.cnr.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return Err(bad_request(
            "add this case's CNR first — a manual eCourts check needs a CNR to check"
                .to_string()));
    }
    let stage = clean(body.stage);
    if stage.as_deref().is_some_and(|s| s.chars().count() > 500) {
        return Err(bad_request("stage is too long (max 500 characters)".to_string()));
    }
    if let Some(level) = &body.court_level {
        if !["district", "high_court"].contains(&level.trim()) {
            return Err(bad_request(
                "court_level must be district or high_court".to_string()));
        }
    }
    // Date sanity (IST calendar days): next hearing is today or
    // later (within ~5 years), last order is today or earlier,
    // and next is not before the last order.
    let today = ist_date(Utc::now());
    if let Some(next) = body.next_hearing_at {
        if !sane_next_date(ist_date(next), today) {
            return Err(bad_request(
                "next_hearing_at must be today or a future date".to_string()));
        }
    }
    if let Some(last) = body.last_order_date {
        if ist_date(last) > today {
            return Err(bad_request(
                "last_order_date cannot be in the future".to_string()));
        }
    }
    if let (Some(next), Some(last)) = (body.next_hearing_at, body.last_order_date) {
        if ist_date(next) < ist_date(last) {
            return Err(bad_request(
                "next_hearing_at cannot be before last_order_date".to_string()));
        }
    }
    if stage.is_none() && body.next_hearing_at.is_none() && body.last_order_date.is_none() {
        return Err(bad_request(
            "enter at least one of stage, next hearing date or last order date".to_string()));
    }
    let now = Utc::now();
    // Prepare the hearing change first (corrected date moves the
    // imported hearing, never duplicates it), then land matter
    // stamp + hearing in ONE acked batch in Postgres: a failure
    // leaves neither the stamp nor a half-import. JSON fallback
    // has no cross-file transaction, so the hearing lands first
    // and the stamp last — a retry converges to one hearing.
    let change = body.next_hearing_at.map(|next| state.cases.prepare_cnr_hearing(
        &matter_id, &space_id, next, stage.as_deref(), &user.id, now));
    let batched = state.cases.has_db();
    if !batched {
        if let Some(change) = &change {
            let change = crate::cases::CnrHearingChange {
                upserts: change.upserts.clone(), deletes: change.deletes.clone(),
            };
            state.cases.apply_cnr_hearing(change, false).map_err(case_store_error)?;
        }
    }
    let updated = state.matters.update_batched(
        &matter_id, None, None, None, None, None, None,
        crate::matters::CaseFieldUpdate {
            stage: stage.clone().map(Some),
            cnr_court_level: body.court_level.as_ref()
                .map(|l| Some(l.trim().to_string())),
            status_source: Some(Some("manual-ecourts".to_string())),
            status_checked_at: Some(Some(now)),
            status_checked_by: Some(Some(user.email.clone())),
            last_order_date: body.last_order_date.map(Some),
            ..Default::default()
        },
        if batched { change.as_ref().map(|c| c.write()) } else { None },
    ).map_err(crate::error::storage)?
        .ok_or_else(|| not_found("brief not found"))?;
    if batched {
        if let Some(change) = change {
            // Already acked in the batch above; memory only.
            state.cases.apply_cnr_hearing(change, true).map_err(case_store_error)?;
        }
    }
    drop(guard);
    record_activity(&state, &user, &matter, "Case status imported (manual eCourts check)",
        format!("source manual-ecourts, checked by {}{}",
            user.email,
            stage.as_deref().map(|s| format!(", stage {s}")).unwrap_or_default()));
    Ok(Json(updated))
}

// ---------------------------------------------------------------- reports ---

#[derive(Deserialize)]
pub struct ReportsQuery {
    pub space_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ReportBucket {
    /// Stage/court label; null = not set on the case.
    pub label: Option<String>,
    pub count: usize,
}

#[derive(Debug, Serialize)]
pub struct ReportMonth {
    /// IST calendar month, YYYY-MM.
    pub month: String,
    pub count: usize,
}

#[derive(Debug, Serialize)]
pub struct ReportFees {
    /// Sent/overdue/paid invoice totals (draft/void excluded).
    pub billed_paise: i64,
    pub collected_paise: i64,
    pub outstanding_paise: i64,
}

#[derive(Debug, Serialize)]
pub struct ReportsView {
    pub total_cases: usize,
    pub by_stage: Vec<ReportBucket>,
    pub by_court: Vec<ReportBucket>,
    pub hearings_by_month: Vec<ReportMonth>,
    /// Null when the caller has fee access in none of the
    /// in-scope Spaces — money stays behind the fee gate.
    pub fees: Option<ReportFees>,
}

fn buckets<'a>(values: impl Iterator<Item = Option<&'a str>>) -> Vec<ReportBucket> {
    let mut counts: std::collections::HashMap<Option<String>, usize> = Default::default();
    for v in values {
        *counts.entry(v.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
            .or_default() += 1;
    }
    let mut out: Vec<ReportBucket> = counts.into_iter()
        .map(|(label, count)| ReportBucket { label, count }).collect();
    out.sort_by(|a, b| b.count.cmp(&a.count)
        .then_with(|| a.label.is_none().cmp(&b.label.is_none()))
        .then_with(|| a.label.cmp(&b.label)));
    out
}

/// Reports (Phase 4 Task 17): cases by stage/court, hearings by
/// IST month, fees billed vs collected — over exactly the
/// caller's own Spaces (no admin bypass; a named Space the
/// caller is not in is a 404). Closed cases count (a practice
/// report, unlike the open-case list). Money aggregates only
/// Spaces where the caller passes the fee gate; with none,
/// `fees` is null rather than zero.
pub async fn reports(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<ReportsQuery>,
) -> Result<Json<ReportsView>, ApiError> {
    let mut spaces: Vec<crate::spaces::Space> = state.spaces.for_user(&user.id).into_iter()
        .filter(|sp| sp.role_of(&user.id).is_some_and(crate::spaces::valid_role))
        .collect();
    if let Some(space_id) = q.space_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        spaces.retain(|sp| sp.id == space_id);
        if spaces.is_empty() {
            return Err(not_found("space not found"));
        }
    }
    let space_ids: std::collections::HashSet<&str> =
        spaces.iter().map(|s| s.id.as_str()).collect();
    let hearings = state.cases.hearings_in_spaces(&space_ids);
    // Same shared case definition as the practice list (fees and
    // invoices count), Space still matching the matter's.
    let with_records = state.cases.matter_ids_with_records();
    let has_records = |m: &Matter| with_records.contains(&(
        m.id.clone(), m.space_id.clone().unwrap_or_default()));
    let cases: Vec<Matter> = state.matters.list().into_iter()
        .filter(|m| m.space_id.as_deref().is_some_and(|sid| space_ids.contains(sid)))
        .filter(|m| m.has_case_fields() || has_records(m))
        .collect();
    let case_space: std::collections::HashMap<&str, &str> = cases.iter()
        .map(|m| (m.id.as_str(), m.space_id.as_deref().unwrap_or_default()))
        .collect();
    let ist = chrono::FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap();
    let mut months: std::collections::BTreeMap<String, usize> = Default::default();
    for h in &hearings {
        if case_space.get(h.matter_id.as_str()) == Some(&h.space_id.as_str()) {
            *months.entry(h.hearing_at.with_timezone(&ist).format("%Y-%m").to_string())
                .or_default() += 1;
        }
    }
    let fee_spaces: std::collections::HashSet<&str> = spaces.iter()
        .filter(|sp| crate::spaces::fee_access_space(&state.spaces, &sp.id, &user.id).is_ok())
        .map(|sp| sp.id.as_str()).collect();
    let fees = if fee_spaces.is_empty() {
        None
    } else {
        let invoices: Vec<ClientInvoice> = state.cases.invoices_in_spaces(&fee_spaces)
            .into_iter()
            .filter(|i| i.matter_id.as_deref()
                .and_then(|id| case_space.get(id))
                .is_some_and(|sid| *sid == i.space_id))
            .collect();
        let billed: i64 = sum_paise(invoices.iter()
            .filter(|i| ["sent", "overdue", "paid"].contains(&i.status.as_str()))
            .map(|i| i.total_paise()));
        let billed_ids: std::collections::HashSet<&str> = invoices.iter()
            .filter(|i| ["sent", "overdue", "paid"].contains(&i.status.as_str()))
            .map(|i| i.id.as_str()).collect();
        let collected: i64 = sum_paise(state.cases.payments_in_spaces(&fee_spaces).iter()
            .filter(|p| billed_ids.contains(p.invoice_id.as_str()))
            .map(|p| p.amount_paise));
        Some(ReportFees {
            billed_paise: billed,
            collected_paise: collected,
            outstanding_paise: billed.saturating_sub(collected),
        })
    };
    Ok(Json(ReportsView {
        total_cases: cases.len(),
        by_stage: buckets(cases.iter().map(|m| m.stage.as_deref())),
        by_court: buckets(cases.iter().map(|m| m.court.as_deref())),
        hearings_by_month: months.into_iter()
            .map(|(month, count)| ReportMonth { month, count }).collect(),
        fees,
    }))
}

// --------------------------------------------------------------- workload ---

#[derive(Deserialize)]
pub struct WorkloadQuery {
    pub space_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WorkloadRow {
    pub space_id: String,
    pub space_name: String,
    /// Null = unassigned (no responsible/assignee, or one who is
    /// no longer an editor/owner member of the Space).
    pub user_id: Option<String>,
    pub email: Option<String>,
    pub role: Option<String>,
    /// Open (not Closed) cases this member is responsible for.
    pub open_cases: usize,
    /// Hearings without an outcome in the current IST week
    /// (Mon 00:00 – next Mon 00:00 Asia/Kolkata) on cases this
    /// member is responsible for.
    pub hearings_this_week: usize,
    /// Open tasks assigned to this member whose due instant has
    /// passed (closed cases excluded).
    pub overdue_tasks: usize,
}

#[derive(Serialize)]
pub struct WorkloadView {
    /// Current IST week bounds as UTC instants, [start, end).
    pub week_start: DateTime<Utc>,
    pub week_end: DateTime<Utc>,
    pub rows: Vec<WorkloadRow>,
}

/// Asia/Kolkata is UTC+05:30 year-round (no DST): fixed offset.
fn ist_week_bounds(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    use chrono::{Datelike, TimeZone};
    let ist = chrono::FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap();
    let today = now.with_timezone(&ist).date_naive();
    let monday = today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
    let start = ist.from_local_datetime(&monday.and_hms_opt(0, 0, 0).unwrap())
        .unwrap().with_timezone(&Utc);
    (start, start + chrono::Duration::days(7))
}

/// Per-member workload for exactly the Spaces passed in (the
/// handler passes only Spaces the caller belongs to — no admin
/// bypass). Rows for every editor/owner member, even at zero;
/// viewers cannot be assigned so they get no row, and work with
/// no valid assignee/responsible lands in one unassigned row
/// per Space (only when it holds something).
fn workload_rows(
    spaces: &[crate::spaces::Space],
    matters: &[Matter],
    hearings: &[Hearing],
    tasks: &[CaseTask],
    with_records: &std::collections::HashSet<(String, String)>,
    now: DateTime<Utc>,
) -> Vec<WorkloadRow> {
    let (week_start, week_end) = ist_week_bounds(now);
    let mut rows: Vec<WorkloadRow> = Vec::new();
    // (space_id, user_id) -> row index; unassigned keyed by None.
    let mut index: std::collections::HashMap<(String, Option<String>), usize> = Default::default();
    for space in spaces {
        for m in space.members.iter().filter(|m| crate::spaces::role_can_edit(&m.role)) {
            index.insert((space.id.clone(), Some(m.user_id.clone())), rows.len());
            rows.push(WorkloadRow {
                space_id: space.id.clone(), space_name: space.name.clone(),
                user_id: Some(m.user_id.clone()), email: Some(m.email.clone()),
                role: Some(m.role.clone()),
                open_cases: 0, hearings_this_week: 0, overdue_tasks: 0,
            });
        }
    }
    // Row for an assignee/responsible id, falling back to the
    // Space's unassigned row (created on first use).
    let mut row_for = |rows: &mut Vec<WorkloadRow>, space: &crate::spaces::Space,
                       user_id: &Option<String>| -> usize {
        let key = (space.id.clone(), user_id.clone());
        if let Some(&i) = index.get(&key) { return i; }
        let key = (space.id.clone(), None);
        if let Some(&i) = index.get(&key) { return i; }
        index.insert(key, rows.len());
        rows.push(WorkloadRow {
            space_id: space.id.clone(), space_name: space.name.clone(),
            user_id: None, email: None, role: None,
            open_cases: 0, hearings_this_week: 0, overdue_tasks: 0,
        });
        rows.len() - 1
    };
    // Open cases in these Spaces, same definition as the practice
    // list: not Closed, case fields or child records whose Space
    // still matches the matter's.
    let space_by_id: std::collections::HashMap<&str, &crate::spaces::Space> =
        spaces.iter().map(|s| (s.id.as_str(), s)).collect();
    // Shared record test (fees/invoices count), same as list/reports.
    let has_records = |m: &Matter| with_records.contains(&(
        m.id.clone(), m.space_id.clone().unwrap_or_default()));
    let open: std::collections::HashMap<&str, &Matter> = matters.iter()
        .filter(|m| m.status != "Closed")
        .filter(|m| m.space_id.as_deref().is_some_and(|sid| space_by_id.contains_key(sid)))
        .filter(|m| m.has_case_fields() || has_records(m))
        .map(|m| (m.id.as_str(), m)).collect();
    for m in open.values() {
        let space = space_by_id[m.space_id.as_deref().unwrap()];
        let i = row_for(&mut rows, space, &m.responsible_user_id);
        rows[i].open_cases += 1;
    }
    for h in hearings {
        if h.outcome.is_some() || h.hearing_at < week_start || h.hearing_at >= week_end {
            continue;
        }
        let Some(m) = open.get(h.matter_id.as_str()) else { continue };
        if m.space_id.as_deref() != Some(h.space_id.as_str()) { continue; }
        let i = row_for(&mut rows, space_by_id[h.space_id.as_str()], &m.responsible_user_id);
        rows[i].hearings_this_week += 1;
    }
    for t in tasks {
        if t.status != "open" || !t.due_at.is_some_and(|d| d < now) { continue; }
        let Some(m) = open.get(t.matter_id.as_str()) else { continue };
        if m.space_id.as_deref() != Some(t.space_id.as_str()) { continue; }
        let i = row_for(&mut rows, space_by_id[t.space_id.as_str()], &t.assignee_user_id);
        rows[i].overdue_tasks += 1;
    }
    // By Space, then member email, unassigned last in its Space.
    rows.sort_by(|a, b| a.space_name.cmp(&b.space_name)
        .then_with(|| a.email.is_none().cmp(&b.email.is_none()))
        .then_with(|| a.email.cmp(&b.email)));
    rows
}

/// Workload per member across the caller's Spaces, or one Space
/// (`?space_id=`; a Space the caller is not in — platform admins
/// included — is a 404, so its workload never leaks).
pub async fn workload(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<WorkloadQuery>,
) -> Result<Json<WorkloadView>, ApiError> {
    let mut spaces: Vec<crate::spaces::Space> = state.spaces.for_user(&user.id).into_iter()
        .filter(|sp| sp.role_of(&user.id).is_some_and(crate::spaces::valid_role))
        .collect();
    if let Some(space_id) = q.space_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        spaces.retain(|sp| sp.id == space_id);
        if spaces.is_empty() {
            return Err(not_found("space not found"));
        }
    }
    let now = Utc::now();
    let (week_start, week_end) = ist_week_bounds(now);
    let space_refs: std::collections::HashSet<&str> =
        spaces.iter().map(|s| s.id.as_str()).collect();
    Ok(Json(WorkloadView {
        week_start,
        week_end,
        rows: workload_rows(&spaces, &state.matters.list(),
            &state.cases.hearings_in_spaces(&space_refs),
            &state.cases.tasks_in_spaces(&space_refs),
            &state.cases.matter_ids_with_records(), now),
    }))
}

// -------------------------------------------------------------- reminders ---

#[derive(Serialize)]
pub struct ReminderView {
    #[serde(flatten)]
    pub reminder: crate::alerts::Reminder,
    pub matter_title: String,
}

/// In-app reminders due now (7d catch-up window / 1d /
/// morning-of / overdue up to 7d past, IST; in-app only — no
/// mail sender exists), only for
/// cases the caller may case-read — no admin bypass, and a record
/// whose Space no longer matches its matter's is invisible.
#[derive(Deserialize)]
pub struct RemindersQuery {
    pub include_closed: Option<bool>,
}

pub async fn reminders(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(q): Query<RemindersQuery>,
) -> Result<Json<Vec<ReminderView>>, ApiError> {
    let include_closed = q.include_closed.unwrap_or(false);
    let visible: std::collections::HashMap<String, (String, String)> = state
        .matters
        .list()
        .into_iter()
        .filter(|m| include_closed || m.status != "Closed")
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
        viewer_id: String,
        editor_id: String,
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
        court_cases: Arc::new(crate::court_cases::CourtCaseStore::new()),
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
        state.cases.attach_audit_sink(state.activity.clone());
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
            responsible_user_id: None,
            client_id: None,
            cnr_court_level: None,
            status_source: None,
            status_checked_at: None,
            status_checked_by: None,
            last_order_date: None,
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
            viewer_id: users[1].0.clone(),
            editor_id: users[4].0.clone(),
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
            next_date: None, next_hearing_id: None, order_document_id: None, source: None,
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
    /// Wave C #1: one PATCH combining unfiling with case fields must
    /// not strand case data outside any Space.
    #[tokio::test]
    async fn combined_unfile_and_case_fields_patch_is_refused() {
        let f = fixture().await;
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.plain_id),
            &f.owner,
            Some(serde_json::json!({ "space_id": "", "court": "Delhi High Court",
                "cnr": "DLHC010012342027" }))).await;
        assert_eq!(status, 403, "{body}");
        let matter = f.state.matters.get(&f.plain_id).unwrap();
        assert_eq!(matter.space_id.as_deref(), Some(f.space_id.as_str()));
        assert_eq!(matter.court, None, "no case fields may land");
        // Spaceless + empty space_id + case fields likewise.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.legacy_id),
            &f.owner,
            Some(serde_json::json!({ "space_id": "", "court": "Delhi High Court" }))).await;
        assert_eq!(status, 403);
    }

    /// Wave C #2: the API alone maintains the linked next hearing;
    /// correcting next_date moves it, the wrong date does not stay.
    #[tokio::test]
    async fn api_next_date_creates_and_corrects_linked_hearing() {
        let f = fixture().await;
        let (status, body) = call(&f, "POST",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.editor,
            Some(serde_json::json!({ "hearing_at": "2027-06-03T04:30:00Z",
                "purpose": "Arguments", "next_date": "2027-06-10T04:30:00Z" }))).await;
        assert_eq!(status, 200, "{body}");
        let hearing_id = body["id"].as_str().unwrap().to_string();
        assert!(body["next_hearing_id"].is_string(), "{body}");
        let (_, list) = call(&f, "GET",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner, None).await;
        assert_eq!(list.as_array().unwrap().len(), 2, "{list}");

        let (status, _) = call(&f, "PATCH", &format!("/api/v1/hearings/{hearing_id}"),
            &f.editor,
            Some(serde_json::json!({ "next_date": "2027-06-12T04:30:00Z" }))).await;
        assert_eq!(status, 200);
        let (_, list) = call(&f, "GET",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner, None).await;
        let dates: Vec<&str> = list.as_array().unwrap().iter()
            .map(|h| h["hearing_at"].as_str().unwrap()).collect();
        assert_eq!(dates, vec!["2027-06-03T04:30:00Z", "2027-06-12T04:30:00Z"], "{list}");
    }

    /// Wave C #6: ids and values are checked server-side.
    #[tokio::test]
    async fn case_validation_rejects_bad_ids_and_values() {
        let f = fixture().await;
        // Priority vocabulary.
        let (status, body) = call(&f, "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id), &f.owner,
            Some(serde_json::json!({ "title": "File", "priority": "urgent!!!" }))).await;
        assert_eq!(status, 400, "{body}");
        // Assignee must be a Space member.
        let (status, body) = call(&f, "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id), &f.owner,
            Some(serde_json::json!({ "title": "File", "assignee_user_id": "nobody" }))).await;
        assert_eq!(status, 400, "{body}");
        // Responsible person must be a Space member.
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner,
            Some(serde_json::json!({ "responsible_user_id": "nobody" }))).await;
        assert_eq!(status, 400, "{body}");
        // CNR shape (16 alphanumeric) and filing-date sane range.
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "cnr": "not-a-cnr" }))).await;
        assert_eq!(status, 400, "{body}");
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "filing_date": "2200-01-01T00:00:00Z" }))).await;
        assert_eq!(status, 400, "{body}");
        // next_date must be after hearing_at.
        let (status, body) = call(&f, "POST",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner,
            Some(serde_json::json!({ "hearing_at": "2027-06-10T04:30:00Z",
                "next_date": "2027-06-03T04:30:00Z" }))).await;
        assert_eq!(status, 400, "{body}");
        // order_document_id: unknown id and corpus doc both refused.
        let (status, _) = call(&f, "POST",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner,
            Some(serde_json::json!({ "hearing_at": "2027-06-10T04:30:00Z",
                "order_document_id": "no-such-doc" }))).await;
        assert_eq!(status, 404);
        let corpus = f.state.rag.process_document_complete_with_password(
            "corpus-order.txt", b"Corpus judgment text for order check.",
            None, None, None, Some("s3://corpus-bucket/corpus-order.txt".to_string()),
        ).await.unwrap().doc_id;
        let (status, _) = call(&f, "POST",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner,
            Some(serde_json::json!({ "hearing_at": "2027-06-10T04:30:00Z",
                "order_document_id": corpus }))).await;
        assert_eq!(status, 404, "corpus doc must never attach as an order");
    }

    /// Wave C #8: Closed cases leave the default list, calendar and
    /// reminders; include_closed opts back in.
    #[tokio::test]
    async fn closed_cases_hidden_by_default() {
        let f = fixture().await;
        let tomorrow = (Utc::now() + chrono::Duration::days(1)).to_rfc3339();
        let (status, _) = call(&f, "POST",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner,
            Some(serde_json::json!({ "hearing_at": tomorrow }))).await;
        assert_eq!(status, 200);
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "status": "Closed" }))).await;
        assert_eq!(status, 200);

        let (_, body) = call(&f, "GET", "/api/v1/cases", &f.owner, None).await;
        assert!(body.as_array().unwrap().iter()
            .all(|c| c["id"] != f.matter_id.as_str()), "closed in default list: {body}");
        let (_, body) = call(&f, "GET", "/api/v1/cases?include_closed=true",
            &f.owner, None).await;
        assert!(body.as_array().unwrap().iter()
            .any(|c| c["id"] == f.matter_id.as_str()), "include_closed: {body}");

        let from = (Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%dT%H:%M:%SZ");
        let to = (Utc::now() + chrono::Duration::days(7)).format("%Y-%m-%dT%H:%M:%SZ");
        let (_, body) = call(&f, "GET",
            &format!("/api/v1/cases/calendar?from={from}&to={to}"), &f.owner, None).await;
        assert!(body["hearings"].as_array().unwrap().is_empty(),
            "closed hearing in calendar: {body}");
        let (_, body) = call(&f, "GET", "/api/v1/cases/reminders", &f.owner, None).await;
        assert!(body.as_array().unwrap().iter()
            .all(|r| r["matter_id"] != f.matter_id.as_str()),
            "closed case reminding: {body}");
    }

    /// Wave C #10: a stale expected_updated_at is a plain 409.
    #[tokio::test]
    async fn stale_update_is_409() {
        let f = fixture().await;
        let (status, party) = call(&f, "POST",
            &format!("/api/v1/matters/{}/parties", f.matter_id), &f.owner,
            Some(serde_json::json!({ "name": "Rao", "role": "petitioner" }))).await;
        assert_eq!(status, 200, "{party}");
        let party_id = party["id"].as_str().unwrap().to_string();
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/parties/{party_id}"),
            &f.editor,
            Some(serde_json::json!({ "name": "Rao S.",
                "expected_updated_at": "2000-01-01T00:00:00Z" }))).await;
        assert_eq!(status, 409, "{body}");
        assert!(body["error"].as_str().unwrap_or("").contains("changed"), "{body}");
        // The current updated_at succeeds.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/parties/{party_id}"),
            &f.editor,
            Some(serde_json::json!({ "name": "Rao S.",
                "expected_updated_at": party["updated_at"] }))).await;
        assert_eq!(status, 200);
        // Matter case-details patch likewise.
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner,
            Some(serde_json::json!({ "court": "Bombay High Court",
                "expected_updated_at": "2000-01-01T00:00:00Z" }))).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(f.state.matters.get(&f.matter_id).unwrap().court.as_deref(),
            Some("Delhi High Court"), "stale write must not land");
    }

    /// Wave C #9: epoch-wide calendar is capped; tasks_only is the
    /// overdue-tasks route and never ships hearings.
    #[tokio::test]
    async fn calendar_range_cap_and_tasks_only() {
        let f = fixture().await;
        let (status, body) = call(&f, "GET",
            "/api/v1/cases/calendar?from=1970-01-01T00:00:00Z&to=2100-12-31T00:00:00Z",
            &f.owner, None).await;
        assert_eq!(status, 400, "{body}");
        let (status, _) = call(&f, "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id), &f.owner,
            Some(serde_json::json!({ "title": "Old task",
                "due_at": "2020-01-01T04:30:00Z" }))).await;
        assert_eq!(status, 200);
        let (status, body) = call(&f, "GET",
            "/api/v1/cases/calendar?from=1970-01-01T00:00:00Z&to=2100-12-31T00:00:00Z&tasks_only=true",
            &f.owner, None).await;
        assert_eq!(status, 200, "{body}");
        assert!(body["hearings"].as_array().unwrap().is_empty(), "{body}");
        assert_eq!(body["tasks"].as_array().unwrap().len(), 1, "{body}");
    }

    /// Wave C #5: delete/create races leave no orphan records.
    #[tokio::test]
    async fn delete_create_races_leave_no_orphans() {
        let f = fixture().await;
        for i in 0..10 {
            let matter = f.state.matters.create(
                &format!("Race {i}"), "", "Litigation", "", "owner@case.test",
                Some(f.space_id.clone())).unwrap();
            let del_path = format!("/api/v1/matters/{}", matter.id);
            let create_path = format!("/api/v1/matters/{}/hearings", matter.id);
            let (del, create) = tokio::join!(
                call(&f, "DELETE", &del_path, &f.owner, None),
                call(&f, "POST", &create_path,
                    &f.editor,
                    Some(serde_json::json!({ "hearing_at": "2027-06-03T04:30:00Z" }))),
            );
            assert_eq!(del.0, 200, "delete: {}", del.1);
            assert!(create.0 == 200 || create.0 == 404, "create: {}", create.1);
            assert!(f.state.matters.get(&matter.id).is_none());
            assert!(!f.state.cases.has_records(&matter.id),
                "orphan hearing after matter delete (iter {i})");
        }
        for i in 0..10 {
            let space = f.state.spaces.create(
                &format!("Race space {i}"), &f.owner_id, "owner@case.test").unwrap();
            f.state.spaces.upsert_member(
                &space.id, &f.state.auth.list_users().unwrap().iter()
                    .find(|u| u.email == "editor@case.test").unwrap().id,
                "editor@case.test", "editor").unwrap();
            let matter = f.state.matters.create(
                &format!("Space race {i}"), "", "Litigation", "", "owner@case.test",
                Some(space.id.clone())).unwrap();
            let del_path = format!("/api/v1/spaces/{}", space.id);
            let create_path = format!("/api/v1/matters/{}/parties", matter.id);
            let (del, create) = tokio::join!(
                call(&f, "DELETE", &del_path, &f.owner, None),
                call(&f, "POST", &create_path,
                    &f.editor,
                    Some(serde_json::json!({ "name": "Rao", "role": "petitioner" }))),
            );
            let space_gone = f.state.spaces.get(&space.id).is_none();
            if space_gone {
                assert_eq!(del.0, 200, "{}", del.1);
                assert!(!f.state.cases.has_records(&matter.id),
                    "party orphaned by space delete (iter {i}): create={}", create.1);
            } else {
                assert_eq!(create.0, 200, "create: {}", create.1);
                assert!(f.state.cases.has_records(&matter.id));
            }
        }
    }

    /// Wave C-b I4: admin combined move+case-fields needs actual
    /// target membership; status change on a case matter needs
    /// case-write, no admin bypass.
    #[tokio::test]
    async fn admin_no_bypass_combined_move_or_case_status() {
        let f = fixture().await;
        // Admin (not a Space member) moves a spaceless matter into
        // the Space and sets case fields in one PATCH: refused,
        // nothing lands.
        let plain = f.state.matters.create("Plain", "", "General", "",
            "owner@case.test", None).unwrap();
        let (status, body) = call(&f, "PATCH",
            &format!("/api/v1/matters/{}", plain.id), &f.admin,
            Some(serde_json::json!({ "space_id": f.space_id,
                "court": "Delhi High Court" }))).await;
        assert_eq!(status, 403, "{body}");
        let m = f.state.matters.get(&plain.id).unwrap();
        assert_eq!(m.space_id, None, "admin move+case-fields landed: {m:?}");
        // Admin changes status of a case matter: refused (404,
        // the case gate's non-member denial).
        let (status, body) = call(&f, "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id), &f.admin,
            Some(serde_json::json!({ "status": "Closed" }))).await;
        assert_eq!(status, 404, "{body}");
        assert_eq!(f.state.matters.get(&f.matter_id).unwrap().status, "Active");
        // Editor (case-write) can change it.
        let (status, _) = call(&f, "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id), &f.editor,
            Some(serde_json::json!({ "status": "On hold" }))).await;
        assert_eq!(status, 200);
    }

    /// Wave C-b I8: writes on a Closed case are refused plainly
    /// (reopen first); reopening itself works.
    #[tokio::test]
    async fn closed_case_writes_refused_until_reopened() {
        let f = fixture().await;
        let (status, _) = call(&f, "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id), &f.owner,
            Some(serde_json::json!({ "status": "Closed" }))).await;
        assert_eq!(status, 200);
        for (method, path, body) in [
            ("POST", format!("/api/v1/matters/{}/parties", f.matter_id),
                serde_json::json!({ "name": "Rao" })),
            ("POST", format!("/api/v1/matters/{}/hearings", f.matter_id),
                serde_json::json!({ "hearing_at": "2027-06-03T04:30:00Z" })),
            ("POST", format!("/api/v1/matters/{}/tasks", f.matter_id),
                serde_json::json!({ "title": "File" })),
            ("PATCH", format!("/api/v1/matters/{}", f.matter_id),
                serde_json::json!({ "court": "Bombay High Court" })),
        ] {
            let (status, body) = call(&f, method, &path, &f.owner, Some(body)).await;
            assert_eq!(status, 403, "{method} {path}: {body}");
            assert!(body["error"].as_str().unwrap_or("").contains("Closed"),
                "plain reason: {body}");
        }
        // Reopen, then writes work again.
        let (status, _) = call(&f, "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id), &f.owner,
            Some(serde_json::json!({ "status": "Active" }))).await;
        assert_eq!(status, 200);
        let (status, _) = call(&f, "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id), &f.owner,
            Some(serde_json::json!({ "title": "File" }))).await;
        assert_eq!(status, 200);
    }

    /// Wave C-b I7/minor: stale expected version on delete is a
    /// 409 and keeps the record; a viewer cannot be assignee.
    #[tokio::test]
    async fn stale_delete_409_and_viewer_assignee_refused() {
        let f = fixture().await;
        let (status, party) = call(&f, "POST",
            &format!("/api/v1/matters/{}/parties", f.matter_id), &f.owner,
            Some(serde_json::json!({ "name": "  Rao  " }))).await;
        assert_eq!(status, 200, "{party}");
        assert_eq!(party["name"], "Rao", "names trimmed: {party}");
        let party_id = party["id"].as_str().unwrap().to_string();
        let (status, body) = call(&f, "DELETE",
            &format!("/api/v1/parties/{party_id}?expected_updated_at=2000-01-01T00:00:00Z"),
            &f.owner, None).await;
        assert_eq!(status, 409, "{body}");
        assert!(f.state.cases.get_party(&party_id).is_some());
        let viewer_id = f.state.auth.list_users().unwrap().into_iter()
            .find(|u| u.email == "viewer@case.test").unwrap().id;
        let (status, body) = call(&f, "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id), &f.owner,
            Some(serde_json::json!({ "title": "File",
                "assignee_user_id": viewer_id }))).await;
        assert_eq!(status, 400, "viewer assignee: {body}");
    }

    /// Phase 2 Task 9: clients are Space-scoped case data — viewer
    /// reads, editor writes, owner deletes, non-members (incl. a
    /// platform admin) get 404, and a client linked from a matter
    /// cannot be deleted until unlinked.
    #[tokio::test]
    async fn clients_permission_matrix_and_matter_linking() {
        let f = fixture().await;
        let create = serde_json::json!({
            "space_id": f.space_id, "name": "Rao", "kind": "individual",
            "email": "rao@example.test", "phone": "+91 98100 00000",
        });
        // Create: viewer 403, outsider/admin (non-members) 404.
        let (status, _) = call(&f, "POST", "/api/v1/clients", &f.viewer, Some(create.clone())).await;
        assert_eq!(status, 403, "viewer create");
        for token in [&f.outsider, &f.admin] {
            let (status, _) = call(&f, "POST", "/api/v1/clients", token, Some(create.clone())).await;
            assert_eq!(status, 404, "non-member create");
        }
        // Validation: bad kind / email / blank name / missing space.
        for body in [
            serde_json::json!({ "space_id": f.space_id, "name": "X", "kind": "trust" }),
            serde_json::json!({ "space_id": f.space_id, "name": "X", "email": "nope" }),
            serde_json::json!({ "space_id": f.space_id, "name": "  " }),
            serde_json::json!({ "name": "X" }),
        ] {
            let (status, resp) = call(&f, "POST", "/api/v1/clients", &f.editor, Some(body)).await;
            assert_eq!(status, 400, "{resp}");
        }
        let (status, client) = call(&f, "POST", "/api/v1/clients", &f.editor, Some(create)).await;
        assert_eq!(status, 200, "{client}");
        let client_id = client["id"].as_str().unwrap().to_string();
        assert_eq!(client["space_id"], f.space_id.as_str());

        // List/get: members (incl. viewer) see it; outsider/admin
        // see an empty list and 404 on the record. ?space_id= for a
        // Space the caller is not in is 404, not an empty leak-check.
        for token in [&f.owner, &f.editor, &f.viewer] {
            let (status, body) = call(&f, "GET", "/api/v1/clients", token, None).await;
            assert_eq!(status, 200);
            assert_eq!(body.as_array().unwrap().len(), 1, "{body}");
            let (status, _) = call(&f, "GET", &format!("/api/v1/clients/{client_id}"), token, None).await;
            assert_eq!(status, 200);
        }
        for token in [&f.outsider, &f.admin] {
            let (status, body) = call(&f, "GET", "/api/v1/clients", token, None).await;
            assert_eq!(status, 200);
            assert!(body.as_array().unwrap().is_empty(), "client leaked: {body}");
            let (status, _) = call(&f, "GET", &format!("/api/v1/clients/{client_id}"), token, None).await;
            assert_eq!(status, 404);
            let (status, _) = call(&f, "GET",
                &format!("/api/v1/clients?space_id={}", f.space_id), token, None).await;
            assert_eq!(status, 404);
        }
        let (status, body) = call(&f, "GET",
            &format!("/api/v1/clients?space_id={}", f.space_id), &f.viewer, None).await;
        assert_eq!(status, 200);
        assert_eq!(body.as_array().unwrap().len(), 1);

        // Patch: viewer 403, outsider 404, stale version 409,
        // editor succeeds and can clear a field with null.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/clients/{client_id}"),
            &f.viewer, Some(serde_json::json!({ "name": "Nope" }))).await;
        assert_eq!(status, 403);
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/clients/{client_id}"),
            &f.outsider, Some(serde_json::json!({ "name": "Nope" }))).await;
        assert_eq!(status, 404);
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/clients/{client_id}"),
            &f.editor, Some(serde_json::json!({ "name": "Rao S.",
                "expected_updated_at": "2000-01-01T00:00:00Z" }))).await;
        assert_eq!(status, 409);
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/clients/{client_id}"),
            &f.editor, Some(serde_json::json!({ "name": "Rao S.", "phone": null,
                "expected_updated_at": client["updated_at"] }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["name"], "Rao S.");
        assert!(body["phone"].is_null(), "{body}");

        // Matter linking via PATCH: viewer 403, unknown id 400, a
        // client from another Space 400 (same message, no leak),
        // legacy spaceless matter 403, editor in the Space succeeds.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.viewer, Some(serde_json::json!({ "client_id": client_id }))).await;
        assert_eq!(status, 403, "viewer link");
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.editor, Some(serde_json::json!({ "client_id": "no-such-client" }))).await;
        assert_eq!(status, 400, "unknown client");
        let (status, space2) = call(&f, "POST", "/api/v1/spaces", &f.owner,
            Some(serde_json::json!({ "name": "Other Chamber" }))).await;
        assert_eq!(status, 200, "{space2}");
        let (status, other) = call(&f, "POST", "/api/v1/clients", &f.owner,
            Some(serde_json::json!({ "space_id": space2["id"], "name": "Other" }))).await;
        assert_eq!(status, 200, "{other}");
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.editor, Some(serde_json::json!({ "client_id": other["id"] }))).await;
        assert_eq!(status, 400, "cross-Space client");
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.legacy_id),
            &f.owner, Some(serde_json::json!({ "client_id": client_id }))).await;
        assert_eq!(status, 403, "legacy matter link");
        // A Space holding clients cannot be deleted (orphan guard).
        let (status, _) = call(&f, "DELETE",
            &format!("/api/v1/spaces/{}", space2["id"].as_str().unwrap()), &f.owner, None).await;
        assert_eq!(status, 403, "space delete with clients");
        // Combined move-into-Space + link in one PATCH works for a
        // spaceless matter (target-Space client, editor member).
        let (status, fresh) = call(&f, "POST", "/api/v1/matters", &f.owner,
            Some(serde_json::json!({ "title": "Fresh workspace" }))).await;
        assert_eq!(status, 200, "{fresh}");
        let fresh_id = fresh["id"].as_str().unwrap().to_string();
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{fresh_id}"),
            &f.owner, Some(serde_json::json!({
                "space_id": f.space_id, "client_id": client_id }))).await;
        assert_eq!(status, 200, "combined move+link: {body}");
        assert_eq!(body["client_id"], client_id.as_str());
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{fresh_id}"),
            &f.owner, Some(serde_json::json!({ "client_id": null }))).await;
        assert_eq!(status, 200);
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.editor, Some(serde_json::json!({ "client_id": client_id }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["client_id"], client_id.as_str());
        // client_id is case data: stripped for a non-member admin.
        let (status, body) = call(&f, "GET", &format!("/api/v1/matters/{}", f.matter_id),
            &f.admin, None).await;
        assert_eq!(status, 200, "{body}");
        assert!(body["client_id"].is_null(), "client_id leaked to admin: {body}");

        // Delete: editor/viewer 403 (owner-only), outsider 404,
        // owner refused 409 while the matter links, then unlink
        // (null) and owner delete succeeds.
        for (token, want) in [(&f.editor, 403), (&f.viewer, 403), (&f.outsider, 404)] {
            let (status, _) = call(&f, "DELETE", &format!("/api/v1/clients/{client_id}"),
                token, None).await;
            assert_eq!(status, want);
        }
        let (status, body) = call(&f, "DELETE", &format!("/api/v1/clients/{client_id}"),
            &f.owner, None).await;
        assert_eq!(status, 409, "linked delete: {body}");
        assert!(f.state.cases.get_client(&client_id).is_some());
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.editor, Some(serde_json::json!({ "client_id": null }))).await;
        assert_eq!(status, 200, "{body}");
        assert!(body["client_id"].is_null());
        let (status, _) = call(&f, "DELETE", &format!("/api/v1/clients/{client_id}"),
            &f.owner, None).await;
        assert_eq!(status, 200);
        let (status, _) = call(&f, "GET", &format!("/api/v1/clients/{client_id}"),
            &f.owner, None).await;
        assert_eq!(status, 404);

        // Audit: client changes are case-kind Activity entries.
        let titles: Vec<String> = f.state.activity.all().into_iter()
            .filter(|e| e.kind == "case")
            .map(|e| e.title)
            .collect();
        for want in ["Client added", "Client updated", "Client removed"] {
            assert!(titles.iter().any(|t| t == want), "missing audit {want}: {titles:?}");
        }
    }

    /// Phase 2 Task 11: assignee (task) and responsible (case)
    /// must be an editor/owner member of the Space — a real user
    /// outside the Space, and a viewer member, are both refused.
    #[tokio::test]
    async fn assignee_must_be_space_member() {
        let f = fixture().await;
        let id_of = |email: &str| f.state.auth.list_users().unwrap().into_iter()
            .find(|u| u.email == email).unwrap().id;
        let (outsider_id, viewer_id, editor_id) = (
            id_of("outsider@case.test"), id_of("viewer@case.test"), id_of("editor@case.test"));
        for bad in [&outsider_id, &viewer_id] {
            let (status, body) = call(&f, "POST",
                &format!("/api/v1/matters/{}/tasks", f.matter_id), &f.owner,
                Some(serde_json::json!({ "title": "File", "assignee_user_id": bad }))).await;
            assert_eq!(status, 400, "assignee {bad}: {body}");
            let (status, body) = call(&f, "PATCH",
                &format!("/api/v1/matters/{}", f.matter_id), &f.owner,
                Some(serde_json::json!({ "responsible_user_id": bad }))).await;
            assert_eq!(status, 400, "responsible {bad}: {body}");
        }
        // Editor member: both assignments stick; reassigning the
        // task to an outsider is refused and keeps the editor.
        let (status, task) = call(&f, "POST",
            &format!("/api/v1/matters/{}/tasks", f.matter_id), &f.owner,
            Some(serde_json::json!({ "title": "File", "assignee_user_id": editor_id }))).await;
        assert_eq!(status, 200, "{task}");
        assert_eq!(task["assignee_user_id"], editor_id.as_str());
        let task_id = task["id"].as_str().unwrap().to_string();
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/tasks/{task_id}"), &f.owner,
            Some(serde_json::json!({ "assignee_user_id": outsider_id }))).await;
        assert_eq!(status, 400);
        assert_eq!(f.state.cases.get_task(&task_id).unwrap().assignee_user_id.as_deref(),
            Some(editor_id.as_str()));
        let (status, body) = call(&f, "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id), &f.owner,
            Some(serde_json::json!({ "responsible_user_id": editor_id }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["responsible_user_id"], editor_id.as_str());
    }

    /// Phase 2 Task 11: workload counts, IST week = Mon 00:00 to
    /// next Mon 00:00 Asia/Kolkata. 2027-01-06 is a Wednesday, so
    /// the week is [2027-01-03T18:30Z, 2027-01-10T18:30Z).
    #[test]
    fn workload_counts_ist_week_boundary() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let now = at("2027-01-06T04:30:00Z"); // Wed 10:00 IST
        assert_eq!(ist_week_bounds(now),
            (at("2027-01-03T18:30:00Z"), at("2027-01-10T18:30:00Z")));
        // Sunday 23:59 IST still belongs to the week ending that
        // night; Monday 00:00 IST starts the next.
        assert_eq!(ist_week_bounds(at("2027-01-10T18:29:00Z")).0, at("2027-01-03T18:30:00Z"));
        assert_eq!(ist_week_bounds(at("2027-01-10T18:30:00Z")).0, at("2027-01-10T18:30:00Z"));

        let member = |id: &str, role: &str| crate::spaces::SpaceMember {
            user_id: id.into(), email: format!("{id}@case.test"), role: role.into(), fee_access: false,
        };
        let space = crate::spaces::Space {
            id: "s1".into(), name: "Chamber".into(), owner_id: "owner".into(),
            members: vec![member("owner", "owner"), member("editor", "editor"),
                          member("viewer", "viewer")],
            created_at: now, updated_at: now,
        };
        let matter = |id: &str, resp: Option<&str>, closed: bool, case: bool| {
            let mut m = seeded_matter(id, id, Some("s1".into()), case);
            m.responsible_user_id = resp.map(str::to_string);
            if closed { m.status = "Closed".into(); }
            m
        };
        let matters = vec![
            matter("m1", Some("owner"), false, true),
            matter("m2", Some("editor"), false, true),
            matter("m3", None, false, true),
            matter("m4", Some("owner"), true, true),
            // Responsible set is itself a case field, so a truly
            // plain workspace has none and is not an open case.
            matter("m5", None, false, false),
        ];
        let hearing = |id: &str, matter_id: &str, when: &str, outcome: bool| Hearing {
            id: id.into(), matter_id: matter_id.into(), space_id: "s1".into(),
            hearing_at: at(when), court: None, bench: None, purpose: String::new(),
            outcome: outcome.then(|| "Adjourned".to_string()), next_date: None,
            next_hearing_id: None, order_document_id: None, source: None,
            created_by: "owner".into(), created_at: now, updated_at: now,
        };
        let hearings = vec![
            hearing("h-start", "m1", "2027-01-03T18:30:00Z", false), // Mon 00:00 IST: in
            hearing("h-before", "m1", "2027-01-03T18:29:00Z", false), // Sun 23:59 IST: out
            hearing("h-sunday", "m1", "2027-01-10T18:29:00Z", false), // Sun 23:59 IST: in
            hearing("h-next", "m1", "2027-01-10T18:30:00Z", false), // next Mon: out
            hearing("h-done", "m2", "2027-01-07T04:30:00Z", true), // outcome: history
            hearing("h-closed", "m4", "2027-01-07T04:30:00Z", false),
            hearing("h-unassigned", "m3", "2027-01-08T04:30:00Z", false),
        ];
        let task = |id: &str, matter_id: &str, assignee: Option<&str>,
                    due: &str, status: &str| CaseTask {
            id: id.into(), matter_id: matter_id.into(), space_id: "s1".into(),
            title: id.into(), due_at: Some(at(due)),
            assignee_user_id: assignee.map(str::to_string), status: status.into(),
            priority: "normal".into(), kind: "task".into(), completed_at: None,
            completion_note: None, created_by: "owner".into(),
            created_at: now, updated_at: now,
        };
        let tasks = vec![
            task("t-overdue", "m1", Some("editor"), "2027-01-05T04:30:00Z", "open"),
            task("t-done", "m1", Some("editor"), "2027-01-05T04:30:00Z", "done"),
            task("t-future", "m2", Some("editor"), "2027-01-09T04:30:00Z", "open"),
            task("t-unassigned", "m3", None, "2027-01-01T04:30:00Z", "open"),
            task("t-closed", "m4", Some("owner"), "2027-01-01T04:30:00Z", "open"),
            // Assignee who is only a viewer (legacy data): unassigned.
            task("t-viewer", "m2", Some("viewer"), "2027-01-01T04:30:00Z", "open"),
        ];
        let rows = workload_rows(&[space], &matters, &hearings, &tasks,
            &Default::default(), now);
        let row = |user: Option<&str>| rows.iter()
            .find(|r| r.user_id.as_deref() == user)
            .unwrap_or_else(|| panic!("row {user:?} in {rows:?}"));
        assert_eq!((row(Some("owner")).open_cases, row(Some("owner")).hearings_this_week,
                    row(Some("owner")).overdue_tasks), (1, 2, 0));
        assert_eq!((row(Some("editor")).open_cases, row(Some("editor")).hearings_this_week,
                    row(Some("editor")).overdue_tasks), (1, 0, 1));
        assert_eq!((row(None).open_cases, row(None).hearings_this_week,
                    row(None).overdue_tasks), (1, 1, 2));
        assert!(rows.iter().all(|r| r.user_id.as_deref() != Some("viewer")),
            "viewers cannot be assigned, so no viewer row: {rows:?}");
    }

    /// Phase 2 Task 11: only Space members see that Space's
    /// workload — outsider and platform admin get no rows, and a
    /// named Space they are not in is a plain 404.
    #[tokio::test]
    async fn workload_only_members_no_admin_bypass() {
        let f = fixture().await;
        for token in [&f.owner, &f.editor, &f.viewer] {
            let (status, body) = call(&f, "GET",
                &format!("/api/v1/cases/workload?space_id={}", f.space_id), token, None).await;
            assert_eq!(status, 200, "{body}");
            let owner_row = body["rows"].as_array().unwrap().iter()
                .find(|r| r["user_id"] == f.owner_id.as_str()).expect("owner row");
            assert_eq!(owner_row["open_cases"], 1, "{body}");
            assert!(body["week_start"].is_string() && body["week_end"].is_string());
        }
        for token in [&f.outsider, &f.admin] {
            let (status, body) = call(&f, "GET", "/api/v1/cases/workload", token, None).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["rows"].as_array().unwrap().len(), 0, "no bypass: {body}");
            let (status, _) = call(&f, "GET",
                &format!("/api/v1/cases/workload?space_id={}", f.space_id), token, None).await;
            assert_eq!(status, 404);
        }
    }

    /// Phase 3 Task 12: viewer and ungranted editor cannot read or
    /// write fees; owner can. Non-member/admin 404, legacy 403.
    #[tokio::test]
    async fn viewer_cannot_read_fees() {
        let f = fixture().await;
        let fees = format!("/api/v1/matters/{}/fees", f.matter_id);
        let (status, body) = call(&f, "POST", &fees, &f.owner, Some(serde_json::json!({
            "kind": "fee", "amount_paise": 150000, "description": "Appearance",
            "entry_date": "2027-01-05T00:00:00Z" }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["amount_paise"], 150000);
        let fee_id = body["id"].as_str().unwrap().to_string();

        for token in [&f.viewer, &f.editor] {
            let (status, body) = call(&f, "GET", &fees, token, None).await;
            assert_eq!(status, 403, "read denied: {body}");
            assert!(body["error"].as_str().unwrap_or("").contains("fee access"),
                "plain reason: {body}");
            let (status, _) = call(&f, "POST", &fees, token, Some(serde_json::json!({
                "kind": "fee", "amount_paise": 1 }))).await;
            assert_eq!(status, 403, "write denied");
            let (status, _) = call(&f, "PATCH", &format!("/api/v1/fees/{fee_id}"),
                token, Some(serde_json::json!({ "amount_paise": 1 }))).await;
            assert_eq!(status, 403, "patch denied");
            let (status, _) = call(&f, "DELETE", &format!("/api/v1/fees/{fee_id}"),
                token, None).await;
            assert_eq!(status, 403, "delete denied");
        }
        for token in [&f.outsider, &f.admin] {
            let (status, _) = call(&f, "GET", &fees, token, None).await;
            assert_eq!(status, 404, "no admin bypass / no leak");
        }
        let (status, _) = call(&f, "GET",
            &format!("/api/v1/matters/{}/fees", f.legacy_id), &f.owner, None).await;
        assert_eq!(status, 403, "legacy spaceless");
        let (status, body) = call(&f, "GET", &fees, &f.owner, None).await;
        assert_eq!(status, 200);
        assert_eq!(body.as_array().unwrap().len(), 1);

        // Fee audit detail (amounts) must not reach the viewer's
        // matter timeline, though ordinary case activity does.
        let (status, body) = call(&f, "GET",
            &format!("/api/v1/matters/{}/timeline", f.matter_id), &f.viewer, None).await;
        assert_eq!(status, 200, "{body}");
        assert!(!body.to_string().contains("150000"),
            "fee amount leaked to viewer timeline: {body}");
        let (status, body) = call(&f, "GET",
            &format!("/api/v1/matters/{}/timeline", f.matter_id), &f.owner, None).await;
        assert_eq!(status, 200);
        assert!(body.to_string().contains("Fee entry added"),
            "owner sees fee audit: {body}");
    }

    /// Phase 3 Task 12 grant flow: only the Space owner grants /
    /// revokes (no admin), only to editors; granted editor gets
    /// full fee CRUD incl. derived time entries; negative amounts
    /// 400; stale patch/delete 409; closed case refuses writes.
    #[tokio::test]
    async fn fee_grant_flow_and_money_rules() {
        let f = fixture().await;
        let fees = format!("/api/v1/matters/{}/fees", f.matter_id);
        let grant = format!("/api/v1/spaces/{}/members/{}/fee-access",
            f.space_id, f.editor_id);

        // Editor cannot self-grant; admin cannot grant; viewer
        // cannot be granted.
        let (status, _) = call(&f, "PATCH", &grant, &f.editor,
            Some(serde_json::json!({ "granted": true }))).await;
        assert_eq!(status, 403, "self-grant");
        let (status, _) = call(&f, "PATCH", &grant, &f.admin,
            Some(serde_json::json!({ "granted": true }))).await;
        assert!(status == 403 || status == 404, "admin grant: {status}");
        let (status, body) = call(&f, "PATCH",
            &format!("/api/v1/spaces/{}/members/{}/fee-access", f.space_id, f.viewer_id),
            &f.owner, Some(serde_json::json!({ "granted": true }))).await;
        assert_eq!(status, 400, "viewer grant refused: {body}");

        // Owner grants; the Space payload shows the flag.
        let (status, body) = call(&f, "PATCH", &grant, &f.owner,
            Some(serde_json::json!({ "granted": true }))).await;
        assert_eq!(status, 200, "{body}");
        let member = body["members"].as_array().unwrap().iter()
            .find(|m| m["user_id"] == f.editor_id.as_str()).unwrap();
        assert_eq!(member["fee_access"], true, "{body}");

        // Granted editor: negative rejected, time derived exactly.
        let (status, body) = call(&f, "POST", &fees, &f.editor, Some(serde_json::json!({
            "kind": "fee", "amount_paise": -100 }))).await;
        assert_eq!(status, 400, "negative: {body}");
        let (status, body) = call(&f, "POST", &fees, &f.editor, Some(serde_json::json!({
            "kind": "time", "minutes": 90, "rate_paise_per_hour": 200000,
            "description": "Drafting" }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["amount_paise"], 300000, "derived paise: {body}");
        let fee_id = body["id"].as_str().unwrap().to_string();
        let updated_at = body["updated_at"].as_str().unwrap().to_string();

        // Stale optimistic-lock version: 409, record kept.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/fees/{fee_id}"),
            &f.editor, Some(serde_json::json!({
                "expected_updated_at": "2000-01-01T00:00:00Z", "minutes": 60 }))).await;
        assert_eq!(status, 409);
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/fees/{fee_id}"),
            &f.editor, Some(serde_json::json!({
                "expected_updated_at": updated_at, "minutes": 60 }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["amount_paise"], 200000, "re-derived on patch: {body}");

        // Closed case: fee writes refused, reads still allowed.
        let (status, _) = call(&f, "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id), &f.owner,
            Some(serde_json::json!({ "status": "Closed" }))).await;
        assert_eq!(status, 200);
        for (method, path, body) in [
            ("POST", fees.clone(), Some(serde_json::json!({
                "kind": "fee", "amount_paise": 1 }))),
            ("PATCH", format!("/api/v1/fees/{fee_id}"),
                Some(serde_json::json!({ "description": "x" }))),
            ("DELETE", format!("/api/v1/fees/{fee_id}"), None),
        ] {
            let (status, body) = call(&f, method, &path, &f.editor, body).await;
            assert_eq!(status, 403, "closed {method}: {body}");
            assert!(body["error"].as_str().unwrap_or("").contains("Closed"), "{body}");
        }
        let (status, _) = call(&f, "GET", &fees, &f.editor, None).await;
        assert_eq!(status, 200, "closed read allowed");
        let (status, _) = call(&f, "PATCH",
            &format!("/api/v1/matters/{}", f.matter_id), &f.owner,
            Some(serde_json::json!({ "status": "Active" }))).await;
        assert_eq!(status, 200);

        // Revoke: editor loses read+write immediately.
        let (status, _) = call(&f, "PATCH", &grant, &f.owner,
            Some(serde_json::json!({ "granted": false }))).await;
        assert_eq!(status, 200);
        let (status, _) = call(&f, "GET", &fees, &f.editor, None).await;
        assert_eq!(status, 403, "revoked read");
        let (status, _) = call(&f, "DELETE", &format!("/api/v1/fees/{fee_id}"),
            &f.editor, None).await;
        assert_eq!(status, 403, "revoked delete");
        // Owner deletes (money delete carries the version, A15).
        let fee_v = f.state.cases.get_fee_entry(&fee_id).unwrap()
            .updated_at.to_rfc3339().replace('+', "%2B");
        let (status, _) = call(&f, "DELETE",
            &format!("/api/v1/fees/{fee_id}?expected_updated_at={fee_v}"),
            &f.owner, None).await;
        assert_eq!(status, 200);
        assert!(f.state.cases.list_fee_entries(&f.matter_id).is_empty());
    }

    /// Phase 3 Task 13: invoice lifecycle under the fee gate —
    /// derived paise total, unique number, stale 409, overdue
    /// derived, partial + overpayment, void-after-payment refused,
    /// outstanding practice view, client/matter delete blocked by
    /// invoices, case_fee audit hidden from the viewer timeline.
    #[tokio::test]
    async fn invoice_payment_flow_fee_gate_and_outstanding() {
        let f = fixture().await;
        let (status, client) = call(&f, "POST", "/api/v1/clients", &f.editor,
            Some(serde_json::json!({ "space_id": f.space_id, "name": "Rao" }))).await;
        assert_eq!(status, 200, "{client}");
        let client_id = client["id"].as_str().unwrap().to_string();
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "client_id": client_id }))).await;
        assert_eq!(status, 200);
        let fees = format!("/api/v1/matters/{}/fees", f.matter_id);
        let mut fee_ids = Vec::new();
        for amount in [100_000, 55_555] {
            let (status, body) = call(&f, "POST", &fees, &f.owner, Some(serde_json::json!({
                "kind": "fee", "amount_paise": amount }))).await;
            assert_eq!(status, 200, "{body}");
            fee_ids.push(body["id"].as_str().unwrap().to_string());
        }
        let invoices = format!("/api/v1/matters/{}/invoices", f.matter_id);
        let create = serde_json::json!({
            "number": "INV-1", "fee_entry_ids": fee_ids, "tax_bps": 1800,
            "issued_on": "2026-12-01T00:00:00Z", "due_on": "2026-12-15T00:00:00Z" });
        // Fee gate: viewer + ungranted editor 403, outsider/admin 404.
        for token in [&f.viewer, &f.editor] {
            let (status, _) = call(&f, "POST", &invoices, token, Some(create.clone())).await;
            assert_eq!(status, 403, "invoice write denied");
            let (status, _) = call(&f, "GET", &invoices, token, None).await;
            assert_eq!(status, 403, "invoice read denied");
        }
        for token in [&f.outsider, &f.admin] {
            let (status, _) = call(&f, "GET", &invoices, token, None).await;
            assert_eq!(status, 404, "no admin bypass / no leak");
        }
        let (status, body) = call(&f, "POST", &invoices, &f.owner, Some(create)).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "draft");
        assert_eq!(body["subtotal_paise"], 155_555);
        assert_eq!(body["tax_paise"], 28_000);
        assert_eq!(body["total_paise"], 183_555);
        assert_eq!(body["balance_paise"], 183_555);
        assert_eq!(body["client_name"], "Rao");
        let invoice_id = body["id"].as_str().unwrap().to_string();
        let updated_at = body["updated_at"].as_str().unwrap().to_string();
        // Linked fee amount is locked.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/fees/{}", fee_ids[0]),
            &f.owner, Some(serde_json::json!({ "amount_paise": 1 }))).await;
        assert_eq!(status, 400, "invoiced fee locked");
        // Duplicate number in the Space refused.
        let (status, fee3) = call(&f, "POST", &fees, &f.owner, Some(serde_json::json!({
            "kind": "fee", "amount_paise": 100 }))).await;
        assert_eq!(status, 200);
        let (status, body) = call(&f, "POST", &invoices, &f.owner, Some(serde_json::json!({
            "number": "inv-1", "fee_entry_ids": [fee3["id"]] }))).await;
        assert_eq!(status, 400, "duplicate number: {body}");
        // Stale version 409; send with the seen version. Due date
        // is past, so the effective status reads overdue.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/invoices/{invoice_id}"),
            &f.owner, Some(serde_json::json!({
                "expected_updated_at": "2000-01-01T00:00:00Z", "status": "sent" }))).await;
        assert_eq!(status, 409);
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/invoices/{invoice_id}"),
            &f.owner, Some(serde_json::json!({
                "expected_updated_at": updated_at, "status": "sent" }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "overdue", "derived from due_on: {body}");
        // Outstanding: owner sees it; viewer/ungranted see none,
        // named Space without fee access 403, outsider 404.
        let (status, body) = call(&f, "GET", "/api/v1/cases/outstanding", &f.owner, None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["total_outstanding_paise"], 183_555);
        assert_eq!(body["overdue_paise"], 183_555);
        assert_eq!(body["overdue_count"], 1);
        assert_eq!(body["invoices"][0]["number"], "INV-1");
        for token in [&f.viewer, &f.editor, &f.outsider, &f.admin] {
            let (status, body) = call(&f, "GET", "/api/v1/cases/outstanding", token, None).await;
            assert_eq!(status, 200);
            assert_eq!(body["total_outstanding_paise"], 0, "outstanding leaked: {body}");
        }
        let (status, _) = call(&f, "GET",
            &format!("/api/v1/cases/outstanding?space_id={}", f.space_id), &f.viewer, None).await;
        assert_eq!(status, 403);
        let (status, _) = call(&f, "GET",
            &format!("/api/v1/cases/outstanding?space_id={}", f.space_id), &f.outsider, None).await;
        assert_eq!(status, 404);
        // Partial payment, overpayment refused, void refused.
        let payments = format!("/api/v1/invoices/{invoice_id}/payments");
        let inv_v = f.state.cases.get_invoice(&invoice_id).unwrap().updated_at.to_rfc3339();
        let (status, body) = call(&f, "POST", &payments, &f.owner, Some(serde_json::json!({
            "amount_paise": 83_555, "method": "upi", "reference": "UTR1",
            "expected_updated_at": inv_v }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["paid_paise"], 83_555);
        assert_eq!(body["balance_paise"], 100_000);
        let inv_v = body["updated_at"].clone();
        let (status, body) = call(&f, "POST", &payments, &f.owner, Some(serde_json::json!({
            "amount_paise": 100_001, "expected_updated_at": inv_v }))).await;
        assert_eq!(status, 400, "overpayment: {body}");
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/invoices/{invoice_id}"),
            &f.owner, Some(serde_json::json!({ "status": "void",
                "expected_updated_at": inv_v }))).await;
        assert_eq!(status, 400, "void after payment: {body}");
        // Exact remainder pays in full; outstanding empties.
        let (status, body) = call(&f, "POST", &payments, &f.owner, Some(serde_json::json!({
            "amount_paise": 100_000, "method": "bank",
            "expected_updated_at": inv_v }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "paid");
        assert_eq!(body["balance_paise"], 0);
        assert_eq!(body["payments"].as_array().unwrap().len(), 2);
        let (status, body) = call(&f, "GET", "/api/v1/cases/outstanding", &f.owner, None).await;
        assert_eq!(status, 200);
        assert_eq!(body["total_outstanding_paise"], 0);
        // Unlink under a paid invoice is refused (R10); client and
        // matter delete stay blocked by the invoice.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "client_id": null }))).await;
        assert_eq!(status, 409, "unlink under invoice refused");
        let (status, body) = call(&f, "DELETE", &format!("/api/v1/clients/{client_id}"),
            &f.owner, None).await;
        assert_eq!(status, 409, "{body}");
        let (status, body) = call(&f, "DELETE", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, None).await;
        assert_eq!(status, 409, "matter with invoices: {body}");
        assert!(f.state.matters.get(&f.matter_id).is_some());
        // Audit: case_fee entries; amounts hidden from viewer.
        let titles: Vec<String> = f.state.activity.all().into_iter()
            .filter(|e| e.kind == "case_fee").map(|e| e.title).collect();
        for want in ["Invoice created", "Invoice sent", "Payment recorded"] {
            assert!(titles.iter().any(|t| t == want), "missing audit {want}: {titles:?}");
        }
        let (status, body) = call(&f, "GET",
            &format!("/api/v1/matters/{}/timeline", f.matter_id), &f.viewer, None).await;
        assert_eq!(status, 200);
        assert!(!body.to_string().contains("183555"), "invoice amount leaked: {body}");
    }

    /// Phase 3 Task 14: invoice PDF/CSV export rides the fee gate
    /// (viewer/ungranted 403, outsider/admin 404), amounts exact
    /// paise with Indian grouping; unknown format plain 400.
    #[tokio::test]
    async fn invoice_export_fee_gate_pdf_and_csv() {
        let f = fixture().await;
        let (status, client) = call(&f, "POST", "/api/v1/clients", &f.owner,
            Some(serde_json::json!({ "space_id": f.space_id, "name": "Rao, Sons" }))).await;
        assert_eq!(status, 200, "{client}");
        let client_id = client["id"].as_str().unwrap().to_string();
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "client_id": client_id }))).await;
        assert_eq!(status, 200);
        let (status, fee) = call(&f, "POST",
            &format!("/api/v1/matters/{}/fees", f.matter_id), &f.owner,
            Some(serde_json::json!({
                "kind": "fee", "amount_paise": 12_345_678,
                "description": "Appearance, arguments" }))).await;
        assert_eq!(status, 200, "{fee}");
        let (status, body) = call(&f, "POST",
            &format!("/api/v1/matters/{}/invoices", f.matter_id), &f.owner,
            Some(serde_json::json!({
                "number": "INV-9", "fee_entry_ids": [fee["id"]], "tax_bps": 1800 }))).await;
        assert_eq!(status, 200, "{body}");
        let invoice_id = body["id"].as_str().unwrap().to_string();
        let export = format!("/api/v1/invoices/{invoice_id}/export");

        async fn raw(f: &Fixture, path: &str, token: &str) -> (u16, String, Vec<u8>) {
            let resp = reqwest::Client::new()
                .get(format!("{}{path}", f.base)).bearer_auth(token)
                .send().await.unwrap();
            let status = resp.status().as_u16();
            let ctype = resp.headers().get("content-type")
                .and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
            (status, ctype, resp.bytes().await.unwrap().to_vec())
        }

        for token in [&f.viewer, &f.editor] {
            for fmt in ["pdf", "csv"] {
                let (status, _, bytes) = raw(&f, &format!("{export}?format={fmt}"), token).await;
                assert_eq!(status, 403, "export {fmt} denied");
                assert!(!String::from_utf8_lossy(&bytes).contains("123456"),
                    "amount leaked in denial");
            }
        }
        for token in [&f.outsider, &f.admin] {
            let (status, _, _) = raw(&f, &format!("{export}?format=csv"), token).await;
            assert_eq!(status, 404, "no admin bypass / no leak");
        }
        // CSV: exact ₹, Indian grouping, comma fields quoted.
        let (status, ctype, bytes) = raw(&f, &format!("{export}?format=csv"), &f.owner).await;
        assert_eq!(status, 200);
        assert!(ctype.contains("text/csv"), "{ctype}");
        let csv = String::from_utf8(bytes).unwrap();
        assert!(csv.contains("INV-9"), "{csv}");
        assert!(csv.contains("\"Rao, Sons\""), "client quoted: {csv}");
        assert!(csv.contains("₹1,23,456.78"), "subtotal exact: {csv}");
        assert!(csv.contains("₹22,222.22"), "tax 18% half-up: {csv}");
        assert!(csv.contains("₹1,45,679.00"), "total exact: {csv}");
        assert!(csv.contains("12345678"), "raw paise column: {csv}");
        // PDF via the existing text_to_pdf exports path.
        let (status, ctype, bytes) = raw(&f, &format!("{export}?format=pdf"), &f.owner).await;
        assert_eq!(status, 200);
        assert!(ctype.contains("application/pdf"), "{ctype}");
        assert_eq!(&bytes[..4], b"%PDF");
        let pdf = String::from_utf8_lossy(&bytes);
        assert!(pdf.contains("INV-9"), "invoice number in pdf");
        assert!(pdf.contains("Rs. 1,45,679.00"), "total in pdf (Helvetica has no ₹)");
        // Default format is pdf; unknown format plain 400.
        let (status, ctype, _) = raw(&f, &export, &f.owner).await;
        assert_eq!(status, 200);
        assert!(ctype.contains("application/pdf"), "{ctype}");
        let (status, _, _) = raw(&f, &format!("{export}?format=docx"), &f.owner).await;
        assert_eq!(status, 400);
    }

    #[tokio::test]
    async fn proposal_writes_nothing() {
        let f = fixture().await;
        let seed = |name: &'static str, text: &'static str, owner: Option<String>, corpus: bool| {
            let state = f.state.clone();
            async move {
                let uri = corpus.then(|| format!("s3://corpus-bucket/{name}"));
                let report = state.rag
                    .process_document_complete_with_password(name, text.as_bytes(), None, None, None, uri)
                    .await.unwrap();
                if let Some(owner) = owner {
                    assert!(state.rag.set_document_owner(&report.doc_id, &owner));
                }
                report.doc_id
            }
        };
        let order = seed("order.txt",
            "IN THE DELHI HIGH COURT. Arguments heard in part. \
             The matter is adjourned. List on 12.03.2027 for further arguments.",
            Some(f.owner_id.clone()), false).await;
        let corpus = seed("corpus-order.txt",
            "List on 12.03.2027.", None, true).await;
        let others = seed("others-order.txt",
            "List on 12.03.2027.", Some(f.viewer_id.clone()), false).await;
        let path = format!("/api/v1/matters/{}/hearings/propose-from-order", f.matter_id);

        let (status, body) = call(&f, "POST", &path, &f.owner,
            Some(serde_json::json!({ "document_id": order }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["source_document_id"], order);
        // 12 Mar 2027, 10:30 IST court time = 05:00 UTC.
        assert_eq!(body["next_date"], "2027-03-12T05:00:00Z", "{body}");
        assert!(body["confidence"].as_f64().unwrap() >= 0.8, "{body}");
        assert!(body["outcome"].as_str().unwrap_or("").contains("adjourned"), "{body}");

        // Nothing written: no hearing, no activity.
        let (status, hearings) = call(&f, "GET",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner, None).await;
        assert_eq!(status, 200);
        assert_eq!(hearings.as_array().unwrap().len(), 0, "{hearings}");
        assert!(f.state.activity.for_matter(&f.matter_id, 10).is_empty());

        // Case-write gate: viewer cannot propose.
        let (status, _) = call(&f, "POST", &path, &f.viewer,
            Some(serde_json::json!({ "document_id": order }))).await;
        assert_eq!(status, 403);
        // Corpus and another user's document are not order sources.
        for doc in [corpus, others] {
            let (status, _) = call(&f, "POST", &path, &f.owner,
                Some(serde_json::json!({ "document_id": doc }))).await;
            assert_eq!(status, 404);
        }
        // Closed case refused.
        let mut closed = f.state.matters.get(&f.matter_id).unwrap();
        closed.status = "Closed".to_string();
        f.state.matters.restore(vec![closed]);
        let (status, _) = call(&f, "POST", &path, &f.owner,
            Some(serde_json::json!({ "document_id": order }))).await;
        assert_eq!(status, 403);
    }

    /// Phase 4 Task 16: CNR normalise + shape only
    /// (4 letters + 12 digits); never a claim the case exists.
    #[test]
    fn cnr_normalise_shape() {
        use crate::matters::normalise_cnr;
        assert_eq!(normalise_cnr("DLHC010012342027").as_deref(), Some("DLHC010012342027"));
        assert_eq!(normalise_cnr(" dlhc-0100 1234-2027 ").as_deref(), Some("DLHC010012342027"));
        assert_eq!(normalise_cnr("MHAU019999992015").as_deref(), Some("MHAU019999992015"));
        for bad in ["", "DLHC01001234202", "DLHC0100123420277", "DL1C010012342027",
                    "DLHC01001234202A", "1234010012342027", "not-a-cnr", "DLHC/010012342027"] {
            assert_eq!(normalise_cnr(bad), None, "{bad}");
        }
    }

    /// Phase 4 Task 16: PATCH normalises the CNR; manual status
    /// import stamps source/checked-at/by, writes stage + next
    /// hearing + last order date, dedupes the hearing, and runs
    /// the case-write gate (viewer 403, outsider/admin 404).
    #[tokio::test]
    async fn cnr_patch_normalises_and_manual_import_stamps() {
        let f = fixture().await;
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "cnr": "dlhc-0100 1234-2027",
                "cnr_court_level": "high_court" }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["cnr"], "DLHC010012342027", "normalised: {body}");
        assert_eq!(body["cnr_court_level"], "high_court");
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "cnr": "DL1C010012342027" }))).await;
        assert_eq!(status, 400, "shape, not just 16 alphanumerics");
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "cnr_court_level": "supreme" }))).await;
        assert_eq!(status, 400);

        let path = format!("/api/v1/matters/{}/cnr-status", f.matter_id);
        let import = serde_json::json!({ "stage": "Evidence",
            "next_hearing_at": "2027-07-01T04:30:00Z",
            "last_order_date": "2026-12-01T00:00:00Z" });
        for (token, want) in [(&f.viewer, 403), (&f.outsider, 404), (&f.admin, 404)] {
            let (status, _) = call(&f, "POST", &path, token, Some(import.clone())).await;
            assert_eq!(status, want, "manual import gate");
        }
        let (status, body) = call(&f, "POST", &path, &f.editor, Some(import.clone())).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["stage"], "Evidence");
        assert_eq!(body["status_source"], "manual-ecourts");
        assert_eq!(body["status_checked_by"], "editor@case.test");
        assert!(body["status_checked_at"].is_string(), "{body}");
        assert_eq!(body["last_order_date"], "2026-12-01T00:00:00Z");
        // Re-import of the same next date does not duplicate it.
        let (status, _) = call(&f, "POST", &path, &f.editor, Some(import)).await;
        assert_eq!(status, 200);
        let (_, hearings) = call(&f, "GET",
            &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner, None).await;
        assert_eq!(hearings.as_array().unwrap().len(), 1, "{hearings}");
        assert_eq!(hearings[0]["hearing_at"], "2027-07-01T04:30:00Z");
        // Empty import refused plainly.
        let (status, _) = call(&f, "POST", &path, &f.owner,
            Some(serde_json::json!({}))).await;
        assert_eq!(status, 400);
    }

    /// Phase 4 Task 17: reports counts + exact paise, own Spaces
    /// only, no admin bypass, money behind the fee gate.
    #[tokio::test]
    async fn reports_counts_paise_and_permissions() {
        let f = fixture().await;
        // Second case in the Space (different stage/court), one
        // hearing in Jan IST, one in Feb IST (31 Jan 19:00Z =
        // 1 Feb IST), billed 183_555 paise, collected 83_555.
        let mut m2 = seeded_matter("m-case-2", "Mehta v Rao", Some(f.space_id.clone()), true);
        m2.stage = Some("Evidence".into());
        m2.court = Some("Saket District Court".into());
        let mut matters = f.state.matters.list();
        matters.push(m2);
        f.state.matters.restore(matters);
        for when in ["2027-01-10T04:30:00Z", "2027-01-31T19:00:00Z"] {
            let (status, body) = call(&f, "POST",
                &format!("/api/v1/matters/{}/hearings", f.matter_id), &f.owner,
                Some(serde_json::json!({ "hearing_at": when }))).await;
            assert_eq!(status, 200, "{body}");
        }
        let (status, client) = call(&f, "POST", "/api/v1/clients", &f.owner,
            Some(serde_json::json!({ "space_id": f.space_id, "name": "Rao" }))).await;
        assert_eq!(status, 200, "{client}");
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "client_id": client["id"] }))).await;
        assert_eq!(status, 200);
        let (status, fee) = call(&f, "POST",
            &format!("/api/v1/matters/{}/fees", f.matter_id), &f.owner,
            Some(serde_json::json!({ "kind": "fee", "amount_paise": 155_555 }))).await;
        assert_eq!(status, 200, "{fee}");
        let (status, inv) = call(&f, "POST",
            &format!("/api/v1/matters/{}/invoices", f.matter_id), &f.owner,
            Some(serde_json::json!({ "number": "INV-R1", "fee_entry_ids": [fee["id"]],
                "tax_bps": 1800, "issued_on": "2027-01-05T00:00:00Z" }))).await;
        assert_eq!(status, 200, "{inv}");
        let inv_id = inv["id"].as_str().unwrap().to_string();
        let (status, sent) = call(&f, "PATCH", &format!("/api/v1/invoices/{inv_id}"),
            &f.owner, Some(serde_json::json!({ "status": "sent",
                "expected_updated_at": inv["updated_at"] }))).await;
        assert_eq!(status, 200, "{sent}");
        let (status, _) = call(&f, "POST",
            &format!("/api/v1/invoices/{inv_id}/payments"), &f.owner,
            Some(serde_json::json!({ "amount_paise": 83_555,
                "paid_on": "2027-01-20T00:00:00Z",
                "expected_updated_at": sent["updated_at"] }))).await;
        assert_eq!(status, 200);

        let (status, body) = call(&f, "GET", "/api/v1/cases/reports", &f.owner, None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["total_cases"], 2, "{body}");
        let bucket = |key: &str, name: &str| body[key].as_array().unwrap().iter()
            .find(|r| r["label"] == name).map(|r| r["count"].as_u64().unwrap());
        assert_eq!(bucket("by_stage", "Arguments"), Some(1));
        assert_eq!(bucket("by_stage", "Evidence"), Some(1));
        assert_eq!(bucket("by_court", "Delhi High Court"), Some(1));
        assert_eq!(bucket("by_court", "Saket District Court"), Some(1));
        let months: Vec<(&str, u64)> = body["hearings_by_month"].as_array().unwrap()
            .iter().map(|r| (r["month"].as_str().unwrap(), r["count"].as_u64().unwrap()))
            .collect();
        assert_eq!(months, vec![("2027-01", 1), ("2027-02", 1)], "IST months: {body}");
        assert_eq!(body["fees"]["billed_paise"], 183_555, "{body}");
        assert_eq!(body["fees"]["collected_paise"], 83_555);
        assert_eq!(body["fees"]["outstanding_paise"], 100_000);
        // Viewer + ungranted editor: counts yes, money null.
        for token in [&f.viewer, &f.editor] {
            let (status, body) = call(&f, "GET",
                &format!("/api/v1/cases/reports?space_id={}", f.space_id), token, None).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["total_cases"], 2);
            assert!(body["fees"].is_null(), "fee gate: {body}");
        }
        // Outsider + admin: empty, named Space 404, no bypass.
        for token in [&f.outsider, &f.admin] {
            let (status, body) = call(&f, "GET", "/api/v1/cases/reports", token, None).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["total_cases"], 0, "leaked: {body}");
            assert!(body["fees"].is_null());
            let (status, _) = call(&f, "GET",
                &format!("/api/v1/cases/reports?space_id={}", f.space_id), token, None).await;
            assert_eq!(status, 404);
        }
    }

    #[test]
    fn proposal_scan_survives_hindi_and_llm_answer_is_sanitised() {
        // Hindi + accented tokens before the date: byte-slicing the
        // 90-byte window or a token's first 3 bytes used to panic.
        let hindi = "मामला ".repeat(30);
        let text = format!("{hindi} éé मामला adjourned. List on 12.03.2027 for arguments.");
        let (_, date, score) = extract_order_proposal(&text);
        assert_eq!(date.map(|d| d.to_rfc3339()), Some("2027-03-12T05:00:00+00:00".to_string()));
        assert!(score >= 0.8, "{score}");
        // Month-name path with a multi-byte token first.
        let (_, date, _) = extract_order_proposal("éé List on 12 March 2027.");
        assert!(date.is_some());
        // Past / absurd deterministic dates are not proposed.
        let (_, date, _) = extract_order_proposal("List on 12.03.2020.");
        assert_eq!(date, None, "past date not proposed as next hearing");

        // LLM answer: outcome capped at 300 chars, date sanity window.
        let today = chrono::NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let long = "x".repeat(1000);
        let raw = format!(r#"{{"outcome":"{long}","next_date":"2027-03-12","confidence":2}}"#);
        let (outcome, date, conf) = parse_llm_proposal(&raw, today).unwrap();
        assert_eq!(outcome.unwrap().chars().count(), 300);
        assert!(date.is_some());
        assert_eq!(conf, 1.0);
        for bad in ["1899-01-01", "2026-12-31", "9999-01-01", "2040-01-01"] {
            let raw = format!(r#"{{"outcome":"Adjourned","next_date":"{bad}","confidence":0.9}}"#);
            let (_, date, _) = parse_llm_proposal(&raw, today).unwrap();
            assert_eq!(date, None, "{bad} rejected");
        }
        // Excerpt carries head AND tail (operative part is at the end).
        let text = format!("HEAD{}TAIL-MARKER", "a".repeat(30_000));
        let excerpt = order_excerpt(&text);
        assert!(excerpt.starts_with("HEAD") && excerpt.contains("TAIL-MARKER"), "head+tail");
        assert!(excerpt.chars().count() <= 12_100);
    }

    #[test]
    fn csv_field_neutralises_formula_injection() {
        for bad in ["=HYPERLINK(\"http://evil\",\"click\")", "+2+2", "-2+2", "@SUM(A1:A9)",
                    "  =cmd", "\t=cmd", "\r=cmd"] {
            let out = csv_field(bad);
            assert!(out.starts_with('\'') || out.starts_with("\"'"), "{bad:?} -> {out:?}");
        }
        assert_eq!(csv_field("Appearance"), "Appearance");
        assert_eq!(csv_field("Rao, Sons"), "\"Rao, Sons\"");
        assert_eq!(csv_field("12345"), "12345");
    }

    /// Fee/invoice-only matter (no case fields, no party/hearing/
    /// task) is a case everywhere: practice list, workload, reports,
    /// and reports outstanding == Outstanding total.
    #[tokio::test]
    async fn fee_only_matter_visible_and_reports_match_outstanding() {
        let f = fixture().await;
        let (status, client) = call(&f, "POST", "/api/v1/clients", &f.owner,
            Some(serde_json::json!({ "space_id": f.space_id, "name": "Fee Only" }))).await;
        assert_eq!(status, 200, "{client}");
        let (status, fee) = call(&f, "POST",
            &format!("/api/v1/matters/{}/fees", f.plain_id), &f.owner,
            Some(serde_json::json!({ "kind": "fee", "amount_paise": 50_000,
                "description": "Advisory" }))).await;
        assert_eq!(status, 200, "{fee}");
        let (status, inv) = call(&f, "POST",
            &format!("/api/v1/matters/{}/invoices", f.plain_id), &f.owner,
            Some(serde_json::json!({ "number": "INV-FEE-ONLY", "client_id": client["id"],
                "fee_entry_ids": [fee["id"]] }))).await;
        assert_eq!(status, 200, "{inv}");
        let inv_id = inv["id"].as_str().unwrap().to_string();
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/invoices/{inv_id}"),
            &f.owner, Some(serde_json::json!({ "status": "sent",
                "expected_updated_at": inv["updated_at"] }))).await;
        assert_eq!(status, 200, "{body}");

        let (status, body) = call(&f, "GET", "/api/v1/cases", &f.owner, None).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.as_array().unwrap().iter().any(|c| c["id"] == f.plain_id.as_str()),
            "fee-only matter in practice list: {body}");
        let (status, body) = call(&f, "GET", "/api/v1/cases/workload", &f.owner, None).await;
        assert_eq!(status, 200, "{body}");
        let open: u64 = body["rows"].as_array().unwrap().iter()
            .map(|r| r["open_cases"].as_u64().unwrap()).sum();
        assert_eq!(open, 2, "case + fee-only in workload: {body}");
        let (status, reports) = call(&f, "GET", "/api/v1/cases/reports", &f.owner, None).await;
        assert_eq!(status, 200, "{reports}");
        assert_eq!(reports["total_cases"], 2, "{reports}");
        assert_eq!(reports["fees"]["billed_paise"], 50_000, "{reports}");
        let (status, outstanding) = call(&f, "GET", "/api/v1/cases/outstanding", &f.owner, None).await;
        assert_eq!(status, 200, "{outstanding}");
        assert_eq!(reports["fees"]["outstanding_paise"], outstanding["total_outstanding_paise"],
            "reports == outstanding");
        assert_eq!(outstanding["total_outstanding_paise"], 50_000);
    }

    /// CNR import: CNR required, date sanity, corrected date moves
    /// the imported hearing instead of duplicating it.
    #[tokio::test]
    async fn cnr_import_requires_cnr_sane_dates_and_moves_corrected_hearing() {
        let f = fixture().await;
        // Plain matter has no CNR: no manual-ecourts stamp.
        let (status, body) = call(&f, "POST",
            &format!("/api/v1/matters/{}/cnr-status", f.plain_id), &f.owner,
            Some(serde_json::json!({ "stage": "Evidence" }))).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(f.state.matters.get(&f.plain_id).unwrap().status_source, None);

        let path = format!("/api/v1/matters/{}/cnr-status", f.matter_id);
        for bad in [
            serde_json::json!({ "next_hearing_at": "2020-01-01T04:30:00Z" }),
            serde_json::json!({ "last_order_date": "2999-01-01T00:00:00Z" }),
            serde_json::json!({ "next_hearing_at": "2027-07-01T04:30:00Z",
                                "last_order_date": "2027-07-02T00:00:00Z" }),
        ] {
            let (status, body) = call(&f, "POST", &path, &f.owner, Some(bad)).await;
            assert_eq!(status, 400, "{body}");
        }
        assert_eq!(f.state.matters.get(&f.matter_id).unwrap().status_source, None,
            "failed imports stamp nothing");

        let (status, body) = call(&f, "POST", &path, &f.owner,
            Some(serde_json::json!({ "stage": "Evidence",
                "next_hearing_at": "2027-07-01T04:30:00Z" }))).await;
        assert_eq!(status, 200, "{body}");
        // Corrected date (different day, then same day new time):
        // one hearing, moved.
        for when in ["2027-07-02T04:30:00Z", "2027-07-02T05:30:00Z"] {
            let (status, body) = call(&f, "POST", &path, &f.owner,
                Some(serde_json::json!({ "next_hearing_at": when }))).await;
            assert_eq!(status, 200, "{body}");
            let hearings = f.state.cases.list_hearings(&f.matter_id);
            assert_eq!(hearings.len(), 1, "no duplicate: {hearings:?}");
            assert_eq!(hearings[0].hearing_at.to_rfc3339(),
                when.replace('Z', "+00:00"));
        }
    }

    /// Sent invoice export is frozen: client rename + fee edit after
    /// send, and voiding, do not change the exported lines/client.
    #[tokio::test]
    async fn invoice_export_immutable_after_send_and_void_keeps_lines() {
        let f = fixture().await;
        let (status, client) = call(&f, "POST", "/api/v1/clients", &f.owner,
            Some(serde_json::json!({ "space_id": f.space_id, "name": "Original Client" }))).await;
        assert_eq!(status, 200, "{client}");
        let client_id = client["id"].as_str().unwrap().to_string();
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "client_id": client_id }))).await;
        assert_eq!(status, 200);
        let (status, fee) = call(&f, "POST",
            &format!("/api/v1/matters/{}/fees", f.matter_id), &f.owner,
            Some(serde_json::json!({ "kind": "fee", "amount_paise": 100_000,
                "description": "=Original line" }))).await;
        assert_eq!(status, 200, "{fee}");
        let fee_id = fee["id"].as_str().unwrap().to_string();
        let (status, inv) = call(&f, "POST",
            &format!("/api/v1/matters/{}/invoices", f.matter_id), &f.owner,
            Some(serde_json::json!({ "number": "INV-SNAP", "fee_entry_ids": [fee_id] }))).await;
        assert_eq!(status, 200, "{inv}");
        let inv_id = inv["id"].as_str().unwrap().to_string();
        let (status, sent) = call(&f, "PATCH", &format!("/api/v1/invoices/{inv_id}"),
            &f.owner, Some(serde_json::json!({ "status": "sent",
                "expected_updated_at": inv["updated_at"] }))).await;
        assert_eq!(status, 200, "{sent}");
        // Rename client, retitle matter, edit fee description, void.
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/clients/{client_id}"),
            &f.owner, Some(serde_json::json!({ "name": "Renamed Client" }))).await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "title": "Retitled Matter" }))).await;
        assert_eq!(status, 200, "{body}");
        let fee_v = f.state.cases.get_fee_entry(&fee_id).unwrap().updated_at.to_rfc3339();
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/fees/{fee_id}"),
            &f.owner, Some(serde_json::json!({ "description": "Changed line",
                "expected_updated_at": fee_v }))).await;
        assert_eq!(status, 200, "{body}");
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/invoices/{inv_id}"),
            &f.owner, Some(serde_json::json!({ "status": "void",
                "expected_updated_at": sent["updated_at"] }))).await;
        assert_eq!(status, 200);

        let resp = reqwest::Client::new()
            .get(format!("{}/api/v1/invoices/{inv_id}/export?format=csv", f.base))
            .bearer_auth(&f.owner).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let csv = resp.text().await.unwrap();
        assert!(csv.contains("Original Client"), "snapshot client: {csv}");
        assert!(!csv.contains("Renamed Client"), "{csv}");
        assert!(csv.contains("Rao v State"), "snapshot matter title: {csv}");
        assert!(!csv.contains("Retitled Matter"), "{csv}");
        assert!(csv.contains("'=Original line"), "snapshot line, formula-neutralised: {csv}");
        assert!(!csv.contains("Changed line"), "{csv}");
        assert!(csv.contains("100000"), "line amount kept after void: {csv}");
    }

    /// Wave 2 R9: another editor can edit a hearing whose attached
    /// order they cannot see, as long as the attachment is unchanged;
    /// changing it to an unseen document still 404s.
    #[tokio::test]
    async fn other_editor_edits_hearing_with_unchanged_order() {
        let f = fixture().await;
        let now = Utc::now();
        let hearing = f.state.cases.upsert_hearing(Hearing {
            id: String::new(), matter_id: f.matter_id.clone(), space_id: f.space_id.clone(),
            hearing_at: now, court: None, bench: None, purpose: "Arguments".into(),
            outcome: None, next_date: None, next_hearing_id: None,
            order_document_id: Some("owner-private-order".into()), source: None,
            created_by: f.owner_id.clone(), created_at: now, updated_at: now,
        }).unwrap();
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/hearings/{}", hearing.id),
            &f.editor, Some(serde_json::json!({
                "purpose": "Evidence", "order_document_id": "owner-private-order" }))).await;
        assert_eq!(status, 200, "unchanged attachment: {body}");
        assert_eq!(body["purpose"], "Evidence");
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/hearings/{}", hearing.id),
            &f.editor, Some(serde_json::json!({ "order_document_id": "someone-elses-doc" }))).await;
        assert_eq!(status, 404, "changed attachment re-validated");
    }

    /// Wave 2 R10/A10: client rename syncs linked matter text (the
    /// client-update draft source); relink/unlink under invoices for
    /// another client is refused; client audit is Space-stamped and
    /// readable by Space members only.
    #[tokio::test]
    async fn client_rename_syncs_and_relink_under_invoices_refused() {
        let f = fixture().await;
        let mk_client = |name: &'static str| {
            let f = &f;
            async move {
                let (status, c) = call(f, "POST", "/api/v1/clients", &f.owner,
                    Some(serde_json::json!({ "space_id": f.space_id, "name": name }))).await;
                assert_eq!(status, 200, "{c}");
                c
            }
        };
        let a = mk_client("Old Name").await;
        let b = mk_client("Other Client").await;
        let a_id = a["id"].as_str().unwrap().to_string();
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "client_id": a_id }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["client"], "Old Name", "link syncs display text: {body}");
        // Rename: matter text follows.
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/clients/{a_id}"),
            &f.owner, Some(serde_json::json!({ "name": "New Name",
                "expected_updated_at": a["updated_at"] }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(f.state.matters.get(&f.matter_id).unwrap().client, "New Name");
        // Invoice billed to A, then relink/unlink refused.
        let (status, fee) = call(&f, "POST",
            &format!("/api/v1/matters/{}/fees", f.matter_id), &f.owner,
            Some(serde_json::json!({ "kind": "fee", "amount_paise": 1000 }))).await;
        assert_eq!(status, 200, "{fee}");
        let (status, inv) = call(&f, "POST",
            &format!("/api/v1/matters/{}/invoices", f.matter_id), &f.owner,
            Some(serde_json::json!({ "number": "INV-R10", "fee_entry_ids": [fee["id"]] }))).await;
        assert_eq!(status, 200, "{inv}");
        for patch in [serde_json::json!({ "client_id": b["id"] }),
                      serde_json::json!({ "client_id": null })] {
            let (status, body) = call(&f, "PATCH",
                &format!("/api/v1/matters/{}", f.matter_id), &f.owner, Some(patch)).await;
            assert_eq!(status, 409, "relink under invoice: {body}");
        }
        assert_eq!(f.state.matters.get(&f.matter_id).unwrap().client_id.as_deref(),
            Some(a_id.as_str()));
        // Client audit: Space members read it, outsiders/admin 404,
        // and no fee amounts ride along.
        let (status, body) = call(&f, "GET",
            &format!("/api/v1/spaces/{}/activity", f.space_id), &f.viewer, None).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.to_string().contains("Client updated"), "{body}");
        assert!(!body.to_string().contains("1000"), "fee amount in space audit: {body}");
        for token in [&f.outsider, &f.admin] {
            let (status, _) = call(&f, "GET",
                &format!("/api/v1/spaces/{}/activity", f.space_id), token, None).await;
            assert_eq!(status, 404, "no admin bypass");
        }
    }

    /// Wave 2 R11/A15/A9/A7: Unicode invoice-number duplicate is a
    /// plain 400; money edits require expected_updated_at; a void
    /// invoice can be deleted (unlocking client/matter); matter
    /// delete refuses uninvoiced fees and preserves case audit.
    #[tokio::test]
    async fn money_wave2_unicode_locking_void_delete_and_fee_guard() {
        let f = fixture().await;
        let (status, client) = call(&f, "POST", "/api/v1/clients", &f.owner,
            Some(serde_json::json!({ "space_id": f.space_id, "name": "Rao" }))).await;
        assert_eq!(status, 200, "{client}");
        let client_id = client["id"].as_str().unwrap().to_string();
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "client_id": client_id }))).await;
        assert_eq!(status, 200);
        let (status, fee) = call(&f, "POST",
            &format!("/api/v1/matters/{}/fees", f.matter_id), &f.owner,
            Some(serde_json::json!({ "kind": "fee", "amount_paise": 5000 }))).await;
        assert_eq!(status, 200, "{fee}");
        let fee_id = fee["id"].as_str().unwrap().to_string();
        // A15: fee PATCH/DELETE without the version are refused.
        let (status, body) = call(&f, "PATCH", &format!("/api/v1/fees/{fee_id}"),
            &f.owner, Some(serde_json::json!({ "amount_paise": 6000 }))).await;
        assert_eq!(status, 400, "fee patch needs version: {body}");
        assert!(body["error"].as_str().unwrap_or("").contains("expected_updated_at"), "{body}");
        let (status, _) = call(&f, "DELETE", &format!("/api/v1/fees/{fee_id}"),
            &f.owner, None).await;
        assert_eq!(status, 400, "fee delete needs version");
        // R11: Ä-1 then ä-1 is the plain duplicate 400, never 500.
        let invoices = format!("/api/v1/matters/{}/invoices", f.matter_id);
        let (status, inv) = call(&f, "POST", &invoices, &f.owner, Some(serde_json::json!({
            "number": "Ä-1", "fee_entry_ids": [fee_id] }))).await;
        assert_eq!(status, 200, "{inv}");
        assert!(inv.get("pdf_document_id").is_none(), "dead field gone: {inv}");
        assert!(inv.get("amount_paise").is_none(), "duplicate amount gone: {inv}");
        let inv_id = inv["id"].as_str().unwrap().to_string();
        let (status, fee2) = call(&f, "POST",
            &format!("/api/v1/matters/{}/fees", f.matter_id), &f.owner,
            Some(serde_json::json!({ "kind": "fee", "amount_paise": 100 }))).await;
        assert_eq!(status, 200, "{fee2}");
        let (status, body) = call(&f, "POST", &invoices, &f.owner, Some(serde_json::json!({
            "number": "ä-1", "fee_entry_ids": [fee2["id"]] }))).await;
        assert_eq!(status, 400, "unicode duplicate: {body}");
        // A15: invoice PATCH + payment without version refused.
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/invoices/{inv_id}"),
            &f.owner, Some(serde_json::json!({ "status": "sent" }))).await;
        assert_eq!(status, 400, "invoice patch needs version");
        let (status, inv) = call(&f, "PATCH", &format!("/api/v1/invoices/{inv_id}"),
            &f.owner, Some(serde_json::json!({ "status": "sent",
                "expected_updated_at": inv["updated_at"] }))).await;
        assert_eq!(status, 200, "{inv}");
        let (status, _) = call(&f, "POST",
            &format!("/api/v1/invoices/{inv_id}/payments"), &f.owner,
            Some(serde_json::json!({ "amount_paise": 100 }))).await;
        assert_eq!(status, 400, "payment needs invoice version");
        // Void, then delete the void invoice: client/matter unlock.
        let (status, inv) = call(&f, "PATCH", &format!("/api/v1/invoices/{inv_id}"),
            &f.owner, Some(serde_json::json!({ "status": "void",
                "expected_updated_at": inv["updated_at"] }))).await;
        assert_eq!(status, 200, "{inv}");
        let (status, _) = call(&f, "DELETE", &format!("/api/v1/invoices/{inv_id}"),
            &f.owner, None).await;
        assert_eq!(status, 400, "invoice delete needs version");
        let (status, body) = call(&f, "DELETE",
            &format!("/api/v1/invoices/{inv_id}?expected_updated_at={}",
                inv["updated_at"].as_str().unwrap()), &f.owner, None).await;
        assert_eq!(status, 200, "void invoice deletable: {body}");
        assert!(f.state.cases.get_invoice(&inv_id).is_none());
        // A7: uninvoiced fees block matter deletion, count named.
        let (status, body) = call(&f, "DELETE",
            &format!("/api/v1/matters/{}", f.matter_id), &f.owner, None).await;
        assert_eq!(status, 409, "matter with fees: {body}");
        assert!(body["error"].as_str().unwrap_or("").contains("fee"), "{body}");
        // Delete the fees (versioned), unlink, delete client+matter;
        // case audit survives the matter deletion.
        for fee in f.state.cases.list_fee_entries(&f.matter_id) {
            let (status, body) = call(&f, "DELETE",
                &format!("/api/v1/fees/{}?expected_updated_at={}",
                    fee.id, fee.updated_at.to_rfc3339().replace('+', "%2B")), &f.owner, None).await;
            assert_eq!(status, 200, "{body}");
        }
        let (status, _) = call(&f, "PATCH", &format!("/api/v1/matters/{}", f.matter_id),
            &f.owner, Some(serde_json::json!({ "client_id": null }))).await;
        assert_eq!(status, 200, "unlink after void invoice deleted");
        let (status, body) = call(&f, "DELETE", &format!("/api/v1/clients/{client_id}"),
            &f.owner, None).await;
        assert_eq!(status, 200, "client unlocked: {body}");
        let (status, body) = call(&f, "DELETE",
            &format!("/api/v1/matters/{}", f.matter_id), &f.owner, None).await;
        assert_eq!(status, 200, "matter unlocked: {body}");
        let audit: Vec<_> = f.state.activity.all().into_iter()
            .filter(|e| e.matter_id.as_deref() == Some(f.matter_id.as_str())
                && e.kind.starts_with("case")).collect();
        assert!(!audit.is_empty(), "case audit preserved after matter delete");
        assert!(audit.iter().any(|e| e.title == "Invoice voided"), "{audit:?}");
    }
}
